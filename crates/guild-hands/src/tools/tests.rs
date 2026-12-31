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
fn tool_definitions_expose_three_or_four_verbs() {
    let off: Vec<String> = tool_definitions_for(false)
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(off, vec!["see", "act", "timeline"]);

    let on: Vec<String> = tool_definitions_for(true)
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(on, vec!["observe", "see", "act", "timeline"]);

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

    assert!(parse_timeline_args(&json!({"events": []})).is_err());
    assert!(parse_timeline_args(&json!({"events": [{"at_ms": 70000, "op": "key_tap", "combo": "a"}]})).is_err());
    assert!(parse_timeline_args(&json!({"events": [{"at_ms": 0, "op": "key_tap", "combo": "a", "hold_ms": 50}]})).is_ok());
}

fn find_tool_desc(defs: &Value, name: &str) -> String {
    defs.as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == name)
        .unwrap()["description"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn assert_no_em_or_en_dash(s: &str) {
    assert!(
        !s.contains('\u{2014}') && !s.contains('\u{2013}'),
        "unexpected em/en dash in: {s}"
    );
}

#[test]
fn tool_descriptions_include_canonical_shapes_and_respect_a11y() {
    let off = tool_definitions_for(false);
    let act_off = find_tool_desc(&off, "act");
    let tl_off = find_tool_desc(&off, "timeline");

    for shape in [
        "click{x,y,button?,count?}",
        "move{x,y}",
        "drag{x,y,x2,y2}",
        "scroll{x,y,dx?,dy?}",
        "type{text}",
        "key{combo}",
        "wait{ms}",
    ] {
        assert!(act_off.contains(shape), "missing {shape} in {act_off}");
    }
    for semantic in ["press{", "toggle{", "select{", "focus{", "set{"] {
        assert!(!act_off.contains(semantic), "leaked {semantic} in {act_off}");
    }
    assert_no_em_or_en_dash(&act_off);
    assert!(tl_off.contains("key_tap{at_ms,combo,hold_ms?}"), "got {tl_off}");
    assert!(tl_off.contains("pointer_tap{at_ms,x,y,button?,hold_ms?}"), "got {tl_off}");
    assert_no_em_or_en_dash(&tl_off);

    let on = tool_definitions_for(true);
    let act_on = find_tool_desc(&on, "act");
    for shape in [
        "press{ref|name,role?}",
        "toggle{ref|name,role?}",
        "select{ref|name,role?}",
        "focus{ref|name,role?}",
        "set{ref|name,role?,text}",
    ] {
        assert!(act_on.contains(shape), "missing {shape} in {act_on}");
    }
    assert_no_em_or_en_dash(&act_on);
    for tool in off.as_array().unwrap().iter().chain(on.as_array().unwrap()) {
        assert_no_em_or_en_dash(tool["description"].as_str().unwrap());
    }
}

#[test]
fn parse_errors_include_exact_shape_hints_for_logged_failures() {
    let wait_err = parse_act_args(
        &json!({"steps": [{"op": "wait", "text": "x", "x": 960, "y": 540}]}),
        false,
    )
    .unwrap_err();
    assert!(wait_err.contains("wait{ms}"), "got {wait_err}");
    assert_no_em_or_en_dash(&wait_err);

    let key_err = parse_act_args(
        &json!({"steps": [{"op": "key", "text": "ctrl+l", "x": 900, "y": 25}]}),
        false,
    )
    .unwrap_err();
    assert!(key_err.contains("key{combo}"), "got {key_err}");
    assert_no_em_or_en_dash(&key_err);

    let drag_err = parse_act_args(
        &json!({"steps": [{"op": "drag", "x": 710, "y": 290, "y2": 790}]}),
        false,
    )
    .unwrap_err();
    assert!(drag_err.contains("drag{x,y,x2,y2}"), "got {drag_err}");
    assert_no_em_or_en_dash(&drag_err);

    let tl_err = parse_timeline_args(
        &json!({"events": [{"at_ms": 0, "op": "key_tap", "x": 0, "y": 0}]}),
    )
    .unwrap_err();
    assert!(
        tl_err.contains("key_tap{at_ms,combo,hold_ms?}"),
        "got {tl_err}"
    );
    assert_no_em_or_en_dash(&tl_err);

    let unknown_on_known_op = parse_act_args(
        &json!({"steps": [{"op": "click", "x": 1, "y": 2, "screenshot": false}]}),
        false,
    )
    .unwrap_err();
    assert!(
        unknown_on_known_op.contains("click{x,y,button?,count?}"),
        "got {unknown_on_known_op}"
    );
    assert_no_em_or_en_dash(&unknown_on_known_op);
}

#[test]
fn unsupported_op_errors_list_valid_shapes_and_respect_a11y() {
    let semantic_when_off = parse_act_args(
        &json!({"steps": [{"op": "press", "text": "ok"}]}),
        false,
    )
    .unwrap_err();
    assert!(
        semantic_when_off.contains("click{x,y,button?,count?}")
            && semantic_when_off.contains("wait{ms}"),
        "got {semantic_when_off}"
    );
    for semantic in ["press{", "toggle{", "select{", "focus{", "set{"] {
        assert!(
            !semantic_when_off.contains(semantic),
            "leaked {semantic} in {semantic_when_off}"
        );
    }
    assert_no_em_or_en_dash(&semantic_when_off);

    let bogus_on = parse_act_args(&json!({"steps": [{"op": "teleport"}]}), true).unwrap_err();
    assert!(
        bogus_on.contains("click{x,y,button?,count?}")
            && bogus_on.contains("press{ref|name,role?}")
            && bogus_on.contains("set{ref|name,role?,text}"),
        "got {bogus_on}"
    );
    assert_no_em_or_en_dash(&bogus_on);

    let bogus_tl =
        parse_timeline_args(&json!({"events": [{"at_ms": 0, "op": "teleport"}]})).unwrap_err();
    assert!(
        bogus_tl.contains("key_tap{at_ms,combo,hold_ms?}")
            && bogus_tl.contains("pointer_tap{at_ms,x,y,button?,hold_ms?}"),
        "got {bogus_tl}"
    );
    assert_no_em_or_en_dash(&bogus_tl);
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
async fn semantic_step_cancel_clears_expected_cursor_in_act() {
    use crate::a11y::{A11yBackend, UiActRequest, UiActResult, UiActStatus, UiSnapshotOptions, UiSnapshotResult};

    struct CancelOnActBackend {
        inner: MockA11yBackend,
    }
    impl A11yBackend for CancelOnActBackend {
        fn snapshot<'a>(
            &'a self,
            options: &'a UiSnapshotOptions,
            session: &'a mut A11ySession,
            cancel: &'a CancellationToken,
        ) -> BoxFuture<'a, UiSnapshotResult> {
            self.inner.snapshot(options, session, cancel)
        }
        fn act<'a>(
            &'a self,
            _req: &'a UiActRequest,
            _session: &'a A11ySession,
            cancel: &'a CancellationToken,
        ) -> BoxFuture<'a, UiActResult> {
            let req_ref_id = _req.ref_id.clone();
            let req_action = _req.action;
            let cancel = cancel.clone();
            Box::pin(async move {
                cancel.cancel();
                UiActResult {
                    status: UiActStatus::Unavailable,
                    ref_id: req_ref_id,
                    action: req_action,
                    elapsed_ms: 0,
                    message: Some("cancelled during semantic action".into()),
                    hint: None,
                }
            })
        }
    }

    let make_mock = || CancelOnActBackend {
        inner: MockA11yBackend::new(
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
            vec![RawUiElement {
                role: UiRole::Button,
                name: "Apply".into(),
                depth: 0,
                screen_bounds: RectPx { x: 10, y: 40, width: 80, height: 30 },
                actions: vec![UiActionKind::Press],
                value: None,
                checked: None,
                selected: None,
                expanded: None,
                enabled: true,
                focused: false,
                handle: A11yTargetHandle::Mock("apply".into()),
            }],
            Some((1920, 1080)),
        ),
    };

    // act path
    let act_mock = make_mock();
    let mut act_sess = A11ySession::new();
    let act_cancel = CancellationToken::new();
    let _ = act_mock.snapshot(&UiSnapshotOptions::default(), &mut act_sess, &act_cancel).await;
    let mut act_state = HandsSessionState {
        expected_cursor: Some((50.0, 60.0)),
        ..HandsSessionState::default()
    };
    let act_out = execute_act_json(
        &act_cancel,
        None,
        Some(&act_mock),
        Some(&mut act_sess),
        &mut act_state,
        &json!({ "steps": [{ "op": "press", "role": "button", "name": "Apply" }] }),
        &fast_cfg(),
        true,
    )
    .await;
    assert_eq!(act_out["status"], "aborted_by_user", "got {act_out}");
    assert_eq!(act_out["reason"], "cancelled", "got {act_out}");
    assert!(act_cancel.is_cancelled());
    assert_eq!(act_state.expected_cursor, None);
}

