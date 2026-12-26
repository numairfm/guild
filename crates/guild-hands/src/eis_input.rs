use std::fs::File;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use reis::ei;
use reis::event::{Connection, Device, DeviceCapability, EiEvent};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use crate::hands::GuiBackendError;
use crate::keymap::{KeyChord, KeymapLookup};

const EIS_INIT_TIMEOUT: Duration = Duration::from_secs(3);
const EIS_INIT_POLL: Duration = Duration::from_millis(15);

#[derive(Default)]
struct EisSharedState {
    pointer_abs_dev: Option<(Device, ei::PointerAbsolute)>,
    button_dev: Option<(Device, ei::Button)>,
    scroll_dev: Option<(Device, ei::Scroll)>,
    keyboard_dev: Option<(Device, ei::Keyboard)>,
    keymap_text: Option<String>,
    keymap_lookup: Option<KeymapLookup>,
    active_group: u32,
    emulation_seq: u32,
    disconnected_reason: Option<String>,
}

impl EisSharedState {
    fn is_healthy(&self) -> bool {
        self.disconnected_reason.is_none()
    }

    fn set_keymap(&mut self, text: String, group: u32) -> Result<(), String> {
        let lookup = KeymapLookup::from_keymap_string(&text, group)?;
        self.keymap_text = Some(text);
        self.keymap_lookup = Some(lookup);
        self.active_group = group;
        Ok(())
    }

    #[cfg(test)]
    fn replace_keymap_lookup(&mut self, lookup: KeymapLookup) {
        self.active_group = lookup.layout();
        self.keymap_lookup = Some(lookup);
    }

    fn set_active_group(&mut self, group: u32) -> Result<(), String> {
        if self.active_group == group && self.keymap_lookup.is_some() {
            return Ok(());
        }
        if let Some(text) = &self.keymap_text {
            let lookup = KeymapLookup::from_keymap_string(text, group)?;
            self.keymap_lookup = Some(lookup);
            self.active_group = group;
        }
        Ok(())
    }

    fn mark_disconnected(&mut self, reason: String) {
        self.disconnected_reason = Some(reason);
    }

    fn next_sequence(&mut self) -> u32 {
        self.emulation_seq = self.emulation_seq.wrapping_add(1);
        self.emulation_seq
    }
}

pub(crate) struct EisInput {
    context: ei::Context,
    connection: Connection,
    state: Arc<Mutex<EisSharedState>>,
    send_lock: AsyncMutex<()>,
    shutdown: CancellationToken,
    reader_thread: Mutex<Option<JoinHandle<()>>>,
}

