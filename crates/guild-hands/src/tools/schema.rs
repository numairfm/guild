use serde_json::{Value, json};

use crate::a11y::MAX_UI_SNAPSHOT_ELEMENTS;
use crate::hands::MAX_SCROLL_TICKS;

use super::parse::{
    MAX_ACT_STEPS, MAX_PLAN_STEPS, MAX_TIMELINE_DURATION_MS, MAX_TIMELINE_EVENTS,
    MAX_TIMELINE_HOLD_MS, MAX_WAIT_MS,
};

/// Canonical MCP-compatible tool definitions (all 5 Shape 1 verbs).
pub fn tool_definitions() -> Value {
    tool_definitions_for(true)
}

/// Returns the 4 pixel-first verbs when `a11y_enabled` is `false`, or all 5
/// Shape 1 verbs (`observe`, `see`, `act`, `plan`, `timeline`) when `true`.
pub fn tool_definitions_for(a11y_enabled: bool) -> Value {
    let region_schema = json!({
        "type": "object",
        "properties": {
            "x": { "type": "number" },
            "y": { "type": "number" },
            "width": { "type": "number" },
            "height": { "type": "number" }
        },
        "required": ["x", "y", "width", "height"],
        "additionalProperties": false
    });

    let mut step_props = json!({
        "op": {
            "type": "string",
            "enum": if a11y_enabled {
                json!(["click", "move", "drag", "scroll", "type", "key", "wait", "press", "toggle", "select", "focus", "set"])
            } else {
                json!(["click", "move", "drag", "scroll", "type", "key", "wait"])
            }
        },
        "x": { "type": "number" },
        "y": { "type": "number" },
        "x2": { "type": "number" },
        "y2": { "type": "number" },
        "button": { "type": "string", "enum": ["left", "right", "middle"] },
        "count": { "type": "integer", "minimum": 1, "maximum": 3 },
        "dx": { "type": "integer", "minimum": -MAX_SCROLL_TICKS, "maximum": MAX_SCROLL_TICKS },
        "dy": { "type": "integer", "minimum": -MAX_SCROLL_TICKS, "maximum": MAX_SCROLL_TICKS },
        "text": { "type": "string", "minLength": 1 },
        "combo": { "type": "string", "minLength": 1 },
        "ms": { "type": "integer", "minimum": 0, "maximum": MAX_WAIT_MS }
    });
    if a11y_enabled && let Some(obj) = step_props.as_object_mut() {
        obj.insert("ref".into(), json!({ "type": "string" }));
        obj.insert("role".into(), json!({ "type": "string" }));
        obj.insert("name".into(), json!({ "type": "string" }));
    }

    let mut expect_props = json!({
        "changed": { "type": "boolean" },
        "region": region_schema,
        "min_pct": { "type": "number", "minimum": 0, "maximum": 100 }
    });
    if a11y_enabled && let Some(obj) = expect_props.as_object_mut() {
        obj.insert("role".into(), json!({ "type": "string" }));
        obj.insert("name".into(), json!({ "type": "string" }));
        obj.insert("value".into(), json!({ "type": "string" }));
        obj.insert("checked".into(), json!({ "type": "boolean" }));
        obj.insert("selected".into(), json!({ "type": "boolean" }));
        obj.insert("window".into(), json!({ "type": "string" }));
    }

    let mut plan_step_props = step_props.clone();
    if let Some(obj) = plan_step_props.as_object_mut() {
        obj.insert(
            "expect".into(),
            json!({
                "type": "object",
                "properties": expect_props,
                "additionalProperties": false
            }),
        );
        if a11y_enabled {
            obj.insert("from".into(), json!({ "type": "string" }));
        }
    }

    let mut plan_props = json!({
        "steps": {
            "type": "array",
            "minItems": 1,
            "maxItems": MAX_PLAN_STEPS,
            "items": {
                "type": "object",
                "properties": plan_step_props,
                "required": ["op"],
                "additionalProperties": false
            }
        },
        "see": { "type": "boolean" }
    });
    if a11y_enabled && let Some(obj) = plan_props.as_object_mut() {
        obj.insert("app".into(), json!({ "type": "string" }));
        obj.insert("window".into(), json!({ "type": "string" }));
    }

    let mut tools = vec![
        json!({
            "name": "see",
            "description": "Read-only screenshot of the full screen, or a stateless close-up when region is set (full-screen coordinates).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "region": region_schema
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "act",
            "description": format!("Run 1 to {MAX_ACT_STEPS} desktop steps in order. Captures one settled screenshot at the end when see is true (default true if any step uses pixel input)."),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "steps": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": MAX_ACT_STEPS,
                        "items": {
                            "type": "object",
                            "properties": step_props,
                            "required": ["op"],
                            "additionalProperties": false
                        }
                    },
                    "see": { "type": "boolean" }
                },
                "required": ["steps"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "plan",
            "description": format!("Run 1 to {MAX_PLAN_STEPS} checked steps. Verifies each expect (and optional from) before continuing; pixel checks prove visible change, not meaning. Stops on first mismatch and never auto-replays."),
            "inputSchema": {
                "type": "object",
                "properties": plan_props,
                "required": ["steps"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "timeline",
            "description": "Play timed key/pointer events (ms from start) with up-front validation and cancel-safe release. Optional final screenshot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "events": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": MAX_TIMELINE_EVENTS,
                        "items": {
                            "type": "object",
                            "properties": {
                                "at_ms": { "type": "integer", "minimum": 0, "maximum": MAX_TIMELINE_DURATION_MS },
                                "op": { "type": "string", "enum": ["key_down", "key_up", "key_tap", "pointer_down", "pointer_move", "pointer_up", "pointer_tap"] },
                                "combo": { "type": "string" },
                                "x": { "type": "number" },
                                "y": { "type": "number" },
                                "button": { "type": "string", "enum": ["left", "right", "middle"] },
                                "hold_ms": { "type": "integer", "minimum": 1, "maximum": MAX_TIMELINE_HOLD_MS }
                            },
                            "required": ["at_ms", "op"],
                            "additionalProperties": false
                        }
                    },
                    "see": { "type": "boolean" }
                },
                "required": ["events"],
                "additionalProperties": false
            }
        }),
    ];

    if a11y_enabled {
        tools.insert(
            0,
            json!({
                "name": "observe",
                "description": "Read-only accessibility outline with values, states, stable refs, and windows[]. Repeat reads return diffs unless full is true.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "app": { "type": "string" },
                        "query": { "type": "string" },
                        "full": { "type": "boolean" },
                        "max_elements": { "type": "integer", "minimum": 1, "maximum": MAX_UI_SNAPSHOT_ELEMENTS }
                    },
                    "additionalProperties": false
                }
            }),
        );
    }

    Value::Array(tools)
}
