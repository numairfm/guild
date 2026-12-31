use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::a11y::{MAX_UI_ACT_TEXT_BYTES, MAX_UI_SNAPSHOT_ELEMENTS, UiActionKind};
use crate::hands::{ClickButton, MAX_SCROLL_TICKS};

pub const MAX_ACT_STEPS: usize = 16;
pub const MAX_PLAN_STEPS: usize = 8;
pub const MAX_WAIT_MS: u64 = 5_000;
pub const MAX_TIMELINE_EVENTS: usize = 2_000;
pub const MAX_TIMELINE_DURATION_MS: u64 = 60_000;
pub const MAX_TIMELINE_HOLD_MS: u64 = 5_000;
pub const DEFAULT_TIMELINE_HOLD_MS: u64 = 40;

const PIXEL_STEP_OP_SHAPES: &[(&str, &str)] = &[
    ("click", "click{x,y,button?,count?}"),
    ("move", "move{x,y}"),
    ("drag", "drag{x,y,x2,y2}"),
    ("scroll", "scroll{x,y,dx?,dy?}"),
    ("type", "type{text}"),
    ("key", "key{combo}"),
    ("wait", "wait{ms}"),
];

const A11Y_STEP_OP_SHAPES: &[(&str, &str)] = &[
    ("press", "press{ref|name,role?}"),
    ("toggle", "toggle{ref|name,role?}"),
    ("select", "select{ref|name,role?}"),
    ("focus", "focus{ref|name,role?}"),
    ("set", "set{ref|name,role?,text}"),
];

pub(crate) const TIMELINE_OP_SHAPES: &[(&str, &str)] = &[
    ("key_down", "key_down{at_ms,combo}"),
    ("key_up", "key_up{at_ms,combo}"),
    ("key_tap", "key_tap{at_ms,combo,hold_ms?}"),
    ("pointer_move", "pointer_move{at_ms,x,y}"),
    ("pointer_down", "pointer_down{at_ms,x,y,button?}"),
    ("pointer_up", "pointer_up{at_ms,x,y,button?}"),
    ("pointer_tap", "pointer_tap{at_ms,x,y,button?,hold_ms?}"),
];

pub(crate) fn step_op_names(allow_a11y: bool) -> Vec<&'static str> {
    let mut names: Vec<&'static str> = PIXEL_STEP_OP_SHAPES.iter().map(|(n, _)| *n).collect();
    if allow_a11y {
        names.extend(A11Y_STEP_OP_SHAPES.iter().map(|(n, _)| *n));
    }
    names
}

pub(crate) fn timeline_op_names() -> Vec<&'static str> {
    TIMELINE_OP_SHAPES.iter().map(|(n, _)| *n).collect()
}

pub(crate) fn step_op_shape(op: &str, allow_a11y: bool) -> Option<&'static str> {
    if let Some((_, shape)) = PIXEL_STEP_OP_SHAPES.iter().find(|(name, _)| *name == op) {
        return Some(shape);
    }
    if allow_a11y {
        return A11Y_STEP_OP_SHAPES
            .iter()
            .find(|(name, _)| *name == op)
            .map(|(_, shape)| *shape);
    }
    None
}

pub(crate) fn step_op_shapes_summary(allow_a11y: bool) -> String {
    let mut parts: Vec<&str> = PIXEL_STEP_OP_SHAPES.iter().map(|(_, s)| *s).collect();
    if allow_a11y {
        parts.extend(A11Y_STEP_OP_SHAPES.iter().map(|(_, s)| *s));
    }
    parts.join(", ")
}

pub(crate) fn timeline_op_shape(op: &str) -> Option<&'static str> {
    TIMELINE_OP_SHAPES
        .iter()
        .find(|(name, _)| *name == op)
        .map(|(_, shape)| *shape)
}

pub(crate) fn timeline_op_shapes_summary() -> String {
    TIMELINE_OP_SHAPES
        .iter()
        .map(|(_, s)| *s)
        .collect::<Vec<_>>()
        .join(", ")
}

