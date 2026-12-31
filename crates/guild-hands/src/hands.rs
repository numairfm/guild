use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::BoxFuture;
use crate::coords::{CoordTarget, encoded_size_for_screen, resolve_point};
use crate::diff::{
    FrameDiffConfig, RawFrame, crop_frame, encode_crop_frame, encode_frame, frame_diff_ratio,
    frames_changed,
};

pub const MIN_CROP_PX: u32 = 16;
pub const MAX_CROP_UPSCALE: u32 = 3;
pub const MAX_SCROLL_TICKS: i32 = 50;

pub const DEFAULT_HANDS_JPEG_QUALITY: u8 = 75;
pub const DEFAULT_HANDS_MAX_WIDTH_PX: u32 = 1280;
pub const DEFAULT_HANDS_CLICK_SETTLE_MS: u64 = 450;
pub const DEFAULT_HANDS_TYPE_SETTLE_MS: u64 = 200;
pub const DEFAULT_HANDS_TYPE_FOCUS_DELAY_MS: u64 = 120;
pub const DEFAULT_HANDS_SETTLE_POLL_MS: u64 = 25;
pub const DEFAULT_MOUSE_ABORT_TOLERANCE_PX: f64 = 12.0;
pub const DEFAULT_STILL_CURSOR_WAIT_MS: u64 = 2_000;
pub const DEFAULT_STILL_CURSOR_TOLERANCE_PX: f64 = 4.0;
pub const DEFAULT_TIMELINE_IDLE_GAP_CHECK_MS: u64 = 120;
/// Fallback frame interval (~60 Hz) when a display backend does not report refresh rate.
pub(crate) const DEFAULT_MOTION_FRAME_INTERVAL: Duration = Duration::from_millis(16);
/// Fraction of the shorter screen edge used as one held-pointer step so motion
/// scales consistently across 720p, 1080p, 1440p, and 4K displays.
const MOTION_STEP_SCREEN_FRACTION: f64 = 0.006;
const MIN_MOTION_STEP_PX: f64 = 4.0;
/// Fraction of the shorter screen edge used for manual cursor-drift detection.
const ABORT_TOLERANCE_SCREEN_FRACTION: f64 = 0.011;
/// Maximum interpolated samples emitted per drag so long drags stay responsive.
pub(crate) const MAX_DRAG_INTERPOLATED_STEPS: usize = 48;
/// Prefix used when a backend aborts a pointer-moving action due to user cursor movement.
pub(crate) const MANUAL_MOUSE_MOVE_ERR_PREFIX: &str = "manual mouse move detected: ";

/// Display-independent held-pointer motion parameters shared across drag and timeline.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct MotionProfile {
    pub step_px: f64,
    pub frame_interval: Duration,
    pub max_drag_steps: usize,
}

impl MotionProfile {
    pub(crate) fn for_screen(screen_size: (u32, u32), refresh_hz: Option<f64>) -> Self {
        let min_dim = screen_size.0.min(screen_size.1) as f64;
        let step_px = (min_dim * MOTION_STEP_SCREEN_FRACTION).max(MIN_MOTION_STEP_PX);
        let frame_interval = match refresh_hz {
            Some(hz) if hz.is_finite() && hz > 0.0 => {
                Duration::from_secs_f64((1.0 / hz).clamp(1.0 / 240.0, 1.0 / 30.0))
            }
            _ => DEFAULT_MOTION_FRAME_INTERVAL,
        };
        Self {
            step_px,
            frame_interval,
            max_drag_steps: MAX_DRAG_INTERPOLATED_STEPS,
        }
    }

    /// Generates linear pointer samples along a held-button move, excluding `start`
    /// and always ending exactly at `end`.
    pub(crate) fn interpolate_segment(
        self,
        start: (f64, f64),
        end: (f64, f64),
        max_steps: usize,
    ) -> Vec<(f64, f64)> {
        let dx = end.0 - start.0;
        let dy = end.1 - start.1;
        let dist = (dx * dx + dy * dy).sqrt();
        if !dist.is_finite() || self.step_px <= 0.0 || max_steps <= 1 || dist <= self.step_px {
            return vec![end];
        }
        let steps = (dist / self.step_px).ceil().min(max_steps as f64) as usize;
        let mut out = Vec::with_capacity(steps);
        for i in 1..steps {
            let t = i as f64 / steps as f64;
            out.push((start.0 + dx * t, start.1 + dy * t));
        }
        out.push(end);
        out
    }
}

