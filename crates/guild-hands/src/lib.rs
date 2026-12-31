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
    A11yBackend, A11yDiff, A11ySession, A11yTargetHandle, MockA11yBackend, RawUiElement,
    RawWindowCandidate, UiActRequest, UiActResult, UiActStatus, UiActionKind, UiElement, UiRole,
    UiSnapshotOptions, UiSnapshotResult, UiSnapshotStatus, UiWindow, UiWindowSummary,
    default_a11y_backend,
};
pub use coords::{CoordError, CoordTarget, RectPx, ScreenPx, encoded_size_for_screen, resolve_point, screen_rect_to_image};
pub use diff::{
    DiffError, EncodedFrame, FrameDiffConfig, RawFrame, ZoomContext, crop_frame, encode_crop_frame,
    encode_frame, frame_diff_ratio, frame_diff_ratio_in_rect, frames_changed, next_frame_id,
};
pub use hands::{
    BackendOp, ClickButton, DEFAULT_STILL_CURSOR_TOLERANCE_PX, DEFAULT_STILL_CURSOR_WAIT_MS,
    DEFAULT_TIMELINE_IDLE_GAP_CHECK_MS, CropRegion, GuiActionOutcome, GuiActionResult, GuiBackend,
    GuiBackendError, HandsAbortReason, HandsAction, HandsConfig, HandsSessionState,
    MockGuiHandsBackend, RecordedHandsOp, ResolvedAction, TimelineEvent, TimelineOp,
    TimelineSummary, encode_crop_outcome, encode_screenshot_outcome, execute_gui_action,
    execute_gui_action_with_capture,
};
pub use tools::{
    ActArgs, ObserveArgs, PlanArgs, PlanExpect, PlanStep, RawTimelineEvent, RawTimelineOp,
    SeeArgs, SemanticTarget, StepOp, TimelineArgs, call_tool, execute_act_json,
    execute_parsed_act_json, execute_parsed_plan_json, execute_plan_json, execute_see,
    execute_timeline_json, is_a11y_tool, is_read_only_gui_tool, is_untrusted_content_tool,
    parse_act_args, parse_observe_args, parse_plan_args, parse_see_args, parse_see_region,
    parse_timeline_args, tool_definitions, tool_definitions_for,
};
#[cfg(target_os = "linux")]
pub use wayland::{ScreenReader, WaylandPortalBackend};
