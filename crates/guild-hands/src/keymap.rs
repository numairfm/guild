use std::collections::HashMap;
use std::time::Duration;

use ashpd::desktop::remote_desktop::KeyState;
use tokio_util::sync::CancellationToken;
use xkbcommon::xkb::{
    Context, CONTEXT_NO_FLAGS, KEYMAP_COMPILE_NO_FLAGS, KEYMAP_FORMAT_TEXT_V1, Keycode, Keymap,
    LayoutIndex, keysym_to_utf32,
};

use crate::hands::GuiBackendError;

/// XKB keycodes are offset by +8 relative to Linux evdev keycodes.
pub(crate) const EVDEV_KEY_OFFSET: u32 = 8;

pub(crate) const XK_SHIFT_L: u32 = 0xffe1;
pub(crate) const XK_ISO_LEVEL3_SHIFT: u32 = 0xfe03;
const XK_VOID_SYMBOL: u32 = 0xffffff;
const DEFAULT_SHIFT_EVDEV: u32 = 42; // KEY_LEFTSHIFT
const RIGHT_ALT_EVDEV: u32 = 100; // KEY_RIGHTALT

/// A physical keystroke sequence (modifier evdev keycodes + base evdev keycode)
/// that produces a given keysym under the active XKB keymap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeyChord {
    pub evdev_keycode: u32,
    pub mods: Vec<u32>,
    pub is_dead: bool,
}

impl KeyChord {
    /// Lower cost is preferred when multiple keys/levels produce the same keysym:
    /// non-dead before dead, then modifier cost (unshifted=0 < Shift=1 < AltGr=2 < Shift+AltGr=3),
    /// then lower evdev keycode.
    fn rank(&self, shift_evdev: u32, level3_evdev: Option<u32>) -> (bool, u32, u32) {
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
        (self.is_dead, mod_cost, self.evdev_keycode)
    }
}

/// Pure-Rust reverse index from XKB keysym / Unicode char to the evdev key chord
/// required to produce it under the compositor's active keyboard layout.
#[derive(Debug, Clone)]
pub(crate) struct KeymapLookup {
    by_keysym: HashMap<u32, KeyChord>,
    by_char: HashMap<char, KeyChord>,
    shift_evdev: u32,
    #[cfg(test)]
    level3_evdev: Option<u32>,
    #[cfg(test)]
    layout: LayoutIndex,
}

impl KeymapLookup {
    pub fn from_keymap(keymap: &Keymap, layout: LayoutIndex) -> Self {
        let shift_evdev =
            find_modifier_evdev(keymap, layout, XK_SHIFT_L, Some(DEFAULT_SHIFT_EVDEV))
                .unwrap_or(DEFAULT_SHIFT_EVDEV);
        let level3_evdev =
            find_modifier_evdev(keymap, layout, XK_ISO_LEVEL3_SHIFT, Some(RIGHT_ALT_EVDEV));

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
                let cand_rank = candidate.rank(shift_evdev, level3_evdev);
                match by_keysym.get(&sym) {
                    Some(existing) if existing.rank(shift_evdev, level3_evdev) <= cand_rank => {}
                    _ => {
                        by_keysym.insert(sym, candidate.clone());
                    }
                }
                // Index by Unicode scalar too so legacy X11 keysyms (e.g. XK_EuroSign = 0x20ac)
                // resolve cleanly from lookup_char().
                if !is_dead {
                    let cp = keysym_to_utf32(keysym);
                    if cp != 0
                        && let Some(ch) = char::from_u32(cp)
                    {
                        match by_char.get(&ch) {
                            Some(existing)
                                if existing.rank(shift_evdev, level3_evdev) <= cand_rank => {}
                            _ => {
                                by_char.insert(ch, candidate);
                            }
                        }
                    }
                }
            }
        }

        Self {
            by_keysym,
            by_char,
            shift_evdev,
            #[cfg(test)]
            level3_evdev,
            #[cfg(test)]
            layout,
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
        let context = Context::new(CONTEXT_NO_FLAGS);
        let keymap = Keymap::new_from_names(
            &context,
            "",
            "",
            layout,
            variant,
            None,
            KEYMAP_COMPILE_NO_FLAGS,
        )
        .ok_or_else(|| {
            format!("failed to compile XKB keymap for layout '{layout}' variant '{variant}'")
        })?;
        Ok(Self::from_keymap(&keymap, 0))
    }

    pub fn lookup_keysym(&self, keysym: u32) -> Option<&KeyChord> {
        self.by_keysym.get(&keysym)
    }

    pub fn lookup_char(&self, ch: char) -> Option<&KeyChord> {
        if let Some(keysym) = char_to_keysym(ch)
            && let Some(chord) = self.by_keysym.get(&keysym)
        {
            return Some(chord);
        }
        self.by_char.get(&ch)
    }

    pub fn shift_keycode(&self) -> u32 {
        self.shift_evdev
    }

    #[cfg(test)]
    pub fn level3_shift_keycode(&self) -> Option<u32> {
        self.level3_evdev
    }

    #[cfg(test)]
    pub fn layout(&self) -> LayoutIndex {
        self.layout
    }
}

