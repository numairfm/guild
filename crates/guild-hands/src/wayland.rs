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
use crate::hands::{BackendOp, ClickButton, GuiBackend, GuiBackendError, ResolvedAction};

const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(3);
const FIRST_FRAME_POLL: Duration = Duration::from_millis(20);
const CLICK_HOLD_DELAY: Duration = Duration::from_millis(25);
const KEY_HOLD_DELAY: Duration = Duration::from_millis(10);
const KEY_INTER_GAP_DELAY: Duration = Duration::from_millis(10);
const POINTER_MOVE_SETTLE_DELAY: Duration = Duration::from_millis(40);
const DRAG_SETTLE_DELAY: Duration = POINTER_MOVE_SETTLE_DELAY;
const CURSOR_POST_INJECT_GRACE: Duration = Duration::from_millis(100);
const XK_SHIFT_L: i32 = 0xffe1;

// Linux evdev button codes required by org.freedesktop.portal.RemoteDesktop.NotifyPointerButton.
const BTN_LEFT: i32 = 0x110;
const BTN_RIGHT: i32 = 0x111;
const BTN_MIDDLE: i32 = 0x112;

#[derive(Debug, Clone, Copy, PartialEq)]
struct CursorSample {
    pos: (f64, f64),
    at: Instant,
}

#[derive(Default)]
struct SharedStreamState {
    latest_frame: Option<RawFrame>,
    negotiated_size: Option<(u32, u32)>,
    latest_cursor: Option<CursorSample>,
    last_injected_at: Option<Instant>,
    error: Option<String>,
}

pub struct WaylandPortalBackend {
    rd: RemoteDesktop,
    session: Arc<Session<RemoteDesktop>>,
    stream_node_id: u32,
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

            let pw_fd = sc
                .open_pipe_wire_remote(&session, Default::default())
                .await
                .map_err(|err| {
                    GuiBackendError::Capture(format!("open_pipe_wire_remote failed: {err}"))
                })?;

