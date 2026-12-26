use std::collections::HashMap;
use std::time::Duration;

use ashpd::desktop::remote_desktop::KeyState;
use tokio_util::sync::CancellationToken;
use xkbcommon::xkb::{
    CONTEXT_NO_FLAGS, Context, KEYMAP_COMPILE_NO_FLAGS, KEYMAP_FORMAT_TEXT_V1, KeyDirection,
    Keycode, Keymap, LayoutIndex, STATE_MODS_EFFECTIVE, State, keysym_to_utf32,
};

use crate::hands::GuiBackendError;

/// XKB keycodes are offset by +8 relative to Linux evdev keycodes.
pub(crate) const EVDEV_KEY_OFFSET: u32 = 8;

/// X11 / XWayland keycodes are 8-bit (8..=255), so evdev keycodes > 247
/// (e.g. `KEY_DOLLAR` = 434, `KEY_EURO` = 435) cannot be delivered to XWayland clients.
pub(crate) const MAX_X11_LEGAL_EVDEV: u32 = 247;

pub(crate) const XK_SHIFT_L: u32 = 0xffe1;
pub(crate) const XK_CONTROL_L: u32 = 0xffe3;
pub(crate) const XK_ALT_L: u32 = 0xffe9;
pub(crate) const XK_SUPER_L: u32 = 0xffeb;
pub(crate) const XK_SPACE: u32 = 0x0020;

const XK_VOID_SYMBOL: u32 = 0xffffff;
const DEFAULT_SHIFT_EVDEV: u32 = 42; // KEY_LEFTSHIFT
const DEFAULT_CTRL_EVDEV: u32 = 29; // KEY_LEFTCTRL
const DEFAULT_ALT_EVDEV: u32 = 56; // KEY_LEFTALT
const DEFAULT_SUPER_EVDEV: u32 = 125; // KEY_LEFTMETA
const DEFAULT_ALTGR_EVDEV: u32 = 100; // KEY_RIGHTALT

/// XKB synthetic/virtual modifier keycodes from `/usr/share/X11/xkb/symbols/pc`
/// (`<LVL3>=92`, `<MDSW>=203`, `<ALT>=204`, `<META>=205`, `<SUPR>=206`, `<HYPR>=207`)
/// have no corresponding Linux evdev hardware keycodes and do not activate modifiers
/// at level 0.
fn is_virtual_modifier_evdev(evdev: u32) -> bool {
    matches!(evdev, 84 | 195 | 196 | 197 | 198 | 199)
}

/// Keypad keys and extended (>127) keys (such as `KEY_KPLEFTPAREN`=179, `KEY_KPRIGHTPAREN`=180)
/// are ranked below main-block physical keys so `$`, `(`, `)`, `+`, `*`, `Return` always use
/// their standard main-keyboard chords.
fn is_keypad_or_aux_evdev(evdev: u32) -> bool {
    evdev > 127
        || matches!(
            evdev,
            55          // KEY_KPASTERISK
            | 71..=83   // KEY_KP7..=KEY_KPDOT
            | 96        // KEY_KPENTER
            | 98        // KEY_KPSLASH
            | 117       // KEY_KPEQUAL
            | 118       // KEY_KPPLUSMINUS
            | 121       // KEY_KPCOMMA
        )
}

/// A physical keystroke sequence (modifier evdev keycodes + base evdev keycode)
/// that produces a given keysym under the active XKB keymap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeyChord {
    pub evdev_keycode: u32,
    pub mods: Vec<u32>,
    pub is_dead: bool,
}

impl KeyChord {
    /// Lower rank is preferred when multiple keys/levels produce the same keysym:
    /// 1. Non-dead before dead.
    /// 2. Main physical keyboard block before keypad / auxiliary (>127) keys.
    /// 3. Lower modifier cost (unshifted=0 < Shift=1 < AltGr=2 < AltGr+Shift=3).
    /// 4. Lower evdev keycode.
    fn rank(&self, shift_evdev: u32, level3_evdev: Option<u32>) -> (bool, bool, u32, u32) {
        let mod_cost: u32 = self
            .mods
            .iter()
            .map(|&m| {
                if m == shift_evdev {
                    1
                } else if Some(m) == level3_evdev {
                    2
                } else {
                    4
                }
            })
            .sum();
        (
            self.is_dead,
            is_keypad_or_aux_evdev(self.evdev_keycode),
            mod_cost,
            self.evdev_keycode,
        )
    }
}

/// Pure-Rust reverse index from XKB keysym / Unicode char to the evdev key chord
/// required to produce it under the compositor's active keyboard layout.
#[derive(Debug, Clone)]
pub(crate) struct KeymapLookup {
    by_keysym: HashMap<u32, KeyChord>,
    by_char: HashMap<char, KeyChord>,
    /// Group 0 fallback index used when resolving Latin shortcut combos (`ctrl+c`, `super+l`)
    /// while a non-Latin layout group (e.g. `us,ru` group 1) is active.
    group0_by_keysym: HashMap<u32, KeyChord>,
    shift_evdev: u32,
    ctrl_evdev: Option<u32>,
    alt_evdev: Option<u32>,
    super_evdev: Option<u32>,
    #[cfg(test)]
    level3_evdev: Option<u32>,
    layout: LayoutIndex,
}

