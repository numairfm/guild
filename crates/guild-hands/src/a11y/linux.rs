use std::time::{Duration, Instant};

use atspi::AccessibilityConnection;
use atspi::CoordType;
use atspi::State;
use atspi::proxy::accessible::AccessibleProxy;
use atspi::proxy::component::ComponentProxy;
use atspi::zbus;
use tokio_util::sync::CancellationToken;

use super::{
    A11yBackend, DEFAULT_A11Y_TIMEOUT_MS, MAX_A11Y_WALK_DEPTH, MAX_A11Y_WALK_NODES,
    MAX_CHILDREN_PER_NODE, MAX_WINDOWS_PER_APP, PER_APP_A11Y_TIMEOUT_MS, RawUiElement,
    RawWindowCandidate, UiSnapshotOptions, UiSnapshotResult, UiSnapshotStatus, UiWindow,
    filter_and_project_elements, normalize_role, project_window_bounds, select_best_window,
};
use crate::BoxFuture;
use crate::coords::RectPx;

/// Stateless, read-only Linux AT-SPI 2 backend.
///
/// Opens an on-demand connection per call, holds zero persistent event
/// subscriptions, and never mutates `org.a11y.Status.IsEnabled`.
#[derive(Debug, Default)]
pub struct AtspiBackend;

impl AtspiBackend {
    pub fn new() -> Self {
        Self
    }
}

async fn accessible_proxy<'a>(
    conn: &'a zbus::Connection,
    bus_name: &'a str,
    path: &'a str,
) -> Option<AccessibleProxy<'a>> {
    let dest = atspi::zbus::names::BusName::try_from(bus_name.to_owned()).ok()?;
    let obj_path = atspi::zbus::zvariant::OwnedObjectPath::try_from(path.to_owned()).ok()?;
    AccessibleProxy::builder(conn)
        .destination(dest)
        .ok()?
        .path(obj_path)
        .ok()?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .ok()
}

async fn component_proxy<'a>(
    conn: &'a zbus::Connection,
    bus_name: &'a str,
    path: &'a str,
) -> Option<ComponentProxy<'a>> {
    let dest = atspi::zbus::names::BusName::try_from(bus_name.to_owned()).ok()?;
    let obj_path = atspi::zbus::zvariant::OwnedObjectPath::try_from(path.to_owned()).ok()?;
    ComponentProxy::builder(conn)
        .destination(dest)
        .ok()?
        .path(obj_path)
        .ok()?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .ok()
}

