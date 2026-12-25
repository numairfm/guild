use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::hands::{
    ClickButton, GuiActionOutcome, GuiBackend, HandsAction, HandsConfig, HandsSessionState,
    MAX_RUN_STEPS, execute_gui_action, execute_gui_steps,
};

fn req_f64(args: &Value, key: &str) -> Result<f64, String> {
    args.get(key)
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .ok_or_else(|| format!("missing or invalid numeric argument '{key}'"))
}

fn req_i32(args: &Value, key: &str) -> Result<i32, String> {
    let raw = args
        .get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| format!("missing or invalid integer argument '{key}'"))?;
    i32::try_from(raw).map_err(|_| format!("integer argument '{key}' out of range"))
}

fn req_str(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("missing or invalid string argument '{key}'"))
}

/// Parses an MCP/JSON tool invocation into a typed `HandsAction`.
pub fn parse_action(name: &str, args: &Value) -> Result<HandsAction, String> {
    match name {
        "screenshot" => Ok(HandsAction::Screenshot),
        "crop" => Ok(HandsAction::Crop {
            x: req_f64(args, "x")?,
            y: req_f64(args, "y")?,
            width: req_f64(args, "width")?,
            height: req_f64(args, "height")?,
        }),
        "click" => {
            let button = match args.get("button").and_then(Value::as_str) {
                None | Some("left") => ClickButton::Left,
                Some("right") => ClickButton::Right,
                Some("middle") => ClickButton::Middle,
                Some(other) => return Err(format!("invalid button '{other}'")),
            };
            let count = match args.get("count").and_then(Value::as_u64) {
                None => 1,
                Some(c @ 1..=3) => c as u8,
                Some(_) => return Err("count must be 1, 2, or 3".to_owned()),
            };
            Ok(HandsAction::Click {
                x: req_f64(args, "x")?,
                y: req_f64(args, "y")?,
                button,
                count,
            })
        }
        "move" => Ok(HandsAction::Move {
            x: req_f64(args, "x")?,
            y: req_f64(args, "y")?,
        }),
        "drag" => Ok(HandsAction::Drag {
            x1: req_f64(args, "x1")?,
            y1: req_f64(args, "y1")?,
            x2: req_f64(args, "x2")?,
            y2: req_f64(args, "y2")?,
        }),
        "scroll" => {
            let dx = args
                .get("dx")
                .map(|_| req_i32(args, "dx"))
                .transpose()?
                .unwrap_or(0);
            let dy = args
                .get("dy")
                .map(|_| req_i32(args, "dy"))
                .transpose()?
                .unwrap_or(0);
            Ok(HandsAction::Scroll {
                x: req_f64(args, "x")?,
                y: req_f64(args, "y")?,
                dx,
                dy,
            })
        }
        "type" => Ok(HandsAction::Type {
            text: req_str(args, "text")?,
        }),
        "key" => Ok(HandsAction::Key {
            combo: req_str(args, "combo")?,
        }),
        "wait" => {
            let ms = args
                .get("ms")
                .and_then(Value::as_u64)
                .ok_or_else(|| "missing or invalid integer argument 'ms'".to_owned())?;
            Ok(HandsAction::Wait { ms })
        }
        other => Err(format!("unknown tool '{other}'")),
    }
}

fn parse_steps(args: &Value) -> Result<Vec<HandsAction>, String> {
    let arr = args
        .get("steps")
        .and_then(Value::as_array)
        .ok_or_else(|| "run_steps requires a 'steps' array".to_owned())?;
    if arr.is_empty() {
        return Err("run_steps requires at least 1 step".to_owned());
    }
    if arr.len() > MAX_RUN_STEPS {
        return Err(format!(
            "run_steps accepts at most {MAX_RUN_STEPS} steps (got {})",
            arr.len()
        ));
    }
    let mut actions = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let tool = item
            .get("tool")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("step {idx}: missing string 'tool'"))?;
        if matches!(tool, "run_steps" | "screenshot" | "crop") {
            return Err(format!(
                "step {idx}: '{tool}' is not allowed inside run_steps"
            ));
        }
        let action = parse_action(tool, item)
            .map_err(|msg| format!("step {idx} ({tool}): {msg}"))?;
        actions.push(action);
    }
    Ok(actions)
}

