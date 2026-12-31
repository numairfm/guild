use std::cell::RefCell;
use std::fs;
use std::io::Cursor;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ashpd::AppID;
use ashpd::desktop::remote_desktop::{
    Axis, DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions,
};
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{PersistMode, Session};
use futures_util::StreamExt as _;
use libspa::buffer::meta::MetaCursor;
use libspa::param::video::{VideoFormat, VideoInfoRaw};
use libspa::pod::serialize::PodSerializer;
use libspa::pod::{Object, Pod, Property, Value};
use libspa::utils::Direction;
use pipewire::context::ContextBox;
use pipewire::main_loop::MainLoopBox;
use pipewire::properties::properties;
use pipewire::stream::{StreamBox, StreamFlags};
use tokio_util::sync::CancellationToken;

use crate::BoxFuture;
use crate::diff::RawFrame;
use crate::eis_input::{EisInput, PointerTarget, TimelineCursorGuard};
use crate::hands::{
    BackendOp, ClickButton, DEFAULT_HANDS_SETTLE_POLL_MS, DEFAULT_MOUSE_ABORT_TOLERANCE_PX,
    GuiBackend, GuiBackendError, MANUAL_MOUSE_MOVE_ERR_PREFIX, MotionProfile, ResolvedAction,
    cursor_abort_tolerance_for_screen,
};
use crate::keymap::{
    XK_ALT_L, XK_CONTROL_L, XK_SHIFT_L, XK_SPACE, XK_SUPER_L, char_to_keysym, send_key_chord,
    send_key_events_with_cancel,
};

const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(3);
const FIRST_FRAME_POLL: Duration = Duration::from_millis(20);
const CLICK_HOLD_DELAY: Duration = Duration::from_millis(25);
const KEY_HOLD_DELAY: Duration = Duration::from_millis(10);
const KEY_INTER_GAP_DELAY: Duration = Duration::from_millis(10);
const POINTER_MOVE_SETTLE_DELAY: Duration = Duration::from_millis(40);
const DRAG_SETTLE_DELAY: Duration = POINTER_MOVE_SETTLE_DELAY;
const MAX_EXPANDED_TIMELINE_EVENTS: usize = 8_000;
const CURSOR_POST_INJECT_GRACE: Duration = Duration::from_millis(100);
// Discrete scroll step in libei v120 units (one wheel notch = 120).
const EIS_SCROLL_NOTCH_V120: i32 = 120;

// Linux evdev button codes used by EIS pointer button events.
const BTN_LEFT: i32 = 0x110;
const BTN_RIGHT: i32 = 0x111;
const BTN_MIDDLE: i32 = 0x112;

#[derive(Debug, Clone, Copy, PartialEq)]
struct CursorSample {
    pos: (f64, f64),
}

#[derive(Default)]
struct SharedStreamState {
    latest_frame: Option<RawFrame>,
    negotiated_size: Option<(u32, u32)>,
    latest_cursor: Option<CursorSample>,
    recent_moves: Vec<(Option<(f64, f64)>, Instant)>,
    error: Option<String>,
}

impl SharedStreamState {
    fn record_injected_move(&mut self, to: (f64, f64), at: Instant) {
        self.recent_moves
            .retain(|(_, t)| at.saturating_duration_since(*t) < CURSOR_POST_INJECT_GRACE);
        if self.recent_moves.is_empty() {
            self.recent_moves.push((self.latest_cursor.map(|c| c.pos), at));
        }
        self.recent_moves.push((Some(to), at));
    }

    fn cursor_pos_at(&self, now: Instant) -> Option<(f64, f64)> {
        let sample = self.latest_cursor?;
        let mut active = self
            .recent_moves
            .iter()
            .filter(|(_, t)| now.saturating_duration_since(*t) < CURSOR_POST_INJECT_GRACE)
            .peekable();
        if active.peek().is_none() {
            return Some(sample.pos);
        }
        for (pos, _) in active {
            let Some(p) = pos else {
                return None;
            };
            let dx = sample.pos.0 - p.0;
            let dy = sample.pos.1 - p.1;
            if (dx * dx + dy * dy).sqrt() <= DEFAULT_MOUSE_ABORT_TOLERANCE_PX {
                return None;
            }
        }
        Some(sample.pos)
    }

    fn cursor_pos(&self) -> Option<(f64, f64)> {
        self.cursor_pos_at(Instant::now())
    }
}

/// Cloneable read-only handle to the live PipeWire video stream.
///
/// Shares the same `Arc<Mutex<SharedStreamState>>` as `WaylandPortalBackend` so callers
/// can read frames concurrently without acquiring input ownership or disturbing
/// cursor-tracking state.
#[derive(Clone)]
pub struct ScreenReader {
    screen_size: (u32, u32),
    shared: Arc<Mutex<SharedStreamState>>,
}

impl ScreenReader {
    pub fn screen_size(&self) -> (u32, u32) {
        self.screen_size
    }

    pub fn is_healthy(&self) -> bool {
        let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        st.error.is_none()
    }

    pub async fn capture_frame(&self) -> Result<RawFrame, GuiBackendError> {
        wait_for_latest_frame(&self.shared).await
    }
}

async fn wait_for_latest_frame(
    shared: &Arc<Mutex<SharedStreamState>>,
) -> Result<RawFrame, GuiBackendError> {
    let deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
    loop {
        {
            let st = shared.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(frame) = &st.latest_frame {
                return Ok(frame.clone());
            }
            if let Some(err) = &st.error {
                return Err(GuiBackendError::Capture(err.clone()));
            }
        }
        if Instant::now() >= deadline {
            return Err(GuiBackendError::Capture(
                "timed out waiting for first PipeWire frame".into(),
            ));
        }
        tokio::time::sleep(FIRST_FRAME_POLL).await;
    }
}

pub struct WaylandPortalBackend {
    session: Arc<Session<RemoteDesktop>>,
    eis: Arc<EisInput>,
    screen_size: (u32, u32),
    shared: Arc<Mutex<SharedStreamState>>,
    quit_tx: Mutex<Option<pipewire::channel::Sender<()>>>,
    pw_thread: Mutex<Option<JoinHandle<()>>>,
    closed_watch: Mutex<Option<tokio::task::AbortHandle>>,
}

impl WaylandPortalBackend {
    /// Connects a combined RemoteDesktop + ScreenCast portal session.
    ///
    /// Per KWin 6.8.4 behavior verified in our M5 pre-spike:
    /// - `persist_mode` and `restore_token` are passed ONLY on `RemoteDesktop::select_devices`
    ///   (setting them on `ScreenCast::select_sources` fails with
    ///   `InvalidArgument("Remote desktop sessions cannot persist")`).
    /// - `SPA_META_Cursor` metadata is requested with a fixed `Value::Int(size)` `SPA_PARAM_Meta`
    ///   pod passed directly in `stream.connect`'s initial `params`.
    pub async fn connect(
        app_id: &str,
        restore_token_path: &Path,
    ) -> Result<Self, GuiBackendError> {
        let app_id_parsed = AppID::try_from(app_id)
            .map_err(|err| GuiBackendError::Capture(format!("invalid app_id '{app_id}': {err}")))?;
        if let Err(err) = ashpd::register_host_app(app_id_parsed).await {
            let msg = err.to_string();
            if is_already_registered_error(&msg) {
                tracing::debug!(app_id = %app_id, "host app already registered on this D-Bus connection");
            } else {
                return Err(GuiBackendError::Capture(format!(
                    "register_host_app failed: {err}"
                )));
            }
        }

        let saved_token = read_restore_token(restore_token_path);

        let rd = RemoteDesktop::new()
            .await
            .map_err(|err| GuiBackendError::Capture(format!("RemoteDesktop::new failed: {err}")))?;
        let sc = Screencast::new()
            .await
            .map_err(|err| GuiBackendError::Capture(format!("Screencast::new failed: {err}")))?;

        let session = rd
            .create_session(Default::default())
            .await
            .map_err(|err| GuiBackendError::Capture(format!("create_session failed: {err}")))?;

        let mut rd_opts = SelectDevicesOptions::default()
            .set_devices(DeviceType::POINTER | DeviceType::KEYBOARD)
            .set_persist_mode(PersistMode::ExplicitlyRevoked);
        if let Some(tok) = saved_token.as_deref() {
            rd_opts = rd_opts.set_restore_token(tok);
        }
        let init_res = async {
            rd.select_devices(&session, rd_opts)
                .await
                .map_err(|err| GuiBackendError::Capture(format!("select_devices failed: {err}")))?
                .response()
                .map_err(|err| {
                    GuiBackendError::Capture(format!("select_devices response failed: {err}"))
                })?;

            // Do NOT set persist_mode or restore_token on select_sources for a combined session.
            let sc_opts = SelectSourcesOptions::default()
                .set_cursor_mode(CursorMode::METADATA)
                .set_sources(SourceType::MONITOR)
                .set_multiple(false);
            sc.select_sources(&session, sc_opts)
                .await
                .map_err(|err| GuiBackendError::Capture(format!("select_sources failed: {err}")))?
                .response()
                .map_err(|err| {
                    GuiBackendError::Capture(format!("select_sources response failed: {err}"))
                })?;

            let selected = rd
                .start(&session, None, Default::default())
                .await
                .map_err(|err| GuiBackendError::Capture(format!("portal start failed: {err}")))?
                .response()
                .map_err(|err| {
                    GuiBackendError::Capture(format!("portal start response failed: {err}"))
                })?;

            if let Some(tok) = selected.restore_token()
                && let Err(err) = persist_restore_token(restore_token_path, tok)
            {
                tracing::warn!(
                    path = %restore_token_path.display(),
                    error = %err,
                    "failed to persist GUI portal restore_token"
                );
            }

            let streams = selected.streams();
            let (stream_index, selected_stream) = select_stream(streams, 0)?;
            let stream_node_id = selected_stream.pipe_wire_node_id();
            let portal_size = selected_stream.size();
            let pointer_target = PointerTarget {
                mapping_id: selected_stream.mapping_id().map(str::to_owned),
                position: selected_stream.position(),
                stream_size: positive_portal_size(portal_size).unwrap_or((0, 0)),
            };

            let eis_fd = rd
                .connect_to_eis(&session, Default::default())
                .await
                .map_err(|err| {
                    GuiBackendError::Input(format!("connect_to_eis failed: {err}"))
                })?;
            let eis = Arc::new(EisInput::connect(eis_fd, pointer_target).await?);

            let pw_fd = sc
                .open_pipe_wire_remote(&session, Default::default())
                .await
                .map_err(|err| {
                    eis.close();
                    GuiBackendError::Capture(format!("open_pipe_wire_remote failed: {err}"))
                })?;

            let shared = Arc::new(Mutex::new(SharedStreamState::default()));
            let (quit_tx, quit_rx) = pipewire::channel::channel::<()>();
            let shared_pw = Arc::clone(&shared);
            let pw_thread = std::thread::Builder::new()
                .name("guild-gui-pw".into())
                .spawn(move || {
                    if let Err(err) = run_pipewire_loop(pw_fd, stream_node_id, quit_rx, &shared_pw)
                    {
                        tracing::warn!(error = %err, "GUI PipeWire capture loop exited with error");
                        let mut st = shared_pw.lock().unwrap_or_else(|e| e.into_inner());
                        st.error = Some(err);
                    }
                })
                .map_err(|err| {
                    GuiBackendError::Capture(format!("failed to spawn PipeWire thread: {err}"))
                })?;

            let negotiated_size = if positive_portal_size(portal_size).is_some() {
                None
            } else {
                let deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
                loop {
                    let (size, err) = {
                        let st = shared.lock().unwrap_or_else(|e| e.into_inner());
                        (st.negotiated_size, st.error.clone())
                    };
                    if let Some(sz) = size {
                        break Some(sz);
                    }
                    if let Some(err_msg) = err {
                        let _ = quit_tx.send(());
                        let _ = pw_thread.join();
                        return Err(GuiBackendError::Capture(format!(
                            "PipeWire loop failed before negotiating stream dimensions: {err_msg}"
                        )));
                    }
                    if Instant::now() >= deadline {
                        break None;
                    }
                    tokio::time::sleep(FIRST_FRAME_POLL).await;
                }
            };

            let logical_size = match resolve_stream_size(portal_size, negotiated_size) {
                Ok(sz) => sz,
                Err(err) => {
                    eis.close();
                    let _ = quit_tx.send(());
                    let _ = pw_thread.join();
                    return Err(err);
                }
            };
            eis.set_stream_size(logical_size);
            if positive_portal_size(portal_size).is_none() {
                tracing::warn!(
                    stream_index,
                    node_id = stream_node_id,
                    negotiated_size = ?logical_size,
                    "portal omitted logical stream size; using PipeWire negotiated dimensions"
                );
            }
            tracing::info!(
                stream_index,
                total_streams = streams.len(),
                node_id = stream_node_id,
                portal_size = ?portal_size,
                screen_size = ?logical_size,
                "selected ScreenCast stream for GUI worker"
            );

            Ok((eis, logical_size, shared, quit_tx, pw_thread))
        }
        .await;

        let (eis, logical_size, shared, quit_tx, pw_thread) = match init_res {
            Ok(parts) => parts,
            Err(err) => {
                let _ = session.close().await;
                return Err(err);
            }
        };

        let session = Arc::new(session);
        let session_closed = Arc::clone(&session);
        let shared_closed = Arc::clone(&shared);
        let quit_tx_closed = quit_tx.clone();
        let closed_watch = Some(
            tokio::spawn(async move {
                match session_closed.receive_closed().await {
                    Ok(mut stream) => {
                        if stream.next().await.is_some() {
                            let mut st = shared_closed.lock().unwrap_or_else(|e| e.into_inner());
                            if st.error.is_none() {
                                st.error = Some("portal session closed externally".into());
                            }
                            let _ = quit_tx_closed.send(());
                        }
                    }
                    Err(err) => {
                        tracing::debug!(error = %err, "failed to subscribe to portal Session.Closed");
                    }
                }
            })
            .abort_handle(),
        );

        Ok(Self {
            session,
            eis,
            screen_size: logical_size,
            shared,
            quit_tx: Mutex::new(Some(quit_tx)),
            pw_thread: Mutex::new(Some(pw_thread)),
            closed_watch: Mutex::new(closed_watch),
        })
    }

