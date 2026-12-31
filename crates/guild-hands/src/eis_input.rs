use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use futures_util::StreamExt;
use reis::ei;
use reis::event::{Connection, Device, DeviceCapability, EiEvent, Seat};
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::hands::GuiBackendError;
use crate::keymap::{KeyChord, KeymapLookup};

const EIS_INIT_TIMEOUT: Duration = Duration::from_secs(3);
const EIS_SCROLL_GRACE: Duration = Duration::from_millis(250);
const EIS_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);
const EIS_CMD_CAPACITY: usize = 64;

/// ScreenCast stream metadata used to map stream-local coordinates `(0..w, 0..h)`
/// onto the matching EIS `PointerAbsolute` device and `Region` (multi-monitor + HiDPI).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PointerTarget {
    pub mapping_id: Option<String>,
    pub position: Option<(i32, i32)>,
    pub stream_size: (u32, u32),
}

#[derive(Debug, Clone, PartialEq)]
struct RegionSnapshot {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    scale: f32,
    mapping_id: Option<String>,
}

impl From<&reis::event::Region> for RegionSnapshot {
    fn from(r: &reis::event::Region) -> Self {
        Self {
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
            scale: r.scale,
            mapping_id: r.mapping_id.clone(),
        }
    }
}

struct PointerAbsEntry {
    dev: Device,
    iface: ei::PointerAbsolute,
    regions: Vec<RegionSnapshot>,
}

struct ButtonEntry {
    dev: Device,
    iface: ei::Button,
}

struct ScrollEntry {
    dev: Device,
    iface: ei::Scroll,
}

struct KeyboardEntry {
    dev: Device,
    iface: ei::Keyboard,
    keymap_text: String,
    active_group: u32,
}

#[derive(Default)]
struct EisReadView {
    keymap_lookup: Option<KeymapLookup>,
    healthy: bool,
    disconnected_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ActorTimelineOp {
    Key { evdev_keycode: u32, pressed: bool },
    Button { evdev_code: u32, pressed: bool },
    MotionAbsolute { x: f64, y: f64 },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ActorTimelineEvent {
    pub at: Duration,
    pub op: ActorTimelineOp,
}

pub(crate) struct TimelineCursorGuard {
    pub idle_gap_threshold: Duration,
    pub poll_interval: Duration,
    pub tolerance_px: f64,
    pub expected_cursor: Option<(f64, f64)>,
    pub on_inject: Box<dyn FnMut((f64, f64)) + Send>,
    pub read_cursor: Box<dyn FnMut() -> Option<(f64, f64)> + Send>,
}

impl TimelineCursorGuard {
    pub(crate) fn note_motion(&mut self, pos: (f64, f64)) {
        self.expected_cursor = Some(pos);
    }

    pub(crate) fn note_inject(&mut self, pos: (f64, f64)) {
        (self.on_inject)(pos);
    }

    pub(crate) fn cursor_moved(&mut self) -> bool {
        let Some(expected) = self.expected_cursor else {
            return false;
        };
        let Some(observed) = (self.read_cursor)() else {
            return false;
        };
        let dx = observed.0 - expected.0;
        let dy = observed.1 - expected.1;
        (dx * dx + dy * dy).sqrt() > self.tolerance_px
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ActorTimelineSummary {
    pub events_played: usize,
    pub max_late_ms: f64,
    pub last_pointer_pos: Option<(f64, f64)>,
    pub aborted: bool,
    pub user_moved_mouse: bool,
}

enum EisCmd {
    MotionAbsolute {
        x: f64,
        y: f64,
        reply: oneshot::Sender<Result<(), GuiBackendError>>,
    },
    Button {
        evdev_code: u32,
        pressed: bool,
        reply: oneshot::Sender<Result<(), GuiBackendError>>,
    },
    ScrollDiscrete {
        dx: i32,
        dy: i32,
        reply: oneshot::Sender<Result<(), GuiBackendError>>,
    },
    Key {
        evdev_keycode: u32,
        pressed: bool,
        reply: oneshot::Sender<Result<(), GuiBackendError>>,
    },
    ReleaseAll {
        reply: oneshot::Sender<Result<(), GuiBackendError>>,
    },
    PlayTimeline {
        events: Vec<ActorTimelineEvent>,
        cancel: CancellationToken,
        cursor_guard: Option<TimelineCursorGuard>,
        reply: oneshot::Sender<Result<ActorTimelineSummary, GuiBackendError>>,
    },
    SetStreamSize {
        size: (u32, u32),
    },
}

struct ActorState {
    target: PointerTarget,
    seats: Vec<Seat>,
    resumed_devices: HashSet<Device>,
    emulating_devices: HashSet<Device>,
    pointer_abs_devs: Vec<PointerAbsEntry>,
    button_devs: Vec<ButtonEntry>,
    scroll_devs: Vec<ScrollEntry>,
    active_keyboard: Option<KeyboardEntry>,
    pending_groups: HashMap<Device, u32>,
    held_keys: HashMap<Device, BTreeSet<u32>>,
    held_buttons: HashMap<Device, BTreeSet<u32>>,
    emulation_seq: u32,
    disconnected_reason: Option<String>,
    shared: Arc<Mutex<EisReadView>>,
}

impl ActorState {
    fn new(target: PointerTarget, shared: Arc<Mutex<EisReadView>>) -> Self {
        Self {
            target,
            seats: Vec::new(),
            resumed_devices: HashSet::new(),
            emulating_devices: HashSet::new(),
            pointer_abs_devs: Vec::new(),
            button_devs: Vec::new(),
            scroll_devs: Vec::new(),
            active_keyboard: None,
            pending_groups: HashMap::new(),
            held_keys: HashMap::new(),
            held_buttons: HashMap::new(),
            emulation_seq: 0,
            disconnected_reason: None,
            shared,
        }
    }

    fn next_sequence(&mut self) -> u32 {
        self.emulation_seq = self.emulation_seq.wrapping_add(1);
        self.emulation_seq
    }

    fn is_device_ready(&self, dev: &Device) -> bool {
        self.resumed_devices.contains(dev) && self.emulating_devices.contains(dev)
    }

    fn has_core_devices_ready(&self) -> bool {
        let kbd_ok = self
            .active_keyboard
            .as_ref()
            .is_some_and(|k| self.is_device_ready(&k.dev));
        let ptr_ok = self
            .pointer_abs_devs
            .iter()
            .any(|p| self.is_device_ready(&p.dev));
        let btn_ok = self
            .button_devs
            .iter()
            .any(|b| self.is_device_ready(&b.dev));
        kbd_ok && ptr_ok && btn_ok
    }

    fn has_scroll_ready(&self) -> bool {
        self.scroll_devs
            .iter()
            .any(|s| self.is_device_ready(&s.dev))
    }

    fn has_required_devices_present(&self) -> bool {
        !self.seats.is_empty()
            && self.active_keyboard.is_some()
            && !self.pointer_abs_devs.is_empty()
            && !self.button_devs.is_empty()
    }

    fn sync_health(&self) {
        let healthy = self.disconnected_reason.is_none() && self.has_required_devices_present();
        let mut view = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        view.healthy = healthy;
        view.disconnected_reason = self.disconnected_reason.clone();
    }

    fn publish_keymap(&self, lookup: Option<KeymapLookup>) {
        let mut view = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        view.keymap_lookup = lookup;
        view.healthy = self.disconnected_reason.is_none() && self.has_required_devices_present();
        view.disconnected_reason = self.disconnected_reason.clone();
    }

    fn mark_disconnected(&mut self, reason: String) {
        if self.disconnected_reason.is_none() {
            self.disconnected_reason = Some(reason);
        }
        self.sync_health();
    }

    fn remove_device(&mut self, dev: &Device) {
        self.resumed_devices.remove(dev);
        self.emulating_devices.remove(dev);
        self.pending_groups.remove(dev);
        self.held_keys.remove(dev);
        self.held_buttons.remove(dev);
        self.pointer_abs_devs.retain(|p| &p.dev != dev);
        self.button_devs.retain(|b| &b.dev != dev);
        self.scroll_devs.retain(|s| &s.dev != dev);
        if self.active_keyboard.as_ref().is_some_and(|k| &k.dev == dev) {
            self.active_keyboard = None;
        }
        self.sync_health();
    }

    fn remove_seat(&mut self, seat: &Seat) {
        self.seats.retain(|s| s != seat);
        let to_remove: Vec<Device> = self
            .pointer_abs_devs
            .iter()
            .map(|p| &p.dev)
            .chain(self.button_devs.iter().map(|b| &b.dev))
            .chain(self.scroll_devs.iter().map(|s| &s.dev))
            .chain(self.active_keyboard.iter().map(|k| &k.dev))
            .chain(self.held_keys.keys())
            .chain(self.held_buttons.keys())
            .filter(|d| d.seat() == seat)
            .cloned()
            .collect();
        for dev in to_remove {
            self.remove_device(&dev);
        }
        self.sync_health();
    }

    /// Resolve the target `(PointerAbsEntry, mapped_x, mapped_y)` for stream-local `(x, y)`.
    fn resolve_pointer_target(
        &self,
        x: f64,
        y: f64,
    ) -> Result<(&PointerAbsEntry, f32, f32), GuiBackendError> {
        if self.pointer_abs_devs.is_empty() {
            return Err(GuiBackendError::Input(
                "EIS absolute pointer device unavailable".into(),
            ));
        }

        // Prefer a resumed+emulating device whose region matches `mapping_id`, then `position`,
        // then any resumed+emulating device (picking its matching region if multiple regions exist).
        let mut matched: Option<(&PointerAbsEntry, Option<&RegionSnapshot>)> = None;

        if let Some(target_id) = self.target.mapping_id.as_deref() {
            for entry in &self.pointer_abs_devs {
                if !self.is_device_ready(&entry.dev) {
                    continue;
                }
                if let Some(reg) = entry
                    .regions
                    .iter()
                    .find(|r| r.mapping_id.as_deref() == Some(target_id))
                {
                    matched = Some((entry, Some(reg)));
                    break;
                }
            }
        }

        if matched.is_none()
            && let Some((px, py)) = self.target.position
            && px >= 0
            && py >= 0
        {
            let ux = px as u32;
            let uy = py as u32;
            for entry in &self.pointer_abs_devs {
                if !self.is_device_ready(&entry.dev) {
                    continue;
                }
                if let Some(reg) = entry.regions.iter().find(|r| r.x == ux && r.y == uy) {
                    matched = Some((entry, Some(reg)));
                    break;
                }
            }
        }

        if matched.is_none()
            && let Some(entry) = self
                .pointer_abs_devs
                .iter()
                .find(|e| self.is_device_ready(&e.dev))
        {
            matched = Some((entry, entry.regions.first()));
        }

        let Some((entry, region)) = matched else {
            return Err(GuiBackendError::Input(
                "EIS absolute pointer device is paused".into(),
            ));
        };

        let (mx, my) = map_coords_to_region(x, y, self.target.stream_size, region);
        Ok((entry, mx, my))
    }
}

/// Pure coordinate transform from stream-local pixels `(x, y)` in `stream_size` to EIS
/// region coordinates `(rx..rx+rw, ry..ry+rh)`.
fn map_coords_to_region(
    x: f64,
    y: f64,
    stream_size: (u32, u32),
    region: Option<&RegionSnapshot>,
) -> (f32, f32) {
    let Some(reg) = region else {
        return (x.max(0.0) as f32, y.max(0.0) as f32);
    };
    if reg.width == 0 || reg.height == 0 {
        return ((reg.x as f64 + x.max(0.0)) as f32, (reg.y as f64 + y.max(0.0)) as f32);
    }
    let rw = reg.width as f64;
    let rh = reg.height as f64;
    let (local_x, local_y) = if stream_size.0 > 0 && stream_size.1 > 0 {
        let sx = x.clamp(0.0, stream_size.0 as f64) * (rw / stream_size.0 as f64);
        let sy = y.clamp(0.0, stream_size.1 as f64) * (rh / stream_size.1 as f64);
        (sx, sy)
    } else if reg.scale > 0.0 && (reg.scale - 1.0).abs() > f32::EPSILON {
        (x / reg.scale as f64, y / reg.scale as f64)
    } else {
        (x, y)
    };
    let clamped_x = local_x.clamp(0.0, (rw - 1.0).max(0.0));
    let clamped_y = local_y.clamp(0.0, (rh - 1.0).max(0.0));
    ((reg.x as f64 + clamped_x) as f32, (reg.y as f64 + clamped_y) as f32)
}

/// Drop guard that cancels and joins the actor thread if `EisInput::connect` is cancelled or fails.
struct ConnectGuard {
    shutdown: CancellationToken,
    thread: Option<JoinHandle<()>>,
}

impl ConnectGuard {
    fn disarm(mut self) -> Option<JoinHandle<()>> {
        self.thread.take()
    }
}

impl Drop for ConnectGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.thread.take() {
            self.shutdown.cancel();
            let _ = handle.join();
        }
    }
}

pub(crate) struct EisInput {
    cmd_tx: mpsc::Sender<EisCmd>,
    shared: Arc<Mutex<EisReadView>>,
    shutdown: CancellationToken,
    actor_thread: Mutex<Option<JoinHandle<()>>>,
}

impl EisInput {
    pub async fn connect(fd: OwnedFd, target: PointerTarget) -> Result<Self, GuiBackendError> {
        let stream = UnixStream::from(fd);
        stream.set_nonblocking(true).map_err(|err| {
            GuiBackendError::Input(format!("failed to set EIS socket nonblocking: {err}"))
        })?;
        let context = ei::Context::new(stream).map_err(|err| {
            GuiBackendError::Input(format!("failed to create EIS context: {err}"))
        })?;
        let write_fd_raw = context.as_fd().try_clone_to_owned().map_err(|err| {
            GuiBackendError::Input(format!("failed to dup EIS socket fd for write polling: {err}"))
        })?;

        let shared = Arc::new(Mutex::new(EisReadView::default()));
        let shared_bg = Arc::clone(&shared);
        let shutdown = CancellationToken::new();
        let shutdown_bg = shutdown.clone();
        let (cmd_tx, cmd_rx) = mpsc::channel::<EisCmd>(EIS_CMD_CAPACITY);
        let (ready_tx, ready_rx) = oneshot::channel::<Result<(), GuiBackendError>>();

        let actor_thread = std::thread::Builder::new()
            .name("guild-eis-reader".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_io()
                    .enable_time()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        let _ = ready_tx.send(Err(GuiBackendError::Input(format!(
                            "failed to build EIS runtime: {err}"
                        ))));
                        return;
                    }
                };
                rt.block_on(run_eis_actor(
                    context,
                    write_fd_raw,
                    target,
                    shared_bg,
                    shutdown_bg,
                    cmd_rx,
                    ready_tx,
                ));
            })
            .map_err(|err| {
                GuiBackendError::Input(format!("failed to spawn EIS actor thread: {err}"))
            })?;

