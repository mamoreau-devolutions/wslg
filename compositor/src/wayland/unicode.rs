//! Characters the RDP client types as Unicode, such as what a Windows input method commits.
//!
//! Wayland and X11 apps only take keys, so a character goes out as the key that types it on the
//! current layout, with Shift if it needs it. A character the layout lacks is bound to a keycode
//! the layout leaves empty, in a keymap the compositor sends before the key, as `wtype` and
//! `xdotool` do. Keycodes stay at most 255, which X11 apps through Xwayland can read.

use smithay::input::keyboard::{Keycode, xkb};

/// Keycodes the layout leaves empty that characters are bound to, at most.
const SLOTS: usize = 8;

/// An empty keycode of the layout, and the character bound to it.
struct Slot {
    keycode: Keycode,
    name: String,
    bound: Option<char>,
}

/// Characters bound to empty keycodes of the current layout.
#[derive(Default)]
pub(super) struct UnicodeKeys {
    /// The layout's own keymap, captured when the first character needs binding, and its empty
    /// keycodes.
    base: Option<(String, Vec<Slot>)>,
    /// The slot to bind next, when no slot is free of characters.
    next: usize,
    /// A high surrogate waiting for its low surrogate.
    high_surrogate: Option<u16>,
    /// Characters held down, with the Linux key code and Shift each went out as.
    pub(super) held: Vec<(char, u32, bool)>,
}

impl UnicodeKeys {
    /// The character a UTF-16 code unit completes, once both halves of a surrogate pair came.
    pub(super) fn character(&mut self, code: u16) -> Option<char> {
        if (0xD800..0xDC00).contains(&code) {
            self.high_surrogate = Some(code);
            return None;
        }
        let units: Vec<u16> = match self.high_surrogate.take() {
            Some(high) if (0xDC00..0xE000).contains(&code) => vec![high, code],
            _ => vec![code],
        };
        char::decode_utf16(units).next()?.ok()
    }

    /// Forgets the bindings, as the layout changed.
    pub(super) fn reset(&mut self) {
        self.base = None;
        self.next = 0;
    }

    /// Binds `c` to an empty keycode, and returns that keycode and the keymap to send, or only the
    /// keycode when `c` is bound already. `keymap` is the current keymap, which becomes the base
    /// the first time.
    pub(super) fn bind(&mut self, c: char, keymap: &xkb::Keymap) -> Option<(Keycode, Option<String>)> {
        let base = self.base.get_or_insert_with(|| {
            let slots = empty_keycodes(keymap)
                .into_iter()
                .rev()
                .take(SLOTS)
                .filter_map(|keycode| {
                    Some(Slot {
                        keycode,
                        name: keymap.key_get_name(keycode)?.to_owned(),
                        bound: None,
                    })
                })
                .collect();
            (keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1), slots)
        });
        let (text, slots) = base;
        if let Some(slot) = slots.iter().find(|slot| slot.bound == Some(c)) {
            return Some((slot.keycode, None));
        }
        let held: Vec<u32> = self.held.iter().map(|(_, code, _)| *code + 8).collect();
        let free = |index: usize| !held.contains(&slots[index].keycode.raw());
        let count = slots.len();
        let index = (0..count).find(|&index| slots[index].bound.is_none()).or_else(|| {
            (0..count)
                .map(|offset| (self.next + offset) % count)
                .find(|&index| free(index))
        })?;
        self.next = (index + 1) % count.max(1);
        slots[index].bound = Some(c);
        let bindings: Vec<(&str, String)> = slots
            .iter()
            .filter_map(|slot| Some((slot.name.as_str(), keysym_name(slot.bound?)?)))
            .collect();
        let keymap = bind_symbols(text, &bindings)?;
        Some((slots[index].keycode, Some(keymap)))
    }
}

/// Keycodes up to 255 that have a name in `keymap` but no symbols.
fn empty_keycodes(keymap: &xkb::Keymap) -> Vec<Keycode> {
    let (min, max) = (keymap.min_keycode().raw().max(9), keymap.max_keycode().raw().min(255));
    (min..=max)
        .map(Keycode::new)
        .filter(|&keycode| keymap.key_get_name(keycode).is_some() && keymap.num_layouts_for_key(keycode) == 0)
        .collect()
}

