pub mod a11y;
pub mod coords;
pub mod diff;
#[cfg(target_os = "linux")]
mod eis_input;
pub mod hands;
#[cfg(target_os = "linux")]
mod keymap;
pub mod tools;
#[cfg(target_os = "linux")]
pub mod wayland;

use std::future::Future;
use std::pin::Pin;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub use a11y::{
    A11yBackend, A11ySession, A11yTargetHandle, MockA11yBackend, RawUiElement, RawWindowCandidate,
    UiActRequest, UiActResult, UiActStatus, UiActionKind, UiElement, UiRole, UiSnapshotOptions,
    UiSnapshotResult, UiSnapshotStatus, UiWindow, UiWindowSummary, default_a11y_backend,
};
pub use coords::{CoordError, CoordTarget, RectPx, ScreenPx, encoded_size_for_screen, resolve_point, screen_rect_to_image};
pub use diff::{
    DiffError, EncodedFrame, FrameDiffConfig, RawFrame, ZoomContext, crop_frame, encode_crop_frame,
    encode_frame, frame_diff_ratio, frames_changed, next_frame_id,
};
pub use hands::{
    BackendOp, ClickButton, CropRegion, GuiActionOutcome, GuiActionResult, GuiBackend,
    GuiBackendError, HandsAbortReason, HandsAction, HandsConfig, HandsSessionState,
    MockGuiHandsBackend, RecordedHandsOp, ResolvedAction, encode_crop_outcome,
    encode_screenshot_outcome, execute_gui_action,
};
pub use tools::{
    call_tool, is_a11y_tool, is_read_only_gui_tool, parse_action, parse_ui_act_args,
    parse_ui_snapshot_args, tool_definitions,
};
#[cfg(target_os = "linux")]
pub use wayland::{ScreenReader, WaylandPortalBackend};
