mod exec;
mod parse;
mod schema;
#[cfg(test)]
mod tests;

pub use exec::{
    call_tool, execute_act_json, execute_parsed_act_json, execute_parsed_plan_json,
    execute_plan_json, execute_see, execute_timeline_json,
};
pub use parse::{
    ActArgs, DEFAULT_TIMELINE_HOLD_MS, MAX_ACT_STEPS, MAX_PLAN_STEPS, MAX_TIMELINE_DURATION_MS,
    MAX_TIMELINE_EVENTS, MAX_TIMELINE_HOLD_MS, MAX_WAIT_MS, ObserveArgs, PlanArgs, PlanExpect,
    PlanStep, RawTimelineEvent, RawTimelineOp, SeeArgs, SemanticTarget, StepOp, TimelineArgs,
    parse_act_args, parse_observe_args, parse_plan_args, parse_see_args, parse_see_region,
    parse_timeline_args,
};
pub use schema::{tool_definitions, tool_definitions_for};

/// Returns `true` for the pure accessibility-read tool (`observe`).
pub fn is_a11y_tool(name: &str) -> bool {
    name == "observe"
}

/// Returns `true` for the pure pixel-capture read-only tool (`see`).
///
/// Intentionally excludes `observe` so host routers keep accessibility reads
/// separate from pixel capture pipelines.
pub fn is_read_only_gui_tool(name: &str) -> bool {
    name == "see"
}

/// Returns `true` for read-only tools whose output is always untrusted screen
/// or UI content (`see`, `observe`).
///
/// Hosts that enforce prompt-taint guardrails and expose mutating tools
/// (`act`, `plan`, `timeline`) to sensitive roles must also taint when those
/// responses contain `image_base64` or `a11y_diff`.
pub fn is_untrusted_content_tool(name: &str) -> bool {
    matches!(name, "see" | "observe")
}