    pub fn is_healthy(&self) -> bool {
        let has_err = self
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .error
            .is_some();
        let has_quit_tx = self
            .quit_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        let thread_alive = self
            .pw_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|h| !h.is_finished());
        stream_is_healthy(has_err, has_quit_tx, thread_alive) && self.eis.is_healthy()
    }

    pub async fn close(self) {
        self.eis.close();
        self.stop_pipewire();
        if let Err(err) = self.session.close().await {
            tracing::debug!(error = %err, "failed to close RemoteDesktop portal session cleanly");
        }
    }

    pub fn screen_reader(&self) -> ScreenReader {
        ScreenReader {
            screen_size: self.screen_size,
            shared: Arc::clone(&self.shared),
        }
    }

    fn stop_pipewire(&self) {
        if let Some(handle) = self
            .closed_watch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.abort();
        }
        if let Some(tx) = self.quit_tx.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self
            .pw_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }

    fn record_injected_move(&self, to: (f64, f64)) {
        let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        st.record_injected_move(to, Instant::now());
    }

    async fn move_pointer_abs(&self, x: i32, y: i32) -> Result<(), GuiBackendError> {
        let max_x = self.screen_size.0.saturating_sub(1) as f64;
        let max_y = self.screen_size.1.saturating_sub(1) as f64;
        let cx = (x as f64).clamp(0.0, max_x);
        let cy = (y as f64).clamp(0.0, max_y);
        self.record_injected_move((cx, cy));
        self.eis.motion_absolute(cx, cy).await
    }

    async fn send_evdev_key(
        &self,
        evdev_keycode: u32,
        state: KeyState,
    ) -> Result<(), GuiBackendError> {
        let pressed = matches!(state, KeyState::Pressed);
        self.eis.key(evdev_keycode, pressed).await
    }
}

impl Drop for WaylandPortalBackend {
    fn drop(&mut self) {
        self.eis.close();
        self.stop_pipewire();
    }
}

impl GuiBackend for WaylandPortalBackend {
    fn screen_size(&self) -> (u32, u32) {
        self.screen_size
    }

    fn capture_frame<'a>(&'a self) -> BoxFuture<'a, Result<RawFrame, GuiBackendError>> {
        Box::pin(async move { wait_for_latest_frame(&self.shared).await })
    }

    fn execute<'a>(&'a self, op: BackendOp<'a>) -> BoxFuture<'a, Result<(), GuiBackendError>> {
        Box::pin(async move {
            match op {
                BackendOp::TypeChunk(chunk) => {
                    self.execute_type_chunk_impl(chunk, &CancellationToken::new())
                        .await
                }
                BackendOp::Action(action) => {
                    self.execute_action_impl(action, &CancellationToken::new())
                        .await
                }
            }
        })
    }

    fn execute_type_chunk<'a>(
        &'a self,
        chunk: &'a str,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<(), GuiBackendError>> {
        Box::pin(async move { self.execute_type_chunk_impl(chunk, cancel).await })
    }

    fn execute_action_cancelable<'a>(
        &'a self,
        action: &'a ResolvedAction,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<(), GuiBackendError>> {
        Box::pin(async move { self.execute_action_impl(action, cancel).await })
    }

    fn cursor_pos(&self) -> Option<(f64, f64)> {
        let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        st.cursor_pos()
    }

    fn execute_timeline<'a>(
        &'a self,
        events: &'a [crate::hands::TimelineEvent],
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<crate::hands::TimelineSummary, GuiBackendError>> {
        self.execute_timeline_with_expected(events, None, cancel)
    }

    fn execute_timeline_with_expected<'a>(
        &'a self,
        events: &'a [crate::hands::TimelineEvent],
        expected_cursor: Option<(f64, f64)>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<crate::hands::TimelineSummary, GuiBackendError>> {
        Box::pin(async move {
            self.execute_timeline_impl(events, expected_cursor, cancel)
                .await
        })
    }

    fn release_all_inputs<'a>(&'a self) -> BoxFuture<'a, Result<(), GuiBackendError>> {
        Box::pin(async move { self.eis.release_all().await })
    }
}

impl WaylandPortalBackend {
    async fn execute_timeline_impl(
        &self,
        events: &[crate::hands::TimelineEvent],
        expected_cursor: Option<(f64, f64)>,
        cancel: &CancellationToken,
    ) -> Result<crate::hands::TimelineSummary, GuiBackendError> {
        use crate::hands::TimelineSummary;

        let (sw, sh) = self.screen_size;
        let expanded = expand_timeline_events(events, (sw, sh), |combo| {
            let (mut codes, keycode) = self.resolve_combo_codes(combo)?;
            codes.push(keycode);
            Ok(codes)
        })?;

        let initial_expected = expected_cursor.or_else(|| self.cursor_pos());
        let shared_inject = Arc::clone(&self.shared);
        let shared_read = Arc::clone(&self.shared);
        let cursor_guard = TimelineCursorGuard {
            poll_interval: Duration::from_millis(DEFAULT_HANDS_SETTLE_POLL_MS),
            tolerance_px: DEFAULT_MOUSE_ABORT_TOLERANCE_PX,
            expected_cursor: initial_expected,
            on_inject: Box::new(move |pos| {
                let mut st = shared_inject.lock().unwrap_or_else(|e| e.into_inner());
                st.record_injected_move(pos, Instant::now());
            }),
            read_cursor: Box::new(move || {
                let st = shared_read.lock().unwrap_or_else(|e| e.into_inner());
                st.cursor_pos()
            }),
        };

        let started = Instant::now();
        let summary = self
            .eis
            .play_timeline(expanded, cancel.clone(), Some(cursor_guard))
            .await?;
        Ok(TimelineSummary {
            events_played: summary.events_played,
            duration_ms: started.elapsed().as_millis() as u64,
            max_late_ms: summary.max_late_ms,
            last_pointer_pos: summary.last_pointer_pos,
            aborted: summary.aborted,
            user_moved_mouse: summary.user_moved_mouse,
        })
    }

    fn resolve_combo_codes(&self, combo: &str) -> Result<(Vec<u32>, u32), GuiBackendError> {
        let (mod_syms, key_sym, raw_char) = parse_key_combo(combo)?;
        let mut mod_codes = Vec::with_capacity(mod_syms.len());
        for sym in &mod_syms {
            let code = resolve_modifier_keycode(*sym, &self.eis).ok_or_else(|| {
                GuiBackendError::Input(format!(
                    "modifier keysym {sym:#x} not found in active XKB keymap for combo '{combo}'"
                ))
            })?;
            if !mod_codes.contains(&code) {
                mod_codes.push(code);
            }
        }
        let chord = if is_standard_modifier_keysym(key_sym) {
            let evdev_keycode = resolve_modifier_keycode(key_sym, &self.eis).ok_or_else(|| {
                GuiBackendError::Input(format!(
                    "key '{combo}' (keysym {key_sym:#x}) not found in active XKB keymap"
                ))
            })?;
            crate::keymap::KeyChord {
                evdev_keycode,
                mods: Vec::new(),
                is_dead: false,
            }
        } else {
            self.eis
                .lookup_combo_key(key_sym, raw_char, !mod_syms.is_empty())
                .ok_or_else(|| {
                    GuiBackendError::Input(format!(
                        "key '{combo}' (keysym {key_sym:#x}) not found in active XKB keymap"
                    ))
                })?
        };
        for &m in &chord.mods {
            if !mod_codes.contains(&m) {
                mod_codes.push(m);
            }
        }
        mod_codes.retain(|&m| m != chord.evdev_keycode);
        Ok((mod_codes, chord.evdev_keycode))
    }

    async fn execute_type_chunk_impl(
        &self,
        chunk: &str,
        cancel: &CancellationToken,
    ) -> Result<(), GuiBackendError> {
        let normalized = normalize_crlf(chunk);
        type_chars_with_cancel(&normalized, cancel, |ch| async move {
            let Some(chord) = self.eis.lookup_char(ch) else {
                return Err(GuiBackendError::Input(format!(
                    "character {ch:?} cannot be typed with the active keyboard layout"
                )));
            };
            send_key_chord(
                cancel,
                &chord,
                KEY_HOLD_DELAY,
                KEY_INTER_GAP_DELAY,
                |kc, state| self.send_evdev_key(kc, state),
            )
            .await?;
            // Commit dead-key ASCII characters (`^`, `` ` ``, `~` on DE/ES/Nordic layouts)
            // by immediately tapping Space so the compositor emits the literal character
            // instead of composing it with the following letter.
            if chord.is_dead {
                sleep_cancelable(cancel, KEY_INTER_GAP_DELAY, "type cancelled").await?;
                if let Some(space) = self.eis.lookup_keysym(XK_SPACE) {
                    send_key_chord(
                        cancel,
                        &space,
                        KEY_HOLD_DELAY,
                        KEY_INTER_GAP_DELAY,
                        |kc, state| self.send_evdev_key(kc, state),
                    )
                    .await?;
                }
            }
            sleep_cancelable(cancel, KEY_INTER_GAP_DELAY, "type cancelled").await
        })
        .await
    }

