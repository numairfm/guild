use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::BoxFuture;
use crate::a11y::{
    A11ySession, A11yTargetHandle, MockA11yBackend, RawUiElement, RawWindowCandidate, UiActionKind,
    UiRole,
};
use crate::coords::RectPx;
use crate::diff::RawFrame;
use crate::hands::{
    BackendOp, GuiActionOutcome, GuiBackend, GuiBackendError, HandsConfig,
    HandsSessionState, MockGuiHandsBackend, TimelineEvent, TimelineSummary,
};

use super::*;

fn fast_cfg() -> HandsConfig {
    HandsConfig {
        click_settle_ms: 0,
        type_settle_ms: 0,
        type_focus_delay_ms: 0,
        settle_poll_ms: 10,
        ..HandsConfig::default()
    }
}

struct TimelineBackend {
    released: Arc<Mutex<usize>>,
    frames: Arc<Mutex<Vec<RawFrame>>>,
    cursor: Arc<Mutex<Option<(f64, f64)>>>,
    delay_ms: u64,
}

impl GuiBackend for TimelineBackend {
    fn screen_size(&self) -> (u32, u32) {
        (100, 100)
    }
    fn capture_frame<'a>(&'a self) -> BoxFuture<'a, Result<RawFrame, GuiBackendError>> {
        let frames = Arc::clone(&self.frames);
        Box::pin(async move {
            let mut list = frames.lock().unwrap();
            let f = if list.len() > 1 {
                list.remove(0)
            } else {
                list[0].clone()
            };
            Ok(f)
        })
    }
    fn execute<'a>(&'a self, _op: BackendOp<'a>) -> BoxFuture<'a, Result<(), GuiBackendError>> {
        Box::pin(async move { Ok(()) })
    }
    fn cursor_pos(&self) -> Option<(f64, f64)> {
        *self.cursor.lock().unwrap()
    }
    fn execute_timeline<'a>(
        &'a self,
        events: &'a [TimelineEvent],
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<TimelineSummary, GuiBackendError>> {
        self.execute_timeline_with_expected(events, None, cancel)
    }
    fn execute_timeline_with_expected<'a>(
        &'a self,
        events: &'a [TimelineEvent],
        expected_cursor: Option<(f64, f64)>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<TimelineSummary, GuiBackendError>> {
        let count = events.len();
        let delay = self.delay_ms;
        let cursor = Arc::clone(&self.cursor);
        Box::pin(async move {
            if delay > 0 {
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(delay);
                while std::time::Instant::now() < deadline {
                    if let (Some(exp), Some(obs)) = (expected_cursor, *cursor.lock().unwrap()) {
                        let dx = obs.0 - exp.0;
                        let dy = obs.1 - exp.1;
                        if (dx * dx + dy * dy).sqrt() > 12.0 {
                            return Ok(TimelineSummary {
                                events_played: count.min(1),
                                duration_ms: 25,
                                max_late_ms: 0.7,
                                last_pointer_pos: None,
                                aborted: true,
                                user_moved_mouse: true,
                            });
                        }
                    }
                    tokio::select! {
                        _ = cancel.cancelled() => {
                            return Ok(TimelineSummary {
                                events_played: 0,
                                duration_ms: 5,
                                max_late_ms: 0.0,
                                last_pointer_pos: None,
                                aborted: true,
                                user_moved_mouse: false,
                            });
                        }
                        _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {}
                    }
                }
            }
            Ok(TimelineSummary {
                events_played: count,
                duration_ms: delay,
                max_late_ms: 0.4,
                last_pointer_pos: Some((10.0, 20.0)),
                aborted: cancel.is_cancelled(),
                user_moved_mouse: false,
            })
        })
    }
    fn release_all_inputs<'a>(&'a self) -> BoxFuture<'a, Result<(), GuiBackendError>> {
        let released = Arc::clone(&self.released);
        Box::pin(async move {
            *released.lock().unwrap() += 1;
            Ok(())
        })
    }
}

#[test]
fn tool_definitions_expose_four_or_five_shape1_verbs() {
    let off: Vec<String> = tool_definitions_for(false)
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(off, vec!["see", "act", "plan", "timeline"]);

    let on: Vec<String> = tool_definitions_for(true)
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(on, vec!["observe", "see", "act", "plan", "timeline"]);

    assert!(is_read_only_gui_tool("see"));
    assert!(!is_read_only_gui_tool("observe"));
    assert!(is_a11y_tool("observe"));
    assert!(!is_a11y_tool("see"));
    assert!(is_untrusted_content_tool("see"));
    assert!(is_untrusted_content_tool("observe"));
    assert!(!is_untrusted_content_tool("act"));
}