impl EisInput {
    pub async fn connect(fd: OwnedFd) -> Result<Self, GuiBackendError> {
        let stream = UnixStream::from(fd);
        stream.set_nonblocking(true).map_err(|err| {
            GuiBackendError::Input(format!("failed to set EIS socket nonblocking: {err}"))
        })?;
        let context = ei::Context::new(stream).map_err(|err| {
            GuiBackendError::Input(format!("failed to create EIS context: {err}"))
        })?;

        let state = Arc::new(Mutex::new(EisSharedState::default()));
        let state_bg = Arc::clone(&state);
        let ctx_bg = context.clone();
        let shutdown = CancellationToken::new();
        let shutdown_bg = shutdown.clone();
        let (init_tx, init_rx) = tokio::sync::oneshot::channel::<Result<Connection, String>>();

        let reader_thread = std::thread::Builder::new()
            .name("guild-eis-reader".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_io()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        let _ = init_tx.send(Err(format!("failed to build EIS runtime: {err}")));
                        return;
                    }
                };
                rt.block_on(async move {
                    let (conn, mut events) = match ctx_bg
                        .handshake_tokio("guild-hands", ei::handshake::ContextType::Sender)
                        .await
                    {
                        Ok(pair) => pair,
                        Err(err) => {
                            let _ = init_tx.send(Err(format!("EIS handshake failed: {err}")));
                            return;
                        }
                    };
                    if init_tx.send(Ok(conn.clone())).is_err() {
                        return;
                    }
                    loop {
                        tokio::select! {
                            biased;
                            _ = shutdown_bg.cancelled() => break,
                            item = events.next() => match item {
                                Some(Ok(ev)) => handle_ei_event(&ctx_bg, &conn, &state_bg, ev),
                                Some(Err(err)) => {
                                    tracing::warn!(error = %err, "EIS event stream error");
                                    let mut st = state_bg.lock().unwrap_or_else(|e| e.into_inner());
                                    st.mark_disconnected(format!("EIS event stream error: {err}"));
                                    break;
                                }
                                None => break,
                            }
                        }
                    }
                    let mut st = state_bg.lock().unwrap_or_else(|e| e.into_inner());
                    if st.disconnected_reason.is_none() {
                        st.mark_disconnected("EIS connection closed".into());
                    }
                });
            })
            .map_err(|err| {
                GuiBackendError::Input(format!("failed to spawn EIS reader thread: {err}"))
            })?;

        let connection = match init_rx.await {
            Ok(Ok(conn)) => conn,
            Ok(Err(err)) => {
                shutdown.cancel();
                let _ = reader_thread.join();
                return Err(GuiBackendError::Input(err));
            }
            Err(_) => {
                shutdown.cancel();
                let _ = reader_thread.join();
                return Err(GuiBackendError::Input(
                    "EIS reader thread exited before completing handshake".into(),
                ));
            }
        };

        // Wait until we have a keyboard device with a parsed XKB keymap and pointer capabilities.
        let deadline = Instant::now() + EIS_INIT_TIMEOUT;
        loop {
            let (ready, disconnected) = {
                let st = state.lock().unwrap_or_else(|e| e.into_inner());
                let ready = st.keyboard_dev.is_some()
                    && st.keymap_lookup.is_some()
                    && st.pointer_abs_dev.is_some()
                    && st.button_dev.is_some();
                (ready, st.disconnected_reason.clone())
            };
            if let Some(reason) = disconnected {
                shutdown.cancel();
                let _ = reader_thread.join();
                return Err(GuiBackendError::Input(format!(
                    "EIS disconnected during initialization: {reason}"
                )));
            }
            if ready {
                break;
            }
            if Instant::now() >= deadline {
                shutdown.cancel();
                let _ = reader_thread.join();
                return Err(GuiBackendError::Input(
                    "timed out waiting for EIS devices and XKB keymap".into(),
                ));
            }
            tokio::time::sleep(EIS_INIT_POLL).await;
        }

        Ok(Self {
            context,
            connection,
            state,
            send_lock: AsyncMutex::new(()),
            shutdown,
            reader_thread: Mutex::new(Some(reader_thread)),
        })
    }

    pub fn lookup_char(&self, ch: char) -> Option<KeyChord> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.keymap_lookup.as_ref()?.lookup_char(ch).cloned()
    }

    pub fn lookup_keysym(&self, keysym: u32) -> Option<KeyChord> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.keymap_lookup.as_ref()?.lookup_keysym(keysym).cloned()
    }

    pub fn shift_keycode(&self) -> u32 {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.keymap_lookup
            .as_ref()
            .map_or(42, KeymapLookup::shift_keycode)
    }

    pub fn is_healthy(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.is_healthy()
    }

    pub fn close(&self) {
        self.shutdown.cancel();
        if let Some(handle) = self
            .reader_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }

    pub async fn motion_absolute(&self, x: f64, y: f64) -> Result<(), GuiBackendError> {
        let _guard = self.send_lock.lock().await;
        let (dev, ptr) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            ensure_healthy(&st)?;
            st.pointer_abs_dev
                .clone()
                .ok_or_else(|| GuiBackendError::Input("EIS absolute pointer device unavailable".into()))?
        };
        ptr.motion_absolute(x as f32, y as f32);
        dev.device().frame(self.connection.serial(), now_micros());
        self.flush("pointer motion_absolute")
    }

    pub async fn button(&self, evdev_code: u32, pressed: bool) -> Result<(), GuiBackendError> {
        let _guard = self.send_lock.lock().await;
        let (dev, btn) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            ensure_healthy(&st)?;
            st.button_dev
                .clone()
                .ok_or_else(|| GuiBackendError::Input("EIS button device unavailable".into()))?
        };
        let state = if pressed {
            ei::button::ButtonState::Press
        } else {
            ei::button::ButtonState::Released
        };
        btn.button(evdev_code, state);
        dev.device().frame(self.connection.serial(), now_micros());
        self.flush("pointer button")
    }

    pub async fn scroll_discrete(&self, dx: i32, dy: i32) -> Result<(), GuiBackendError> {
        let _guard = self.send_lock.lock().await;
        let (dev, scroll) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            ensure_healthy(&st)?;
            st.scroll_dev
                .clone()
                .ok_or_else(|| GuiBackendError::Input("EIS scroll device unavailable".into()))?
        };
        scroll.scroll_discrete(dx, dy);
        dev.device().frame(self.connection.serial(), now_micros());
        self.flush("pointer scroll_discrete")
    }

    pub async fn key(&self, evdev_keycode: u32, pressed: bool) -> Result<(), GuiBackendError> {
        let _guard = self.send_lock.lock().await;
        let (dev, kbd) = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            ensure_healthy(&st)?;
            st.keyboard_dev
                .clone()
                .ok_or_else(|| GuiBackendError::Input("EIS keyboard device unavailable".into()))?
        };
        let state = if pressed {
            ei::keyboard::KeyState::Press
        } else {
            ei::keyboard::KeyState::Released
        };
        kbd.key(evdev_keycode, state);
        dev.device().frame(self.connection.serial(), now_micros());
        self.flush("keyboard key")
    }

    fn flush(&self, op: &str) -> Result<(), GuiBackendError> {
        self.context
            .flush()
            .map_err(|err| GuiBackendError::Input(format!("EIS flush failed during {op}: {err}")))
    }
}

