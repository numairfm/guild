<p align="center">
  <img src="assets/guild-banner.png" alt="guild" width="100%" />
</p>

# guild

Wayland-first desktop control primitives for computer-use agents. Zero LLM dependencies.

`guild` ships two pieces from a single tool catalog:
- **`guild-hands`**: pure Rust library (`WaylandPortalBackend`, `ScreenReader`, `execute_act_json`, `execute_plan_json`, `execute_timeline_json`, `execute_see`, `tool_definitions_for`).
- **`guild-mcp`**: thin stdio MCP server wrapping `guild-hands` for Claude Code, Cursor, Codex, Antigravity, Pi, or any MCP client that supports image tool results.

## Use as an MCP server

```bash
guild-mcp --setup
```

`--setup` installs `~/.local/share/applications/dev.guild.mcp.desktop` (`NoDisplay=true`) so `xdg-desktop-portal` accepts the app ID on KDE Wayland, refreshes the desktop database, and prints the JSON config snippet:

```json
{
  "mcpServers": {
    "guild": {
      "command": "/home/you/.local/bin/guild-mcp",
      "args": ["--app-id", "dev.guild.mcp"]
    }
  }
}
```

The first call opens the compositor permission dialog once and stores the restore token under `$XDG_STATE_HOME/guild/restore-token`.

## Tools

`tool_definitions_for(a11y_enabled)` exposes 4 pixel-first verbs when `a11y_enabled` is `false`, or all 5 verbs when `true`:

- **`see`**: read-only full-screen JPEG screenshot, or a stateless close-up when `region: { x, y, width, height }` is passed (full-screen coordinates).
- **`act`**: run 1 to 16 typed steps (`click`, `move`, `drag`, `scroll`, `type`, `key`, `wait`, plus `press`/`toggle`/`select`/`focus`/`set` when `a11y` is enabled). Captures once at the end when `see` is `true` (default `true` for pixel steps).
- **`plan`**: run 1 to 8 checked steps with `expect` (pixel `changed`/`region`/`min_pct` or semantic `role`/`name`/`value`/`checked`/`selected`/`window`) and optional `from`. Stops on first mismatch with `may_have_run` and never auto-replays. Pixel checks prove visible change, not semantic meaning.
- **`timeline`**: play clock-scheduled key and pointer events (`at_ms`, up to 60 s / 2,000 events) with up-front validation and cancel-safe release of all held keys/buttons. Optional final `see: true`.
- **`observe`** (when `a11y_enabled` is `true`): read-only accessibility outline with values, states, persistent refs, and `windows[]`. Repeat reads on the same window and query return diffs unless `full: true` or most elements changed.

When a semantic step fails with a stale ref, `guild-mcp` returns `status: "failed"` alongside `a11y_status: "stale_ref"`.

## Embed in a Rust app

```rust
use guild_hands::{
    HandsConfig, HandsSessionState, WaylandPortalBackend, execute_act_json, execute_see,
    tool_definitions_for,
};
use tokio_util::sync::CancellationToken;

let tools_json = tool_definitions_for(false); // 4 pixel-first verbs
let backend = WaylandPortalBackend::connect("dev.myapp.app", token_path).await?;
let reader = backend.screen_reader(); // cloneable read-only frame capture on the same portal session
let mut state = HandsSessionState::default();
let cancel = CancellationToken::new();

let shot = execute_see(&cancel, &backend, &mut state, &serde_json::json!({}), &HandsConfig::default()).await;
let res = execute_act_json(&cancel, Some(&backend), None, None, &mut state, &args, &HandsConfig::default(), false).await;
```

## Safety

- Single-owner EIS actor tracks held keys and buttons and releases them on cancel, error, disconnect, or shutdown (even if a caller future is dropped).
- `ManualMouseMove` aborts immediately when the user physically moves the pointer (`12px` default tolerance), including during `wait` steps and keyboard-only `timeline` playback.
- Scroll ticks are strictly validated to `+/-50`.
- `see({ region })` is stateless: pointer coordinates always remain in full-screen coordinates.
- `is_read_only_gui_tool("see")` is kept strictly separate from `is_a11y_tool("observe")`. `is_untrusted_content_tool` marks `"see"` and `"observe"` as untrusted; hosts that expose `act`/`plan`/`timeline` to sensitive roles must also taint on responses containing `image_base64` or `a11y_diff`.
- Global abort shortcuts and multi-worker locking stay strictly in the host app.

## Local side-by-side development

In a consuming Rust repo, add a temporary `.cargo/config.toml`:

```toml
[patch."https://github.com/numairfm/guild"]
guild-hands = { path = "../guild/crates/guild-hands" }
```

## License

MIT
