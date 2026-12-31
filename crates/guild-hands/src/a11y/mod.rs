#[cfg(target_os = "linux")]
pub mod linux;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::BoxFuture;
use crate::coords::{RectPx, encoded_size_for_screen, screen_rect_to_image};
use crate::hands::DEFAULT_HANDS_MAX_WIDTH_PX;

pub const DEFAULT_UI_SNAPSHOT_MAX_ELEMENTS: usize = 120;
pub const MAX_UI_SNAPSHOT_ELEMENTS: usize = 250;
pub const DEFAULT_A11Y_TIMEOUT_MS: u64 = 1_500;
pub const PER_APP_A11Y_TIMEOUT_MS: u64 = 200;
pub const MAX_A11Y_WALK_NODES: usize = 1_500;
pub const MAX_A11Y_WALK_DEPTH: usize = 14;
pub const MAX_WINDOWS_PER_APP: usize = 16;
pub const MAX_CHILDREN_PER_NODE: usize = 60;
pub const MAX_VISIBLE_WINDOWS_SUMMARY: usize = 10;
pub const MAX_UI_ACT_TEXT_BYTES: usize = 16_384;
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

/// Canonical semantic actions supported across Linux AT-SPI, Windows UIA, and macOS AX.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiActionKind {
    Press,
    Toggle,
    Select,
    Focus,
    SetText,
    SetValue,
}

impl UiActionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            UiActionKind::Press => "press",
            UiActionKind::Toggle => "toggle",
            UiActionKind::Select => "select",
            UiActionKind::Focus => "focus",
            UiActionKind::SetText => "set_text",
            UiActionKind::SetValue => "set_value",
        }
    }
}

fn is_true(v: &bool) -> bool {
    *v
}

fn is_zero_u8(v: &u8) -> bool {
    *v == 0
}

const GONE_REF_CACHE_CAP: usize = 512;