impl Drop for EisInput {
    fn drop(&mut self) {
        self.close();
    }
}

fn ensure_healthy(st: &EisSharedState) -> Result<(), GuiBackendError> {
    if let Some(reason) = &st.disconnected_reason {
        Err(GuiBackendError::Input(format!(
            "EIS connection unavailable: {reason}"
        )))
    } else {
        Ok(())
    }
}

fn now_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

fn read_keymap_fd(keymap: &reis::event::Keymap) -> Result<String, String> {
    let size = keymap.size as usize;
    if size == 0 {
        return Err("EIS keymap has zero size".into());
    }
    let fd = keymap
        .fd
        .try_clone()
        .map_err(|err| format!("failed to dup EIS keymap fd: {err}"))?;
    let file = File::from(fd);
    let mut buf = vec![0u8; size];
    file.read_exact_at(&mut buf, 0)
        .map_err(|err| format!("failed to read EIS keymap fd ({size} bytes): {err}"))?;
    // Trim trailing NUL byte(s) sent by XKB keymap memfds.
    while buf.last() == Some(&0) {
        buf.pop();
    }
    String::from_utf8(buf).map_err(|err| format!("EIS keymap is not valid UTF-8: {err}"))
}

fn handle_ei_event(
    ctx: &ei::Context,
    conn: &Connection,
    state: &Arc<Mutex<EisSharedState>>,
    ev: EiEvent,
) {
    match ev {
        EiEvent::SeatAdded(evt) => {
            evt.seat.bind_capabilities(
                DeviceCapability::PointerAbsolute
                    | DeviceCapability::Button
                    | DeviceCapability::Scroll
                    | DeviceCapability::Keyboard,
            );
            let _ = ctx.flush();
        }
        EiEvent::DeviceAdded(evt) => {
            let dev = evt.device;
            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ptr) = dev.interface::<ei::PointerAbsolute>() {
                st.pointer_abs_dev = Some((dev.clone(), ptr));
            }
            if let Some(btn) = dev.interface::<ei::Button>() {
                st.button_dev = Some((dev.clone(), btn));
            }
            if let Some(scroll) = dev.interface::<ei::Scroll>() {
                st.scroll_dev = Some((dev.clone(), scroll));
            }
            if let Some(kbd) = dev.interface::<ei::Keyboard>() {
                if let Some(km) = dev.keymap() {
                    match read_keymap_fd(km) {
                        Ok(text) => {
                            let group = st.active_group;
                            if let Err(err) = st.set_keymap(text, group) {
                                tracing::warn!(error = %err, "failed to parse EIS XKB keymap");
                            } else {
                                tracing::info!(group, "loaded live EIS XKB keymap");
                            }
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "failed to read EIS keymap fd");
                        }
                    }
                }
                st.keyboard_dev = Some((dev.clone(), kbd));
            }
        }
        EiEvent::DeviceResumed(evt) => {
            let seq = {
                let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                st.next_sequence()
            };
            evt.device.device().start_emulating(conn.serial(), seq);
            let _ = ctx.flush();
        }
        EiEvent::DeviceRemoved(evt) => {
            let dev = evt.device;
            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
            if st.pointer_abs_dev.as_ref().is_some_and(|(d, _)| d == &dev) {
                st.pointer_abs_dev = None;
            }
            if st.button_dev.as_ref().is_some_and(|(d, _)| d == &dev) {
                st.button_dev = None;
            }
            if st.scroll_dev.as_ref().is_some_and(|(d, _)| d == &dev) {
                st.scroll_dev = None;
            }
            if st.keyboard_dev.as_ref().is_some_and(|(d, _)| d == &dev) {
                st.keyboard_dev = None;
            }
        }
        EiEvent::KeyboardModifiers(evt) => {
            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(err) = st.set_active_group(evt.group) {
                tracing::warn!(
                    group = evt.group,
                    error = %err,
                    "failed to rebuild XKB keymap lookup for new group"
                );
            } else {
                tracing::debug!(group = evt.group, "updated active EIS XKB layout group");
            }
        }
        EiEvent::Disconnected(evt) => {
            let msg = evt
                .explanation
                .unwrap_or_else(|| format!("{:?}", evt.reason));
            tracing::warn!(reason = %msg, "EIS server disconnected");
            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
            st.mark_disconnected(msg);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eis_state_replaces_keymap_on_update() {
        let mut st = EisSharedState::default();
        let us = KeymapLookup::from_rmlvo("us", "").expect("us keymap");
        let us_shift = us.shift_keycode();
        st.replace_keymap_lookup(us);

        let us_at = st.keymap_lookup.as_ref().unwrap().lookup_char('@').unwrap();
        assert_eq!(us_at.evdev_keycode, 3); // KEY_2
        assert_eq!(us_at.mods, vec![us_shift]);

        let de = KeymapLookup::from_rmlvo("de", "").expect("de keymap");
        let de_altgr = de.level3_shift_keycode().expect("de AltGr");
        st.replace_keymap_lookup(de);

        let de_at = st.keymap_lookup.as_ref().unwrap().lookup_char('@').unwrap();
        assert_eq!(de_at.evdev_keycode, 16); // KEY_Q
        assert_eq!(de_at.mods, vec![de_altgr]);
    }

    #[test]
    fn eis_state_reports_unhealthy_after_disconnect() {
        let mut st = EisSharedState::default();
        assert!(st.is_healthy());
        st.mark_disconnected("compositor closed".into());
        assert!(!st.is_healthy());
        let err = ensure_healthy(&st).expect_err("expected unhealthy error");
        assert!(err.to_string().contains("compositor closed"), "{err}");
    }
}
