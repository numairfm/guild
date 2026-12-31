use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::a11y::{
    A11yBackend, A11yDiff, A11ySession, UiActRequest, UiActStatus, UiActionKind, UiElement,
    UiSnapshotOptions, UiSnapshotStatus,
};
use crate::coords::{CoordTarget, encoded_size_for_screen, resolve_point};
use crate::hands::{
    GuiActionOutcome, GuiActionResult, GuiBackend, HandsAbortReason, HandsAction, HandsConfig,
    HandsSessionState, TimelineEvent, TimelineOp, check_manual_mouse_move,
    execute_gui_action_with_capture, watch_cursor_abort,
};

use super::parse::{
    ActArgs, RawTimelineEvent, RawTimelineOp, SemanticTarget, StepOp,
    parse_act_args, parse_see_args, parse_timeline_args,
};

fn outcome_to_value(outcome: GuiActionOutcome) -> Value {
    match outcome {
        GuiActionOutcome::Ok(r) => {
            let mut v = serde_json::to_value(&r).unwrap_or_else(|_| json!({}));
            if let Some(obj) = v.as_object_mut() {
                obj.insert("status".to_owned(), json!("ok"));
            }
            v
        }
        other => serde_json::to_value(&other).unwrap_or_else(|_| {
            json!({ "status": "failed", "error": "serialization error", "retryable": false })
        }),
    }
}

fn step_error(
    failed_step: usize,
    completed: usize,
    may_have_run: bool,
    error: impl Into<String>,
    retryable: bool,
) -> Value {
    json!({
        "status": "failed",
        "failed_step": failed_step,
        "steps_completed": completed,
        "may_have_run": may_have_run,
        "error": error.into(),
        "retryable": retryable,
    })
}

async fn abort_act_step(
    backend: Option<&dyn GuiBackend>,
    state: &mut HandsSessionState,
    reason: HandsAbortReason,
    completed: usize,
    failed_step: usize,
    may_have_run: bool,
) -> Value {
    if let Some(b) = backend {
        let _ = b.release_all_inputs().await;
    }
    state.expected_cursor = None;
    let mut base = outcome_to_value(GuiActionOutcome::aborted_by_user(reason));
    let mut extra = vec![
        ("steps_completed", json!(completed)),
        ("failed_step", json!(failed_step)),
    ];
    if may_have_run {
        extra.push(("may_have_run", json!(true)));
    }
    base = merge_extra_fields(base, &extra);
    base
}

fn merge_extra_fields(mut base: Value, extra: &[(&str, Value)]) -> Value {
    if let Some(obj) = base.as_object_mut() {
        for (k, v) in extra {
            obj.insert((*k).to_owned(), v.clone());
        }
    }
    base
}

fn match_named_element<'a>(
    elements: &'a [UiElement],
    role: Option<&str>,
    name: Option<&str>,
) -> Result<&'a UiElement, String> {
    let want_name = name
        .map(|n| n.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let want_role = role.map(|r| r.trim().to_ascii_lowercase());
    let matches: Vec<&UiElement> = elements
        .iter()
        .filter(|e| {
            let name_ok = want_name.is_empty() || e.name.trim().to_ascii_lowercase() == want_name;
            let role_ok = want_role.as_deref().is_none_or(|r| e.role.as_str() == r);
            name_ok && role_ok
        })
        .collect();
    match matches.as_slice() {
        [only] => Ok(*only),
        [] => Err(format!("no element matched role={role:?} name={name:?}")),
        many => Err(format!(
            "{} elements matched role={role:?} name={name:?}; specify ref or role",
            many.len()
        )),
    }
}

