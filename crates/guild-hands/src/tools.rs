use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::a11y::{
    DEFAULT_UI_SNAPSHOT_MAX_ELEMENTS, MAX_UI_ACT_TEXT_BYTES, MAX_UI_SNAPSHOT_ELEMENTS,
    UiActRequest, UiActionKind,
};
use crate::hands::{
    ClickButton, GuiActionOutcome, GuiBackend, HandsAction, HandsConfig, HandsSessionState,
    execute_gui_action_with_capture,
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

/// Returns true if `name` is an accessibility tool handled via `A11yBackend`
/// rather than `GuiBackend`.
pub fn is_a11y_tool(name: &str) -> bool {
    matches!(name, "ui_snapshot" | "ui_act")
}

/// Parses arguments for `ui_snapshot`: `(app, query, max_elements)`.
pub fn parse_ui_snapshot_args(
    args: &Value,
) -> Result<(Option<String>, Option<String>, usize), String> {
    let obj = args
        .as_object()
        .ok_or_else(|| "ui_snapshot arguments must be a JSON object".to_owned())?;
    for key in obj.keys() {
        if key != "app" && key != "query" && key != "max_elements" {
            return Err(format!("unknown argument '{key}' for ui_snapshot"));
        }
    }
    let app = match obj.get("app") {
        None => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Some(_) => return Err("app must be a string".to_owned()),
    };
    let query = match obj.get("query") {
        None => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Some(_) => return Err("query must be a string".to_owned()),
    };
    let max_elements = match obj.get("max_elements") {
        None => DEFAULT_UI_SNAPSHOT_MAX_ELEMENTS,
        Some(Value::Number(n)) => {
            let raw = n
                .as_u64()
                .ok_or_else(|| "max_elements must be a positive integer".to_owned())?;
            if raw == 0 || raw > MAX_UI_SNAPSHOT_ELEMENTS as u64 {
                return Err(format!(
                    "max_elements must be between 1 and {MAX_UI_SNAPSHOT_ELEMENTS}"
                ));
            }
            raw as usize
        }
        Some(_) => return Err("max_elements must be an integer".to_owned()),
    };
    Ok((app, query, max_elements))
}

/// Parses arguments for `ui_act`.
pub fn parse_ui_act_args(args: &Value) -> Result<UiActRequest, String> {
    let obj = args
        .as_object()
        .ok_or_else(|| "ui_act arguments must be a JSON object".to_owned())?;
    for key in obj.keys() {
        if key != "ref" && key != "action" && key != "text" {
            return Err(format!("unknown argument '{key}' for ui_act"));
        }
    }
    let ref_id = match obj.get("ref") {
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err("ref must be a non-empty string".to_owned());
            }
            trimmed.to_owned()
        }
        _ => return Err("missing or invalid string argument 'ref'".to_owned()),
    };
    let action = match obj.get("action").and_then(Value::as_str) {
        Some("press") => UiActionKind::Press,
        Some("toggle") => UiActionKind::Toggle,
        Some("focus") => UiActionKind::Focus,
        Some("set_text") => UiActionKind::SetText,
        Some(other) => return Err(format!("invalid action '{other}' for ui_act")),
        None => return Err("missing or invalid string argument 'action'".to_owned()),
    };
    let text = match (action, obj.get("text")) {
        (UiActionKind::SetText, Some(Value::String(s))) => {
            if s.len() > MAX_UI_ACT_TEXT_BYTES {
                return Err(format!(
                    "text exceeds {MAX_UI_ACT_TEXT_BYTES} byte limit for ui_act"
                ));
            }
            Some(s.clone())
        }
        (UiActionKind::SetText, _) => {
            return Err("action 'set_text' requires a string argument 'text'".to_owned());
        }
        (_, None) => None,
        (_, Some(_)) => {
            return Err(format!(
                "argument 'text' is only valid when action is 'set_text' (got '{}')",
                action.as_str()
            ));
        }
    };
    Ok(UiActRequest {
        ref_id,
        action,
        text,
    })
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
        "type" => {
            let obj = args
                .as_object()
                .ok_or_else(|| "type arguments must be a JSON object".to_owned())?;
            for key in obj.keys() {
                if !matches!(
                    key.as_str(),
                    "text" | "x" | "y" | "clear" | "submit" | "screenshot"
                ) {
                    return Err(format!("unknown argument '{key}' for type"));
                }
            }
            if let Some(v) = obj.get("screenshot")
                && !v.is_boolean()
            {
                return Err("missing or invalid boolean argument 'screenshot'".to_owned());
            }
            let point = match (obj.contains_key("x"), obj.contains_key("y")) {
                (false, false) => None,
                (true, true) => Some((req_f64(args, "x")?, req_f64(args, "y")?)),
                _ => {
                    return Err(
                        "type requires both 'x' and 'y' when clicking before typing".to_owned(),
                    );
                }
            };
            let clear = match obj.get("clear") {
                None => false,
                Some(Value::Bool(b)) => *b,
                Some(_) => return Err("missing or invalid boolean argument 'clear'".to_owned()),
            };
            let submit = match obj.get("submit") {
                None => false,
                Some(Value::Bool(b)) => *b,
                Some(_) => return Err("missing or invalid boolean argument 'submit'".to_owned()),
            };
            Ok(HandsAction::Type {
                text: req_str(args, "text")?,
                point,
                clear,
                submit,
            })
        }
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
    let action = match parse_action(name, args) {
        Ok(a) => a,
        Err(msg) => return GuiActionOutcome::failed(msg, false),
    };
    let capture_screenshot = args
        .get("screenshot")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    execute_gui_action_with_capture(cancel, backend, state, action, cfg, capture_screenshot).await
}