fn with_shape_hint(err: String, shape: Option<&str>) -> String {
    match shape {
        Some(s) => format!("{err} (expected: {s})"),
        None => err,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SeeArgs {
    pub region: Option<(f64, f64, f64, f64)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ObserveArgs {
    pub app: Option<String>,
    pub query: Option<String>,
    pub full: bool,
    pub max_elements: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticTarget {
    pub ref_id: Option<String>,
    pub role: Option<String>,
    pub name: Option<String>,
}

impl SemanticTarget {
    pub fn key(&self) -> String {
        if let Some(r) = &self.ref_id {
            format!("ref:{r}")
        } else {
            format!(
                "named:{}:{}",
                self.role.as_deref().unwrap_or("").to_ascii_lowercase(),
                self.name.as_deref().unwrap_or("").trim().to_ascii_lowercase()
            )
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum StepOp {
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
        x: f64,
        y: f64,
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
    },
    Key {
        combo: String,
    },
    Wait {
        ms: u64,
    },
    Semantic {
        kind: UiActionKind,
        target: SemanticTarget,
        text: Option<String>,
    },
}

impl StepOp {
    pub fn is_semantic(&self) -> bool {
        matches!(self, StepOp::Semantic { .. })
    }

    pub fn is_pixel(&self) -> bool {
        matches!(
            self,
            StepOp::Click { .. }
                | StepOp::Move { .. }
                | StepOp::Drag { .. }
                | StepOp::Scroll { .. }
                | StepOp::Type { .. }
                | StepOp::Key { .. }
        )
    }

    pub fn is_assignment(&self) -> bool {
        matches!(
            self,
            StepOp::Semantic {
                kind: UiActionKind::SetText
                    | UiActionKind::SetValue
                    | UiActionKind::Toggle
                    | UiActionKind::Select,
                ..
            }
        )
    }

    pub fn semantic_parts(&self) -> Option<(UiActionKind, &SemanticTarget, Option<&str>)> {
        match self {
            StepOp::Semantic { kind, target, text } => Some((*kind, target, text.as_deref())),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ActArgs {
    pub steps: Vec<StepOp>,
    pub see: Option<bool>,
}

impl ActArgs {
    pub fn wants_see(&self) -> bool {
        self.see
            .unwrap_or_else(|| self.steps.iter().any(StepOp::is_pixel))
    }

    pub fn needs_pixel_backend(&self) -> bool {
        self.steps.iter().any(StepOp::is_pixel) || self.wants_see()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PlanExpect {
    pub changed: Option<bool>,
    pub region: Option<(f64, f64, f64, f64)>,
    pub min_pct: Option<f64>,
    pub role: Option<String>,
    pub name: Option<String>,
    pub value: Option<String>,
    pub checked: Option<bool>,
    pub selected: Option<bool>,
    pub window: Option<String>,
}

impl PlanExpect {
    pub fn has_pixel_check(&self) -> bool {
        self.changed.is_some() || self.region.is_some() || self.min_pct.is_some()
    }

    pub fn has_semantic_check(&self) -> bool {
        self.role.is_some()
            || self.name.is_some()
            || self.value.is_some()
            || self.checked.is_some()
            || self.selected.is_some()
            || self.window.is_some()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlanStep {
    pub op: StepOp,
    pub from: Option<String>,
    pub expect: Option<PlanExpect>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlanArgs {
    pub app: Option<String>,
    pub window: Option<String>,
    pub steps: Vec<PlanStep>,
    pub see: Option<bool>,
}

impl PlanArgs {
    pub fn wants_see(&self) -> bool {
        self.see.unwrap_or_else(|| {
            self.steps.iter().any(|s| {
                s.op.is_pixel() || s.expect.as_ref().is_some_and(PlanExpect::has_pixel_check)
            })
        })
    }

    pub fn needs_pixel_backend(&self) -> bool {
        self.steps.iter().any(|s| {
            s.op.is_pixel() || s.expect.as_ref().is_some_and(PlanExpect::has_pixel_check)
        }) || self.wants_see()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum RawTimelineOp {
    KeyDown { combo: String },
    KeyUp { combo: String },
    KeyTap { combo: String, hold_ms: u64 },
    PointerDown { x: f64, y: f64, button: ClickButton },
    PointerMove { x: f64, y: f64 },
    PointerUp { x: f64, y: f64, button: ClickButton },
    PointerTap {
        x: f64,
        y: f64,
        button: ClickButton,
        hold_ms: u64,
    },
}

impl RawTimelineOp {
    pub fn is_pointer(&self) -> bool {
        !matches!(
            self,
            RawTimelineOp::KeyDown { .. }
                | RawTimelineOp::KeyUp { .. }
                | RawTimelineOp::KeyTap { .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RawTimelineEvent {
    pub at_ms: u64,
    pub op: RawTimelineOp,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TimelineArgs {
    pub events: Vec<RawTimelineEvent>,
    pub see: bool,
}

fn require_obj<'a>(args: &'a Value, ctx: &str) -> Result<&'a serde_json::Map<String, Value>, String> {
    args.as_object()
        .ok_or_else(|| format!("{ctx} arguments must be a JSON object"))
}

fn reject_unknown_keys(
    obj: &serde_json::Map<String, Value>,
    allowed: &[&str],
    ctx: &str,
) -> Result<(), String> {
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("unknown argument '{key}' for {ctx}"));
        }
    }
    Ok(())
}

fn opt_string(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    ctx: &str,
) -> Result<Option<String>, String> {
    match obj.get(key) {
        None => Ok(None),
        Some(v) => v
            .as_str()
            .map(|s| Some(s.to_owned()))
            .ok_or_else(|| format!("argument '{key}' for {ctx} must be a string")),
    }
}

fn req_non_empty_string(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    ctx: &str,
) -> Result<String, String> {
    let s = obj
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing or invalid string argument '{key}' for {ctx}"))?;
    if s.is_empty() {
        return Err(format!("argument '{key}' for {ctx} must be non-empty"));
    }
    Ok(s.to_owned())
}

fn opt_bool(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    ctx: &str,
) -> Result<Option<bool>, String> {
    match obj.get(key) {
        None => Ok(None),
        Some(v) => v
            .as_bool()
            .map(Some)
            .ok_or_else(|| format!("argument '{key}' for {ctx} must be a boolean")),
    }
}

fn req_f64(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    ctx: &str,
) -> Result<f64, String> {
    let v = obj
        .get(key)
        .and_then(Value::as_f64)
        .ok_or_else(|| format!("missing or invalid number argument '{key}' for {ctx}"))?;
    if !v.is_finite() {
        return Err(format!("argument '{key}' for {ctx} must be finite"));
    }
    Ok(v)
}

fn opt_u64_range(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    min: u64,
    max: u64,
    ctx: &str,
) -> Result<Option<u64>, String> {
    match obj.get(key) {
        None => Ok(None),
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| format!("argument '{key}' for {ctx} must be an integer"))?;
            if !(min..=max).contains(&n) {
                return Err(format!(
                    "argument '{key}' for {ctx} must be between {min} and {max}"
                ));
            }
            Ok(Some(n))
        }
    }
}

fn opt_i32_range(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    min: i32,
    max: i32,
    ctx: &str,
) -> Result<Option<i32>, String> {
    match obj.get(key) {
        None => Ok(None),
        Some(v) => {
            let n = v
                .as_i64()
                .ok_or_else(|| format!("argument '{key}' for {ctx} must be an integer"))?;
            let n = i32::try_from(n)
                .map_err(|_| format!("argument '{key}' for {ctx} out of range"))?;
            if !(min..=max).contains(&n) {
                return Err(format!(
                    "argument '{key}' for {ctx} must be between {min} and {max}"
                ));
            }
            Ok(Some(n))
        }
    }
}

fn parse_button(obj: &serde_json::Map<String, Value>, ctx: &str) -> Result<ClickButton, String> {
    match opt_string(obj, "button", ctx)?.as_deref() {
        None | Some("left") => Ok(ClickButton::Left),
        Some("right") => Ok(ClickButton::Right),
        Some("middle") => Ok(ClickButton::Middle),
        Some(other) => Err(format!(
            "invalid button '{other}' for {ctx} (expected 'left', 'right', or 'middle')"
        )),
    }
}

fn parse_region_obj(val: &Value, ctx: &str) -> Result<(f64, f64, f64, f64), String> {
    let obj = require_obj(val, ctx)?;
    reject_unknown_keys(obj, &["x", "y", "width", "height"], ctx)?;
    let x = req_f64(obj, "x", ctx)?;
    let y = req_f64(obj, "y", ctx)?;
    let width = req_f64(obj, "width", ctx)?;
    let height = req_f64(obj, "height", ctx)?;
    if width <= 0.0 || height <= 0.0 {
        return Err(format!("{ctx} width and height must be > 0"));
    }
    Ok((x, y, width, height))
}

pub fn parse_see_args(args: &Value) -> Result<SeeArgs, String> {
    let obj = require_obj(args, "see")?;
    reject_unknown_keys(obj, &["region"], "see")?;
    let region = match obj.get("region") {
        None => None,
        Some(v) => Some(parse_region_obj(v, "see.region")?),
    };
    Ok(SeeArgs { region })
}

pub fn parse_see_region(args: &Value) -> Result<Option<(f64, f64, f64, f64)>, String> {
    Ok(parse_see_args(args)?.region)
}

pub fn parse_observe_args(args: &Value) -> Result<ObserveArgs, String> {
    let obj = require_obj(args, "observe")?;
    reject_unknown_keys(obj, &["app", "query", "full", "max_elements"], "observe")?;
    let app = opt_string(obj, "app", "observe")?;
    let query = opt_string(obj, "query", "observe")?;
    let full = opt_bool(obj, "full", "observe")?.unwrap_or(false);
    let max_elements = opt_u64_range(
        obj,
        "max_elements",
        1,
        MAX_UI_SNAPSHOT_ELEMENTS as u64,
        "observe",
    )?
    .unwrap_or(0) as usize;
    Ok(ObserveArgs {
        app,
        query,
        full,
        max_elements,
    })
}

fn parse_step_op(
    obj: &serde_json::Map<String, Value>,
    allow_a11y: bool,
    ctx: &str,
) -> Result<StepOp, String> {
    let op = req_non_empty_string(obj, "op", ctx)?;
    let Some(shape) = step_op_shape(&op, allow_a11y) else {
        return Err(format!(
            "unsupported step op '{op}' for {ctx} (expected one of: {})",
            step_op_shapes_summary(allow_a11y)
        ));
    };
    parse_step_op_inner(obj, &op, allow_a11y, ctx).map_err(|e| with_shape_hint(e, Some(shape)))
}

fn parse_step_op_inner(
    obj: &serde_json::Map<String, Value>,
    op: &str,
    allow_a11y: bool,
    ctx: &str,
) -> Result<StepOp, String> {
    match op {
        "click" => Ok(StepOp::Click {
            x: req_f64(obj, "x", ctx)?,
            y: req_f64(obj, "y", ctx)?,
            button: parse_button(obj, ctx)?,
            count: opt_u64_range(obj, "count", 1, 3, ctx)?.unwrap_or(1) as u8,
        }),
        "move" => Ok(StepOp::Move {
            x: req_f64(obj, "x", ctx)?,
            y: req_f64(obj, "y", ctx)?,
        }),
        "drag" => Ok(StepOp::Drag {
            x: req_f64(obj, "x", ctx)?,
            y: req_f64(obj, "y", ctx)?,
            x2: req_f64(obj, "x2", ctx)?,
            y2: req_f64(obj, "y2", ctx)?,
        }),
        "scroll" => Ok(StepOp::Scroll {
            x: req_f64(obj, "x", ctx)?,
            y: req_f64(obj, "y", ctx)?,
            dx: opt_i32_range(obj, "dx", -MAX_SCROLL_TICKS, MAX_SCROLL_TICKS, ctx)?.unwrap_or(0),
            dy: opt_i32_range(obj, "dy", -MAX_SCROLL_TICKS, MAX_SCROLL_TICKS, ctx)?.unwrap_or(0),
        }),
        "type" => Ok(StepOp::Type {
            text: req_non_empty_string(obj, "text", ctx)?,
        }),
        "key" => Ok(StepOp::Key {
            combo: req_non_empty_string(obj, "combo", ctx)?,
        }),
        "wait" => Ok(StepOp::Wait {
            ms: opt_u64_range(obj, "ms", 0, MAX_WAIT_MS, ctx)?
                .ok_or_else(|| format!("missing integer argument 'ms' for {ctx}"))?,
        }),
        "press" | "toggle" | "select" | "focus" | "set" if allow_a11y => {
            let target = SemanticTarget {
                ref_id: opt_string(obj, "ref", ctx)?,
                role: opt_string(obj, "role", ctx)?,
                name: opt_string(obj, "name", ctx)?,
            };
            if target.ref_id.as_deref().is_some_and(str::is_empty) {
                return Err(format!("argument 'ref' for {ctx} must be non-empty"));
            }
            if target.ref_id.is_none()
                && target
                    .name
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
            {
                return Err(format!(
                    "semantic step '{op}' requires either 'ref' or non-empty 'name'"
                ));
            }
            let (kind, text) = match op {
                "press" => (UiActionKind::Press, None),
                "toggle" => (UiActionKind::Toggle, None),
                "select" => (UiActionKind::Select, None),
                "focus" => (UiActionKind::Focus, None),
                "set" => {
                    let t = req_non_empty_string(obj, "text", ctx)?;
                    if t.len() > MAX_UI_ACT_TEXT_BYTES {
                        return Err(format!(
                            "argument 'text' exceeds {MAX_UI_ACT_TEXT_BYTES} bytes"
                        ));
                    }
                    (UiActionKind::SetText, Some(t))
                }
                _ => unreachable!(),
            };
            Ok(StepOp::Semantic { kind, target, text })
        }
        _ => unreachable!(),
    }
}

fn step_allowed_keys(allow_a11y: bool, include_plan: bool) -> Vec<&'static str> {
    let mut keys = vec![
        "op", "x", "y", "x2", "y2", "button", "count", "dx", "dy", "text", "combo", "ms",
    ];
    if allow_a11y {
        keys.extend(["ref", "role", "name"]);
    }
    if include_plan {
        keys.push("expect");
        if allow_a11y {
            keys.push("from");
        }
    }
    keys
}

pub fn parse_act_args(args: &Value, allow_a11y: bool) -> Result<ActArgs, String> {
    let obj = require_obj(args, "act")?;
    reject_unknown_keys(obj, &["steps", "see"], "act")?;
    let see = opt_bool(obj, "see", "act")?;
    let arr = obj
        .get("steps")
        .and_then(Value::as_array)
        .ok_or_else(|| "act requires a non-empty 'steps' array".to_owned())?;
    if arr.is_empty() || arr.len() > MAX_ACT_STEPS {
        return Err(format!(
            "act 'steps' length must be between 1 and {MAX_ACT_STEPS}"
        ));
    }
    let allowed = step_allowed_keys(allow_a11y, false);
    let mut steps = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let ctx = format!("act.steps[{i}]");
        let step_obj = require_obj(item, &ctx)?;
        let op_shape = step_obj
            .get("op")
            .and_then(Value::as_str)
            .and_then(|op| step_op_shape(op, allow_a11y));
        reject_unknown_keys(step_obj, &allowed, &ctx).map_err(|e| with_shape_hint(e, op_shape))?;
        steps.push(parse_step_op(step_obj, allow_a11y, &ctx)?);
    }
    Ok(ActArgs { steps, see })
}

fn parse_plan_expect(val: &Value, allow_a11y: bool, ctx: &str) -> Result<PlanExpect, String> {
    let obj = require_obj(val, ctx)?;
    let allowed: &[&str] = if allow_a11y {
        &[
            "changed", "region", "min_pct", "role", "name", "value", "checked", "selected", "window",
        ]
    } else {
        &["changed", "region", "min_pct"]
    };
    reject_unknown_keys(obj, allowed, ctx)?;
    let changed = opt_bool(obj, "changed", ctx)?;
    let region = match obj.get("region") {
        None => None,
        Some(v) => Some(parse_region_obj(v, &format!("{ctx}.region"))?),
    };
    let min_pct = match obj.get("min_pct") {
        None => None,
        Some(v) => {
            let n = v
                .as_f64()
                .ok_or_else(|| format!("argument 'min_pct' for {ctx} must be a number"))?;
            if !n.is_finite() || !(0.0..=100.0).contains(&n) {
                return Err(format!(
                    "argument 'min_pct' for {ctx} must be between 0 and 100"
                ));
            }
            Some(n)
        }
    };
    let (role, name, value, checked, selected, window) = if allow_a11y {
        (
            opt_string(obj, "role", ctx)?,
            opt_string(obj, "name", ctx)?,
            opt_string(obj, "value", ctx)?,
            opt_bool(obj, "checked", ctx)?,
            opt_bool(obj, "selected", ctx)?,
            opt_string(obj, "window", ctx)?,
        )
    } else {
        (None, None, None, None, None, None)
    };
    Ok(PlanExpect {
        changed,
        region,
        min_pct,
        role,
        name,
        value,
        checked,
        selected,
        window,
    })
}

pub fn parse_plan_args(args: &Value, allow_a11y: bool) -> Result<PlanArgs, String> {
    let obj = require_obj(args, "plan")?;
    let top_allowed: &[&str] = if allow_a11y {
        &["app", "window", "steps", "see"]
    } else {
        &["steps", "see"]
    };
    reject_unknown_keys(obj, top_allowed, "plan")?;
    let app = if allow_a11y {
        opt_string(obj, "app", "plan")?
    } else {
        None
    };
    let window = if allow_a11y {
        opt_string(obj, "window", "plan")?
    } else {
        None
    };
    let see = opt_bool(obj, "see", "plan")?;
    let arr = obj
        .get("steps")
        .and_then(Value::as_array)
        .ok_or_else(|| "plan requires a non-empty 'steps' array".to_owned())?;
    if arr.is_empty() || arr.len() > MAX_PLAN_STEPS {
        return Err(format!(
            "plan 'steps' length must be between 1 and {MAX_PLAN_STEPS}"
        ));
    }

    let allowed = step_allowed_keys(allow_a11y, true);
    let mut steps = Vec::with_capacity(arr.len());
    let mut assigned_targets: HashSet<String> = HashSet::new();
    let mut any_check = false;

    for (i, item) in arr.iter().enumerate() {
        let ctx = format!("plan.steps[{i}]");
        let step_obj = require_obj(item, &ctx)?;
        let op_shape = step_obj
            .get("op")
            .and_then(Value::as_str)
            .and_then(|op| step_op_shape(op, allow_a11y));
        reject_unknown_keys(step_obj, &allowed, &ctx).map_err(|e| with_shape_hint(e, op_shape))?;
        let op = parse_step_op(step_obj, allow_a11y, &ctx)?;
        let from = if allow_a11y {
            opt_string(step_obj, "from", &ctx).map_err(|e| with_shape_hint(e, op_shape))?
        } else {
            None
        };
        if from.is_some()
            && !matches!(
                op,
                StepOp::Semantic {
                    kind: UiActionKind::SetText | UiActionKind::SetValue,
                    ..
                }
            )
        {
            return Err(with_shape_hint(
                format!("'from' precondition is only valid on 'set' steps ({ctx})"),
                op_shape,
            ));
        }
        let expect = match step_obj.get("expect") {
            None => None,
            Some(v) => {
                let exp = parse_plan_expect(v, allow_a11y, &format!("{ctx}.expect"))?;
                if !exp.has_pixel_check() && !exp.has_semantic_check() {
                    return Err(format!("{ctx}.expect must include at least one check"));
                }
                Some(exp)
            }
        };
        if from.is_some()
            || expect
                .as_ref()
                .is_some_and(|e| e.has_pixel_check() || e.has_semantic_check())
        {
            any_check = true;
        }
        if op.is_assignment()
            && let Some((_, target, _)) = op.semantic_parts()
        {
            let key = target.key();
            if !assigned_targets.insert(key.clone()) {
                return Err(format!(
                    "duplicate assignment to target '{key}' in plan ({ctx})"
                ));
            }
        }
        steps.push(PlanStep { op, from, expect });
    }

    if !any_check {
        return Err(
            "plan requires at least one 'expect' or 'from' check; use act for unchecked batches"
                .to_owned(),
        );
    }

    Ok(PlanArgs {
        app,
        window,
        steps,
        see,
    })
}

pub fn parse_timeline_args(args: &Value) -> Result<TimelineArgs, String> {
    let obj = require_obj(args, "timeline")?;
    reject_unknown_keys(obj, &["events", "see"], "timeline")?;
    let see = opt_bool(obj, "see", "timeline")?.unwrap_or(false);
    let arr = obj
        .get("events")
        .and_then(Value::as_array)
        .ok_or_else(|| "timeline requires a non-empty 'events' array".to_owned())?;
    if arr.is_empty() || arr.len() > MAX_TIMELINE_EVENTS {
        return Err(format!(
            "timeline 'events' length must be between 1 and {MAX_TIMELINE_EVENTS}"
        ));
    }

    let allowed = ["at_ms", "op", "combo", "x", "y", "button", "hold_ms"];
    let mut events = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let ctx = format!("timeline.events[{i}]");
        let ev_obj = require_obj(item, &ctx)?;
        let op_shape = ev_obj
            .get("op")
            .and_then(Value::as_str)
            .and_then(timeline_op_shape);
        reject_unknown_keys(ev_obj, &allowed, &ctx).map_err(|e| with_shape_hint(e, op_shape))?;
        let at_ms = opt_u64_range(ev_obj, "at_ms", 0, MAX_TIMELINE_DURATION_MS, &ctx)
            .map_err(|e| with_shape_hint(e, op_shape))?
            .ok_or_else(|| {
                with_shape_hint(format!("missing integer argument 'at_ms' for {ctx}"), op_shape)
            })?;
        let op = req_non_empty_string(ev_obj, "op", &ctx)?;
        let Some(shape) = op_shape else {
            return Err(format!(
                "unsupported timeline op '{op}' for {ctx} (expected one of: {})",
                timeline_op_shapes_summary()
            ));
        };
        let parsed_op = parse_timeline_op_inner(ev_obj, &op, &ctx)
            .map_err(|e| with_shape_hint(e, Some(shape)))?;
        events.push(RawTimelineEvent {
            at_ms,
            op: parsed_op,
        });
    }
    Ok(TimelineArgs { events, see })
}

fn parse_timeline_op_inner(
    ev_obj: &serde_json::Map<String, Value>,
    op: &str,
    ctx: &str,
) -> Result<RawTimelineOp, String> {
    match op {
        "key_down" => Ok(RawTimelineOp::KeyDown {
            combo: req_non_empty_string(ev_obj, "combo", ctx)?,
        }),
        "key_up" => Ok(RawTimelineOp::KeyUp {
            combo: req_non_empty_string(ev_obj, "combo", ctx)?,
        }),
        "key_tap" => Ok(RawTimelineOp::KeyTap {
            combo: req_non_empty_string(ev_obj, "combo", ctx)?,
            hold_ms: opt_u64_range(ev_obj, "hold_ms", 1, MAX_TIMELINE_HOLD_MS, ctx)?
                .unwrap_or(DEFAULT_TIMELINE_HOLD_MS),
        }),
        "pointer_move" => Ok(RawTimelineOp::PointerMove {
            x: req_f64(ev_obj, "x", ctx)?,
            y: req_f64(ev_obj, "y", ctx)?,
        }),
        "pointer_down" => Ok(RawTimelineOp::PointerDown {
            x: req_f64(ev_obj, "x", ctx)?,
            y: req_f64(ev_obj, "y", ctx)?,
            button: parse_button(ev_obj, ctx)?,
        }),
        "pointer_up" => Ok(RawTimelineOp::PointerUp {
            x: req_f64(ev_obj, "x", ctx)?,
            y: req_f64(ev_obj, "y", ctx)?,
            button: parse_button(ev_obj, ctx)?,
        }),
        "pointer_tap" => Ok(RawTimelineOp::PointerTap {
            x: req_f64(ev_obj, "x", ctx)?,
            y: req_f64(ev_obj, "y", ctx)?,
            button: parse_button(ev_obj, ctx)?,
            hold_ms: opt_u64_range(ev_obj, "hold_ms", 1, MAX_TIMELINE_HOLD_MS, ctx)?
                .unwrap_or(DEFAULT_TIMELINE_HOLD_MS),
        }),
        _ => unreachable!(),
    }
}