async fn read_extents(conn: &zbus::Connection, bus_name: &str, path: &str) -> RectPx {
    let Some(comp) = component_proxy(conn, bus_name, path).await else {
        return RectPx {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
    };
    match comp.get_extents(CoordType::Screen).await {
        Ok((x, y, width, height)) => RectPx {
            x,
            y,
            width,
            height,
        },
        Err(_) => RectPx {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        },
    }
}

async fn run_snapshot(
    options: &UiSnapshotOptions,
    cancel: &CancellationToken,
) -> UiSnapshotResult {
    let started = Instant::now();
    if cancel.is_cancelled() {
        return UiSnapshotResult::unavailable("ui_snapshot cancelled.", 0);
    }

    let a11y_conn = match AccessibilityConnection::new().await {
        Ok(c) => c,
        Err(err) => {
            return UiSnapshotResult::unavailable(
                format!("AT-SPI bus unavailable ({err}); call screenshot instead."),
                started.elapsed().as_millis() as u64,
            );
        }
    };
    let conn = a11y_conn.connection();
    let root = match a11y_conn.root_accessible_on_registry().await {
        Ok(r) => r,
        Err(err) => {
            return UiSnapshotResult::unavailable(
                format!("AT-SPI root registry unavailable ({err}); call screenshot instead."),
                started.elapsed().as_millis() as u64,
            );
        }
    };

    let apps = match root.get_children().await {
        Ok(list) => list,
        Err(err) => {
            return UiSnapshotResult::unavailable(
                format!("AT-SPI app list failed ({err}); call screenshot instead."),
                started.elapsed().as_millis() as u64,
            );
        }
    };

    let mut candidates: Vec<(RawWindowCandidate, String, String)> = Vec::new();
    let mut discovery_truncated = false;
    for app_ref in apps {
        if cancel.is_cancelled() {
            return UiSnapshotResult::unavailable(
                "ui_snapshot cancelled.",
                started.elapsed().as_millis() as u64,
            );
        }
        let Some(app_bus) = app_ref.name().map(|n| n.as_str().to_owned()) else {
            continue;
        };
        let app_path = app_ref.path().as_str().to_owned();
        let app_scan = async {
            let Some(app_proxy) = accessible_proxy(conn, &app_bus, &app_path).await else {
                return (Vec::new(), false);
            };
            let app_name = app_proxy.name().await.unwrap_or_default();
            let Ok(windows) = app_proxy.get_children().await else {
                return (Vec::new(), false);
            };
            let win_trunc = windows.len() > MAX_WINDOWS_PER_APP;
            let mut app_windows = Vec::new();
            for win_ref in windows.into_iter().take(MAX_WINDOWS_PER_APP) {
                if cancel.is_cancelled() {
                    break;
                }
                let Some(win_bus) = win_ref.name().map(|n| n.as_str().to_owned()) else {
                    continue;
                };
                let win_path = win_ref.path().as_str().to_owned();
                let Some(win_proxy) = accessible_proxy(conn, &win_bus, &win_path).await else {
                    continue;
                };
                let title = win_proxy.name().await.unwrap_or_default();
                let bounds = read_extents(conn, &win_bus, &win_path).await;
                let active = win_proxy
                    .get_state()
                    .await
                    .map(|s| s.contains(State::Active))
                    .unwrap_or(false);
                app_windows.push((
                    RawWindowCandidate {
                        app: app_name.clone(),
                        title,
                        bounds,
                        active,
                    },
                    win_bus,
                    win_path,
                ));
            }
            (app_windows, win_trunc)
        };
        if let Ok((app_windows, win_trunc)) =
            tokio::time::timeout(Duration::from_millis(PER_APP_A11Y_TIMEOUT_MS), app_scan).await
        {
            discovery_truncated |= win_trunc;
            candidates.extend(app_windows);
        }
    }

    let raw_windows: Vec<RawWindowCandidate> = candidates.iter().map(|(c, _, _)| c.clone()).collect();
    let Some(best_idx) = select_best_window(&raw_windows) else {
        return UiSnapshotResult::empty_tree(
            None,
            "screen_pixels",
            None,
            discovery_truncated,
            started.elapsed().as_millis() as u64,
            "No visible AT-SPI window found; call screenshot instead.",
        );
    };
    let (best_win, win_bus, win_path) = candidates.swap_remove(best_idx);

    let mut stack: Vec<(String, String, usize)> = vec![(win_bus, win_path, 0)];
    let mut walked = 0usize;
    let mut children_truncated = false;
    let mut raw_elements = Vec::new();

    while let Some((bus, path, depth)) = stack.pop() {
        if cancel.is_cancelled() || walked >= MAX_A11Y_WALK_NODES {
            break;
        }
        walked += 1;
        let Some(proxy) = accessible_proxy(conn, &bus, &path).await else {
            continue;
        };
        let role = proxy
            .get_role_name()
            .await
            .map(|r| normalize_role(&r))
            .unwrap_or(super::UiRole::Other);
        let name = proxy.name().await.unwrap_or_default();

        if depth > 0 && (role.is_interactive() || !name.trim().is_empty()) {
            let screen_bounds = read_extents(conn, &bus, &path).await;
            if screen_bounds.width > 0 && screen_bounds.height > 0 {
                let focused = proxy
                    .get_state()
                    .await
                    .map(|s| s.contains(State::Focused))
                    .unwrap_or(false);
                raw_elements.push(RawUiElement {
                    role,
                    name,
                    screen_bounds,
                    focused,
                });
            }
        }

        if depth < MAX_A11Y_WALK_DEPTH
            && let Ok(children) = proxy.get_children().await
        {
            if children.len() > MAX_CHILDREN_PER_NODE {
                children_truncated = true;
            }
            for child in children.into_iter().take(MAX_CHILDREN_PER_NODE).rev() {
                let Some(child_bus) = child.name().map(|n| n.as_str().to_owned()) else {
                    continue;
                };
                stack.push((
                    child_bus,
                    child.path().as_str().to_owned(),
                    depth + 1,
                ));
            }
        }
    }

    let (elements, truncated, coord_size, coord_space) =
        filter_and_project_elements(raw_elements, options, None);
    let window = Some(UiWindow {
        app: best_win.app,
        title: best_win.title,
        bounds: project_window_bounds(best_win.bounds, options.screen_size, coord_size),
    });
    let elapsed_ms = started.elapsed().as_millis() as u64;

    let all_truncated =
        truncated || discovery_truncated || children_truncated || walked >= MAX_A11Y_WALK_NODES;
    if elements.is_empty() {
        return UiSnapshotResult::empty_tree(
            window,
            coord_space,
            coord_size,
            all_truncated,
            elapsed_ms,
            "App exposed no accessible UI elements (common for games, canvases, or Chromium/Electron without accessibility flags); call screenshot instead.",
        );
    }

    UiSnapshotResult {
        status: UiSnapshotStatus::Ok,
        window,
        coord_space,
        coord_size,
        elements,
        truncated: all_truncated,
        elapsed_ms,
        hint: None,
    }
}

impl A11yBackend for AtspiBackend {
    fn snapshot<'a>(
        &'a self,
        options: &'a UiSnapshotOptions,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, UiSnapshotResult> {
        Box::pin(async move {
            let started = Instant::now();
            match tokio::time::timeout(
                Duration::from_millis(DEFAULT_A11Y_TIMEOUT_MS),
                run_snapshot(options, cancel),
            )
            .await
            {
                Ok(res) => res,
                Err(_) => UiSnapshotResult::unavailable(
                    "ui_snapshot timed out; call screenshot instead.",
                    started.elapsed().as_millis() as u64,
                ),
            }
        })
    }
}