#[test]
fn strict_arg_parsers_reject_unknown_keys_and_invalid_values() {
    assert!(parse_see_args(&json!({"bogus": true})).is_err());
    assert!(parse_see_args(&json!({"region": {"x": 0, "y": 0, "width": 0, "height": 10}})).is_err());
    assert!(parse_see_args(&json!({"region": {"x": 0, "y": 0, "width": 10, "height": 10}})).is_ok());

    assert!(parse_observe_args(&json!({"bogus": true})).is_err());
    assert!(parse_observe_args(&json!({"max_elements": 0})).is_err());
    assert!(parse_observe_args(&json!({"full": "yes"})).is_err());
    assert!(parse_observe_args(&json!({"app": "Settings", "full": true})).is_ok());

    assert!(parse_act_args(&json!({"steps": []}), false).is_err());
    assert!(parse_act_args(&json!({"steps": [{"op": "press", "ref": "e1"}]}), false).is_err());
    assert!(parse_act_args(&json!({"steps": [{"op": "click", "x": 1, "y": 2, "screenshot": false}]}), false).is_err());
    assert!(parse_act_args(&json!({"steps": [{"op": "type", "text": ""}]}), false).is_err());
    assert!(parse_act_args(&json!({"steps": [{"op": "scroll", "x": 1, "y": 2, "dy": 99}]}), false).is_err());
    assert!(parse_act_args(&json!({"steps": [{"op": "click", "x": 10, "y": 20}, {"op": "type", "text": "hi"}]}), false).is_ok());

    assert!(parse_plan_args(&json!({"steps": [{"op": "click", "x": 10, "y": 20}]}), false).is_err());
    assert!(parse_plan_args(&json!({
        "steps": [
            {"op": "set", "ref": "e1", "text": "a"},
            {"op": "set", "ref": "e1", "text": "b", "expect": {"value": "b"}}
        ]
    }), true).is_err());
    assert!(parse_plan_args(&json!({
        "steps": [{"op": "click", "x": 10, "y": 20, "expect": {"region": {"x": 0, "y": 0, "width": 50, "height": 50}, "min_pct": 1.0}}]
    }), false).is_ok());

    assert!(parse_timeline_args(&json!({"events": []})).is_err());
    assert!(parse_timeline_args(&json!({"events": [{"at_ms": 70000, "op": "key_tap", "combo": "a"}]})).is_err());
    assert!(parse_timeline_args(&json!({"events": [{"at_ms": 0, "op": "key_tap", "combo": "a", "hold_ms": 50}]})).is_ok());
}

#[tokio::test]
async fn call_tool_handles_see_false_as_ok_instead_of_decode_error() {
    let f1 = RawFrame::solid_rgba(100, 100, [10, 20, 30, 255]);
    let backend = TimelineBackend {
        released: Arc::new(Mutex::new(0)),
        frames: Arc::new(Mutex::new(vec![f1])),
        cursor: Arc::new(Mutex::new(None)),
        delay_ms: 0,
    };
    let mut state = HandsSessionState::default();
    let cancel = CancellationToken::new();

    let act_ok = call_tool(
        &cancel,
        &backend,
        &mut state,
        "act",
        &json!({ "steps": [{ "op": "click", "x": 10, "y": 20 }], "see": false }),
        &fast_cfg(),
    )
    .await;
    assert!(matches!(act_ok, GuiActionOutcome::Ok(_)), "got {act_ok:?}");

    let tl_ok = call_tool(
        &cancel,
        &backend,
        &mut state,
        "timeline",
        &json!({ "events": [{ "at_ms": 0, "op": "key_tap", "combo": "a" }] }),
        &fast_cfg(),
    )
    .await;
    assert!(matches!(tl_ok, GuiActionOutcome::Ok(_)), "got {tl_ok:?}");
}

#[tokio::test]
async fn plan_wait_with_pixel_expect_captures_fresh_frame_after_wait() {
    let f1 = RawFrame::solid_rgba(100, 100, [10, 10, 10, 255]);
    let f2 = RawFrame::solid_rgba(100, 100, [240, 240, 240, 255]);
    let backend = TimelineBackend {
        released: Arc::new(Mutex::new(0)),
        frames: Arc::new(Mutex::new(vec![f1, f2])),
        cursor: Arc::new(Mutex::new(None)),
        delay_ms: 0,
    };
    let mut state = HandsSessionState::default();
    let cancel = CancellationToken::new();

    let out = execute_plan_json(
        &cancel,
        Some(&backend),
        None,
        None,
        &mut state,
        &json!({
            "steps": [
                { "op": "wait", "ms": 10, "expect": { "changed": true } }
            ],
            "see": false
        }),
        &fast_cfg(),
        false,
    )
    .await;
    assert_eq!(out["status"], "ok", "got {out}");
    assert_eq!(out["steps_completed"], 1);
}