    async fn execute_action_impl(
        &self,
        action: &ResolvedAction,
        cancel: &CancellationToken,
    ) -> Result<(), GuiBackendError> {
            match action {
                ResolvedAction::Click {
                    x,
                    y,
                    button,
                    count,
                } => {
                    let code = evdev_button_code(*button) as u32;
                    run_click_with_cancel(
                        cancel,
                        (*x, *y),
                        *count,
                        POINTER_MOVE_SETTLE_DELAY,
                        CLICK_HOLD_DELAY,
                        |px, py| self.move_pointer_abs(px, py),
                        |state| async move {
                            let pressed = matches!(state, KeyState::Pressed);
                            self.eis.button(code, pressed).await
                        },
                    )
                    .await
                }
                ResolvedAction::Move { x, y } => {
                    if cancel.is_cancelled() {
                        return Err(GuiBackendError::Input("move cancelled".into()));
                    }
                    self.move_pointer_abs(*x, *y).await
                }
                ResolvedAction::Drag { x1, y1, x2, y2 } => {
                    let profile = MotionProfile::for_screen(self.screen_size, None);
                    let shared_chk = Arc::clone(&self.shared);
                    let tol = cursor_abort_tolerance_for_screen(self.screen_size);
                    run_drag_with_cancel(
                        cancel,
                        (*x1, *y1),
                        (*x2, *y2),
                        DRAG_SETTLE_DELAY,
                        profile,
                        |x, y| self.move_pointer_abs(x, y),
                        |state| async move {
                            let pressed = matches!(state, KeyState::Pressed);
                            self.eis.button(BTN_LEFT as u32, pressed).await
                        },
                        move |expected| {
                            let st = shared_chk.lock().unwrap_or_else(|e| e.into_inner());
                            let Some(observed) = st.cursor_pos() else {
                                return false;
                            };
                            let dx = observed.0 - expected.0;
                            let dy = observed.1 - expected.1;
                            (dx * dx + dy * dy).sqrt() > tol
                        },
                    )
                    .await
                }
                ResolvedAction::Key { combo } => {
                    let (mod_codes, evdev_keycode) = self.resolve_combo_codes(combo)?;
                    tracing::debug!(
                        combo = %combo,
                        ?mod_codes,
                        keycode = evdev_keycode,
                        "sending EIS key combo"
                    );
                    send_key_events_with_cancel(
                        cancel,
                        &mod_codes,
                        evdev_keycode,
                        KEY_HOLD_DELAY,
                        KEY_INTER_GAP_DELAY,
                        |kc, state| self.send_evdev_key(kc, state),
                    )
                    .await
                }
                ResolvedAction::Scroll { x, y, dx, dy } => {
                    let target = match (*x, *y) {
                        (Some(px), Some(py)) => Some((px, py)),
                        _ => None,
                    };
                    run_scroll_with_cancel(
                        cancel,
                        target,
                        POINTER_MOVE_SETTLE_DELAY,
                        *dx,
                        *dy,
                        |px, py| self.move_pointer_abs(px, py),
                        |axis, step| async move {
                            let (sx, sy) = match axis {
                                Axis::Vertical => (0, step * EIS_SCROLL_NOTCH_V120),
                                Axis::Horizontal => (step * EIS_SCROLL_NOTCH_V120, 0),
                            };
                            self.eis.scroll_discrete(sx, sy).await
                        },
                    )
                    .await
                }
            }
    }
}

fn is_already_registered_error(msg: &str) -> bool {
    msg.contains("Connection already associated with an application ID")
}

fn stream_is_healthy(has_error: bool, has_quit_tx: bool, thread_alive: bool) -> bool {
    !has_error && has_quit_tx && thread_alive
}

fn expand_timeline_events<F>(
    events: &[crate::hands::TimelineEvent],
    screen_size: (u32, u32),
    mut resolve_combo: F,
) -> Result<Vec<crate::eis_input::ActorTimelineEvent>, GuiBackendError>
where
    F: FnMut(&str) -> Result<Vec<u32>, GuiBackendError>,
{
    use crate::eis_input::{ActorTimelineEvent, ActorTimelineOp};
    use crate::hands::TimelineOp;

    let (sw, sh) = screen_size;
    let max_x = sw.saturating_sub(1) as f64;
    let max_y = sh.saturating_sub(1) as f64;
    let clamp_xy = |x: i32, y: i32| ((x as f64).clamp(0.0, max_x), (y as f64).clamp(0.0, max_y));
    let btn_code = |b: ClickButton| match b {
        ClickButton::Left => BTN_LEFT as u32,
        ClickButton::Right => BTN_RIGHT as u32,
        ClickButton::Middle => BTN_MIDDLE as u32,
    };

    let mut raw: Vec<ActorTimelineEvent> = Vec::with_capacity(events.len());
    let push_key =
        |out: &mut Vec<ActorTimelineEvent>, at: Duration, codes: &[u32], pressed: bool| {
            let iter: Box<dyn Iterator<Item = &u32>> = if pressed {
                Box::new(codes.iter())
            } else {
                Box::new(codes.iter().rev())
            };
            for &kc in iter {
                out.push(ActorTimelineEvent {
                    at,
                    op: ActorTimelineOp::Key {
                        evdev_keycode: kc,
                        pressed,
                    },
                });
            }
        };
    let push_button = |out: &mut Vec<ActorTimelineEvent>,
                       at: Duration,
                       x: i32,
                       y: i32,
                       button: ClickButton,
                       pressed: bool| {
        let (cx, cy) = clamp_xy(x, y);
        out.push(ActorTimelineEvent {
            at,
            op: ActorTimelineOp::MotionAbsolute { x: cx, y: cy },
        });
        out.push(ActorTimelineEvent {
            at,
            op: ActorTimelineOp::Button {
                evdev_code: btn_code(button),
                pressed,
            },
        });
    };

    for ev in events {
        let at = Duration::from_millis(ev.at_ms);
        match &ev.op {
            TimelineOp::KeyDown { combo } => {
                push_key(&mut raw, at, &resolve_combo(combo)?, true);
            }
            TimelineOp::KeyUp { combo } => {
                push_key(&mut raw, at, &resolve_combo(combo)?, false);
            }
            TimelineOp::KeyTap { combo, hold_ms } => {
                let codes = resolve_combo(combo)?;
                let up_at = Duration::from_millis(ev.at_ms.saturating_add(*hold_ms));
                push_key(&mut raw, at, &codes, true);
                push_key(&mut raw, up_at, &codes, false);
            }
            TimelineOp::PointerMove { x, y } => {
                let (cx, cy) = clamp_xy(*x, *y);
                raw.push(ActorTimelineEvent {
                    at,
                    op: ActorTimelineOp::MotionAbsolute { x: cx, y: cy },
                });
            }
            TimelineOp::PointerDown { x, y, button } => {
                push_button(&mut raw, at, *x, *y, *button, true);
            }
            TimelineOp::PointerUp { x, y, button } => {
                push_button(&mut raw, at, *x, *y, *button, false);
            }
            TimelineOp::PointerTap {
                x,
                y,
                button,
                hold_ms,
            } => {
                let up_at = Duration::from_millis(ev.at_ms.saturating_add(*hold_ms));
                push_button(&mut raw, at, *x, *y, *button, true);
                raw.push(ActorTimelineEvent {
                    at: up_at,
                    op: ActorTimelineOp::Button {
                        evdev_code: btn_code(*button),
                        pressed: false,
                    },
                });
            }
        }
        if raw.len() > MAX_EXPANDED_TIMELINE_EVENTS {
            return Err(GuiBackendError::Input(format!(
                "expanded timeline exceeds {MAX_EXPANDED_TIMELINE_EVENTS} events"
            )));
        }
    }
    raw.sort_by_key(|e| e.at);

    let profile = MotionProfile::for_screen(screen_size, None);
    let min_step_ms = profile.frame_interval.as_millis().max(1) as usize;
    let mut remaining_budget = MAX_EXPANDED_TIMELINE_EVENTS.saturating_sub(raw.len());
    let mut held_buttons: Vec<u32> = Vec::new();
    let mut last_pos: Option<(Duration, (f64, f64))> = None;
    let mut expanded: Vec<ActorTimelineEvent> = Vec::with_capacity(raw.len());

    for ev in raw {
        match ev.op {
            ActorTimelineOp::Button {
                evdev_code,
                pressed,
            } => {
                if pressed {
                    if !held_buttons.contains(&evdev_code) {
                        held_buttons.push(evdev_code);
                    }
                } else {
                    held_buttons.retain(|&c| c != evdev_code);
                }
                expanded.push(ev);
            }
            ActorTimelineOp::MotionAbsolute { x, y } => {
                if !held_buttons.is_empty()
                    && let Some((t0, p0)) = last_pos
                    && ev.at > t0
                    && remaining_budget > 0
                {
                    let dt = ev.at.saturating_sub(t0);
                    let max_for_dt = (dt.as_millis() as usize) / min_step_ms;
                    if max_for_dt > 0 {
                        let max_steps = (max_for_dt + 1).min(remaining_budget.saturating_add(1));
                        let samples = profile.interpolate_segment(p0, (x, y), max_steps);
                        let total = samples.len();
                        let dt_nanos = dt.as_nanos() as f64;
                        for (idx, (px, py)) in samples.into_iter().take(total - 1).enumerate() {
                            let frac = (idx + 1) as f64 / total as f64;
                            let at = t0 + Duration::from_nanos((dt_nanos * frac).round() as u64);
                            if at > t0 && at < ev.at {
                                expanded.push(ActorTimelineEvent {
                                    at,
                                    op: ActorTimelineOp::MotionAbsolute { x: px, y: py },
                                });
                                remaining_budget -= 1;
                            }
                        }
                    }
                }
                expanded.push(ev);
                last_pos = Some((ev.at, (x, y)));
            }
            ActorTimelineOp::Key { .. } => {
                expanded.push(ev);
            }
        }
    }

    Ok(expanded)
}

#[allow(clippy::too_many_arguments)]
async fn run_drag_with_cancel<Move, MoveFut, Btn, BtnFut, Check>(
    cancel: &CancellationToken,
    start: (i32, i32),
    end: (i32, i32),
    settle_delay: Duration,
    profile: MotionProfile,
    mut move_to: Move,
    mut send_button: Btn,
    mut user_moved_cursor: Check,
) -> Result<(), GuiBackendError>
where
    Move: FnMut(i32, i32) -> MoveFut,
    MoveFut: std::future::Future<Output = Result<(), GuiBackendError>>,
    Btn: FnMut(KeyState) -> BtnFut,
    BtnFut: std::future::Future<Output = Result<(), GuiBackendError>>,
    Check: FnMut((f64, f64)) -> bool,
{
    tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(GuiBackendError::Input("drag cancelled".into())),
        res = move_to(start.0, start.1) => res?,
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(GuiBackendError::Input("drag cancelled".into())),
        _ = tokio::time::sleep(settle_delay) => {}
    }
    if cancel.is_cancelled() {
        return Err(GuiBackendError::Input("drag cancelled".into()));
    }
    send_button(KeyState::Pressed).await?;

    let path: Vec<(i32, i32)> = profile
        .interpolate_segment(
            (start.0 as f64, start.1 as f64),
            (end.0 as f64, end.1 as f64),
            profile.max_drag_steps,
        )
        .into_iter()
        .map(|(px, py)| (px.round() as i32, py.round() as i32))
        .collect();
    let mut expected = (start.0 as f64, start.1 as f64);

    let drag_res = async {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(GuiBackendError::Input("drag cancelled".into())),
            _ = tokio::time::sleep(settle_delay) => {}
        }
        for (idx, (px, py)) in path.iter().copied().enumerate() {
            if user_moved_cursor(expected) {
                return Err(GuiBackendError::Input(format!(
                    "{MANUAL_MOUSE_MOVE_ERR_PREFIX}user moved mouse during drag"
                )));
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(GuiBackendError::Input("drag cancelled".into())),
                res = move_to(px, py) => res?,
            }
            expected = (px as f64, py as f64);
            if idx + 1 < path.len() && !profile.frame_interval.is_zero() {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(GuiBackendError::Input("drag cancelled".into())),
                    _ = tokio::time::sleep(profile.frame_interval) => {}
                }
            }
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(GuiBackendError::Input("drag cancelled".into())),
            _ = tokio::time::sleep(settle_delay) => {}
        }
        if user_moved_cursor(expected) {
            return Err(GuiBackendError::Input(format!(
                "{MANUAL_MOUSE_MOVE_ERR_PREFIX}user moved mouse during drag"
            )));
        }
        Ok(())
    }
    .await;

    // Unconditionally release the button even when cancelled or when the move fails.
    let rel_res = send_button(KeyState::Released).await;
    match (drag_res, rel_res) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(drag_err), Ok(())) => Err(drag_err),
        (Ok(()), Err(rel_err)) => Err(rel_err),
        (Err(drag_err), Err(rel_err)) => Err(GuiBackendError::Input(format!(
            "{drag_err}; release also failed: {rel_err}"
        ))),
    }
}