pub(crate) fn cursor_abort_tolerance_for_screen(screen_size: (u32, u32)) -> f64 {
    let min_dim = screen_size.0.min(screen_size.1) as f64;
    (min_dim * ABORT_TOLERANCE_SCREEN_FRACTION).max(DEFAULT_MOUSE_ABORT_TOLERANCE_PX)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClickButton {
    #[default]
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedAction {
    Click {
        x: i32,
        y: i32,
        button: ClickButton,
        count: u8,
    },
    Move {
        x: i32,
        y: i32,
    },
    Drag {
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
    },
    Key {
        combo: String,
    },
    Scroll {
        x: Option<i32>,
        y: Option<i32>,
        dx: i32,
        dy: i32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GuiBackendError {
    #[error("capture error: {0}")]
    Capture(String),
    #[error("input error: {0}")]
    Input(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum TimelineOp {
    KeyDown { combo: String },
    KeyUp { combo: String },
    KeyTap { combo: String, hold_ms: u64 },
    PointerDown { x: i32, y: i32, button: ClickButton },
    PointerMove { x: i32, y: i32 },
    PointerUp { x: i32, y: i32, button: ClickButton },
    PointerTap { x: i32, y: i32, button: ClickButton, hold_ms: u64 },
}

#[derive(Debug, Clone, PartialEq)]
pub struct TimelineEvent {
    pub at_ms: u64,
    pub op: TimelineOp,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimelineSummary {
    pub events_played: usize,
    pub duration_ms: u64,
    pub max_late_ms: f64,
    pub last_pointer_pos: Option<(f64, f64)>,
    pub aborted: bool,
    #[serde(default)]
    pub user_moved_mouse: bool,
}

#[derive(Debug, Clone, Copy)]
pub enum BackendOp<'a> {
    Action(&'a ResolvedAction),
    TypeChunk(&'a str),
}

pub trait GuiBackend: Send + Sync {
    fn screen_size(&self) -> (u32, u32);
    fn capture_frame<'a>(&'a self) -> BoxFuture<'a, Result<RawFrame, GuiBackendError>>;
    fn execute<'a>(&'a self, op: BackendOp<'a>) -> BoxFuture<'a, Result<(), GuiBackendError>>;
    fn execute_type_chunk<'a>(
        &'a self,
        chunk: &'a str,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<(), GuiBackendError>> {
        self.execute(BackendOp::TypeChunk(chunk))
    }
    fn execute_action_cancelable<'a>(
        &'a self,
        action: &'a ResolvedAction,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<(), GuiBackendError>> {
        self.execute(BackendOp::Action(action))
    }
    fn cursor_pos(&self) -> Option<(f64, f64)> {
        None
    }
    fn execute_timeline<'a>(
        &'a self,
        _events: &'a [TimelineEvent],
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<TimelineSummary, GuiBackendError>> {
        Box::pin(async move {
            Err(GuiBackendError::Input(
                "timeline playback is not supported on this backend".into(),
            ))
        })
    }
    fn execute_timeline_with_expected<'a>(
        &'a self,
        events: &'a [TimelineEvent],
        _expected_cursor: Option<(f64, f64)>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<TimelineSummary, GuiBackendError>> {
        self.execute_timeline(events, cancel)
    }
    fn release_all_inputs<'a>(
        &'a self,
    ) -> BoxFuture<'a, Result<(), GuiBackendError>> {
        Box::pin(async move { Ok(()) })
    }
}

/// One atomic desktop action invoked directly by a Pi worker tool call.
#[derive(Debug, Clone, PartialEq)]
pub enum HandsAction {
    Screenshot,
    Crop {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    },
    Click {
        x: f64,
        y: f64,
        button: ClickButton,
        count: u8,
    },
    Move {
        x: f64,
        y: f64,
    },
    Drag {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
    },
    Scroll {
        x: f64,
        y: f64,
        dx: i32,
        dy: i32,
    },
    Type {
        text: String,
        point: Option<(f64, f64)>,
    },
    Key {
        combo: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct HandsConfig {
    pub jpeg_quality: u8,
    pub max_width_px: u32,
    pub click_settle_ms: u64,
    pub type_settle_ms: u64,
    pub type_focus_delay_ms: u64,
    pub settle_poll_ms: u64,
    pub mouse_abort_tolerance_px: f64,
    pub diff: FrameDiffConfig,
}

impl Default for HandsConfig {
    fn default() -> Self {
        Self {
            jpeg_quality: DEFAULT_HANDS_JPEG_QUALITY,
            max_width_px: DEFAULT_HANDS_MAX_WIDTH_PX,
            click_settle_ms: DEFAULT_HANDS_CLICK_SETTLE_MS,
            type_settle_ms: DEFAULT_HANDS_TYPE_SETTLE_MS,
            type_focus_delay_ms: DEFAULT_HANDS_TYPE_FOCUS_DELAY_MS,
            settle_poll_ms: DEFAULT_HANDS_SETTLE_POLL_MS,
            mouse_abort_tolerance_px: DEFAULT_MOUSE_ABORT_TOLERANCE_PX,
            diff: FrameDiffConfig::default(),
        }
    }
}

/// Per-backend desktop state persisted across atomic calls for one worker.
#[derive(Debug, Default)]
pub struct HandsSessionState {
    pub last_frame: Option<RawFrame>,
    pub expected_cursor: Option<(f64, f64)>,
    pub last_holder_worker_id: Option<String>,
}

impl HandsSessionState {
    /// Clears cached frame and cursor state when a different worker acquires the hands.
    pub fn prepare_for_holder(&mut self, worker_id: &str) {
        if self.last_holder_worker_id.as_deref() != Some(worker_id) {
            self.last_frame = None;
            self.expected_cursor = None;
            self.last_holder_worker_id = Some(worker_id.to_owned());
        }
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Encoded full-screen region returned by a stateless `crop` inspection call.
/// Pointer coordinates remain full-screen `(full_width x full_height)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CropRegion {
    pub origin_x: u32,
    pub origin_y: u32,
    pub width: u32,
    pub height: u32,
    pub full_width: u32,
    pub full_height: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GuiActionResult {
    pub frame_id: u64,
    pub width: u32,
    pub height: u32,
    pub screen_width: u32,
    pub screen_height: u32,
    pub changed: bool,
    pub changed_pct: f64,
    pub elapsed_ms: u64,
    /// Raw standard base64 JPEG bytes (without any `data:...;base64,` prefix).
    pub image_base64: String,
    pub mime_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crop_region: Option<CropRegion>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandsAbortReason {
    Cancelled,
    ManualMouseMove,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum GuiActionOutcome {
    Ok(GuiActionResult),
    Busy {
        holder_worker_id: String,
        task_summary: String,
    },
    AbortedByUser {
        reason: HandsAbortReason,
        message: String,
    },
    Failed {
        error: String,
        retryable: bool,
    },
}

impl GuiActionOutcome {
    pub fn busy(holder_worker_id: String, task_summary: String) -> Self {
        Self::Busy {
            holder_worker_id,
            task_summary,
        }
    }

    pub fn aborted_by_user(reason: HandsAbortReason) -> Self {
        Self::AbortedByUser {
            reason,
            message: "Desktop control was aborted by the user. Do not retry until a new explicit user turn.".into(),
        }
    }

    pub fn failed(error: impl Into<String>, retryable: bool) -> Self {
        Self::Failed {
            error: error.into(),
            retryable,
        }
    }
}

fn encoded_dims_for(screen_size: (u32, u32), max_width_px: u32) -> (u32, u32) {
    encoded_size_for_screen(screen_size, max_width_px)
}

pub(crate) fn check_manual_mouse_move(
    expected_cursor: Option<(f64, f64)>,
    backend: &dyn GuiBackend,
    tolerance_px: f64,
) -> Option<HandsAbortReason> {
    if let (Some(expected), Some(observed)) = (expected_cursor, backend.cursor_pos()) {
        let dx = observed.0 - expected.0;
        let dy = observed.1 - expected.1;
        let distance_px = (dx * dx + dy * dy).sqrt();
        if distance_px > tolerance_px {
            return Some(HandsAbortReason::ManualMouseMove);
        }
    }
    None
}

fn cancel_outcome() -> GuiActionOutcome {
    GuiActionOutcome::aborted_by_user(HandsAbortReason::Cancelled)
}

pub(crate) async fn watch_cursor_abort(
    cancel: &CancellationToken,
    backend: &dyn GuiBackend,
    mut expected_cursor: Option<(f64, f64)>,
    poll_interval: Duration,
    tolerance_px: f64,
) -> Option<HandsAbortReason> {
    let poll = poll_interval.max(Duration::from_millis(10));
    loop {
        if expected_cursor.is_none() {
            expected_cursor = backend.cursor_pos();
        } else if let Some(reason) =
            check_manual_mouse_move(expected_cursor, backend, tolerance_px)
        {
            return Some(reason);
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return None,
            _ = tokio::time::sleep(poll) => {}
        }
    }
}

fn scale_image_px(
    x: f64,
    y: f64,
    encoded_size: (u32, u32),
    screen_size: (u32, u32),
) -> Result<(i32, i32), String> {
    resolve_point(x, y, encoded_size, screen_size, CoordTarget::FullScreen)
        .map(|p| (p.x, p.y))
        .map_err(|err| err.to_string())
}

async fn run_with_cursor_abort<F>(
    cancel: &CancellationToken,
    backend: &dyn GuiBackend,
    expected_cursor: Option<(f64, f64)>,
    cfg: &HandsConfig,
    make_fut: impl FnOnce(CancellationToken) -> F,
) -> (Result<(), GuiBackendError>, Option<HandsAbortReason>)
where
    F: std::future::Future<Output = Result<(), GuiBackendError>>,
{
    let child_cancel = cancel.child_token();
    let poll = Duration::from_millis(cfg.settle_poll_ms);
    let mut fut = std::pin::pin!(make_fut(child_cancel.clone()));
    tokio::select! {
        biased;
        res = &mut fut => (res, None),
        maybe_reason = watch_cursor_abort(
            cancel,
            backend,
            expected_cursor,
            poll,
            cfg.mouse_abort_tolerance_px,
        ) => {
            child_cancel.cancel();
            let res = fut.await;
            (res, maybe_reason)
        }
    }
}

fn finish_step_result(
    cancel: &CancellationToken,
    state: &mut HandsSessionState,
    res: Result<(), GuiBackendError>,
    moved_reason: Option<HandsAbortReason>,
) -> Option<GuiActionOutcome> {
    if let Some(reason) = moved_reason {
        state.expected_cursor = None;
        return Some(GuiActionOutcome::aborted_by_user(reason));
    }
    if let Err(err) = res {
        state.expected_cursor = None;
        if let GuiBackendError::Input(msg) = &err
            && msg.starts_with(MANUAL_MOUSE_MOVE_ERR_PREFIX)
        {
            return Some(GuiActionOutcome::aborted_by_user(
                HandsAbortReason::ManualMouseMove,
            ));
        }
        return Some(if cancel.is_cancelled() {
            cancel_outcome()
        } else {
            GuiActionOutcome::failed(err.to_string(), false)
        });
    }
    if cancel.is_cancelled() {
        state.expected_cursor = None;
        return Some(cancel_outcome());
    }
    None
}

async fn capture_after_settle(
    cancel: &CancellationToken,
    backend: &dyn GuiBackend,
    prev_frame: Option<&RawFrame>,
    expected_cursor: Option<(f64, f64)>,
    settle_budget: Duration,
    poll_interval: Duration,
    cfg: &HandsConfig,
) -> Result<RawFrame, GuiActionOutcome> {
    let deadline = Instant::now() + settle_budget;
    let poll = poll_interval.max(Duration::from_millis(10));
    let mut stable_anchor: Option<RawFrame> = None;
    let mut saw_change = false;
    let mut stable_polls = 0u32;

    loop {
        if cancel.is_cancelled() {
            return Err(cancel_outcome());
        }
        if let Some(reason) =
            check_manual_mouse_move(expected_cursor, backend, cfg.mouse_abort_tolerance_px)
        {
            return Err(GuiActionOutcome::aborted_by_user(reason));
        }

        let frame = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(cancel_outcome()),
            res = backend.capture_frame() => res.map_err(|err| GuiActionOutcome::failed(err.to_string(), true))?,
        };

        if settle_budget.is_zero() {
            return Ok(frame);
        }

        // Wait until a change appears AND stays stable against `stable_anchor` for 2
        // consecutive polls so slow cumulative fade animations finish before returning.
        match stable_anchor.as_ref() {
            None => {
                stable_anchor = Some(frame.clone());
                if prev_frame.is_none() {
                    saw_change = true;
                    stable_polls = 1;
                } else if prev_frame.is_some_and(|prev| frames_changed(prev, &frame, &cfg.diff)) {
                    saw_change = true;
                    stable_polls = 0;
                }
            }
            Some(anchor) => {
                if frames_changed(anchor, &frame, &cfg.diff) {
                    stable_anchor = Some(frame.clone());
                    saw_change = true;
                    stable_polls = 0;
                } else if saw_change {
                    stable_polls += 1;
                    if stable_polls >= 2 {
                        return Ok(frame);
                    }
                }
            }
        }

        if Instant::now() >= deadline {
            return Ok(frame);
        }

        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(cancel_outcome()),
            _ = tokio::time::sleep(poll) => {}
        }
    }
}

enum PreparedStep {
    Sleep(Duration),
    Type(String),
    CaptureSettleBaseline,
    Action {
        resolved: ResolvedAction,
        next_cursor: Option<(f64, f64)>,
    },
}

struct PreparedAction {
    steps: Vec<PreparedStep>,
    settle_budget: Duration,
}

fn prepare_hands_action(
    action: HandsAction,
    encoded_size: (u32, u32),
    screen_size: (u32, u32),
    cfg: &HandsConfig,
) -> Result<PreparedAction, String> {
    let single = |step: PreparedStep, settle_budget: Duration| PreparedAction {
        steps: vec![step],
        settle_budget,
    };
    match action {
        HandsAction::Screenshot => Ok(PreparedAction {
            steps: Vec::new(),
            settle_budget: Duration::ZERO,
        }),
        HandsAction::Crop {
            x,
            y,
            width,
            height,
        } => {
            if !x.is_finite() || !y.is_finite() || !width.is_finite() || !height.is_finite() {
                return Err("crop x, y, width, and height must be finite numbers".into());
            }
            if width <= 0.0 || height <= 0.0 {
                return Err("crop width and height must be > 0".into());
            }
            Ok(PreparedAction {
                steps: Vec::new(),
                settle_budget: Duration::ZERO,
            })
        }
        HandsAction::Type { text, point } => {
            if text.is_empty() {
                return Err("type text must not be empty".into());
            }
            let mut steps = Vec::new();
            if let Some((x, y)) = point {
                let (sx, sy) = scale_image_px(x, y, encoded_size, screen_size)?;
                steps.push(PreparedStep::Action {
                    resolved: ResolvedAction::Click {
                        x: sx,
                        y: sy,
                        button: ClickButton::Left,
                        count: 1,
                    },
                    next_cursor: Some((sx as f64, sy as f64)),
                });
                if cfg.type_focus_delay_ms > 0 {
                    steps.push(PreparedStep::Sleep(Duration::from_millis(
                        cfg.type_focus_delay_ms,
                    )));
                }
                steps.push(PreparedStep::CaptureSettleBaseline);
            }
            steps.push(PreparedStep::Type(text));
            Ok(PreparedAction {
                steps,
                settle_budget: Duration::from_millis(cfg.type_settle_ms),
            })
        }
        HandsAction::Key { combo } => {
            let trimmed = combo.trim();
            if trimmed.is_empty() {
                return Err("key combo must not be empty".into());
            }
            Ok(single(
                PreparedStep::Action {
                    resolved: ResolvedAction::Key {
                        combo: trimmed.to_owned(),
                    },
                    next_cursor: None,
                },
                Duration::from_millis(cfg.click_settle_ms),
            ))
        }
        HandsAction::Click {
            x,
            y,
            button,
            count,
        } => {
            let (sx, sy) = scale_image_px(x, y, encoded_size, screen_size)?;
            Ok(single(
                PreparedStep::Action {
                    resolved: ResolvedAction::Click {
                        x: sx,
                        y: sy,
                        button,
                        count: count.clamp(1, 3),
                    },
                    next_cursor: Some((sx as f64, sy as f64)),
                },
                Duration::from_millis(cfg.click_settle_ms),
            ))
        }
        HandsAction::Move { x, y } => {
            let (sx, sy) = scale_image_px(x, y, encoded_size, screen_size)?;
            Ok(single(
                PreparedStep::Action {
                    resolved: ResolvedAction::Move { x: sx, y: sy },
                    next_cursor: Some((sx as f64, sy as f64)),
                },
                Duration::from_millis(cfg.click_settle_ms),
            ))
        }
        HandsAction::Drag { x1, y1, x2, y2 } => {
            let (sx1, sy1) = scale_image_px(x1, y1, encoded_size, screen_size)?;
            let (sx2, sy2) = scale_image_px(x2, y2, encoded_size, screen_size)?;
            Ok(single(
                PreparedStep::Action {
                    resolved: ResolvedAction::Drag {
                        x1: sx1,
                        y1: sy1,
                        x2: sx2,
                        y2: sy2,
                    },
                    next_cursor: Some((sx2 as f64, sy2 as f64)),
                },
                Duration::from_millis(cfg.click_settle_ms),
            ))
        }
        HandsAction::Scroll { x, y, dx, dy } => {
            let (sx, sy) = scale_image_px(x, y, encoded_size, screen_size)?;
            let dx = dx.clamp(-MAX_SCROLL_TICKS, MAX_SCROLL_TICKS);
            let dy = dy.clamp(-MAX_SCROLL_TICKS, MAX_SCROLL_TICKS);
            Ok(single(
                PreparedStep::Action {
                    resolved: ResolvedAction::Scroll {
                        x: Some(sx),
                        y: Some(sy),
                        dx,
                        dy,
                    },
                    next_cursor: Some((sx as f64, sy as f64)),
                },
                Duration::from_millis(cfg.click_settle_ms),
            ))
        }
    }
}

/// Encodes a standalone read-only screenshot without mutating any session or cursor state.
pub fn encode_screenshot_outcome(
    frame: &RawFrame,
    screen_size: (u32, u32),
    cfg: &HandsConfig,
    elapsed_ms: u64,
) -> GuiActionOutcome {
    let enc = match encode_frame(frame, cfg.max_width_px, cfg.jpeg_quality) {
        Ok(enc) => enc,
        Err(err) => return GuiActionOutcome::failed(err.to_string(), false),
    };
    GuiActionOutcome::Ok(GuiActionResult {
        frame_id: frame.frame_id,
        width: enc.width,
        height: enc.height,
        screen_width: screen_size.0,
        screen_height: screen_size.1,
        changed: true,
        changed_pct: 100.0,
        elapsed_ms,
        image_base64: STANDARD.encode(&enc.jpeg_bytes),
        mime_type: "image/jpeg".to_owned(),
        crop_region: None,
    })
}

fn encode_crop_raw(
    frame: &RawFrame,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    cfg: &HandsConfig,
) -> Result<(crate::diff::EncodedFrame, CropRegion), String> {
    if !x.is_finite() || !y.is_finite() || !width.is_finite() || !height.is_finite() {
        return Err("crop x, y, width, and height must be finite numbers".to_owned());
    }
    if width <= 0.0 || height <= 0.0 {
        return Err("crop width and height must be > 0".to_owned());
    }
    let full_encoded_size = encoded_dims_for((frame.width, frame.height), cfg.max_width_px);
    let (nx1, ny1) = scale_image_px(x, y, full_encoded_size, (frame.width, frame.height))?;
    let (nx2, ny2) = scale_image_px(
        x + width,
        y + height,
        full_encoded_size,
        (frame.width, frame.height),
    )?;
    let (cropped, ctx) = crop_frame(
        frame,
        nx1 as u32,
        ny1 as u32,
        (nx2.saturating_add(1)) as u32,
        (ny2.saturating_add(1)) as u32,
        MIN_CROP_PX,
    )
    .map_err(|err| err.to_string())?;
    let enc = encode_crop_frame(
        &cropped,
        cfg.max_width_px,
        cfg.jpeg_quality,
        MAX_CROP_UPSCALE,
    )
    .map_err(|err| err.to_string())?;
    let sx = full_encoded_size.0 as f64 / frame.width.max(1) as f64;
    let sy = full_encoded_size.1 as f64 / frame.height.max(1) as f64;
    Ok((
        enc,
        CropRegion {
            origin_x: (ctx.origin_x as f64 * sx).round() as u32,
            origin_y: (ctx.origin_y as f64 * sy).round() as u32,
            width: (ctx.crop_width as f64 * sx).round().max(1.0) as u32,
            height: (ctx.crop_height as f64 * sy).round().max(1.0) as u32,
            full_width: full_encoded_size.0,
            full_height: full_encoded_size.1,
        },
    ))
}

/// Encodes a standalone read-only crop close-up without mutating any session or cursor state.
#[allow(clippy::too_many_arguments)]
pub fn encode_crop_outcome(
    frame: &RawFrame,
    screen_size: (u32, u32),
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    cfg: &HandsConfig,
    elapsed_ms: u64,
) -> GuiActionOutcome {
    let (enc, region) = match encode_crop_raw(frame, x, y, width, height, cfg) {
        Ok(res) => res,
        Err(msg) => return GuiActionOutcome::failed(msg, false),
    };
    GuiActionOutcome::Ok(GuiActionResult {
        frame_id: frame.frame_id,
        width: enc.width,
        height: enc.height,
        screen_width: screen_size.0,
        screen_height: screen_size.1,
        changed: true,
        changed_pct: 100.0,
        elapsed_ms,
        image_base64: STANDARD.encode(&enc.jpeg_bytes),
        mime_type: "image/jpeg".to_owned(),
        crop_region: Some(region),
    })
}

/// Executes a single atomic desktop action and returns the resulting JPEG frame
/// and diff metadata. Pointer coordinates use `image_pixels` against the encoded
/// full-screen dimensions (`max_width_px`).
pub async fn execute_gui_action(
    cancel: &CancellationToken,
    backend: &dyn GuiBackend,
    state: &mut HandsSessionState,
    action: HandsAction,
    cfg: &HandsConfig,
) -> GuiActionOutcome {
    execute_gui_action_with_capture(cancel, backend, state, action, cfg, true).await
}

/// Executes a single atomic desktop action, optionally skipping settle capture
/// and JPEG encoding when `capture_screenshot` is `false` (ignored for
/// read-only `Screenshot` and `Crop` actions).
pub async fn execute_gui_action_with_capture(
    cancel: &CancellationToken,
    backend: &dyn GuiBackend,
    state: &mut HandsSessionState,
    action: HandsAction,
    cfg: &HandsConfig,
    capture_screenshot: bool,
) -> GuiActionOutcome {
    let started = Instant::now();
    let screen_size = backend.screen_size();
    let encoded_size = state
        .last_frame
        .as_ref()
        .map(|f| encoded_dims_for((f.width, f.height), cfg.max_width_px))
        .unwrap_or_else(|| encoded_dims_for(screen_size, cfg.max_width_px));

    if cancel.is_cancelled() {
        state.expected_cursor = None;
        return cancel_outcome();
    }

    let is_read_only = matches!(action, HandsAction::Screenshot | HandsAction::Crop { .. });
    if !is_read_only {
        if state.expected_cursor.is_none() {
            state.expected_cursor = backend.cursor_pos();
        }
        if let Some(reason) =
            check_manual_mouse_move(state.expected_cursor, backend, cfg.mouse_abort_tolerance_px)
        {
            state.expected_cursor = None;
            return GuiActionOutcome::aborted_by_user(reason);
        }
    }

    let crop_request = match &action {
        HandsAction::Crop {
            x,
            y,
            width,
            height,
        } => Some((*x, *y, *width, *height)),
        _ => None,
    };

    let PreparedAction {
        steps,
        settle_budget,
    } = match prepare_hands_action(action, encoded_size, screen_size, cfg) {
        Ok(p) => p,
        Err(msg) => return GuiActionOutcome::failed(msg, false),
    };

    let mut settle_baseline: Option<RawFrame> = None;

    for (step_idx, step) in steps.into_iter().enumerate() {
        if cancel.is_cancelled() {
            state.expected_cursor = None;
            return cancel_outcome();
        }
        if step_idx > 0
            && let Some(reason) =
                check_manual_mouse_move(state.expected_cursor, backend, cfg.mouse_abort_tolerance_px)
        {
            state.expected_cursor = None;
            return GuiActionOutcome::aborted_by_user(reason);
        }
        match step {
            PreparedStep::Sleep(dur) => {
                let poll = Duration::from_millis(cfg.settle_poll_ms);
                let sleep_res = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        state.expected_cursor = None;
                        return cancel_outcome();
                    }
                    maybe_reason = watch_cursor_abort(
                        cancel,
                        backend,
                        state.expected_cursor,
                        poll,
                        cfg.mouse_abort_tolerance_px,
                    ) => maybe_reason,
                    _ = tokio::time::sleep(dur) => None,
                };
                if let Some(reason) = sleep_res {
                    state.expected_cursor = None;
                    return GuiActionOutcome::aborted_by_user(reason);
                }
            }
            PreparedStep::CaptureSettleBaseline => {
                if capture_screenshot && !settle_budget.is_zero() {
                    let baseline = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            state.expected_cursor = None;
                            return cancel_outcome();
                        }
                        res = backend.capture_frame() => match res {
                            Ok(f) => f,
                            Err(err) => {
                                state.expected_cursor = None;
                                return GuiActionOutcome::failed(err.to_string(), true);
                            }
                        },
                    };
                    settle_baseline = Some(baseline);
                }
            }
            PreparedStep::Type(text) => {
                let (type_res, moved_reason) = run_with_cursor_abort(
                    cancel,
                    backend,
                    state.expected_cursor,
                    cfg,
                    |child_cancel| async move {
                        backend.execute_type_chunk(&text, &child_cancel).await
                    },
                )
                .await;
                if let Some(out) = finish_step_result(cancel, state, type_res, moved_reason) {
                    return out;
                }
            }
            PreparedStep::Action {
                resolved,
                next_cursor,
            } => {
                let moves_pointer = matches!(
                    resolved,
                    ResolvedAction::Click { .. }
                        | ResolvedAction::Move { .. }
                        | ResolvedAction::Drag { .. }
                        | ResolvedAction::Scroll { x: Some(_), .. }
                        | ResolvedAction::Scroll { y: Some(_), .. }
                );
                let (action_res, moved_reason) = if !is_read_only && !moves_pointer {
                    run_with_cursor_abort(
                        cancel,
                        backend,
                        state.expected_cursor,
                        cfg,
                        |child_cancel| async move {
                            backend
                                .execute_action_cancelable(&resolved, &child_cancel)
                                .await
                        },
                    )
                    .await
                } else {
                    (
                        backend.execute_action_cancelable(&resolved, cancel).await,
                        None,
                    )
                };
                if let Some(out) = finish_step_result(cancel, state, action_res, moved_reason) {
                    return out;
                }
                if let Some(cursor) = next_cursor {
                    state.expected_cursor = Some(cursor);
                }
                if !is_read_only
                    && moves_pointer
                    && !capture_screenshot
                    && let Some(reason) = check_manual_mouse_move(
                        state.expected_cursor,
                        backend,
                        cfg.mouse_abort_tolerance_px,
                    )
                {
                    state.expected_cursor = None;
                    return GuiActionOutcome::aborted_by_user(reason);
                }
            }
        }
    }

    if !capture_screenshot && !is_read_only {
        let (frame_id, width, height) = state
            .last_frame
            .as_ref()
            .map(|f| {
                let (w, h) = encoded_dims_for((f.width, f.height), cfg.max_width_px);
                (f.frame_id, w, h)
            })
            .unwrap_or((0, encoded_size.0, encoded_size.1));
        return GuiActionOutcome::Ok(GuiActionResult {
            frame_id,
            width,
            height,
            screen_width: screen_size.0,
            screen_height: screen_size.1,
            changed: false,
            changed_pct: 0.0,
            elapsed_ms: started.elapsed().as_millis() as u64,
            image_base64: String::new(),
            mime_type: "image/jpeg".to_owned(),
            crop_region: None,
        });
    }

    let settle_expected_cursor = if is_read_only {
        None
    } else {
        state.expected_cursor
    };
    let frame = match capture_after_settle(
        cancel,
        backend,
        settle_baseline.as_ref().or(state.last_frame.as_ref()),
        settle_expected_cursor,
        settle_budget,
        Duration::from_millis(cfg.settle_poll_ms),
        cfg,
    )
    .await
    {
        Ok(f) => f,
        Err(outcome) => {
            if matches!(outcome, GuiActionOutcome::AbortedByUser { .. }) {
                state.expected_cursor = None;
            }
            return outcome;
        }
    };

    let (changed, changed_pct) = match state.last_frame.as_ref() {
        Some(prev) => {
            let ratio = frame_diff_ratio(prev, &frame, &cfg.diff);
            (
                frames_changed(prev, &frame, &cfg.diff),
                (ratio as f64) * 100.0,
            )
        }
        None => (true, 100.0),
    };

    let (encoded, crop_region) = if let Some((x, y, w, h)) = crop_request {
        match encode_crop_raw(&frame, x, y, w, h, cfg) {
            Ok((enc, region)) => (enc, Some(region)),
            Err(msg) => return GuiActionOutcome::failed(msg, false),
        }
    } else {
        let enc = match encode_frame(&frame, cfg.max_width_px, cfg.jpeg_quality) {
            Ok(enc) => enc,
            Err(err) => return GuiActionOutcome::failed(err.to_string(), false),
        };
        (enc, None)
    };
    let image_base64 = STANDARD.encode(&encoded.jpeg_bytes);
    let frame_id = frame.frame_id;
    state.last_frame = Some(frame);
    if !is_read_only && state.expected_cursor.is_none() {
        state.expected_cursor = backend.cursor_pos();
    }

    GuiActionOutcome::Ok(GuiActionResult {
        frame_id,
        width: encoded.width,
        height: encoded.height,
        screen_width: screen_size.0,
        screen_height: screen_size.1,
        changed,
        changed_pct,
        elapsed_ms: started.elapsed().as_millis() as u64,
        image_base64,
        mime_type: "image/jpeg".to_owned(),
        crop_region,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub enum RecordedHandsOp {
    Action(ResolvedAction),
    TypeChunk(String),
}

struct MockHandsState {
    frames: Vec<RawFrame>,
    frame_idx: usize,
    cursor: Option<(f64, f64)>,
    events: Vec<RecordedHandsOp>,
}

/// Minimal in-memory `GuiBackend` for unit testing `execute_gui_action`.
#[derive(Clone)]
pub struct MockGuiHandsBackend {
    screen_size: (u32, u32),
    state: Arc<Mutex<MockHandsState>>,
}

impl MockGuiHandsBackend {
    pub fn new(screen_size: (u32, u32), frames: Vec<RawFrame>) -> Self {
        Self {
            screen_size,
            state: Arc::new(Mutex::new(MockHandsState {
                frames,
                frame_idx: 0,
                cursor: None,
                events: Vec::new(),
            })),
        }
    }

    pub fn set_cursor(&self, pos: (f64, f64)) {
        self.state.lock().unwrap().cursor = Some(pos);
    }

    pub fn recorded_events(&self) -> Vec<RecordedHandsOp> {
        self.state.lock().unwrap().events.clone()
    }
}

impl GuiBackend for MockGuiHandsBackend {
    fn screen_size(&self) -> (u32, u32) {
        self.screen_size
    }

    fn capture_frame<'a>(&'a self) -> BoxFuture<'a, Result<RawFrame, GuiBackendError>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            if st.frames.is_empty() {
                return Err(GuiBackendError::Capture("no mock frames".into()));
            }
            let idx = st.frame_idx.min(st.frames.len() - 1);
            let frame = st.frames[idx].clone();
            if st.frame_idx + 1 < st.frames.len() {
                st.frame_idx += 1;
            }
            Ok(frame)
        })
    }

    fn execute<'a>(&'a self, op: BackendOp<'a>) -> BoxFuture<'a, Result<(), GuiBackendError>> {
        Box::pin(async move {
            let mut st = self.state.lock().unwrap();
            match op {
                BackendOp::Action(action) => {
                    match action {
                        ResolvedAction::Click { x, y, .. } | ResolvedAction::Move { x, y } => {
                            st.cursor = Some((*x as f64, *y as f64));
                        }
                        ResolvedAction::Drag { x2, y2, .. } => {
                            st.cursor = Some((*x2 as f64, *y2 as f64));
                        }
                        ResolvedAction::Scroll {
                            x: Some(x),
                            y: Some(y),
                            ..
                        } => {
                            st.cursor = Some((*x as f64, *y as f64));
                        }
                        _ => {}
                    }
                    st.events.push(RecordedHandsOp::Action(action.clone()));
                }
                BackendOp::TypeChunk(chunk) => {
                    st.events.push(RecordedHandsOp::TypeChunk(chunk.to_owned()));
                }
            }
            Ok(())
        })
    }

    fn cursor_pos(&self) -> Option<(f64, f64)> {
        self.state.lock().unwrap().cursor
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cfg() -> HandsConfig {
        HandsConfig {
            click_settle_ms: 0,
            type_settle_ms: 0,
            type_focus_delay_ms: 0,
            settle_poll_ms: 10,
            ..HandsConfig::default()
        }
    }

    #[tokio::test]
    async fn screenshot_returns_raw_base64_and_diffs_against_last_frame() {
        let cancel = CancellationToken::new();
        let f1 = RawFrame::solid_rgba(1920, 1080, [10, 20, 30, 255]);
        let backend = MockGuiHandsBackend::new((1920, 1080), vec![f1.clone(), f1]);
        let mut state = HandsSessionState::default();
        state.prepare_for_holder("w-1");

        let out1 = execute_gui_action(
            &cancel,
            &backend,
            &mut state,
            HandsAction::Screenshot,
            &test_cfg(),
        )
        .await;
        let GuiActionOutcome::Ok(r1) = out1 else {
            panic!("expected Ok, got {out1:?}");
        };
        assert!(r1.changed);
        assert_eq!(r1.changed_pct, 100.0);
        assert_eq!((r1.width, r1.height), (1280, 720));
        assert_eq!((r1.screen_width, r1.screen_height), (1920, 1080));
        assert_eq!(r1.mime_type, "image/jpeg");
        assert!(
            !r1.image_base64.starts_with("data:"),
            "image_base64 must be raw base64, not a data URL"
        );
        let decoded = STANDARD.decode(&r1.image_base64).expect("valid base64");
        assert!(decoded.starts_with(&[0xff, 0xd8]), "expected JPEG SOI header");

        let out2 = execute_gui_action(
            &cancel,
            &backend,
            &mut state,
            HandsAction::Screenshot,
            &test_cfg(),
        )
        .await;
        let GuiActionOutcome::Ok(r2) = out2 else {
            panic!("expected Ok, got {out2:?}");
        };
        assert!(!r2.changed);
        assert_eq!(r2.changed_pct, 0.0);
    }

    #[tokio::test]
    async fn click_scales_image_pixels_and_updates_expected_cursor() {
        let cancel = CancellationToken::new();
        let f1 = RawFrame::solid_rgba(1920, 1080, [10, 20, 30, 255]);
        let backend = MockGuiHandsBackend::new((1920, 1080), vec![f1]);
        let mut state = HandsSessionState::default();
        state.prepare_for_holder("w-1");

        let out = execute_gui_action(
            &cancel,
            &backend,
            &mut state,
            HandsAction::Click {
                x: 640.0,
                y: 360.0,
                button: ClickButton::Left,
                count: 1,
            },
            &test_cfg(),
        )
        .await;
        assert!(matches!(out, GuiActionOutcome::Ok(_)));
        assert_eq!(state.expected_cursor, Some((960.0, 540.0)));
        assert_eq!(
            backend.recorded_events(),
            vec![RecordedHandsOp::Action(ResolvedAction::Click {
                x: 960,
                y: 540,
                button: ClickButton::Left,
                count: 1,
            })]
        );
    }

    #[tokio::test]
    async fn manual_mouse_move_before_pointer_action_aborts_by_user() {
        let cancel = CancellationToken::new();
        let f1 = RawFrame::solid_rgba(1920, 1080, [10, 20, 30, 255]);
        let backend = MockGuiHandsBackend::new((1920, 1080), vec![f1]);
        backend.set_cursor((100.0, 100.0));
        let mut state = HandsSessionState {
            expected_cursor: Some((500.0, 500.0)),
            last_holder_worker_id: Some("w-1".into()),
            ..HandsSessionState::default()
        };

        let out = execute_gui_action(
            &cancel,
            &backend,
            &mut state,
            HandsAction::Click {
                x: 10.0,
                y: 10.0,
                button: ClickButton::Left,
                count: 1,
            },
            &test_cfg(),
        )
        .await;
        assert!(matches!(
            out,
            GuiActionOutcome::AbortedByUser {
                reason: HandsAbortReason::ManualMouseMove,
                ..
            }
        ));
        assert!(backend.recorded_events().is_empty());
    }

    #[tokio::test]
    async fn type_empty_rejected_and_non_empty_runs_chunk() {
        let cancel = CancellationToken::new();
        let f1 = RawFrame::solid_rgba(64, 36, [10, 20, 30, 255]);
        let backend = MockGuiHandsBackend::new((64, 36), vec![f1]);
        let mut state = HandsSessionState::default();
        let cfg = test_cfg();

        let bad = execute_gui_action(
            &cancel,
            &backend,
            &mut state,
            HandsAction::Type {
                text: String::new(),
                point: None,
            },
            &cfg,
        )
        .await;
        assert!(matches!(
            bad,
            GuiActionOutcome::Failed {
                retryable: false,
                ..
            }
        ));

        let bad_with_point = execute_gui_action(
            &cancel,
            &backend,
            &mut state,
            HandsAction::Type {
                text: String::new(),
                point: Some((10.0, 10.0)),
            },
            &cfg,
        )
        .await;
        assert!(matches!(
            bad_with_point,
            GuiActionOutcome::Failed {
                retryable: false,
                ..
            }
        ));
        assert!(backend.recorded_events().is_empty());

        let ok = execute_gui_action(
            &cancel,
            &backend,
            &mut state,
            HandsAction::Type {
                text: "hello".into(),
                point: None,
            },
            &cfg,
        )
        .await;
        assert!(matches!(ok, GuiActionOutcome::Ok(_)));
        assert_eq!(
            backend.recorded_events(),
            vec![RecordedHandsOp::TypeChunk("hello".into())]
        );
    }

    #[tokio::test]
    async fn type_with_point_clicks_then_types_and_updates_cursor() {
        let cancel = CancellationToken::new();
        let f1 = RawFrame::solid_rgba(1920, 1080, [10, 20, 30, 255]);
        let backend = MockGuiHandsBackend::new((1920, 1080), vec![f1]);
        let mut state = HandsSessionState::default();
        let cfg = test_cfg();

        let out = execute_gui_action(
            &cancel,
            &backend,
            &mut state,
            HandsAction::Type {
                text: "shortcuts".into(),
                point: Some((640.0, 360.0)),
            },
            &cfg,
        )
        .await;
        assert!(matches!(out, GuiActionOutcome::Ok(_)));
        assert_eq!(state.expected_cursor, Some((960.0, 540.0)));
        assert_eq!(
            backend.recorded_events(),
            vec![
                RecordedHandsOp::Action(ResolvedAction::Click {
                    x: 960,
                    y: 540,
                    button: ClickButton::Left,
                    count: 1,
                }),
                RecordedHandsOp::TypeChunk("shortcuts".into()),
            ]
        );
    }

    #[tokio::test]
    async fn type_with_point_aborts_before_typing_on_cancel_or_manual_mouse_move() {
        let cancel = CancellationToken::new();
        let f1 = RawFrame::solid_rgba(64, 36, [10, 20, 30, 255]);
        let backend = MockGuiHandsBackend::new((64, 36), vec![f1.clone()]);
        let mut state = HandsSessionState::default();
        let cfg = HandsConfig {
            type_focus_delay_ms: 120,
            ..test_cfg()
        };
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            cancel_clone.cancel();
        });
        let cancelled = execute_gui_action(
            &cancel,
            &backend,
            &mut state,
            HandsAction::Type {
                text: "never".into(),
                point: Some((10.0, 10.0)),
            },
            &cfg,
        )
        .await;
        assert!(matches!(
            cancelled,
            GuiActionOutcome::AbortedByUser {
                reason: HandsAbortReason::Cancelled,
                ..
            }
        ));
        assert_eq!(state.expected_cursor, None);
        assert_eq!(
            backend.recorded_events(),
            vec![RecordedHandsOp::Action(ResolvedAction::Click {
                x: 10,
                y: 10,
                button: ClickButton::Left,
                count: 1,
            })]
        );

        struct MoveAfterClickBackend {
            events: Arc<Mutex<Vec<RecordedHandsOp>>>,
            cursor: Arc<Mutex<Option<(f64, f64)>>>,
            frame: RawFrame,
        }
        impl GuiBackend for MoveAfterClickBackend {
            fn screen_size(&self) -> (u32, u32) {
                (64, 36)
            }
            fn capture_frame<'a>(&'a self) -> BoxFuture<'a, Result<RawFrame, GuiBackendError>> {
                Box::pin(async move { Ok(self.frame.clone()) })
            }
            fn execute<'a>(&'a self, op: BackendOp<'a>) -> BoxFuture<'a, Result<(), GuiBackendError>> {
                Box::pin(async move {
                    match op {
                        BackendOp::Action(a) => {
                            self.events.lock().unwrap().push(RecordedHandsOp::Action(a.clone()));
                            if matches!(a, ResolvedAction::Click { .. }) {
                                *self.cursor.lock().unwrap() = Some((60.0, 30.0));
                            }
                        }
                        BackendOp::TypeChunk(s) => {
                            self.events
                                .lock()
                                .unwrap()
                                .push(RecordedHandsOp::TypeChunk(s.to_owned()));
                        }
                    }
                    Ok(())
                })
            }
            fn cursor_pos(&self) -> Option<(f64, f64)> {
                *self.cursor.lock().unwrap()
            }
        }
        let events = Arc::new(Mutex::new(Vec::new()));
        let move_backend = MoveAfterClickBackend {
            events: events.clone(),
            cursor: Arc::new(Mutex::new(None)),
            frame: f1,
        };
        let mut state2 = HandsSessionState::default();
        let moved = execute_gui_action(
            &CancellationToken::new(),
            &move_backend,
            &mut state2,
            HandsAction::Type {
                text: "never".into(),
                point: Some((10.0, 10.0)),
            },
            &test_cfg(),
        )
        .await;
        assert!(matches!(
            moved,
            GuiActionOutcome::AbortedByUser {
                reason: HandsAbortReason::ManualMouseMove,
                ..
            }
        ));
        assert_eq!(state2.expected_cursor, None);
        assert_eq!(
            *events.lock().unwrap(),
            vec![RecordedHandsOp::Action(ResolvedAction::Click {
                x: 10,
                y: 10,
                button: ClickButton::Left,
                count: 1,
            })]
        );
    }

    #[tokio::test]
    async fn type_with_point_waits_for_typed_frame_instead_of_exiting_on_click_frame() {
        let cancel = CancellationToken::new();
        let f_before = RawFrame::solid_rgba(64, 36, [10, 20, 30, 255]);
        let f_clicked = RawFrame::solid_rgba(64, 36, [80, 90, 100, 255]);
        let f_typed = RawFrame::solid_rgba(64, 36, [200, 210, 220, 255]);
        let backend = MockGuiHandsBackend::new(
            (64, 36),
            vec![
                f_clicked.clone(),
                f_clicked.clone(),
                f_clicked.clone(),
                f_clicked.clone(),
                f_typed.clone(),
                f_typed.clone(),
                f_typed.clone(),
            ],
        );
        let mut state = HandsSessionState {
            last_frame: Some(f_before),
            ..HandsSessionState::default()
        };
        let cfg = HandsConfig {
            click_settle_ms: 400,
            type_settle_ms: 200,
            type_focus_delay_ms: 0,
            settle_poll_ms: 10,
            ..HandsConfig::default()
        };

        let out = execute_gui_action(
            &cancel,
            &backend,
            &mut state,
            HandsAction::Type {
                text: "query".into(),
                point: Some((10.0, 10.0)),
            },
            &cfg,
        )
        .await;
        let GuiActionOutcome::Ok(res) = out else {
            panic!("expected Ok, got {out:?}");
        };
        assert!(res.changed);
        assert_eq!(
            state.last_frame.as_ref().unwrap().rgba[0],
            f_typed.rgba[0],
            "click+type must settle until the typed frame arrives instead of returning the post-click frame"
        );
    }

    #[tokio::test]
    async fn read_only_screenshot_and_crop_ignore_cursor_drift_and_keep_expected_cursor() {
        assert_eq!(DEFAULT_MOUSE_ABORT_TOLERANCE_PX, 12.0);
        assert_eq!(DEFAULT_STILL_CURSOR_WAIT_MS, 2_000);
        assert_eq!(DEFAULT_STILL_CURSOR_TOLERANCE_PX, 4.0);
        assert_eq!(DEFAULT_TIMELINE_IDLE_GAP_CHECK_MS, 120);
        let cancel = CancellationToken::new();
        let f1 = RawFrame::solid_rgba(64, 36, [10, 20, 30, 255]);
        let backend = MockGuiHandsBackend::new((64, 36), vec![f1]);
        backend.set_cursor((100.0, 200.0));
        let mut state = HandsSessionState::default();
        let cfg = test_cfg();

        let out = execute_gui_action(&cancel, &backend, &mut state, HandsAction::Screenshot, &cfg).await;
        assert!(matches!(out, GuiActionOutcome::Ok(_)));
        assert_eq!(state.expected_cursor, None);

        state.expected_cursor = Some((500.0, 500.0));
        backend.set_cursor((10.0, 10.0));
        let shot = execute_gui_action(&cancel, &backend, &mut state, HandsAction::Screenshot, &cfg).await;
        assert!(matches!(shot, GuiActionOutcome::Ok(_)));
        assert_eq!(state.expected_cursor, Some((500.0, 500.0)));

        let crop = execute_gui_action(
            &cancel,
            &backend,
            &mut state,
            HandsAction::Crop {
                x: 10.0,
                y: 10.0,
                width: 20.0,
                height: 20.0,
            },
            &cfg,
        )
        .await;
        assert!(matches!(crop, GuiActionOutcome::Ok(_)));
        assert_eq!(state.expected_cursor, Some((500.0, 500.0)));

        let click = execute_gui_action(
            &cancel,
            &backend,
            &mut state,
            HandsAction::Click {
                x: 10.0,
                y: 10.0,
                button: ClickButton::Left,
                count: 1,
            },
            &cfg,
        )
        .await;
        assert!(matches!(
            click,
            GuiActionOutcome::AbortedByUser {
                reason: HandsAbortReason::ManualMouseMove,
                ..
            }
        ));
        assert_eq!(state.expected_cursor, None);
    }

    #[tokio::test]
    async fn manual_mouse_move_cancels_mid_type_and_mid_wait() {
        struct SlowTypeBackend {
            cursor: Arc<Mutex<Option<(f64, f64)>>>,
            frame: RawFrame,
            typed_chars: Arc<Mutex<usize>>,
        }
        impl GuiBackend for SlowTypeBackend {
            fn screen_size(&self) -> (u32, u32) {
                (64, 36)
            }
            fn capture_frame<'a>(&'a self) -> BoxFuture<'a, Result<RawFrame, GuiBackendError>> {
                Box::pin(async move { Ok(self.frame.clone()) })
            }
            fn execute<'a>(&'a self, _op: BackendOp<'a>) -> BoxFuture<'a, Result<(), GuiBackendError>> {
                Box::pin(async move { Ok(()) })
            }
            fn execute_type_chunk<'a>(
                &'a self,
                chunk: &'a str,
                cancel: &'a CancellationToken,
            ) -> BoxFuture<'a, Result<(), GuiBackendError>> {
                Box::pin(async move {
                    for _ in chunk.chars() {
                        if cancel.is_cancelled() {
                            return Err(GuiBackendError::Input("type cancelled".into()));
                        }
                        *self.typed_chars.lock().unwrap() += 1;
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                return Err(GuiBackendError::Input("type cancelled".into()));
                            }
                            _ = tokio::time::sleep(Duration::from_millis(25)) => {}
                        }
                    }
                    Ok(())
                })
            }
            fn cursor_pos(&self) -> Option<(f64, f64)> {
                *self.cursor.lock().unwrap()
            }
        }

        let cursor = Arc::new(Mutex::new(Some((50.0, 50.0))));
        let typed_chars = Arc::new(Mutex::new(0usize));
        let backend = SlowTypeBackend {
            cursor: Arc::clone(&cursor),
            frame: RawFrame::solid_rgba(64, 36, [0, 0, 0, 255]),
            typed_chars: Arc::clone(&typed_chars),
        };
        let mut state = HandsSessionState::default();
        let cfg = HandsConfig {
            type_settle_ms: 0,
            settle_poll_ms: 10,
            ..HandsConfig::default()
        };

        let cursor_mover = Arc::clone(&cursor);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(35)).await;
            *cursor_mover.lock().unwrap() = Some((80.0, 50.0));
        });
        let type_out = execute_gui_action(
            &CancellationToken::new(),
            &backend,
            &mut state,
            HandsAction::Type {
                text: "abcdefghijklmnop".into(),
                point: None,
            },
            &cfg,
        )
        .await;
        assert!(matches!(
            type_out,
            GuiActionOutcome::AbortedByUser {
                reason: HandsAbortReason::ManualMouseMove,
                ..
            }
        ));
        assert!(*typed_chars.lock().unwrap() < 16);
        assert_eq!(state.expected_cursor, None);
    }

    #[test]
    fn holder_change_clears_last_frame_and_expected_cursor() {
        let mut state = HandsSessionState {
            last_frame: Some(RawFrame::solid_rgba(8, 8, [0, 0, 0, 255])),
            expected_cursor: Some((12.0, 34.0)),
            last_holder_worker_id: Some("w-a".into()),
        };
        state.prepare_for_holder("w-a");
        assert!(state.last_frame.is_some());
        assert_eq!(state.expected_cursor, Some((12.0, 34.0)));

        state.prepare_for_holder("w-b");
        assert!(state.last_frame.is_none());
        assert!(state.expected_cursor.is_none());
        assert_eq!(state.last_holder_worker_id.as_deref(), Some("w-b"));
    }

    #[tokio::test]
    async fn manual_mouse_move_clears_expected_cursor_and_blocks_type_key() {
        let cancel = CancellationToken::new();
        let f1 = RawFrame::solid_rgba(1920, 1080, [10, 20, 30, 255]);
        let backend = MockGuiHandsBackend::new((1920, 1080), vec![f1]);
        backend.set_cursor((100.0, 100.0));
        let mut state = HandsSessionState {
            expected_cursor: Some((500.0, 500.0)),
            last_holder_worker_id: Some("w-1".into()),
            ..HandsSessionState::default()
        };

        let out = execute_gui_action(
            &cancel,
            &backend,
            &mut state,
            HandsAction::Type {
                text: "blocked".into(),
                point: None,
            },
            &test_cfg(),
        )
        .await;
        assert!(matches!(
            out,
            GuiActionOutcome::AbortedByUser {
                reason: HandsAbortReason::ManualMouseMove,
                ..
            }
        ));
        assert_eq!(state.expected_cursor, None);
        assert!(backend.recorded_events().is_empty());

        // Subsequent key action after cursor reset does not hit stale ManualMouseMove.
        let out_key = execute_gui_action(
            &cancel,
            &backend,
            &mut state,
            HandsAction::Key {
                combo: "  ctrl+plus ".into(),
            },
            &test_cfg(),
        )
        .await;
        assert!(matches!(out_key, GuiActionOutcome::Ok(_)));
        assert_eq!(
            backend.recorded_events(),
            vec![RecordedHandsOp::Action(ResolvedAction::Key {
                combo: "ctrl+plus".into(),
            })]
        );
    }

    #[tokio::test]
    async fn move_drag_scroll_and_invalid_key_behave_correctly() {
        let cancel = CancellationToken::new();
        let f1 = RawFrame::solid_rgba(1920, 1080, [10, 20, 30, 255]);
        let f2 = RawFrame::solid_rgba(1920, 1080, [200, 210, 220, 255]);
        let backend = MockGuiHandsBackend::new((1920, 1080), vec![f1, f2]);
        let mut state = HandsSessionState::default();

        let mv = execute_gui_action(
            &cancel,
            &backend,
            &mut state,
            HandsAction::Move { x: 640.0, y: 360.0 },
            &test_cfg(),
        )
        .await;
        assert!(matches!(mv, GuiActionOutcome::Ok(_)));
        assert_eq!(state.expected_cursor, Some((960.0, 540.0)));

        let dr = execute_gui_action(
            &cancel,
            &backend,
            &mut state,
            HandsAction::Drag {
                x1: 100.0,
                y1: 100.0,
                x2: 200.0,
                y2: 200.0,
            },
            &test_cfg(),
        )
        .await;
        assert!(matches!(dr, GuiActionOutcome::Ok(_)));
        assert_eq!(state.expected_cursor, Some((300.0, 300.0)));

        let sc = execute_gui_action(
            &cancel,
            &backend,
            &mut state,
            HandsAction::Scroll {
                x: 320.0,
                y: 180.0,
                dx: 0,
                dy: -3,
            },
            &test_cfg(),
        )
        .await;
        assert!(matches!(sc, GuiActionOutcome::Ok(_)));
        assert_eq!(state.expected_cursor, Some((480.0, 270.0)));

        let bad_key = execute_gui_action(
            &cancel,
            &backend,
            &mut state,
            HandsAction::Key {
                combo: "   ".into(),
            },
            &test_cfg(),
        )
        .await;
        assert!(matches!(
            bad_key,
            GuiActionOutcome::Failed {
                retryable: false,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn crop_returns_upscaled_region_and_keeps_full_last_frame() {
        let cancel = CancellationToken::new();
        let f1 = RawFrame::solid_rgba(1920, 1080, [15, 25, 35, 255]);
        let backend = MockGuiHandsBackend::new((1920, 1080), vec![f1.clone(), f1]);
        let mut state = HandsSessionState::default();

        let bad = execute_gui_action(
            &cancel,
            &backend,
            &mut state,
            HandsAction::Crop {
                x: 100.0,
                y: 100.0,
                width: 0.0,
                height: 50.0,
            },
            &test_cfg(),
        )
        .await;
        assert!(matches!(
            bad,
            GuiActionOutcome::Failed {
                retryable: false,
                ..
            }
        ));

        let out = execute_gui_action(
            &cancel,
            &backend,
            &mut state,
            HandsAction::Crop {
                x: 455.0,
                y: 155.0,
                width: 180.0,
                height: 180.0,
            },
            &test_cfg(),
        )
        .await;
        let GuiActionOutcome::Ok(res) = out else {
            panic!("expected Ok, got {out:?}");
        };
        let region = res.crop_region.expect("crop_region set");
        assert_eq!(region.full_width, 1280);
        assert_eq!(region.full_height, 720);
        assert_eq!(region.origin_x, 455);
        assert_eq!(region.origin_y, 155);
        assert!((179..=182).contains(&region.width), "got {region:?}");
        assert!((179..=182).contains(&region.height), "got {region:?}");
        // Crop is upscaled (~3x) for sharp reading.
        assert!(res.width > 500 && res.height > 500, "got {}x{}", res.width, res.height);
        // Full-screen frame is preserved so next click still maps in 1280x720.
        let kept = state.last_frame.as_ref().expect("last_frame kept");
        assert_eq!((kept.width, kept.height), (1920, 1080));
        // Second identical crop reports changed=false against the full frame.
        let out2 = execute_gui_action(
            &cancel,
            &backend,
            &mut state,
            HandsAction::Crop {
                x: 455.0,
                y: 155.0,
                width: 180.0,
                height: 180.0,
            },
            &test_cfg(),
        )
        .await;
        let GuiActionOutcome::Ok(res2) = out2 else {
            panic!("expected Ok");
        };
        assert!(!res2.changed);

        backend.set_cursor((10.0, 10.0));
        state.expected_cursor = Some((900.0, 500.0));
        let ro_shot = execute_gui_action(
            &cancel,
            &backend,
            &mut state,
            HandsAction::Screenshot,
            &test_cfg(),
        )
        .await;
        assert!(matches!(ro_shot, GuiActionOutcome::Ok(_)));
        assert_eq!(state.expected_cursor, Some((900.0, 500.0)));

        let ro_crop = execute_gui_action(
            &cancel,
            &backend,
            &mut state,
            HandsAction::Crop {
                x: 100.0,
                y: 100.0,
                width: 80.0,
                height: 80.0,
            },
            &test_cfg(),
        )
        .await;
        assert!(matches!(ro_crop, GuiActionOutcome::Ok(_)));
        assert_eq!(state.expected_cursor, Some((900.0, 500.0)));
    }

    #[tokio::test]
    async fn capture_after_settle_waits_for_fade_animation_to_stabilize() {
        let cancel = CancellationToken::new();
        let prev = RawFrame::solid_rgba(64, 36, [0, 0, 0, 255]);
        let fade1 = RawFrame::solid_rgba(64, 36, [30, 30, 30, 255]);
        let fade2 = RawFrame::solid_rgba(64, 36, [90, 90, 90, 255]);
        let final_frame = RawFrame::solid_rgba(64, 36, [200, 200, 200, 255]);
        let final_id = final_frame.frame_id;
        let backend = MockGuiHandsBackend::new(
            (64, 36),
            vec![fade1, fade2, final_frame.clone(), final_frame.clone(), final_frame],
        );
        let cfg = HandsConfig {
            click_settle_ms: 400,
            settle_poll_ms: 10,
            ..HandsConfig::default()
        };
        let settled = capture_after_settle(
            &cancel,
            &backend,
            Some(&prev),
            None,
            Duration::from_millis(400),
            Duration::from_millis(10),
            &cfg,
        )
        .await
        .expect("settled frame");
        assert!(
            settled.frame_id >= final_id,
            "must not return mid-fade frame (got frame_id={}, expected >= {})",
            settled.frame_id,
            final_id
        );
    }

    #[tokio::test]
    async fn capture_after_settle_static_without_prev_frame_returns_quickly() {
        let cancel = CancellationToken::new();
        let f1 = RawFrame::solid_rgba(64, 36, [40, 40, 40, 255]);
        let backend = MockGuiHandsBackend::new((64, 36), vec![f1]);
        let cfg = HandsConfig {
            click_settle_ms: 450,
            settle_poll_ms: 10,
            ..HandsConfig::default()
        };
        let t0 = Instant::now();
        let settled = capture_after_settle(
            &cancel,
            &backend,
            None,
            None,
            Duration::from_millis(450),
            Duration::from_millis(10),
            &cfg,
        )
        .await
        .expect("settled frame");
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_millis(150),
            "static screen with no prev_frame should settle in ~1 extra poll, took {elapsed:?}"
        );
        assert_eq!(settled.rgba[0], 40);
    }

    #[tokio::test]
    async fn capture_after_settle_waits_for_slow_cumulative_fade() {
        let cancel = CancellationToken::new();
        let prev = RawFrame::solid_rgba(64, 36, [0, 0, 0, 255]);
        let step1 = RawFrame::solid_rgba(64, 36, [4, 4, 4, 255]);
        let step2 = RawFrame::solid_rgba(64, 36, [8, 8, 8, 255]);
        let step3 = RawFrame::solid_rgba(64, 36, [12, 12, 12, 255]);
        let step4 = RawFrame::solid_rgba(64, 36, [16, 16, 16, 255]);
        let step5 = RawFrame::solid_rgba(64, 36, [20, 20, 20, 255]);
        let final_frame = RawFrame::solid_rgba(64, 36, [24, 24, 24, 255]);
        let final_id = final_frame.frame_id;
        let backend = MockGuiHandsBackend::new(
            (64, 36),
            vec![
                step1,
                step2,
                step3,
                step4,
                step5,
                final_frame.clone(),
                final_frame.clone(),
                final_frame,
            ],
        );
        let cfg = HandsConfig {
            click_settle_ms: 450,
            settle_poll_ms: 10,
            ..HandsConfig::default()
        };
        let settled = capture_after_settle(
            &cancel,
            &backend,
            Some(&prev),
            None,
            Duration::from_millis(450),
            Duration::from_millis(10),
            &cfg,
        )
        .await
        .expect("settled frame");
        assert_eq!(
            settled.frame_id, final_id,
            "must not return mid-fade frame (got frame_id={}, expected {})",
            settled.frame_id, final_id
        );
    }

    #[tokio::test]
    async fn capture_after_settle_ambient_motion_returns_at_budget() {
        let cancel = CancellationToken::new();
        let prev = RawFrame::solid_rgba(64, 36, [0, 0, 0, 255]);
        let frames: Vec<RawFrame> = (1u8..=20)
            .map(|i| {
                let v = i.wrapping_mul(20);
                RawFrame::solid_rgba(64, 36, [v, v, v, 255])
            })
            .collect();
        let backend = MockGuiHandsBackend::new((64, 36), frames);
        let cfg = HandsConfig {
            click_settle_ms: 80,
            settle_poll_ms: 10,
            ..HandsConfig::default()
        };
        let t0 = Instant::now();
        let settled = capture_after_settle(
            &cancel,
            &backend,
            Some(&prev),
            None,
            Duration::from_millis(80),
            Duration::from_millis(10),
            &cfg,
        )
        .await
        .expect("should return latest frame when budget expires");
        let elapsed = t0.elapsed();
        assert!(
            elapsed >= Duration::from_millis(80) && elapsed < Duration::from_millis(400),
            "ambient motion should return cleanly at settle budget (80ms), took {elapsed:?}"
        );
        assert_ne!(settled.frame_id, prev.frame_id);
    }

    #[tokio::test]
    async fn scroll_clamps_dx_dy_to_max_scroll_ticks() {
        let cancel = CancellationToken::new();
        let f1 = RawFrame::solid_rgba(1920, 1080, [10, 20, 30, 255]);
        let backend = MockGuiHandsBackend::new((1920, 1080), vec![f1]);
        let mut state = HandsSessionState::default();

        let out = execute_gui_action(
            &cancel,
            &backend,
            &mut state,
            HandsAction::Scroll {
                x: 640.0,
                y: 360.0,
                dx: 999,
                dy: -999,
            },
            &test_cfg(),
        )
        .await;
        assert!(matches!(out, GuiActionOutcome::Ok(_)));
        assert_eq!(
            backend.recorded_events(),
            vec![RecordedHandsOp::Action(ResolvedAction::Scroll {
                x: Some(960),
                y: Some(540),
                dx: MAX_SCROLL_TICKS,
                dy: -MAX_SCROLL_TICKS,
            })]
        );
    }

    #[tokio::test]
    async fn execute_gui_action_awaits_backend_release_on_cancel() {
        struct CancelReleaseBackend {
            events: Arc<Mutex<Vec<&'static str>>>,
            cancel: CancellationToken,
            frame: RawFrame,
        }

        impl GuiBackend for CancelReleaseBackend {
            fn screen_size(&self) -> (u32, u32) {
                (64, 36)
            }
            fn capture_frame<'a>(&'a self) -> BoxFuture<'a, Result<RawFrame, GuiBackendError>> {
                let frame = self.frame.clone();
                Box::pin(async move { Ok(frame) })
            }
            fn execute<'a>(&'a self, _op: BackendOp<'a>) -> BoxFuture<'a, Result<(), GuiBackendError>> {
                Box::pin(async move { Ok(()) })
            }
            fn execute_action_cancelable<'a>(
                &'a self,
                _action: &'a ResolvedAction,
                _cancel: &'a CancellationToken,
            ) -> BoxFuture<'a, Result<(), GuiBackendError>> {
                let events = self.events.clone();
                let cancel = self.cancel.clone();
                Box::pin(async move {
                    events.lock().unwrap().push("action_press");
                    cancel.cancel();
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    events.lock().unwrap().push("action_release");
                    Err(GuiBackendError::Input("action cancelled".into()))
                })
            }
            fn execute_type_chunk<'a>(
                &'a self,
                _chunk: &'a str,
                _cancel: &'a CancellationToken,
            ) -> BoxFuture<'a, Result<(), GuiBackendError>> {
                let events = self.events.clone();
                let cancel = self.cancel.clone();
                Box::pin(async move {
                    events.lock().unwrap().push("type_press");
                    cancel.cancel();
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    events.lock().unwrap().push("type_release");
                    Err(GuiBackendError::Input("type cancelled".into()))
                })
            }
        }

        let cancel1 = CancellationToken::new();
        let events = Arc::new(Mutex::new(Vec::new()));
        let backend = CancelReleaseBackend {
            events: events.clone(),
            cancel: cancel1.clone(),
            frame: RawFrame::solid_rgba(64, 36, [0, 0, 0, 255]),
        };
        let mut state = HandsSessionState {
            expected_cursor: Some((10.0, 10.0)),
            ..HandsSessionState::default()
        };

        let out1 = execute_gui_action(
            &cancel1,
            &backend,
            &mut state,
            HandsAction::Drag {
                x1: 1.0,
                y1: 1.0,
                x2: 20.0,
                y2: 20.0,
            },
            &test_cfg(),
        )
        .await;
        assert!(matches!(out1, GuiActionOutcome::AbortedByUser { .. }));
        assert_eq!(state.expected_cursor, None);

        let cancel2 = CancellationToken::new();
        let backend2 = CancelReleaseBackend {
            events: events.clone(),
            cancel: cancel2.clone(),
            frame: RawFrame::solid_rgba(64, 36, [0, 0, 0, 255]),
        };
        let out2 = execute_gui_action(
            &cancel2,
            &backend2,
            &mut state,
            HandsAction::Type {
                text: "hi".into(),
                point: None,
            },
            &test_cfg(),
        )
        .await;
        assert!(matches!(out2, GuiActionOutcome::AbortedByUser { .. }));
        assert_eq!(
            *events.lock().unwrap(),
            vec!["action_press", "action_release", "type_press", "type_release"]
        );
    }

    #[tokio::test]
    async fn watch_cursor_abort_seeds_from_none_and_detects_subsequent_drift() {
        let cursor = Arc::new(Mutex::new(None::<(f64, f64)>));
        let backend = {
            struct CursorOnlyBackend(Arc<Mutex<Option<(f64, f64)>>>);
            impl GuiBackend for CursorOnlyBackend {
                fn screen_size(&self) -> (u32, u32) {
                    (100, 100)
                }
                fn capture_frame<'a>(&'a self) -> BoxFuture<'a, Result<RawFrame, GuiBackendError>> {
                    Box::pin(async move { Err(GuiBackendError::Capture("unused".into())) })
                }
                fn execute<'a>(&'a self, _op: BackendOp<'a>) -> BoxFuture<'a, Result<(), GuiBackendError>> {
                    Box::pin(async move { Ok(()) })
                }
                fn cursor_pos(&self) -> Option<(f64, f64)> {
                    *self.0.lock().unwrap()
                }
            }
            CursorOnlyBackend(Arc::clone(&cursor))
        };
        let cancel = CancellationToken::new();
        let cursor_bg = Arc::clone(&cursor);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            *cursor_bg.lock().unwrap() = Some((100.0, 100.0));
            tokio::time::sleep(Duration::from_millis(30)).await;
            *cursor_bg.lock().unwrap() = Some((150.0, 100.0));
        });

        let res = tokio::time::timeout(
            Duration::from_millis(300),
            watch_cursor_abort(&cancel, &backend, None, Duration::from_millis(10), 12.0),
        )
        .await
        .expect("watch_cursor_abort must seed from None instead of blocking until cancel");
        assert_eq!(res, Some(HandsAbortReason::ManualMouseMove));
    }

    #[tokio::test]
    async fn drag_scroll_and_key_abort_mid_action_with_see_false_and_wait_for_release() {
        struct SlowActionBackend {
            cursor: Arc<Mutex<Option<(f64, f64)>>>,
            events: Arc<Mutex<Vec<&'static str>>>,
            frame: RawFrame,
        }
        impl GuiBackend for SlowActionBackend {
            fn screen_size(&self) -> (u32, u32) {
                (64, 36)
            }
            fn capture_frame<'a>(&'a self) -> BoxFuture<'a, Result<RawFrame, GuiBackendError>> {
                let frame = self.frame.clone();
                Box::pin(async move { Ok(frame) })
            }
            fn execute<'a>(&'a self, _op: BackendOp<'a>) -> BoxFuture<'a, Result<(), GuiBackendError>> {
                Box::pin(async move { Ok(()) })
            }
            fn execute_action_cancelable<'a>(
                &'a self,
                _action: &'a ResolvedAction,
                cancel: &'a CancellationToken,
            ) -> BoxFuture<'a, Result<(), GuiBackendError>> {
                let events = Arc::clone(&self.events);
                Box::pin(async move {
                    events.lock().unwrap().push("start");
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                            events.lock().unwrap().push("released");
                            Err(GuiBackendError::Input("cancelled".into()))
                        }
                        _ = tokio::time::sleep(Duration::from_millis(250)) => {
                            events.lock().unwrap().push("finished");
                            Ok(())
                        }
                    }
                })
            }
            fn cursor_pos(&self) -> Option<(f64, f64)> {
                *self.cursor.lock().unwrap()
            }
        }

        for (action, expect_mid_abort_events) in [
            (
                HandsAction::Drag {
                    x1: 1.0,
                    y1: 1.0,
                    x2: 20.0,
                    y2: 20.0,
                },
                vec!["start", "finished"],
            ),
            (
                HandsAction::Scroll {
                    x: 10.0,
                    y: 10.0,
                    dx: 0,
                    dy: 5,
                },
                vec!["start", "finished"],
            ),
            (
                HandsAction::Key {
                    combo: "ctrl+a".into(),
                },
                vec!["start", "released"],
            ),
        ] {
            let cursor = Arc::new(Mutex::new(Some((10.0, 10.0))));
            let events = Arc::new(Mutex::new(Vec::new()));
            let backend = SlowActionBackend {
                cursor: Arc::clone(&cursor),
                events: Arc::clone(&events),
                frame: RawFrame::solid_rgba(64, 36, [0, 0, 0, 255]),
            };
            let mut state = HandsSessionState {
                expected_cursor: Some((10.0, 10.0)),
                ..HandsSessionState::default()
            };
            let cursor_bg = Arc::clone(&cursor);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(25)).await;
                *cursor_bg.lock().unwrap() = Some((60.0, 10.0));
            });

            let out = execute_gui_action_with_capture(
                &CancellationToken::new(),
                &backend,
                &mut state,
                action.clone(),
                &test_cfg(),
                false,
            )
            .await;
            assert!(
                matches!(
                    out,
                    GuiActionOutcome::AbortedByUser {
                        reason: HandsAbortReason::ManualMouseMove,
                        ..
                    }
                ),
                "expected ManualMouseMove abort for {action:?}, got {out:?}"
            );
            assert_eq!(state.expected_cursor, None);
            assert_eq!(*events.lock().unwrap(), expect_mid_abort_events);
        }

        struct MovingPointerBackend {
            cursor: Arc<Mutex<Option<(f64, f64)>>>,
            frame: RawFrame,
        }
        impl GuiBackend for MovingPointerBackend {
            fn screen_size(&self) -> (u32, u32) {
                (100, 100)
            }
            fn capture_frame<'a>(&'a self) -> BoxFuture<'a, Result<RawFrame, GuiBackendError>> {
                let f = self.frame.clone();
                Box::pin(async move { Ok(f) })
            }
            fn execute<'a>(&'a self, _op: BackendOp<'a>) -> BoxFuture<'a, Result<(), GuiBackendError>> {
                Box::pin(async move { Ok(()) })
            }
            fn execute_action_cancelable<'a>(
                &'a self,
                action: &'a ResolvedAction,
                _cancel: &'a CancellationToken,
            ) -> BoxFuture<'a, Result<(), GuiBackendError>> {
                let cursor = Arc::clone(&self.cursor);
                let target = match *action {
                    ResolvedAction::Drag { x2, y2, .. } => Some((x2 as f64, y2 as f64)),
                    ResolvedAction::Scroll {
                        x: Some(x),
                        y: Some(y),
                        ..
                    } => Some((x as f64, y as f64)),
                    _ => None,
                };
                Box::pin(async move {
                    if let Some(pos) = target {
                        *cursor.lock().unwrap() = Some(pos);
                    }
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    Ok(())
                })
            }
            fn cursor_pos(&self) -> Option<(f64, f64)> {
                *self.cursor.lock().unwrap()
            }
        }
        for legit_action in [
            HandsAction::Drag {
                x1: 1.0,
                y1: 1.0,
                x2: 50.0,
                y2: 50.0,
            },
            HandsAction::Scroll {
                x: 60.0,
                y: 60.0,
                dx: 0,
                dy: 3,
            },
        ] {
            let backend = MovingPointerBackend {
                cursor: Arc::new(Mutex::new(Some((10.0, 10.0)))),
                frame: RawFrame::solid_rgba(64, 36, [0, 0, 0, 255]),
            };
            let mut state = HandsSessionState {
                expected_cursor: Some((10.0, 10.0)),
                ..HandsSessionState::default()
            };
            let out = execute_gui_action_with_capture(
                &CancellationToken::new(),
                &backend,
                &mut state,
                legit_action.clone(),
                &test_cfg(),
                false,
            )
            .await;
            assert!(
                matches!(out, GuiActionOutcome::Ok(_)),
                "pointer-moving action {legit_action:?} must not self-abort, got {out:?}"
            );
        }
    }

    #[test]
    fn motion_profile_scales_with_screen_and_refresh_rate() {
        let p_1080 = MotionProfile::for_screen((1920, 1080), None);
        assert!((p_1080.step_px - 6.48).abs() < 0.01);
        assert_eq!(p_1080.frame_interval, Duration::from_millis(16));

        let p_4k = MotionProfile::for_screen((3840, 2160), Some(120.0));
        assert!((p_4k.step_px - 12.96).abs() < 0.01);
        assert!(p_4k.frame_interval < Duration::from_millis(9));

        assert!((cursor_abort_tolerance_for_screen((1920, 1080)) - 12.0).abs() < 0.01);
        assert!(cursor_abort_tolerance_for_screen((3840, 2160)) > 23.0);

        let p = MotionProfile::for_screen((1920, 1080), None);
        assert_eq!(p.interpolate_segment((10.0, 20.0), (14.0, 23.0), 16), vec![(14.0, 23.0)]);
        assert_eq!(p.interpolate_segment((10.0, 20.0), (10.0, 20.0), 16), vec![(10.0, 20.0)]);
        assert_eq!(p.interpolate_segment((0.0, 0.0), (100.0, 0.0), 1), vec![(100.0, 0.0)]);

        let pts = p.interpolate_segment((0.0, 0.0), (64.8, 0.0), 48);
        assert_eq!(pts.len(), 10);
        assert_eq!(pts.last().copied(), Some((64.8, 0.0)));

        let capped = p.interpolate_segment((0.0, 0.0), (1000.0, 0.0), 16);
        assert_eq!(capped.len(), 16);
        assert_eq!(capped.last().copied(), Some((1000.0, 0.0)));
    }
}