#[tokio::test]
async fn act_wait_and_keyboard_timeline_abort_on_manual_mouse_move() {
    let f1 = RawFrame::solid_rgba(100, 100, [10, 10, 10, 255]);
    let cursor = Arc::new(Mutex::new(Some((10.0, 10.0))));
    let released = Arc::new(Mutex::new(0));
    let backend = TimelineBackend {
        released: Arc::clone(&released),
        frames: Arc::new(Mutex::new(vec![f1])),
        cursor: Arc::clone(&cursor),
        delay_ms: 250,
    };
    let mut state = HandsSessionState::default();
    let cancel = CancellationToken::new();

    let cursor_bg = Arc::clone(&cursor);
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        *cursor_bg.lock().unwrap() = Some((60.0, 60.0));
    });
    let wait_out = execute_act_json(
        &cancel,
        Some(&backend),
        None,
        None,
        &mut state,
        &json!({ "steps": [{ "op": "wait", "ms": 300 }] }),
        &fast_cfg(),
        false,
    )
    .await;
    assert_eq!(wait_out["status"], "aborted_by_user", "got {wait_out}");
    assert_eq!(wait_out["reason"], "manual_mouse_move");

    *cursor.lock().unwrap() = Some((10.0, 10.0));
    let cursor_bg2 = Arc::clone(&cursor);
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        *cursor_bg2.lock().unwrap() = Some((80.0, 80.0));
    });
    let released_before = *released.lock().unwrap();
    let tl_out = execute_timeline_json(
        &cancel,
        &backend,
        &mut state,
        &json!({ "events": [{ "at_ms": 0, "op": "key_down", "combo": "a" }] }),
        &fast_cfg(),
    )
    .await;
    assert_eq!(tl_out["status"], "aborted_by_user", "got {tl_out}");
    assert_eq!(tl_out["reason"], "manual_mouse_move");
    assert_eq!(tl_out["events_played"], 1);
    assert_eq!(tl_out["duration_ms"], 25);
    assert_eq!(tl_out["max_late_ms"], 0.7);
    assert_eq!(*released.lock().unwrap(), released_before + 1);
    assert_eq!(state.expected_cursor, None);
}

#[tokio::test]
async fn act_batches_multiple_steps_and_captures_once_at_end() {
    let f1 = RawFrame::solid_rgba(64, 36, [20, 30, 40, 255]);
    let f2 = RawFrame::solid_rgba(64, 36, [200, 120, 60, 255]);
    let backend = MockGuiHandsBackend::new((64, 36), vec![f1, f2]);
    let mut state = HandsSessionState::default();
    let cancel = CancellationToken::new();

    let _ = call_tool(&cancel, &backend, &mut state, "see", &json!({}), &fast_cfg()).await;
    let out = execute_act_json(
        &cancel,
        Some(&backend),
        None,
        None,
        &mut state,
        &json!({
            "steps": [
                { "op": "click", "x": 10, "y": 10 },
                { "op": "click", "x": 20, "y": 20 },
                { "op": "type", "text": "ok" }
            ]
        }),
        &fast_cfg(),
        false,
    )
    .await;
    assert_eq!(out["status"], "ok");
    assert_eq!(out["steps_completed"], 3);
    assert!(out["image_base64"].as_str().is_some_and(|s| !s.is_empty()));
}