async fn run_click_with_cancel<Move, MoveFut, Btn, BtnFut>(
    cancel: &CancellationToken,
    point: (i32, i32),
    count: u8,
    move_settle_delay: Duration,
    click_hold_delay: Duration,
    mut move_to: Move,
    mut send_button: Btn,
) -> Result<(), GuiBackendError>
where
    Move: FnMut(i32, i32) -> MoveFut,
    MoveFut: std::future::Future<Output = Result<(), GuiBackendError>>,
    Btn: FnMut(KeyState) -> BtnFut,
    BtnFut: std::future::Future<Output = Result<(), GuiBackendError>>,
{
    tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(GuiBackendError::Input("click cancelled".into())),
        res = move_to(point.0, point.1) => res?,
    }
    // Wait briefly for compositor/browser pointer hit-test to settle before press.
    tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(GuiBackendError::Input("click cancelled".into())),
        _ = tokio::time::sleep(move_settle_delay) => {}
    }
    for i in 0..count.max(1) {
        if i > 0 {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(GuiBackendError::Input("click cancelled".into())),
                _ = tokio::time::sleep(click_hold_delay) => {}
            }
        }
        if cancel.is_cancelled() {
            return Err(GuiBackendError::Input("click cancelled".into()));
        }
        send_button(KeyState::Pressed).await?;
        let hold_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(GuiBackendError::Input("click cancelled".into())),
            _ = tokio::time::sleep(click_hold_delay) => Ok(()),
        };
        // Unconditionally release the button even when cancelled during hold.
        let rel_res = send_button(KeyState::Released).await;
        match (hold_res, rel_res) {
            (Ok(()), Ok(())) => {}
            (Err(hold_err), Ok(())) => return Err(hold_err),
            (Ok(()), Err(rel_err)) => return Err(rel_err),
            (Err(hold_err), Err(rel_err)) => {
                return Err(GuiBackendError::Input(format!(
                    "{hold_err}; release also failed: {rel_err}"
                )));
            }
        }
    }
    Ok(())
}

async fn run_scroll_with_cancel<Move, MoveFut, SendTick, TickFut>(
    cancel: &CancellationToken,
    target: Option<(i32, i32)>,
    move_settle_delay: Duration,
    dx: i32,
    dy: i32,
    mut move_to: Move,
    send_tick: SendTick,
) -> Result<(), GuiBackendError>
where
    Move: FnMut(i32, i32) -> MoveFut,
    MoveFut: std::future::Future<Output = Result<(), GuiBackendError>>,
    SendTick: FnMut(Axis, i32) -> TickFut,
    TickFut: std::future::Future<Output = Result<(), GuiBackendError>>,
{
    if let Some((px, py)) = target {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(GuiBackendError::Input("scroll cancelled".into())),
            res = move_to(px, py) => res?,
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(GuiBackendError::Input("scroll cancelled".into())),
            _ = tokio::time::sleep(move_settle_delay) => {}
        }
    }
    send_discrete_scroll_ticks(cancel, dx, dy, send_tick).await
}

async fn send_discrete_scroll_ticks<F, Fut>(
    cancel: &CancellationToken,
    dx: i32,
    dy: i32,
    mut send: F,
) -> Result<(), GuiBackendError>
where
    F: FnMut(Axis, i32) -> Fut,
    Fut: std::future::Future<Output = Result<(), GuiBackendError>>,
{
    let v_step = dy.signum();
    for _ in 0..dy.unsigned_abs() {
        if cancel.is_cancelled() {
            return Err(GuiBackendError::Input("scroll cancelled".into()));
        }
        send(Axis::Vertical, v_step).await?;
    }
    let h_step = dx.signum();
    for _ in 0..dx.unsigned_abs() {
        if cancel.is_cancelled() {
            return Err(GuiBackendError::Input("scroll cancelled".into()));
        }
        send(Axis::Horizontal, h_step).await?;
    }
    Ok(())
}

fn evdev_button_code(button: ClickButton) -> i32 {
    match button {
        ClickButton::Left => BTN_LEFT,
        ClickButton::Right => BTN_RIGHT,
        ClickButton::Middle => BTN_MIDDLE,
    }
}

fn is_standard_modifier_keysym(keysym: u32) -> bool {
    matches!(keysym, XK_SHIFT_L | XK_CONTROL_L | XK_ALT_L | XK_SUPER_L)
}

fn resolve_modifier_keycode(keysym: u32, eis: &EisInput) -> Option<u32> {
    if keysym == XK_SHIFT_L {
        return Some(eis.shift_keycode());
    }
    eis.modifier_evdev(keysym)
}

fn normalize_crlf(chunk: &str) -> std::borrow::Cow<'_, str> {
    if chunk.contains("\r\n") {
        std::borrow::Cow::Owned(chunk.replace("\r\n", "\n"))
    } else {
        std::borrow::Cow::Borrowed(chunk)
    }
}

async fn sleep_cancelable(
    cancel: &CancellationToken,
    delay: Duration,
    msg: &'static str,
) -> Result<(), GuiBackendError> {
    if delay.is_zero() {
        return Ok(());
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(GuiBackendError::Input(msg.into())),
        _ = tokio::time::sleep(delay) => Ok(()),
    }
}

async fn type_chars_with_cancel<F, Fut>(
    chunk: &str,
    cancel: &CancellationToken,
    mut send_char: F,
) -> Result<(), GuiBackendError>
where
    F: FnMut(char) -> Fut,
    Fut: std::future::Future<Output = Result<(), GuiBackendError>>,
{
    for ch in chunk.chars() {
        if cancel.is_cancelled() {
            tracing::debug!("aborting type chunk early on cancellation");
            return Err(GuiBackendError::Input("type cancelled".into()));
        }
        send_char(ch).await?;
    }
    Ok(())
}

fn named_key_to_keysym(name: &str) -> Option<u32> {
    let lower = name.trim().to_ascii_lowercase();
    let sym = match lower.as_str() {
        "return" | "enter" => 0xff0d,
        "escape" | "esc" => 0xff1b,
        "tab" => 0xff09,
        "backspace" => 0xff08,
        "delete" | "del" => 0xffff,
        "space" => 0x0020,
        "home" => 0xff50,
        "left" => 0xff51,
        "up" => 0xff52,
        "right" => 0xff53,
        "down" => 0xff54,
        "pageup" | "page_up" | "pgup" => 0xff55,
        "pagedown" | "page_down" | "pgdn" => 0xff56,
        "end" => 0xff57,
        "insert" => 0xff63,
        "f1" => 0xffbe,
        "f2" => 0xffbf,
        "f3" => 0xffc0,
        "f4" => 0xffc1,
        "f5" => 0xffc2,
        "f6" => 0xffc3,
        "f7" => 0xffc4,
        "f8" => 0xffc5,
        "f9" => 0xffc6,
        "f10" => 0xffc7,
        "f11" => 0xffc8,
        "f12" => 0xffc9,
        "equal" | "equals" => 0x003d,
        "minus" => 0x002d,
        "plus" => 0x002b,
        _ => {
            if let Some(mod_sym) = modifier_keysym(&lower) {
                return Some(mod_sym);
            }
            let mut chars = lower.chars();
            let ch = chars.next()?;
            if chars.next().is_none() {
                return char_to_keysym(ch);
            }
            return None;
        }
    };
    Some(sym)
}

fn modifier_keysym(name: &str) -> Option<u32> {
    match name.trim().to_ascii_lowercase().as_str() {
        "ctrl" | "control" => Some(0xffe3),       // XK_Control_L
        "shift" => Some(XK_SHIFT_L),              // XK_Shift_L
        "alt" => Some(0xffe9),                    // XK_Alt_L
        "super" | "meta" | "win" => Some(0xffeb), // XK_Super_L
        _ => None,
    }
}

fn positive_portal_size(portal_size: Option<(i32, i32)>) -> Option<(u32, u32)> {
    portal_size.and_then(|(w, h)| (w > 0 && h > 0).then_some((w as u32, h as u32)))
}

fn resolve_stream_size(
    portal_size: Option<(i32, i32)>,
    negotiated_size: Option<(u32, u32)>,
) -> Result<(u32, u32), GuiBackendError> {
    if let Some(sz) = positive_portal_size(portal_size) {
        return Ok(sz);
    }
    if let Some((w, h)) = negotiated_size
        && w > 0
        && h > 0
    {
        return Ok((w, h));
    }
    Err(GuiBackendError::Capture(
        "unable to determine ScreenCast stream dimensions from portal or PipeWire format".into(),
    ))
}

fn select_stream<T>(streams: &[T], preferred_index: usize) -> Result<(usize, &T), GuiBackendError> {
    if streams.is_empty() {
        return Err(GuiBackendError::Capture(
            "portal returned zero ScreenCast streams".into(),
        ));
    }
    let stream = streams.get(preferred_index).ok_or_else(|| {
        GuiBackendError::Capture(format!(
            "selected stream index {preferred_index} out of bounds for {} stream(s)",
            streams.len()
        ))
    })?;
    Ok((preferred_index, stream))
}

fn parse_key_combo(combo: &str) -> Result<(Vec<u32>, u32, Option<char>), GuiBackendError> {
    let trimmed = combo.trim();
    if trimmed.is_empty() {
        return Err(GuiBackendError::Input("empty key combo".into()));
    }

    let (mods_str, main_raw) = if trimmed == "+" {
        ("", "+")
    } else if let Some(prefix) = trimmed.strip_suffix('+') {
        let prefix = prefix.trim_end();
        if let Some(rest) = prefix.strip_suffix('+') {
            if rest.trim().is_empty() {
                return Err(GuiBackendError::Input(format!(
                    "malformed key combo '{combo}'"
                )));
            }
            (rest, "+")
        } else {
            return Err(GuiBackendError::Input(format!(
                "empty key in combo '{combo}'"
            )));
        }
    } else if let Some((mods, last)) = trimmed.rsplit_once('+') {
        if mods.trim().is_empty() {
            return Err(GuiBackendError::Input(format!(
                "malformed key combo '{combo}'"
            )));
        }
        (mods, last.trim())
    } else {
        ("", trimmed)
    };

    if main_raw.is_empty() {
        return Err(GuiBackendError::Input(format!(
            "empty key in combo '{combo}'"
        )));
    }

    let mut mods = Vec::new();
    if !mods_str.is_empty() {
        for raw in mods_str.split('+').map(str::trim) {
            if raw.is_empty() {
                return Err(GuiBackendError::Input(format!(
                    "malformed modifier in combo '{combo}'"
                )));
            }
            let sym = modifier_keysym(raw).ok_or_else(|| {
                GuiBackendError::Input(format!("unknown modifier '{raw}' in combo '{combo}'"))
            })?;
            mods.push(sym);
        }
    }

    let mut chars = main_raw.chars();
    let (key, raw_char) = match (chars.next(), chars.next()) {
        (Some(ch), None) => {
            if ch.is_ascii_uppercase() {
                if !mods.contains(&XK_SHIFT_L) {
                    mods.push(XK_SHIFT_L);
                }
                let lower = ch.to_ascii_lowercase();
                (lower as u32, Some(lower))
            } else {
                let sym = char_to_keysym(ch).ok_or_else(|| {
                    GuiBackendError::Input(format!("unknown key '{main_raw}' in combo '{combo}'"))
                })?;
                (sym, Some(ch))
            }
        }
        _ => {
            let sym = named_key_to_keysym(main_raw).ok_or_else(|| {
                GuiBackendError::Input(format!("unknown key '{main_raw}' in combo '{combo}'"))
            })?;
            (sym, None)
        }
    };
    if mods.contains(&XK_CONTROL_L) && mods.contains(&XK_ALT_L) && (0xffbe..=0xffc9).contains(&key)
    {
        return Err(GuiBackendError::Input(format!(
            "blocked virtual-terminal switch combo '{combo}'"
        )));
    }
    Ok((mods, key, raw_char))
}