fn step_to_hands_action(op: &StepOp) -> Option<HandsAction> {
    match op {
        StepOp::Click {
            x,
            y,
            button,
            count,
        } => Some(HandsAction::Click {
            x: *x,
            y: *y,
            button: *button,
            count: *count,
        }),
        StepOp::Move { x, y } => Some(HandsAction::Move { x: *x, y: *y }),
        StepOp::Drag { x, y, x2, y2 } => Some(HandsAction::Drag {
            x1: *x,
            y1: *y,
            x2: *x2,
            y2: *y2,
        }),
        StepOp::Scroll { x, y, dx, dy } => Some(HandsAction::Scroll {
            x: *x,
            y: *y,
            dx: *dx,
            dy: *dy,
        }),
        StepOp::Type { text } => Some(HandsAction::Type {
            text: text.clone(),
            point: None,
        }),
        StepOp::Key { combo } => Some(HandsAction::Key {
            combo: combo.clone(),
        }),
        _ => None,
    }
}

async fn capture_frame_value(
    cancel: &CancellationToken,
    backend: &dyn GuiBackend,
    state: &mut HandsSessionState,
    cfg: &HandsConfig,
) -> Value {
    let out = execute_gui_action_with_capture(
        cancel,
        backend,
        state,
        HandsAction::Screenshot,
        cfg,
        true,
    )
    .await;
    outcome_to_value(out)
}