fn find_modifier_evdev(
    keymap: &Keymap,
    layout: LayoutIndex,
    target_sym: u32,
    preferred_evdev: Option<u32>,
) -> Option<u32> {
    let mut fallback = None;
    let min_kc = keymap.min_keycode().raw();
    let max_kc = keymap.max_keycode().raw();
    for raw_kc in min_kc..=max_kc {
        let Some(evdev_kc) = raw_kc.checked_sub(EVDEV_KEY_OFFSET) else {
            continue;
        };
        let kc = Keycode::new(raw_kc);
        let num_levels = keymap.num_levels_for_key(kc, layout);
        for level in 0..num_levels {
            let syms = keymap.key_get_syms_by_level(kc, layout, level);
            if syms.iter().any(|s| s.raw() == target_sym) {
                if preferred_evdev == Some(evdev_kc) {
                    return Some(evdev_kc);
                }
                if fallback.is_none() {
                    fallback = Some(evdev_kc);
                }
            }
        }
    }
    fallback
}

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
        if shift_mask != 0 && (mask & shift_mask) != 0 {
            mods.push(shift_evdev);
        }
        if mod5_mask != 0 && (mask & mod5_mask) != 0 {
            let l3 = level3_evdev?;
            mods.push(l3);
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
    const KEY_0: u32 = 11;
    const KEY_EQUAL: u32 = 13;
    const KEY_Q: u32 = 16;
    const KEY_Y: u32 = 21;
    const KEY_RIGHTBRACE: u32 = 27;
    const KEY_A: u32 = 30;
    const KEY_S: u32 = 31;
    const KEY_APOSTROPHE: u32 = 40;
    const KEY_Z: u32 = 44;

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
        // Characters genuinely absent from plain US layout return None.
        assert_eq!(map.lookup_char('ä'), None);
        assert_eq!(map.lookup_char('ß'), None);
        assert_eq!(map.lookup_char('日'), None);
    }

    #[test]
    fn de_layout_resolves_altgr_at_unshifted_plus_and_qwertz() {
        let map = KeymapLookup::from_rmlvo("de", "").expect("de keymap");
        let shift = map.shift_keycode();
        let altgr = map.level3_shift_keycode().expect("de has AltGr / ISO_Level3_Shift");

        assert_eq!(
            map.lookup_char('@'),
            Some(&KeyChord {
                evdev_keycode: KEY_Q,
                mods: vec![altgr],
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
            assert!(map.lookup_char(ch).is_some(), "missing {ch:?} on de layout");
        }
    }

    #[test]
    fn fr_azerty_layout_resolves_altgr_at_and_swapped_a() {
        let map = KeymapLookup::from_rmlvo("fr", "").expect("fr keymap");
        let altgr = map.level3_shift_keycode().expect("fr has AltGr / ISO_Level3_Shift");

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
        // On Dvorak, 's' sits on physical ';' (evdev 39), not QWERTY 's' (evdev 31).
        assert_ne!(dvorak.lookup_char('s').unwrap().evdev_keycode, KEY_S);
        assert_eq!(dvorak.lookup_char('s').unwrap().evdev_keycode, 39);
    }

    #[test]
    fn dead_keys_are_flagged_and_non_dead_preferred() {
        let de = KeymapLookup::from_rmlvo("de", "").expect("de keymap");
        // dead_circumflex keysym is 0xfe52
        if let Some(dead) = de.lookup_keysym(0xfe52) {
            assert!(dead.is_dead);
        }
        // Regular ASCII '~' on de is AltGr + '+' (non-dead).
        let tilde = de.lookup_char('~').expect("de tilde");
        assert!(!tilde.is_dead);
    }

    #[tokio::test]
    async fn send_key_chord_releases_mods_and_base_on_cancel_and_error() {
        let chord = KeyChord {
            evdev_keycode: KEY_Q,
            mods: vec![42, 100], // Shift_L, AltGr
            is_dead: false,
        };

        // Happy path: mods pressed in order, base tapped, mods released in reverse.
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
                (42, KeyState::Pressed),
                (100, KeyState::Pressed),
                (KEY_Q, KeyState::Pressed),
                (KEY_Q, KeyState::Released),
                (100, KeyState::Released),
                (42, KeyState::Released),
            ]
        );

        // Cancel during base hold releases base key and all modifiers in reverse order.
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
                (42, KeyState::Pressed),
                (100, KeyState::Pressed),
                (KEY_Q, KeyState::Pressed),
                (KEY_Q, KeyState::Released),
                (100, KeyState::Released),
                (42, KeyState::Released),
            ]
        );

        // Combined error reporting when base release AND modifier release both fail.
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
                if kc == 100 && st == KeyState::Released {
                    return Err(GuiBackendError::Input("altgr release boom".into()));
                }
                Ok(())
            }
        })
        .await
        .expect_err("combined error expected")
        .to_string();
        assert!(msg.contains("base release boom"), "{msg}");
        assert!(msg.contains("altgr release boom"), "{msg}");
        assert_eq!(
            *events_e.lock().unwrap(),
            vec![
                (42, KeyState::Pressed),
                (100, KeyState::Pressed),
                (KEY_Q, KeyState::Pressed),
                (KEY_Q, KeyState::Released),
                (100, KeyState::Released),
                (42, KeyState::Released),
            ]
        );
    }
}