#[tokio::test]
async fn semantic_step_ok_while_cancelled_clears_expected_cursor_in_act() {
    use crate::a11y::{A11yBackend, UiActRequest, UiActResult, UiActStatus, UiSnapshotOptions, UiSnapshotResult};

    struct CancelWithOkBackend {
        inner: MockA11yBackend,
    }
    impl A11yBackend for CancelWithOkBackend {
        fn snapshot<'a>(
            &'a self,
            options: &'a UiSnapshotOptions,
            session: &'a mut A11ySession,
            cancel: &'a CancellationToken,
        ) -> BoxFuture<'a, UiSnapshotResult> {
            self.inner.snapshot(options, session, cancel)
        }
        fn act<'a>(
            &'a self,
            req: &'a UiActRequest,
            _session: &'a A11ySession,
            cancel: &'a CancellationToken,
        ) -> BoxFuture<'a, UiActResult> {
            let ref_id = req.ref_id.clone();
            let action = req.action;
            let cancel = cancel.clone();
            Box::pin(async move {
                cancel.cancel();
                UiActResult {
                    status: UiActStatus::Ok,
                    ref_id,
                    action,
                    elapsed_ms: 0,
                    message: None,
                    hint: None,
                }
            })
        }
    }

    let make_mock = || CancelWithOkBackend {
        inner: MockA11yBackend::new(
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
            vec![RawUiElement {
                role: UiRole::Button,
                name: "Apply".into(),
                depth: 0,
                screen_bounds: RectPx { x: 10, y: 40, width: 80, height: 30 },
                actions: vec![UiActionKind::Press],
                value: None,
                checked: None,
                selected: None,
                expanded: None,
                enabled: true,
                focused: false,
                handle: A11yTargetHandle::Mock("apply".into()),
            }],
            Some((1920, 1080)),
        ),
    };

    // act path
    let act_mock = make_mock();
    let mut act_sess = A11ySession::new();
    let act_cancel = CancellationToken::new();
    let _ = act_mock
        .snapshot(&UiSnapshotOptions::default(), &mut act_sess, &act_cancel)
        .await;
    let mut act_state = HandsSessionState {
        expected_cursor: Some((50.0, 60.0)),
        ..HandsSessionState::default()
    };
    let act_out = execute_act_json(
        &act_cancel,
        None,
        Some(&act_mock),
        Some(&mut act_sess),
        &mut act_state,
        &json!({ "steps": [{ "op": "press", "role": "button", "name": "Apply" }], "see": false }),
        &fast_cfg(),
        true,
    )
    .await;
    assert_eq!(act_out["status"], "aborted_by_user", "got {act_out}");
    assert_eq!(act_out["reason"], "cancelled", "got {act_out}");
    assert_eq!(act_out["steps_completed"], 0, "got {act_out}");
    assert_eq!(act_out["failed_step"], 1, "got {act_out}");
    assert_eq!(act_out["may_have_run"], true, "got {act_out}");
    assert!(act_cancel.is_cancelled());
    assert_eq!(act_state.expected_cursor, None);
}