impl KeymapLookup {
    pub fn from_keymap(keymap: &Keymap, layout: LayoutIndex) -> Self {
        let num_layouts = keymap.num_layouts().max(1);
        let effective_layout = layout % num_layouts;

        let shift_evdev =
            probe_modifier_evdev(keymap, effective_layout, "Shift", Some(DEFAULT_SHIFT_EVDEV))
                .unwrap_or(DEFAULT_SHIFT_EVDEV);
        let ctrl_evdev =
            probe_modifier_evdev(keymap, effective_layout, "Control", Some(DEFAULT_CTRL_EVDEV));
        let alt_evdev =
            probe_modifier_evdev(keymap, effective_layout, "Mod1", Some(DEFAULT_ALT_EVDEV));
        let super_evdev =
            probe_modifier_evdev(keymap, effective_layout, "Mod4", Some(DEFAULT_SUPER_EVDEV));
        let level3_evdev =
            probe_modifier_evdev(keymap, effective_layout, "Mod5", Some(DEFAULT_ALTGR_EVDEV));

        let (by_keysym, by_char) =
            build_layout_tables(keymap, effective_layout, shift_evdev, level3_evdev);

        let group0_by_keysym = if effective_layout != 0 {
            let g0_shift = probe_modifier_evdev(keymap, 0, "Shift", Some(DEFAULT_SHIFT_EVDEV))
                .unwrap_or(shift_evdev);
            let g0_l3 = probe_modifier_evdev(keymap, 0, "Mod5", Some(DEFAULT_ALTGR_EVDEV))
                .or(level3_evdev);
            build_layout_tables(keymap, 0, g0_shift, g0_l3).0
        } else {
            HashMap::new()
        };

        Self {
            by_keysym,
            by_char,
            group0_by_keysym,
            shift_evdev,
            ctrl_evdev,
            alt_evdev,
            super_evdev,
            #[cfg(test)]
            level3_evdev,
            layout: effective_layout,
        }
    }

    pub fn from_keymap_string(text: &str, layout: LayoutIndex) -> Result<Self, String> {
        let context = Context::new(CONTEXT_NO_FLAGS);
        let keymap = Keymap::new_from_string(
            &context,
            text.to_owned(),
            KEYMAP_FORMAT_TEXT_V1,
            KEYMAP_COMPILE_NO_FLAGS,
        )
        .ok_or_else(|| "failed to compile XKB keymap string".to_owned())?;
        Ok(Self::from_keymap(&keymap, layout))
    }

    #[cfg(test)]
    pub fn from_rmlvo(layout: &str, variant: &str) -> Result<Self, String> {
        Self::from_rmlvo_with_options(layout, variant, None, 0)
    }

    #[cfg(test)]
    pub fn from_rmlvo_with_options(
        layout: &str,
        variant: &str,
        options: Option<String>,
        group: LayoutIndex,
    ) -> Result<Self, String> {
        let context = Context::new(CONTEXT_NO_FLAGS);
        let keymap = Keymap::new_from_names(
            &context,
            "",
            "",
            layout,
            variant,
            options,
            KEYMAP_COMPILE_NO_FLAGS,
        )
        .ok_or_else(|| {
            format!("failed to compile XKB keymap for layout '{layout}' variant '{variant}'")
        })?;
        Ok(Self::from_keymap(&keymap, group))
    }

    pub fn lookup_keysym(&self, keysym: u32) -> Option<&KeyChord> {
        self.by_keysym.get(&keysym)
    }

    pub fn lookup_char(&self, ch: char) -> Option<&KeyChord> {
        // Explicit control-char whitelist handled via char_to_keysym (`\n`, `\r`, `\t`, `\u{0008}`).
        // Reject all other control characters (e.g. `\x1b` ESC, `\x7f` DEL).
        if ch.is_control() && !matches!(ch, '\n' | '\r' | '\t' | '\u{0008}') {
            return None;
        }
        if let Some(keysym) = char_to_keysym(ch)
            && let Some(chord) = self.by_keysym.get(&keysym)
        {
            return Some(chord);
        }
        self.by_char.get(&ch)
    }

    /// Resolve the main key for a `key` shortcut combo (`ctrl+c`, `ctrl+€`, `ctrl+\``, etc.):
    /// 1. Active group keysym match (includes ASCII dead-key fallbacks like `ctrl+\`` on DE).
    /// 2. Active group Unicode scalar match (`by_char`, fixing legacy X11 keysyms like `€`, `ł`, Cyrillic).
    /// 3. Group 0 fallback for ASCII keysyms when a non-Latin group (`us,ru` group 1) is active.
    /// 4. Physical QWERTY letter fallback for modified Latin shortcuts (`ctrl+c`, `super+l`) on
    ///    single-group non-Latin layouts (e.g. standalone `ru`).
    pub fn lookup_combo_key(
        &self,
        keysym: u32,
        raw_char: Option<char>,
        has_mods: bool,
    ) -> Option<KeyChord> {
        if let Some(chord) = self.by_keysym.get(&keysym) {
            return Some(chord.clone());
        }
        if let Some(ch) = raw_char
            && let Some(chord) = self.lookup_char(ch)
        {
            return Some(chord.clone());
        }
        if let Some(chord) = self.group0_by_keysym.get(&keysym) {
            return Some(chord.clone());
        }
        if has_mods
            && (b'a' as u32..=b'z' as u32).contains(&keysym)
            && let Some(evdev_keycode) = qwerty_letter_evdev(keysym as u8 as char)
        {
            return Some(KeyChord {
                evdev_keycode,
                mods: Vec::new(),
                is_dead: false,
            });
        }
        None
    }

