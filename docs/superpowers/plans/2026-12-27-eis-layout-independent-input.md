# EIS Layout-Independent Input Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace `guild-hands`'s legacy D-Bus `Notify*` input injection and hardcoded US `decompose_ascii_shift` table with `RemoteDesktop::connect_to_eis` (`reis`) + live compositor XKB keymap resolution (`xkbcommon`) so typing and key combos work accurately across non-US keyboard layouts with zero stuck-Shift bugs.

**Architecture:** `WaylandPortalBackend::connect` calls `ashpd`'s `RemoteDesktop::connect_to_eis(&session, Default::default())` after `Start` and hands the `OwnedFd` to a dedicated Linux-only `eis_input.rs` module built on pure-Rust `reis = "0.7.1"` (`tokio` feature) and `xkbcommon = "0.9.0"`. A pure `KeymapLookup` struct reverse-indexes the compositor's live XKB keymap into `keysym -> KeyChord { evdev_keycode, mods }`, and all four input primitives (absolute pointer motion, pointer button, discrete scroll, keyboard keycode) flow over the single EIS Unix socket because KDE 6.8.4 disables D-Bus `Notify*` once `ConnectToEIS` is called.

**Tech Stack:** Rust (Edition 2024), `ashpd = "0.14.3"` (already present), `reis = { version = "0.7.1", features = ["tokio"] }` (MIT, pure Rust), `xkbcommon = "0.9.0"` (MIT, wraps system `libxkbcommon`), `tokio`, `tokio-util`.

**Spec:** Grounded directly in the live KDE 6.8.4 spikes performed 2026-12-27 (not a separate prose spec):
- `xdg-desktop-portal-kde-6.8.4` implements `org.freedesktop.portal.RemoteDesktop` v2 with `ConnectToEIS`.
- `ConnectToEIS` works over the existing `restore-token` session with zero extra permission prompts.
- Once `ConnectToEIS` is called, KDE rejects D-Bus `NotifyPointer*` with `org.freedesktop.DBus.Error.Failed: Session is not allowed to call NotifyPointer methods`.
- Bare shifted keysyms sent via legacy `NotifyKeyboardKeysym` (`Z`, `@`, `!`, `"`, `+`, `~`, `?`) leak `Shift_L` on KDE 6.8.4 and turn subsequent lowercase keys uppercase.
- Characters absent from the active XKB keymap (`äöüß€` on `us`) are silently dropped by both D-Bus and `libei`; arbitrary Unicode fallback (clipboard paste) is explicitly out of scope for this plan.

## Global Constraints

- Linux-only dependencies (`reis`, `xkbcommon`) must live under `[target.'cfg(target_os = "linux")'.dependencies]` in `crates/guild-hands/Cargo.toml` so future macOS/Windows backends stay clean.
- Preserve every existing cancel-safety guarantee: held mouse buttons, held modifiers, and base keys are always released on cancellation or error, including error chaining when both tap and release fail.
- Preserve `ScreenReader`, PipeWire capture, `hands.rs`, `tools.rs`, `diff.rs`, `coords.rs`, and `guild-mcp` untouched.
- Keep `ManualMouseMove` safety (`mark_injected()` before every injected pointer event) identical.
- No hardcoded US shift-pair tables (`decompose_ascii_shift`) or hardcoded `Shift + '='` `"plus"` mapping may remain in production code.
- Maintain `parse_key_combo` shortcut semantics: uppercase letters in key combos (`ctrl+S`) still emit `Shift_L` + lowercase base keysym (`'s'`), while `"plus"` and punctuation map directly via `XK_plus` (`0x002b`) / `char_to_keysym`.
- Live desktop verification must always leave all modifiers (`Shift_L`, `AltGr`, etc.) released on exit and restore any temporary test window cleanly.

## Review Focus

