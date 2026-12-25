pub mod coords;
pub mod diff;
pub mod hands;
pub mod tools;
pub mod wayland;

use std::future::Future;
use std::pin::Pin;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub use coords::{CoordError, CoordTarget, ScreenPx, resolve_point};
pub use diff::{
    DiffError, EncodedFrame, FrameDiffConfig, RawFrame, ZoomContext, crop_frame, encode_crop_frame,
    encode_frame, frame_diff_ratio, frames_changed, next_frame_id,
};
pub use hands::{
    BackendOp, ClickButton, CropRegion, GuiActionOutcome, GuiActionResult, GuiBackend,
    GuiBackendError, HandsAbortReason, HandsAction, HandsConfig, HandsSessionState,
    MAX_RUN_STEPS, MockGuiHandsBackend, RecordedHandsOp, ResolvedAction, execute_gui_action,
    execute_gui_steps,
};
pub use tools::{call_tool, parse_action, tool_definitions};
pub use wayland::WaylandPortalBackend;