fn read_restore_token(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn persist_restore_token(path: &Path, token: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::time::{SystemTime, UNIX_EPOCH};

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "restore_token".to_owned());
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp_path = path.with_file_name(format!("{file_name}.tmp.{}.{nonce}", std::process::id()));
    let mut open = fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open.mode(0o600);
    }
    let res = (|| -> std::io::Result<()> {
        let mut file = open.open(&tmp_path)?;
        file.write_all(token.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, path)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    res
}

fn build_video_format_pod() -> Vec<u8> {
    let obj = Object {
        type_: libspa::sys::SPA_TYPE_OBJECT_Format,
        id: libspa::sys::SPA_PARAM_EnumFormat,
        properties: vec![
            Property {
                key: libspa::sys::SPA_FORMAT_mediaType,
                flags: libspa::pod::PropertyFlags::empty(),
                value: Value::Id(libspa::utils::Id(libspa::sys::SPA_MEDIA_TYPE_video)),
            },
            Property {
                key: libspa::sys::SPA_FORMAT_mediaSubtype,
                flags: libspa::pod::PropertyFlags::empty(),
                value: Value::Id(libspa::utils::Id(libspa::sys::SPA_MEDIA_SUBTYPE_raw)),
            },
            Property {
                key: libspa::sys::SPA_FORMAT_VIDEO_format,
                flags: libspa::pod::PropertyFlags::empty(),
                value: Value::Choice(libspa::pod::ChoiceValue::Id(libspa::utils::Choice(
                    libspa::utils::ChoiceFlags::empty(),
                    libspa::utils::ChoiceEnum::Enum {
                        default: libspa::utils::Id(VideoFormat::BGRx.as_raw()),
                        alternatives: vec![
                            libspa::utils::Id(VideoFormat::BGRx.as_raw()),
                            libspa::utils::Id(VideoFormat::BGRA.as_raw()),
                            libspa::utils::Id(VideoFormat::RGBx.as_raw()),
                            libspa::utils::Id(VideoFormat::RGBA.as_raw()),
                        ],
                    },
                ))),
            },
        ],
    };

    let mut bytes = Vec::new();
    PodSerializer::serialize(Cursor::new(&mut bytes), &Value::Object(obj))
        .expect("serialize video format pod");
    bytes
}

/// Fixed `Value::Int(size)` `SPA_PARAM_Meta` pod for `SPA_META_Cursor`.
/// Verified on KWin 6.8.4: must be passed in `stream.connect`'s initial `params`.
fn build_cursor_meta_fixed_pod() -> Vec<u8> {
    let size = (std::mem::size_of::<libspa::sys::spa_meta_cursor>()
        + std::mem::size_of::<libspa::sys::spa_meta_bitmap>()
        + 256 * 256 * 4) as i32;
    let obj = Object {
        type_: libspa::sys::SPA_TYPE_OBJECT_ParamMeta,
        id: libspa::sys::SPA_PARAM_Meta,
        properties: vec![
            Property {
                key: libspa::sys::SPA_PARAM_META_type,
                flags: libspa::pod::PropertyFlags::empty(),
                value: Value::Id(libspa::utils::Id(libspa::sys::SPA_META_Cursor)),
            },
            Property {
                key: libspa::sys::SPA_PARAM_META_size,
                flags: libspa::pod::PropertyFlags::empty(),
                value: Value::Int(size),
            },
        ],
    };

    let mut bytes = Vec::new();
    PodSerializer::serialize(Cursor::new(&mut bytes), &Value::Object(obj))
        .expect("serialize cursor meta pod");
    bytes
}

fn convert_frame_to_rgba(
    src: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    format: VideoFormat,
) -> Option<RawFrame> {
    let row_bytes = (width as usize).checked_mul(4)?;
    if stride < row_bytes {
        return None;
    }
    let needed = (height as usize)
        .checked_sub(1)?
        .checked_mul(stride)?
        .checked_add(row_bytes)?;
    if src.len() < needed {
        return None;
    }
    let mut rgba = Vec::with_capacity((width as usize) * (height as usize) * 4);
    let swap_rb = matches!(format, VideoFormat::BGRx | VideoFormat::BGRA);
    let force_opaque = matches!(format, VideoFormat::BGRx | VideoFormat::RGBx);
    for y in 0..height as usize {
        let row = &src[y * stride..y * stride + row_bytes];
        for px in row.as_chunks::<4>().0 {
            let (r, g, b, a) = if swap_rb {
                (px[2], px[1], px[0], if force_opaque { 255 } else { px[3] })
            } else {
                (px[0], px[1], px[2], if force_opaque { 255 } else { px[3] })
            };
            rgba.extend_from_slice(&[r, g, b, a]);
        }
    }
    RawFrame::from_rgba(width, height, rgba).ok()
}

fn run_pipewire_loop(
    pw_fd: OwnedFd,
    node_id: u32,
    quit_rx: pipewire::channel::Receiver<()>,
    shared: &Arc<Mutex<SharedStreamState>>,
) -> Result<(), String> {
    pipewire::init();
    let mainloop = MainLoopBox::new(None).map_err(|e| format!("MainLoopBox::new: {e}"))?;
    let context =
        ContextBox::new(mainloop.loop_(), None).map_err(|e| format!("ContextBox::new: {e}"))?;
    let core = context
        .connect_fd(pw_fd, None)
        .map_err(|e| format!("connect_fd: {e}"))?;

    let stream = StreamBox::new(
        &core,
        "guild-gui-stream",
        properties! {
            *pipewire::keys::MEDIA_TYPE => "Video",
            *pipewire::keys::MEDIA_CATEGORY => "Capture",
            *pipewire::keys::MEDIA_ROLE => "Screen",
        },
    )
    .map_err(|e| format!("StreamBox::new: {e}"))?;

    let format_info: Rc<RefCell<VideoInfoRaw>> = Rc::new(RefCell::new(VideoInfoRaw::default()));
    let format_info_cb = Rc::clone(&format_info);
    let shared_fmt = Arc::clone(shared);
    let shared_state = Arc::clone(shared);
    let shared_cb = Arc::clone(shared);
    let ml_ptr = mainloop.as_raw_ptr();

    let _listener = stream
        .add_local_listener_with_user_data(())
        .state_changed(move |_, _, old, new| {
            use pipewire::stream::StreamState;
            match new {
                StreamState::Error(msg) => {
                    let mut st = shared_state.lock().unwrap_or_else(|e| e.into_inner());
                    st.error = Some(format!("PipeWire stream error: {msg}"));
                    unsafe {
                        pipewire::sys::pw_main_loop_quit(ml_ptr);
                    }
                }
                StreamState::Unconnected
                    if matches!(old, StreamState::Paused | StreamState::Streaming) =>
                {
                    let mut st = shared_state.lock().unwrap_or_else(|e| e.into_inner());
                    if st.error.is_none() {
                        st.error = Some("PipeWire stream disconnected".into());
                    }
                    unsafe {
                        pipewire::sys::pw_main_loop_quit(ml_ptr);
                    }
                }
                _ => {}
            }
        })
        .param_changed(move |_, _, id, param| {
            let Some(param) = param else {
                return;
            };
            if id != libspa::sys::SPA_PARAM_Format {
                return;
            }
            let mut info = VideoInfoRaw::default();
            if info.parse(param).is_ok() {
                let w = info.size().width;
                let h = info.size().height;
                if w > 0 && h > 0 {
                    let mut st = shared_fmt.lock().unwrap_or_else(|e| e.into_inner());
                    st.negotiated_size = Some((w, h));
                }
                *format_info_cb.borrow_mut() = info;
            }
        })
        .process(move |stream, _| {
            let Some(mut buf) = stream.dequeue_buffer() else {
                return;
            };
            // Read SPA_META_Cursor position.x/y directly (hotspot varies across cursor shapes).
            let cursor_pos = buf
                .find_meta::<MetaCursor>()
                .filter(|c| c.is_valid())
                .map(|c| {
                    let pos = c.position();
                    (pos.x as f64, pos.y as f64)
                });

            let info = format_info.borrow();
            let width = info.size().width;
            let height = info.size().height;
            let format = info.format();
            drop(info);

            let frame = if width > 0 && height > 0 {
                buf.datas_mut().first_mut().and_then(|data| {
                    let chunk = data.chunk();
                    let offset = chunk.offset() as usize;
                    let size = chunk.size() as usize;
                    let stride = usize::try_from(chunk.stride()).ok()?;
                    let raw = data.data()?;
                    let end = offset.checked_add(size)?.min(raw.len());
                    if offset >= end {
                        return None;
                    }
                    convert_frame_to_rgba(&raw[offset..end], width, height, stride, format)
                })
            } else {
                None
            };

            let mut st = shared_cb.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = cursor_pos {
                st.latest_cursor = Some(CursorSample { pos });
            }
            if let Some(frame) = frame {
                st.latest_frame = Some(frame);
            }
        })
        .register()
        .map_err(|e| format!("stream register: {e}"))?;

    let format_bytes = build_video_format_pod();
    let format_pod = Pod::from_bytes(&format_bytes).ok_or("invalid format pod bytes")?;
    let meta_bytes = build_cursor_meta_fixed_pod();
    let meta_pod = Pod::from_bytes(&meta_bytes).ok_or("invalid cursor meta pod bytes")?;
    let mut params = [format_pod, meta_pod];

    stream
        .connect(
            Direction::Input,
            Some(node_id),
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(|e| format!("stream.connect: {e}"))?;

    let _quit_attached = quit_rx.attach(mainloop.loop_(), move |_| unsafe {
        pipewire::sys::pw_main_loop_quit(ml_ptr);
    });

    mainloop.run();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn convert_frame_handles_bgrx_stride_and_forces_opaque_alpha() {
        // 2x2 BGRx with stride=12 (4 padding bytes per row).
        let src = vec![
            10, 20, 30, 0, 40, 50, 60, 0, 99, 99, 99, 99, // row 0
            70, 80, 90, 0, 100, 110, 120, 0, 88, 88, 88, 88, // row 1
        ];
        let frame = convert_frame_to_rgba(&src, 2, 2, 12, VideoFormat::BGRx).expect("convert BGRx");
        assert_eq!(
            frame.rgba,
            vec![
                30, 20, 10, 255, 60, 50, 40, 255, 90, 80, 70, 255, 120, 110, 100, 255,
            ]
        );
    }

    #[tokio::test]
    async fn type_chars_with_cancel_stops_between_characters() {
        let cancel = CancellationToken::new();
        let typed = std::sync::Arc::new(Mutex::new(String::new()));
        let typed_c = typed.clone();
        let cancel_c = cancel.clone();
        let err = type_chars_with_cancel("abcdef", &cancel, |ch| {
            let typed_c = typed_c.clone();
            let cancel_c = cancel_c.clone();
            async move {
                typed_c.lock().unwrap().push(ch);
                if ch == 'b' {
                    cancel_c.cancel();
                }
                Ok(())
            }
        })
        .await
        .expect_err("early cancel returns Err");
        assert!(err.to_string().contains("cancelled"), "{err}");
        assert_eq!(&*typed.lock().unwrap(), "ab");
    }

    #[test]
    fn parse_key_combo_preserves_uppercase_shortcuts_and_direct_keysyms() {
        let (mods, key, raw) = parse_key_combo("ctrl+S").expect("ctrl+S");
        assert_eq!(mods, vec![0xffe3, XK_SHIFT_L]);
        assert_eq!(key, 's' as u32);
        assert_eq!(raw, Some('s'));

        let (mods, key, raw) = parse_key_combo("shift+ctrl+S").expect("shift+ctrl+S");
        assert_eq!(mods, vec![XK_SHIFT_L, 0xffe3]);
        assert_eq!(key, 's' as u32);
        assert_eq!(raw, Some('s'));

        let (mods, key, raw) = parse_key_combo("ctrl+@").expect("ctrl+@");
        assert_eq!(mods, vec![0xffe3]);
        assert_eq!(key, 0x0040);
        assert_eq!(raw, Some('@'));

        let (mods, key, raw) = parse_key_combo("+").expect("+");
        assert!(mods.is_empty());
        assert_eq!(key, 0x002b);
        assert_eq!(raw, Some('+'));

        let (mods, key, raw) = parse_key_combo("ctrl++").expect("ctrl++");
        assert_eq!(mods, vec![0xffe3]);
        assert_eq!(key, 0x002b);
        assert_eq!(raw, Some('+'));

        let (mods, key, raw) = parse_key_combo("ctrl + +").expect("ctrl + +");
        assert_eq!(mods, vec![0xffe3]);
        assert_eq!(key, 0x002b);
        assert_eq!(raw, Some('+'));

        assert_eq!(
            parse_key_combo("ctrl+plus").expect("ctrl+plus"),
            (vec![0xffe3], 0x002b, None)
        );
        assert_eq!(
            parse_key_combo("ctrl+equal").expect("ctrl+equal"),
            (vec![0xffe3], 0x003d, None)
        );
        assert_eq!(
            parse_key_combo("ctrl+equals").expect("ctrl+equals"),
            (vec![0xffe3], 0x003d, None)
        );
        assert_eq!(
            parse_key_combo("ctrl+minus").expect("ctrl+minus"),
            (vec![0xffe3], 0x002d, None)
        );
        assert!(parse_key_combo("ctrl+boguskey").is_err());
        assert!(parse_key_combo("ctrl+").is_err());

        // Malformed empty/repeated '+' combos must be rejected.
        for bad in ["++", "+++", "ctrl+++", "+a", "ctrl++a"] {
            assert!(
                parse_key_combo(bad).is_err(),
                "expected malformed combo {bad:?} to error"
            );
        }
    }

    #[test]
    fn resolve_stream_size_and_select_stream_fail_loudly_when_missing() {
        assert_eq!(
            resolve_stream_size(Some((2560, 1440)), Some((1920, 1080))).unwrap(),
            (2560, 1440)
        );
        assert_eq!(
            resolve_stream_size(None, Some((1280, 720))).unwrap(),
            (1280, 720)
        );
        assert_eq!(
            resolve_stream_size(Some((0, 1080)), Some((3840, 2160))).unwrap(),
            (3840, 2160)
        );
        assert!(resolve_stream_size(None, None).is_err());
        assert!(resolve_stream_size(Some((0, 0)), Some((0, 0))).is_err());
        assert!(resolve_stream_size(Some((-1, 100)), None).is_err());

        let streams = [101u32, 202u32];
        assert_eq!(select_stream(&streams, 0).unwrap(), (0, &101u32));
        assert_eq!(select_stream(&streams, 1).unwrap(), (1, &202u32));
        assert!(select_stream(&streams, 2).is_err());
        assert!(select_stream::<u32>(&[], 0).is_err());
    }

    #[tokio::test]
    async fn send_key_combo_orders_ctrl_t_press_and_release_with_delays() {
        let (mods, key, raw) = parse_key_combo("ctrl+t").expect("parse ctrl+t");
        assert_eq!(mods, vec![0xffe3]);
        assert_eq!(key, 't' as u32);
        assert_eq!(raw, Some('t'));

        let hold = Duration::from_millis(16);
        let mod_gap = Duration::from_millis(16);
        let min_delay = Duration::from_millis(10);
        let events = std::sync::Arc::new(Mutex::new(Vec::<(Instant, u32, KeyState)>::new()));
        let ev = events.clone();
        let cancel = CancellationToken::new();
        send_key_events_with_cancel(&cancel, &mods, key, hold, mod_gap, |sym, st| {
            let ev = ev.clone();
            async move {
                ev.lock().unwrap().push((Instant::now(), sym, st));
                Ok(())
            }
        })
        .await
        .expect("ctrl+t sequence");

        let log = events.lock().unwrap().clone();
        let seq: Vec<(u32, KeyState)> = log.iter().map(|(_, s, st)| (*s, *st)).collect();
        assert_eq!(
            seq,
            vec![
                (0xffe3, KeyState::Pressed),
                ('t' as u32, KeyState::Pressed),
                ('t' as u32, KeyState::Released),
                (0xffe3, KeyState::Released),
            ]
        );
        assert!(log[1].0.duration_since(log[0].0) >= min_delay);
        assert!(log[2].0.duration_since(log[1].0) >= min_delay);
        assert!(log[3].0.duration_since(log[2].0) >= min_delay);

        // Modifier is always released even if base key press fails.
        let events_err = std::sync::Arc::new(Mutex::new(Vec::<(u32, KeyState)>::new()));
        let ev_err = events_err.clone();
        let res = send_key_events_with_cancel(
            &cancel,
            &mods,
            key,
            Duration::ZERO,
            Duration::ZERO,
            |sym, st| {
                let ev_err = ev_err.clone();
                async move {
                    ev_err.lock().unwrap().push((sym, st));
                    if sym == 't' as u32 && st == KeyState::Pressed {
                        return Err(GuiBackendError::Input("base press failed".into()));
                    }
                    Ok(())
                }
            },
        )
        .await;
        assert!(res.is_err());
        assert_eq!(
            *events_err.lock().unwrap(),
            vec![
                (0xffe3, KeyState::Pressed),
                ('t' as u32, KeyState::Pressed),
                (0xffe3, KeyState::Released),
            ]
        );
        assert!(parse_key_combo("ctrl+alt+f3").is_err());
        assert!(parse_key_combo("alt+control+F12").is_err());
        assert!(parse_key_combo("ctrl+alt+f1").is_err());
        assert!(parse_key_combo("meta+3").is_ok());
        assert!(parse_key_combo("ctrl+f3").is_ok());
    }

    #[test]
    fn parse_key_combo_maps_standalone_modifiers() {
        assert_eq!(parse_key_combo("meta").unwrap(), (vec![], 0xffeb, None));
        assert_eq!(parse_key_combo("Super").unwrap(), (vec![], 0xffeb, None));
        assert_eq!(parse_key_combo("win").unwrap(), (vec![], 0xffeb, None));
        assert_eq!(parse_key_combo("ctrl").unwrap(), (vec![], 0xffe3, None));
        assert_eq!(parse_key_combo("control").unwrap(), (vec![], 0xffe3, None));
        assert_eq!(parse_key_combo("alt").unwrap(), (vec![], 0xffe9, None));
        assert_eq!(parse_key_combo("shift").unwrap(), (vec![], XK_SHIFT_L, None));
    }

    #[test]
    fn parse_key_combo_maps_modifiers_and_named_keys() {
        let (mods, key, raw) = parse_key_combo("ctrl+shift+l").expect("parse combo");
        assert_eq!(mods, vec![0xffe3, 0xffe1]);
        assert_eq!(key, 'l' as u32);
        assert_eq!(raw, Some('l'));

        let (mods, key, raw) = parse_key_combo("return").expect("parse return");
        assert!(mods.is_empty());
        assert_eq!(key, 0xff0d);
        assert_eq!(raw, None);

        assert!(parse_key_combo("bogusmod+a").is_err());
        assert!(parse_key_combo("").is_err());
    }

    #[test]
    fn normalize_crlf_collapses_windows_newlines() {
        assert_eq!(normalize_crlf("a\r\nb\r\n").as_ref(), "a\nb\n");
        assert_eq!(normalize_crlf("plain\ntext").as_ref(), "plain\ntext");
    }

    #[tokio::test]
    async fn sleep_cancelable_returns_immediately_when_cancelled() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let start = Instant::now();
        let err = sleep_cancelable(&cancel, Duration::from_millis(200), "type cancelled")
            .await
            .expect_err("expected immediate cancel");
        assert!(err.to_string().contains("type cancelled"));
        assert!(
            start.elapsed() < Duration::from_millis(25),
            "sleep did not cancel promptly: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn evdev_button_codes_match_linux_constants() {
        assert_eq!(evdev_button_code(ClickButton::Left), 0x110);
        assert_eq!(evdev_button_code(ClickButton::Right), 0x111);
        assert_eq!(evdev_button_code(ClickButton::Middle), 0x112);
    }

    #[test]
    fn already_registered_error_is_detected() {
        assert!(is_already_registered_error(
            "ZBus Error: org.freedesktop.portal.Error.Failed: Could not register app ID: Connection already associated with an application ID"
        ));
        assert!(!is_already_registered_error("permission denied"));
    }

    #[test]
    fn cursor_pos_at_handles_single_move_chain_unseeded_and_wall_clock_expiry() {
        let t0 = Instant::now();
        let mut st = SharedStreamState {
            latest_cursor: Some(CursorSample {
                pos: (100.0, 100.0),
            }),
            ..SharedStreamState::default()
        };
        assert_eq!(st.cursor_pos_at(t0), Some((100.0, 100.0)));

        // Single seeded move: suppress both from and to endpoints, surface drift, expire on wall clock.
        let t1 = t0 + Duration::from_millis(5);
        st.record_injected_move((400.0, 300.0), t1);
        assert_eq!(st.cursor_pos_at(t1 + Duration::from_millis(15)), None);
        st.latest_cursor = Some(CursorSample {
            pos: (400.0, 300.0),
        });
        assert_eq!(st.cursor_pos_at(t1 + Duration::from_millis(20)), None);
        st.latest_cursor = Some(CursorSample {
            pos: (700.0, 500.0),
        });
        assert_eq!(
            st.cursor_pos_at(t1 + Duration::from_millis(20)),
            Some((700.0, 500.0))
        );
        // Wall-clock expiry with no new frame: even returning near `from` surfaces after grace.
        st.latest_cursor = Some(CursorSample {
            pos: (100.0, 100.0),
        });
        assert_eq!(
            st.cursor_pos_at(t1 + Duration::from_millis(100)),
            Some((100.0, 100.0))
        );
    }

    #[test]
    fn cursor_pos_at_rapid_two_move_chain_suppresses_stale_pre_move_and_surfaces_user_move() {
        let t0 = Instant::now();
        let mut st = SharedStreamState {
            latest_cursor: Some(CursorSample {
                pos: (100.0, 100.0),
            }),
            ..SharedStreamState::default()
        };
        st.record_injected_move((400.0, 300.0), t0 + Duration::from_millis(10));
        st.record_injected_move((500.0, 350.0), t0 + Duration::from_millis(50));

        // Stale pre-move frame (100, 100) stays suppressed while move 1 is inside grace.
        assert_eq!(st.cursor_pos_at(t0 + Duration::from_millis(60)), None);

        // Move 1 and move 2 endpoints also stay suppressed.
        st.latest_cursor = Some(CursorSample {
            pos: (400.0, 300.0),
        });
        assert_eq!(st.cursor_pos_at(t0 + Duration::from_millis(60)), None);
        st.latest_cursor = Some(CursorSample {
            pos: (500.0, 350.0),
        });
        assert_eq!(st.cursor_pos_at(t0 + Duration::from_millis(60)), None);

        // Genuine user move far from all endpoints surfaces immediately.
        st.latest_cursor = Some(CursorSample {
            pos: (900.0, 600.0),
        });
        assert_eq!(
            st.cursor_pos_at(t0 + Duration::from_millis(60)),
            Some((900.0, 600.0))
        );

        // After move 1 expires (t0 + 110ms) but move 2 is still active (expires t0 + 150ms):
        // old `from` (100, 100) surfaces, while move 2 target (500, 350) stays suppressed.
        st.latest_cursor = Some(CursorSample {
            pos: (100.0, 100.0),
        });
        assert_eq!(
            st.cursor_pos_at(t0 + Duration::from_millis(110)),
            Some((100.0, 100.0))
        );
        st.latest_cursor = Some(CursorSample {
            pos: (500.0, 350.0),
        });
        assert_eq!(st.cursor_pos_at(t0 + Duration::from_millis(110)), None);

        // After all moves expire on wall clock with no new frame, (500, 350) surfaces.
        assert_eq!(
            st.cursor_pos_at(t0 + Duration::from_millis(150)),
            Some((500.0, 350.0))
        );
    }

    #[test]
    fn cursor_pos_at_unseeded_first_move_chained_within_grace_stays_suppressed_until_expiry() {
        let t0 = Instant::now();
        let mut st = SharedStreamState::default();
        st.record_injected_move((400.0, 300.0), t0 + Duration::from_millis(10));
        st.record_injected_move((500.0, 350.0), t0 + Duration::from_millis(50));

        // Even a far frame stays suppressed while the initial unseeded `None` is active.
        st.latest_cursor = Some(CursorSample {
            pos: (900.0, 600.0),
        });
        assert_eq!(st.cursor_pos_at(t0 + Duration::from_millis(60)), None);

        // Once the unseeded entry expires at t0 + 110ms (without needing a newer frame), it surfaces.
        assert_eq!(
            st.cursor_pos_at(t0 + Duration::from_millis(110)),
            Some((900.0, 600.0))
        );
    }

    #[test]
    fn record_injected_move_prunes_expired_entries_and_re_seeds_from_latest_cursor() {
        let t0 = Instant::now();
        let mut st = SharedStreamState {
            latest_cursor: Some(CursorSample {
                pos: (100.0, 100.0),
            }),
            ..SharedStreamState::default()
        };
        st.record_injected_move((400.0, 300.0), t0 + Duration::from_millis(10));
        assert_eq!(st.recent_moves.len(), 2);
        assert_eq!(st.recent_moves[0].0, Some((100.0, 100.0)));
        assert_eq!(st.recent_moves[1].0, Some((400.0, 300.0)));

        st.record_injected_move((500.0, 350.0), t0 + Duration::from_millis(75));
        assert_eq!(st.recent_moves.len(), 3);
        assert_eq!(st.recent_moves[2].0, Some((500.0, 350.0)));

        st.latest_cursor = Some(CursorSample {
            pos: (900.0, 600.0),
        });
        st.record_injected_move((600.0, 400.0), t0 + Duration::from_millis(260));
        assert_eq!(st.recent_moves.len(), 2);
        assert_eq!(st.recent_moves[0].0, Some((900.0, 600.0)));
        assert_eq!(st.recent_moves[1].0, Some((600.0, 400.0)));
    }

    #[tokio::test]
    async fn send_discrete_scroll_ticks_emits_unit_steps_per_axis() {
        let cancel = CancellationToken::new();
        let emitted = std::sync::Arc::new(Mutex::new(Vec::<(Axis, i32)>::new()));
        let em = emitted.clone();
        send_discrete_scroll_ticks(&cancel, -2, 3, |axis, step| {
            let em = em.clone();
            async move {
                em.lock().unwrap().push((axis, step));
                Ok(())
            }
        })
        .await
        .expect("scroll ticks");

        assert_eq!(
            *emitted.lock().unwrap(),
            vec![
                (Axis::Vertical, 1),
                (Axis::Vertical, 1),
                (Axis::Vertical, 1),
                (Axis::Horizontal, -1),
                (Axis::Horizontal, -1),
            ]
        );

        let zero_emitted = std::sync::Arc::new(Mutex::new(Vec::<(Axis, i32)>::new()));
        let ze = zero_emitted.clone();
        send_discrete_scroll_ticks(&cancel, 0, 0, |axis, step| {
            let ze = ze.clone();
            async move {
                ze.lock().unwrap().push((axis, step));
                Ok(())
            }
        })
        .await
        .expect("zero scroll");
        assert!(zero_emitted.lock().unwrap().is_empty());
    }

    #[test]
    fn persist_restore_token_writes_atomically_and_roundtrips() {
        let dir = std::env::temp_dir().join(format!(
            "guild-gui-token-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("gui_restore_token");
        persist_restore_token(&path, "tok_abc123").expect("persist token");
        assert_eq!(read_restore_token(&path).as_deref(), Some("tok_abc123"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_drag_with_cancel_always_releases_button_on_cancel() {
        let cancel = CancellationToken::new();
        let events = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));

        let ev_move = events.clone();
        let ev_btn = events.clone();
        let cancel_btn = cancel.clone();

        let err = run_drag_with_cancel(
            &cancel,
            (10, 20),
            (300, 400),
            Duration::from_millis(200),
            MotionProfile {
                frame_interval: Duration::ZERO,
                ..MotionProfile::for_screen((1920, 1080), None)
            },
            move |x, y| {
                let ev_move = ev_move.clone();
                async move {
                    ev_move.lock().unwrap().push(format!("move:{x},{y}"));
                    Ok(())
                }
            },
            move |state| {
                let ev_btn = ev_btn.clone();
                let cancel_btn = cancel_btn.clone();
                async move {
                    let label = match state {
                        KeyState::Pressed => {
                            cancel_btn.cancel();
                            "press"
                        }
                        KeyState::Released => "release",
                    };
                    ev_btn.lock().unwrap().push(label.to_owned());
                    Ok(())
                }
            },
            |_| false,
        )
        .await
        .expect_err("expected cancel error");
        assert!(err.to_string().contains("cancelled"), "{err}");
        assert_eq!(
            *events.lock().unwrap(),
            vec!["move:10,20", "press", "release"]
        );
    }

    #[tokio::test]
    async fn run_drag_with_cancel_always_releases_button_on_move_error() {
        let cancel = CancellationToken::new();
        let events = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
        let move_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let ev_move = events.clone();
        let mc = move_count.clone();
        let ev_btn = events.clone();

        let err = run_drag_with_cancel(
            &cancel,
            (10, 20),
            (300, 400),
            Duration::from_millis(1),
            MotionProfile {
                frame_interval: Duration::ZERO,
                ..MotionProfile::for_screen((1920, 1080), None)
            },
            move |x, y| {
                let ev_move = ev_move.clone();
                let n = mc.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    ev_move.lock().unwrap().push(format!("move:{x},{y}"));
                    if n == 1 {
                        Err(GuiBackendError::Input("move boom".into()))
                    } else {
                        Ok(())
                    }
                }
            },
            move |state| {
                let ev_btn = ev_btn.clone();
                async move {
                    let label = match state {
                        KeyState::Pressed => "press",
                        KeyState::Released => "release",
                    };
                    ev_btn.lock().unwrap().push(label.to_owned());
                    Ok(())
                }
            },
            |_| false,
        )
        .await
        .expect_err("expected move error");
        assert!(err.to_string().contains("move boom"), "{err}");
        let recorded = events.lock().unwrap().clone();
        assert_eq!(recorded.len(), 4, "{recorded:?}");
        assert_eq!(recorded[0], "move:10,20");
        assert_eq!(recorded[1], "press");
        assert!(recorded[2].starts_with("move:"), "{recorded:?}");
        assert_eq!(recorded[3], "release");
    }

    #[test]
    fn stream_is_healthy_rejects_error_missing_quit_or_exited_thread() {
        assert!(stream_is_healthy(false, true, true));
        assert!(!stream_is_healthy(true, true, true));
        assert!(!stream_is_healthy(false, false, true));
        assert!(!stream_is_healthy(false, true, false));
    }

    #[tokio::test]
    async fn run_drag_with_cancel_before_press_does_not_send_release() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let events = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
        let ev_btn = events.clone();

        let err = run_drag_with_cancel(
            &cancel,
            (10, 20),
            (300, 400),
            Duration::from_millis(50),
            MotionProfile {
                frame_interval: Duration::ZERO,
                ..MotionProfile::for_screen((1920, 1080), None)
            },
            |_x, _y| async { Ok(()) },
            move |state| {
                let ev_btn = ev_btn.clone();
                async move {
                    ev_btn.lock().unwrap().push(format!("{state:?}"));
                    Ok(())
                }
            },
            |_| false,
        )
        .await
        .expect_err("expected cancel error");
        assert!(err.to_string().contains("cancelled"), "{err}");
        assert!(events.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn run_click_with_cancel_during_settle_sends_no_press() {
        let cancel = CancellationToken::new();
        let events = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
        let ev_move = events.clone();
        let ev_btn = events.clone();
        let cancel_move = cancel.clone();

        let err = run_click_with_cancel(
            &cancel,
            (100, 200),
            2,
            Duration::from_millis(200),
            Duration::from_millis(25),
            move |x, y| {
                let ev_move = ev_move.clone();
                let cancel_move = cancel_move.clone();
                async move {
                    ev_move.lock().unwrap().push(format!("move:{x},{y}"));
                    cancel_move.cancel();
                    Ok(())
                }
            },
            move |state| {
                let ev_btn = ev_btn.clone();
                async move {
                    ev_btn.lock().unwrap().push(format!("btn:{state:?}"));
                    Ok(())
                }
            },
        )
        .await
        .expect_err("expected click cancel during settle");
        assert!(err.to_string().contains("cancelled"), "{err}");
        assert_eq!(*events.lock().unwrap(), vec!["move:100,200"]);
    }

    #[tokio::test]
    async fn run_click_with_cancel_during_hold_still_releases_button() {
        let cancel = CancellationToken::new();
        let events = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
        let ev_btn = events.clone();
        let cancel_btn = cancel.clone();

        let err = run_click_with_cancel(
            &cancel,
            (50, 60),
            3,
            Duration::ZERO,
            Duration::from_millis(200),
            |_x, _y| async { Ok(()) },
            move |state| {
                let ev_btn = ev_btn.clone();
                let cancel_btn = cancel_btn.clone();
                async move {
                    let label = match state {
                        KeyState::Pressed => {
                            cancel_btn.cancel();
                            "press"
                        }
                        KeyState::Released => "release",
                    };
                    ev_btn.lock().unwrap().push(label.to_owned());
                    Ok(())
                }
            },
        )
        .await
        .expect_err("expected click cancel during hold");
        assert!(err.to_string().contains("cancelled"), "{err}");
        assert_eq!(*events.lock().unwrap(), vec!["press", "release"]);
    }

    #[tokio::test]
    async fn run_scroll_with_cancel_during_settle_sends_no_tick() {
        let cancel = CancellationToken::new();
        let events = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
        let ev_move = events.clone();
        let ev_tick = events.clone();
        let cancel_move = cancel.clone();

        let err = run_scroll_with_cancel(
            &cancel,
            Some((10, 20)),
            Duration::from_millis(200),
            2,
            3,
            move |x, y| {
                let ev_move = ev_move.clone();
                let cancel_move = cancel_move.clone();
                async move {
                    ev_move.lock().unwrap().push(format!("move:{x},{y}"));
                    cancel_move.cancel();
                    Ok(())
                }
            },
            move |axis, step| {
                let ev_tick = ev_tick.clone();
                async move {
                    ev_tick.lock().unwrap().push(format!("tick:{axis:?}:{step}"));
                    Ok(())
                }
            },
        )
        .await
        .expect_err("expected scroll cancel during settle");
        assert!(err.to_string().contains("cancelled"), "{err}");
        assert_eq!(*events.lock().unwrap(), vec!["move:10,20"]);
    }

    #[tokio::test]
    async fn send_discrete_scroll_ticks_stops_remaining_ticks_on_cancel() {
        let cancel = CancellationToken::new();
        let emitted = std::sync::Arc::new(Mutex::new(Vec::<(Axis, i32)>::new()));
        let em = emitted.clone();
        let cancel_cb = cancel.clone();

        let err = send_discrete_scroll_ticks(&cancel, 3, 5, move |axis, step| {
            let em = em.clone();
            let cancel_cb = cancel_cb.clone();
            async move {
                let mut log = em.lock().unwrap();
                log.push((axis, step));
                if log.len() == 2 {
                    cancel_cb.cancel();
                }
                Ok(())
            }
        })
        .await
        .expect_err("expected scroll cancel");
        assert!(err.to_string().contains("cancelled"), "{err}");
        assert_eq!(
            *emitted.lock().unwrap(),
            vec![(Axis::Vertical, 1), (Axis::Vertical, 1)]
        );
    }

    #[tokio::test]
    async fn send_key_combo_events_stops_pressing_and_releases_mods_on_cancel() {
        // Cancel after first modifier press: second modifier and base key are not pressed,
        // and the first modifier is still released.
        let cancel = CancellationToken::new();
        let events = std::sync::Arc::new(Mutex::new(Vec::<(u32, KeyState)>::new()));
        let ev = events.clone();
        let cancel_cb = cancel.clone();
        let err = send_key_events_with_cancel(
            &cancel,
            &[0xffe3, XK_SHIFT_L],
            't' as u32,
            Duration::from_millis(200),
            Duration::from_millis(200),
            move |sym, st| {
                let ev = ev.clone();
                let cancel_cb = cancel_cb.clone();
                async move {
                    ev.lock().unwrap().push((sym, st));
                    if sym == 0xffe3 && st == KeyState::Pressed {
                        cancel_cb.cancel();
                    }
                    Ok(())
                }
            },
        )
        .await
        .expect_err("expected key cancel after first modifier");
        assert!(err.to_string().contains("cancelled"), "{err}");
        assert_eq!(
            *events.lock().unwrap(),
            vec![(0xffe3, KeyState::Pressed), (0xffe3, KeyState::Released)]
        );

        // Cancel during base key hold: base key AND modifiers are released in reverse order.
        let cancel2 = CancellationToken::new();
        let events2 = std::sync::Arc::new(Mutex::new(Vec::<(u32, KeyState)>::new()));
        let ev2 = events2.clone();
        let cancel_cb2 = cancel2.clone();
        let err2 = send_key_events_with_cancel(
            &cancel2,
            &[0xffe3, XK_SHIFT_L],
            't' as u32,
            Duration::from_millis(200),
            Duration::ZERO,
            move |sym, st| {
                let ev2 = ev2.clone();
                let cancel_cb2 = cancel_cb2.clone();
                async move {
                    ev2.lock().unwrap().push((sym, st));
                    if sym == 't' as u32 && st == KeyState::Pressed {
                        cancel_cb2.cancel();
                    }
                    Ok(())
                }
            },
        )
        .await
        .expect_err("expected key cancel during base hold");
        assert!(err2.to_string().contains("cancelled"), "{err2}");
        assert_eq!(
            *events2.lock().unwrap(),
            vec![
                (0xffe3, KeyState::Pressed),
                (XK_SHIFT_L, KeyState::Pressed),
                ('t' as u32, KeyState::Pressed),
                ('t' as u32, KeyState::Released),
                (XK_SHIFT_L, KeyState::Released),
                (0xffe3, KeyState::Released),
            ]
        );
    }

    #[tokio::test]
    async fn run_drag_with_cancel_interpolates_held_motion_and_ends_exactly() {
        let cancel = CancellationToken::new();
        let moves = Arc::new(Mutex::new(Vec::<(i32, i32)>::new()));
        let btns = Arc::new(Mutex::new(Vec::<KeyState>::new()));

        let moves_cb = moves.clone();
        let btns_cb = btns.clone();
        run_drag_with_cancel(
            &cancel,
            (500, 265),
            (545, 165),
            Duration::ZERO,
            MotionProfile {
                frame_interval: Duration::ZERO,
                ..MotionProfile::for_screen((1920, 1080), None)
            },
            move |x, y| {
                let moves_cb = moves_cb.clone();
                async move {
                    moves_cb.lock().unwrap().push((x, y));
                    Ok(())
                }
            },
            move |state| {
                let btns_cb = btns_cb.clone();
                async move {
                    btns_cb.lock().unwrap().push(state);
                    Ok(())
                }
            },
            |_| false,
        )
        .await
        .expect("drag should succeed");

        let path = moves.lock().unwrap().clone();
        assert_eq!(path.first().copied(), Some((500, 265)));
        assert_eq!(path.last().copied(), Some((545, 165)));
        assert!(path.len() > 10, "expected dense drag path, got {path:?}");
        assert_eq!(*btns.lock().unwrap(), vec![KeyState::Pressed, KeyState::Released]);

        // Under halfway lag smoothing (next = 0.5 * prev + 0.5 * target),
        // the smoothed endpoint must stay within a few pixels of the target.
        let mut sx = path[0].0 as f64;
        let mut sy = path[0].1 as f64;
        for (x, y) in &path[1..] {
            sx = 0.5 * sx + 0.5 * (*x as f64);
            sy = 0.5 * sy + 0.5 * (*y as f64);
        }
        let err_px = ((sx - 545.0).powi(2) + (sy - 165.0).powi(2)).sqrt();
        assert!(err_px <= 7.0, "smoothed endpoint lag too large: {err_px:.2}px");
    }

    #[tokio::test]
    async fn run_drag_with_cancel_short_drag_sends_start_and_end_only() {
        let cancel = CancellationToken::new();
        let moves = Arc::new(Mutex::new(Vec::<(i32, i32)>::new()));
        let moves_cb = moves.clone();
        run_drag_with_cancel(
            &cancel,
            (10, 10),
            (14, 13),
            Duration::ZERO,
            MotionProfile {
                frame_interval: Duration::ZERO,
                ..MotionProfile::for_screen((1920, 1080), None)
            },
            move |x, y| {
                let moves_cb = moves_cb.clone();
                async move {
                    moves_cb.lock().unwrap().push((x, y));
                    Ok(())
                }
            },
            |_state| async { Ok(()) },
            |_| false,
        )
        .await
        .expect("short drag should succeed");

        assert_eq!(*moves.lock().unwrap(), vec![(10, 10), (14, 13)]);
    }

    #[tokio::test]
    async fn run_drag_with_cancel_aborts_mid_drag_on_cursor_drift_and_releases() {
        let cancel = CancellationToken::new();
        let moves = Arc::new(Mutex::new(Vec::<(i32, i32)>::new()));
        let btns = Arc::new(Mutex::new(Vec::<KeyState>::new()));
        let checks = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let moves_cb = moves.clone();
        let btns_cb = btns.clone();
        let checks_cb = checks.clone();
        let err = run_drag_with_cancel(
            &cancel,
            (100, 100),
            (400, 100),
            Duration::ZERO,
            MotionProfile {
                frame_interval: Duration::ZERO,
                ..MotionProfile::for_screen((1920, 1080), None)
            },
            move |x, y| {
                let moves_cb = moves_cb.clone();
                async move {
                    moves_cb.lock().unwrap().push((x, y));
                    Ok(())
                }
            },
            move |state| {
                let btns_cb = btns_cb.clone();
                async move {
                    btns_cb.lock().unwrap().push(state);
                    Ok(())
                }
            },
            move |_expected| checks_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 3,
        )
        .await
        .expect_err("mid-drag drift should abort");

        assert!(
            matches!(&err, GuiBackendError::Input(msg) if msg.starts_with(MANUAL_MOUSE_MOVE_ERR_PREFIX)),
            "{err}"
        );
        assert_eq!(*btns.lock().unwrap(), vec![KeyState::Pressed, KeyState::Released]);
        assert!(moves.lock().unwrap().len() < 10, "should stop early on drift");
    }

    #[test]
    fn expand_timeline_events_interpolates_held_moves_only() {
        use crate::eis_input::ActorTimelineOp;
        use crate::hands::{TimelineEvent, TimelineOp};

        let events = vec![
            // Out of order on purpose to verify stable sort happens before interpolation.
            TimelineEvent {
                at_ms: 120,
                op: TimelineOp::PointerMove { x: 690, y: 265 },
            },
            TimelineEvent {
                at_ms: 0,
                op: TimelineOp::PointerMove { x: 640, y: 255 },
            },
            // Unheld jump before press must stay uninterpolated.
            TimelineEvent {
                at_ms: 50,
                op: TimelineOp::PointerDown {
                    x: 640,
                    y: 255,
                    button: ClickButton::Left,
                },
            },
            // Zero-duration jump while held must not invent intermediate timestamps.
            TimelineEvent {
                at_ms: 120,
                op: TimelineOp::PointerMove { x: 740, y: 265 },
            },
            // Held move into pointer_up interpolates smoothly across [120, 200].
            TimelineEvent {
                at_ms: 200,
                op: TimelineOp::PointerUp {
                    x: 740,
                    y: 325,
                    button: ClickButton::Left,
                },
            },
        ];

        let expanded = expand_timeline_events(&events, (1280, 720), |_| Ok(vec![30]))
            .expect("expand should succeed");
        let motion_times: Vec<(u64, f64, f64)> = expanded
            .iter()
            .filter_map(|e| match e.op {
                ActorTimelineOp::MotionAbsolute { x, y } => Some((e.at.as_millis() as u64, x, y)),
                _ => None,
            })
            .collect();

        // Check timestamps stay non-decreasing.
        for pair in motion_times.windows(2) {
            assert!(pair[0].0 <= pair[1].0, "timestamps out of order: {pair:?}");
        }
        // Held move [50, 120] produced intermediate samples strictly between 50 and 120.
        let seg1: Vec<_> = motion_times.iter().filter(|(t, _, _)| *t > 50 && *t < 120).collect();
        assert!(!seg1.is_empty(), "expected held samples in (50, 120), got {motion_times:?}");
        // Held move into pointer_up [120, 200] produced intermediate samples strictly between 120 and 200.
        let seg2: Vec<_> = motion_times.iter().filter(|(t, _, _)| *t > 120 && *t < 200).collect();
        assert!(!seg2.is_empty(), "expected held samples in (120, 200), got {motion_times:?}");
        // Unheld interval (0, 50) has zero interpolated samples.
        let unheld: Vec<_> = motion_times.iter().filter(|(t, _, _)| *t > 0 && *t < 50).collect();
        assert!(unheld.is_empty(), "unheld interval must not interpolate: {unheld:?}");
        // Exact final position preserved.
        assert_eq!(motion_times.last().copied(), Some((200, 740.0, 325.0)));

        // Sparse 15-point circle from w-54c32790 converges cleanly under halfway smoothing.
        let circle = vec![
            TimelineEvent { at_ms: 0, op: TimelineOp::PointerMove { x: 640, y: 255 } },
            TimelineEvent { at_ms: 50, op: TimelineOp::PointerDown { x: 640, y: 255, button: ClickButton::Left } },
            TimelineEvent { at_ms: 120, op: TimelineOp::PointerMove { x: 690, y: 265 } },
            TimelineEvent { at_ms: 190, op: TimelineOp::PointerMove { x: 735, y: 300 } },
            TimelineEvent { at_ms: 260, op: TimelineOp::PointerMove { x: 765, y: 350 } },
            TimelineEvent { at_ms: 330, op: TimelineOp::PointerMove { x: 770, y: 405 } },
            TimelineEvent { at_ms: 400, op: TimelineOp::PointerMove { x: 740, y: 465 } },
            TimelineEvent { at_ms: 470, op: TimelineOp::PointerMove { x: 690, y: 500 } },
            TimelineEvent { at_ms: 540, op: TimelineOp::PointerMove { x: 640, y: 515 } },
            TimelineEvent { at_ms: 610, op: TimelineOp::PointerMove { x: 590, y: 500 } },
            TimelineEvent { at_ms: 680, op: TimelineOp::PointerMove { x: 540, y: 465 } },
            TimelineEvent { at_ms: 750, op: TimelineOp::PointerMove { x: 515, y: 405 } },
            TimelineEvent { at_ms: 820, op: TimelineOp::PointerMove { x: 515, y: 350 } },
            TimelineEvent { at_ms: 890, op: TimelineOp::PointerMove { x: 545, y: 300 } },
            TimelineEvent { at_ms: 960, op: TimelineOp::PointerMove { x: 590, y: 265 } },
            TimelineEvent { at_ms: 1030, op: TimelineOp::PointerMove { x: 640, y: 255 } },
            TimelineEvent { at_ms: 1100, op: TimelineOp::PointerUp { x: 640, y: 255, button: ClickButton::Left } },
        ];
        let expanded_circle = expand_timeline_events(&circle, (1280, 720), |_| Ok(vec![30]))
            .expect("circle expand should succeed");
        let pts: Vec<(f64, f64)> = expanded_circle
            .iter()
            .filter_map(|e| match e.op {
                ActorTimelineOp::MotionAbsolute { x, y } => Some((x, y)),
                _ => None,
            })
            .collect();
        let (mut sx, mut sy) = pts[0];
        for &(x, y) in &pts[1..] {
            sx = 0.5 * sx + 0.5 * x;
            sy = 0.5 * sy + 0.5 * y;
        }
        let end_err = ((sx - 640.0).powi(2) + (sy - 255.0).powi(2)).sqrt();
        assert!(end_err <= 6.5, "circle endpoint error too large: {end_err:.2}px");
    }

    #[test]
    fn expand_timeline_events_interpolates_during_pointer_tap_and_respects_budget() {
        use crate::eis_input::ActorTimelineOp;
        use crate::hands::{TimelineEvent, TimelineOp};

        let events = vec![
            TimelineEvent {
                at_ms: 0,
                op: TimelineOp::PointerTap {
                    x: 100,
                    y: 100,
                    button: ClickButton::Left,
                    hold_ms: 200,
                },
            },
            TimelineEvent {
                at_ms: 100,
                op: TimelineOp::PointerMove { x: 220, y: 100 },
            },
        ];
        let expanded = expand_timeline_events(&events, (1280, 720), |_| Ok(vec![30]))
            .expect("tap expand should succeed");
        let mid: Vec<_> = expanded
            .iter()
            .filter(|e| {
                matches!(e.op, ActorTimelineOp::MotionAbsolute { .. })
                    && e.at.as_millis() > 0
                    && e.at.as_millis() < 100
            })
            .collect();
        assert!(!mid.is_empty(), "expected motion samples during pointer_tap hold");

        // Large sparse timeline must never exceed MAX_EXPANDED_TIMELINE_EVENTS.
        let mut huge = Vec::new();
        huge.push(TimelineEvent {
            at_ms: 0,
            op: TimelineOp::PointerDown {
                x: 0,
                y: 0,
                button: ClickButton::Left,
            },
        });
        for i in 1..=200 {
            huge.push(TimelineEvent {
                at_ms: i * 100,
                op: TimelineOp::PointerMove {
                    x: if i % 2 == 0 { 0 } else { 1200 },
                    y: 300,
                },
            });
        }
        let expanded_huge = expand_timeline_events(&huge, (1280, 720), |_| Ok(vec![30]))
            .expect("budget cap should avoid overflowing expanded timeline");
        assert!(expanded_huge.len() <= MAX_EXPANDED_TIMELINE_EVENTS);
    }
}