async fn sleep_with_cursor_abort(
    cancel: &CancellationToken,
    backend: Option<&dyn GuiBackend>,
    state: &mut HandsSessionState,
    cfg: &HandsConfig,
    ms: u64,
) -> Option<HandsAbortReason> {
    if cancel.is_cancelled() {
        return Some(HandsAbortReason::Cancelled);
    }
    if ms == 0 {
        return None;
    }
    if let Some(b) = backend {
        if state.expected_cursor.is_none() {
            state.expected_cursor = b.cursor_pos();
        }
        let poll = Duration::from_millis(cfg.settle_poll_ms).max(Duration::from_millis(10));
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Some(HandsAbortReason::Cancelled),
            moved = watch_cursor_abort(cancel, b, state.expected_cursor, poll, cfg.mouse_abort_tolerance_px) => {
                Some(moved.unwrap_or(HandsAbortReason::Cancelled))
            }
            _ = tokio::time::sleep(Duration::from_millis(ms)) => None,
        }
    } else {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Some(HandsAbortReason::Cancelled),
            _ = tokio::time::sleep(Duration::from_millis(ms)) => None,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_semantic_step(
    ab: &dyn A11yBackend,
    sess: &A11ySession,
    elements: &[UiElement],
    snapshot_id: u64,
    kind: UiActionKind,
    target: &SemanticTarget,
    text: Option<&str>,
    cancel: &CancellationToken,
    step_num: usize,
    completed: usize,
) -> Result<(), Value> {
    let resolved = match target.ref_id.as_deref() {
        Some(r) => (r.to_owned(), elements.iter().find(|e| e.ref_id == r)),
        None => match match_named_element(elements, target.role.as_deref(), target.name.as_deref())
        {
            Ok(el) => (el.ref_id.clone(), Some(el)),
            Err(msg) => {
                return Err(step_error(step_num, completed, false, msg, false));
            }
        },
    };
    let effective_kind = if kind == UiActionKind::SetText
        && resolved.1.is_some_and(|el| {
            el.actions.contains(&UiActionKind::SetValue)
                && !el.actions.contains(&UiActionKind::SetText)
        }) {
        UiActionKind::SetValue
    } else {
        kind
    };
    let req = UiActRequest {
        ref_id: resolved.0,
        action: effective_kind,
        text: text.map(str::to_owned),
        snapshot_id: (snapshot_id > 0).then_some(snapshot_id),
    };
    let res = ab.act(&req, sess, cancel).await;
    if res.status != UiActStatus::Ok {
        let mut err = step_error(
            step_num,
            completed,
            res.status != UiActStatus::StaleRef,
            res.message
                .unwrap_or_else(|| "semantic action failed".into()),
            false,
        );
        if let Some(obj) = err.as_object_mut() {
            obj.insert("a11y_status".into(), json!(res.status));
            if let Some(hint) = res.hint {
                obj.insert("hint".into(), json!(hint));
            }
        }
        return Err(err);
    }
    Ok(())
}

/// Executes a `see` tool call (full screen or stateless `region` close-up).
pub async fn execute_see(
    cancel: &CancellationToken,
    backend: &dyn GuiBackend,
    state: &mut HandsSessionState,
    args: &Value,
    cfg: &HandsConfig,
) -> GuiActionOutcome {
    let parsed = match parse_see_args(args) {
        Ok(p) => p,
        Err(msg) => return GuiActionOutcome::failed(msg, false),
    };
    let action = match parsed.region {
        None => HandsAction::Screenshot,
        Some((x, y, width, height)) => HandsAction::Crop {
            x,
            y,
            width,
            height,
        },
    };
    execute_gui_action_with_capture(cancel, backend, state, action, cfg, true).await
}

/// Executes a desktop tool call (`see`, `act`, `timeline`) when a pixel
/// `GuiBackend` is available and `a11y` is disabled.
///
/// Hosts that need full metadata (`steps_completed`, `events_played`) should call
/// `execute_act_json` and `execute_timeline_json` directly.
pub async fn call_tool(
    cancel: &CancellationToken,
    backend: &dyn GuiBackend,
    state: &mut HandsSessionState,
    name: &str,
    args: &Value,
    cfg: &HandsConfig,
) -> GuiActionOutcome {
    match name {
        "see" => execute_see(cancel, backend, state, args, cfg).await,
        "act" => {
            let val =
                execute_act_json(cancel, Some(backend), None, None, state, args, cfg, false).await;
            value_to_outcome(val, backend.screen_size(), state)
        }
        "timeline" => {
            let val = execute_timeline_json(cancel, backend, state, args, cfg).await;
            value_to_outcome(val, backend.screen_size(), state)
        }
        other => GuiActionOutcome::failed(format!("unknown tool '{other}'"), false),
    }
}

fn value_to_outcome(
    val: Value,
    screen_size: (u32, u32),
    state: &HandsSessionState,
) -> GuiActionOutcome {
    match val.get("status").and_then(Value::as_str) {
        Some("ok") => {
            if val
                .get("image_base64")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
            {
                serde_json::from_value(val)
                    .map(GuiActionOutcome::Ok)
                    .unwrap_or_else(|e| GuiActionOutcome::failed(e.to_string(), false))
            } else {
                let elapsed_ms = val.get("elapsed_ms").and_then(Value::as_u64).unwrap_or(0);
                let frame_id = state.last_frame.as_ref().map_or(0, |f| f.frame_id);
                GuiActionOutcome::Ok(GuiActionResult {
                    frame_id,
                    width: 0,
                    height: 0,
                    screen_width: screen_size.0,
                    screen_height: screen_size.1,
                    changed: false,
                    changed_pct: 0.0,
                    elapsed_ms,
                    image_base64: String::new(),
                    mime_type: "image/jpeg".to_owned(),
                    crop_region: None,
                })
            }
        }
        Some("aborted_by_user") => serde_json::from_value(val)
            .unwrap_or_else(|_| GuiActionOutcome::aborted_by_user(HandsAbortReason::Cancelled)),
        Some("busy") => serde_json::from_value(val)
            .unwrap_or_else(|_| GuiActionOutcome::failed("desktop busy", true)),
        _ => {
            let msg = val
                .get("message")
                .or_else(|| val.get("error"))
                .and_then(Value::as_str)
                .unwrap_or("tool call failed");
            let retryable = val
                .get("retryable")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            GuiActionOutcome::failed(msg, retryable)
        }
    }
}

/// Executes an `act` call from raw JSON arguments.
#[allow(clippy::too_many_arguments)]
pub async fn execute_act_json(
    cancel: &CancellationToken,
    backend: Option<&dyn GuiBackend>,
    a11y: Option<&dyn A11yBackend>,
    a11y_session: Option<&mut A11ySession>,
    state: &mut HandsSessionState,
    args: &Value,
    cfg: &HandsConfig,
    allow_a11y: bool,
) -> Value {
    let parsed = match parse_act_args(args, allow_a11y) {
        Ok(p) => p,
        Err(msg) => {
            return json!({
                "status": "invalid_argument",
                "error": msg,
                "retryable": false
            });
        }
    };
    execute_parsed_act_json(cancel, backend, a11y, a11y_session, state, parsed, cfg).await
}

/// Executes a pre-parsed `act` call (avoids double parsing in MCP servers/hosts).
pub async fn execute_parsed_act_json(
    cancel: &CancellationToken,
    backend: Option<&dyn GuiBackend>,
    a11y: Option<&dyn A11yBackend>,
    mut a11y_session: Option<&mut A11ySession>,
    state: &mut HandsSessionState,
    parsed: ActArgs,
    cfg: &HandsConfig,
) -> Value {
    let wants_see = parsed.wants_see();
    if parsed.steps.iter().any(StepOp::is_pixel) && backend.is_none() {
        return json!({
            "status": "unavailable",
            "error": "pixel backend is unavailable for input steps",
            "retryable": true
        });
    }
    if parsed.steps.iter().any(StepOp::is_semantic) && (a11y.is_none() || a11y_session.is_none()) {
        return json!({
            "status": "unavailable",
            "error": "accessibility backend is unavailable for semantic steps",
            "retryable": false
        });
    }

    let total = parsed.steps.len();
    let mut completed = 0usize;
    let mut last_outcome: Option<GuiActionOutcome> = None;
    let mut ran_semantic = false;
    let started = Instant::now();

    for (i, step) in parsed.steps.iter().enumerate() {
        let step_num = i + 1;
        if cancel.is_cancelled() {
            return abort_act_step(
                backend,
                state,
                HandsAbortReason::Cancelled,
                completed,
                step_num,
                false,
            )
            .await;
        }
        let is_last = step_num == total;
        match step {
            StepOp::Wait { ms } => {
                if let Some(reason) = sleep_with_cursor_abort(cancel, backend, state, cfg, *ms).await
                {
                    return abort_act_step(backend, state, reason, completed, step_num, false).await;
                }
                completed += 1;
            }
            op if op.is_pixel() => {
                let b = backend.expect("checked above");
                let action = step_to_hands_action(op).expect("pixel op maps to HandsAction");
                let capture = is_last && wants_see;
                let out =
                    execute_gui_action_with_capture(cancel, b, state, action, cfg, capture).await;
                if !matches!(out, GuiActionOutcome::Ok(_)) {
                    let _ = b.release_all_inputs().await;
                    return merge_extra_fields(
                        outcome_to_value(out),
                        &[
                            ("steps_completed", json!(completed)),
                            ("failed_step", json!(step_num)),
                            ("may_have_run", json!(true)),
                        ],
                    );
                }
                last_outcome = Some(out);
                completed += 1;
            }
            op => {
                ran_semantic = true;
                let ab = a11y.expect("checked above");
                let sess = a11y_session.as_deref_mut().expect("checked above");
                let (kind, target, text) = op.semantic_parts().expect("semantic op");
                if let Err(err) = run_semantic_step(
                    ab,
                    sess,
                    sess.last_elements(),
                    sess.current_snapshot_id(),
                    kind,
                    target,
                    text,
                    cancel,
                    step_num,
                    completed,
                )
                .await
                {
                    if cancel.is_cancelled() {
                        return abort_act_step(
                            backend,
                            state,
                            HandsAbortReason::Cancelled,
                            completed,
                            step_num,
                            true,
                        )
                        .await;
                    }
                    return err;
                }
                if cancel.is_cancelled() {
                    return abort_act_step(
                        backend,
                        state,
                        HandsAbortReason::Cancelled,
                        completed,
                        step_num,
                        true,
                    )
                    .await;
                }
                completed += 1;
            }
        }
    }

    if cancel.is_cancelled() {
        return abort_act_step(
            backend,
            state,
            HandsAbortReason::Cancelled,
            completed,
            total,
            ran_semantic,
        )
        .await;
    }

    let mut a11y_diff: Option<A11yDiff> = None;
    if ran_semantic
        && let (Some(ab), Some(sess)) = (a11y, a11y_session)
    {
        let opts = UiSnapshotOptions {
            app: sess.last_app_filter().map(str::to_owned),
            screen_size: state.last_frame.as_ref().map(|f| (f.width, f.height)),
            max_width_px: cfg.max_width_px,
            ..UiSnapshotOptions::default()
        };
        let snap = ab.snapshot(&opts, sess, cancel).await;
        if cancel.is_cancelled() {
            return abort_act_step(
                backend,
                state,
                HandsAbortReason::Cancelled,
                completed,
                total,
                true,
            )
            .await;
        }
        if snap.status == UiSnapshotStatus::Ok {
            a11y_diff = snap.diff;
        }
    }

    let mut val = if wants_see
        && !matches!(last_outcome.as_ref(), Some(GuiActionOutcome::Ok(r)) if !r.image_base64.is_empty())
        && let Some(b) = backend
    {
        capture_frame_value(cancel, b, state, cfg).await
    } else if let Some(out) = last_outcome {
        outcome_to_value(out)
    } else {
        json!({
            "status": "ok",
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })
    };

    if let Some(obj) = val.as_object_mut() {
        obj.insert("steps_completed".to_owned(), json!(completed));
        if let Some(diff) = a11y_diff {
            obj.insert(
                "a11y_diff".to_owned(),
                serde_json::to_value(diff).unwrap_or(Value::Null),
            );
        }
    }
    val
}

fn scale_timeline_events(
    events: &[RawTimelineEvent],
    encoded_size: (u32, u32),
    screen_size: (u32, u32),
) -> Result<Vec<TimelineEvent>, String> {
    let scale = |x: f64, y: f64| -> Result<(i32, i32), String> {
        resolve_point(x, y, encoded_size, screen_size, CoordTarget::FullScreen)
            .map(|p| (p.x, p.y))
            .map_err(|e| e.to_string())
    };
    events
        .iter()
        .map(|ev| {
            let op = match &ev.op {
                RawTimelineOp::KeyDown { combo } => TimelineOp::KeyDown {
                    combo: combo.clone(),
                },
                RawTimelineOp::KeyUp { combo } => TimelineOp::KeyUp {
                    combo: combo.clone(),
                },
                RawTimelineOp::KeyTap { combo, hold_ms } => TimelineOp::KeyTap {
                    combo: combo.clone(),
                    hold_ms: *hold_ms,
                },
                RawTimelineOp::PointerMove { x, y } => {
                    let (sx, sy) = scale(*x, *y)?;
                    TimelineOp::PointerMove { x: sx, y: sy }
                }
                RawTimelineOp::PointerDown { x, y, button } => {
                    let (sx, sy) = scale(*x, *y)?;
                    TimelineOp::PointerDown {
                        x: sx,
                        y: sy,
                        button: *button,
                    }
                }
                RawTimelineOp::PointerUp { x, y, button } => {
                    let (sx, sy) = scale(*x, *y)?;
                    TimelineOp::PointerUp {
                        x: sx,
                        y: sy,
                        button: *button,
                    }
                }
                RawTimelineOp::PointerTap {
                    x,
                    y,
                    button,
                    hold_ms,
                } => {
                    let (sx, sy) = scale(*x, *y)?;
                    TimelineOp::PointerTap {
                        x: sx,
                        y: sy,
                        button: *button,
                        hold_ms: *hold_ms,
                    }
                }
            };
            Ok(TimelineEvent {
                at_ms: ev.at_ms,
                op,
            })
        })
        .collect()
}

/// Executes a clock-scheduled `timeline` call with up-front coordinate scaling,
/// `ManualMouseMove` check before event 0 (and during idle gaps inside timeline
/// playback), `expected_cursor` update from the final pointer event, and
/// guaranteed release-all on abort or completion.
pub async fn execute_timeline_json(
    cancel: &CancellationToken,
    backend: &dyn GuiBackend,
    state: &mut HandsSessionState,
    args: &Value,
    cfg: &HandsConfig,
) -> Value {
    let parsed = match parse_timeline_args(args) {
        Ok(p) => p,
        Err(msg) => {
            return json!({
                "status": "invalid_argument",
                "error": msg,
                "retryable": false
            });
        }
    };
    if cancel.is_cancelled() {
        let _ = backend.release_all_inputs().await;
        state.expected_cursor = None;
        return outcome_to_value(GuiActionOutcome::aborted_by_user(
            HandsAbortReason::Cancelled,
        ));
    }

    let screen_size = backend.screen_size();
    let encoded_size = state
        .last_frame
        .as_ref()
        .map(|f| encoded_size_for_screen((f.width, f.height), cfg.max_width_px))
        .unwrap_or_else(|| encoded_size_for_screen(screen_size, cfg.max_width_px));

    if state.expected_cursor.is_none() {
        state.expected_cursor = backend.cursor_pos();
    }
    if let Some(reason) =
        check_manual_mouse_move(state.expected_cursor, backend, cfg.mouse_abort_tolerance_px)
    {
        state.expected_cursor = None;
        return outcome_to_value(GuiActionOutcome::aborted_by_user(reason));
    }

    let scaled = match scale_timeline_events(&parsed.events, encoded_size, screen_size) {
        Ok(ev) => ev,
        Err(msg) => {
            return json!({ "status": "invalid_argument", "error": msg, "retryable": false });
        }
    };

    let summary = match backend
        .execute_timeline_with_expected(&scaled, state.expected_cursor, cancel)
        .await
    {
        Ok(s) => s,
        Err(err) => {
            let _ = backend.release_all_inputs().await;
            state.expected_cursor = None;
            return json!({
                "status": "failed",
                "error": err.to_string(),
                "retryable": false
            });
        }
    };
    if let Some(pos) = summary.last_pointer_pos {
        state.expected_cursor = Some(pos);
    }
    if summary.user_moved_mouse {
        let _ = backend.release_all_inputs().await;
        state.expected_cursor = None;
        return merge_extra_fields(
            outcome_to_value(GuiActionOutcome::aborted_by_user(
                HandsAbortReason::ManualMouseMove,
            )),
            &[
                ("events_played", json!(summary.events_played)),
                ("duration_ms", json!(summary.duration_ms)),
                ("max_late_ms", json!(summary.max_late_ms)),
            ],
        );
    }
    if summary.aborted {
        let _ = backend.release_all_inputs().await;
        state.expected_cursor = None;
        return merge_extra_fields(
            outcome_to_value(GuiActionOutcome::aborted_by_user(
                HandsAbortReason::Cancelled,
            )),
            &[
                ("events_played", json!(summary.events_played)),
                ("duration_ms", json!(summary.duration_ms)),
                ("max_late_ms", json!(summary.max_late_ms)),
            ],
        );
    }

    let mut val = if parsed.see {
        capture_frame_value(cancel, backend, state, cfg).await
    } else {
        json!({
            "status": "ok",
            "elapsed_ms": summary.duration_ms,
        })
    };
    if let Some(obj) = val.as_object_mut() {
        obj.insert("events_played".to_owned(), json!(summary.events_played));
        obj.insert("duration_ms".to_owned(), json!(summary.duration_ms));
        obj.insert("max_late_ms".to_owned(), json!(summary.max_late_ms));
    }
    val
}
