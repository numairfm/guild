use std::time::{Duration, Instant};

use atspi::AccessibilityConnection;
use atspi::CoordType;
use atspi::Interface;
use atspi::State;
use atspi::proxy::accessible::AccessibleProxy;
use atspi::proxy::action::ActionProxy;
use atspi::proxy::component::ComponentProxy;
use atspi::proxy::editable_text::EditableTextProxy;
use atspi::proxy::text::TextProxy;
use atspi::proxy::value::ValueProxy;
use atspi::zbus;

const MAX_READ_TEXT_CHARS: i32 = 4_096;
use futures_util::future::join_all;
use tokio_util::sync::CancellationToken;

use super::{
    A11yBackend, A11ySession, A11yTargetHandle, DEFAULT_A11Y_TIMEOUT_MS, MAX_A11Y_WALK_DEPTH,
    MAX_A11Y_WALK_NODES, MAX_CHILDREN_PER_NODE, MAX_WINDOWS_PER_APP, PER_APP_A11Y_TIMEOUT_MS,
    RawUiElement, RawWindowCandidate, UiActRequest, UiActResult, UiActionKind, UiSnapshotOptions,
    UiSnapshotResult, UiWindow, bounds_globally_reliable,
    filter_and_project_elements, normalize_role, project_window_bounds, select_best_window,
    summarize_visible_windows,
};
use crate::BoxFuture;
use crate::coords::RectPx;

/// Stateless, read-only + semantic-action Linux AT-SPI 2 backend.
///
/// Opens a short-lived D-Bus connection per call, holds zero persistent event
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
    let dest = zbus::names::BusName::try_from(bus_name.to_owned()).ok()?;
    let obj_path = zbus::zvariant::OwnedObjectPath::try_from(path.to_owned()).ok()?;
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
    let dest = zbus::names::BusName::try_from(bus_name.to_owned()).ok()?;
    let obj_path = zbus::zvariant::OwnedObjectPath::try_from(path.to_owned()).ok()?;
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

async fn action_proxy<'a>(
    conn: &'a zbus::Connection,
    bus_name: &'a str,
    path: &'a str,
) -> Option<ActionProxy<'a>> {
    let dest = zbus::names::BusName::try_from(bus_name.to_owned()).ok()?;
    let obj_path = zbus::zvariant::OwnedObjectPath::try_from(path.to_owned()).ok()?;
    ActionProxy::builder(conn)
        .destination(dest)
        .ok()?
        .path(obj_path)
        .ok()?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .ok()
}

async fn editable_text_proxy<'a>(
    conn: &'a zbus::Connection,
    bus_name: &'a str,
    path: &'a str,
) -> Option<EditableTextProxy<'a>> {
    let dest = zbus::names::BusName::try_from(bus_name.to_owned()).ok()?;
    let obj_path = zbus::zvariant::OwnedObjectPath::try_from(path.to_owned()).ok()?;
    EditableTextProxy::builder(conn)
        .destination(dest)
        .ok()?
        .path(obj_path)
        .ok()?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .ok()
}

async fn value_proxy<'a>(
    conn: &'a zbus::Connection,
    bus_name: &'a str,
    path: &'a str,
) -> Option<ValueProxy<'a>> {
    let dest = zbus::names::BusName::try_from(bus_name.to_owned()).ok()?;
    let obj_path = zbus::zvariant::OwnedObjectPath::try_from(path.to_owned()).ok()?;
    ValueProxy::builder(conn)
        .destination(dest)
        .ok()?
        .path(obj_path)
        .ok()?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .ok()
}

async fn text_proxy<'a>(
    conn: &'a zbus::Connection,
    bus_name: &'a str,
    path: &'a str,
) -> Option<TextProxy<'a>> {
    let dest = zbus::names::BusName::try_from(bus_name.to_owned()).ok()?;
    let obj_path = zbus::zvariant::OwnedObjectPath::try_from(path.to_owned()).ok()?;
    TextProxy::builder(conn)
        .destination(dest)
        .ok()?
        .path(obj_path)
        .ok()?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .ok()
}