    /// Resolve a standard shortcut modifier keysym (`XK_Shift_L`, `XK_Control_L`, `XK_Alt_L`,
    /// `XK_Super_L`) to a real physical evdev keycode whose bare press activates the
    /// corresponding XKB modifier mask under the active layout.
    pub fn modifier_evdev(&self, mod_keysym: u32) -> Option<u32> {
        match mod_keysym {
            XK_SHIFT_L => Some(self.shift_evdev),
            XK_CONTROL_L => self.ctrl_evdev,
            XK_ALT_L => self.alt_evdev,
            XK_SUPER_L => self.super_evdev,
            _ => self.lookup_keysym(mod_keysym).and_then(|c| {
                (c.mods.is_empty() && !is_virtual_modifier_evdev(c.evdev_keycode))
                    .then_some(c.evdev_keycode)
            }),
        }
    }

    pub fn shift_keycode(&self) -> u32 {
        self.shift_evdev
    }

    #[cfg(test)]
    pub fn level3_shift_keycode(&self) -> Option<u32> {
        self.level3_evdev
    }

    pub fn layout(&self) -> LayoutIndex {
        self.layout
    }
}

fn build_layout_tables(
    keymap: &Keymap,
    layout: LayoutIndex,
    shift_evdev: u32,
    level3_evdev: Option<u32>,
) -> (HashMap<u32, KeyChord>, HashMap<char, KeyChord>) {
    let shift_idx = keymap.mod_get_index("Shift");
    let shift_mask = if shift_idx != u32::MAX {
        1u32 << shift_idx
    } else {
        0
    };
    let mod5_idx = keymap.mod_get_index("Mod5");
    let mod5_mask = if mod5_idx != u32::MAX {
        1u32 << mod5_idx
    } else {
        0
    };
    let supported_mask = shift_mask | mod5_mask;

    let mut by_keysym: HashMap<u32, KeyChord> = HashMap::new();
    let mut by_char: HashMap<char, KeyChord> = HashMap::new();
    let min_kc = keymap.min_keycode().raw();
    let max_kc = keymap.max_keycode().raw();
    let mut masks_buf = [0u32; 16];

    for raw_kc in min_kc..=max_kc {
        let Some(evdev_keycode) = raw_kc.checked_sub(EVDEV_KEY_OFFSET) else {
            continue;
        };
        if evdev_keycode > MAX_X11_LEGAL_EVDEV || is_virtual_modifier_evdev(evdev_keycode) {
            continue;
        }
        let kc = Keycode::new(raw_kc);
        let num_levels = keymap.num_levels_for_key(kc, layout);
        for level in 0..num_levels {
            let syms = keymap.key_get_syms_by_level(kc, layout, level);
            if syms.len() != 1 {
                continue;
            }
            let keysym = syms[0];
            let sym = keysym.raw();
            if sym == 0 || sym == XK_VOID_SYMBOL {
                continue;
            }

            let mods = if level == 0 {
                Vec::new()
            } else {
                let count = keymap.key_get_mods_for_level(kc, layout, level, &mut masks_buf);
                let Some(best_mods) = pick_supported_mods(
                    &masks_buf[..count.min(masks_buf.len())],
                    shift_mask,
                    mod5_mask,
                    supported_mask,
                    shift_evdev,
                    level3_evdev,
                ) else {
                    continue;
                };
                best_mods
            };

            let is_dead = is_dead_keysym(sym);
            let candidate = KeyChord {
                evdev_keycode,
                mods,
                is_dead,
            };
            insert_if_better(&mut by_keysym, sym, &candidate, shift_evdev, level3_evdev);

            if !is_dead {
                // Index printable Unicode scalars so legacy X11 keysyms (e.g. XK_EuroSign = 0x20ac)
                // resolve cleanly from lookup_char(), while keeping control chars (`\x1b`, `\x7f`)
                // out of `by_char`.
                let cp = keysym_to_utf32(keysym);
                if cp != 0
                    && let Some(ch) = char::from_u32(cp)
                    && !ch.is_control()
                {
                    insert_if_better(&mut by_char, ch, &candidate, shift_evdev, level3_evdev);
                }
            } else if let Some(ascii_ch) = dead_keysym_to_ascii(sym) {
                // Fallback for layouts (de, es, ch, se, dk, no, fi, pt, be, ca) where ASCII
                // `^`, `` ` ``, `~` exist only as dead keys. Non-dead chords always outrank
                // `is_dead = true` in `KeyChord::rank`.
                insert_if_better(
                    &mut by_char,
                    ascii_ch,
                    &candidate,
                    shift_evdev,
                    level3_evdev,
                );
                insert_if_better(
                    &mut by_keysym,
                    ascii_ch as u32,
                    &candidate,
                    shift_evdev,
                    level3_evdev,
                );
            }
        }
    }

    (by_keysym, by_char)
}

fn insert_if_better<K: Eq + std::hash::Hash>(
    map: &mut HashMap<K, KeyChord>,
    key: K,
    candidate: &KeyChord,
    shift_evdev: u32,
    level3_evdev: Option<u32>,
) {
    let cand_rank = candidate.rank(shift_evdev, level3_evdev);
    match map.get(&key) {
        Some(existing) if existing.rank(shift_evdev, level3_evdev) <= cand_rank => {}
        _ => {
            map.insert(key, candidate.clone());
        }
    }
}