#[tokio::test]
async fn plan_pixel_region_fails_closed_without_replay_and_returns_screenshot() {
    let f1 = RawFrame::solid_rgba(100, 100, [10, 10, 10, 255]);
    let backend = MockGuiHandsBackend::new((100, 100), vec![f1]);
    let mut state = HandsSessionState::default();
    let cancel = CancellationToken::new();

    let out = execute_plan_json(
        &cancel,
        Some(&backend),
        None,
        None,
        &mut state,
        &json!({
            "steps": [
                {
                    "op": "click",
                    "x": 10,
                    "y": 10,
                    "expect": {
                        "region": { "x": 0, "y": 0, "width": 40, "height": 40 },
                        "min_pct": 5.0
                    }
                },
                { "op": "click", "x": 50, "y": 50 }
            ]
        }),
        &fast_cfg(),
        false,
    )
    .await;
    assert_eq!(out["status"], "failed");
    assert_eq!(out["phase"], "verify");
    assert_eq!(out["failed_step"], 1);
    assert_eq!(out["steps_completed"], 0);
    assert_eq!(out["may_have_run"], true);
    assert!(out["image_base64"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(backend.recorded_events().len(), 1);
}

#[tokio::test]
async fn plan_semantic_skips_satisfied_and_refuses_double_submit() {
    let mock = MockA11yBackend::new(
        Some(RawWindowCandidate {
            app: "settings".into(),
            title: "Settings".into(),
            role: "frame".into(),
            screen_bounds: RectPx { x: 0, y: 0, width: 800, height: 600 },
            window_bounds: RectPx { x: 0, y: 0, width: 800, height: 600 },
            active: true,
            showing: true,
            visible: true,
        }),
        vec![
            RawUiElement {
                role: UiRole::Checkbox,
                name: "Wrap".into(),
                depth: 0,
                screen_bounds: RectPx { x: 10, y: 10, width: 20, height: 20 },
                actions: vec![UiActionKind::Toggle],
                value: None,
                checked: Some(true),
                selected: None,
                expanded: None,
                enabled: true,
                focused: false,
                handle: A11yTargetHandle::Mock("wrap".into()),
            },
            RawUiElement {
                role: UiRole::Button,
                name: "Save".into(),
                depth: 0,
                screen_bounds: RectPx { x: 10, y: 40, width: 80, height: 30 },
                actions: vec![UiActionKind::Press],
                value: None,
                checked: None,
                selected: None,
                expanded: None,
                enabled: true,
                focused: false,
                handle: A11yTargetHandle::Mock("save".into()),
            },
            RawUiElement {
                role: UiRole::Text,
                name: "Saved".into(),
                depth: 0,
                screen_bounds: RectPx { x: 10, y: 80, width: 80, height: 20 },
                actions: vec![],
                value: None,
                checked: None,
                selected: None,
                expanded: None,
                enabled: true,
                focused: false,
                handle: A11yTargetHandle::Mock("saved-lbl".into()),
            },
        ],
        Some((1920, 1080)),
    );
    let mut a11y_session = A11ySession::new();
    let mut state = HandsSessionState::default();
    let cancel = CancellationToken::new();

    let out = execute_plan_json(
        &cancel,
        None,
        Some(&mock),
        Some(&mut a11y_session),
        &mut state,
        &json!({
            "app": "settings",
            "steps": [
                { "op": "toggle", "role": "checkbox", "name": "Wrap", "expect": { "checked": true } },
                { "op": "press", "role": "button", "name": "Save", "expect": { "role": "text", "name": "Saved" } }
            ]
        }),
        &fast_cfg(),
        true,
    )
    .await;
    assert_eq!(out["status"], "failed");
    assert_eq!(out["phase"], "precondition");
    assert_eq!(out["steps_skipped"], 1);
    assert_eq!(out["steps_completed"], 1);
    assert_eq!(out["failed_step"], 2);
    assert_eq!(out["may_have_run"], false);
    assert!(mock.recorded_actions().is_empty());
}

#[tokio::test]
async fn timeline_releases_all_on_cancel_and_reports_summary() {
    let released = Arc::new(Mutex::new(0));
    let backend = TimelineBackend {
        released: Arc::clone(&released),
        frames: Arc::new(Mutex::new(vec![RawFrame::solid_rgba(100, 100, [10, 20, 30, 255])])),
        cursor: Arc::new(Mutex::new(None)),
        delay_ms: 0,
    };
    let mut state = HandsSessionState::default();
    let cancel = CancellationToken::new();

    let ok = execute_timeline_json(
        &cancel,
        &backend,
        &mut state,
        &json!({
            "events": [
                { "at_ms": 0, "op": "pointer_tap", "x": 10, "y": 20, "hold_ms": 20 }
            ],
            "see": true
        }),
        &fast_cfg(),
    )
    .await;
    assert_eq!(ok["status"], "ok");
    assert_eq!(ok["events_played"], 1);
    assert!(ok["image_base64"].as_str().is_some_and(|s| !s.is_empty()));

    cancel.cancel();
    let aborted = execute_timeline_json(
        &cancel,
        &backend,
        &mut state,
        &json!({
            "events": [{ "at_ms": 0, "op": "key_down", "combo": "shift" }]
        }),
        &fast_cfg(),
    )
    .await;
    assert_eq!(aborted["status"], "aborted_by_user");
    assert_eq!(*released.lock().unwrap(), 1);
}

#[tokio::test]
async fn act_cancel_clears_expected_cursor() {
    let backend = MockGuiHandsBackend::new(
        (200, 200),
        vec![RawFrame::solid_rgba(200, 200, [10, 20, 30, 255])],
    );
    let mut state = HandsSessionState {
        expected_cursor: Some((50.0, 60.0)),
        ..HandsSessionState::default()
    };
    let cancel = CancellationToken::new();
    cancel.cancel();

    let out = execute_act_json(
        &cancel,
        Some(&backend),
        None,
        None,
        &mut state,
        &json!({ "steps": [{ "op": "click", "x": 100, "y": 100 }] }),
        &fast_cfg(),
        false,
    )
    .await;

    assert_eq!(out["status"], "aborted_by_user");
    assert_eq!(out["steps_completed"], 0);
    assert_eq!(out["failed_step"], 1);
    assert_eq!(state.expected_cursor, None);
}

#[tokio::test]
#[ignore = "1080p benchmark; run with --ignored --nocapture"]
async fn eval_single_vs_batched_act_eight_clicks_1080p() {
    let cfg = HandsConfig::default();
    let f1 = RawFrame::solid_rgba(1920, 1080, [20, 30, 40, 255]);
    let f2 = RawFrame::solid_rgba(1920, 1080, [200, 120, 60, 255]);
    let cancel = CancellationToken::new();

    let mut single_ms = Vec::new();
    let mut batch_ms = Vec::new();
    let mut single_bytes = 0usize;
    let mut batch_bytes = 0usize;

    for trial in 0..7 {
        let run_single = async {
            let backend = MockGuiHandsBackend::new((1920, 1080), vec![f1.clone(), f2.clone()]);
            let mut state = HandsSessionState::default();
            let _ = call_tool(&cancel, &backend, &mut state, "see", &json!({}), &cfg).await;
            let mut bytes = 0usize;
            let t0 = Instant::now();
            for i in 0..8 {
                let v = execute_act_json(
                    &cancel,
                    Some(&backend),
                    None,
                    None,
                    &mut state,
                    &json!({ "steps": [{ "op": "click", "x": 100 + i * 20, "y": 200 }], "see": true }),
                    &cfg,
                    false,
                )
                .await;
                if let Some(s) = v["image_base64"].as_str() {
                    bytes += s.len();
                }
            }
            (t0.elapsed().as_secs_f64() * 1000.0, bytes)
        };
        let run_batch = async {
            let backend = MockGuiHandsBackend::new((1920, 1080), vec![f1.clone(), f2.clone()]);
            let mut state = HandsSessionState::default();
            let _ = call_tool(&cancel, &backend, &mut state, "see", &json!({}), &cfg).await;
            let steps: Vec<Value> = (0..8)
                .map(|i| json!({ "op": "click", "x": 100 + i * 20, "y": 200 }))
                .collect();
            let t0 = Instant::now();
            let v = execute_act_json(
                &cancel,
                Some(&backend),
                None,
                None,
                &mut state,
                &json!({ "steps": steps, "see": true }),
                &cfg,
                false,
            )
            .await;
            let bytes = v["image_base64"].as_str().map_or(0, str::len);
            (t0.elapsed().as_secs_f64() * 1000.0, bytes)
        };
        if trial % 2 == 0 {
            let (sm, sb) = run_single.await;
            let (bm, bb) = run_batch.await;
            single_ms.push(sm);
            batch_ms.push(bm);
            single_bytes = sb;
            batch_bytes = bb;
        } else {
            let (bm, bb) = run_batch.await;
            let (sm, sb) = run_single.await;
            single_ms.push(sm);
            batch_ms.push(bm);
            single_bytes = sb;
            batch_bytes = bb;
        }
    }
    single_ms.sort_by(|a, b| a.total_cmp(b));
    batch_ms.sort_by(|a, b| a.total_cmp(b));
    eprintln!(
        "EVAL_8_CLICKS_ACT_1080P: 8x_single median={:.1}ms (range {:.1}-{:.1}ms) base64={}B | 1x_batch median={:.1}ms (range {:.1}-{:.1}ms) base64={}B | speedup={:.1}x payload_reduction={:.1}%",
        single_ms[3],
        single_ms[0],
        single_ms[6],
        single_bytes,
        batch_ms[3],
        batch_ms[0],
        batch_ms[6],
        batch_bytes,
        single_ms[3] / batch_ms[3].max(0.01),
        (1.0 - (batch_bytes as f64 / single_bytes as f64)) * 100.0
    );
    assert!(batch_ms[3] < single_ms[3]);
}