/// Parses and executes a named tool call directly against `backend`.
///
/// Invalid tool names or arguments return `GuiActionOutcome::Failed { retryable: false, .. }`
/// without mutating `state`.
pub async fn call_tool(
    cancel: &CancellationToken,
    backend: &dyn GuiBackend,
    state: &mut HandsSessionState,
    name: &str,
    args: &Value,
    cfg: &HandsConfig,
) -> GuiActionOutcome {
    if name == "run_steps" {
        let steps = match parse_steps(args) {
            Ok(s) => s,
            Err(msg) => return GuiActionOutcome::failed(msg, false),
        };
        return execute_gui_steps(cancel, backend, state, steps, cfg).await;
    }
    let action = match parse_action(name, args) {
        Ok(a) => a,
        Err(msg) => return GuiActionOutcome::failed(msg, false),
    };
    execute_gui_action(cancel, backend, state, action, cfg).await
}

/// Canonical MCP-compatible tool definitions shared by `guild-mcp` and embedded hosts.
pub fn tool_definitions() -> Value {
    json!([
        {
            "name": "screenshot",
            "description": "Capture the current desktop screen without moving the mouse or pressing keys. Returns frame_id, dimensions, changed status, and the JPEG screenshot.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "crop",
            "description": "Capture a sharp upscaled close-up of rectangle (x, y, width, height) in full-screen screenshot pixel coordinates. Stateless: pointer tools always remain in full-screen coordinates.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "x": { "type": "number", "description": "Left X pixel coordinate in the full screenshot." },
                    "y": { "type": "number", "description": "Top Y pixel coordinate in the full screenshot." },
                    "width": { "type": "number", "description": "Width in full-screenshot pixels (> 0)." },
                    "height": { "type": "number", "description": "Height in full-screenshot pixels (> 0)." }
                },
                "required": ["x", "y", "width", "height"],
                "additionalProperties": false
            }
        },
        {
            "name": "click",
            "description": "Click at encoded screenshot pixel coordinates (x, y) and return the settled screenshot with frame_id and changed status.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "x": { "type": "number", "description": "X pixel coordinate in the returned screenshot." },
                    "y": { "type": "number", "description": "Y pixel coordinate in the returned screenshot." },
                    "button": { "type": "string", "enum": ["left", "right", "middle"], "description": "Mouse button (default left)." },
                    "count": { "type": "integer", "minimum": 1, "maximum": 3, "description": "Click count (1, 2, or 3; default 1)." }
                },
                "required": ["x", "y"],
                "additionalProperties": false
            }
        },
        {
            "name": "move",
            "description": "Move the pointer to encoded screenshot pixel coordinates (x, y) and return the settled screenshot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "x": { "type": "number" },
                    "y": { "type": "number" }
                },
                "required": ["x", "y"],
                "additionalProperties": false
            }
        },
        {
            "name": "drag",
            "description": "Press left button at (x1, y1), drag to (x2, y2), release, and return the settled screenshot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "x1": { "type": "number" },
                    "y1": { "type": "number" },
                    "x2": { "type": "number" },
                    "y2": { "type": "number" }
                },
                "required": ["x1", "y1", "x2", "y2"],
                "additionalProperties": false
            }
        },
        {
            "name": "scroll",
            "description": "Scroll at (x, y) by dx/dy ticks (clamped to +/-50 ticks) and return the settled screenshot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "x": { "type": "number" },
                    "y": { "type": "number" },
                    "dx": { "type": "integer" },
                    "dy": { "type": "integer" }
                },
                "required": ["x", "y"],
                "additionalProperties": false
            }
        },
        {
            "name": "type",
            "description": "Type text into the currently focused field and return the settled screenshot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": { "type": "string" }
                },
                "required": ["text"],
                "additionalProperties": false
            }
        },
        {
            "name": "key",
            "description": "Press a key or chord (e.g. 'enter', 'ctrl+l', 'alt+tab') and return the settled screenshot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "combo": { "type": "string" }
                },
                "required": ["combo"],
                "additionalProperties": false
            }
        },
        {
            "name": "wait",
            "description": "Wait for ms milliseconds (capped at 10000ms) and return a fresh screenshot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "ms": { "type": "integer", "minimum": 0 }
                },
                "required": ["ms"],
                "additionalProperties": false
            }
        },
        {
            "name": "run_steps",
            "description": "Execute up to 50 input steps (click, move, drag, scroll, type, key, wait) sequentially with no intermediate screenshots and return one final settled screenshot. Use only for predictable sequences; do not batch branching UI or destructive actions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "steps": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 50,
                        "items": {
                            "type": "object",
                            "properties": {
                                "tool": {
                                    "type": "string",
                                    "enum": ["click", "move", "drag", "scroll", "type", "key", "wait"]
                                },
                                "x": { "type": "number", "description": "X pixel coordinate (click, move, scroll)." },
                                "y": { "type": "number", "description": "Y pixel coordinate (click, move, scroll)." },
                                "button": { "type": "string", "enum": ["left", "right", "middle"], "description": "Mouse button (click)." },
                                "count": { "type": "integer", "minimum": 1, "maximum": 3, "description": "Click count 1-3 (click)." },
                                "x1": { "type": "number", "description": "Start X pixel coordinate (drag)." },
                                "y1": { "type": "number", "description": "Start Y pixel coordinate (drag)." },
                                "x2": { "type": "number", "description": "End X pixel coordinate (drag)." },
                                "y2": { "type": "number", "description": "End Y pixel coordinate (drag)." },
                                "dx": { "type": "integer", "description": "Horizontal scroll ticks, +/-50 (scroll)." },
                                "dy": { "type": "integer", "description": "Vertical scroll ticks, +/-50 (scroll)." },
                                "text": { "type": "string", "description": "Text to type (type)." },
                                "combo": { "type": "string", "description": "Key name or chord (key)." },
                                "ms": { "type": "integer", "minimum": 0, "description": "Wait duration in ms, max 10000 (wait)." }
                            },
                            "required": ["tool"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["steps"],
                "additionalProperties": false
            }
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::RawFrame;
    use crate::hands::{HandsAbortReason, MockGuiHandsBackend};

    fn fast_cfg() -> HandsConfig {
        HandsConfig {
            click_settle_ms: 0,
            type_settle_ms: 0,
            settle_poll_ms: 10,
            ..HandsConfig::default()
        }
    }

    #[test]
    fn tool_definitions_exposes_all_nine_tools_with_schemas() {
        let defs = tool_definitions();
        let arr = defs.as_array().expect("tool_definitions must be an array");
        let names: Vec<&str> = arr
            .iter()
            .map(|t| t["name"].as_str().expect("string name"))
            .collect();
        assert_eq!(
            names,
            vec![
                "screenshot",
                "crop",
                "click",
                "move",
                "drag",
                "scroll",
                "type",
                "key",
                "wait",
                "run_steps"
            ]
        );
        for tool in arr {
            assert!(tool["description"].is_string());
            assert_eq!(tool["inputSchema"]["type"], "object");
        }
    }

    #[test]
    fn every_defined_tool_has_a_parse_action_arm() {
        let defs = tool_definitions();
        for tool in defs.as_array().unwrap() {
            let name = tool["name"].as_str().unwrap();
            if name == "run_steps" {
                continue;
            }
            let err = parse_action(name, &json!({})).err();
            if let Some(msg) = err {
                assert!(
                    !msg.starts_with("unknown tool"),
                    "tool '{name}' missing from parse_action"
                );
            }
        }
    }

    #[tokio::test]
    async fn call_tool_executes_screenshot_and_click() {
        let f1 = RawFrame::solid_rgba(64, 36, [20, 40, 60, 255]);
        let f2 = RawFrame::solid_rgba(64, 36, [200, 100, 50, 255]);
        let backend = MockGuiHandsBackend::new((64, 36), vec![f1, f2]);
        let mut state = HandsSessionState::default();
        let cancel = CancellationToken::new();

        let shot = call_tool(
            &cancel,
            &backend,
            &mut state,
            "screenshot",
            &json!({}),
            &fast_cfg(),
        )
        .await;
        assert!(matches!(shot, GuiActionOutcome::Ok(_)));

        let click = call_tool(
            &cancel,
            &backend,
            &mut state,
            "click",
            &json!({ "x": 10, "y": 20, "button": "left", "count": 1 }),
            &fast_cfg(),
        )
        .await;
        match click {
            GuiActionOutcome::Ok(res) => assert!(res.changed),
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn call_tool_unknown_or_bad_args_returns_non_retryable_failure_without_touching_cursor() {
        let f1 = RawFrame::solid_rgba(64, 36, [0, 0, 0, 255]);
        let backend = MockGuiHandsBackend::new((64, 36), vec![f1]);
        let mut state = HandsSessionState {
            expected_cursor: Some((12.0, 34.0)),
            ..HandsSessionState::default()
        };
        let cancel = CancellationToken::new();

        let unknown = call_tool(&cancel, &backend, &mut state, "nope", &json!({}), &fast_cfg()).await;
        assert!(matches!(
            unknown,
            GuiActionOutcome::Failed { retryable: false, .. }
        ));
        assert_eq!(state.expected_cursor, Some((12.0, 34.0)));

        let bad = call_tool(
            &cancel,
            &backend,
            &mut state,
            "click",
            &json!({ "x": "oops", "y": 5 }),
            &fast_cfg(),
        )
        .await;
        assert!(matches!(
            bad,
            GuiActionOutcome::Failed { retryable: false, .. }
        ));
        assert_eq!(state.expected_cursor, Some((12.0, 34.0)));
    }

    #[tokio::test]
    async fn call_tool_cancelled_token_returns_aborted_by_user_cancelled() {
        let f1 = RawFrame::solid_rgba(64, 36, [0, 0, 0, 255]);
        let backend = MockGuiHandsBackend::new((64, 36), vec![f1]);
        let mut state = HandsSessionState::default();
        let cancel = CancellationToken::new();
        cancel.cancel();

        let res = call_tool(
            &cancel,
            &backend,
            &mut state,
            "screenshot",
            &json!({}),
            &fast_cfg(),
        )
        .await;
        assert!(matches!(
            res,
            GuiActionOutcome::AbortedByUser {
                reason: HandsAbortReason::Cancelled,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn call_tool_run_steps_executes_batch_and_returns_single_screenshot() {
        let f1 = RawFrame::solid_rgba(64, 36, [20, 40, 60, 255]);
        let f2 = RawFrame::solid_rgba(64, 36, [200, 100, 50, 255]);
        let backend = MockGuiHandsBackend::new((64, 36), vec![f1, f2]);
        let mut state = HandsSessionState::default();
        let cancel = CancellationToken::new();

        let _ = call_tool(&cancel, &backend, &mut state, "screenshot", &json!({}), &fast_cfg()).await;
        let res = call_tool(
            &cancel,
            &backend,
            &mut state,
            "run_steps",
            &json!({
                "steps": [
                    { "tool": "click", "x": 10, "y": 20 },
                    { "tool": "type", "text": "hello" },
                    { "tool": "key", "combo": "enter" }
                ]
            }),
            &fast_cfg(),
        )
        .await;
        match res {
            GuiActionOutcome::Ok(ok) => assert!(ok.changed),
            other => panic!("expected Ok, got {other:?}"),
        }
        assert_eq!(backend.recorded_events().len(), 3);
    }

    #[tokio::test]
    async fn call_tool_run_steps_rejects_nested_and_invalid_without_executing() {
        let f1 = RawFrame::solid_rgba(64, 36, [0, 0, 0, 255]);
        let backend = MockGuiHandsBackend::new((64, 36), vec![f1]);
        let mut state = HandsSessionState::default();
        let cancel = CancellationToken::new();

        for forbidden in ["run_steps", "screenshot", "crop"] {
            let res = call_tool(
                &cancel,
                &backend,
                &mut state,
                "run_steps",
                &json!({
                    "steps": [
                        { "tool": "click", "x": 10, "y": 10 },
                        { "tool": forbidden }
                    ]
                }),
                &fast_cfg(),
            )
            .await;
            assert!(matches!(res, GuiActionOutcome::Failed { retryable: false, .. }));
        }

        let bad_step = call_tool(
            &cancel,
            &backend,
            &mut state,
            "run_steps",
            &json!({
                "steps": [
                    { "tool": "click", "x": 10, "y": 10 },
                    { "tool": "click", "x": "oops", "y": 10 }
                ]
            }),
            &fast_cfg(),
        )
        .await;
        match bad_step {
            GuiActionOutcome::Failed { error, retryable } => {
                assert!(!retryable);
                assert!(error.contains("step 1"), "expected step index in '{error}'");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert!(backend.recorded_events().is_empty());
    }
}