            let shared = Arc::new(Mutex::new(SharedStreamState::default()));
            let (quit_tx, quit_rx) = pipewire::channel::channel::<()>();
            let shared_pw = Arc::clone(&shared);
            let pw_thread = std::thread::Builder::new()
                .name("avalanche-gui-pw".into())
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
                    let _ = quit_tx.send(());
                    let _ = pw_thread.join();
                    return Err(err);
                }
            };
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

            Ok((stream_node_id, logical_size, shared, quit_tx, pw_thread))
        }
        .await;

        let (stream_node_id, logical_size, shared, quit_tx, pw_thread) = match init_res {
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
            rd,
            session,
            stream_node_id,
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
        stream_is_healthy(has_err, has_quit_tx, thread_alive)
    }

    pub async fn close(self) {
        self.stop_pipewire();
        if let Err(err) = self.session.close().await {
            tracing::debug!(error = %err, "failed to close RemoteDesktop portal session cleanly");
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

    fn mark_injected(&self) {
        let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        st.last_injected_at = Some(Instant::now());
    }

    async fn move_pointer_abs(&self, x: i32, y: i32) -> Result<(), GuiBackendError> {
        let max_x = self.screen_size.0.saturating_sub(1) as f64;
        let max_y = self.screen_size.1.saturating_sub(1) as f64;
        let cx = (x as f64).clamp(0.0, max_x);
        let cy = (y as f64).clamp(0.0, max_y);
        self.mark_injected();
        self.rd
            .notify_pointer_motion_absolute(
                &self.session,
                self.stream_node_id,
                cx,
                cy,
                Default::default(),
            )
            .await
            .map_err(|err| GuiBackendError::Input(format!("pointer motion failed: {err}")))
    }

    async fn send_keysym_state(
        &self,
        keysym: i32,
        state: KeyState,
    ) -> Result<(), ashpd::Error> {
        self.rd
            .notify_keyboard_keysym(&self.session, keysym, state, Default::default())
            .await
    }
}

impl Drop for WaylandPortalBackend {
    fn drop(&mut self) {
        self.stop_pipewire();
    }
}

impl GuiBackend for WaylandPortalBackend {
    fn screen_size(&self) -> (u32, u32) {
        self.screen_size
    }

    fn capture_frame<'a>(&'a self) -> BoxFuture<'a, Result<RawFrame, GuiBackendError>> {
        Box::pin(async move {
            let deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
            loop {
                {
                    let st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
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
        })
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
        let sample = st.latest_cursor?;
        if cursor_sample_is_fresh(sample.at, st.last_injected_at) {
            Some(sample.pos)
        } else {
            None
        }
    }
}

impl WaylandPortalBackend {
    async fn execute_type_chunk_impl(
        &self,
        chunk: &str,
        cancel: &CancellationToken,
    ) -> Result<(), GuiBackendError> {
        type_chars_with_cancel(chunk, cancel, |ch| async move {
            let Some((needs_shift, keysym)) = decompose_ascii_shift(ch) else {
                tracing::debug!(?ch, "skipping unmappable character in type chunk");
                return Ok(());
            };
            send_typed_keysym(
                needs_shift,
                keysym,
                KEY_HOLD_DELAY,
                KEY_INTER_GAP_DELAY,
                |sym, state| async move {
                    self.send_keysym_state(sym, state).await.map_err(|err| {
                        let kind = match state {
                            KeyState::Pressed => "press",
                            KeyState::Released => "release",
                        };
                        GuiBackendError::Input(format!("keysym {kind} failed: {err}"))
                    })
                },
            )
            .await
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
                    let code = evdev_button_code(*button);
                    run_click_with_cancel(
                        cancel,
                        (*x, *y),
                        *count,
                        POINTER_MOVE_SETTLE_DELAY,
                        CLICK_HOLD_DELAY,
                        |px, py| self.move_pointer_abs(px, py),
                        |state| async move {
                            if matches!(state, KeyState::Pressed) {
                                self.mark_injected();
                            }
                            self.rd
                                .notify_pointer_button(
                                    &self.session,
                                    code,
                                    state,
                                    Default::default(),
                                )
                                .await
                                .map_err(|err| {
                                    let kind = match state {
                                        KeyState::Pressed => "press",
                                        KeyState::Released => "release",
                                    };
                                    GuiBackendError::Input(format!("button {kind} failed: {err}"))
                                })
                        },
                    )
                    .await
                }
                ResolvedAction::Move { x, y } => self.move_pointer_abs(*x, *y).await,
                ResolvedAction::Drag { x1, y1, x2, y2 } => {
                    run_drag_with_cancel(
                        cancel,
                        (*x1, *y1),
                        (*x2, *y2),
                        DRAG_SETTLE_DELAY,
                        |x, y| self.move_pointer_abs(x, y),
                        |state| async move {
                            if matches!(state, KeyState::Pressed) {
                                self.mark_injected();
                            }
                            self.rd
                                .notify_pointer_button(
                                    &self.session,
                                    BTN_LEFT,
                                    state,
                                    Default::default(),
                                )
                                .await
                                .map_err(|err| {
                                    let kind = match state {
                                        KeyState::Pressed => "press",
                                        KeyState::Released => "release",
                                    };
                                    GuiBackendError::Input(format!("drag {kind} failed: {err}"))
                                })
                        },
                    )
                    .await
                }
                ResolvedAction::Key { combo } => {
                    let (mods, key) = parse_key_combo(combo)?;
                    tracing::debug!(combo = %combo, ?mods, key, "sending key combo");
                    send_key_combo_events(
                        cancel,
                        &mods,
                        key,
                        KEY_HOLD_DELAY,
                        KEY_INTER_GAP_DELAY,
                        |sym, state| async move {
                            self.send_keysym_state(sym, state).await.map_err(|err| {
                                let kind = match state {
                                    KeyState::Pressed => "press",
                                    KeyState::Released => "release",
                                };
                                GuiBackendError::Input(format!("keysym {kind} failed: {err}"))
                            })
                        },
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
                            self.rd
                                .notify_pointer_axis_discrete(
                                    &self.session,
                                    axis,
                                    step,
                                    Default::default(),
                                )
                                .await
                                .map_err(|err| {
                                    let dir = match axis {
                                        Axis::Vertical => "vertical",
                                        Axis::Horizontal => "horizontal",
                                    };
                                    GuiBackendError::Input(format!("{dir} scroll failed: {err}"))
                                })
                        },
                    )
                    .await
                }
                ResolvedAction::Wait { ms } => run_wait_with_cancel(*ms, cancel).await,
            }
    }
}

fn is_already_registered_error(msg: &str) -> bool {
    msg.contains("Connection already associated with an application ID")
}

fn stream_is_healthy(has_error: bool, has_quit_tx: bool, thread_alive: bool) -> bool {
    !has_error && has_quit_tx && thread_alive
}

async fn run_wait_with_cancel(ms: u64, cancel: &CancellationToken) -> Result<(), GuiBackendError> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(GuiBackendError::Input("wait cancelled".into())),
        _ = tokio::time::sleep(Duration::from_millis(ms)) => Ok(()),
    }
}