        let guard = ConnectGuard {
            shutdown: shutdown.clone(),
            thread: Some(actor_thread),
        };

        match ready_rx.await {
            Ok(Ok(())) => {
                let handle = guard.disarm();
                Ok(Self {
                    cmd_tx,
                    shared,
                    shutdown,
                    actor_thread: Mutex::new(handle),
                })
            }
            Ok(Err(err)) => Err(err),
            Err(_) => Err(GuiBackendError::Input(
                "EIS actor thread exited before completing initialization".into(),
            )),
        }
    }

    pub fn lookup_char(&self, ch: char) -> Option<KeyChord> {
        let view = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        view.keymap_lookup.as_ref()?.lookup_char(ch).cloned()
    }

    pub fn lookup_keysym(&self, keysym: u32) -> Option<KeyChord> {
        let view = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        view.keymap_lookup.as_ref()?.lookup_keysym(keysym).cloned()
    }

    pub fn lookup_combo_key(
        &self,
        keysym: u32,
        raw_char: Option<char>,
        has_mods: bool,
    ) -> Option<KeyChord> {
        let view = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        view.keymap_lookup
            .as_ref()?
            .lookup_combo_key(keysym, raw_char, has_mods)
    }

    pub fn modifier_evdev(&self, mod_keysym: u32) -> Option<u32> {
        let view = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        view.keymap_lookup.as_ref()?.modifier_evdev(mod_keysym)
    }

    pub fn shift_keycode(&self) -> u32 {
        let view = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        view.keymap_lookup
            .as_ref()
            .map_or(42, KeymapLookup::shift_keycode)
    }

    pub fn is_healthy(&self) -> bool {
        let view = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        view.healthy
    }

    pub fn set_stream_size(&self, size: (u32, u32)) {
        let _ = self.cmd_tx.try_send(EisCmd::SetStreamSize { size });
    }

    pub fn close(&self) {
        self.shutdown.cancel();
        if let Some(handle) = self
            .actor_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }

    async fn send_cmd(
        &self,
        make_cmd: impl FnOnce(oneshot::Sender<Result<(), GuiBackendError>>) -> EisCmd,
    ) -> Result<(), GuiBackendError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx.send(make_cmd(reply_tx)).await.map_err(|_| {
            let view = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let reason = view
                .disconnected_reason
                .as_deref()
                .unwrap_or("EIS actor stopped");
            GuiBackendError::Input(format!("EIS connection unavailable: {reason}"))
        })?;
        reply_rx.await.map_err(|_| {
            let view = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let reason = view
                .disconnected_reason
                .as_deref()
                .unwrap_or("EIS actor closed before replying");
            GuiBackendError::Input(format!("EIS connection unavailable: {reason}"))
        })?
    }

    pub async fn motion_absolute(&self, x: f64, y: f64) -> Result<(), GuiBackendError> {
        self.send_cmd(|reply| EisCmd::MotionAbsolute { x, y, reply })
            .await
    }

    pub async fn button(&self, evdev_code: u32, pressed: bool) -> Result<(), GuiBackendError> {
        self.send_cmd(|reply| EisCmd::Button {
            evdev_code,
            pressed,
            reply,
        })
        .await
    }

    pub async fn scroll_discrete(&self, dx: i32, dy: i32) -> Result<(), GuiBackendError> {
        self.send_cmd(|reply| EisCmd::ScrollDiscrete { dx, dy, reply })
            .await
    }

    pub async fn key(&self, evdev_keycode: u32, pressed: bool) -> Result<(), GuiBackendError> {
        self.send_cmd(|reply| EisCmd::Key {
            evdev_keycode,
            pressed,
            reply,
        })
        .await
    }

    pub async fn release_all(&self) -> Result<(), GuiBackendError> {
        self.send_cmd(|reply| EisCmd::ReleaseAll { reply }).await
    }

    pub async fn play_timeline(
        &self,
        events: Vec<ActorTimelineEvent>,
        cancel: CancellationToken,
        cursor_guard: Option<TimelineCursorGuard>,
    ) -> Result<ActorTimelineSummary, GuiBackendError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(EisCmd::PlayTimeline {
                events,
                cancel,
                cursor_guard,
                reply: reply_tx,
            })
            .await
            .map_err(|_| {
                let view = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                let reason = view
                    .disconnected_reason
                    .as_deref()
                    .unwrap_or("EIS actor stopped");
                GuiBackendError::Input(format!("EIS connection unavailable: {reason}"))
            })?;
        reply_rx.await.map_err(|_| {
            let view = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let reason = view
                .disconnected_reason
                .as_deref()
                .unwrap_or("EIS actor closed before replying");
            GuiBackendError::Input(format!("EIS connection unavailable: {reason}"))
        })?
    }
}

impl Drop for EisInput {
    fn drop(&mut self) {
        self.close();
    }
}

async fn run_eis_actor(
    ctx: ei::Context,
    write_fd_raw: OwnedFd,
    target: PointerTarget,
    shared: Arc<Mutex<EisReadView>>,
    shutdown: CancellationToken,
    mut cmd_rx: mpsc::Receiver<EisCmd>,
    ready_tx: oneshot::Sender<Result<(), GuiBackendError>>,
) {
    // SAFETY: `write_fd_raw` is an `OwnedFd` exclusively owned by this `AsyncFd` for its lifetime.
    let write_fd = match unsafe { AsyncFd::register_with_interest(write_fd_raw, Interest::WRITABLE) } {
        Ok(fd) => fd,
        Err(err) => {
            let _ = ready_tx.send(Err(GuiBackendError::Input(format!(
                "failed to register EIS write fd: {err}"
            ))));
            return;
        }
    };

    let init_deadline = tokio::time::Instant::now() + EIS_INIT_TIMEOUT;

    let handshake_res = tokio::select! {
        biased;
        _ = shutdown.cancelled() => {
            let _ = ready_tx.send(Err(GuiBackendError::Input("EIS initialization cancelled".into())));
            return;
        }
        _ = tokio::time::sleep_until(init_deadline) => {
            let _ = ready_tx.send(Err(GuiBackendError::Input(
                "timed out during EIS handshake".into()
            )));
            return;
        }
        res = ctx.handshake_tokio("guild-hands", ei::handshake::ContextType::Sender) => res,
    };

    let (conn, mut events) = match handshake_res {
        Ok(pair) => pair,
        Err(err) => {
            let _ = ready_tx.send(Err(GuiBackendError::Input(format!(
                "EIS handshake failed: {err}"
            ))));
            return;
        }
    };

    let mut state = ActorState::new(target, shared);
    let mut ready_tx = Some(ready_tx);
    let mut scroll_grace_deadline: Option<tokio::time::Instant> = None;

    loop {
        if state.has_core_devices_ready() {
            if state.has_scroll_ready() {
                state.sync_health();
                if let Some(tx) = ready_tx.take() {
                    let _ = tx.send(Ok(()));
                }
                break;
            }
            if scroll_grace_deadline.is_none() {
                scroll_grace_deadline = Some(
                    (tokio::time::Instant::now() + EIS_SCROLL_GRACE).min(init_deadline),
                );
            }
        }
        if let Some(reason) = state.disconnected_reason.clone() {
            if let Some(tx) = ready_tx.take() {
                let _ = tx.send(Err(GuiBackendError::Input(format!(
                    "EIS disconnected during initialization: {reason}"
                ))));
            }
            return;
        }

        let wait_until = scroll_grace_deadline.unwrap_or(init_deadline);
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => {
                if let Some(tx) = ready_tx.take() {
                    let _ = tx.send(Err(GuiBackendError::Input("EIS initialization cancelled".into())));
                }
                return;
            }
            _ = tokio::time::sleep_until(wait_until) => {
                if state.has_core_devices_ready() {
                    state.sync_health();
                    if let Some(tx) = ready_tx.take() {
                        let _ = tx.send(Ok(()));
                    }
                    break;
                }
                if let Some(tx) = ready_tx.take() {
                    let _ = tx.send(Err(GuiBackendError::Input(
                        "timed out waiting for resumed EIS devices and XKB keymap".into()
                    )));
                }
                return;
            }
            item = events.next() => match item {
                Some(Ok(ev)) => {
                    if let Err(err) = handle_ei_event(&ctx, &write_fd, &conn, &mut state, &shutdown, ev).await {
                        state.mark_disconnected(err.to_string());
                    }
                }
                Some(Err(err)) => {
                    tracing::warn!(error = %err, "EIS event stream error during init");
                    state.mark_disconnected(format!("EIS event stream error: {err}"));
                }
                None => {
                    state.mark_disconnected("EIS connection closed during init".into());
                }
            }
        }
    }

    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            item = events.next() => match item {
                Some(Ok(ev)) => {
                    if let Err(err) = handle_ei_event(&ctx, &write_fd, &conn, &mut state, &shutdown, ev).await {
                        tracing::warn!(error = %err, "EIS flush error while handling event");
                        state.mark_disconnected(err.to_string());
                        break;
                    }
                    if state.disconnected_reason.is_some() {
                        break;
                    }
                }
                Some(Err(err)) => {
                    tracing::warn!(error = %err, "EIS event stream error");
                    state.mark_disconnected(format!("EIS event stream error: {err}"));
                    break;
                }
                None => {
                    state.mark_disconnected("EIS connection closed".into());
                    break;
                }
            },
            cmd = cmd_rx.recv() => match cmd {
                Some(cmd) => {
                    let fatal = handle_cmd(
                        &ctx,
                        &write_fd,
                        &conn,
                        &mut state,
                        &shutdown,
                        &mut events,
                        cmd,
                    )
                    .await;
                    if fatal {
                        break;
                    }
                }
                None => break,
            }
        }
    }

    if state.disconnected_reason.is_none() {
        release_all_sync(&ctx, &conn, &mut state);
        for dev in state.emulating_devices.drain() {
            dev.device().stop_emulating(conn.serial());
        }
        let _ = ctx.flush();
    }
    state.mark_disconnected("EIS connection closed".into());
}

type ReleasedByDevice = Vec<(Device, Vec<u32>)>;

fn emit_release_all(conn: &Connection, state: &mut ActorState) -> (ReleasedByDevice, ReleasedByDevice) {
    let ts = monotonic_micros();
    let serial = conn.serial();

    let ready_key_devs: Vec<Device> = state
        .held_keys
        .keys()
        .filter(|dev| state.is_device_ready(dev))
        .cloned()
        .collect();
    let mut sent_keys = Vec::new();
    for dev in ready_key_devs {
        let Some(iface) = state
            .active_keyboard
            .as_ref()
            .filter(|k| k.dev == dev)
            .map(|k| k.iface.clone())
            .or_else(|| dev.interface::<ei::Keyboard>())
        else {
            continue;
        };
        if let Some(keys) = state.held_keys.remove(&dev) {
            let list: Vec<u32> = keys.into_iter().rev().collect();
            if !list.is_empty() {
                for &kc in &list {
                    iface.key(kc, ei::keyboard::KeyState::Released);
                }
                dev.device().frame(serial, ts);
                sent_keys.push((dev, list));
            }
        }
    }

    let ready_btn_devs: Vec<Device> = state
        .held_buttons
        .keys()
        .filter(|dev| state.is_device_ready(dev))
        .cloned()
        .collect();
    let mut sent_buttons = Vec::new();
    for dev in ready_btn_devs {
        let Some(entry) = state.button_devs.iter().find(|b| b.dev == dev) else {
            continue;
        };
        if let Some(codes) = state.held_buttons.remove(&dev) {
            let list: Vec<u32> = codes.into_iter().rev().collect();
            if !list.is_empty() {
                for &code in &list {
                    entry.iface.button(code, ei::button::ButtonState::Released);
                }
                dev.device().frame(serial, ts);
                sent_buttons.push((dev, list));
            }
        }
    }

    (sent_keys, sent_buttons)
}

fn release_all_sync(ctx: &ei::Context, conn: &Connection, state: &mut ActorState) -> bool {
    let (keys, buttons) = emit_release_all(conn, state);
    let emitted = !keys.is_empty() || !buttons.is_empty();
    if emitted {
        let _ = ctx.flush();
    }
    emitted
}

async fn release_all_flushed(
    ctx: &ei::Context,
    write_fd: &AsyncFd<OwnedFd>,
    conn: &Connection,
    state: &mut ActorState,
    shutdown: &CancellationToken,
) -> Result<(), GuiBackendError> {
    let (keys, buttons) = emit_release_all(conn, state);
    if !keys.is_empty() || !buttons.is_empty() {
        let res = flush_context(ctx, write_fd, shutdown, "release all held inputs").await;
        if let Err(err) = res {
            if !is_fatal_flush_err(&Err(err.clone())) {
                for (dev, list) in keys {
                    let entry = state.held_keys.entry(dev).or_default();
                    for kc in list {
                        entry.insert(kc);
                    }
                }
                for (dev, list) in buttons {
                    let entry = state.held_buttons.entry(dev).or_default();
                    for code in list {
                        entry.insert(code);
                    }
                }
            }
            return Err(err);
        }
    }
    Ok(())
}

fn record_if_fatal(state: &mut ActorState, res: &Result<(), GuiBackendError>) -> bool {
    let fatal = is_fatal_flush_err(res);
    if let Err(err) = res
        && fatal
    {
        state.mark_disconnected(err.to_string());
    }
    fatal
}