/// Plain serializable OS target handle stored in `A11ySession` between turns.
///
/// Never stores live D-Bus connections, COM objects, or event subscriptions.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum A11yTargetHandle {
    LinuxAtspi {
        bus_name: String,
        object_path: String,
    },
    Mock(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ElementSignature {
    role: UiRole,
    name: String,
    depth: u8,
    ordinal: u32,
}

#[derive(Debug, Clone, Default)]
struct StoredRef {
    handle: Option<A11yTargetHandle>,
    signature: Option<ElementSignature>,
}

/// Persistent ref table + snapshot mirror linking short IDs (`"e1"`, `"e2"`, ...)
/// from `observe` to plain OS target handles for semantic `act`/`plan` steps.
///
/// Reuses existing refs when an element keeps the same OS handle or structural
/// signature across re-renders (with a bounded `gone` cache), without holding
/// any persistent D-Bus subscriptions.
#[derive(Debug, Default)]
pub struct A11ySession {
    snapshot_id: u64,
    holder_id: Option<String>,
    window_key: Option<(String, String, String)>,
    last_query: Option<String>,
    last_app_filter: Option<String>,
    next_ref_num: u32,
    refs: HashMap<String, StoredRef>,
    by_handle: HashMap<A11yTargetHandle, String>,
    gone: VecDeque<(ElementSignature, String)>,
    last_elements: Vec<UiElement>,
}

impl A11ySession {
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears stored refs and mirror when a different worker/caller uses the session
    /// so cross-worker refs always fail cleanly with `stale_ref`.
    pub fn prepare_for_holder(&mut self, holder: &str) {
        if self.holder_id.as_deref() != Some(holder) {
            self.reset_mirror();
            self.holder_id = Some(holder.to_owned());
        }
    }

    fn reset_mirror(&mut self) {
        self.window_key = None;
        self.last_query = None;
        self.last_app_filter = None;
        self.next_ref_num = 0;
        self.refs.clear();
        self.by_handle.clear();
        self.gone.clear();
        self.last_elements.clear();
    }

    fn alloc_ref(&mut self) -> String {
        self.next_ref_num = self.next_ref_num.wrapping_add(1).max(1);
        format!("e{}", self.next_ref_num)
    }

    pub fn set_last_app_filter(&mut self, app: Option<String>) {
        self.last_app_filter = app;
    }

    pub fn last_app_filter(&self) -> Option<&str> {
        self.last_app_filter.as_deref()
    }

    /// Replaces the current ref table with handles from a fresh snapshot and
    /// returns the new monotonic `snapshot_id`.
    pub fn record_snapshot(&mut self, handles: Vec<(String, A11yTargetHandle)>) -> u64 {
        self.snapshot_id = self.snapshot_id.wrapping_add(1).max(1);
        self.reset_mirror();
        for (ref_id, handle) in handles {
            self.by_handle.insert(handle.clone(), ref_id.clone());
            self.refs.insert(
                ref_id,
                StoredRef {
                    handle: Some(handle),
                    signature: None,
                },
            );
        }
        self.snapshot_id
    }

    /// Records a snapshot with two-pass persistent handle + structural signature matching
    /// (handles first so a new handle can never steal a live handle's ref),
    /// returning `(snapshot_id, assigned_elements, diff_if_smaller)`.
    pub fn record_observe(
        &mut self,
        window_key: Option<(String, String, String)>,
        query: Option<&str>,
        mut elements: Vec<UiElement>,
        handles: Vec<A11yTargetHandle>,
        force_full: bool,
    ) -> (u64, Vec<UiElement>, Option<A11yDiff>) {
        self.snapshot_id = self.snapshot_id.wrapping_add(1).max(1);
        let norm_query = query
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(str::to_lowercase);
        let same_window = window_key.is_some()
            && self.window_key == window_key
            && self.last_query == norm_query;
        let prev_elements = if same_window {
            std::mem::take(&mut self.last_elements)
        } else {
            self.reset_mirror();
            self.window_key = window_key;
            self.last_query = norm_query;
            Vec::new()
        };

        let prev_by_handle = if same_window {
            std::mem::take(&mut self.by_handle)
        } else {
            HashMap::new()
        };
        let prev_refs = if same_window {
            std::mem::take(&mut self.refs)
        } else {
            HashMap::new()
        };

        let mut prev_by_sig: HashMap<ElementSignature, String> = HashMap::new();
        for (r, stored) in &prev_refs {
            if let Some(sig) = &stored.signature {
                prev_by_sig.entry(sig.clone()).or_insert_with(|| r.clone());
            }
        }

        let mut seen_ordinals: HashMap<(UiRole, String, u8), u32> = HashMap::new();
        let mut sigs: Vec<ElementSignature> = Vec::with_capacity(elements.len());
        for el in &elements {
            let ord_entry = seen_ordinals
                .entry((el.role, el.name.clone(), el.depth))
                .or_insert(0);
            let ordinal = *ord_entry;
            *ord_entry += 1;
            sigs.push(ElementSignature {
                role: el.role,
                name: el.name.clone(),
                depth: el.depth,
                ordinal,
            });
        }

        let mut used_refs: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut assigned: Vec<Option<String>> = vec![None; elements.len()];

        for (idx, handle) in handles.iter().enumerate() {
            if let Some(r) = prev_by_handle.get(handle)
                && used_refs.insert(r.clone())
            {
                assigned[idx] = Some(r.clone());
            }
        }

        let mut new_refs: HashMap<String, StoredRef> = HashMap::new();
        let mut new_by_handle: HashMap<A11yTargetHandle, String> = HashMap::new();
        for (((el, handle), sig), slot) in elements
            .iter_mut()
            .zip(handles)
            .zip(sigs)
            .zip(assigned)
        {
            let ref_id = match slot {
                Some(r) => r,
                None => {
                    let reused = prev_by_sig
                        .get(&sig)
                        .filter(|r| !used_refs.contains(*r))
                        .cloned()
                        .or_else(|| {
                            let pos = self
                                .gone
                                .iter()
                                .position(|(gs, gr)| *gs == sig && !used_refs.contains(gr))?;
                            self.gone.remove(pos).map(|(_, gr)| gr)
                        });
                    let r = reused.unwrap_or_else(|| self.alloc_ref());
                    used_refs.insert(r.clone());
                    r
                }
            };
            el.ref_id = ref_id.clone();
            new_by_handle.insert(handle.clone(), ref_id.clone());
            new_refs.insert(
                ref_id,
                StoredRef {
                    handle: Some(handle),
                    signature: Some(sig),
                },
            );
        }

        if same_window {
            for (r, stored) in prev_refs {
                if !used_refs.contains(&r)
                    && let Some(sig) = stored.signature
                {
                    if self.gone.len() >= GONE_REF_CACHE_CAP {
                        self.gone.pop_front();
                    }
                    self.gone.push_back((sig, r));
                }
            }
        }

        self.refs = new_refs;
        self.by_handle = new_by_handle;

        let diff = if same_window && !force_full && !prev_elements.is_empty() {
            let computed = A11yDiff::between(&prev_elements, &elements);
            if computed.replaces(&elements) {
                None
            } else {
                Some(computed)
            }
        } else {
            None
        };

        self.last_elements = elements.clone();
        (self.snapshot_id, elements, diff)
    }

    pub fn resolve_ref(&self, ref_id: &str) -> Option<&A11yTargetHandle> {
        self.refs.get(ref_id).and_then(|s| s.handle.as_ref())
    }

    pub fn resolve_ref_checked(
        &self,
        ref_id: &str,
        expected_snapshot_id: Option<u64>,
    ) -> Option<&A11yTargetHandle> {
        if let Some(expected) = expected_snapshot_id
            && expected != self.snapshot_id
        {
            return None;
        }
        self.resolve_ref(ref_id)
    }

    pub fn last_elements(&self) -> &[UiElement] {
        &self.last_elements
    }

    pub fn current_snapshot_id(&self) -> u64 {
        self.snapshot_id
    }

    pub fn clear(&mut self) {
        self.reset_mirror();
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
pub struct UiWindowSummary {
    pub app: String,
    pub title: String,
    #[serde(skip_serializing_if = "std::ops::Not::not", default)]
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiElement {
    #[serde(rename = "ref")]
    pub ref_id: String,
    pub role: UiRole,
    pub name: String,
    #[serde(skip_serializing_if = "is_zero_u8", default)]
    pub depth: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<RectPx>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub actions: Vec<UiActionKind>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub checked: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub selected: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub expanded: Option<bool>,
    #[serde(skip_serializing_if = "is_true", default = "default_true")]
    pub enabled: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not", default)]
    pub focused: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct A11yDiff {
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub added: Vec<UiElement>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub removed: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub changed: Vec<UiElement>,
}

impl A11yDiff {
    pub fn between(prev: &[UiElement], next: &[UiElement]) -> Self {
        let before: HashMap<&str, &UiElement> =
            prev.iter().map(|e| (e.ref_id.as_str(), e)).collect();
        let after: HashMap<&str, &UiElement> =
            next.iter().map(|e| (e.ref_id.as_str(), e)).collect();

        let removed = prev
            .iter()
            .filter(|e| !after.contains_key(e.ref_id.as_str()))
            .map(|e| e.ref_id.clone())
            .collect();
        let mut added = Vec::new();
        let mut changed = Vec::new();
        for el in next {
            match before.get(el.ref_id.as_str()) {
                None => added.push(el.clone()),
                Some(old) if *old != el => changed.push(el.clone()),
                Some(_) => {}
            }
        }
        Self {
            added,
            removed,
            changed,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }

    /// True when most of the window changed so returning the full outline is smaller.
    pub fn replaces(&self, next: &[UiElement]) -> bool {
        let touched = self.added.len() + self.removed.len() + self.changed.len();
        touched > 8 && touched * 2 > next.len()
    }
}

/// Raw OS-reported candidate window before selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawWindowCandidate {
    pub app: String,
    pub title: String,
    pub role: String,
    pub screen_bounds: RectPx,
    pub window_bounds: RectPx,
    pub active: bool,
    pub showing: bool,
    pub visible: bool,
}

/// Raw OS-reported element before filtering, query matching, and coordinate projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawUiElement {
    pub role: UiRole,
    pub name: String,
    pub depth: u8,
    pub screen_bounds: RectPx,
    pub actions: Vec<UiActionKind>,
    pub value: Option<String>,
    pub checked: Option<bool>,
    pub selected: Option<bool>,
    pub expanded: Option<bool>,
    pub enabled: bool,
    pub focused: bool,
    pub handle: A11yTargetHandle,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiSnapshotResult {
    pub snapshot_id: u64,
    pub status: UiSnapshotStatus,
    pub mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<UiWindow>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub windows: Vec<UiWindowSummary>,
    pub coord_space: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coord_size: Option<(u32, u32)>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub elements: Vec<UiElement>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub diff: Option<A11yDiff>,
    pub truncated: bool,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl UiSnapshotResult {
    #[allow(clippy::too_many_arguments)]
    pub fn from_observe(
        snapshot_id: u64,
        window: Option<UiWindow>,
        windows: Vec<UiWindowSummary>,
        coord_space: &'static str,
        coord_size: Option<(u32, u32)>,
        elements: Vec<UiElement>,
        diff: Option<A11yDiff>,
        truncated: bool,
        elapsed_ms: u64,
        hint: Option<String>,
    ) -> Self {
        if let Some(d) = diff {
            Self {
                snapshot_id,
                status: UiSnapshotStatus::Ok,
                mode: "diff",
                window,
                windows,
                coord_space,
                coord_size,
                elements: Vec::new(),
                diff: Some(d),
                truncated,
                elapsed_ms,
                hint,
            }
        } else {
            Self {
                snapshot_id,
                status: UiSnapshotStatus::Ok,
                mode: "full",
                window,
                windows,
                coord_space,
                coord_size,
                elements,
                diff: None,
                truncated,
                elapsed_ms,
                hint,
            }
        }
    }

    pub fn unavailable(hint: impl Into<String>, elapsed_ms: u64) -> Self {
        Self {
            snapshot_id: 0,
            status: UiSnapshotStatus::Unavailable,
            mode: "full",
            window: None,
            windows: Vec::new(),
            coord_space: "none",
            coord_size: None,
            elements: Vec::new(),
            diff: None,
            truncated: false,
            elapsed_ms,
            hint: Some(hint.into()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn empty_tree(
        snapshot_id: u64,
        window: Option<UiWindow>,
        windows: Vec<UiWindowSummary>,
        coord_space: &'static str,
        coord_size: Option<(u32, u32)>,
        truncated: bool,
        elapsed_ms: u64,
        hint: impl Into<String>,
    ) -> Self {
        Self {
            snapshot_id,
            status: UiSnapshotStatus::EmptyTree,
            mode: "full",
            window,
            windows,
            coord_space,
            coord_size,
            elements: Vec::new(),
            diff: None,
            truncated,
            elapsed_ms,
            hint: Some(hint.into()),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct UiSnapshotOptions {
    pub app: Option<String>,
    pub query: Option<String>,
    pub max_elements: usize,
    pub full: bool,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiActRequest {
    pub ref_id: String,
    pub action: UiActionKind,
    pub text: Option<String>,
    pub snapshot_id: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiActStatus {
    Ok,
    StaleRef,
    UnsupportedAction,
    Failed,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiActResult {
    pub status: UiActStatus,
    #[serde(rename = "ref")]
    pub ref_id: String,
    pub action: UiActionKind,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl UiActResult {
    pub fn ok(ref_id: impl Into<String>, action: UiActionKind, elapsed_ms: u64) -> Self {
        Self {
            status: UiActStatus::Ok,
            ref_id: ref_id.into(),
            action,
            elapsed_ms,
            message: None,
            hint: None,
        }
    }

    pub fn stale_ref(ref_id: impl Into<String>, action: UiActionKind, elapsed_ms: u64) -> Self {
        Self {
            status: UiActStatus::StaleRef,
            ref_id: ref_id.into(),
            action,
            elapsed_ms,
            message: Some("Element ref is stale or unknown.".into()),
            hint: Some("Call observe to obtain fresh element refs.".into()),
        }
    }

    pub fn unsupported(
        ref_id: impl Into<String>,
        action: UiActionKind,
        message: impl Into<String>,
        elapsed_ms: u64,
    ) -> Self {
        Self {
            status: UiActStatus::UnsupportedAction,
            ref_id: ref_id.into(),
            action,
            elapsed_ms,
            message: Some(message.into()),
            hint: Some("Check the element's actions list or fall back to see/act.".into()),
        }
    }

    pub fn failed(
        ref_id: impl Into<String>,
        action: UiActionKind,
        message: impl Into<String>,
        elapsed_ms: u64,
    ) -> Self {
        Self {
            status: UiActStatus::Failed,
            ref_id: ref_id.into(),
            action,
            elapsed_ms,
            message: Some(message.into()),
            hint: Some("Call observe to refresh UI state or fall back to see.".into()),
        }
    }

    pub fn unavailable(
        ref_id: impl Into<String>,
        action: UiActionKind,
        message: impl Into<String>,
        elapsed_ms: u64,
    ) -> Self {
        Self {
            status: UiActStatus::Unavailable,
            ref_id: ref_id.into(),
            action,
            elapsed_ms,
            message: Some(message.into()),
            hint: Some("Accessibility backend unavailable; fall back to see/act.".into()),
        }
    }
}

/// Cross-platform semantic accessibility seam (2 methods per OS).
pub trait A11yBackend: Send + Sync {
    fn snapshot<'a>(
        &'a self,
        options: &'a UiSnapshotOptions,
        session: &'a mut A11ySession,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, UiSnapshotResult>;

    fn act<'a>(
        &'a self,
        req: &'a UiActRequest,
        session: &'a A11ySession,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, UiActResult>;
}

/// Identifies non-app shell backdrops and virtual-keyboard helpers that should
/// never steal window focus selection on Linux/KDE Wayland.
pub fn is_backdrop_window(app: &str, title: &str, role: &str) -> bool {
    let app_l = app.trim().to_ascii_lowercase();
    let title_t = title.trim();
    let role_l = role.trim().to_ascii_lowercase();
    role_l == "desktop frame"
        || app_l == "plasma-keyboard"
        || title_t.starts_with("Desktop @ ")
        || (app_l == "plasmashell" && title_t.is_empty())
}

/// Determines whether OS-reported `CoordType::Screen` coordinates can be trusted
/// as global display coordinates on Wayland.
///
/// Native Wayland floating clients cannot know where the compositor placed them
/// and report `screen_origin == window_origin == (0, 0)`. We only treat bounds
/// as globally reliable when:
/// - `win_screen` differs from `win_local` (XWayland / positioned panels / Windows / macOS), OR
/// - `win_screen` starts at `(0, 0)` AND matches the known full screen size (fullscreen/maximized).
pub fn bounds_globally_reliable(
    win_screen: RectPx,
    win_local: RectPx,
    screen_size: Option<(u32, u32)>,
) -> bool {
    if win_screen.width <= 0 || win_screen.height <= 0 {
        return false;
    }
    if win_screen.x != win_local.x || win_screen.y != win_local.y {
        return true;
    }
    if win_screen.x == 0 && win_screen.y == 0
        && let Some((sw, sh)) = screen_size
    {
        return win_screen.width >= sw as i32
            && win_screen.height >= (sh as i32).saturating_sub(80);
    }
    false
}

/// Returns true when a window candidate represents a real inspectable app window.
///
/// GTK/Firefox/XWayland frames report `showing && visible`. Qt6 Wayland frames
/// (such as KDE System Settings, Dolphin, and KRunner) often report `enabled`
/// and `sensitive` without `showing`/`visible`, so titled windows at least
/// `120x80` are also eligible (while backdrops and empty-title helpers stay excluded).
pub fn is_candidate_window(c: &RawWindowCandidate) -> bool {
    if c.screen_bounds.width <= 0
        || c.screen_bounds.height <= 0
        || is_backdrop_window(&c.app, &c.title, &c.role)
    {
        return false;
    }
    if c.showing && c.visible {
        return true;
    }
    !c.title.trim().is_empty()
        && c.screen_bounds.width >= MIN_ACTIVE_WINDOW_W
        && c.screen_bounds.height >= MIN_ACTIVE_WINDOW_H
}

/// Summarizes up to `MAX_VISIBLE_WINDOWS_SUMMARY` distinct visible non-backdrop windows.
pub fn summarize_visible_windows(candidates: &[RawWindowCandidate]) -> Vec<UiWindowSummary> {
    let mut out: Vec<UiWindowSummary> = Vec::new();
    for c in candidates {
        if !is_candidate_window(c) {
            continue;
        }
        if let Some(existing) = out
            .iter_mut()
            .find(|w| w.app == c.app && w.title == c.title)
        {
            existing.active |= c.active;
            continue;
        }
        out.push(UiWindowSummary {
            app: c.app.clone(),
            title: c.title.clone(),
            active: c.active,
        });
        if out.len() >= MAX_VISIBLE_WINDOWS_SUMMARY {
            break;
        }
    }
    out
}

/// Selects the best target window from OS candidates.
///
/// Excludes shell/wallpaper backdrops and hidden untitled helpers. Prefers
/// `showing && visible` frames, while still allowing titled Qt6 Wayland app
/// windows (`enabled + sensitive`, >= `120x80`) to be discovered and targeted.
pub fn select_best_window(
    candidates: &[RawWindowCandidate],
    app_filter: Option<&str>,
) -> Option<usize> {
    let area = |c: &RawWindowCandidate| -> i64 {
        (c.screen_bounds.width.max(0) as i64) * (c.screen_bounds.height.max(0) as i64)
    };
    let on_screen = |c: &RawWindowCandidate| is_candidate_window(c);
    let shown = |c: &RawWindowCandidate| c.showing && c.visible;
    let substantial = |c: &RawWindowCandidate| {
        c.screen_bounds.width >= MIN_ACTIVE_WINDOW_W
            && c.screen_bounds.height >= MIN_ACTIVE_WINDOW_H
    };

    if let Some(needle) = app_filter.map(str::trim).filter(|s| !s.is_empty()) {
        let needle_l = needle.to_lowercase();
        let matches_app = |c: &RawWindowCandidate| {
            c.app.to_lowercase().contains(&needle_l) || c.title.to_lowercase().contains(&needle_l)
        };
        return candidates
            .iter()
            .enumerate()
            .filter(|(_, c)| on_screen(c) && matches_app(c) && c.active)
            .max_by_key(|(_, c)| area(c))
            .or_else(|| {
                candidates
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| on_screen(c) && matches_app(c))
                    .max_by_key(|(_, c)| area(c))
            })
            .map(|(idx, _)| idx);
    }

    candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| on_screen(c) && shown(c) && c.active && substantial(c))
        .max_by_key(|(_, c)| area(c))
        .or_else(|| {
            candidates
                .iter()
                .enumerate()
                .filter(|(_, c)| on_screen(c) && c.active && substantial(c))
                .max_by_key(|(_, c)| area(c))
        })
        .or_else(|| {
            candidates
                .iter()
                .enumerate()
                .filter(|(_, c)| on_screen(c) && shown(c) && substantial(c))
                .max_by_key(|(_, c)| area(c))
        })
        .or_else(|| {
            candidates
                .iter()
                .enumerate()
                .filter(|(_, c)| on_screen(c) && substantial(c))
                .max_by_key(|(_, c)| area(c))
        })
        .or_else(|| {
            candidates
                .iter()
                .enumerate()
                .filter(|(_, c)| on_screen(c))
                .max_by_key(|(_, c)| area(c))
        })
        .map(|(idx, _)| idx)
}

/// Projects raw window bounds when globally reliable; omits bounds when unreliable.
pub fn project_window_bounds(
    bounds: RectPx,
    screen_size: Option<(u32, u32)>,
    encoded_size: Option<(u32, u32)>,
    bounds_reliable: bool,
) -> Option<RectPx> {
    if !bounds_reliable {
        return None;
    }
    match (screen_size, encoded_size) {
        (Some(ss), Some(es)) => screen_rect_to_image(bounds, ss, es),
        _ => Some(bounds),
    }
}

pub struct FilteredElements {
    pub elements: Vec<UiElement>,
    pub handles: Vec<(String, A11yTargetHandle)>,
    pub truncated: bool,
    pub coord_size: Option<(u32, u32)>,
    pub coord_space: &'static str,
}

/// Filters raw elements to visible, meaningful controls matching `query`,
/// assigns short sequential refs (`"e1"`, `"e2"`, ...), projects bounds only
/// when `bounds_reliable` is true, and caps at `max_elements`.
pub fn filter_and_project_elements(
    raw: Vec<RawUiElement>,
    options: &UiSnapshotOptions,
    inferred_screen_size: Option<(u32, u32)>,
    bounds_reliable: bool,
) -> FilteredElements {
    let screen_size = options.screen_size.or(inferred_screen_size);
    let (encoded_size, coord_space) = if !bounds_reliable {
        (None, "none")
    } else {
        match screen_size {
            Some(ss) => {
                let es = options.encoded_size.unwrap_or_else(|| {
                    encoded_size_for_screen(ss, options.effective_max_width_px())
                });
                (Some(es), "image_pixels")
            }
            None => (None, "screen_pixels"),
        }
    };
    let max_elements = options.effective_max_elements();
    let query_lower = options
        .query
        .as_deref()
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(str::to_lowercase);

    let mut elements = Vec::new();
    let mut handles = Vec::new();
    let mut truncated = false;

    for el in raw {
        let trimmed_name = el.name.trim();
        let keep_role = el.role.is_interactive() || !trimmed_name.is_empty();
        if !keep_role {
            continue;
        }
        // Keep actionable elements even when bounds are unavailable on Wayland;
        // drop non-actionable zero-size hidden widgets.
        let has_area = el.screen_bounds.width > 0 && el.screen_bounds.height > 0;
        if !has_area && el.actions.is_empty() {
            continue;
        }
        if let Some(ref q) = query_lower {
            let role_label = el.role.as_str();
            let hay_name = trimmed_name.to_lowercase();
            if !hay_name.contains(q) && !role_label.contains(q) {
                continue;
            }
        }
        let bounds = if !bounds_reliable || !has_area {
            None
        } else {
            match (screen_size, encoded_size) {
                (Some(ss), Some(es)) => match screen_rect_to_image(el.screen_bounds, ss, es) {
                    Some(r) => Some(r),
                    None if el.actions.is_empty() => continue,
                    None => None,
                },
                _ => Some(el.screen_bounds),
            }
        };

        if elements.len() >= max_elements {
            truncated = true;
            break;
        }
        let ref_id = format!("e{}", elements.len() + 1);
        handles.push((ref_id.clone(), el.handle));
        elements.push(UiElement {
            ref_id,
            role: el.role,
            name: trimmed_name.to_owned(),
            depth: el.depth,
            bounds,
            actions: el.actions,
            value: el.value,
            checked: el.checked,
            selected: el.selected,
            expanded: el.expanded,
            enabled: el.enabled,
            focused: el.focused,
        });
    }

    FilteredElements {
        elements,
        handles,
        truncated,
        coord_size: encoded_size,
        coord_space,
    }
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
        session: &'a mut A11ySession,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, UiSnapshotResult> {
        Box::pin(async move {
            session.clear();
            UiSnapshotResult::unavailable(
                "Accessibility tree snapshots are not implemented on this OS; call see instead.",
                0,
            )
        })
    }

    fn act<'a>(
        &'a self,
        req: &'a UiActRequest,
        _session: &'a A11ySession,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, UiActResult> {
        Box::pin(async move {
            UiActResult::unavailable(
                &req.ref_id,
                req.action,
                "Accessibility actions are not implemented on this OS.",
                0,
            )
        })
    }
}

/// Deterministic mock backend for unit and MCP tests.
#[derive(Debug, Clone)]
pub struct MockA11yBackend {
    pub windows: Vec<RawWindowCandidate>,
    pub elements: Vec<RawUiElement>,
    pub screen_size: Option<(u32, u32)>,
    pub bounds_reliable: bool,
    pub executed_actions: Arc<Mutex<Vec<(A11yTargetHandle, UiActRequest)>>>,
}

impl MockA11yBackend {
    pub fn new(
        window: Option<RawWindowCandidate>,
        elements: Vec<RawUiElement>,
        screen_size: Option<(u32, u32)>,
    ) -> Self {
        Self {
            windows: window.into_iter().collect(),
            elements,
            screen_size,
            bounds_reliable: true,
            executed_actions: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn with_bounds_reliable(mut self, reliable: bool) -> Self {
        self.bounds_reliable = reliable;
        self
    }

    pub fn recorded_actions(&self) -> Vec<(A11yTargetHandle, UiActRequest)> {
        self.executed_actions.lock().unwrap().clone()
    }
}

impl A11yBackend for MockA11yBackend {
    fn snapshot<'a>(
        &'a self,
        options: &'a UiSnapshotOptions,
        session: &'a mut A11ySession,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, UiSnapshotResult> {
        Box::pin(async move {
            let started = Instant::now();
            if cancel.is_cancelled() {
                session.clear();
                return UiSnapshotResult::unavailable(
                    "observe cancelled.",
                    started.elapsed().as_millis() as u64,
                );
            }
            let summaries = summarize_visible_windows(&self.windows);
            let selected = select_best_window(&self.windows, options.app.as_deref())
                .map(|i| &self.windows[i]);
            let eff_screen_size = options.screen_size.or(self.screen_size);
            let filtered = filter_and_project_elements(
                self.elements.clone(),
                options,
                self.screen_size,
                self.bounds_reliable,
            );
            let window_key = selected.map(|w| (w.app.clone(), w.title.clone(), "mock".to_owned()));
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
            let window = selected.map(|w| UiWindow {
                app: w.app.clone(),
                title: w.title.clone(),
                bounds: project_window_bounds(
                    w.screen_bounds,
                    eff_screen_size,
                    filtered.coord_size,
                    self.bounds_reliable,
                ),
            });
            let elapsed_ms = started.elapsed().as_millis() as u64;
            if selected.is_none() || assigned_elements.is_empty() {
                return UiSnapshotResult::empty_tree(
                    snapshot_id,
                    window,
                    summaries,
                    filtered.coord_space,
                    filtered.coord_size,
                    filtered.truncated,
                    elapsed_ms,
                    "App exposed no matching UI elements; call see instead.",
                );
            }
            UiSnapshotResult::from_observe(
                snapshot_id,
                window,
                summaries,
                filtered.coord_space,
                filtered.coord_size,
                assigned_elements,
                diff,
                filtered.truncated,
                elapsed_ms,
                None,
            )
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
            if cancel.is_cancelled() {
                return UiActResult::unavailable(
                    &req.ref_id,
                    req.action,
                    "action cancelled.",
                    started.elapsed().as_millis() as u64,
                );
            }
            let Some(handle) = session.resolve_ref_checked(&req.ref_id, req.snapshot_id) else {
                return UiActResult::stale_ref(
                    &req.ref_id,
                    req.action,
                    started.elapsed().as_millis() as u64,
                );
            };
            self.executed_actions
                .lock()
                .unwrap()
                .push((handle.clone(), req.clone()));
            UiActResult::ok(&req.ref_id, req.action, started.elapsed().as_millis() as u64)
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

    fn win(
        app: &str,
        title: &str,
        bounds: RectPx,
        active: bool,
        showing: bool,
        visible: bool,
    ) -> RawWindowCandidate {
        RawWindowCandidate {
            app: app.into(),
            title: title.into(),
            role: "frame".into(),
            screen_bounds: bounds,
            window_bounds: rect(0, 0, bounds.width, bounds.height),
            active,
            showing,
            visible,
        }
    }

    #[test]
    fn select_best_window_ignores_hidden_helpers_and_desktop_backdrops() {
        let candidates = vec![
            win("plasma-keyboard", "", rect(0, 0, 100, 50), true, false, false),
            win(
                "plasmashell",
                "Desktop @ QRect(0,0 1920x1080) ",
                rect(0, 0, 1920, 1080),
                false,
                true,
                true,
            ),
            win("systemsettings", "System Settings", rect(0, 0, 1024, 700), false, true, true),
        ];
        assert_eq!(select_best_window(&candidates, None), Some(2));
        assert_eq!(select_best_window(&candidates, Some("settings")), Some(2));
        assert_eq!(select_best_window(&candidates, Some("nonexistent")), None);
        let summary = summarize_visible_windows(&candidates);
        assert_eq!(summary.len(), 1);
        assert_eq!(summary[0].app, "systemsettings");

        // Qt6 Wayland frame without showing/visible is still selectable when titled and >= 120x80,
        // and an active Qt6 frame beats an inactive showing/visible background window.
        let qt_candidates = vec![
            win("plasma-keyboard", "", rect(0, 0, 100, 50), true, false, false),
            win("orca-ide", "Orca", rect(0, 0, 1920, 1080), false, true, true),
            win("systemsettings", "System Settings", rect(0, 0, 1024, 700), true, false, false),
        ];
        assert_eq!(select_best_window(&qt_candidates, None), Some(2));
        assert_eq!(select_best_window(&qt_candidates, Some("Settings")), Some(2));

        // When neither is active, showing/visible still beats an inactive Qt6 frame.
        let inactive_candidates = vec![
            win("orca-ide", "Orca", rect(0, 0, 1920, 1080), false, true, true),
            win("krunner", "KRunner", rect(0, 0, 563, 144), false, false, false),
        ];
        assert_eq!(select_best_window(&inactive_candidates, None), Some(0));
        assert_eq!(select_best_window(&inactive_candidates, Some("krunner")), Some(1));
    }

    #[test]
    fn bounds_globally_reliable_flags_floating_wayland_zero_origin() {
        // Floating KRunner on Wayland reports S=(0,0) == W=(0,0) and is smaller than screen.
        assert!(!bounds_globally_reliable(
            rect(0, 0, 563, 144),
            rect(0, 0, 563, 144),
            Some((1920, 1080)),
        ));
        assert!(!bounds_globally_reliable(
            rect(0, 0, 563, 144),
            rect(0, 0, 563, 144),
            None,
        ));
        // XWayland Chromium reports real screen offset S=(260,134) != W=(0,0).
        assert!(bounds_globally_reliable(
            rect(260, 134, 1280, 800),
            rect(0, 0, 1280, 800),
            None,
        ));
        // Maximized/fullscreen Wayland window matches screen_size.
        assert!(bounds_globally_reliable(
            rect(0, 0, 1920, 1034),
            rect(0, 0, 1920, 1034),
            Some((1920, 1080)),
        ));
    }

    #[test]
    fn filter_and_project_omits_bounds_when_unreliable_but_keeps_refs_and_actions() {
        let raw = vec![RawUiElement {
            role: UiRole::Button,
            name: "Apply".into(),
            depth: 0,
            screen_bounds: rect(400, 300, 80, 30),
            actions: vec![UiActionKind::Press, UiActionKind::Focus],
            value: None,
            checked: None,
            selected: None,
            expanded: None,
            enabled: true,
            focused: false,
            handle: A11yTargetHandle::Mock("apply".into()),
        }];
        let res = filter_and_project_elements(raw, &UiSnapshotOptions::default(), None, false);
        assert_eq!(res.coord_space, "none");
        assert_eq!(res.coord_size, None);
        assert_eq!(res.elements.len(), 1);
        assert_eq!(res.elements[0].ref_id, "e1");
        assert_eq!(res.elements[0].bounds, None);
        assert_eq!(
            res.elements[0].actions,
            vec![UiActionKind::Press, UiActionKind::Focus]
        );
    }

    #[test]
    fn filter_and_project_matches_snake_case_roles_unicode_and_scales() {
        let raw = vec![
            RawUiElement {
                role: UiRole::MenuItem,
                name: "Copy".into(),
                depth: 1,
                screen_bounds: rect(960, 540, 150, 60),
                actions: vec![UiActionKind::Press],
                value: None,
                checked: None,
                selected: None,
                expanded: None,
                enabled: true,
                focused: true,
                handle: A11yTargetHandle::Mock("copy".into()),
            },
            RawUiElement {
                role: UiRole::Button,
                name: "Übersicht".into(),
                depth: 1,
                screen_bounds: rect(150, 60, 300, 30),
                actions: vec![UiActionKind::Press],
                value: None,
                checked: None,
                selected: None,
                expanded: None,
                enabled: true,
                focused: false,
                handle: A11yTargetHandle::Mock("overview".into()),
            },
        ];
        let opts = UiSnapshotOptions {
            app: None,
            query: Some("menu_item".into()),
            max_elements: 120,
            full: false,
            screen_size: Some((1920, 1080)),
            encoded_size: Some((1280, 720)),
            max_width_px: 1280,
        };
        let res = filter_and_project_elements(raw.clone(), &opts, None, true);
        assert_eq!(res.coord_space, "image_pixels");
        assert_eq!(res.coord_size, Some((1280, 720)));
        assert_eq!(res.elements.len(), 1);
        assert_eq!(res.elements[0].bounds, Some(rect(640, 360, 100, 40)));

        let mut u_opts = opts.clone();
        u_opts.query = Some("übersicht".into());
        let u_res = filter_and_project_elements(raw, &u_opts, None, true);
        assert_eq!(u_res.elements.len(), 1);
        assert_eq!(u_res.elements[0].name, "Übersicht");

        for q in ["combo_box", "menu_item", "list_item", "spin_button"] {
            assert_eq!(normalize_role(q).as_str(), q);
        }
    }

    #[tokio::test]
    async fn session_invalidates_stale_and_cross_worker_refs() {
        let mock = MockA11yBackend::new(
            Some(win(
                "systemsettings",
                "System Settings",
                rect(0, 0, 1024, 700),
                true,
                true,
                true,
            )),
            vec![RawUiElement {
                role: UiRole::Button,
                name: "Apply".into(),
                depth: 0,
                screen_bounds: rect(100, 100, 80, 30),
                actions: vec![UiActionKind::Press],
                value: None,
                checked: None,
                selected: None,
                expanded: None,
                enabled: true,
                focused: false,
                handle: A11yTargetHandle::Mock("btn-apply".into()),
            }],
            Some((1920, 1080)),
        );
        let cancel = CancellationToken::new();
        let mut session = A11ySession::new();
        session.prepare_for_holder("worker-a");
        let snap = mock
            .snapshot(&UiSnapshotOptions::default(), &mut session, &cancel)
            .await;
        assert_eq!(snap.status, UiSnapshotStatus::Ok);
        assert_eq!(snap.snapshot_id, 1);
        assert_eq!(snap.elements[0].ref_id, "e1");

        let ok = mock
            .act(
                &UiActRequest {
                    ref_id: "e1".into(),
                    action: UiActionKind::Press,
                    text: None,
                    snapshot_id: Some(1),
                },
                &session,
                &cancel,
            )
            .await;
        assert_eq!(ok.status, UiActStatus::Ok);
        assert_eq!(mock.recorded_actions().len(), 1);

        let bad_snap = mock
            .act(
                &UiActRequest {
                    ref_id: "e1".into(),
                    action: UiActionKind::Press,
                    text: None,
                    snapshot_id: Some(99),
                },
                &session,
                &cancel,
            )
            .await;
        assert_eq!(bad_snap.status, UiActStatus::StaleRef);

        session.prepare_for_holder("worker-b");
        let stale = mock
            .act(
                &UiActRequest {
                    ref_id: "e1".into(),
                    action: UiActionKind::Press,
                    text: None,
                    snapshot_id: None,
                },
                &session,
                &cancel,
            )
            .await;
        assert_eq!(stale.status, UiActStatus::StaleRef);
        assert_eq!(mock.recorded_actions().len(), 1);

        let snap_b1 = mock
            .snapshot(&UiSnapshotOptions::default(), &mut session, &cancel)
            .await;
        assert_eq!(snap_b1.mode, "full");
        let snap_b2 = mock
            .snapshot(&UiSnapshotOptions::default(), &mut session, &cancel)
            .await;
        assert_eq!(snap_b2.mode, "diff");
        assert!(snap_b2.elements.is_empty());
        assert!(snap_b2.diff.as_ref().is_some_and(A11yDiff::is_empty));

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let unavail = mock
            .snapshot(&UiSnapshotOptions::default(), &mut session, &cancelled)
            .await;
        assert_eq!(unavail.status, UiSnapshotStatus::Unavailable);
        assert!(session.resolve_ref("e1").is_none());
    }

    #[test]
    fn record_observe_two_pass_prevents_new_handle_from_stealing_live_ref() {
        let mk = |name: &str| UiElement {
            ref_id: String::new(),
            role: UiRole::Button,
            name: name.into(),
            depth: 0,
            bounds: None,
            actions: vec![UiActionKind::Press],
            value: None,
            checked: None,
            selected: None,
            expanded: None,
            enabled: true,
            focused: false,
        };
        let mut session = A11ySession::new();
        let wkey = Some(("app".into(), "Win".into(), "/win/1".into()));
        let (_, els1, _) = session.record_observe(
            wkey.clone(),
            None,
            vec![mk("Save")],
            vec![A11yTargetHandle::Mock("h-live".into())],
            false,
        );
        assert_eq!(els1[0].ref_id, "e1");

        let (_, els2, _) = session.record_observe(
            wkey,
            None,
            vec![mk("Save"), mk("Save")],
            vec![
                A11yTargetHandle::Mock("h-new".into()),
                A11yTargetHandle::Mock("h-live".into()),
            ],
            false,
        );
        assert_eq!(els2[0].ref_id, "e2");
        assert_eq!(els2[1].ref_id, "e1");
    }
}
