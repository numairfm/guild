#[cfg(target_os = "linux")]
pub mod linux;

use std::time::Instant;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::BoxFuture;
use crate::coords::{RectPx, encoded_size_for_screen, screen_rect_to_image};
use crate::hands::DEFAULT_HANDS_MAX_WIDTH_PX;

pub const DEFAULT_UI_SNAPSHOT_MAX_ELEMENTS: usize = 120;
pub const MAX_UI_SNAPSHOT_ELEMENTS: usize = 250;
pub const DEFAULT_A11Y_TIMEOUT_MS: u64 = 1_500;
pub const PER_APP_A11Y_TIMEOUT_MS: u64 = 250;
pub const MAX_A11Y_WALK_NODES: usize = 1_500;
pub const MAX_A11Y_WALK_DEPTH: usize = 14;
pub const MAX_WINDOWS_PER_APP: usize = 16;
pub const MAX_CHILDREN_PER_NODE: usize = 60;
pub const MIN_ACTIVE_WINDOW_W: i32 = 120;
pub const MIN_ACTIVE_WINDOW_H: i32 = 80;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiSnapshotStatus {
    Ok,
    EmptyTree,
    Unavailable,
}

/// Canonical cross-platform role names exposed to agents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiRole {
    Button,
    Toggle,
    Checkbox,
    Radio,
    ComboBox,
    Input,
    Link,
    MenuItem,
    Menu,
    Tab,
    ListItem,
    Slider,
    SpinButton,
    Text,
    Other,
}

impl UiRole {
    pub fn is_interactive(self) -> bool {
        !matches!(self, UiRole::Text | UiRole::Other)
    }

    /// Canonical `snake_case` name matching serde serialization.
    pub fn as_str(self) -> &'static str {
        match self {
            UiRole::Button => "button",
            UiRole::Toggle => "toggle",
            UiRole::Checkbox => "checkbox",
            UiRole::Radio => "radio",
            UiRole::ComboBox => "combo_box",
            UiRole::Input => "input",
            UiRole::Link => "link",
            UiRole::MenuItem => "menu_item",
            UiRole::Menu => "menu",
            UiRole::Tab => "tab",
            UiRole::ListItem => "list_item",
            UiRole::Slider => "slider",
            UiRole::SpinButton => "spin_button",
            UiRole::Text => "text",
            UiRole::Other => "other",
        }
    }
}