#[tokio::test]
async fn parse_rejects_whitespace_combo_before_any_step_runs_and_missing_op_lists_shapes() {
    assert!(
        parse_act_args(&json!({ "steps": [{ "op": "key", "combo": "   " }] }), false).is_err(),
        "whitespace-only combo in act must be rejected"
    );
    assert!(
        parse_timeline_args(&json!({ "events": [{ "at_ms": 0, "op": "key_tap", "combo": "   " }] })).is_err(),
        "whitespace-only combo in timeline must be rejected"
    );
    assert!(
        parse_timeline_args(&json!({ "events": [{ "at_ms": 0, "op": "key_down", "combo": "\t\n" }] })).is_err(),
        "whitespace-only combo in timeline key_down must be rejected"
    );

    let backend = MockGuiHandsBackend::new(
        (100, 100),
        vec![RawFrame::solid_rgba(100, 100, [10, 10, 10, 255])],
    );
    let mut state = HandsSessionState::default();
    let cancel = CancellationToken::new();
    let out = execute_act_json(
        &cancel,
        Some(&backend),
        None,
        None,
        &mut state,
        &json!({
            "steps": [
                { "op": "click", "x": 10, "y": 10 },
                { "op": "key", "combo": "   " }
            ]
        }),
        &fast_cfg(),
        false,
    )
    .await;
    assert_eq!(out["status"], "invalid_argument", "got {out}");
    assert!(
        backend.recorded_events().is_empty(),
        "invalid combo in step 2 must not execute step 1"
    );

    let missing_op = parse_act_args(&json!({ "steps": [{}] }), false).unwrap_err();
    assert!(
        missing_op.contains("click{x,y,button?,count?}") && missing_op.contains("wait{ms}"),
        "missing op error must include valid shapes: {missing_op}"
    );
    let non_string_op = parse_act_args(&json!({ "steps": [{ "op": 123 }] }), true).unwrap_err();
    assert!(
        non_string_op.contains("press{ref|name,role?}"),
        "non-string op error must include valid shapes: {non_string_op}"
    );
    let missing_tl_op =
        parse_timeline_args(&json!({ "events": [{ "at_ms": 0 }] })).unwrap_err();
    assert!(
        missing_tl_op.contains("key_tap{at_ms,combo,hold_ms?}"),
        "missing timeline op error must include valid shapes: {missing_tl_op}"
    );

    let defs = tool_definitions_for(true);
    let act_def = defs
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "act")
        .expect("act tool");
    assert_eq!(
        act_def["inputSchema"]["properties"]["steps"]["items"]["properties"]["ref"]["minLength"],
        1
    );
}

#[test]
fn parse_and_schema_regressions() {
    // `key_down` with `hold_ms: 0` must succeed (not emit a contradictory hold_ms range error).
    let tl = parse_timeline_args(&json!({
        "events": [{ "at_ms": 0, "op": "key_down", "combo": "a", "hold_ms": 0 }]
    }))
    .expect("key_down should ignore hold_ms");
    assert_eq!(tl.events.len(), 1);

    // Schema: timeline `combo` has minLength 1 and `op` enum matches TIMELINE_OP_SHAPES order.
    let defs = tool_definitions_for(true);
    let timeline = defs
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "timeline")
        .expect("timeline tool");
    let props = &timeline["inputSchema"]["properties"]["events"]["items"]["properties"];
    assert_eq!(props["combo"]["minLength"], 1);
    let enum_ops: Vec<&str> = props["op"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    let expected_ops: Vec<&str> = parse::TIMELINE_OP_SHAPES.iter().map(|(op, _)| *op).collect();
    assert_eq!(enum_ops, expected_ops);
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