/// Canonical MCP-compatible tool definitions shared by `guild-mcp` and embedded hosts.
pub fn tool_definitions() -> Value {
    json!([
        {
            "name": "ui_snapshot",
            "description": "Read-only accessibility snapshot of a visible desktop app window (returns visible windows[], element refs like 'e1', roles, names, supported semantic actions, and pixel bounds when globally reliable) without taking a screenshot or popping up a capture dialog. Pass app to target a specific open window; if status is 'empty_tree' or 'unavailable', fall back to screenshot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "app": { "type": "string", "description": "Optional case-insensitive app name or window title filter (e.g. 'System Settings')." },
                    "query": { "type": "string", "description": "Optional case-insensitive filter matching element name or role." },
                    "max_elements": { "type": "integer", "minimum": 1, "maximum": 250, "description": "Maximum elements to return (default 120, max 250)." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "ui_act",
            "description": "Execute a coordinate-free semantic accessibility action (press, toggle, focus, set_text) on an element ref returned by the latest ui_snapshot. Works on floating Wayland windows without needing mouse coordinates.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "ref": { "type": "string", "description": "Element ref ID from the latest ui_snapshot (e.g. 'e1')." },
                    "action": { "type": "string", "enum": ["press", "toggle", "focus", "set_text"], "description": "Semantic action to execute." },
                    "text": { "type": "string", "description": "Text to set (required for set_text, forbidden for other actions)." }
                },
                "required": ["ref", "action"],
                "additionalProperties": false
            }
        },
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
                    "count": { "type": "integer", "minimum": 1, "maximum": 3, "description": "Click count (1, 2, or 3; default 1)." },
                    "screenshot": { "type": "boolean", "description": "Return a settled screenshot after this action (default true). Set false only when sending multiple actions together and taking a screenshot or crop at the end." }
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
                    "y": { "type": "number" },
                    "screenshot": { "type": "boolean", "description": "Return a settled screenshot after this action (default true). Set false only when sending multiple actions together and taking a screenshot or crop at the end." }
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
                    "y2": { "type": "number" },
                    "screenshot": { "type": "boolean", "description": "Return a settled screenshot after this action (default true). Set false only when sending multiple actions together and taking a screenshot or crop at the end." }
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
                    "dy": { "type": "integer" },
                    "screenshot": { "type": "boolean", "description": "Return a settled screenshot after this action (default true). Set false only when sending multiple actions together and taking a screenshot or crop at the end." }
                },
                "required": ["x", "y"],
                "additionalProperties": false
            }
        },
        {
            "name": "type",
            "description": "Type text into a field and return the settled screenshot. Optionally pass x and y to click and focus the target field first, clear=true to select all and delete existing text first, and submit=true to press Enter after typing (collapses click, clear, type, and enter into one call).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": { "type": "string", "description": "Text to type (may be empty only when clear=true)." },
                    "x": { "type": "number", "description": "Optional X pixel coordinate in the returned screenshot to click before typing (must be paired with y)." },
                    "y": { "type": "number", "description": "Optional Y pixel coordinate in the returned screenshot to click before typing (must be paired with x)." },
                    "clear": { "type": "boolean", "description": "Select all and delete existing field contents before typing (default false)." },
                    "submit": { "type": "boolean", "description": "Press Enter after typing (default false)." },
                    "screenshot": { "type": "boolean", "description": "Return a settled screenshot after this action (default true). Set false only when sending multiple actions together and taking a screenshot or crop at the end." }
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
                    "combo": { "type": "string" },
                    "screenshot": { "type": "boolean", "description": "Return a settled screenshot after this action (default true). Set false only when sending multiple actions together and taking a screenshot or crop at the end." }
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
            type_focus_delay_ms: 0,
            type_step_delay_ms: 0,
            settle_poll_ms: 10,
            ..HandsConfig::default()
        }
    }

    #[test]
    fn tool_definitions_exposes_all_eleven_tools_with_schemas() {
        let defs = tool_definitions();
        let arr = defs.as_array().expect("tool_definitions must be an array");
        let names: Vec<&str> = arr
            .iter()
            .map(|t| t["name"].as_str().expect("string name"))
            .collect();
        assert_eq!(
            names,
            vec![
                "ui_snapshot",
                "ui_act",
                "screenshot",
                "crop",
                "click",
                "move",
                "drag",
                "scroll",
                "type",
                "key",
                "wait"
            ]
        );
        for tool in arr {
            assert!(tool["description"].is_string());
            assert_eq!(tool["inputSchema"]["type"], "object");
        }
    }

    #[test]
    fn parse_ui_snapshot_args_rejects_unknown_keys_and_non_objects() {
        assert!(parse_ui_snapshot_args(&json!({"bogus": true})).is_err());
        assert!(parse_ui_snapshot_args(&json!({"max_elemnts": 10})).is_err());
        assert!(parse_ui_snapshot_args(&json!("not an object")).is_err());
        assert!(parse_ui_snapshot_args(&json!([1, 2, 3])).is_err());
        assert!(parse_ui_snapshot_args(&json!({"max_elements": 0})).is_err());
        assert!(parse_ui_snapshot_args(&json!({"max_elements": 999})).is_err());
        assert!(parse_ui_snapshot_args(&json!({"query": 123})).is_err());
        assert!(parse_ui_snapshot_args(&json!({"query": null})).is_err());
        assert!(parse_ui_snapshot_args(&json!({"app": null})).is_err());
        assert!(parse_ui_snapshot_args(&json!({"max_elements": null})).is_err());
        assert_eq!(
            parse_ui_snapshot_args(&json!({"app": "System Settings", "query": "save", "max_elements": 20})).unwrap(),
            (Some("System Settings".into()), Some("save".into()), 20)
        );
    }

    #[test]
    fn parse_ui_act_args_enforces_strict_schema_and_text_rules() {
        assert!(parse_ui_act_args(&json!("str")).is_err());
        assert!(parse_ui_act_args(&json!({"ref": "", "action": "press"})).is_err());
        assert!(parse_ui_act_args(&json!({"ref": "e1", "action": "click"})).is_err());
        assert!(parse_ui_act_args(&json!({"ref": "e1", "action": "press", "text": "x"})).is_err());
        assert!(parse_ui_act_args(&json!({"ref": "e1", "action": "set_text"})).is_err());
        assert!(parse_ui_act_args(&json!({"ref": "e1", "action": "set_text", "text": null})).is_err());
        assert!(parse_ui_act_args(&json!({"ref": "e1", "action": "press", "extra": 1})).is_err());
        let huge = "a".repeat(MAX_UI_ACT_TEXT_BYTES + 1);
        assert!(parse_ui_act_args(&json!({"ref": "e1", "action": "set_text", "text": huge})).is_err());

        let parsed =
            parse_ui_act_args(&json!({"ref": "e2", "action": "set_text", "text": "hello"}))
                .unwrap();
        assert_eq!(
            parsed,
            UiActRequest {
                ref_id: "e2".into(),
                action: UiActionKind::SetText,
                text: Some("hello".into()),
            }
        );
    }

    #[test]
    fn every_defined_tool_has_a_parse_action_arm() {
        let defs = tool_definitions();
        for tool in defs.as_array().unwrap() {
            let name = tool["name"].as_str().unwrap();
            if name == "ui_snapshot" {
                assert!(parse_ui_snapshot_args(&json!({})).is_ok());
                continue;
            }
            if name == "ui_act" {
                assert!(parse_ui_act_args(&json!({"ref": "e1", "action": "press"})).is_ok());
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

    #[test]
    fn parse_action_type_validates_optional_click_clear_and_submit() {
        assert_eq!(
            parse_action("type", &json!({ "text": "hello" })).unwrap(),
            HandsAction::Type {
                text: "hello".into(),
                point: None,
                clear: false,
                submit: false,
            }
        );
        assert_eq!(
            parse_action(
                "type",
                &json!({ "text": "rust", "x": 120, "y": 45, "clear": true, "submit": true })
            )
            .unwrap(),
            HandsAction::Type {
                text: "rust".into(),
                point: Some((120.0, 45.0)),
                clear: true,
                submit: true,
            }
        );
        assert!(parse_action("type", &json!({ "text": "a", "x": 10 })).is_err());
        assert!(parse_action("type", &json!({ "text": "a", "y": 10 })).is_err());
        assert!(parse_action("type", &json!({ "text": "a", "x": null, "y": 10 })).is_err());
        assert!(parse_action("type", &json!({ "text": "a", "clear": "true" })).is_err());
        assert!(parse_action("type", &json!({ "text": "a", "submit": 1 })).is_err());
        assert!(parse_action("type", &json!({ "text": "a", "screenshot": "no" })).is_err());
        assert!(parse_action("type", &json!({ "text": "a", "extra": true })).is_err());
        assert!(parse_action("type", &json!("not an object")).is_err());
    }

    #[tokio::test]
    async fn call_tool_type_compound_executes_and_supports_screenshot_false() {
        use crate::hands::{RecordedHandsOp, ResolvedAction};

        let f1 = RawFrame::solid_rgba(64, 36, [10, 10, 10, 255]);
        let f2 = RawFrame::solid_rgba(64, 36, [200, 100, 50, 255]);
        let backend = MockGuiHandsBackend::new((64, 36), vec![f1, f2]);
        let mut state = HandsSessionState::default();
        let cancel = CancellationToken::new();

        let _ = call_tool(&cancel, &backend, &mut state, "screenshot", &json!({}), &fast_cfg()).await;
        let out = call_tool(
            &cancel,
            &backend,
            &mut state,
            "type",
            &json!({
                "text": "abc",
                "x": 20,
                "y": 15,
                "clear": true,
                "submit": true,
                "screenshot": false
            }),
            &fast_cfg(),
        )
        .await;
        match out {
            GuiActionOutcome::Ok(res) => assert!(res.image_base64.is_empty()),
            other => panic!("expected Ok, got {other:?}"),
        }
        assert_eq!(state.expected_cursor, Some((20.0, 15.0)));
        assert!(matches!(
            backend.recorded_events().as_slice(),
            [
                RecordedHandsOp::Action(ResolvedAction::Click { x: 20, y: 15, .. }),
                RecordedHandsOp::Action(ResolvedAction::Key { .. }),
                RecordedHandsOp::Action(ResolvedAction::Key { combo }) ,
                RecordedHandsOp::TypeChunk(text),
                RecordedHandsOp::Action(ResolvedAction::Key { combo: submit_key }),
            ] if combo == "backspace" && text == "abc" && submit_key == "enter"
        ));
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
    async fn call_tool_screenshot_false_skips_capture_and_preserves_last_frame() {
        let f1 = RawFrame::solid_rgba(64, 36, [10, 10, 10, 255]);
        let f2 = RawFrame::solid_rgba(64, 36, [200, 100, 50, 255]);
        let backend = MockGuiHandsBackend::new((64, 36), vec![f1.clone(), f2]);
        let mut state = HandsSessionState::default();
        let cancel = CancellationToken::new();

        let _ = call_tool(&cancel, &backend, &mut state, "screenshot", &json!({}), &fast_cfg()).await;
        let last_id = state.last_frame.as_ref().unwrap().frame_id;
        let out = call_tool(
            &cancel,
            &backend,
            &mut state,
            "click",
            &json!({ "x": 10, "y": 20, "screenshot": false }),
            &fast_cfg(),
        )
        .await;
        match out {
            GuiActionOutcome::Ok(res) => {
                assert!(res.image_base64.is_empty());
                assert_eq!(res.frame_id, last_id);
                assert!(!res.changed);
            }
            other => panic!("expected Ok, got {other:?}"),
        }
        assert_eq!(state.last_frame.as_ref().unwrap().frame_id, last_id);
        assert!(state.expected_cursor.is_some());
    }

    #[tokio::test]
    #[ignore = "1080p benchmark; run with --ignored --nocapture"]
    async fn eval_screenshot_false_vs_true_eight_clicks_1080p() {
        use std::time::Instant;
        let cfg = HandsConfig::default(); // real 450ms settle budget, 50ms poll, 1280px max width, q75 JPEG
        let f1 = RawFrame::solid_rgba(1920, 1080, [20, 30, 40, 255]);
        let f2 = RawFrame::solid_rgba(1920, 1080, [200, 120, 60, 255]);
        let cancel = CancellationToken::new();

        let mut true_ms = Vec::new();
        let mut false_ms = Vec::new();
        let mut true_bytes = 0usize;
        let mut false_bytes = 0usize;

        for trial in 0..7 {
            let run_true = async {
                let backend = MockGuiHandsBackend::new((1920, 1080), vec![f1.clone(), f2.clone()]);
                let mut state = HandsSessionState::default();
                let _ = call_tool(&cancel, &backend, &mut state, "screenshot", &json!({}), &cfg).await;
                let mut bytes = 0usize;
                let t0 = Instant::now();
                for i in 0..8 {
                    let out = call_tool(
                        &cancel,
                        &backend,
                        &mut state,
                        "click",
                        &json!({ "x": 100 + i * 20, "y": 200, "screenshot": true }),
                        &cfg,
                    )
                    .await;
                    if let GuiActionOutcome::Ok(r) = out {
                        bytes += r.image_base64.len();
                    }
                }
                (t0.elapsed().as_secs_f64() * 1000.0, bytes)
            };
            let run_false = async {
                let backend = MockGuiHandsBackend::new((1920, 1080), vec![f1.clone(), f2.clone()]);
                let mut state = HandsSessionState::default();
                let _ = call_tool(&cancel, &backend, &mut state, "screenshot", &json!({}), &cfg).await;
                let mut bytes = 0usize;
                let t0 = Instant::now();
                for i in 0..8 {
                    let out = call_tool(
                        &cancel,
                        &backend,
                        &mut state,
                        "click",
                        &json!({ "x": 100 + i * 20, "y": 200, "screenshot": i == 7 }),
                        &cfg,
                    )
                    .await;
                    if let GuiActionOutcome::Ok(r) = out {
                        bytes += r.image_base64.len();
                    }
                }
                (t0.elapsed().as_secs_f64() * 1000.0, bytes)
            };

            if trial % 2 == 0 {
                let (tm, tb) = run_true.await;
                let (fm, fb) = run_false.await;
                true_ms.push(tm);
                false_ms.push(fm);
                true_bytes = tb;
                false_bytes = fb;
            } else {
                let (fm, fb) = run_false.await;
                let (tm, tb) = run_true.await;
                true_ms.push(tm);
                false_ms.push(fm);
                true_bytes = tb;
                false_bytes = fb;
            }
        }
        true_ms.sort_by(|a, b| a.total_cmp(b));
        false_ms.sort_by(|a, b| a.total_cmp(b));
        eprintln!(
            "EVAL_8_CLICKS_1080P: screenshot=true median={:.1}ms (range {:.1}-{:.1}ms) base64={}B | screenshot=false+last median={:.1}ms (range {:.1}-{:.1}ms) base64={}B | speedup={:.1}x payload_reduction={:.1}%",
            true_ms[3],
            true_ms[0],
            true_ms[6],
            true_bytes,
            false_ms[3],
            false_ms[0],
            false_ms[6],
            false_bytes,
            true_ms[3] / false_ms[3].max(0.01),
            (1.0 - (false_bytes as f64 / true_bytes as f64)) * 100.0
        );
        assert!(false_ms[3] < true_ms[3]);
    }
}