/// Probe `keymap` with a fresh `xkb::State` to find a real physical evdev keycode (level 0,
/// excluding XKB's fake virtual-modifier keys) whose bare press actually activates `mod_name`.
fn probe_modifier_evdev(
    keymap: &Keymap,
    layout: LayoutIndex,
    mod_name: &str,
    preferred_evdev: Option<u32>,
) -> Option<u32> {
    let mod_idx = keymap.mod_get_index(mod_name);
    if mod_idx == u32::MAX {
        return None;
    }

    let activates = |evdev_kc: u32| -> bool {
        if evdev_kc > MAX_X11_LEGAL_EVDEV || is_virtual_modifier_evdev(evdev_kc) {
            return false;
        }
        let kc = Keycode::new(evdev_kc + EVDEV_KEY_OFFSET);
        let mut state = State::new(keymap);
        state.update_mask(0, 0, 0, 0, 0, layout);
        state.update_key(kc, KeyDirection::Down);
        state.mod_index_is_active(mod_idx, STATE_MODS_EFFECTIVE)
    };

    if let Some(pref) = preferred_evdev
        && activates(pref)
    {
        return Some(pref);
    }

    let min_kc = keymap.min_keycode().raw();
    let max_kc = keymap
        .max_keycode()
        .raw()
        .min(MAX_X11_LEGAL_EVDEV + EVDEV_KEY_OFFSET);
    let mut aux_fallback = None;
    for raw_kc in min_kc..=max_kc {
        let Some(evdev_kc) = raw_kc.checked_sub(EVDEV_KEY_OFFSET) else {
            continue;
        };
        if !activates(evdev_kc) {
            continue;
        }
        if !is_keypad_or_aux_evdev(evdev_kc) {
            return Some(evdev_kc);
        }
        if aux_fallback.is_none() {
            aux_fallback = Some(evdev_kc);
        }
    }
    aux_fallback
}

/// Build the modifier keycode list for a key level.
///
/// Crucially, `level3_evdev` (AltGr / `Mod5`) is pushed BEFORE `shift_evdev` (`Shift`):
/// under `TWO_LEVEL` `<RALT>` definitions like `lv3:ralt_switch_multikey` or `us(drix)`
/// (`[ISO_Level3_Shift, Multi_key]`), pressing Shift first turns `<RALT>` into `Multi_key`
/// instead of activating `Mod5`. Pressing AltGr first activates `Mod5`, and then Shift
/// combines cleanly for Level-4 characters.
fn pick_supported_mods(
    masks: &[u32],
    shift_mask: u32,
    mod5_mask: u32,
    supported_mask: u32,
    shift_evdev: u32,
    level3_evdev: Option<u32>,
) -> Option<Vec<u32>> {
    let mut best: Option<Vec<u32>> = None;
    for &mask in masks {
        if (mask & !supported_mask) != 0 {
            continue;
        }
        let mut mods = Vec::new();
        if mod5_mask != 0 && (mask & mod5_mask) != 0 {
            let l3 = level3_evdev?;
            mods.push(l3);
        }
        if shift_mask != 0 && (mask & shift_mask) != 0 {
            mods.push(shift_evdev);
        }
        if best.as_ref().is_none_or(|b| mods.len() < b.len()) {
            best = Some(mods);
        }
    }
    best
}

pub(crate) fn is_dead_keysym(keysym: u32) -> bool {
    (0xfe50..=0xfe6f).contains(&keysym)
}

fn dead_keysym_to_ascii(keysym: u32) -> Option<char> {
    match keysym {
        0xfe50 => Some('`'),  // XK_dead_grave
        0xfe51 => Some('\''), // XK_dead_acute
        0xfe52 => Some('^'),  // XK_dead_circumflex
        0xfe53 => Some('~'),  // XK_dead_tilde
        0xfe57 => Some('"'),  // XK_dead_diaeresis
        _ => None,
    }
}

fn qwerty_letter_evdev(ch: char) -> Option<u32> {
    match ch {
        'q' => Some(16),
        'w' => Some(17),
        'e' => Some(18),
        'r' => Some(19),
        't' => Some(20),
        'y' => Some(21),
        'u' => Some(22),
        'i' => Some(23),
        'o' => Some(24),
        'p' => Some(25),
        'a' => Some(30),
        's' => Some(31),
        'd' => Some(32),
        'f' => Some(33),
        'g' => Some(34),
        'h' => Some(35),
        'j' => Some(36),
        'k' => Some(37),
        'l' => Some(38),
        'z' => Some(44),
        'x' => Some(45),
        'c' => Some(46),
        'v' => Some(47),
        'b' => Some(48),
        'n' => Some(49),
        'm' => Some(50),
        _ => None,
    }
}

/// Convert a Unicode character to its X11/XKB keysym.
pub(crate) fn char_to_keysym(ch: char) -> Option<u32> {
    match ch {
        '\n' | '\r' => Some(0xff0d), // XK_Return
        '\t' => Some(0xff09),        // XK_Tab
        '\u{0008}' => Some(0xff08),  // XK_BackSpace
        ' '..='~' => Some(ch as u32),
        '\u{00a0}'..='\u{00ff}' => Some(ch as u32),
        c if (c as u32) >= 0x100 => Some(0x0100_0000 | (c as u32)),
        _ => None,
    }
}