/// Normalizes an AT-SPI / OS role name string into a canonical `UiRole`.
pub fn normalize_role(raw: &str) -> UiRole {
    match raw.trim().to_ascii_lowercase().as_str() {
        "push button" | "button" => UiRole::Button,
        "toggle button" | "toggle" => UiRole::Toggle,
        "check box" | "checkbox" | "check menu item" => UiRole::Checkbox,
        "radio button" | "radio" | "radio menu item" => UiRole::Radio,
        "combo box" | "combobox" | "combo_box" => UiRole::ComboBox,
        "entry" | "password text" | "text box" | "textbox" | "input" | "search box" => {
            UiRole::Input
        }
        "link" | "hyperlink" => UiRole::Link,
        "menu item" | "menuitem" | "menu_item" => UiRole::MenuItem,
        "menu" | "popup menu" => UiRole::Menu,
        "page tab" | "tab" => UiRole::Tab,
        "list item" | "listitem" | "list_item" | "tree item" => UiRole::ListItem,
        "slider" => UiRole::Slider,
        "spin button" | "spinbutton" | "spin_button" => UiRole::SpinButton,
        "text" | "label" | "static" | "heading" => UiRole::Text,
        _ => UiRole::Other,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiWindow {
    pub app: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<RectPx>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiElement {
    pub role: UiRole,
    pub name: String,
    pub bounds: RectPx,
    #[serde(skip_serializing_if = "std::ops::Not::not", default)]
    pub focused: bool,
}

/// Raw OS-reported candidate window before selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawWindowCandidate {
    pub app: String,
    pub title: String,
    pub bounds: RectPx,
    pub active: bool,
}

/// Raw OS-reported element before filtering, query matching, and coordinate projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawUiElement {
    pub role: UiRole,
    pub name: String,
    pub screen_bounds: RectPx,
    pub focused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiSnapshotResult {
    pub status: UiSnapshotStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<UiWindow>,
    pub coord_space: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coord_size: Option<(u32, u32)>,
    pub elements: Vec<UiElement>,
    pub truncated: bool,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl UiSnapshotResult {
    pub fn unavailable(hint: impl Into<String>, elapsed_ms: u64) -> Self {
        Self {
            status: UiSnapshotStatus::Unavailable,
            window: None,
            coord_space: "screen_pixels",
            coord_size: None,
            elements: Vec::new(),
            truncated: false,
            elapsed_ms,
            hint: Some(hint.into()),
        }
    }

    pub fn empty_tree(
        window: Option<UiWindow>,
        coord_space: &'static str,
        coord_size: Option<(u32, u32)>,
        truncated: bool,
        elapsed_ms: u64,
        hint: impl Into<String>,
    ) -> Self {
        Self {
            status: UiSnapshotStatus::EmptyTree,
            window,
            coord_space,
            coord_size,
            elements: Vec::new(),
            truncated,
            elapsed_ms,
            hint: Some(hint.into()),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct UiSnapshotOptions {
    pub query: Option<String>,
    pub max_elements: usize,
    pub screen_size: Option<(u32, u32)>,
    pub encoded_size: Option<(u32, u32)>,
    pub max_width_px: u32,
}

impl UiSnapshotOptions {
    pub fn effective_max_elements(&self) -> usize {
        if self.max_elements == 0 {
            DEFAULT_UI_SNAPSHOT_MAX_ELEMENTS
        } else {
            self.max_elements.min(MAX_UI_SNAPSHOT_ELEMENTS)
        }
    }

    pub fn effective_max_width_px(&self) -> u32 {
        if self.max_width_px == 0 {
            DEFAULT_HANDS_MAX_WIDTH_PX
        } else {
            self.max_width_px
        }
    }
}

/// Cross-platform read-only accessibility backend seam.
pub trait A11yBackend: Send + Sync {
    fn snapshot<'a>(
        &'a self,
        options: &'a UiSnapshotOptions,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, UiSnapshotResult>;
}

/// Selects the best target window from OS candidates.
///
/// On KDE Wayland, small helper windows (such as `plasma-keyboard`) can report
/// `active=true` even when a real application window is visible. Selection prefers:
/// 1. Largest visible active window at least `120x80`
/// 2. Largest visible window at least `120x80`
/// 3. Largest visible window
pub fn select_best_window(candidates: &[RawWindowCandidate]) -> Option<usize> {
    let area = |c: &RawWindowCandidate| -> i64 {
        (c.bounds.width.max(0) as i64) * (c.bounds.height.max(0) as i64)
    };
    let visible = |c: &RawWindowCandidate| c.bounds.width > 0 && c.bounds.height > 0;
    let substantial = |c: &RawWindowCandidate| {
        c.bounds.width >= MIN_ACTIVE_WINDOW_W && c.bounds.height >= MIN_ACTIVE_WINDOW_H
    };

    candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| visible(c) && c.active && substantial(c))
        .max_by_key(|(_, c)| area(c))
        .or_else(|| {
            candidates
                .iter()
                .enumerate()
                .filter(|(_, c)| visible(c) && substantial(c))
                .max_by_key(|(_, c)| area(c))
        })
        .or_else(|| {
            candidates
                .iter()
                .enumerate()
                .filter(|(_, c)| visible(c))
                .max_by_key(|(_, c)| area(c))
        })
        .map(|(idx, _)| idx)
}

/// Projects raw window bounds into `image_pixels` when `screen_size` and `encoded_size`
/// are known (returning `None` if off-screen), or leaves raw screen bounds when unscaled.
pub fn project_window_bounds(
    bounds: RectPx,
    screen_size: Option<(u32, u32)>,
    encoded_size: Option<(u32, u32)>,
) -> Option<RectPx> {
    match (screen_size, encoded_size) {
        (Some(ss), Some(es)) => screen_rect_to_image(bounds, ss, es),
        _ => Some(bounds),
    }
}

/// Filters raw elements to visible, meaningful controls matching `query`,
/// projects bounds into `image_pixels` when display dimensions are known
/// (otherwise returns `coord_space = "screen_pixels"`), and caps at `max_elements`.
pub fn filter_and_project_elements(
    raw: Vec<RawUiElement>,
    options: &UiSnapshotOptions,
    inferred_screen_size: Option<(u32, u32)>,
) -> (Vec<UiElement>, bool, Option<(u32, u32)>, &'static str) {
    let screen_size = options.screen_size.or(inferred_screen_size);
    let (encoded_size, coord_space) = match screen_size {
        Some(ss) => {
            let es = options
                .encoded_size
                .unwrap_or_else(|| encoded_size_for_screen(ss, options.effective_max_width_px()));
            (Some(es), "image_pixels")
        }
        None => (None, "screen_pixels"),
    };
    let max_elements = options.effective_max_elements();
    let query_lower = options
        .query
        .as_deref()
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(str::to_lowercase);

    let mut out = Vec::new();
    let mut truncated = false;

    for el in raw {
        let trimmed_name = el.name.trim();
        let keep_role = el.role.is_interactive() || !trimmed_name.is_empty();
        if !keep_role {
            continue;
        }
        if el.screen_bounds.width <= 0 || el.screen_bounds.height <= 0 {
            continue;
        }
        if let Some(ref q) = query_lower {
            let role_label = el.role.as_str();
            let hay_name = trimmed_name.to_lowercase();
            if !hay_name.contains(q) && !role_label.contains(q) {
                continue;
            }
        }
        let bounds = match (screen_size, encoded_size) {
            (Some(ss), Some(es)) => match screen_rect_to_image(el.screen_bounds, ss, es) {
                Some(r) => r,
                None => continue,
            },
            _ => el.screen_bounds,
        };

        if out.len() >= max_elements {
            truncated = true;
            break;
        }
        out.push(UiElement {
            role: el.role,
            name: trimmed_name.to_owned(),
            bounds,
            focused: el.focused,
        });
    }

    (out, truncated, encoded_size, coord_space)
}

/// Returns the default platform accessibility backend.
pub fn default_a11y_backend() -> Box<dyn A11yBackend> {
    #[cfg(target_os = "linux")]
    {
        Box::new(linux::AtspiBackend::new())
    }
    #[cfg(not(target_os = "linux"))]
    {
        Box::new(UnsupportedA11yBackend)
    }
}

#[cfg(not(target_os = "linux"))]
pub struct UnsupportedA11yBackend;

#[cfg(not(target_os = "linux"))]
impl A11yBackend for UnsupportedA11yBackend {
    fn snapshot<'a>(
        &'a self,
        _options: &'a UiSnapshotOptions,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, UiSnapshotResult> {
        Box::pin(async {
            UiSnapshotResult::unavailable(
                "Accessibility tree snapshots are not implemented on this OS; call screenshot instead.",
                0,
            )
        })
    }
}

/// Deterministic mock backend for unit and MCP tests.
#[derive(Debug, Clone)]
pub struct MockA11yBackend {
    pub window: Option<RawWindowCandidate>,
    pub elements: Vec<RawUiElement>,
    pub screen_size: Option<(u32, u32)>,
}

impl MockA11yBackend {
    pub fn new(
        window: Option<RawWindowCandidate>,
        elements: Vec<RawUiElement>,
        screen_size: Option<(u32, u32)>,
    ) -> Self {
        Self {
            window,
            elements,
            screen_size,
        }
    }
}

impl A11yBackend for MockA11yBackend {
    fn snapshot<'a>(
        &'a self,
        options: &'a UiSnapshotOptions,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, UiSnapshotResult> {
        Box::pin(async move {
            let started = Instant::now();
            if cancel.is_cancelled() {
                return UiSnapshotResult::unavailable(
                    "ui_snapshot cancelled.",
                    started.elapsed().as_millis() as u64,
                );
            }
            let (elements, truncated, coord_size, coord_space) =
                filter_and_project_elements(self.elements.clone(), options, self.screen_size);
            let eff_screen_size = options.screen_size.or(self.screen_size);
            let window = self.window.as_ref().map(|w| UiWindow {
                app: w.app.clone(),
                title: w.title.clone(),
                bounds: project_window_bounds(w.bounds, eff_screen_size, coord_size),
            });
            let elapsed_ms = started.elapsed().as_millis() as u64;
            if elements.is_empty() {
                return UiSnapshotResult::empty_tree(
                    window,
                    coord_space,
                    coord_size,
                    truncated,
                    elapsed_ms,
                    "App exposed no matching UI elements; call screenshot instead.",
                );
            }
            UiSnapshotResult {
                status: UiSnapshotStatus::Ok,
                window,
                coord_space,
                coord_size,
                elements,
                truncated,
                elapsed_ms,
                hint: None,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, width: i32, height: i32) -> RectPx {
        RectPx {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn select_best_window_ignores_tiny_active_helper() {
        let candidates = vec![
            RawWindowCandidate {
                app: "plasma-keyboard".into(),
                title: "".into(),
                bounds: rect(0, 0, 100, 50),
                active: true,
            },
            RawWindowCandidate {
                app: "orca-ide".into(),
                title: "Orca".into(),
                bounds: rect(0, 0, 1920, 1034),
                active: true,
            },
        ];
        assert_eq!(select_best_window(&candidates), Some(1));
    }

    #[test]
    fn select_best_window_falls_back_to_largest_visible() {
        let candidates = vec![
            RawWindowCandidate {
                app: "hidden".into(),
                title: "".into(),
                bounds: rect(0, 0, 0, 0),
                active: true,
            },
            RawWindowCandidate {
                app: "small".into(),
                title: "Small".into(),
                bounds: rect(0, 0, 300, 200),
                active: false,
            },
            RawWindowCandidate {
                app: "main".into(),
                title: "Main".into(),
                bounds: rect(0, 0, 1280, 800),
                active: false,
            },
        ];
        assert_eq!(select_best_window(&candidates), Some(2));
    }

    #[test]
    fn filter_and_project_drops_zero_bounds_scales_coords_and_truncates() {
        let raw = vec![
            RawUiElement {
                role: UiRole::Button,
                name: "Zero".into(),
                screen_bounds: rect(0, 0, 0, 0),
                focused: false,
            },
            RawUiElement {
                role: UiRole::Button,
                name: "Save".into(),
                screen_bounds: rect(960, 540, 150, 60),
                focused: true,
            },
            RawUiElement {
                role: UiRole::Input,
                name: "Search".into(),
                screen_bounds: rect(150, 60, 300, 30),
                focused: false,
            },
        ];
        let opts = UiSnapshotOptions {
            query: None,
            max_elements: 1,
            screen_size: Some((1920, 1080)),
            encoded_size: Some((1280, 720)),
            max_width_px: 1280,
        };
        let (els, truncated, coord_size, coord_space) = filter_and_project_elements(raw, &opts, None);
        assert_eq!(coord_space, "image_pixels");
        assert_eq!(coord_size, Some((1280, 720)));
        assert!(truncated);
        assert_eq!(els.len(), 1);
        assert_eq!(els[0].name, "Save");
        assert_eq!(els[0].bounds, rect(640, 360, 100, 40));
        assert!(els[0].focused);
    }

    #[test]
    fn filter_and_project_filters_by_query_case_insensitive() {
        let raw = vec![
            RawUiElement {
                role: UiRole::Button,
                name: "Download ZIP".into(),
                screen_bounds: rect(100, 100, 120, 40),
                focused: false,
            },
            RawUiElement {
                role: UiRole::Input,
                name: "Search".into(),
                screen_bounds: rect(10, 10, 200, 30),
                focused: false,
            },
        ];
        let opts = UiSnapshotOptions {
            query: Some("zip".into()),
            max_elements: 120,
            screen_size: Some((1280, 720)),
            encoded_size: Some((1280, 720)),
            max_width_px: 1280,
        };
        let (els, truncated, _, _) = filter_and_project_elements(raw, &opts, None);
        assert!(!truncated);
        assert_eq!(els.len(), 1);
        assert_eq!(els[0].name, "Download ZIP");
    }

    #[test]
    fn filter_and_project_matches_snake_case_roles_and_unicode_case() {
        let raw = vec![
            RawUiElement {
                role: UiRole::MenuItem,
                name: "Copy".into(),
                screen_bounds: rect(10, 10, 80, 24),
                focused: false,
            },
            RawUiElement {
                role: UiRole::ComboBox,
                name: "Language".into(),
                screen_bounds: rect(10, 40, 120, 28),
                focused: false,
            },
            RawUiElement {
                role: UiRole::Button,
                name: "Übersicht".into(),
                screen_bounds: rect(10, 80, 100, 30),
                focused: false,
            },
        ];
        let base = UiSnapshotOptions {
            query: None,
            max_elements: 120,
            screen_size: None,
            encoded_size: None,
            max_width_px: 1280,
        };
        let (els, _, coord_size, coord_space) = filter_and_project_elements(raw.clone(), &base, None);
        assert_eq!(coord_space, "screen_pixels");
        assert_eq!(coord_size, None);
        assert_eq!(els.len(), 3);

        for (q, expected_name) in [
            ("menu_item", "Copy"),
            ("combo_box", "Language"),
            ("übersicht", "Übersicht"),
        ] {
            let mut opts = base.clone();
            opts.query = Some(q.into());
            let (matched, _, _, _) = filter_and_project_elements(raw.clone(), &opts, None);
            assert_eq!(matched.len(), 1, "expected 1 match for query '{q}'");
            assert_eq!(matched[0].name, expected_name);
        }
        for q in ["combo_box", "menu_item", "list_item", "spin_button"] {
            assert_eq!(normalize_role(q).as_str(), q);
        }
        let mismatched = UiSnapshotOptions {
            query: None,
            max_elements: 120,
            screen_size: None,
            encoded_size: Some((1280, 720)),
            max_width_px: 1280,
        };
        let (_, _, m_size, m_space) = filter_and_project_elements(raw, &mismatched, None);
        assert_eq!(m_space, "screen_pixels");
        assert_eq!(m_size, None);
    }

    #[test]
    fn select_best_window_prefers_large_inactive_over_tiny_active_helper() {
        let candidates = vec![
            RawWindowCandidate {
                app: "plasma-keyboard".into(),
                title: "".into(),
                bounds: rect(0, 0, 100, 50),
                active: true,
            },
            RawWindowCandidate {
                app: "orca-ide".into(),
                title: "Orca".into(),
                bounds: rect(0, 0, 1920, 1034),
                active: false,
            },
        ];
        assert_eq!(select_best_window(&candidates), Some(1));
    }

    #[tokio::test]
    async fn mock_backend_returns_empty_tree_hint_when_no_elements() {
        let mock = MockA11yBackend::new(
            Some(RawWindowCandidate {
                app: "Chromium".into(),
                title: "".into(),
                bounds: rect(0, 0, 1280, 800),
                active: true,
            }),
            vec![],
            Some((1920, 1080)),
        );
        let res = mock
            .snapshot(&UiSnapshotOptions::default(), &CancellationToken::new())
            .await;
        assert_eq!(res.status, UiSnapshotStatus::EmptyTree);
        assert!(res.hint.as_deref().unwrap_or("").contains("screenshot"));
    }
}