impl ActorState {
    fn preferred_held_device<'a>(
        &self,
        held: impl IntoIterator<Item = (&'a Device, &'a BTreeSet<u32>)>,
        code: u32,
        preferred: Option<&Device>,
    ) -> Option<Device> {
        held.into_iter()
            .filter(|(_, codes)| codes.contains(&code))
            .max_by_key(|(dev, _)| {
                (
                    self.is_device_ready(dev),
                    preferred.is_some_and(|p| p == *dev),
                )
            })
            .map(|(dev, _)| dev.clone())
    }

    fn queue_button(
        &mut self,
        evdev_code: u32,
        pressed: bool,
    ) -> Result<ei::Device, GuiBackendError> {
        if !pressed
            && let Some(dev) = self.preferred_held_device(&self.held_buttons, evdev_code, None)
        {
            if !self.is_device_ready(&dev) {
                return Err(GuiBackendError::Input(
                    "EIS button device holding press is paused".into(),
                ));
            }
            let Some(entry) = self.button_devs.iter().find(|b| b.dev == dev) else {
                return Err(GuiBackendError::Input(
                    "EIS button device holding press was removed".into(),
                ));
            };
            entry
                .iface
                .button(evdev_code, ei::button::ButtonState::Released);
            if let Some(codes) = self.held_buttons.get_mut(&dev) {
                codes.remove(&evdev_code);
                if codes.is_empty() {
                    self.held_buttons.remove(&dev);
                }
            }
            return Ok(dev.device().clone());
        }
        let Some(entry) = self
            .button_devs
            .iter()
            .find(|b| self.is_device_ready(&b.dev))
        else {
            return Err(GuiBackendError::Input(
                "EIS button device unavailable or paused".into(),
            ));
        };
        let btn_state = if pressed {
            ei::button::ButtonState::Press
        } else {
            ei::button::ButtonState::Released
        };
        entry.iface.button(evdev_code, btn_state);
        let dev = entry.dev.clone();
        if pressed {
            self.held_buttons
                .entry(dev.clone())
                .or_default()
                .insert(evdev_code);
        }
        Ok(dev.device().clone())
    }

    fn queue_key(
        &mut self,
        evdev_keycode: u32,
        pressed: bool,
    ) -> Result<ei::Device, GuiBackendError> {
        let preferred_kbd = self.active_keyboard.as_ref().map(|k| &k.dev);
        if !pressed
            && let Some(dev) =
                self.preferred_held_device(&self.held_keys, evdev_keycode, preferred_kbd)
        {
            if !self.is_device_ready(&dev) {
                return Err(GuiBackendError::Input(
                    "EIS keyboard device holding press is paused".into(),
                ));
            }
            let Some(iface) = self
                .active_keyboard
                .as_ref()
                .filter(|k| k.dev == dev)
                .map(|k| k.iface.clone())
                .or_else(|| dev.interface::<ei::Keyboard>())
            else {
                return Err(GuiBackendError::Input(
                    "EIS keyboard device holding press was removed".into(),
                ));
            };
            iface.key(evdev_keycode, ei::keyboard::KeyState::Released);
            if let Some(keys) = self.held_keys.get_mut(&dev) {
                keys.remove(&evdev_keycode);
                if keys.is_empty() {
                    self.held_keys.remove(&dev);
                }
            }
            return Ok(dev.device().clone());
        }
        let entry = self
            .active_keyboard
            .as_ref()
            .ok_or_else(|| GuiBackendError::Input("EIS keyboard device unavailable".into()))?;
        if !self.is_device_ready(&entry.dev) {
            return Err(GuiBackendError::Input(
                "EIS keyboard device is paused".into(),
            ));
        }
        let key_state = if pressed {
            ei::keyboard::KeyState::Press
        } else {
            ei::keyboard::KeyState::Released
        };
        entry.iface.key(evdev_keycode, key_state);
        let dev = entry.dev.clone();
        if pressed {
            self.held_keys
                .entry(dev.clone())
                .or_default()
                .insert(evdev_keycode);
        }
        Ok(dev.device().clone())
    }
}

async fn handle_cmd<S, E>(
    ctx: &ei::Context,
    write_fd: &AsyncFd<OwnedFd>,
    conn: &Connection,
    state: &mut ActorState,
    shutdown: &CancellationToken,
    events_stream: &mut S,
    cmd: EisCmd,
) -> bool
where
    S: futures_util::Stream<Item = Result<EiEvent, E>> + Unpin,
    E: std::fmt::Display,
{
    match cmd {
        EisCmd::SetStreamSize { size } => {
            state.target.stream_size = size;
            false
        }
        EisCmd::MotionAbsolute { x, y, reply } => {
            let res = async {
                ensure_connected(state)?;
                let (entry, mx, my) = state.resolve_pointer_target(x, y)?;
                entry.iface.motion_absolute(mx, my);
                entry
                    .dev
                    .device()
                    .frame(conn.serial(), monotonic_micros());
                flush_context(ctx, write_fd, shutdown, "pointer motion_absolute").await
            }
            .await;
            let fatal = is_fatal_flush_err(&res);
            if let Err(err) = &res
                && fatal
            {
                state.mark_disconnected(err.to_string());
            }
            let _ = reply.send(res);
            fatal
        }
        EisCmd::Button {
            evdev_code,
            pressed,
            reply,
        } => {
            let res = async {
                ensure_connected(state)?;
                let dev = state.queue_button(evdev_code, pressed)?;
                dev.frame(conn.serial(), monotonic_micros());
                flush_context(ctx, write_fd, shutdown, "pointer button").await
            }
            .await;
            let fatal = record_if_fatal(state, &res);
            let _ = reply.send(res);
            fatal
        }
        EisCmd::ScrollDiscrete { dx, dy, reply } => {
            let res = async {
                ensure_connected(state)?;
                if state.scroll_devs.is_empty() {
                    return Err(GuiBackendError::Input(
                        "EIS scroll device unavailable".into(),
                    ));
                }
                let entry = state
                    .scroll_devs
                    .iter()
                    .find(|s| state.is_device_ready(&s.dev))
                    .ok_or_else(|| GuiBackendError::Input("EIS scroll device is paused".into()))?;
                entry.iface.scroll_discrete(dx, dy);
                entry
                    .dev
                    .device()
                    .frame(conn.serial(), monotonic_micros());
                flush_context(ctx, write_fd, shutdown, "pointer scroll_discrete").await
            }
            .await;
            let fatal = is_fatal_flush_err(&res);
            if let Err(err) = &res
                && fatal
            {
                state.mark_disconnected(err.to_string());
            }
            let _ = reply.send(res);
            fatal
        }
        EisCmd::Key {
            evdev_keycode,
            pressed,
            reply,
        } => {
            let res = async {
                ensure_connected(state)?;
                let dev = state.queue_key(evdev_keycode, pressed)?;
                dev.frame(conn.serial(), monotonic_micros());
                flush_context(ctx, write_fd, shutdown, "keyboard key").await
            }
            .await;
            let fatal = record_if_fatal(state, &res);
            let _ = reply.send(res);
            fatal
        }
        EisCmd::ReleaseAll { reply } => {
            let res = if state.disconnected_reason.is_some() {
                state.held_keys.clear();
                state.held_buttons.clear();
                Ok(())
            } else {
                release_all_flushed(ctx, write_fd, conn, state, shutdown).await
            };
            let fatal = record_if_fatal(state, &res);
            let _ = reply.send(res);
            fatal
        }
        EisCmd::PlayTimeline {
            events,
            cancel,
            cursor_guard,
            reply,
        } => {
            let (res, fatal) = play_timeline_in_actor(
                ctx,
                write_fd,
                conn,
                state,
                shutdown,
                events_stream,
                &events,
                &cancel,
                cursor_guard,
            )
            .await;
            let _ = reply.send(res);
            fatal
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn play_timeline_in_actor<S, E>(
    ctx: &ei::Context,
    write_fd: &AsyncFd<OwnedFd>,
    conn: &Connection,
    state: &mut ActorState,
    shutdown: &CancellationToken,
    events_stream: &mut S,
    events: &[ActorTimelineEvent],
    cancel: &CancellationToken,
    mut cursor_guard: Option<TimelineCursorGuard>,
) -> (Result<ActorTimelineSummary, GuiBackendError>, bool)
where
    S: futures_util::Stream<Item = Result<EiEvent, E>> + Unpin,
    E: std::fmt::Display,
{
    if let Err(err) = ensure_connected(state) {
        return (Err(err), false);
    }
    let start = tokio::time::Instant::now();
    let mut events_played = 0usize;
    let mut max_late_ms = 0.0f64;
    let mut last_pointer_pos: Option<(f64, f64)> = None;
    let mut idx = 0usize;
    let mut aborted = false;
    let mut user_moved_mouse = false;

    while idx < events.len() {
        let target_at = events[idx].at;
        let due = start + target_at;
        let now = tokio::time::Instant::now();
        let gap = due.saturating_duration_since(now);
        let poll_this_gap = cursor_guard
            .as_ref()
            .is_some_and(|g| gap > g.idle_gap_threshold);
        if poll_this_gap && cursor_guard.as_mut().is_some_and(TimelineCursorGuard::cursor_moved) {
            aborted = true;
            user_moved_mouse = true;
            break;
        }
        let poll_interval = cursor_guard
            .as_ref()
            .map(|g| g.poll_interval.max(Duration::from_millis(1)));
        let mut next_poll = if poll_this_gap {
            poll_interval.map(|p| (now + p).min(due))
        } else {
            None
        };
        while tokio::time::Instant::now() < due {
            let wait_until = next_poll.map_or(due, |p| p.min(due));
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => {
                    aborted = true;
                    break;
                }
                _ = cancel.cancelled() => {
                    aborted = true;
                    break;
                }
                item = events_stream.next() => match item {
                    Some(Ok(ev)) => {
                        if let Err(err) = handle_ei_event(ctx, write_fd, conn, state, shutdown, ev).await {
                            state.mark_disconnected(err.to_string());
                            return (Err(err), true);
                        }
                        if state.disconnected_reason.is_some() {
                            return (
                                Err(GuiBackendError::Input(
                                    state.disconnected_reason.clone().unwrap_or_else(|| "EIS disconnected".into()),
                                )),
                                true,
                            );
                        }
                    }
                    Some(Err(err)) => {
                        let msg = format!("EIS event stream error: {err}");
                        state.mark_disconnected(msg.clone());
                        return (Err(GuiBackendError::Input(msg)), true);
                    }
                    None => {
                        state.mark_disconnected("EIS connection closed".into());
                        return (Err(GuiBackendError::Input("EIS connection closed".into())), true);
                    }
                },
                _ = tokio::time::sleep_until(wait_until) => {
                    if poll_this_gap {
                        if cursor_guard.as_mut().is_some_and(TimelineCursorGuard::cursor_moved) {
                            aborted = true;
                            user_moved_mouse = true;
                            break;
                        }
                        let tick_now = tokio::time::Instant::now();
                        if tick_now >= due {
                            break;
                        }
                        next_poll = poll_interval.map(|p| (tick_now + p).min(due));
                    } else {
                        break;
                    }
                }
            }
        }
        if aborted || shutdown.is_cancelled() || cancel.is_cancelled() {
            aborted = true;
            break;
        }
        let late_ms = tokio::time::Instant::now()
            .saturating_duration_since(due)
            .as_secs_f64()
            * 1000.0;
        if late_ms > max_late_ms {
            max_late_ms = late_ms;
        }

        let batch_start = idx;
        while idx < events.len() && events[idx].at == target_at {
            idx += 1;
        }
        let mut frame_devs: Vec<ei::Device> = Vec::new();
        let mut push_dev = |dev: ei::Device| {
            if !frame_devs.contains(&dev) {
                frame_devs.push(dev);
            }
        };
        let mut batch_err: Option<GuiBackendError> = None;
        let mut batch_move_targets: Vec<(f64, f64)> = Vec::new();

        for ev in &events[batch_start..idx] {
            match ev.op {
                ActorTimelineOp::MotionAbsolute { x, y } => match state.resolve_pointer_target(x, y)
                {
                    Ok((entry, mx, my)) => {
                        entry.iface.motion_absolute(mx, my);
                        push_dev(entry.dev.device().clone());
                        last_pointer_pos = Some((x, y));
                        if let Some(guard) = cursor_guard.as_mut() {
                            guard.note_motion((x, y));
                        }
                        batch_move_targets.push((x, y));
                        events_played += 1;
                    }
                    Err(err) => {
                        batch_err = Some(err);
                        break;
                    }
                },
                ActorTimelineOp::Button {
                    evdev_code,
                    pressed,
                } => match state.queue_button(evdev_code, pressed) {
                    Ok(dev) => {
                        push_dev(dev);
                        events_played += 1;
                    }
                    Err(err) => {
                        batch_err = Some(err);
                        break;
                    }
                },
                ActorTimelineOp::Key {
                    evdev_keycode,
                    pressed,
                } => match state.queue_key(evdev_keycode, pressed) {
                    Ok(dev) => {
                        push_dev(dev);
                        events_played += 1;
                    }
                    Err(err) => {
                        batch_err = Some(err);
                        break;
                    }
                },
            }
        }

        if !frame_devs.is_empty() {
            if let Some(guard) = cursor_guard.as_mut() {
                for pos in batch_move_targets {
                    guard.note_inject(pos);
                }
            }
            let ts = monotonic_micros();
            let serial = conn.serial();
            for dev in frame_devs {
                dev.frame(serial, ts);
            }
            let flush_res = flush_context(ctx, write_fd, shutdown, "timeline batch").await;
            if let Err(err) = flush_res {
                let fatal = record_if_fatal(state, &Err(err.clone()));
                if !fatal {
                    let _ = release_all_flushed(ctx, write_fd, conn, state, shutdown).await;
                }
                return (Err(err), fatal);
            }
        }
        if let Some(err) = batch_err {
            let _ = release_all_flushed(ctx, write_fd, conn, state, shutdown).await;
            return (Err(err), false);
        }
    }

    if let Err(err) = release_all_flushed(ctx, write_fd, conn, state, shutdown).await {
        let fatal = record_if_fatal(state, &Err(err.clone()));
        return (Err(err), fatal);
    }

    (
        Ok(ActorTimelineSummary {
            events_played,
            max_late_ms,
            last_pointer_pos,
            aborted,
            user_moved_mouse,
        }),
        false,
    )
}

fn ensure_connected(state: &ActorState) -> Result<(), GuiBackendError> {
    if let Some(reason) = &state.disconnected_reason {
        Err(GuiBackendError::Input(format!(
            "EIS connection unavailable: {reason}"
        )))
    } else {
        Ok(())
    }
}

fn is_fatal_flush_err(res: &Result<(), GuiBackendError>) -> bool {
    matches!(res, Err(GuiBackendError::Input(msg)) if msg.contains("EIS flush failed") || msg.contains("EIS write readiness failed"))
}

/// Flush all queued EIS wire bytes, awaiting socket writability on `EAGAIN`/`EWOULDBLOCK`
/// so partial writes never leave an orphaned `Key::Press` stranded in `reis`'s write buffer.
async fn flush_context(
    ctx: &ei::Context,
    write_fd: &AsyncFd<OwnedFd>,
    shutdown: &CancellationToken,
    op: &str,
) -> Result<(), GuiBackendError> {
    let deadline = tokio::time::Instant::now() + EIS_FLUSH_TIMEOUT;
    loop {
        match ctx.flush() {
            Ok(()) => return Ok(()),
            Err(err) if is_would_block(err) => {
                let guard = tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => {
                        return Err(GuiBackendError::Input(format!(
                            "EIS flush cancelled during {op}"
                        )));
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        return Err(GuiBackendError::Input(format!(
                            "EIS flush failed during {op}: timed out waiting for socket writability"
                        )));
                    }
                    res = write_fd.writable() => res.map_err(|io_err| {
                        GuiBackendError::Input(format!(
                            "EIS write readiness failed during {op}: {io_err}"
                        ))
                    })?,
                };
                match ctx.flush() {
                    Ok(()) => return Ok(()),
                    Err(e) if is_would_block(e) => {
                        let mut guard = guard;
                        guard.clear_ready();
                    }
                    Err(e) => {
                        return Err(GuiBackendError::Input(format!(
                            "EIS flush failed during {op}: {e}"
                        )));
                    }
                }
            }
            Err(err) => {
                return Err(GuiBackendError::Input(format!(
                    "EIS flush failed during {op}: {err}"
                )));
            }
        }
    }
}

fn is_would_block(err: impl Into<std::io::Error>) -> bool {
    err.into().kind() == std::io::ErrorKind::WouldBlock
}

/// `CLOCK_MONOTONIC` timestamp in microseconds, as required by the EIS `ei_device.frame` spec.
pub(crate) fn monotonic_micros() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, properly aligned writable `libc::timespec`.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    if rc == 0 && ts.tv_sec >= 0 && ts.tv_nsec >= 0 {
        (ts.tv_sec as u64)
            .saturating_mul(1_000_000)
            .saturating_add((ts.tv_nsec as u64) / 1_000)
    } else {
        0
    }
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
    while buf.last() == Some(&0) {
        buf.pop();
    }
    String::from_utf8(buf).map_err(|err| format!("EIS keymap is not valid UTF-8: {err}"))
}