async fn run_drag_with_cancel<Move, MoveFut, Btn, BtnFut>(
    cancel: &CancellationToken,
    start: (i32, i32),
    end: (i32, i32),
    settle_delay: Duration,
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

    let drag_res = async {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(GuiBackendError::Input("drag cancelled".into())),
            _ = tokio::time::sleep(settle_delay) => {}
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(GuiBackendError::Input("drag cancelled".into())),
            res = move_to(end.0, end.1) => res?,
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(GuiBackendError::Input("drag cancelled".into())),
            _ = tokio::time::sleep(settle_delay) => {}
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

fn cursor_sample_is_fresh(sample_at: Instant, last_injected_at: Option<Instant>) -> bool {
    match last_injected_at {
        None => true,
        Some(injected) => sample_at
            .checked_duration_since(injected)
            .is_some_and(|elapsed| elapsed >= CURSOR_POST_INJECT_GRACE),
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

fn decompose_ascii_shift(ch: char) -> Option<(bool, i32)> {
    if ch.is_ascii_uppercase() {
        return Some((true, ch.to_ascii_lowercase() as i32));
    }
    let shifted_base = match ch {
        '!' => Some('1'),
        '@' => Some('2'),
        '#' => Some('3'),
        '$' => Some('4'),
        '%' => Some('5'),
        '^' => Some('6'),
        '&' => Some('7'),
        '*' => Some('8'),
        '(' => Some('9'),
        ')' => Some('0'),
        '_' => Some('-'),
        '+' => Some('='),
        '{' => Some('['),
        '}' => Some(']'),
        '|' => Some('\\'),
        ':' => Some(';'),
        '"' => Some('\''),
        '<' => Some(','),
        '>' => Some('.'),
        '?' => Some('/'),
        '~' => Some('`'),
        _ => None,
    };
    if let Some(base) = shifted_base {
        return Some((true, base as i32));
    }
    char_to_keysym(ch).map(|sym| (false, sym))
}

async fn send_key_combo_events<F, Fut>(
    cancel: &CancellationToken,
    mods: &[i32],
    key: i32,
    hold: Duration,
    mod_gap: Duration,
    mut send: F,
) -> Result<(), GuiBackendError>
where
    F: FnMut(i32, KeyState) -> Fut,
    Fut: std::future::Future<Output = Result<(), GuiBackendError>>,
{
    let mut pressed_mods = Vec::with_capacity(mods.len());
    let mut key_res = Ok(());
    for &m in mods {
        if cancel.is_cancelled() {
            key_res = Err(GuiBackendError::Input("key cancelled".into()));
            break;
        }
        match send(m, KeyState::Pressed).await {
            Ok(()) => {
                pressed_mods.push(m);
                if !mod_gap.is_zero() {
                    let cancelled = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => true,
                        _ = tokio::time::sleep(mod_gap) => false,
                    };
                    if cancelled {
                        key_res = Err(GuiBackendError::Input("key cancelled".into()));
                        break;
                    }
                }
            }
            Err(err) => {
                key_res = Err(err);
                break;
            }
        }
    }
    if key_res.is_ok() {
        if cancel.is_cancelled() {
            key_res = Err(GuiBackendError::Input("key cancelled".into()));
        } else {
            key_res = async {
                send(key, KeyState::Pressed).await?;
                let hold_res = if !hold.is_zero() {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => Err(GuiBackendError::Input("key cancelled".into())),
                        _ = tokio::time::sleep(hold) => Ok(()),
                    }
                } else {
                    Ok(())
                };
                // Unconditionally release the base key even when cancelled during hold.
                let rel_res = send(key, KeyState::Released).await;
                match (hold_res, rel_res) {
                    (Ok(()), Ok(())) => Ok(()),
                    (Err(h), Ok(())) => Err(h),
                    (Ok(()), Err(r)) => Err(r),
                    (Err(h), Err(r)) => Err(GuiBackendError::Input(format!("{h}; {r}"))),
                }
            }
            .await;
        }
    }
    if !pressed_mods.is_empty() && key_res.is_ok() && !mod_gap.is_zero() {
        let cancelled = tokio::select! {
            biased;
            _ = cancel.cancelled() => true,
            _ = tokio::time::sleep(mod_gap) => false,
        };
        if cancelled {
            key_res = Err(GuiBackendError::Input("key cancelled".into()));
        }
    }
    let mut release_err = None;
    for &m in pressed_mods.iter().rev() {
        if let Err(err) = send(m, KeyState::Released).await
            && release_err.is_none()
        {
            release_err = Some(err);
        }
    }
    match (key_res, release_err) {
        (Ok(()), None) => Ok(()),
        (Ok(()), Some(err)) => Err(err),
        (Err(tap_err), None) => Err(tap_err),
        (Err(tap_err), Some(rel_err)) => {
            tracing::error!(
                key_error = %tap_err,
                modifier_release_error = %rel_err,
                "failed to release modifier after key combo failure"
            );
            Err(GuiBackendError::Input(format!("{tap_err}; {rel_err}")))
        }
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

async fn send_typed_keysym<F, Fut>(
    needs_shift: bool,
    keysym: i32,
    hold: Duration,
    gap: Duration,
    mut send: F,
) -> Result<(), GuiBackendError>
where
    F: FnMut(i32, KeyState) -> Fut,
    Fut: std::future::Future<Output = Result<(), GuiBackendError>>,
{
    if needs_shift {
        send(XK_SHIFT_L, KeyState::Pressed).await?;
        if !gap.is_zero() {
            tokio::time::sleep(gap).await;
        }
    }
    let tap_res = async {
        send(keysym, KeyState::Pressed).await?;
        if !hold.is_zero() {
            tokio::time::sleep(hold).await;
        }
        send(keysym, KeyState::Released).await
    }
    .await;
    let shift_rel = if needs_shift {
        if tap_res.is_ok() && !gap.is_zero() {
            tokio::time::sleep(gap).await;
        }
        send(XK_SHIFT_L, KeyState::Released).await
    } else {
        Ok(())
    };
    let res = match (tap_res, shift_rel) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(tap_err), Ok(())) => Err(tap_err),
        (Ok(()), Err(rel_err)) => Err(rel_err),
        (Err(tap_err), Err(rel_err)) => {
            tracing::error!(
                tap_error = %tap_err,
                shift_release_error = %rel_err,
                "failed to release Shift_L after key tap failure"
            );
            Err(GuiBackendError::Input(format!("{tap_err}; {rel_err}")))
        }
    };
    if !gap.is_zero() {
        tokio::time::sleep(gap).await;
    }
    res
}

fn char_to_keysym(ch: char) -> Option<i32> {
    match ch {
        '\n' | '\r' => Some(0xff0d), // XK_Return
        '\t' => Some(0xff09),        // XK_Tab
        '\u{0008}' => Some(0xff08),  // XK_BackSpace
        ' '..='~' => Some(ch as i32),
        '\u{00a0}'..='\u{00ff}' => Some(ch as i32),
        c if (c as u32) >= 0x100 => Some((0x0100_0000 | (c as u32)) as i32),
        _ => None,
    }
}

fn named_key_to_keysym(name: &str) -> Option<i32> {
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

fn modifier_keysym(name: &str) -> Option<i32> {
    match name.trim().to_ascii_lowercase().as_str() {
        "ctrl" | "control" => Some(0xffe3),        // XK_Control_L
        "shift" => Some(XK_SHIFT_L),               // XK_Shift_L
        "alt" => Some(0xffe9),                     // XK_Alt_L
        "super" | "meta" | "win" => Some(0xffeb),  // XK_Super_L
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

fn parse_key_combo(combo: &str) -> Result<(Vec<i32>, i32), GuiBackendError> {
    let trimmed = combo.trim();
    if trimmed.is_empty() {
        return Err(GuiBackendError::Input("empty key combo".into()));
    }

    let (mods_str, main_raw) = if trimmed == "+" {
        ("", "+")
    } else if let Some(prefix) = trimmed.strip_suffix('+') {
        let prefix = prefix.trim_end();
        if let Some(rest) = prefix.strip_suffix('+') {
            (rest, "+")
        } else {
            return Err(GuiBackendError::Input(format!(
                "empty key in combo '{combo}'"
            )));
        }
    } else if let Some((mods, last)) = trimmed.rsplit_once('+') {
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
    for raw in mods_str.split('+').map(str::trim).filter(|s| !s.is_empty()) {
        let sym = modifier_keysym(raw).ok_or_else(|| {
            GuiBackendError::Input(format!("unknown modifier '{raw}' in combo '{combo}'"))
        })?;
        mods.push(sym);
    }

    let mut chars = main_raw.chars();
    let key = match (chars.next(), chars.next()) {
        (Some(ch), None) => {
            let (needs_shift, base_sym) = decompose_ascii_shift(ch).ok_or_else(|| {
                GuiBackendError::Input(format!("unknown key '{main_raw}' in combo '{combo}'"))
            })?;
            if needs_shift && !mods.contains(&XK_SHIFT_L) {
                mods.push(XK_SHIFT_L);
            }
            base_sym
        }
        _ if main_raw.eq_ignore_ascii_case("plus") => {
            if !mods.contains(&XK_SHIFT_L) {
                mods.push(XK_SHIFT_L);
            }
            '=' as i32
        }
        _ => named_key_to_keysym(main_raw).ok_or_else(|| {
            GuiBackendError::Input(format!("unknown key '{main_raw}' in combo '{combo}'"))
        })?,
    };
    if mods.contains(&0xffe3) && mods.contains(&0xffe9) && (0xffbe..=0xffc9).contains(&key) {
        return Err(GuiBackendError::Input(format!(
            "blocked virtual-terminal switch combo '{combo}'"
        )));
    }
    Ok((mods, key))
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
        "avalanche-gui-worker",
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
            let now = Instant::now();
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
                st.latest_cursor = Some(CursorSample { pos, at: now });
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

    #[test]
    fn decompose_ascii_shift_handles_uppercase_symbols_and_passthrough() {
        assert_eq!(decompose_ascii_shift('A'), Some((true, 'a' as i32)));
        assert_eq!(decompose_ascii_shift('S'), Some((true, 's' as i32)));
        assert_eq!(decompose_ascii_shift('Z'), Some((true, 'z' as i32)));

        let shifted_pairs = [
            ('!', '1'),
            ('@', '2'),
            ('#', '3'),
            ('$', '4'),
            ('%', '5'),
            ('^', '6'),
            ('&', '7'),
            ('*', '8'),
            ('(', '9'),
            (')', '0'),
            ('_', '-'),
            ('+', '='),
            ('{', '['),
            ('}', ']'),
            ('|', '\\'),
            (':', ';'),
            ('"', '\''),
            ('<', ','),
            ('>', '.'),
            ('?', '/'),
            ('~', '`'),
        ];
        for (shifted, base) in shifted_pairs {
            assert_eq!(
                decompose_ascii_shift(shifted),
                Some((true, base as i32)),
                "mismatch for {shifted:?}"
            );
        }

        assert_eq!(decompose_ascii_shift('a'), Some((false, 'a' as i32)));
        assert_eq!(decompose_ascii_shift('m'), Some((false, 'm' as i32)));
        assert_eq!(decompose_ascii_shift('0'), Some((false, '0' as i32)));
        assert_eq!(decompose_ascii_shift(' '), Some((false, ' ' as i32)));
        assert_eq!(decompose_ascii_shift('\n'), Some((false, 0xff0d)));
        assert_eq!(decompose_ascii_shift('\t'), Some((false, 0xff09)));
        assert_eq!(decompose_ascii_shift('\u{0001}'), None);
    }

    #[tokio::test]
    async fn send_typed_keysym_wraps_shift_and_releases_on_error() {
        let events = std::sync::Arc::new(Mutex::new(Vec::<(i32, KeyState)>::new()));

        // Shifted character presses Shift, taps base key, releases Shift.
        let ev = events.clone();
        send_typed_keysym(true, 's' as i32, Duration::ZERO, Duration::ZERO, |sym, st| {
            let ev = ev.clone();
            async move {
                ev.lock().unwrap().push((sym, st));
                Ok(())
            }
        })
        .await
        .expect("shifted tap");
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                (XK_SHIFT_L, KeyState::Pressed),
                ('s' as i32, KeyState::Pressed),
                ('s' as i32, KeyState::Released),
                (XK_SHIFT_L, KeyState::Released),
            ]
        );

        // Unshifted character does not touch Shift.
        events.lock().unwrap().clear();
        let ev = events.clone();
        send_typed_keysym(false, 't' as i32, Duration::ZERO, Duration::ZERO, |sym, st| {
            let ev = ev.clone();
            async move {
                ev.lock().unwrap().push((sym, st));
                Ok(())
            }
        })
        .await
        .expect("unshifted tap");
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                ('t' as i32, KeyState::Pressed),
                ('t' as i32, KeyState::Released),
            ]
        );

        // Error during base key press still releases Shift.
        events.lock().unwrap().clear();
        let ev = events.clone();
        let res =
            send_typed_keysym(true, 's' as i32, Duration::ZERO, Duration::ZERO, |sym, st| {
                let ev = ev.clone();
                async move {
                    ev.lock().unwrap().push((sym, st));
                    if sym == 's' as i32 && st == KeyState::Pressed {
                        return Err(GuiBackendError::Input("injected press failure".into()));
                    }
                    Ok(())
                }
            })
            .await;
        assert!(res.is_err());
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                (XK_SHIFT_L, KeyState::Pressed),
                ('s' as i32, KeyState::Pressed),
                (XK_SHIFT_L, KeyState::Released),
            ]
        );

        // Error during base key release still releases Shift.
        events.lock().unwrap().clear();
        let ev = events.clone();
        let res =
            send_typed_keysym(true, 's' as i32, Duration::ZERO, Duration::ZERO, |sym, st| {
                let ev = ev.clone();
                async move {
                    ev.lock().unwrap().push((sym, st));
                    if sym == 's' as i32 && st == KeyState::Released {
                        return Err(GuiBackendError::Input("injected release failure".into()));
                    }
                    Ok(())
                }
            })
            .await;
        assert!(res.is_err());
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                (XK_SHIFT_L, KeyState::Pressed),
                ('s' as i32, KeyState::Pressed),
                ('s' as i32, KeyState::Released),
                (XK_SHIFT_L, KeyState::Released),
            ]
        );

        // Error during Shift press returns immediately without releasing.
        events.lock().unwrap().clear();
        let ev = events.clone();
        let res =
            send_typed_keysym(true, 's' as i32, Duration::ZERO, Duration::ZERO, |sym, st| {
                let ev = ev.clone();
                async move {
                    ev.lock().unwrap().push((sym, st));
                    Err(GuiBackendError::Input("shift press failure".into()))
                }
            })
            .await;
        assert!(res.is_err());
        assert_eq!(*events.lock().unwrap(), vec![(XK_SHIFT_L, KeyState::Pressed)]);
    }

    #[tokio::test]
    async fn send_typed_keysym_reports_both_errors_when_tap_and_shift_release_fail() {
        for fail_on in [KeyState::Pressed, KeyState::Released] {
            let events = std::sync::Arc::new(Mutex::new(Vec::<(i32, KeyState)>::new()));
            let ev = events.clone();
            let res =
                send_typed_keysym(true, 's' as i32, Duration::ZERO, Duration::ZERO, |sym, st| {
                    let ev = ev.clone();
                    async move {
                        ev.lock().unwrap().push((sym, st));
                        if sym == 's' as i32 && st == fail_on {
                            return Err(GuiBackendError::Input(format!("base {fail_on:?} failed")));
                        }
                        if sym == XK_SHIFT_L && st == KeyState::Released {
                            return Err(GuiBackendError::Input("shift release failed".into()));
                        }
                        Ok(())
                    }
                })
                .await;
            let msg = res.expect_err("expected combined error").to_string();
            assert!(
                msg.contains(&format!("base {fail_on:?} failed")),
                "missing tap error in: {msg}"
            );
            assert!(
                msg.contains("shift release failed"),
                "missing shift release error in: {msg}"
            );
        }
    }

    #[tokio::test]
    async fn send_typed_keysym_waits_gap_before_shift_release_and_on_error() {
        let hold = Duration::from_millis(20);
        let gap = Duration::from_millis(20);
        let min_delay = Duration::from_millis(14);

        // Happy path: gap waits between base key release and Shift_L release, and after Shift_L release.
        let t0 = Instant::now();
        let events = std::sync::Arc::new(Mutex::new(Vec::<(Instant, i32, KeyState)>::new()));
        let ev = events.clone();
        send_typed_keysym(true, 's' as i32, hold, gap, |sym, st| {
            let ev = ev.clone();
            async move {
                ev.lock().unwrap().push((Instant::now(), sym, st));
                Ok(())
            }
        })
        .await
        .expect("shifted tap");
        let returned_at = Instant::now();
        let log = events.lock().unwrap().clone();
        assert_eq!(log.len(), 4);
        assert_eq!(
            (log[0].1, log[0].2),
            (XK_SHIFT_L, KeyState::Pressed)
        );
        assert_eq!((log[1].1, log[1].2), ('s' as i32, KeyState::Pressed));
        assert_eq!((log[2].1, log[2].2), ('s' as i32, KeyState::Released));
        assert_eq!((log[3].1, log[3].2), (XK_SHIFT_L, KeyState::Released));
        assert!(
            log[1].0.duration_since(log[0].0) >= min_delay,
            "gap after Shift_L press too short: {:?}",
            log[1].0.duration_since(log[0].0)
        );
        assert!(
            log[2].0.duration_since(log[1].0) >= min_delay,
            "hold delay too short: {:?}",
            log[2].0.duration_since(log[1].0)
        );
        assert!(
            log[3].0.duration_since(log[2].0) >= min_delay,
            "gap before Shift_L release too short: {:?}",
            log[3].0.duration_since(log[2].0)
        );
        assert!(
            returned_at.duration_since(log[3].0) >= min_delay,
            "gap after Shift_L release too short: {:?}",
            returned_at.duration_since(log[3].0)
        );
        assert!(returned_at.duration_since(t0) >= min_delay * 4);

        // Error path: Shift_L released immediately on base press failure, then still waits gap.
        let events2 = std::sync::Arc::new(Mutex::new(Vec::<(Instant, i32, KeyState)>::new()));
        let ev2 = events2.clone();
        let res = send_typed_keysym(true, 's' as i32, hold, gap, |sym, st| {
            let ev2 = ev2.clone();
            async move {
                ev2.lock().unwrap().push((Instant::now(), sym, st));
                if sym == 's' as i32 && st == KeyState::Pressed {
                    return Err(GuiBackendError::Input("injected".into()));
                }
                Ok(())
            }
        })
        .await;
        let err_returned_at = Instant::now();
        assert!(res.is_err());
        let log2 = events2.lock().unwrap();
        assert_eq!(log2.len(), 3);
        assert_eq!((log2[2].1, log2[2].2), (XK_SHIFT_L, KeyState::Released));
        assert!(
            err_returned_at.duration_since(log2[2].0) >= min_delay,
            "post-release gap on error too short: {:?}",
            err_returned_at.duration_since(log2[2].0)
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
    fn parse_key_combo_decomposes_shifted_ascii_and_plus() {
        let (mods, key) = parse_key_combo("ctrl+S").expect("ctrl+S");
        assert_eq!(mods, vec![0xffe3, XK_SHIFT_L]);
        assert_eq!(key, 's' as i32);

        let (mods, key) = parse_key_combo("shift+!").expect("shift+!");
        assert_eq!(mods, vec![XK_SHIFT_L]);
        assert_eq!(key, '1' as i32);

        let (mods, key) = parse_key_combo("shift+ctrl+S").expect("shift+ctrl+S");
        assert_eq!(mods, vec![XK_SHIFT_L, 0xffe3]);
        assert_eq!(key, 's' as i32);

        let (mods, key) = parse_key_combo("+").expect("+");
        assert_eq!(mods, vec![XK_SHIFT_L]);
        assert_eq!(key, '=' as i32);

        let (mods, key) = parse_key_combo("ctrl++").expect("ctrl++");
        assert_eq!(mods, vec![0xffe3, XK_SHIFT_L]);
        assert_eq!(key, '=' as i32);

        let (mods, key) = parse_key_combo("ctrl + +").expect("ctrl + +");
        assert_eq!(mods, vec![0xffe3, XK_SHIFT_L]);
        assert_eq!(key, '=' as i32);

        assert_eq!(
            parse_key_combo("ctrl+plus").expect("ctrl+plus"),
            parse_key_combo("ctrl++").expect("ctrl++")
        );
        assert_eq!(
            parse_key_combo("ctrl+equal").expect("ctrl+equal"),
            (vec![0xffe3], 0x003d)
        );
        assert_eq!(
            parse_key_combo("ctrl+equals").expect("ctrl+equals"),
            (vec![0xffe3], 0x003d)
        );
        assert_eq!(
            parse_key_combo("ctrl+minus").expect("ctrl+minus"),
            (vec![0xffe3], 0x002d)
        );
        assert!(parse_key_combo("ctrl+boguskey").is_err());

        assert!(parse_key_combo("ctrl+").is_err());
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
        let (mods, key) = parse_key_combo("ctrl+t").expect("parse ctrl+t");
        assert_eq!(mods, vec![0xffe3]);
        assert_eq!(key, 't' as i32);

        let hold = Duration::from_millis(16);
        let mod_gap = Duration::from_millis(16);
        let min_delay = Duration::from_millis(10);
        let events = std::sync::Arc::new(Mutex::new(Vec::<(Instant, i32, KeyState)>::new()));
        let ev = events.clone();
        let cancel = CancellationToken::new();
        send_key_combo_events(&cancel, &mods, key, hold, mod_gap, |sym, st| {
            let ev = ev.clone();
            async move {
                ev.lock().unwrap().push((Instant::now(), sym, st));
                Ok(())
            }
        })
        .await
        .expect("ctrl+t sequence");

        let log = events.lock().unwrap().clone();
        let seq: Vec<(i32, KeyState)> = log.iter().map(|(_, s, st)| (*s, *st)).collect();
        assert_eq!(
            seq,
            vec![
                (0xffe3, KeyState::Pressed),
                ('t' as i32, KeyState::Pressed),
                ('t' as i32, KeyState::Released),
                (0xffe3, KeyState::Released),
            ]
        );
        assert!(log[1].0.duration_since(log[0].0) >= min_delay);
        assert!(log[2].0.duration_since(log[1].0) >= min_delay);
        assert!(log[3].0.duration_since(log[2].0) >= min_delay);

        // Modifier is always released even if base key press fails.
        let events_err = std::sync::Arc::new(Mutex::new(Vec::<(i32, KeyState)>::new()));
        let ev_err = events_err.clone();
        let res = send_key_combo_events(
            &cancel,
            &mods,
            key,
            Duration::ZERO,
            Duration::ZERO,
            |sym, st| {
                let ev_err = ev_err.clone();
                async move {
                    ev_err.lock().unwrap().push((sym, st));
                    if sym == 't' as i32 && st == KeyState::Pressed {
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
                ('t' as i32, KeyState::Pressed),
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
        assert_eq!(parse_key_combo("meta").unwrap(), (vec![], 0xffeb));
        assert_eq!(parse_key_combo("Super").unwrap(), (vec![], 0xffeb));
        assert_eq!(parse_key_combo("win").unwrap(), (vec![], 0xffeb));
        assert_eq!(parse_key_combo("ctrl").unwrap(), (vec![], 0xffe3));
        assert_eq!(parse_key_combo("control").unwrap(), (vec![], 0xffe3));
        assert_eq!(parse_key_combo("alt").unwrap(), (vec![], 0xffe9));
        assert_eq!(parse_key_combo("shift").unwrap(), (vec![], XK_SHIFT_L));
    }

    #[test]
    fn parse_key_combo_maps_modifiers_and_named_keys() {
        let (mods, key) = parse_key_combo("ctrl+shift+l").expect("parse combo");
        assert_eq!(mods, vec![0xffe3, 0xffe1]);
        assert_eq!(key, 'l' as i32);

        let (mods, key) = parse_key_combo("return").expect("parse return");
        assert!(mods.is_empty());
        assert_eq!(key, 0xff0d);

        assert!(parse_key_combo("bogusmod+a").is_err());
        assert!(parse_key_combo("").is_err());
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
    fn cursor_sample_freshness_rejects_pre_injection_and_grace_window_samples() {
        let t0 = Instant::now();
        assert!(cursor_sample_is_fresh(t0, None));
        let t1 = t0 + Duration::from_millis(5);
        assert!(!cursor_sample_is_fresh(t0, Some(t1)));
        assert!(!cursor_sample_is_fresh(t1, Some(t1)));
        assert!(!cursor_sample_is_fresh(
            t1 + Duration::from_millis(99),
            Some(t1)
        ));
        assert!(cursor_sample_is_fresh(
            t1 + Duration::from_millis(100),
            Some(t1)
        ));
        assert!(cursor_sample_is_fresh(
            t1 + Duration::from_millis(250),
            Some(t1)
        ));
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
            "avalanche-gui-token-test-{}-{}",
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
        )
        .await
        .expect_err("expected move error");
        assert!(err.to_string().contains("move boom"), "{err}");
        assert_eq!(
            *events.lock().unwrap(),
            vec!["move:10,20", "press", "move:300,400", "release"]
        );
    }

    #[tokio::test]
    async fn run_wait_with_cancel_aborts_immediately() {
        let cancel = CancellationToken::new();
        let cancel_bg = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancel_bg.cancel();
        });
        let started = Instant::now();
        let err = run_wait_with_cancel(5_000, &cancel)
            .await
            .expect_err("expected wait cancel");
        let elapsed = started.elapsed();
        assert!(err.to_string().contains("cancelled"), "{err}");
        assert!(elapsed < Duration::from_millis(500), "elapsed={elapsed:?}");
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
            |_x, _y| async { Ok(()) },
            move |state| {
                let ev_btn = ev_btn.clone();
                async move {
                    ev_btn.lock().unwrap().push(format!("{state:?}"));
                    Ok(())
                }
            },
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
        let events = std::sync::Arc::new(Mutex::new(Vec::<(i32, KeyState)>::new()));
        let ev = events.clone();
        let cancel_cb = cancel.clone();
        let err = send_key_combo_events(
            &cancel,
            &[0xffe3, XK_SHIFT_L],
            't' as i32,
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
        let events2 = std::sync::Arc::new(Mutex::new(Vec::<(i32, KeyState)>::new()));
        let ev2 = events2.clone();
        let cancel_cb2 = cancel2.clone();
        let err2 = send_key_combo_events(
            &cancel2,
            &[0xffe3, XK_SHIFT_L],
            't' as i32,
            Duration::from_millis(200),
            Duration::ZERO,
            move |sym, st| {
                let ev2 = ev2.clone();
                let cancel_cb2 = cancel_cb2.clone();
                async move {
                    ev2.lock().unwrap().push((sym, st));
                    if sym == 't' as i32 && st == KeyState::Pressed {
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
                ('t' as i32, KeyState::Pressed),
                ('t' as i32, KeyState::Released),
                (XK_SHIFT_L, KeyState::Released),
                (0xffe3, KeyState::Released),
            ]
        );
    }
}