1. **Multi-layout `KeymapLookup` accuracy (`@`, `"`, `+`, `y`, `z`, `~`, `?`):** On `de`, `'@'` must resolve to `AltGr + KEY_Q` (`ISO_Level3_Shift`), `'+'` to unshifted `KEY_RIGHTBRACE`, and `'y'`/`'z'` must match QWERTZ; on `fr` (AZERTY), `'@'` must resolve to `AltGr + KEY_0` and `'a'` to `KEY_Q`; on `us`, `'@'` must resolve to `Shift + KEY_2`. Pinned by Task 1 tests.
2. **Stuck-modifier / cancel-safety on `send_eis_chord`:** If cancellation or a send error occurs while holding `Shift_L`, `ISO_Level3_Shift` (`AltGr`), or the base keycode, every pressed modifier and base key must be released in reverse order and both errors surfaced if release also fails. Pinned by Task 1 tests.
3. **Mid-session live keymap rotation:** When the compositor emits a new EIS `Keyboard::Keymap` event (user switches layout while `guild-mcp` is running), `EisInput` must replace the active `KeymapLookup` immediately without restart. Pinned by Task 2 tests.
4. **Dead keys (`~`, `` ` ``, `^` on `de`/`fr`):** Reverse lookup must prefer non-dead keysyms when available, and flag/log dead keys cleanly so they do not silently corrupt the next typed character. Pinned by Task 1 tests.
5. **Unmappable characters & `Notify*` removal:** Characters not present on the active layout (`€`, `日本語`, emoji on plain `us`) must return `None` from `KeymapLookup::lookup_keysym`, log at debug/warn level, and not panic or emit stale modifiers. And D-Bus `Notify*` methods must not be called anywhere after `ConnectToEIS`. Pinned by Tasks 1 & 3 tests + Task 4 live probe.

---

### Task 1: Pure XKB Reverse Lookup (`KeymapLookup`) & Chord Sender

**Files:**
- Modify: `crates/guild-hands/Cargo.toml`
- Create: `crates/guild-hands/src/keymap.rs`
- Modify: `crates/guild-hands/src/lib.rs` (only `#[cfg(target_os = "linux")] mod keymap;`)

**Interfaces:**
- Consumes: `xkbcommon::xkb::{Context, Keymap, Keycode, LayoutIndex}` and `tokio_util::sync::CancellationToken`.
- Produces:
  - `pub(crate) const EVDEV_KEY_OFFSET: u32 = 8;` (XKB keycode = evdev keycode + 8)
  - `#[derive(Debug, Clone, PartialEq, Eq)] pub(crate) struct KeyChord { pub evdev_keycode: u32, pub mods: Vec<u32>, pub is_dead: bool }`
  - `pub(crate) struct KeymapLookup`
    - `pub fn from_keymap(keymap: &Keymap, layout: LayoutIndex) -> Self`
    - `pub fn from_rmlvo(layout: &str, variant: &str) -> Result<Self, String>` (used directly by unit tests across `us`, `de`, `fr`, `gb`, `dvorak`)
    - `pub fn lookup_keysym(&self, keysym: u32) -> Option<&KeyChord>`
    - `pub fn lookup_char(&self, ch: char) -> Option<&KeyChord>`
    - `pub fn shift_keycode(&self) -> u32` (resolved from `XK_Shift_L` / `0xffe1` in active keymap, defaulting to evdev `42`)
    - `pub fn level3_shift_keycode(&self) -> Option<u32>` (resolved from `XK_ISO_Level3_Shift` / `0xfe03` in active keymap)
  - `pub(crate) fn char_to_keysym(ch: char) -> Option<u32>` (moved/shared cleanly with `wayland.rs`)
  - `pub(crate) async fn send_key_chord<F, Fut>(cancel: &CancellationToken, chord: &KeyChord, hold: Duration, gap: Duration, send: F) -> Result<(), GuiBackendError>`

- [ ] **Step 1: Add Linux-only deps to `crates/guild-hands/Cargo.toml`**
  - Add `reis = { version = "0.7.1", features = ["tokio"] }` and `xkbcommon = "0.9.0"` under `[target.'cfg(target_os = "linux")'.dependencies]`.
  - Run `cargo check --manifest-path /home/numair/repos/guild/Cargo.toml -p guild-hands` to confirm lockfile resolves cleanly.

- [ ] **Step 2: Write failing unit tests in `crates/guild-hands/src/keymap.rs`**
  - `us_layout_resolves_ascii_and_shifted_symbols`: verifies `'@'` -> `evdev 3` (`KEY_2`) with `[shift_kc]`, `'a'` -> `evdev 30` (`KEY_A`) with `[]`, `'A'` -> `evdev 30` with `[shift_kc]`, `'+'` -> `evdev 13` (`KEY_EQUAL`) with `[shift_kc]`, `'€'` -> `None`.
  - `de_layout_resolves_altgr_at_unshifted_plus_and_qwertz`: verifies `'@'` -> `evdev 16` (`KEY_Q`) with `[altgr_kc]`, `'+'` -> `evdev 27` (`KEY_RIGHTBRACE`) with `[]`, `'y'` -> `evdev 44` (`KEY_Z`), `'z'` -> `evdev 21` (`KEY_Y`), `'"'` -> `evdev 3` (`KEY_2`) with `[shift_kc]`, `'ä'`/`'ö'`/`'ü'`/`'ß'`/`'€'` -> `Some(...)`.
  - `fr_azerty_layout_resolves_altgr_at_and_swapped_a`: verifies `'a'` -> `evdev 16` (`KEY_Q`), `'@'` -> `evdev 11` (`KEY_0`) with `[altgr_kc]`.
  - `gb_and_dvorak_layouts_resolve_expected_positions`: verifies `gb` `'"'` vs `'@'` (`Shift + 2` is `'"'`, `Shift + '\''` is `'@'`), and `dvorak` `'a'`/`'s'`.
  - `send_key_chord_releases_mods_and_base_on_cancel_and_error`: verifies press order (`mods` -> `base`), release order (`base` -> `mods.rev()`), error chaining when both base and modifier release fail, and zero leaked modifiers.

- [ ] **Step 3: Run tests to verify failure**
  - Run: `cargo test --manifest-path /home/numair/repos/guild/Cargo.toml -p guild-hands --lib keymap::tests`
  - Expected: FAIL (`keymap` not yet implemented).

- [ ] **Step 4: Implement `KeymapLookup` and `send_key_chord` in `crates/guild-hands/src/keymap.rs`**
  - Iterate `keymap.min_keycode()..=keymap.max_keycode()`, active `layout`, and levels `0..num_levels`.
  - Prefer entries with fewer modifiers (unshifted < `Shift` < `AltGr` < `Shift+AltGr`).
  - Resolve modifier masks to actual keycodes via the keymap (`Shift` -> `shift_keycode()`, `Mod5`/level3 -> `level3_shift_keycode()`).
  - Never insert entries that require unsupported/exotic modifiers; ignore `XK_VoidSymbol`.
  - Track `is_dead` using `xkbcommon`'s dead-keysym range / `keysym_to_utf32` check (`0xfe50..=0xfe6f`).

- [ ] **Step 5: Run tests to verify pass**
  - Run: `cargo test --manifest-path /home/numair/repos/guild/Cargo.toml -p guild-hands --lib keymap::tests`
  - Expected: PASS across all 5 layouts + cancel-safety tests.

- [ ] **Step 6: Commit**
  - `git add crates/guild-hands/Cargo.toml crates/guild-hands/src/lib.rs crates/guild-hands/src/keymap.rs Cargo.lock`
  - `git commit -m "feat(guild-hands): add xkbcommon reverse keymap lookup and chord sender"`

---

### Task 2: `EisInput` Client (`reis` + Live Keymap Updates)

**Files:**
- Create: `crates/guild-hands/src/eis_input.rs`
- Modify: `crates/guild-hands/src/lib.rs` (only `#[cfg(target_os = "linux")] mod eis_input;`)

**Interfaces:**
- Consumes: `OwnedFd` from `RemoteDesktop::connect_to_eis`, `KeymapLookup` from Task 1, `reis::ei` (`tokio` stream).
- Produces:
  - `pub(crate) struct EisInput`
    - `pub async fn connect(fd: OwnedFd) -> Result<Self, GuiBackendError>` (completes EIS handshake, binds `Seat` capabilities for `PointerAbsolute`, `Button`, `Scroll`, `Keyboard`, waits up to 3s for initial keyboard device + keymap fd, parses `KeymapLookup`)
    - `pub fn lookup_char(&self, ch: char) -> Option<KeyChord>`
    - `pub fn lookup_keysym(&self, keysym: u32) -> Option<KeyChord>`
    - `pub fn shift_keycode(&self) -> u32`
    - `pub async fn motion_absolute(&self, x: f64, y: f64) -> Result<(), GuiBackendError>`
    - `pub async fn button(&self, evdev_code: u32, pressed: bool) -> Result<(), GuiBackendError>`
    - `pub async fn scroll_discrete(&self, dx: i32, dy: i32) -> Result<(), GuiBackendError>`
    - `pub async fn key(&self, evdev_keycode: u32, pressed: bool) -> Result<(), GuiBackendError>`
    - `pub fn is_healthy(&self) -> bool`
    - `pub fn close(&self)` (aborts background EIS reader task cleanly on `Drop`)

- [ ] **Step 1: Verify `reis 0.7.1` exact event/interface API and write `eis_input.rs`**
  - Background task drains the `reis::tokio::EiConvertEventStream`, handles `SeatAdded`, `DeviceAdded`, `KeyboardKeymap` (live-updates `Arc<Mutex<KeymapLookup>>` immediately when the user switches layout mid-session), `DeviceResumed`, `DeviceRemoved`, and `Disconnected` (marks unhealthy with clear error).
  - Sender serializes all mutations behind a `tokio::sync::Mutex` so interleaved pointer/key events never corrupt EIS `frame(seq, timestamp)` ordering.
  - Every input event emits `.frame(serial, timestamp_us)` + `flush()`.
  - `EiKeymap` fd is parsed via `xkbcommon::xkb::Keymap::new_from_fd` (with `XKB_KEYMAP_FORMAT_TEXT_V1`), reading size cleanly without leaving leaked fds.

- [ ] **Step 2: Write focused unit test for live keymap replacement & unhealthy state**
  - `eis_state_replaces_keymap_on_update`: swaps `us` keymap for `de` keymap in shared state and asserts `'@'` immediately changes from `KEY_2 + Shift` to `KEY_Q + AltGr`.
  - `eis_state_reports_unhealthy_after_disconnect`.

- [ ] **Step 3: Run `cargo test` for `eis_input::tests`**
  - Run: `cargo test --manifest-path /home/numair/repos/guild/Cargo.toml -p guild-hands --lib eis_input::tests`
  - Expected: PASS.

- [ ] **Step 4: Commit**
  - `git add crates/guild-hands/src/eis_input.rs crates/guild-hands/src/lib.rs`
  - `git commit -m "feat(guild-hands): add pure-Rust reis EIS input client with live keymap updates"`

---

### Task 3: Wire `WaylandPortalBackend` to EIS & Remove US Shift Hacks

**Files:**
- Modify: `crates/guild-hands/src/wayland.rs`

**Interfaces:**
- Consumes: `EisInput` from Task 2, `KeymapLookup` / `send_key_chord` / `char_to_keysym` from Task 1.
- Produces: Identical public `WaylandPortalBackend` / `GuiBackend` / `ScreenReader` API with zero breaking changes to `hands.rs`, `tools.rs`, or `guild-mcp`.

- [ ] **Step 1: Update `WaylandPortalBackend::connect`**
  - After `Start` succeeds and `restore_token` is persisted, call `rd.connect_to_eis(&session, Default::default()).await`, then `EisInput::connect(fd).await`.
  - Store `eis: Arc<EisInput>` on `WaylandPortalBackend`.
  - Close EIS cleanly in `WaylandPortalBackend::drop`.

- [ ] **Step 2: Route all 4 input primitives through `self.eis`**
  - `move_pointer_abs`: keep `self.mark_injected()` + coordinate clamping, call `self.eis.motion_absolute(cx, cy)`.
  - `run_click_with_cancel` / `run_drag_with_cancel`: call `self.eis.button(btn_code as u32, state == KeyState::Pressed)`.
  - `send_discrete_scroll_ticks`: call `self.eis.scroll_discrete(dx, dy)` using discrete ticks (`±120` per wheel notch if EIS expects v120, verified in Task 4 live probe!).
  - `execute_type_chunk_impl`: look up `self.eis.lookup_char(ch)` and call `send_key_chord`; log unmappable characters at `debug` level and skip cleanly.
  - `parse_key_combo`: remove `decompose_ascii_shift` and the `Shift + '='` `"plus"` hack:
    - Uppercase ASCII letters `'A'..='Z'` still push `XK_SHIFT_L` and resolve lowercase base keysym (universal shortcut semantics for `ctrl+S` / `ctrl+shift+S`).
    - `"plus"` resolves directly to `0x002b` (`XK_plus`).
    - Single punctuation characters resolve directly via `char_to_keysym(ch)` (no US `Shift + base` guessing).
    - Combo execution resolves each modifier keysym and main keysym through `self.eis.lookup_keysym(...)` to evdev keycodes and sends via `self.eis.key(...)`.

- [ ] **Step 3: Delete `decompose_ascii_shift` and `send_typed_keysym`**, update unit tests in `wayland.rs`
  - Replace `decompose_ascii_shift_handles_uppercase_symbols_and_passthrough` and `parse_key_combo_decomposes_shifted_ascii_and_plus` with tests verifying:
    - `ctrl+S` -> `([0xffe3, XK_SHIFT_L], 's' as u32)`
    - `ctrl+plus` -> `([0xffe3], 0x002b)`
    - `ctrl++` -> `([0xffe3], 0x002b)`
    - `ctrl+@` -> `([0xffe3], 0x0040)` (no US `Shift + '2'`)
    - `ctrl+equal` -> `([0xffe3], 0x003d)`

- [ ] **Step 4: Run full workspace test suite & release build**
  - Run: `cargo test --manifest-path /home/numair/repos/guild/Cargo.toml && cargo build --manifest-path /home/numair/repos/guild/Cargo.toml --release`
  - Expected: 0 failures, clean release build.

- [ ] **Step 5: Commit**
  - `git add crates/guild-hands/src/wayland.rs`
  - `git commit -m "refactor(guild-hands): route Wayland input through EIS and remove US shift table"`

---

### Task 4: Live End-to-End Verification on KDE Plasma 6.8.4

**Files:**
- No repo files modified (uses scratch `PySide6` probe script + compiled `guild-mcp`).

- [ ] **Step 1: Live typing probe on US layout**
  - Focus a scratch `PySide6` `QLineEdit` window.
  - Run `type("aZ 09 !@#$%^&*()_+{}|:\"<>?~ user@example.com")` through the new `WaylandPortalBackend`.
  - Verify exact byte-for-byte match in `QLineEdit::text()`.
  - Immediately type `"abc"` afterward and confirm it arrives as `"abc"` (**zero stuck Shift**).

- [ ] **Step 2: Live pointer + click + drag + scroll check**
  - Verify `move`, `click`, `drag`, and `scroll` (confirming discrete scroll step scaling on EIS) all succeed cleanly without calling D-Bus `Notify*`.

- [ ] **Step 3: Live non-US layout probe (when user toggles `de` briefly or in nested compositor)**
  - Confirm `user@example.com`, `y`, `z`, `"`, `+`, and `Ctrl+plus` work accurately under German (`de`) layout with zero restart of `guild-mcp`.

- [ ] **Step 4: Install updated release binary & report results**
  - Copy release `guild-mcp` to `~/.local/bin/guild-mcp` only after Steps 1-3 pass.
  - Report exact verification output and any remaining gap (e.g. non-layout Unicode like `€`/`日本語` requiring future clipboard-paste fallback).
