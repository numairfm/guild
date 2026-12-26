<p align="center">
  <img src="assets/guild-banner.png" alt="guild" width="100%" />
</p>

# guild

Wayland-first desktop control primitives for computer-use agents. Zero LLM dependencies.

`guild` ships two pieces from a single tool catalog:
- **`guild-hands`**: pure Rust library (`WaylandPortalBackend`, `ScreenReader`, `execute_gui_action`, `tool_definitions`, `call_tool`).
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

## Embed in a Rust app

```toml
[dependencies]
guild-hands = { git = "https://github.com/numairfm/guild", tag = "v0.11.0" }
```

```rust
use guild_hands::{call_tool, tool_definitions, HandsConfig, HandsSessionState, WaylandPortalBackend};
use tokio_util::sync::CancellationToken;

let tools_json = tool_definitions(); // pass straight to your LLM
let backend = WaylandPortalBackend::connect("dev.myapp.app", token_path).await?;
let reader = backend.screen_reader(); // cloneable read-only frame capture on the same portal session
let mut state = HandsSessionState::default();
let cancel = CancellationToken::new();

let outcome = call_tool(&cancel, &backend, &mut state, name, &args, &HandsConfig::default()).await;
```

## Tools

- **Visual & input (8):** `screenshot`, `crop`, `click`, `move`, `drag`, `scroll`, `type`, `key`.
- **Optional accessibility (2, experimental on Linux):** `ui_snapshot`, `ui_act`.

Action tools wait for UI animations to settle (`stable_anchor`) and return the fresh JPEG frame alongside `frame_id`, `changed`, `changed_pct`, `screen_width`, `screen_height`, and `elapsed_ms`. Pass `screenshot: false` on mutating calls to skip capture during predictable batches.

`ScreenReader` shares the same single portal session with `WaylandPortalBackend` so read-only `screenshot` and `crop` calls never touch pointer/keyboard state or block behind input calls. `is_read_only_gui_tool` exposes the canonical split for host apps.

## Safety

- Cancel-safe input release (held mouse buttons and keys are released cleanly on abort, including mid-type and mid-sleep).
- `ManualMouseMove` aborts immediately when the user physically moves the pointer (`12px` default tolerance).
- Scroll ticks are clamped to `+/-50`.
- `crop` is stateless: pointer coordinates always remain in full-screen coordinates.
- Global abort shortcuts and multi-worker locking stay strictly in the host app.

## Local side-by-side development

In a consuming Rust repo, add a temporary `.cargo/config.toml`:

```toml
[patch."https://github.com/numairfm/guild"]
guild-hands = { path = "../guild/crates/guild-hands" }
```

## License

MIT