/// Send a full key chord (modifiers pressed in order, base key tapped, modifiers
/// released in reverse order) with strict cancel-safety and combined error reporting.
pub(crate) async fn send_key_chord<F, Fut>(
    cancel: &CancellationToken,
    chord: &KeyChord,
    hold: Duration,
    gap: Duration,
    send: F,
) -> Result<(), GuiBackendError>
where
    F: FnMut(u32, KeyState) -> Fut,
    Fut: std::future::Future<Output = Result<(), GuiBackendError>>,
{
    send_key_events_with_cancel(cancel, &chord.mods, chord.evdev_keycode, hold, gap, send).await
}

/// Press `mods` in order, tap `key`, and unconditionally release `key` then `mods`
/// in reverse order on cancellation or error.
pub(crate) async fn send_key_events_with_cancel<F, Fut>(
    cancel: &CancellationToken,
    mods: &[u32],
    key: u32,
    hold: Duration,
    mod_gap: Duration,
    mut send: F,
) -> Result<(), GuiBackendError>
where
    F: FnMut(u32, KeyState) -> Fut,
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
                "failed to release modifier after key chord failure"
            );
            Err(GuiBackendError::Input(format!("{tap_err}; {rel_err}")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    // Linux evdev keycode constants for readability in assertions.
    const KEY_2: u32 = 3;
    const KEY_4: u32 = 5;
    const KEY_9: u32 = 10;
    const KEY_0: u32 = 11;
    const KEY_EQUAL: u32 = 13;
    const KEY_Q: u32 = 16;
    const KEY_E: u32 = 18;
    const KEY_Y: u32 = 21;
    const KEY_RIGHTBRACE: u32 = 27;
    const KEY_A: u32 = 30;
    const KEY_S: u32 = 31;
    const KEY_APOSTROPHE: u32 = 40;
    const KEY_Z: u32 = 44;

    /// Replay a `KeyChord` through a live `xkbcommon::xkb::State` and return `(keysym, utf8)`.
    fn replay_chord(
        layout: &str,
        variant: &str,
        options: Option<&str>,
        group: LayoutIndex,
        chord: &KeyChord,
    ) -> (u32, String) {
        let context = Context::new(CONTEXT_NO_FLAGS);
        let keymap = Keymap::new_from_names(
            &context,
            "",
            "",
            layout,
            variant,
            options.map(str::to_owned),
            KEYMAP_COMPILE_NO_FLAGS,
        )
        .expect("compile keymap");
        let mut state = State::new(&keymap);
        state.update_mask(0, 0, 0, 0, 0, group);
        for &m in &chord.mods {
            state.update_key(Keycode::new(m + EVDEV_KEY_OFFSET), KeyDirection::Down);
        }
        let base_kc = Keycode::new(chord.evdev_keycode + EVDEV_KEY_OFFSET);
        let sym = state.key_get_one_sym(base_kc).raw();
        let utf8 = state.key_get_utf8(base_kc);
        (sym, utf8)
    }

    #[test]
    fn us_layout_resolves_ascii_and_shifted_symbols() {
        let map = KeymapLookup::from_rmlvo("us", "").expect("us keymap");
        let shift = map.shift_keycode();

        assert_eq!(
            map.lookup_char('a'),
            Some(&KeyChord {
                evdev_keycode: KEY_A,
                mods: vec![],
                is_dead: false,
            })
        );
        assert_eq!(
            map.lookup_char('A'),
            Some(&KeyChord {
                evdev_keycode: KEY_A,
                mods: vec![shift],
                is_dead: false,
            })
        );
        assert_eq!(
            map.lookup_char('@'),
            Some(&KeyChord {
                evdev_keycode: KEY_2,
                mods: vec![shift],
                is_dead: false,
            })
        );
        assert_eq!(
            map.lookup_char('+'),
            Some(&KeyChord {
                evdev_keycode: KEY_EQUAL,
                mods: vec![shift],
                is_dead: false,
            })
        );
        // Finding #1 regression: $, (, ) must use main-block physical keys, never inet >247 or keypad.
        assert_eq!(
            map.lookup_char('$'),
            Some(&KeyChord {
                evdev_keycode: KEY_4,
                mods: vec![shift],
                is_dead: false,
            })
        );
        assert_eq!(
            map.lookup_char('('),
            Some(&KeyChord {
                evdev_keycode: KEY_9,
                mods: vec![shift],
                is_dead: false,
            })
        );
        assert_eq!(
            map.lookup_char(')'),
            Some(&KeyChord {
                evdev_keycode: KEY_0,
                mods: vec![shift],
                is_dead: false,
            })
        );
        // Characters genuinely absent from plain US layout return None (including '€', NOT ev435!).
        assert_eq!(map.lookup_char('€'), None);
        assert_eq!(map.lookup_char('ä'), None);
        assert_eq!(map.lookup_char('ß'), None);
        assert_eq!(map.lookup_char('日'), None);
    }

    #[test]
    fn de_layout_resolves_altgr_at_euro_unshifted_plus_and_qwertz() {
        let map = KeymapLookup::from_rmlvo("de", "").expect("de keymap");
        let shift = map.shift_keycode();
        let altgr = map
            .level3_shift_keycode()
            .expect("de has AltGr / ISO_Level3_Shift");

        assert_eq!(
            map.lookup_char('@'),
            Some(&KeyChord {
                evdev_keycode: KEY_Q,
                mods: vec![altgr],
                is_dead: false,
            })
        );
        // Finding #1 regression: '€' on DE must resolve to AltGr+E (evdev 18), not KEY_EURO (435).
        assert_eq!(
            map.lookup_char('€'),
            Some(&KeyChord {
                evdev_keycode: KEY_E,
                mods: vec![altgr],
                is_dead: false,
            })
        );
        assert_eq!(
            map.lookup_char('$'),
            Some(&KeyChord {
                evdev_keycode: KEY_4,
                mods: vec![shift],
                is_dead: false,
            })
        );
        assert_eq!(
            map.lookup_char('+'),
            Some(&KeyChord {
                evdev_keycode: KEY_RIGHTBRACE,
                mods: vec![],
                is_dead: false,
            })
        );
        assert_eq!(map.lookup_char('y').unwrap().evdev_keycode, KEY_Z);
        assert_eq!(map.lookup_char('z').unwrap().evdev_keycode, KEY_Y);
        assert_eq!(
            map.lookup_char('"'),
            Some(&KeyChord {
                evdev_keycode: KEY_2,
                mods: vec![shift],
                is_dead: false,
            })
        );
        for ch in ['ä', 'ö', 'ü', 'ß', '€'] {
            let chord = map
                .lookup_char(ch)
                .unwrap_or_else(|| panic!("missing {ch:?} on de"));
            assert!(
                chord.evdev_keycode <= MAX_X11_LEGAL_EVDEV,
                "{ch:?} resolved to X11-illegal evdev {}",
                chord.evdev_keycode
            );
            let (_, utf8) = replay_chord("de", "", None, 0, chord);
            assert_eq!(utf8, ch.to_string(), "xkb::State roundtrip failed for {ch:?}");
        }
    }

    #[test]
    fn all_layouts_resolve_x11_legal_main_keys_for_dollar_parens_and_euro() {
        for (layout, variant) in [
            ("us", ""),
            ("us", "intl"),
            ("us", "dvorak"),
            ("de", ""),
            ("fr", ""),
            ("es", ""),
            ("gb", ""),
        ] {
            let map = KeymapLookup::from_rmlvo(layout, variant).expect("keymap");
            for ch in ['$', '(', ')'] {
                let chord = map
                    .lookup_char(ch)
                    .unwrap_or_else(|| panic!("missing {ch:?} on {layout}({variant})"));
                assert!(
                    chord.evdev_keycode <= 127 && !is_keypad_or_aux_evdev(chord.evdev_keycode),
                    "{layout}({variant}) {ch:?} picked non-main keycode {}",
                    chord.evdev_keycode
                );
                let (_, utf8) = replay_chord(layout, variant, None, 0, chord);
                assert_eq!(
                    utf8,
                    ch.to_string(),
                    "roundtrip mismatch on {layout}({variant}) for {ch:?}"
                );
            }
            if let Some(euro) = map.lookup_char('€') {
                assert!(
                    euro.evdev_keycode <= MAX_X11_LEGAL_EVDEV,
                    "{layout}({variant}) € resolved to X11-illegal {}",
                    euro.evdev_keycode
                );
                let (_, utf8) = replay_chord(layout, variant, None, 0, euro);
                assert_eq!(utf8, "€");
            }
        }
    }

    #[test]
    fn fr_azerty_layout_resolves_altgr_at_and_swapped_a() {
        let map = KeymapLookup::from_rmlvo("fr", "").expect("fr keymap");
        let altgr = map
            .level3_shift_keycode()
            .expect("fr has AltGr / ISO_Level3_Shift");

        assert_eq!(map.lookup_char('a').unwrap().evdev_keycode, KEY_Q);
        assert_eq!(
            map.lookup_char('@'),
            Some(&KeyChord {
                evdev_keycode: KEY_0,
                mods: vec![altgr],
                is_dead: false,
            })
        );
    }

    #[test]
    fn gb_and_dvorak_layouts_resolve_expected_positions() {
        let gb = KeymapLookup::from_rmlvo("gb", "").expect("gb keymap");
        let gb_shift = gb.shift_keycode();
        assert_eq!(
            gb.lookup_char('"'),
            Some(&KeyChord {
                evdev_keycode: KEY_2,
                mods: vec![gb_shift],
                is_dead: false,
            })
        );
        assert_eq!(
            gb.lookup_char('@'),
            Some(&KeyChord {
                evdev_keycode: KEY_APOSTROPHE,
                mods: vec![gb_shift],
                is_dead: false,
            })
        );

        let dvorak = KeymapLookup::from_rmlvo("us", "dvorak").expect("dvorak keymap");
        assert_eq!(dvorak.lookup_char('a').unwrap().evdev_keycode, KEY_A);
        assert_ne!(dvorak.lookup_char('s').unwrap().evdev_keycode, KEY_S);
        assert_eq!(dvorak.lookup_char('s').unwrap().evdev_keycode, 39);
    }

    #[test]
    fn dead_key_ascii_chars_resolve_with_is_dead_on_european_layouts_and_prefer_non_dead() {
        for (layout, expected_dead) in [("de", "^`"), ("es", "^`"), ("se", "^`~")] {
            let map = KeymapLookup::from_rmlvo(layout, "").expect("keymap");
            for ch in expected_dead.chars() {
                let chord = map
                    .lookup_char(ch)
                    .unwrap_or_else(|| panic!("{layout}: missing dead ASCII {ch:?}"));
                assert!(
                    chord.is_dead,
                    "{layout}: expected is_dead=true for {ch:?}, got {chord:?}"
                );
                // Combo lookup (`ctrl+\`` / `ctrl+^`) must also find the dead key's evdev keycode.
                let combo = map
                    .lookup_combo_key(ch as u32, Some(ch), true)
                    .unwrap_or_else(|| panic!("{layout}: combo lookup failed for {ch:?}"));
                assert_eq!(combo.evdev_keycode, chord.evdev_keycode);
            }
        }

        // Regular ASCII '~' on de is AltGr + '+' (non-dead), so non-dead must win.
        let de = KeymapLookup::from_rmlvo("de", "").expect("de keymap");
        let tilde = de.lookup_char('~').expect("de tilde");
        assert!(!tilde.is_dead);
    }

    #[test]
    fn altgr_pressed_before_shift_works_under_two_level_ralt_options() {
        let cases: &[(&str, &str, Option<&str>, &[char])] = &[
            (
                "us",
                "intl",
                Some("lv3:ralt_switch_multikey"),
                &['^', '~', '"', '£', 'Ä', 'É'],
            ),
            (
                "de",
                "",
                Some("lv3:ralt_switch_multikey"),
                &['£', '™', 'ẞ'],
            ),
            ("us", "drix", None, &['₿', '¿', '¶', '÷', '¢', '¦']),
        ];
        for &(layout, variant, opt, chars) in cases {
            let map = KeymapLookup::from_rmlvo_with_options(
                layout,
                variant,
                opt.map(str::to_owned),
                0,
            )
            .expect("compile layout");
            for &ch in chars {
                let chord = map
                    .lookup_char(ch)
                    .unwrap_or_else(|| panic!("{layout}({variant}) {opt:?}: missing {ch:?}"));
                let (_, utf8) = replay_chord(layout, variant, opt, 0, chord);
                assert_eq!(
                    utf8,
                    ch.to_string(),
                    "{layout}({variant}) {opt:?}: Level-4 roundtrip failed for {ch:?} via {chord:?}"
                );
            }
        }
    }

    #[test]
    fn real_modifier_evdevs_never_select_fake_virtual_modifier_keys() {
        // Finding #8a: altwin:meta_win / lv3:win_switch / lv3:lalt_switch must activate real Mod4/Mod1.
        let mod_cases: &[(&str, &str, &str, u32, &str)] = &[
            ("us", "", "altwin:meta_win", XK_SUPER_L, "Mod4"),
            ("us", "", "altwin:left_meta_win", XK_SUPER_L, "Mod4"),
            ("us", "", "altwin:ctrl_win", XK_CONTROL_L, "Control"),
            ("us", "", "lv3:lalt_switch", XK_ALT_L, "Mod1"),
            ("us", "", "ctrl:swapcaps", XK_CONTROL_L, "Control"),
            ("us", "", "altwin:swap_lalt_lwin", XK_ALT_L, "Mod1"),
            ("us", "", "altwin:swap_lalt_lwin", XK_SUPER_L, "Mod4"),
        ];
        for &(layout, variant, opt, sym, xkb_mod_name) in mod_cases {
            let context = Context::new(CONTEXT_NO_FLAGS);
            let keymap = Keymap::new_from_names(
                &context,
                "",
                "",
                layout,
                variant,
                Some(opt.to_owned()),
                KEYMAP_COMPILE_NO_FLAGS,
            )
            .expect("keymap");
            let map = KeymapLookup::from_keymap(&keymap, 0);
            let evdev = map
                .modifier_evdev(sym)
                .unwrap_or_else(|| panic!("{opt}: missing modifier {sym:#x}"));
            assert!(
                !is_virtual_modifier_evdev(evdev),
                "{opt}: selected virtual modifier evdev {evdev}"
            );
            let mut state = State::new(&keymap);
            state.update_key(Keycode::new(evdev + EVDEV_KEY_OFFSET), KeyDirection::Down);
            assert!(
                state.mod_name_is_active(xkb_mod_name, STATE_MODS_EFFECTIVE),
                "{opt}: evdev {evdev} did not activate {xkb_mod_name}"
            );
        }

        // Finding #8b: compose:ralt,lv3:rwin_switch must pick real RWIN (126), NOT fake <LVL3> (84).
        for (layout, variant, ch) in [("de", "", '@'), ("fr", "", '@'), ("us", "intl", '`')] {
            let opt = "compose:ralt,lv3:rwin_switch";
            let map = KeymapLookup::from_rmlvo_with_options(
                layout,
                variant,
                Some(opt.to_owned()),
                0,
            )
            .expect("keymap");
            let chord = map.lookup_char(ch).expect("char");
            assert!(
                !chord.mods.contains(&84),
                "{layout}({variant}): picked fake <LVL3>=84 in {chord:?}"
            );
            let (_, utf8) = replay_chord(layout, variant, Some(opt), 0, chord);
            assert_eq!(utf8, ch.to_string());
        }
    }

    #[test]
    fn combo_lookup_supports_legacy_unicode_keysyms_and_non_latin_shortcuts() {
        let de = KeymapLookup::from_rmlvo("de", "").expect("de");
        let euro_sym = char_to_keysym('€').unwrap();
        let euro = de
            .lookup_combo_key(euro_sym, Some('€'), true)
            .expect("ctrl+€ on de");
        assert_eq!(euro.evdev_keycode, KEY_E);

        let pl = KeymapLookup::from_rmlvo("pl", "").expect("pl");
        assert!(
            pl.lookup_combo_key(char_to_keysym('ł').unwrap(), Some('ł'), true)
                .is_some()
        );

        // us,ru group 1 (Russian): both Latin shortcuts (ctrl+c/v/a/l) and Cyrillic work.
        let us_ru = KeymapLookup::from_rmlvo_with_options("us,ru", "", None, 1).expect("us,ru");
        assert_eq!(us_ru.layout(), 1);
        for ch in ['c', 'v', 'a', 'l'] {
            assert!(
                us_ru.lookup_combo_key(ch as u32, Some(ch), true).is_some(),
                "us,ru group 1 failed on ctrl+{ch}"
            );
        }
        assert!(
            us_ru
                .lookup_combo_key(char_to_keysym('с').unwrap(), Some('с'), true)
                .is_some()
        );

        // Standalone single-layout ru: modified Latin shortcuts fall back to physical QWERTY keys.
        let ru = KeymapLookup::from_rmlvo("ru", "").expect("ru");
        assert_eq!(
            ru.lookup_combo_key('c' as u32, Some('c'), true)
                .unwrap()
                .evdev_keycode,
            46
        );
        assert!(
            ru.lookup_combo_key(char_to_keysym('с').unwrap(), Some('с'), true)
                .is_some()
        );
    }

    #[test]
    fn control_chars_esc_and_del_are_rejected_by_lookup_char() {
        let us = KeymapLookup::from_rmlvo("us", "").expect("us");
        assert_eq!(us.lookup_char('\x1b'), None);
        assert_eq!(us.lookup_char('\x7f'), None);
        assert_eq!(us.lookup_char('\u{0001}'), None);
        assert!(us.lookup_char('\n').is_some());
        assert!(us.lookup_char('\t').is_some());
        assert!(us.lookup_char('\u{0008}').is_some());
    }

    #[tokio::test]
    async fn send_key_chord_releases_mods_and_base_on_cancel_and_error() {
        let chord = KeyChord {
            evdev_keycode: KEY_Q,
            mods: vec![100, 42], // AltGr, Shift_L
            is_dead: false,
        };

        let events = Arc::new(Mutex::new(Vec::<(u32, KeyState)>::new()));
        let ev = events.clone();
        let cancel = CancellationToken::new();
        send_key_chord(&cancel, &chord, Duration::ZERO, Duration::ZERO, |kc, st| {
            let ev = ev.clone();
            async move {
                ev.lock().unwrap().push((kc, st));
                Ok(())
            }
        })
        .await
        .expect("chord tap");
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                (100, KeyState::Pressed),
                (42, KeyState::Pressed),
                (KEY_Q, KeyState::Pressed),
                (KEY_Q, KeyState::Released),
                (42, KeyState::Released),
                (100, KeyState::Released),
            ]
        );

        let events_c = Arc::new(Mutex::new(Vec::<(u32, KeyState)>::new()));
        let ev_c = events_c.clone();
        let cancel2 = CancellationToken::new();
        let cancel_cb = cancel2.clone();
        let err = send_key_chord(
            &cancel2,
            &chord,
            Duration::from_millis(200),
            Duration::ZERO,
            move |kc, st| {
                let ev_c = ev_c.clone();
                let cancel_cb = cancel_cb.clone();
                async move {
                    ev_c.lock().unwrap().push((kc, st));
                    if kc == KEY_Q && st == KeyState::Pressed {
                        cancel_cb.cancel();
                    }
                    Ok(())
                }
            },
        )
        .await
        .expect_err("cancel expected");
        assert!(err.to_string().contains("cancelled"));
        assert_eq!(
            *events_c.lock().unwrap(),
            vec![
                (100, KeyState::Pressed),
                (42, KeyState::Pressed),
                (KEY_Q, KeyState::Pressed),
                (KEY_Q, KeyState::Released),
                (42, KeyState::Released),
                (100, KeyState::Released),
            ]
        );

        let events_e = Arc::new(Mutex::new(Vec::<(u32, KeyState)>::new()));
        let ev_e = events_e.clone();
        let cancel3 = CancellationToken::new();
        let msg = send_key_chord(&cancel3, &chord, Duration::ZERO, Duration::ZERO, |kc, st| {
            let ev_e = ev_e.clone();
            async move {
                ev_e.lock().unwrap().push((kc, st));
                if kc == KEY_Q && st == KeyState::Released {
                    return Err(GuiBackendError::Input("base release boom".into()));
                }
                if kc == 42 && st == KeyState::Released {
                    return Err(GuiBackendError::Input("shift release boom".into()));
                }
                Ok(())
            }
        })
        .await
        .expect_err("combined error expected")
        .to_string();
        assert!(msg.contains("base release boom"), "{msg}");
        assert!(msg.contains("shift release boom"), "{msg}");
    }
}