/// The keysym name of a character, such as `eacute` or `U4E2D`.
fn keysym_name(c: char) -> Option<String> {
    let keysym = xkb::utf32_to_keysym(u32::from(c));
    (keysym.raw() != 0).then(|| xkb::keysym_get_name(keysym))
}

/// `keymap` text with `bindings` (key name, keysym name) added to its symbols, each key typing
/// its keysym whatever the modifiers.
fn bind_symbols(keymap: &str, bindings: &[(&str, String)]) -> Option<String> {
    let symbols = keymap.find("xkb_symbols")?;
    let end = symbols + keymap[symbols..].find("\n};")?;
    let mut text = String::with_capacity(keymap.len() + bindings.len() * 64);
    text.push_str(&keymap[..end]);
    for (name, keysym) in bindings {
        text.push_str(&format!("\n\tkey <{name}> {{ type= \"ONE_LEVEL\", [ {keysym} ] }};"));
    }
    text.push_str(&keymap[end..]);
    Some(text)
}

/// The key on `keymap`'s active `layout` that types `c` with the lock keys `locked` (a modifier
/// mask), and whether it needs Shift.
pub(super) fn key_on_layout(keymap: &xkb::Keymap, layout: u32, locked: u32, c: char) -> Option<(Keycode, bool)> {
    let keysym = xkb::utf32_to_keysym(u32::from(c));
    if keysym.raw() == 0 {
        return None;
    }
    let shift = 1u32 << keymap.mod_get_index(xkb::MOD_NAME_SHIFT);
    let (min, max) = (keymap.min_keycode().raw().max(9), keymap.max_keycode().raw());
    for (depressed, needs_shift) in [(0, false), (shift, true)] {
        let mut state = xkb::State::new(keymap);
        state.update_mask(depressed, 0, locked, 0, 0, layout);
        if let Some(keycode) = (min..=max)
            .map(Keycode::new)
            .find(|&keycode| state.key_get_one_sym(keycode) == keysym)
        {
            return Some((keycode, needs_shift));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keymap(layout: &str) -> xkb::Keymap {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        xkb::Keymap::new_from_names(&context, "", "pc105", layout, "", None, xkb::KEYMAP_COMPILE_NO_FLAGS)
            .expect("the layout compiles")
    }

    #[test]
    fn surrogate_pairs_make_one_character() {
        let mut keys = UnicodeKeys::default();
        assert_eq!(keys.character(0x00E9), Some('é'));
        assert_eq!(keys.character(0xD83D), None);
        assert_eq!(keys.character(0xDE00), Some('😀'));
        // A lone low surrogate is no character.
        assert_eq!(keys.character(0xDE00), None);
    }

    #[test]
    fn finds_characters_on_the_layout() {
        let us = keymap("us");
        let a = key_on_layout(&us, 0, 0, 'a').unwrap();
        assert_eq!((a.0.raw(), a.1), (38, false));
        let upper = key_on_layout(&us, 0, 0, 'A').unwrap();
        assert_eq!((upper.0.raw(), upper.1), (38, true));
        assert!(key_on_layout(&us, 0, 0, 'é').is_none());
        let french = keymap("fr");
        let e = key_on_layout(&french, 0, 0, 'é').unwrap();
        assert_eq!((e.0.raw(), e.1), (11, false));
    }

    #[test]
    fn binds_characters_the_layout_lacks() {
        let us = keymap("us");
        let mut keys = UnicodeKeys::default();
        let (keycode, text) = keys.bind('中', &us).unwrap();
        let text = text.expect("a new keymap");
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let bound =
            xkb::Keymap::new_from_string(&context, text, xkb::KEYMAP_FORMAT_TEXT_V1, xkb::KEYMAP_COMPILE_NO_FLAGS)
                .expect("the keymap compiles");
        assert!(keycode.raw() <= 255);
        assert_eq!(key_on_layout(&bound, 0, 0, '中').map(|(code, _)| code), Some(keycode));
        // Bound already: the same key, no new keymap.
        assert_eq!(keys.bind('中', &us), Some((keycode, None)));
        // Another character goes to another key.
        let (other, _) = keys.bind('é', &us).unwrap();
        assert_ne!(other, keycode);
    }
}