async fn handle_ei_event(
    ctx: &ei::Context,
    write_fd: &AsyncFd<OwnedFd>,
    conn: &Connection,
    state: &mut ActorState,
    shutdown: &CancellationToken,
    ev: EiEvent,
) -> Result<(), GuiBackendError> {
    match ev {
        EiEvent::SeatAdded(evt) => {
            evt.seat.bind_capabilities(
                DeviceCapability::PointerAbsolute
                    | DeviceCapability::Button
                    | DeviceCapability::Scroll
                    | DeviceCapability::Keyboard,
            );
            state.seats.push(evt.seat);
            flush_context(ctx, write_fd, shutdown, "seat bind_capabilities").await?;
        }
        EiEvent::SeatRemoved(evt) => {
            tracing::warn!(seat = ?evt.seat, "EIS seat removed");
            state.remove_seat(&evt.seat);
        }
        EiEvent::DeviceAdded(evt) => {
            let dev = evt.device;
            // Per ei_device v3 spec: sender clients MUST send `ready` once after `done`.
            if dev.device().version() >= 3 {
                dev.device().ready();
                flush_context(ctx, write_fd, shutdown, "device ready").await?;
            }
            if let Some(ptr) = dev.interface::<ei::PointerAbsolute>() {
                let regions: Vec<RegionSnapshot> =
                    dev.regions().iter().map(RegionSnapshot::from).collect();
                tracing::debug!(
                    device = ?dev.name(),
                    ?regions,
                    "registered EIS PointerAbsolute device"
                );
                state.pointer_abs_devs.push(PointerAbsEntry {
                    dev: dev.clone(),
                    iface: ptr,
                    regions,
                });
            }
            if let Some(btn) = dev.interface::<ei::Button>() {
                state.button_devs.push(ButtonEntry {
                    dev: dev.clone(),
                    iface: btn,
                });
            }
            if let Some(scroll) = dev.interface::<ei::Scroll>() {
                state.scroll_devs.push(ScrollEntry {
                    dev: dev.clone(),
                    iface: scroll,
                });
            }
            if let Some(kbd) = dev.interface::<ei::Keyboard>() {
                if let Some(km) = dev.keymap() {
                    match read_keymap_fd(km) {
                        Ok(text) => {
                            // Always reset to group 0 for a newly added keyboard unless
                            // KeyboardModifiers already arrived specifically for THIS device.
                            let group = state.pending_groups.remove(&dev).unwrap_or(0);
                            match KeymapLookup::from_keymap_string(&text, group) {
                                Ok(lookup) => {
                                    tracing::info!(
                                        device = ?dev.name(),
                                        group = lookup.layout(),
                                        "loaded live EIS XKB keymap"
                                    );
                                    let active_group = lookup.layout();
                                    state.active_keyboard = Some(KeyboardEntry {
                                        dev: dev.clone(),
                                        iface: kbd,
                                        keymap_text: text,
                                        active_group,
                                    });
                                    state.publish_keymap(Some(lookup));
                                }
                                Err(err) => {
                                    tracing::warn!(error = %err, "failed to parse EIS XKB keymap");
                                }
                            }
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "failed to read EIS keymap fd");
                        }
                    }
                } else {
                    tracing::debug!(
                        device = ?dev.name(),
                        "ignoring EIS keyboard device without XKB keymap"
                    );
                }
            }
            state.sync_health();
        }
        EiEvent::DeviceResumed(evt) => {
            let dev = evt.device;
            state.resumed_devices.insert(dev.clone());
            if !state.emulating_devices.contains(&dev) {
                let seq = state.next_sequence();
                dev.device().start_emulating(conn.serial(), seq);
                flush_context(ctx, write_fd, shutdown, "device start_emulating").await?;
                state.emulating_devices.insert(dev);
            }
            state.sync_health();
        }
        EiEvent::DevicePaused(evt) => {
            let dev = evt.device;
            tracing::debug!(device = ?dev.name(), "EIS device paused");
            state.resumed_devices.remove(&dev);
            state.emulating_devices.remove(&dev);
            state.sync_health();
        }
        EiEvent::DeviceRemoved(evt) => {
            tracing::debug!(device = ?evt.device.name(), "EIS device removed");
            state.remove_device(&evt.device);
        }
        EiEvent::KeyboardModifiers(evt) => {
            if let Some(kbd) = state.active_keyboard.as_mut() {
                if kbd.dev == evt.device {
                    if kbd.active_group != evt.group {
                        match KeymapLookup::from_keymap_string(&kbd.keymap_text, evt.group) {
                            Ok(lookup) => {
                                kbd.active_group = lookup.layout();
                                tracing::debug!(
                                    group = kbd.active_group,
                                    "updated active EIS XKB layout group"
                                );
                                state.publish_keymap(Some(lookup));
                            }
                            Err(err) => {
                                tracing::warn!(
                                    group = evt.group,
                                    error = %err,
                                    "failed to rebuild XKB keymap lookup for new group"
                                );
                            }
                        }
                    }
                } else {
                    // Record per-device pending group without corrupting the active keyboard.
                    state.pending_groups.insert(evt.device, evt.group);
                }
            } else {
                // Modifiers arrived before DeviceAdded finished: save for when this device registers.
                state.pending_groups.insert(evt.device, evt.group);
            }
        }
        EiEvent::Disconnected(evt) => {
            let msg = evt
                .explanation
                .unwrap_or_else(|| format!("{:?}", evt.reason));
            tracing::warn!(reason = %msg, "EIS server disconnected");
            state.mark_disconnected(msg);
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::os::fd::AsRawFd;
    use std::sync::atomic::{AtomicBool, Ordering};

    use reis::eis;
    use reis::handshake::EisHandshaker;
    use xkbcommon::xkb::{CONTEXT_NO_FLAGS, Context, KEYMAP_COMPILE_NO_FLAGS, KEYMAP_FORMAT_TEXT_V1, Keymap};

    #[test]
    fn map_coords_handles_offset_and_hidpi_scale_regions() {
        let right = RegionSnapshot {
            x: 1920,
            y: 0,
            width: 1920,
            height: 1080,
            scale: 1.0,
            mapping_id: Some("DP-2".into()),
        };
        assert_eq!(
            map_coords_to_region(100.0, 200.0, (1920, 1080), Some(&right)),
            (2020.0, 200.0)
        );

        let hidpi = RegionSnapshot {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale: 2.0,
            mapping_id: Some("eDP-1".into()),
        };
        assert_eq!(
            map_coords_to_region(2500.0, 1500.0, (3840, 2160), Some(&hidpi)),
            (1250.0, 750.0)
        );

        assert_eq!(
            map_coords_to_region(9999.0, 9999.0, (3840, 2160), Some(&hidpi)),
            (1919.0, 1079.0)
        );
    }

    #[test]
    fn monotonic_micros_matches_clock_monotonic() {
        let a = monotonic_micros();
        std::thread::sleep(Duration::from_millis(5));
        let b = monotonic_micros();
        assert!(b > a, "monotonic_micros did not advance: {a} -> {b}");
        assert!(b - a < 5_000_000, "delta implausibly large: {}", b - a);
        assert!(a < 1_000_000_000_000_000, "looks like CLOCK_REALTIME: {a}");
    }

    fn keymap_file(layout: &str, variant: &str) -> (File, u32) {
        let ctx = Context::new(CONTEXT_NO_FLAGS);
        let km = Keymap::new_from_names(
            &ctx,
            "",
            "",
            layout,
            variant,
            None,
            KEYMAP_COMPILE_NO_FLAGS,
        )
        .expect("compile test keymap");
        let text = km.get_as_string(KEYMAP_FORMAT_TEXT_V1);
        let mut bytes = text.into_bytes();
        bytes.push(0);
        let size = bytes.len() as u32;
        let path = std::env::temp_dir().join(format!(
            "guild-eis-km-{}-{}-{}.xkb",
            std::process::id(),
            monotonic_micros(),
            layout.replace(',', "_")
        ));
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .expect("create keymap temp file");
        let _ = std::fs::remove_file(&path);
        f.write_all(&bytes).expect("write keymap");
        (f, size)
    }

    fn make_socketpair() -> (OwnedFd, UnixStream) {
        let (client, server) = UnixStream::pair().expect("socketpair");
        server.set_nonblocking(true).expect("server nonblocking");
        (OwnedFd::from(client), server)
    }

    fn drain_server(ctx: &eis::Context) -> Vec<eis::Request> {
        let mut out = Vec::new();
        loop {
            match ctx.read() {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
            while let Some(res) = ctx.pending_request() {
                if let reis::PendingRequestResult::Request(req) = res {
                    out.push(req);
                }
            }
        }
        while let Some(res) = ctx.pending_request() {
            if let reis::PendingRequestResult::Request(req) = res {
                out.push(req);
            }
        }
        out
    }

    fn run_server_handshake(ctx: &eis::Context) -> reis::handshake::EisHandshakeResp {
        let mut hs = EisHandshaker::new(ctx, 1);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            for req in drain_server(ctx) {
                if let Some(resp) = hs.handle_request(req).expect("handshake req") {
                    let _ = ctx.flush();
                    return resp;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("server handshake timed out");
    }

    fn setup_seat(conn: &eis::Connection, ctx: &eis::Context) -> eis::Seat {
        let seat = conn.seat(1);
        seat.name("default");
        seat.capability(1 << 0, "ei_pointer_absolute");
        seat.capability(1 << 1, "ei_button");
        seat.capability(1 << 2, "ei_scroll");
        seat.capability(1 << 3, "ei_keyboard");
        seat.done();
        let _ = ctx.flush();
        seat
    }

    fn add_keyboard(
        seat: &eis::Seat,
        dev_ver: u32,
        name: &str,
        layout: Option<(&str, &str)>,
        ctx: &eis::Context,
    ) -> (eis::Device, eis::Keyboard) {
        let dev = seat.device(dev_ver);
        dev.name(name);
        dev.device_type(eis::device::DeviceType::Virtual);
        let kbd = dev.interface::<eis::Keyboard>(1);
        if let Some((lay, var)) = layout {
            let (file, size) = keymap_file(lay, var);
            kbd.keymap(eis::keyboard::KeymapType::Xkb, size, file.as_fd());
        }
        dev.done();
        let _ = ctx.flush();
        (dev, kbd)
    }

    type TestRegionSpec<'a> = (u32, u32, u32, u32, f32, Option<&'a str>);

    fn add_pointer_abs(
        seat: &eis::Seat,
        dev_ver: u32,
        name: &str,
        regions: &[TestRegionSpec<'_>],
        with_button: bool,
        with_scroll: bool,
        ctx: &eis::Context,
    ) -> (eis::Device, eis::PointerAbsolute) {
        let dev = seat.device(dev_ver);
        dev.name(name);
        dev.device_type(eis::device::DeviceType::Virtual);
        for &(x, y, w, h, scale, mid) in regions {
            if let Some(id) = mid {
                dev.region_mapping_id(id);
            }
            dev.region(x, y, w, h, scale);
        }
        let ptr = dev.interface::<eis::PointerAbsolute>(1);
        if with_button {
            let _ = dev.interface::<eis::Button>(1);
        }
        if with_scroll {
            let _ = dev.interface::<eis::Scroll>(1);
        }
        dev.done();
        let _ = ctx.flush();
        (dev, ptr)
    }

    fn count_eis_reader_threads() -> usize {
        let Ok(entries) = std::fs::read_dir("/proc/self/task") else {
            return 0;
        };
        entries
            .flatten()
            .filter(|e| {
                std::fs::read_to_string(e.path().join("comm"))
                    .map(|s| s.trim() == "guild-eis-reader")
                    .unwrap_or(false)
            })
            .count()
    }

    #[tokio::test]
    async fn eis_v3_ready_resumed_delayed_scroll_and_monotonic_frames() {
        let (client_fd, server_sock) = make_socketpair();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        #[derive(Default)]
        struct Log {
            ready_count: usize,
            start_emulating_count: usize,
            events_before_emulating: usize,
            frame_times: Vec<u64>,
            scroll_deltas: Vec<(i32, i32)>,
        }
        let log = Arc::new(Mutex::new(Log::default()));
        let log_bg = Arc::clone(&log);

        let server_thread = std::thread::spawn(move || {
            let ctx = eis::Context::new(server_sock).expect("server ctx");
            let resp = run_server_handshake(&ctx);
            let dev_ver = *resp.negotiated_interfaces.get("ei_device").unwrap_or(&1);
            assert!(dev_ver >= 3, "expected ei_device v3, got {dev_ver}");
            let seat = setup_seat(&resp.connection, &ctx);

            // Wait for seat bind.
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                if drain_server(&ctx)
                    .iter()
                    .any(|r| matches!(r, eis::Request::Seat(_, eis::seat::Request::Bind { .. })))
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }

            // Advertise keyboard + pointer (NO scroll yet) at ei_device v3.
            let (kbd_dev, _) = add_keyboard(&seat, dev_ver, "kbd-0", Some(("us", "")), &ctx);
            let (ptr_dev, _) = add_pointer_abs(
                &seat,
                dev_ver,
                "ptr-0",
                &[(0, 0, 1920, 1080, 1.0, Some("eDP-1"))],
                true,
                false,
                &ctx,
            );

            // Spec-compliant v3 server: ONLY send `resumed` AFTER receiving `ready` for each device!
            let mut resumed_set = HashSet::new();
            let mut emulating_set = HashSet::new();
            let mut serial = 2u32;
            let mut scroll_dev: Option<eis::Device> = None;
            let started = std::time::Instant::now();

            while !stop_bg.load(Ordering::Relaxed) {
                // Add a separate scroll device 60ms later.
                if scroll_dev.is_none() && started.elapsed() >= Duration::from_millis(60) {
                    let sdev = seat.device(dev_ver);
                    sdev.name("scroll-0");
                    sdev.device_type(eis::device::DeviceType::Virtual);
                    let _ = sdev.interface::<eis::Scroll>(1);
                    sdev.done();
                    let _ = ctx.flush();
                    scroll_dev = Some(sdev);
                }

                for req in drain_server(&ctx) {
                    match req {
                        eis::Request::Device(d, eis::device::Request::Ready) => {
                            log_bg.lock().unwrap().ready_count += 1;
                            // Delay resumed slightly to test connect() waits for resumed+emulating.
                            std::thread::sleep(Duration::from_millis(25));
                            d.resumed(serial);
                            serial += 1;
                            let _ = ctx.flush();
                            resumed_set.insert(d);
                        }
                        eis::Request::Device(d, eis::device::Request::StartEmulating { .. }) => {
                            log_bg.lock().unwrap().start_emulating_count += 1;
                            emulating_set.insert(d);
                        }
                        eis::Request::Device(_d, eis::device::Request::Frame { timestamp, .. }) => {
                            log_bg.lock().unwrap().frame_times.push(timestamp);
                        }
                        eis::Request::Keyboard(_, eis::keyboard::Request::Key { .. }) => {
                            if !emulating_set.contains(&kbd_dev) {
                                log_bg.lock().unwrap().events_before_emulating += 1;
                            }
                        }
                        eis::Request::PointerAbsolute(
                            _,
                            eis::pointer_absolute::Request::MotionAbsolute { .. },
                        ) => {
                            if !emulating_set.contains(&ptr_dev) {
                                log_bg.lock().unwrap().events_before_emulating += 1;
                            }
                        }
                        eis::Request::Scroll(
                            _,
                            eis::scroll::Request::ScrollDiscrete { x, y },
                        ) => {
                            log_bg.lock().unwrap().scroll_deltas.push((x, y));
                        }
                        _ => {}
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });

        let eis = EisInput::connect(
            client_fd,
            PointerTarget {
                mapping_id: Some("eDP-1".into()),
                position: Some((0, 0)),
                stream_size: (1920, 1080),
            },
        )
        .await
        .expect("v3 connect must succeed after ready+resumed+scroll");

        eis.motion_absolute(100.0, 200.0).await.expect("motion");
        eis.key(30, true).await.expect("key down");
        eis.key(30, false).await.expect("key up");
        eis.scroll_discrete(0, 120)
            .await
            .expect("immediate scroll on delayed scroll_dev");

        tokio::time::sleep(Duration::from_millis(30)).await;
        eis.close();
        stop.store(true, Ordering::Relaxed);
        server_thread.join().unwrap();

        let mono_now = monotonic_micros();
        let l = log.lock().unwrap();
        assert_eq!(l.ready_count, 3, "expected ready() for kbd, ptr, scroll");
        assert_eq!(l.start_emulating_count, 3);
        assert_eq!(l.events_before_emulating, 0);
        assert_eq!(l.scroll_deltas, vec![(0, 120)]);
        assert!(!l.frame_times.is_empty());
        for &ft in &l.frame_times {
            let diff = mono_now.abs_diff(ft);
            assert!(
                diff < 5_000_000,
                "frame time {ft} not CLOCK_MONOTONIC (mono_now={mono_now}, diff={diff})"
            );
        }
    }

    #[tokio::test]
    async fn eis_paused_devices_reject_input_and_resume_cleanly() {
        let (client_fd, server_sock) = make_socketpair();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let pause_now = Arc::new(AtomicBool::new(false));
        let pause_bg = Arc::clone(&pause_now);
        let resume_now = Arc::new(AtomicBool::new(false));
        let resume_bg = Arc::clone(&resume_now);
        let paused_violations = Arc::new(Mutex::new(0usize));
        let pv_bg = Arc::clone(&paused_violations);

        let server_thread = std::thread::spawn(move || {
            let ctx = eis::Context::new(server_sock).expect("ctx");
            let resp = run_server_handshake(&ctx);
            let dev_ver = *resp.negotiated_interfaces.get("ei_device").unwrap_or(&1);
            let seat = setup_seat(&resp.connection, &ctx);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                if drain_server(&ctx)
                    .iter()
                    .any(|r| matches!(r, eis::Request::Seat(_, eis::seat::Request::Bind { .. })))
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            let (kbd_dev, _) = add_keyboard(&seat, dev_ver, "kbd", Some(("us", "")), &ctx);
            let (ptr_dev, _) = add_pointer_abs(
                &seat,
                dev_ver,
                "ptr",
                &[(0, 0, 1920, 1080, 1.0, None)],
                true,
                true,
                &ctx,
            );
            let mut serial = 2u32;
            let mut is_paused = false;
            let mut sent_pause = false;
            let mut sent_resume = false;

            while !stop_bg.load(Ordering::Relaxed) {
                if pause_bg.load(Ordering::Relaxed) && !sent_pause {
                    kbd_dev.paused(serial);
                    serial += 1;
                    ptr_dev.paused(serial);
                    serial += 1;
                    let _ = ctx.flush();
                    is_paused = true;
                    sent_pause = true;
                }
                if resume_bg.load(Ordering::Relaxed) && !sent_resume {
                    kbd_dev.resumed(serial);
                    serial += 1;
                    ptr_dev.resumed(serial);
                    serial += 1;
                    let _ = ctx.flush();
                    is_paused = false;
                    sent_resume = true;
                }
                for req in drain_server(&ctx) {
                    match req {
                        eis::Request::Device(d, eis::device::Request::Ready) => {
                            d.resumed(serial);
                            serial += 1;
                            let _ = ctx.flush();
                        }
                        eis::Request::Keyboard(_, eis::keyboard::Request::Key { .. })
                        | eis::Request::PointerAbsolute(
                            _,
                            eis::pointer_absolute::Request::MotionAbsolute { .. },
                        )
                        | eis::Request::Button(_, eis::button::Request::Button { .. })
                        | eis::Request::Scroll(_, eis::scroll::Request::ScrollDiscrete { .. })
                            if is_paused =>
                        {
                            *pv_bg.lock().unwrap() += 1;
                        }
                        _ => {}
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });

        let eis = EisInput::connect(client_fd, PointerTarget::default())
            .await
            .expect("connect");

        pause_now.store(true, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(40)).await;

        assert!(
            eis.key(30, true)
                .await
                .unwrap_err()
                .to_string()
                .contains("paused")
        );
        assert!(
            eis.motion_absolute(10.0, 20.0)
                .await
                .unwrap_err()
                .to_string()
                .contains("paused")
        );
        assert!(
            eis.button(0x110, true)
                .await
                .unwrap_err()
                .to_string()
                .contains("paused")
        );
        assert!(
            eis.scroll_discrete(0, 120)
                .await
                .unwrap_err()
                .to_string()
                .contains("paused")
        );

        resume_now.store(true, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(40)).await;
        eis.key(30, true).await.expect("key works after resume");
        eis.key(30, false).await.expect("key up works after resume");

        eis.close();
        stop.store(true, Ordering::Relaxed);
        server_thread.join().unwrap();
        assert_eq!(*paused_violations.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn eis_multimonitor_regions_mapping_id_and_hidpi_scale() {
        for (target, send_pt, expected_dev, expected_xy) in [
            (
                PointerTarget {
                    mapping_id: Some("DP-1".into()),
                    position: Some((0, 0)),
                    stream_size: (1920, 1080),
                },
                (100.0, 200.0),
                "ptr-left",
                (100.0f32, 200.0f32),
            ),
            (
                PointerTarget {
                    mapping_id: Some("DP-2".into()),
                    position: Some((1920, 0)),
                    stream_size: (3840, 2160),
                },
                (2500.0, 1500.0),
                "ptr-right",
                (3170.0f32, 750.0f32),
            ),
        ] {
            let (client_fd, server_sock) = make_socketpair();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let rx_motions = Arc::new(Mutex::new(Vec::<(String, f32, f32)>::new()));
            let rx_bg = Arc::clone(&rx_motions);

            let server_thread = std::thread::spawn(move || {
                let ctx = eis::Context::new(server_sock).expect("ctx");
                let resp = run_server_handshake(&ctx);
                let dev_ver = *resp.negotiated_interfaces.get("ei_device").unwrap_or(&1);
                let seat = setup_seat(&resp.connection, &ctx);
                let deadline = std::time::Instant::now() + Duration::from_secs(2);
                while std::time::Instant::now() < deadline {
                    if drain_server(&ctx)
                        .iter()
                        .any(|r| matches!(r, eis::Request::Seat(_, eis::seat::Request::Bind { .. })))
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                let _ = add_keyboard(&seat, dev_ver, "kbd", Some(("us", "")), &ctx);
                let (_, ptr_l) = add_pointer_abs(
                    &seat,
                    dev_ver,
                    "ptr-left",
                    &[(0, 0, 1920, 1080, 1.0, Some("DP-1"))],
                    true,
                    true,
                    &ctx,
                );
                let (_, ptr_r) = add_pointer_abs(
                    &seat,
                    dev_ver,
                    "ptr-right",
                    &[(1920, 0, 1920, 1080, 2.0, Some("DP-2"))],
                    true,
                    true,
                    &ctx,
                );
                let mut serial = 2u32;
                while !stop_bg.load(Ordering::Relaxed) {
                    for req in drain_server(&ctx) {
                        match req {
                            eis::Request::Device(d, eis::device::Request::Ready) => {
                                d.resumed(serial);
                                serial += 1;
                                let _ = ctx.flush();
                            }
                            eis::Request::PointerAbsolute(
                                p,
                                eis::pointer_absolute::Request::MotionAbsolute { x, y },
                            ) => {
                                let name = if p == ptr_l {
                                    "ptr-left"
                                } else if p == ptr_r {
                                    "ptr-right"
                                } else {
                                    "unknown"
                                };
                                rx_bg.lock().unwrap().push((name.to_owned(), x, y));
                            }
                            _ => {}
                        }
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            });

            let eis = EisInput::connect(client_fd, target).await.expect("connect");
            // Give second pointer device a beat to finish resumed if connect returned on first.
            tokio::time::sleep(Duration::from_millis(30)).await;
            eis.motion_absolute(send_pt.0, send_pt.1)
                .await
                .expect("motion");
            tokio::time::sleep(Duration::from_millis(25)).await;
            eis.close();
            stop.store(true, Ordering::Relaxed);
            server_thread.join().unwrap();

            let motions = rx_motions.lock().unwrap().clone();
            assert_eq!(
                motions,
                vec![(expected_dev.to_owned(), expected_xy.0, expected_xy.1)]
            );
        }
    }

    #[tokio::test]
    async fn eis_wouldblock_backpressure_flushes_cleanly_with_no_stuck_modifiers() {
        let (client_fd, server_sock) = make_socketpair();
        // Shrink client socket send buffer so backpressure triggers rapidly and deterministically.
        let small_buf: libc::c_int = 4096;
        unsafe {
            libc::setsockopt(
                client_fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                &small_buf as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let pause_reading = Arc::new(AtomicBool::new(false));
        let pause_read_bg = Arc::clone(&pause_reading);
        let key_events = Arc::new(Mutex::new(Vec::<(u32, eis::keyboard::KeyState)>::new()));
        let ke_bg = Arc::clone(&key_events);

        let server_thread = std::thread::spawn(move || {
            let ctx = eis::Context::new(server_sock).expect("ctx");
            let resp = run_server_handshake(&ctx);
            let dev_ver = *resp.negotiated_interfaces.get("ei_device").unwrap_or(&1);
            let seat = setup_seat(&resp.connection, &ctx);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                if drain_server(&ctx)
                    .iter()
                    .any(|r| matches!(r, eis::Request::Seat(_, eis::seat::Request::Bind { .. })))
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            let _ = add_keyboard(&seat, dev_ver, "kbd", Some(("us", "")), &ctx);
            let _ = add_pointer_abs(
                &seat,
                dev_ver,
                "ptr",
                &[(0, 0, 1920, 1080, 1.0, None)],
                true,
                true,
                &ctx,
            );
            let mut serial = 2u32;
            while !stop_bg.load(Ordering::Relaxed) {
                if pause_read_bg.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                for req in drain_server(&ctx) {
                    match req {
                        eis::Request::Device(d, eis::device::Request::Ready) => {
                            d.resumed(serial);
                            serial += 1;
                            let _ = ctx.flush();
                        }
                        eis::Request::Keyboard(_, eis::keyboard::Request::Key { key, state }) => {
                            ke_bg.lock().unwrap().push((key, state));
                        }
                        _ => {}
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });

        let eis = EisInput::connect(client_fd, PointerTarget::default())
            .await
            .expect("connect");

        // Pause server reading briefly to induce real EAGAIN/WouldBlock backpressure,
        // then resume reading 80ms later so flush_context must await writability cleanly.
        pause_reading.store(true, Ordering::Relaxed);
        let pr = Arc::clone(&pause_reading);
        let unpause = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            pr.store(false, Ordering::Relaxed);
        });

        for i in 0..400 {
            eis.motion_absolute((i % 500) as f64, 100.0)
                .await
                .expect("backpressure motion should await writability, not fail");
        }
        let chord = eis.lookup_char('A').expect("Shift+a");
        let cancel = CancellationToken::new();
        let eis_ref = &eis;
        crate::keymap::send_key_chord(
            &cancel,
            &chord,
            Duration::ZERO,
            Duration::ZERO,
            |kc, st| async move {
                eis_ref
                    .key(
                        kc,
                        matches!(st, ashpd::desktop::remote_desktop::KeyState::Pressed),
                    )
                    .await
            },
        )
        .await
        .expect("Shift+A under backpressure");

        unpause.await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        eis.close();
        stop.store(true, Ordering::Relaxed);
        server_thread.join().unwrap();

        let keys = key_events.lock().unwrap().clone();
        assert_eq!(
            keys,
            vec![
                (42, eis::keyboard::KeyState::Press),
                (30, eis::keyboard::KeyState::Press),
                (30, eis::keyboard::KeyState::Released),
                (42, eis::keyboard::KeyState::Released),
            ]
        );
    }

    #[tokio::test]
    async fn eis_concurrent_pings_never_interleave_between_key_and_frame() {
        let (client_fd, server_sock) = make_socketpair();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let stats = Arc::new(Mutex::new((0usize, 0usize))); // (ping_dones, interleaved)
        let stats_bg = Arc::clone(&stats);

        let server_thread = std::thread::spawn(move || {
            let ctx = eis::Context::new(server_sock).expect("ctx");
            let resp = run_server_handshake(&ctx);
            let dev_ver = *resp.negotiated_interfaces.get("ei_device").unwrap_or(&1);
            let seat = setup_seat(&resp.connection, &ctx);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                if drain_server(&ctx)
                    .iter()
                    .any(|r| matches!(r, eis::Request::Seat(_, eis::seat::Request::Bind { .. })))
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            let _ = add_keyboard(&seat, dev_ver, "kbd", Some(("us", "")), &ctx);
            let _ = add_pointer_abs(
                &seat,
                dev_ver,
                "ptr",
                &[(0, 0, 1920, 1080, 1.0, None)],
                true,
                true,
                &ctx,
            );
            let mut serial = 2u32;
            let mut in_key_frame = false;
            let mut pings_sent = 0usize;
            let mut ready_seen = 0usize;

            while !stop_bg.load(Ordering::Relaxed) {
                if ready_seen >= 2 && pings_sent < 80 {
                    let _p = resp.connection.ping(1);
                    let _ = ctx.flush();
                    pings_sent += 1;
                }
                for req in drain_server(&ctx) {
                    match req {
                        eis::Request::Device(d, eis::device::Request::Ready) => {
                            ready_seen += 1;
                            d.resumed(serial);
                            serial += 1;
                            let _ = ctx.flush();
                        }
                        eis::Request::Keyboard(_, eis::keyboard::Request::Key { .. }) => {
                            in_key_frame = true;
                        }
                        eis::Request::Device(_, eis::device::Request::Frame { .. }) => {
                            in_key_frame = false;
                        }
                        eis::Request::Pingpong(_, eis::pingpong::Request::Done { .. }) => {
                            let mut st = stats_bg.lock().unwrap();
                            st.0 += 1;
                            if in_key_frame {
                                st.1 += 1;
                            }
                        }
                        _ => {}
                    }
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });

        let eis = EisInput::connect(client_fd, PointerTarget::default())
            .await
            .expect("connect");

        for i in 0..300 {
            eis.key(30, i % 2 == 0).await.expect("key");
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
        eis.close();
        stop.store(true, Ordering::Relaxed);
        server_thread.join().unwrap();

        let (ping_dones, interleaved) = *stats.lock().unwrap();
        assert!(ping_dones > 0, "expected server pings to be answered");
        assert_eq!(
            interleaved, 0,
            "ping.done interleaved between key() and frame() {interleaved} times"
        );
    }

    #[tokio::test]
    async fn eis_handshake_drop_leaks_zero_threads() {
        let (client_fd, _stalled_server_sock) = make_socketpair();
        let before = count_eis_reader_threads();

        let fut = EisInput::connect(client_fd, PointerTarget::default());
        let timed_out = tokio::time::timeout(Duration::from_millis(150), fut)
            .await
            .is_err();
        assert!(timed_out, "stalled handshake should not succeed");

        // Give OS a moment to reap the joined thread.
        tokio::time::sleep(Duration::from_millis(30)).await;
        let after = count_eis_reader_threads();
        assert!(
            after <= before,
            "leaked guild-eis-reader thread after connect drop: before={before}, after={after}"
        );
    }

    #[tokio::test]
    async fn eis_device_removed_and_seat_removed_mark_unhealthy() {
        for remove_seat in [false, true] {
            let (client_fd, server_sock) = make_socketpair();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let trigger = Arc::new(AtomicBool::new(false));
            let trigger_bg = Arc::clone(&trigger);

            let server_thread = std::thread::spawn(move || {
                let ctx = eis::Context::new(server_sock).expect("ctx");
                let resp = run_server_handshake(&ctx);
                let dev_ver = *resp.negotiated_interfaces.get("ei_device").unwrap_or(&1);
                let seat = setup_seat(&resp.connection, &ctx);
                let deadline = std::time::Instant::now() + Duration::from_secs(2);
                while std::time::Instant::now() < deadline {
                    if drain_server(&ctx)
                        .iter()
                        .any(|r| matches!(r, eis::Request::Seat(_, eis::seat::Request::Bind { .. })))
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                let (kbd_dev, _) = add_keyboard(&seat, dev_ver, "kbd", Some(("us", "")), &ctx);
                let (ptr_dev, _) = add_pointer_abs(
                    &seat,
                    dev_ver,
                    "ptr",
                    &[(0, 0, 1920, 1080, 1.0, None)],
                    true,
                    true,
                    &ctx,
                );
                let mut serial = 2u32;
                let mut triggered = false;
                while !stop_bg.load(Ordering::Relaxed) {
                    if trigger_bg.load(Ordering::Relaxed) && !triggered {
                        if remove_seat {
                            seat.destroyed(serial);
                            serial += 1;
                        } else {
                            kbd_dev.destroyed(serial);
                            serial += 1;
                            ptr_dev.destroyed(serial);
                            serial += 1;
                        }
                        let _ = ctx.flush();
                        triggered = true;
                    }
                    for req in drain_server(&ctx) {
                        if let eis::Request::Device(d, eis::device::Request::Ready) = req {
                            d.resumed(serial);
                            serial += 1;
                            let _ = ctx.flush();
                        }
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            });

            let eis = EisInput::connect(client_fd, PointerTarget::default())
                .await
                .expect("connect");
            assert!(eis.is_healthy());
            trigger.store(true, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(
                !eis.is_healthy(),
                "expected is_healthy()==false after remove_seat={remove_seat}"
            );
            eis.close();
            stop.store(true, Ordering::Relaxed);
            server_thread.join().unwrap();
        }
    }

    #[tokio::test]
    async fn eis_live_keyboard_replacement_and_modifiers_isolation() {
        let (client_fd, server_sock) = make_socketpair();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let phase = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let phase_bg = Arc::clone(&phase);
        let kbd_routed = Arc::new(Mutex::new(Vec::<String>::new()));
        let kr_bg = Arc::clone(&kbd_routed);

        let server_thread = std::thread::spawn(move || {
            let ctx = eis::Context::new(server_sock).expect("ctx");
            let resp = run_server_handshake(&ctx);
            let dev_ver = *resp.negotiated_interfaces.get("ei_device").unwrap_or(&1);
            let seat = setup_seat(&resp.connection, &ctx);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                if drain_server(&ctx)
                    .iter()
                    .any(|r| matches!(r, eis::Request::Seat(_, eis::seat::Request::Bind { .. })))
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            let (kbd0_dev, kbd0) = add_keyboard(&seat, dev_ver, "kbd-0", Some(("us,de", "")), &ctx);
            let _ = add_pointer_abs(
                &seat,
                dev_ver,
                "ptr",
                &[(0, 0, 1920, 1080, 1.0, None)],
                true,
                true,
                &ctx,
            );
            let mut serial = 2u32;
            let mut done_phase = 0u8;
            let mut kbd_nokm: Option<eis::Keyboard> = None;
            let mut kbd1: Option<eis::Keyboard> = None;

            while !stop_bg.load(Ordering::Relaxed) {
                let p = phase_bg.load(Ordering::Relaxed);
                if p == 1 && done_phase < 1 {
                    // Switch kbd-0 to group 1 (de).
                    kbd0.modifiers(serial, 0, 0, 0, 1);
                    serial += 1;
                    // Add a secondary keyboard with NO keymap — must NOT overwrite kbd-0!
                    let (_, nokm) = add_keyboard(&seat, dev_ver, "kbd-nokm", None, &ctx);
                    kbd_nokm = Some(nokm);
                    let _ = ctx.flush();
                    done_phase = 1;
                } else if p == 2 && done_phase < 2 {
                    // Replace kbd-0 with kbd-1 (fr,us at default group 0 = FR).
                    kbd0_dev.destroyed(serial);
                    serial += 1;
                    let (_, k1) = add_keyboard(&seat, dev_ver, "kbd-1", Some(("fr,us", "")), &ctx);
                    kbd1 = Some(k1);
                    let _ = ctx.flush();
                    done_phase = 2;
                } else if p == 3 && done_phase < 3 {
                    // Non-active kbd_nokm sends group=1 — must NOT corrupt kbd-1!
                    if let Some(nokm) = &kbd_nokm {
                        nokm.modifiers(serial, 0, 0, 0, 1);
                        serial += 1;
                        let _ = ctx.flush();
                    }
                    done_phase = 3;
                }

                for req in drain_server(&ctx) {
                    match req {
                        eis::Request::Device(d, eis::device::Request::Ready) => {
                            d.resumed(serial);
                            serial += 1;
                            let _ = ctx.flush();
                        }
                        eis::Request::Keyboard(k, eis::keyboard::Request::Key { .. }) => {
                            let label = if k == kbd0 {
                                "kbd-0"
                            } else if kbd_nokm.as_ref().is_some_and(|n| n == &k) {
                                "kbd-nokm"
                            } else if kbd1.as_ref().is_some_and(|k1| k1 == &k) {
                                "kbd-1"
                            } else {
                                "unknown"
                            };
                            kr_bg.lock().unwrap().push(label.to_owned());
                        }
                        _ => {}
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });

        let eis = EisInput::connect(client_fd, PointerTarget::default())
            .await
            .expect("connect");

        // Phase 0: kbd-0 starts at group 0 (US): '@' is Shift+2 (evdev 3).
        assert_eq!(eis.lookup_char('@').unwrap().evdev_keycode, 3);

        // Phase 1: group 1 (DE) + secondary no-keymap keyboard ignored.
        phase.store(1, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(45)).await;
        assert_eq!(eis.lookup_char('@').unwrap().evdev_keycode, 16); // KEY_Q on DE
        eis.key(30, true).await.expect("key goes to kbd-0");

        // Phase 2: replacement keyboard kbd-1 (fr,us) resets active_group to 0 (FR)!
        phase.store(2, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(55)).await;
        assert_eq!(eis.lookup_char('a').unwrap().evdev_keycode, 16); // KEY_Q on FR AZERTY
        assert_eq!(eis.lookup_char('@').unwrap().evdev_keycode, 11); // KEY_0 + AltGr on FR

        // Phase 3: non-active kbd_nokm sends group=1 -> must NOT corrupt kbd-1!
        phase.store(3, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(eis.lookup_char('a').unwrap().evdev_keycode, 16);
        assert_eq!(eis.lookup_char('@').unwrap().evdev_keycode, 11);

        eis.close();
        stop.store(true, Ordering::Relaxed);
        server_thread.join().unwrap();

        assert_eq!(*kbd_routed.lock().unwrap(), vec!["kbd-0".to_owned()]);
    }

    async fn with_test_eis_server<F, Fut>(body: F) -> Vec<(u32, eis::keyboard::KeyState)>
    where
        F: FnOnce(EisInput) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let (client_fd, server_sock) = make_socketpair();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let key_events = Arc::new(Mutex::new(Vec::<(u32, eis::keyboard::KeyState)>::new()));
        let ke_bg = Arc::clone(&key_events);

        let server_thread = std::thread::spawn(move || {
            let ctx = eis::Context::new(server_sock).expect("ctx");
            let resp = run_server_handshake(&ctx);
            let dev_ver = *resp.negotiated_interfaces.get("ei_device").unwrap_or(&1);
            let seat = setup_seat(&resp.connection, &ctx);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                if drain_server(&ctx)
                    .iter()
                    .any(|r| matches!(r, eis::Request::Seat(_, eis::seat::Request::Bind { .. })))
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            let _ = add_keyboard(&seat, dev_ver, "kbd", Some(("us", "")), &ctx);
            let _ = add_pointer_abs(
                &seat,
                dev_ver,
                "ptr",
                &[(0, 0, 1920, 1080, 1.0, None)],
                true,
                true,
                &ctx,
            );
            let mut serial = 2u32;
            while !stop_bg.load(Ordering::Relaxed) {
                for req in drain_server(&ctx) {
                    match req {
                        eis::Request::Device(d, eis::device::Request::Ready) => {
                            d.resumed(serial);
                            serial += 1;
                            let _ = ctx.flush();
                        }
                        eis::Request::Keyboard(_, eis::keyboard::Request::Key { key, state }) => {
                            ke_bg.lock().unwrap().push((key, state));
                        }
                        _ => {}
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });

        let eis = EisInput::connect(client_fd, PointerTarget::default())
            .await
            .expect("connect");
        body(eis).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        stop.store(true, Ordering::Relaxed);
        server_thread.join().unwrap();
        key_events.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn timeline_idle_gap_over_120ms_aborts_on_mouse_move_and_releases_held_key() {
        let keys = with_test_eis_server(|eis| async move {
            let cursor = Arc::new(Mutex::new(Some((100.0, 100.0))));
            let cursor_read = Arc::clone(&cursor);
            let cursor_move = Arc::clone(&cursor);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                *cursor_move.lock().unwrap() = Some((140.0, 100.0));
            });

            let guard = TimelineCursorGuard {
                idle_gap_threshold: Duration::from_millis(120),
                poll_interval: Duration::from_millis(15),
                tolerance_px: 12.0,
                expected_cursor: Some((100.0, 100.0)),
                on_inject: Box::new(|_| {}),
                read_cursor: Box::new(move || *cursor_read.lock().unwrap()),
            };
            let events = vec![
                ActorTimelineEvent {
                    at: Duration::ZERO,
                    op: ActorTimelineOp::Key {
                        evdev_keycode: 30,
                        pressed: true,
                    },
                },
                ActorTimelineEvent {
                    at: Duration::from_millis(400),
                    op: ActorTimelineOp::Key {
                        evdev_keycode: 30,
                        pressed: false,
                    },
                },
                ActorTimelineEvent {
                    at: Duration::from_millis(450),
                    op: ActorTimelineOp::Key {
                        evdev_keycode: 31,
                        pressed: true,
                    },
                },
            ];
            let summary = eis
                .play_timeline(events, CancellationToken::new(), Some(guard))
                .await
                .expect("play_timeline");
            assert!(summary.aborted, "expected aborted=true, got {summary:?}");
            assert!(
                summary.user_moved_mouse,
                "expected user_moved_mouse=true, got {summary:?}"
            );
            assert_eq!(summary.events_played, 1, "remaining events must not play");
            eis.close();
        })
        .await;

        assert_eq!(
            keys,
            vec![
                (30, eis::keyboard::KeyState::Press),
                (30, eis::keyboard::KeyState::Released),
            ],
            "held key must be released on mouse-move abort"
        );
    }

    #[tokio::test]
    async fn timeline_short_gap_skips_polling_to_avoid_mid_stroke_false_aborts() {
        let keys = with_test_eis_server(|eis| async move {
            let guard = TimelineCursorGuard {
                idle_gap_threshold: Duration::from_millis(120),
                poll_interval: Duration::from_millis(10),
                tolerance_px: 12.0,
                expected_cursor: Some((100.0, 100.0)),
                on_inject: Box::new(|_| {}),
                read_cursor: Box::new(|| Some((300.0, 300.0))),
            };
            let events = vec![
                ActorTimelineEvent {
                    at: Duration::ZERO,
                    op: ActorTimelineOp::Key {
                        evdev_keycode: 30,
                        pressed: true,
                    },
                },
                ActorTimelineEvent {
                    at: Duration::from_millis(60),
                    op: ActorTimelineOp::Key {
                        evdev_keycode: 30,
                        pressed: false,
                    },
                },
            ];
            let summary = eis
                .play_timeline(events, CancellationToken::new(), Some(guard))
                .await
                .expect("play_timeline");
            assert!(!summary.aborted, "short gap under 120ms must not self-abort");
            assert!(!summary.user_moved_mouse);
            assert_eq!(summary.events_played, 2);
            eis.close();
        })
        .await;

        assert_eq!(
            keys,
            vec![
                (30, eis::keyboard::KeyState::Press),
                (30, eis::keyboard::KeyState::Released),
            ]
        );
    }

    #[tokio::test]
    async fn timeline_none_cursor_inside_grace_does_not_abort_and_records_inject() {
        let keys = with_test_eis_server(|eis| async move {
            let injected = Arc::new(Mutex::new(0usize));
            let injected_cb = Arc::clone(&injected);
            let guard = TimelineCursorGuard {
                idle_gap_threshold: Duration::from_millis(120),
                poll_interval: Duration::from_millis(15),
                tolerance_px: 12.0,
                expected_cursor: Some((100.0, 100.0)),
                on_inject: Box::new(move |_| {
                    *injected_cb.lock().unwrap() += 1;
                }),
                read_cursor: Box::new(|| None),
            };
            let events = vec![
                ActorTimelineEvent {
                    at: Duration::ZERO,
                    op: ActorTimelineOp::MotionAbsolute { x: 250.0, y: 250.0 },
                },
                ActorTimelineEvent {
                    at: Duration::ZERO,
                    op: ActorTimelineOp::Key {
                        evdev_keycode: 30,
                        pressed: true,
                    },
                },
                ActorTimelineEvent {
                    at: Duration::from_millis(200),
                    op: ActorTimelineOp::Key {
                        evdev_keycode: 30,
                        pressed: false,
                    },
                },
            ];
            let summary = eis
                .play_timeline(events, CancellationToken::new(), Some(guard))
                .await
                .expect("play_timeline");
            assert!(!summary.aborted, "None cursor during grace must not abort");
            assert!(!summary.user_moved_mouse);
            assert_eq!(summary.events_played, 3);
            assert_eq!(*injected.lock().unwrap(), 1);
            eis.close();
        })
        .await;

        assert_eq!(
            keys,
            vec![
                (30, eis::keyboard::KeyState::Press),
                (30, eis::keyboard::KeyState::Released),
            ]
        );
    }

    #[tokio::test]
    async fn timeline_same_timestamp_batch_records_every_motion_target() {
        let _ = with_test_eis_server(|eis| async move {
            let injected = Arc::new(Mutex::new(Vec::<(f64, f64)>::new()));
            let injected_cb = Arc::clone(&injected);
            let guard = TimelineCursorGuard {
                idle_gap_threshold: Duration::from_millis(120),
                poll_interval: Duration::from_millis(15),
                tolerance_px: 12.0,
                expected_cursor: Some((100.0, 100.0)),
                on_inject: Box::new(move |pos| {
                    injected_cb.lock().unwrap().push(pos);
                }),
                read_cursor: Box::new(|| None),
            };
            let events = vec![
                ActorTimelineEvent {
                    at: Duration::ZERO,
                    op: ActorTimelineOp::MotionAbsolute { x: 200.0, y: 210.0 },
                },
                ActorTimelineEvent {
                    at: Duration::ZERO,
                    op: ActorTimelineOp::MotionAbsolute { x: 450.0, y: 360.0 },
                },
                ActorTimelineEvent {
                    at: Duration::ZERO,
                    op: ActorTimelineOp::MotionAbsolute { x: 700.0, y: 510.0 },
                },
            ];
            let summary = eis
                .play_timeline(events, CancellationToken::new(), Some(guard))
                .await
                .expect("play_timeline");
            assert_eq!(summary.events_played, 3);
            assert_eq!(
                *injected.lock().unwrap(),
                vec![(200.0, 210.0), (450.0, 360.0), (700.0, 510.0)]
            );
            eis.close();
        })
        .await;
    }

    #[tokio::test]
    async fn eis_keyboard_replacement_clears_held_keys_so_new_keyboard_gets_no_spurious_release() {
        let (client_fd, server_sock) = make_socketpair();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let replace_now = Arc::new(AtomicBool::new(false));
        let replace_bg = Arc::clone(&replace_now);
        let kbd_events = Arc::new(Mutex::new(Vec::<(String, u32, eis::keyboard::KeyState)>::new()));
        let ke_bg = Arc::clone(&kbd_events);

        let server_thread = std::thread::spawn(move || {
            let ctx = eis::Context::new(server_sock).expect("ctx");
            let resp = run_server_handshake(&ctx);
            let dev_ver = *resp.negotiated_interfaces.get("ei_device").unwrap_or(&1);
            let seat = setup_seat(&resp.connection, &ctx);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                if drain_server(&ctx)
                    .iter()
                    .any(|r| matches!(r, eis::Request::Seat(_, eis::seat::Request::Bind { .. })))
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            let (kbd0_dev, kbd0) = add_keyboard(&seat, dev_ver, "kbd-0", Some(("us", "")), &ctx);
            let _ = add_pointer_abs(
                &seat,
                dev_ver,
                "ptr",
                &[(0, 0, 1920, 1080, 1.0, None)],
                true,
                true,
                &ctx,
            );
            let mut serial = 2u32;
            let mut replaced = false;
            let mut kbd1: Option<eis::Keyboard> = None;

            while !stop_bg.load(Ordering::Relaxed) {
                if replace_bg.load(Ordering::Relaxed) && !replaced {
                    kbd0_dev.destroyed(serial);
                    serial += 1;
                    let (_, k1) = add_keyboard(&seat, dev_ver, "kbd-1", Some(("fr", "")), &ctx);
                    kbd1 = Some(k1);
                    let _ = ctx.flush();
                    replaced = true;
                }
                for req in drain_server(&ctx) {
                    match req {
                        eis::Request::Device(d, eis::device::Request::Ready) => {
                            d.resumed(serial);
                            serial += 1;
                            let _ = ctx.flush();
                        }
                        eis::Request::Keyboard(k, eis::keyboard::Request::Key { key, state }) => {
                            let label = if k == kbd0 {
                                "kbd-0"
                            } else if kbd1.as_ref().is_some_and(|k1| k1 == &k) {
                                "kbd-1"
                            } else {
                                "unknown"
                            };
                            ke_bg.lock().unwrap().push((label.to_owned(), key, state));
                        }
                        _ => {}
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });

        let eis = EisInput::connect(client_fd, PointerTarget::default())
            .await
            .expect("connect");

        // Hold key 30 down on kbd-0.
        eis.key(30, true).await.expect("press key 30 on kbd-0");

        // Replace kbd-0 with kbd-1 (FR) and deterministically wait until kbd-1 is resumed
        // and actively accepting events (press/release key 31 on kbd-1).
        replace_now.store(true, Ordering::Relaxed);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while eis.lookup_char('a').map(|c| c.evdev_keycode) != Some(16) {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for kbd-1 keymap"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        while eis.key(31, true).await.is_err() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for kbd-1 to resume"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        eis.key(31, false).await.expect("release key 31 on kbd-1");

        // Close calls release_all_sync: must NOT emit a spurious release for key 30 on kbd-1.
        eis.close();
        tokio::time::sleep(Duration::from_millis(30)).await;
        stop.store(true, Ordering::Relaxed);
        server_thread.join().unwrap();

        assert_eq!(
            *kbd_events.lock().unwrap(),
            vec![
                ("kbd-0".to_owned(), 30, eis::keyboard::KeyState::Press),
                ("kbd-1".to_owned(), 31, eis::keyboard::KeyState::Press),
                ("kbd-1".to_owned(), 31, eis::keyboard::KeyState::Released),
            ]
        );
    }

    #[tokio::test]
    async fn eis_overlapping_keyboard_swap_sends_no_spurious_release_to_new_keyboard() {
        let (client_fd, server_sock) = make_socketpair();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let add_second = Arc::new(AtomicBool::new(false));
        let add_second_bg = Arc::clone(&add_second);
        let remove_first = Arc::new(AtomicBool::new(false));
        let remove_first_bg = Arc::clone(&remove_first);
        let kbd_events = Arc::new(Mutex::new(Vec::<(String, u32, eis::keyboard::KeyState)>::new()));
        let ke_bg = Arc::clone(&kbd_events);

        let server_thread = std::thread::spawn(move || {
            let ctx = eis::Context::new(server_sock).expect("ctx");
            let resp = run_server_handshake(&ctx);
            let dev_ver = *resp.negotiated_interfaces.get("ei_device").unwrap_or(&1);
            let seat = setup_seat(&resp.connection, &ctx);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                if drain_server(&ctx)
                    .iter()
                    .any(|r| matches!(r, eis::Request::Seat(_, eis::seat::Request::Bind { .. })))
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            let (kbd0_dev, kbd0) = add_keyboard(&seat, dev_ver, "kbd-0", Some(("us", "")), &ctx);
            let _ = add_pointer_abs(
                &seat,
                dev_ver,
                "ptr",
                &[(0, 0, 1920, 1080, 1.0, None)],
                true,
                true,
                &ctx,
            );
            let mut serial = 2u32;
            let mut added_kbd1 = false;
            let mut removed_kbd0 = false;
            let mut kbd1: Option<eis::Keyboard> = None;

            while !stop_bg.load(Ordering::Relaxed) {
                if add_second_bg.load(Ordering::Relaxed) && !added_kbd1 {
                    let (_, k1) = add_keyboard(&seat, dev_ver, "kbd-1", Some(("fr", "")), &ctx);
                    kbd1 = Some(k1);
                    let _ = ctx.flush();
                    added_kbd1 = true;
                }
                if remove_first_bg.load(Ordering::Relaxed) && !removed_kbd0 {
                    kbd0_dev.destroyed(serial);
                    serial += 1;
                    let _ = ctx.flush();
                    removed_kbd0 = true;
                }
                for req in drain_server(&ctx) {
                    match req {
                        eis::Request::Device(d, eis::device::Request::Ready) => {
                            d.resumed(serial);
                            serial += 1;
                            let _ = ctx.flush();
                        }
                        eis::Request::Keyboard(k, eis::keyboard::Request::Key { key, state }) => {
                            let label = if k == kbd0 {
                                "kbd-0"
                            } else if kbd1.as_ref().is_some_and(|k1| k1 == &k) {
                                "kbd-1"
                            } else {
                                "unknown"
                            };
                            ke_bg.lock().unwrap().push((label.to_owned(), key, state));
                        }
                        _ => {}
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });

        let eis = EisInput::connect(client_fd, PointerTarget::default())
            .await
            .expect("connect");

        eis.key(30, true).await.expect("press key 30 on kbd-0");

        // Add kbd-1 BEFORE removing kbd-0.
        add_second.store(true, Ordering::Relaxed);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while eis.lookup_char('a').map(|c| c.evdev_keycode) != Some(16) {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for kbd-1 keymap"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        while eis.key(31, true).await.is_err() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for kbd-1 to resume"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        eis.key(31, false).await.expect("release key 31 on kbd-1");

        // Remove kbd-0 after kbd-1 is already active.
        remove_first.store(true, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(30)).await;

        eis.close();
        tokio::time::sleep(Duration::from_millis(30)).await;
        stop.store(true, Ordering::Relaxed);
        server_thread.join().unwrap();

        assert_eq!(
            *kbd_events.lock().unwrap(),
            vec![
                ("kbd-0".to_owned(), 30, eis::keyboard::KeyState::Press),
                ("kbd-1".to_owned(), 31, eis::keyboard::KeyState::Press),
                ("kbd-1".to_owned(), 31, eis::keyboard::KeyState::Released),
            ]
        );
    }

    async fn run_coexisting_button_devices_case(pause_instead_of_remove: bool) {
        let (client_fd, server_sock) = make_socketpair();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let trigger_btn0 = Arc::new(AtomicBool::new(false));
        let trigger_bg = Arc::clone(&trigger_btn0);
        let btn_events = Arc::new(Mutex::new(Vec::<(String, u32, eis::button::ButtonState)>::new()));
        let be_bg = Arc::clone(&btn_events);

        let server_thread = std::thread::spawn(move || {
            let ctx = eis::Context::new(server_sock).expect("ctx");
            let resp = run_server_handshake(&ctx);
            let dev_ver = *resp.negotiated_interfaces.get("ei_device").unwrap_or(&1);
            let seat = setup_seat(&resp.connection, &ctx);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                if drain_server(&ctx)
                    .iter()
                    .any(|r| matches!(r, eis::Request::Seat(_, eis::seat::Request::Bind { .. })))
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            let _ = add_keyboard(&seat, dev_ver, "kbd", Some(("us", "")), &ctx);
            let _ = add_pointer_abs(
                &seat,
                dev_ver,
                "ptr",
                &[(0, 0, 1920, 1080, 1.0, None)],
                false,
                true,
                &ctx,
            );
            let btn0_dev = seat.device(dev_ver);
            btn0_dev.name("btn-0");
            btn0_dev.device_type(eis::device::DeviceType::Virtual);
            let btn0_iface = btn0_dev.interface::<eis::Button>(1);
            btn0_dev.done();
            let btn1_dev = seat.device(dev_ver);
            btn1_dev.name("btn-1");
            btn1_dev.device_type(eis::device::DeviceType::Virtual);
            let btn1_iface = btn1_dev.interface::<eis::Button>(1);
            btn1_dev.done();
            let _ = ctx.flush();

            let mut serial = 2u32;
            let mut triggered = false;
            while !stop_bg.load(Ordering::Relaxed) {
                if trigger_bg.load(Ordering::Relaxed) && !triggered {
                    if pause_instead_of_remove {
                        btn0_dev.paused(serial);
                    } else {
                        btn0_dev.destroyed(serial);
                    }
                    serial += 1;
                    let _ = ctx.flush();
                    triggered = true;
                }
                for req in drain_server(&ctx) {
                    match req {
                        eis::Request::Device(d, eis::device::Request::Ready) => {
                            d.resumed(serial);
                            serial += 1;
                            let _ = ctx.flush();
                        }
                        eis::Request::Button(b, eis::button::Request::Button { button, state }) => {
                            let label = if b == btn0_iface {
                                "btn-0"
                            } else if b == btn1_iface {
                                "btn-1"
                            } else {
                                "unknown"
                            };
                            be_bg.lock().unwrap().push((label.to_owned(), button, state));
                        }
                        _ => {}
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });

        let eis = EisInput::connect(client_fd, PointerTarget::default())
            .await
            .expect("connect");

        // Press button 272 (BTN_LEFT) on btn-0.
        eis.button(272, true).await.expect("press 272 on btn-0");

        trigger_btn0.store(true, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(30)).await;

        eis.release_all().await.expect("release_all");
        eis.close();
        tokio::time::sleep(Duration::from_millis(30)).await;
        stop.store(true, Ordering::Relaxed);
        server_thread.join().unwrap();

        let events = btn_events.lock().unwrap();
        assert_eq!(
            *events,
            vec![("btn-0".to_owned(), 272, eis::button::ButtonState::Press)],
            "btn-1 must receive zero spurious releases (pause={pause_instead_of_remove})"
        );
    }

    #[tokio::test]
    async fn eis_removing_button_device_sends_no_spurious_release_to_sibling() {
        run_coexisting_button_devices_case(false).await;
    }

    #[tokio::test]
    async fn eis_pausing_button_device_sends_no_spurious_release_to_sibling() {
        run_coexisting_button_devices_case(true).await;
    }

    #[tokio::test]
    async fn eis_button_release_prefers_ready_holder_over_paused_holder() {
        let mut successes = 0usize;
        let mut failures = 0usize;
        for _ in 0..32 {
            let (client_fd, server_sock) = make_socketpair();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let pause_btn0 = Arc::new(AtomicBool::new(false));
            let pause_bg = Arc::clone(&pause_btn0);
            let btn_events =
                Arc::new(Mutex::new(Vec::<(String, u32, eis::button::ButtonState)>::new()));
            let be_bg = Arc::clone(&btn_events);

            let server_thread = std::thread::spawn(move || {
                let ctx = eis::Context::new(server_sock).expect("ctx");
                let resp = run_server_handshake(&ctx);
                let dev_ver = *resp.negotiated_interfaces.get("ei_device").unwrap_or(&1);
                let seat = setup_seat(&resp.connection, &ctx);
                let deadline = std::time::Instant::now() + Duration::from_secs(2);
                while std::time::Instant::now() < deadline {
                    if drain_server(&ctx)
                        .iter()
                        .any(|r| matches!(r, eis::Request::Seat(_, eis::seat::Request::Bind { .. })))
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                let _ = add_keyboard(&seat, dev_ver, "kbd", Some(("us", "")), &ctx);
                let _ = add_pointer_abs(
                    &seat,
                    dev_ver,
                    "ptr",
                    &[(0, 0, 1920, 1080, 1.0, None)],
                    false,
                    true,
                    &ctx,
                );
                let btn0_dev = seat.device(dev_ver);
                btn0_dev.name("btn-0");
                btn0_dev.device_type(eis::device::DeviceType::Virtual);
                let btn0_iface = btn0_dev.interface::<eis::Button>(1);
                btn0_dev.done();
                let btn1_dev = seat.device(dev_ver);
                btn1_dev.name("btn-1");
                btn1_dev.device_type(eis::device::DeviceType::Virtual);
                let btn1_iface = btn1_dev.interface::<eis::Button>(1);
                btn1_dev.done();
                let _ = ctx.flush();

                let mut serial = 2u32;
                let mut paused = false;
                while !stop_bg.load(Ordering::Relaxed) {
                    if pause_bg.load(Ordering::Relaxed) && !paused {
                        btn0_dev.paused(serial);
                        serial += 1;
                        let _ = ctx.flush();
                        paused = true;
                    }
                    for req in drain_server(&ctx) {
                        match req {
                            eis::Request::Device(d, eis::device::Request::Ready) => {
                                d.resumed(serial);
                                serial += 1;
                                let _ = ctx.flush();
                            }
                            eis::Request::Button(b, eis::button::Request::Button { button, state }) => {
                                let label = if b == btn0_iface {
                                    "btn-0"
                                } else if b == btn1_iface {
                                    "btn-1"
                                } else {
                                    "unknown"
                                };
                                be_bg.lock().unwrap().push((label.to_owned(), button, state));
                            }
                            _ => {}
                        }
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            });

            let eis = EisInput::connect(client_fd, PointerTarget::default())
                .await
                .expect("connect");
            eis.button(272, true).await.expect("press 272 on btn-0");
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while !btn_events
                .lock()
                .unwrap()
                .iter()
                .any(|(label, code, state)| {
                    label == "btn-0"
                        && *code == 272
                        && *state == eis::button::ButtonState::Press
                })
            {
                assert!(std::time::Instant::now() < deadline, "timeout waiting for btn-0 press");
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            pause_btn0.store(true, Ordering::Relaxed);
            while !btn_events
                .lock()
                .unwrap()
                .iter()
                .any(|(label, code, state)| {
                    label == "btn-1"
                        && *code == 272
                        && *state == eis::button::ButtonState::Press
                })
            {
                assert!(std::time::Instant::now() < deadline, "timeout waiting for btn-1 press");
                let _ = eis.button(272, true).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            match eis.button(272, false).await {
                Ok(()) => {
                    let deadline = std::time::Instant::now() + Duration::from_secs(2);
                    while !btn_events
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|(_, code, state)| {
                            *code == 272 && *state == eis::button::ButtonState::Released
                        })
                    {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "timeout waiting for button release event"
                        );
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                    let events = btn_events.lock().unwrap();
                    let last_release = events
                        .iter()
                        .rev()
                        .find(|(_, code, state)| {
                            *code == 272 && *state == eis::button::ButtonState::Released
                        })
                        .expect("release event must be recorded");
                    assert_eq!(
                        last_release.0, "btn-1",
                        "release must go to ready holder btn-1, events={events:?}"
                    );
                    successes += 1;
                }
                Err(_) => failures += 1,
            }
            eis.close();
            stop.store(true, Ordering::Relaxed);
            server_thread.join().unwrap();
        }
        assert_eq!(
            failures, 0,
            "button release picked paused holder {failures} times (successes={successes})"
        );
    }

    #[tokio::test]
    async fn eis_key_release_prefers_ready_holder_over_paused_holder() {
        let mut successes = 0usize;
        let mut failures = 0usize;
        for _ in 0..32 {
            let (client_fd, server_sock) = make_socketpair();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let pause_k0 = Arc::new(AtomicBool::new(false));
            let pause_bg = Arc::clone(&pause_k0);
            let add_k1 = Arc::new(AtomicBool::new(false));
            let add_bg = Arc::clone(&add_k1);

            let server_thread = std::thread::spawn(move || {
                let ctx = eis::Context::new(server_sock).expect("ctx");
                let resp = run_server_handshake(&ctx);
                let dev_ver = *resp.negotiated_interfaces.get("ei_device").unwrap_or(&1);
                let seat = setup_seat(&resp.connection, &ctx);
                let deadline = std::time::Instant::now() + Duration::from_secs(2);
                while std::time::Instant::now() < deadline {
                    if drain_server(&ctx)
                        .iter()
                        .any(|r| matches!(r, eis::Request::Seat(_, eis::seat::Request::Bind { .. })))
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                let (k0_dev, _) = add_keyboard(&seat, dev_ver, "kbd-0", Some(("us", "")), &ctx);
                let _ = add_pointer_abs(
                    &seat,
                    dev_ver,
                    "ptr",
                    &[(0, 0, 1920, 1080, 1.0, None)],
                    true,
                    true,
                    &ctx,
                );
                let mut serial = 2u32;
                let mut paused = false;
                let mut added = false;
                while !stop_bg.load(Ordering::Relaxed) {
                    if pause_bg.load(Ordering::Relaxed) && !paused {
                        k0_dev.paused(serial);
                        serial += 1;
                        let _ = ctx.flush();
                        paused = true;
                    }
                    if add_bg.load(Ordering::Relaxed) && !added {
                        let _ = add_keyboard(&seat, dev_ver, "kbd-1", Some(("fr", "")), &ctx);
                        let _ = ctx.flush();
                        added = true;
                    }
                    for req in drain_server(&ctx) {
                        if let eis::Request::Device(d, eis::device::Request::Ready) = req {
                            d.resumed(serial);
                            serial += 1;
                            let _ = ctx.flush();
                        }
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            });

            let eis = EisInput::connect(client_fd, PointerTarget::default())
                .await
                .expect("connect");
            eis.key(30, true).await.expect("press 30 on kbd-0");
            pause_k0.store(true, Ordering::Relaxed);
            add_k1.store(true, Ordering::Relaxed);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while eis.lookup_char('a').map(|c| c.evdev_keycode) != Some(16) {
                assert!(std::time::Instant::now() < deadline, "timeout waiting for kbd-1");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            while eis.key(30, true).await.is_err() {
                assert!(std::time::Instant::now() < deadline, "timeout pressing 30 on kbd-1");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            match eis.key(30, false).await {
                Ok(()) => successes += 1,
                Err(_) => failures += 1,
            }
            eis.close();
            stop.store(true, Ordering::Relaxed);
            server_thread.join().unwrap();
        }
        assert_eq!(
            failures, 0,
            "key release picked paused holder {failures} times (successes={successes})"
        );
    }
}