async fn read_extents(
    conn: &zbus::Connection,
    bus_name: &str,
    path: &str,
    coord_type: CoordType,
) -> RectPx {
    let Some(comp) = component_proxy(conn, bus_name, path).await else {
        return RectPx {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
    };
    match comp.get_extents(coord_type).await {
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

pub(crate) fn pick_atspi_action_index(action_names: &[String], kind: UiActionKind) -> Option<i32> {
    if action_names.is_empty() {
        return None;
    }
    let lowered: Vec<String> = action_names
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    let find_any = |needles: &[&str]| -> Option<i32> {
        for needle in needles {
            if let Some(pos) = lowered.iter().position(|n| n == needle) {
                return i32::try_from(pos).ok();
            }
        }
        None
    };
    match kind {
        UiActionKind::Press => find_any(&["press", "click", "activate", "jump", "open"]),
        UiActionKind::Toggle => find_any(&["toggle", "press", "click", "activate"]),
        UiActionKind::Select => find_any(&["select", "choose", "activate", "click", "press"]),
        UiActionKind::Focus | UiActionKind::SetText | UiActionKind::SetValue => None,
    }
}

fn summarize_node_actions(
    action_names: &[String],
    focusable: bool,
    has_editable_text: bool,
    has_value: bool,
) -> Vec<UiActionKind> {
    let mut actions = Vec::new();
    if pick_atspi_action_index(action_names, UiActionKind::Press).is_some() {
        actions.push(UiActionKind::Press);
    }
    if action_names
        .iter()
        .any(|n| n.trim().eq_ignore_ascii_case("toggle"))
    {
        actions.push(UiActionKind::Toggle);
    }
    if pick_atspi_action_index(action_names, UiActionKind::Select).is_some() {
        actions.push(UiActionKind::Select);
    }
    if has_editable_text {
        actions.push(UiActionKind::SetText);
    }
    if has_value {
        actions.push(UiActionKind::SetValue);
    }
    if focusable {
        actions.push(UiActionKind::Focus);
    }
    actions
}

async fn run_snapshot(
    options: &UiSnapshotOptions,
    session: &mut A11ySession,
    cancel: &CancellationToken,
) -> UiSnapshotResult {
    let started = Instant::now();
    if cancel.is_cancelled() {
        session.clear();
        return UiSnapshotResult::unavailable("observe cancelled.", 0);
    }

    let a11y_conn = match AccessibilityConnection::new().await {
        Ok(c) => c,
        Err(err) => {
            session.clear();
            return UiSnapshotResult::unavailable(
                format!("AT-SPI bus unavailable ({err}); call see instead."),
                started.elapsed().as_millis() as u64,
            );
        }
    };
    let conn = a11y_conn.connection();
    let root = match a11y_conn.root_accessible_on_registry().await {
        Ok(r) => r,
        Err(err) => {
            session.clear();
            return UiSnapshotResult::unavailable(
                format!("AT-SPI root registry unavailable ({err}); call see instead."),
                started.elapsed().as_millis() as u64,
            );
        }
    };

    let apps = match root.get_children().await {
        Ok(list) => list,
        Err(err) => {
            session.clear();
            return UiSnapshotResult::unavailable(
                format!("AT-SPI app list failed ({err}); call see instead."),
                started.elapsed().as_millis() as u64,
            );
        }
    };

    // Scan registered apps in parallel with a strict per-app timeout so one hung
    // peer (common on real desktops) cannot stall discovery.
    let app_futs = apps.into_iter().map(|app_ref| async move {
        if cancel.is_cancelled() {
            return (Vec::new(), false);
        }
        let Some(app_bus) = app_ref.name().map(|n| n.as_str().to_owned()) else {
            return (Vec::new(), false);
        };
        let app_path = app_ref.path().as_str().to_owned();
        let scan = async {
            let Some(app_proxy) = accessible_proxy(conn, &app_bus, &app_path).await else {
                return (Vec::new(), false);
            };
            let app_name = app_proxy.name().await.unwrap_or_default();
            let Ok(windows) = app_proxy.get_children().await else {
                return (Vec::new(), false);
            };
            let win_trunc = windows.len() > MAX_WINDOWS_PER_APP;
            let mut found = Vec::new();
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
                let state = match win_proxy.get_state().await {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                let showing = state.contains(State::Showing);
                let visible = state.contains(State::Visible);
                let enabled_sensitive =
                    state.contains(State::Enabled) && state.contains(State::Sensitive);
                if !(showing && visible) && !enabled_sensitive {
                    continue;
                }
                let active = state.contains(State::Active);
                let title = win_proxy.name().await.unwrap_or_default();
                let role = win_proxy.get_role_name().await.unwrap_or_default();
                let screen_bounds = read_extents(conn, &win_bus, &win_path, CoordType::Screen).await;
                let window_bounds = read_extents(conn, &win_bus, &win_path, CoordType::Window).await;
                found.push((
                    RawWindowCandidate {
                        app: app_name.clone(),
                        title,
                        role,
                        screen_bounds,
                        window_bounds,
                        active,
                        showing,
                        visible,
                    },
                    win_bus,
                    win_path,
                ));
            }
            (found, win_trunc)
        };
        tokio::time::timeout(Duration::from_millis(PER_APP_A11Y_TIMEOUT_MS), scan)
            .await
            .unwrap_or_else(|_| (Vec::new(), false))
    });

    let results = join_all(app_futs).await;
    let mut candidates: Vec<(RawWindowCandidate, String, String)> = Vec::new();
    let mut discovery_truncated = false;
    for (wins, trunc) in results {
        discovery_truncated |= trunc;
        candidates.extend(wins);
    }

    let raw_windows: Vec<RawWindowCandidate> =
        candidates.iter().map(|(c, _, _)| c.clone()).collect();
    let visible_summary = summarize_visible_windows(&raw_windows);
    let Some(best_idx) = select_best_window(&raw_windows, options.app.as_deref()) else {
        let snapshot_id = session.record_snapshot(Vec::new());
        let hint = if let Some(ref app) = options.app {
            format!(
                "No visible AT-SPI window matched app '{app}'. Check windows[] or call see."
            )
        } else {
            "No visible AT-SPI window found; call see instead.".into()
        };
        return UiSnapshotResult::empty_tree(
            snapshot_id,
            None,
            visible_summary,
            "none",
            None,
            discovery_truncated,
            started.elapsed().as_millis() as u64,
            hint,
        );
    };
    let (best_win, win_bus, win_path) = candidates.swap_remove(best_idx);
    let win_path_key = win_path.clone();
    let bounds_reliable = bounds_globally_reliable(
        best_win.screen_bounds,
        best_win.window_bounds,
        options.screen_size,
    );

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
        let state = proxy.get_state().await.ok();
        if depth > 0
            && best_win.showing
            && let Some(ref st) = state
            && !st.contains(State::Showing)
        {
            continue;
        }
        let role = proxy
            .get_role_name()
            .await
            .map(|r| normalize_role(&r))
            .unwrap_or(super::UiRole::Other);
        let name = proxy.name().await.unwrap_or_default();

        if depth > 0 && (role.is_interactive() || !name.trim().is_empty()) {
            let ifaces = proxy.get_interfaces().await.ok();
            let has_action = ifaces
                .as_ref()
                .is_some_and(|s| s.contains(Interface::Action));
            let has_editable = ifaces
                .as_ref()
                .is_some_and(|s| s.contains(Interface::EditableText));
            let has_component = ifaces
                .as_ref()
                .is_some_and(|s| s.contains(Interface::Component));
            let has_value = ifaces
                .as_ref()
                .is_some_and(|s| s.contains(Interface::Value));
            let has_text = ifaces
                .as_ref()
                .is_some_and(|s| s.contains(Interface::Text));

            let action_names = if has_action {
                if let Some(ap) = action_proxy(conn, &bus, &path).await {
                    ap.get_actions()
                        .await
                        .map(|list| list.into_iter().map(|a| a.name).collect::<Vec<_>>())
                        .unwrap_or_default()
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            let focusable = has_component
                && state
                    .as_ref()
                    .is_some_and(|s| s.contains(State::Focusable));
            let actions =
                summarize_node_actions(&action_names, focusable, has_editable, has_value);
            let value = if has_value {
                if let Some(vp) = value_proxy(conn, &bus, &path).await {
                    vp.current_value().await.ok().map(|v| {
                        if v.fract() == 0.0 {
                            format!("{v:.0}")
                        } else {
                            format!("{v}")
                        }
                    })
                } else {
                    None
                }
            } else if has_text && (has_editable || role == super::UiRole::Input) {
                if let Some(tp) = text_proxy(conn, &bus, &path).await {
                    match tp.character_count().await {
                        Ok(count) if count > 0 => tp
                            .get_text(0, count.min(MAX_READ_TEXT_CHARS))
                            .await
                            .ok(),
                        Ok(_) => Some(String::new()),
                        Err(_) => None,
                    }
                } else {
                    None
                }
            } else {
                None
            };
            let checked = if matches!(
                role,
                super::UiRole::Checkbox | super::UiRole::Toggle | super::UiRole::Radio
            ) {
                state.as_ref().map(|s| s.contains(State::Checked))
            } else {
                None
            };
            let selected = if matches!(
                role,
                super::UiRole::Tab | super::UiRole::ListItem | super::UiRole::Radio
            ) {
                state.as_ref().map(|s| s.contains(State::Selected))
            } else {
                None
            };
            let expanded = state.as_ref().and_then(|s| {
                if s.contains(State::Expandable) || s.contains(State::Expanded) {
                    Some(s.contains(State::Expanded))
                } else {
                    None
                }
            });
            let enabled = state
                .as_ref()
                .is_none_or(|s| s.contains(State::Enabled) && s.contains(State::Sensitive));
            let screen_bounds = if has_component && bounds_reliable {
                read_extents(conn, &bus, &path, CoordType::Screen).await
            } else {
                RectPx {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 0,
                }
            };
            let focused = state
                .as_ref()
                .is_some_and(|s| s.contains(State::Focused));
            if !actions.is_empty()
                || value.is_some()
                || (screen_bounds.width > 0 && screen_bounds.height > 0)
            {
                raw_elements.push(RawUiElement {
                    role,
                    name,
                    depth: depth.min(u8::MAX as usize) as u8,
                    screen_bounds,
                    actions,
                    value,
                    checked,
                    selected,
                    expanded,
                    enabled,
                    focused,
                    handle: A11yTargetHandle::LinuxAtspi {
                        bus_name: bus.clone(),
                        object_path: path.clone(),
                    },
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

    let filtered = filter_and_project_elements(raw_elements, options, None, bounds_reliable);
    let window_key = Some((best_win.app.clone(), best_win.title.clone(), win_path_key));
    let raw_handles: Vec<A11yTargetHandle> =
        filtered.handles.into_iter().map(|(_, h)| h).collect();
    let (snapshot_id, assigned_elements, diff) = session.record_observe(
        window_key,
        options.query.as_deref(),
        filtered.elements,
        raw_handles,
        options.full,
    );
    session.set_last_app_filter(options.app.clone());
    let window = Some(UiWindow {
        app: best_win.app,
        title: best_win.title,
        bounds: project_window_bounds(
            best_win.screen_bounds,
            options.screen_size,
            filtered.coord_size,
            bounds_reliable,
        ),
    });
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let all_truncated = filtered.truncated
        || discovery_truncated
        || children_truncated
        || walked >= MAX_A11Y_WALK_NODES;

    if assigned_elements.is_empty() {
        return UiSnapshotResult::empty_tree(
            snapshot_id,
            window,
            visible_summary,
            filtered.coord_space,
            filtered.coord_size,
            all_truncated,
            elapsed_ms,
            "App exposed no accessible UI elements (common for Chromium/Electron without --force-renderer-accessibility, games, or canvases); check windows[] or call see instead.",
        );
    }

    let hint = if !bounds_reliable {
        Some(
            "Floating Wayland window bounds omitted; use semantic steps in act or plan to interact."
                .into(),
        )
    } else {
        None
    };

    UiSnapshotResult::from_observe(
        snapshot_id,
        window,
        visible_summary,
        filtered.coord_space,
        filtered.coord_size,
        assigned_elements,
        diff,
        all_truncated,
        elapsed_ms,
        hint,
    )
}

async fn run_act(
    req: &UiActRequest,
    handle: &A11yTargetHandle,
    cancel: &CancellationToken,
) -> UiActResult {
    let started = Instant::now();
    if cancel.is_cancelled() {
        return UiActResult::unavailable(
            &req.ref_id,
            req.action,
            "semantic action cancelled.",
            0,
        );
    }
    let A11yTargetHandle::LinuxAtspi {
        bus_name,
        object_path,
    } = handle
    else {
        return UiActResult::failed(
            &req.ref_id,
            req.action,
            "target handle does not belong to Linux AT-SPI backend",
            started.elapsed().as_millis() as u64,
        );
    };

    let a11y_conn = match AccessibilityConnection::new().await {
        Ok(c) => c,
        Err(err) => {
            return UiActResult::unavailable(
                &req.ref_id,
                req.action,
                format!("AT-SPI bus unavailable: {err}"),
                started.elapsed().as_millis() as u64,
            );
        }
    };
    let conn = a11y_conn.connection();

    match req.action {
        UiActionKind::Press | UiActionKind::Toggle | UiActionKind::Select => {
            let Some(proxy) = action_proxy(conn, bus_name, object_path).await else {
                return UiActResult::failed(
                    &req.ref_id,
                    req.action,
                    "failed to bind AT-SPI Action interface on target element",
                    started.elapsed().as_millis() as u64,
                );
            };
            let actions = match proxy.get_actions().await {
                Ok(list) => list,
                Err(err) => {
                    return UiActResult::failed(
                        &req.ref_id,
                        req.action,
                        format!("AT-SPI get_actions failed (element may have vanished): {err}"),
                        started.elapsed().as_millis() as u64,
                    );
                }
            };
            let names: Vec<String> = actions.into_iter().map(|a| a.name).collect();
            let Some(idx) = pick_atspi_action_index(&names, req.action) else {
                return UiActResult::unsupported(
                    &req.ref_id,
                    req.action,
                    format!(
                        "element exposes actions {:?}, none matching '{}'",
                        names,
                        req.action.as_str()
                    ),
                    started.elapsed().as_millis() as u64,
                );
            };
            match proxy.do_action(idx).await {
                Ok(true) => {
                    UiActResult::ok(&req.ref_id, req.action, started.elapsed().as_millis() as u64)
                }
                Ok(false) => UiActResult::failed(
                    &req.ref_id,
                    req.action,
                    "AT-SPI do_action returned false",
                    started.elapsed().as_millis() as u64,
                ),
                Err(err) => UiActResult::failed(
                    &req.ref_id,
                    req.action,
                    format!("AT-SPI do_action failed: {err}"),
                    started.elapsed().as_millis() as u64,
                ),
            }
        }
        UiActionKind::Focus => {
            let Some(proxy) = component_proxy(conn, bus_name, object_path).await else {
                return UiActResult::unsupported(
                    &req.ref_id,
                    req.action,
                    "element does not support AT-SPI Component interface",
                    started.elapsed().as_millis() as u64,
                );
            };
            match proxy.grab_focus().await {
                Ok(true) => {
                    UiActResult::ok(&req.ref_id, req.action, started.elapsed().as_millis() as u64)
                }
                Ok(false) => UiActResult::failed(
                    &req.ref_id,
                    req.action,
                    "AT-SPI grab_focus returned false",
                    started.elapsed().as_millis() as u64,
                ),
                Err(err) => UiActResult::failed(
                    &req.ref_id,
                    req.action,
                    format!("AT-SPI grab_focus failed: {err}"),
                    started.elapsed().as_millis() as u64,
                ),
            }
        }
        UiActionKind::SetText => {
            let text = req.text.as_deref().unwrap_or("");
            if let Some(comp) = component_proxy(conn, bus_name, object_path).await {
                let _ = comp.grab_focus().await;
            }
            let Some(proxy) = editable_text_proxy(conn, bus_name, object_path).await else {
                return UiActResult::unsupported(
                    &req.ref_id,
                    req.action,
                    "element does not support AT-SPI EditableText interface",
                    started.elapsed().as_millis() as u64,
                );
            };
            match proxy.set_text_contents(text).await {
                Ok(true) => {
                    UiActResult::ok(&req.ref_id, req.action, started.elapsed().as_millis() as u64)
                }
                Ok(false) => UiActResult::failed(
                    &req.ref_id,
                    req.action,
                    "AT-SPI set_text_contents returned false",
                    started.elapsed().as_millis() as u64,
                ),
                Err(err) => UiActResult::failed(
                    &req.ref_id,
                    req.action,
                    format!("AT-SPI set_text_contents failed: {err}"),
                    started.elapsed().as_millis() as u64,
                ),
            }
        }
        UiActionKind::SetValue => {
            let raw = req.text.as_deref().unwrap_or("");
            let Ok(num) = raw.trim().parse::<f64>() else {
                return UiActResult::failed(
                    &req.ref_id,
                    req.action,
                    format!("set_value requires a numeric string, got '{raw}'"),
                    started.elapsed().as_millis() as u64,
                );
            };
            if !num.is_finite() {
                return UiActResult::failed(
                    &req.ref_id,
                    req.action,
                    format!("set_value requires a finite number, got '{raw}'"),
                    started.elapsed().as_millis() as u64,
                );
            }
            let Some(proxy) = value_proxy(conn, bus_name, object_path).await else {
                return UiActResult::unsupported(
                    &req.ref_id,
                    req.action,
                    "element does not support AT-SPI Value interface",
                    started.elapsed().as_millis() as u64,
                );
            };
            match proxy.set_current_value(num).await {
                Ok(()) => {
                    UiActResult::ok(&req.ref_id, req.action, started.elapsed().as_millis() as u64)
                }
                Err(err) => UiActResult::failed(
                    &req.ref_id,
                    req.action,
                    format!("AT-SPI set_current_value failed: {err}"),
                    started.elapsed().as_millis() as u64,
                ),
            }
        }
    }
}

impl A11yBackend for AtspiBackend {
    fn snapshot<'a>(
        &'a self,
        options: &'a UiSnapshotOptions,
        session: &'a mut A11ySession,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, UiSnapshotResult> {
        Box::pin(async move {
            let started = Instant::now();
            match tokio::time::timeout(
                Duration::from_millis(DEFAULT_A11Y_TIMEOUT_MS),
                run_snapshot(options, session, cancel),
            )
            .await
            {
                Ok(res) => res,
                Err(_) => {
                    session.clear();
                    UiSnapshotResult::unavailable(
                        "observe timed out; call see instead.",
                        started.elapsed().as_millis() as u64,
                    )
                }
            }
        })
    }

    fn act<'a>(
        &'a self,
        req: &'a UiActRequest,
        session: &'a A11ySession,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, UiActResult> {
        Box::pin(async move {
            let started = Instant::now();
            let Some(handle) = session.resolve_ref_checked(&req.ref_id, req.snapshot_id).cloned()
            else {
                return UiActResult::stale_ref(&req.ref_id, req.action, 0);
            };
            match tokio::time::timeout(
                Duration::from_millis(DEFAULT_A11Y_TIMEOUT_MS),
                run_act(req, &handle, cancel),
            )
            .await
            {
                Ok(res) => res,
                Err(_) => UiActResult::unavailable(
                    &req.ref_id,
                    req.action,
                    "semantic action timed out.",
                    started.elapsed().as_millis() as u64,
                ),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_best_atspi_action_index_for_press_and_toggle() {
        let names = vec!["Toggle".into(), "Press".into(), "Set Focus".into()];
        assert_eq!(pick_atspi_action_index(&names, UiActionKind::Toggle), Some(0));
        assert_eq!(pick_atspi_action_index(&names, UiActionKind::Press), Some(1));

        let custom = vec!["Jump".into()];
        assert_eq!(pick_atspi_action_index(&custom, UiActionKind::Press), Some(0));
        assert_eq!(pick_atspi_action_index(&custom, UiActionKind::Toggle), None);
        assert_eq!(pick_atspi_action_index(&[], UiActionKind::Press), None);
    }
}
