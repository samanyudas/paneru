use std::sync::LazyLock;
#[cfg(any(test, feature = "lua", not(feature = "test-support")))]
use std::{ffi::c_void, ptr::NonNull};

#[cfg(any(test, feature = "lua", not(feature = "test-support")))]
use objc2_core_foundation::{CFData, CFString};
use serde::Deserialize;
use stdext::function_name;
#[cfg(any(test, feature = "lua", not(feature = "test-support")))]
use tracing::error;

use crate::{
    errors::{Error, Result},
    platform::Modifiers,
};
#[cfg(any(test, feature = "lua", not(feature = "test-support")))]
use crate::{
    platform::{CFStringRef, OSStatus},
    util::{AXUIWrapper, MacResult},
};

pub(crate) fn deserialize_modifier<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Modifiers>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let Some(s) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };
    parse_modifiers(&s)
        .map(Some)
        .map_err(|e: Error| serde::de::Error::custom(e.to_string()))
}

#[cfg(test)]
#[expect(
    clippy::ref_option,
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if signature"
)]
pub(crate) fn serialize_modifier<S: serde::Serializer>(
    val: &Option<Modifiers>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.serialize_some(&val.as_ref().map(Modifiers::bits))
}

#[cfg(feature = "lua")]
pub(crate) fn format_modifiers(modifiers: Modifiers) -> String {
    let mut rem = modifiers;
    let mut parts = Vec::new();
    for (mask, name) in [
        (Modifiers::ALT, "alt"),
        (Modifiers::LALT, "lalt"),
        (Modifiers::RALT, "ralt"),
        (Modifiers::SHIFT, "shift"),
        (Modifiers::LSHIFT, "lshift"),
        (Modifiers::RSHIFT, "rshift"),
        (Modifiers::CMD, "cmd"),
        (Modifiers::LCMD, "lcmd"),
        (Modifiers::RCMD, "rcmd"),
        (Modifiers::CTRL, "ctrl"),
        (Modifiers::LCTRL, "lctrl"),
        (Modifiers::RCTRL, "rctrl"),
        (Modifiers::FN, "fn"),
    ] {
        if rem.contains(mask) {
            parts.push(name);
            rem.remove(mask);
        }
    }
    parts.join(" + ")
}

/// Resolves a keybinding chord string like `"ctrl+alt-h"` into a `(keycode, Modifiers)`
/// pair, generating the layout-aware virtual keymap on demand.
///
/// This is the entry point used by the Lua runtime's `paneru.bind`, so scripted
/// keybinds accept the exact same chord syntax as the TOML `[bindings]` table.
#[cfg(feature = "lua")]
pub(crate) fn resolve_chord(input: &str) -> Result<(u8, Modifiers)> {
    // Fast path: avoids the virtual keymap for common chords, keeping this
    // testable headlessly.
    if let Ok(resolved) = resolve_keybinding_str(input, &[]) {
        return Ok(resolved);
    }
    resolve_keybinding_str(input, virtual_keymap())
}

/// The layout-aware virtual keymap, computed once.
///
/// `generate_virtual_keymap` goes through Carbon/TIS, which is main-thread/
/// GUI-session sensitive, but `paneru.bind` runs on the Lua worker thread. So
/// the daemon primes this from the main thread at startup; the worker only
/// ever reads what was left behind.
#[cfg(feature = "lua")]
static VIRTUAL_KEYMAP: std::sync::OnceLock<Vec<(String, u8)>> = std::sync::OnceLock::new();

/// Computes the virtual keymap now, on the calling thread. Call once from the
/// main thread before anything can reach [`resolve_chord`].
#[cfg(feature = "lua")]
pub(crate) fn prime_virtual_keymap() {
    let _ = VIRTUAL_KEYMAP.set(generate_virtual_keymap());
}

/// The primed keymap. Falls back to computing it in place if priming never
/// happened (harmless in unit tests, rare elsewhere).
#[cfg(feature = "lua")]
pub(super) fn virtual_keymap() -> &'static [(String, u8)] {
    VIRTUAL_KEYMAP.get_or_init(keymap_for_config_parsing)
}

#[cfg(not(any(test, feature = "test-support")))]
pub(super) fn keymap_for_config_parsing() -> Vec<(String, u8)> {
    generate_virtual_keymap()
}

#[cfg(any(test, feature = "test-support"))]
pub(super) fn keymap_for_config_parsing() -> Vec<(String, u8)> {
    test_virtual_keymap()
}

/// Resolves a keybinding string like `"ctrl+alt-h"` into a `(keycode, Modifiers)` pair.
pub(super) fn resolve_keybinding_str(
    input: &str,
    virtual_keys: &[(String, u8)],
) -> Result<(u8, Modifiers)> {
    let mut parts: Vec<&str> = input.split('-').map(str::trim).collect();
    let key = parts
        .pop()
        .ok_or_else(|| Error::InvalidConfig("Empty keybinding string".to_string()))?;

    let modifiers = match parts.pop() {
        Some(mods) => parse_modifiers(mods)?,
        None => Modifiers::empty(),
    };

    if !parts.is_empty() {
        return Err(Error::InvalidConfig(format!(
            "Too many dashes in keybinding: {input:?}"
        )));
    }

    let code = keycode_for_key_name(key, virtual_keys).ok_or_else(|| {
        Error::InvalidConfig(format!("Unknown key '{key}' in keybinding: {input:?}"))
    })?;

    Ok((code, modifiers))
}

pub(super) fn keycode_for_key_name(key: &str, virtual_keys: &[(String, u8)]) -> Option<u8> {
    // A keypad key yields to the US position of the same name. On AZERTY only
    // the keypad types digits, and "1" must still bind the top-row key.
    let typed_by = |keypad: bool| {
        virtual_keys
            .iter()
            .find(|(k, c)| k == key && is_keypad(*c) == keypad)
            .map(|(_, c)| *c)
    };
    typed_by(false)
        .or_else(|| virtual_keycode().find(|(k, _)| *k == key).map(|(_, c)| *c))
        .or_else(|| typed_by(true))
        .or_else(|| literal_keycode().find(|(k, _)| *k == key).map(|(_, c)| *c))
}

fn is_keypad(code: u8) -> bool {
    virtual_keycode().any(|(name, c)| *c == code && name.starts_with("keypad"))
}

/// Parses a string containing modifier names (e.g., "alt", "shift", "cmd", "ctrl") separated by "+", and returns their combined bitmask.
///
/// # Arguments
///
/// * `input` - The string containing modifier names (e.g., "ctrl+alt").
///
/// # Returns
///
/// `Ok(Modifiers)` with the combined modifier bitmask if parsing is successful, otherwise `Err(String)` with an error message for an invalid modifier.
pub(super) fn parse_modifiers(input: &str) -> Result<Modifiers> {
    let mut out = Modifiers::empty();

    let modifiers = input.split('+').map(str::trim).collect::<Vec<_>>();
    for modifier in &modifiers {
        out |= match *modifier {
            "alt" => Modifiers::ALT,
            "lalt" => Modifiers::LALT,
            "ralt" => Modifiers::RALT,
            "shift" => Modifiers::SHIFT,
            "lshift" => Modifiers::LSHIFT,
            "rshift" => Modifiers::RSHIFT,
            "cmd" => Modifiers::CMD,
            "lcmd" => Modifiers::LCMD,
            "rcmd" => Modifiers::RCMD,
            "ctrl" => Modifiers::CTRL,
            "lctrl" => Modifiers::LCTRL,
            "rctrl" => Modifiers::RCTRL,
            "fn" => Modifiers::FN,
            _ => {
                return Err(Error::InvalidConfig(format!(
                    "{}: Invalid modifier: {modifier}",
                    function_name!()
                )));
            }
        }
    }
    Ok(out)
}

#[cfg(any(test, feature = "lua", not(feature = "test-support")))]
#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    /// Returns a reference to the currently selected keyboard layout input source that is ASCII-capable.
    ///
    /// # Returns
    ///
    /// A raw pointer to the `TISInputSourceRef` (a `c_void` pointer) if successful, otherwise `null_mut()`.
    fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> *mut c_void;

    /// Retrieves a specified property of an input source.
    ///
    /// # Arguments
    ///
    /// * `keyboard` - The raw pointer to the `TISInputSourceRef`.
    /// * `property` - The `CFStringRef` representing the property to retrieve (e.g., `kTISPropertyUnicodeKeyLayoutData`).
    ///
    /// # Returns
    ///
    /// A raw pointer to `CFData` containing the property value.
    fn TISGetInputSourceProperty(keyboard: *const c_void, property: CFStringRef) -> *mut CFData;

    /// Translates a virtual key code to a Unicode string according to the specified keyboard layout.
    ///
    /// # Arguments
    ///
    /// * `keyLayoutPtr` - A pointer to the keyboard layout data.
    /// * `virtualKeyCode` - The virtual key code to translate.
    /// * `keyAction` - The key action (e.g., `UCKeyAction::Down`).
    /// * `modifierKeyState` - The state of the modifier keys (e.g., `kUCKeyModifierAlphaLockBit`).
    /// * `keyboardType` - The type of keyboard, typically obtained from `LMGetKbdType()`.
    /// * `keyTranslateOptions` - Options for the translation process.
    /// * `deadKeyState` - A mutable reference to a `u32` representing the dead key state.
    /// * `maxStringLength` - The maximum length of the output Unicode string buffer.
    /// * `actualStringLength` - A mutable reference to an `isize` to store the actual length of the output Unicode string.
    /// * `unicodeString` - A mutable pointer to the buffer to store the resulting Unicode string.
    ///
    /// # Returns
    ///
    /// An `OSStatus` indicating success or failure.
    fn UCKeyTranslate(
        keyLayoutPtr: *const u8,
        virtualKeyCode: u16,
        keyAction: u16,
        modifierKeyState: u32,
        keyboardType: u32,
        keyTranslateOptions: u32,
        deadKeyState: &mut u32,
        maxStringLength: usize,
        actualStringLength: &mut isize,
        unicodeString: *mut u16,
    ) -> OSStatus;

    /// Returns the keyboard type for the system.
    ///
    /// # Returns
    ///
    /// A `u8` representing the keyboard type.
    fn LMGetKbdType() -> u8;

    /// A constant `CFStringRef` representing the property key for Unicode keyboard layout data.
    static kTISPropertyUnicodeKeyLayoutData: CFStringRef;

}

/// Returns an iterator over static tuples of virtual key names and their corresponding keycodes.
/// These keycodes identify physical keys on an ANSI-standard US keyboard layout.
///
/// # Returns
///
/// An iterator yielding references to `(&'static str, u8)` tuples.
pub(super) fn virtual_keycode() -> impl Iterator<Item = &'static (&'static str, u8)> {
    /*
     *  Summary:
     *    Virtual keycodes
     *
     *  Discussion:
     *    These constants are the virtual keycodes defined originally in
     *    Inside Mac Volume V, pg. V-191. They identify physical keys on a
     *    keyboard. Those constants with "ANSI" in the name are labeled
     *    according to the key position on an ANSI-standard US keyboard.
     *    For example, kVK_ANSI_A indicates the virtual keycode for the key
     *    with the letter 'A' in the US keyboard layout. Other keyboard
     *    layouts may have the 'A' key label on a different physical key;
     *    in this case, pressing 'A' will generate a different virtual
     *    keycode.
     */
    static VIRTUAL_KEYCODE: LazyLock<Vec<(&'static str, u8)>> = LazyLock::new(|| {
        vec![
            ("a", 0x00),
            ("s", 0x01),
            ("d", 0x02),
            ("f", 0x03),
            ("h", 0x04),
            ("g", 0x05),
            ("z", 0x06),
            ("x", 0x07),
            ("c", 0x08),
            ("v", 0x09),
            ("section", 0x0a), // iso keyboards only.
            ("b", 0x0b),
            ("q", 0x0c),
            ("w", 0x0d),
            ("e", 0x0e),
            ("r", 0x0f),
            ("y", 0x10),
            ("t", 0x11),
            ("1", 0x12),
            ("2", 0x13),
            ("3", 0x14),
            ("4", 0x15),
            ("6", 0x16),
            ("5", 0x17),
            ("equal", 0x18),
            ("9", 0x19),
            ("7", 0x1a),
            ("minus", 0x1b),
            ("8", 0x1c),
            ("0", 0x1d),
            ("rightbracket", 0x1e),
            ("o", 0x1f),
            ("u", 0x20),
            ("leftbracket", 0x21),
            ("i", 0x22),
            ("p", 0x23),
            ("l", 0x25),
            ("j", 0x26),
            ("quote", 0x27),
            ("k", 0x28),
            ("semicolon", 0x29),
            ("backslash", 0x2a),
            ("comma", 0x2b),
            ("slash", 0x2c),
            ("n", 0x2d),
            ("m", 0x2e),
            ("period", 0x2f),
            ("grave", 0x32),
            ("keypaddecimal", 0x41),
            ("keypadmultiply", 0x43),
            ("keypadplus", 0x45),
            ("keypadclear", 0x47),
            ("keypaddivide", 0x4b),
            ("keypadenter", 0x4c),
            ("keypadminus", 0x4e),
            ("keypadequals", 0x51),
            ("keypad0", 0x52),
            ("keypad1", 0x53),
            ("keypad2", 0x54),
            ("keypad3", 0x55),
            ("keypad4", 0x56),
            ("keypad5", 0x57),
            ("keypad6", 0x58),
            ("keypad7", 0x59),
            ("keypad8", 0x5b),
            ("keypad9", 0x5c),
        ]
    });
    VIRTUAL_KEYCODE.iter()
}

/// Returns an iterator over static tuples of literal key names and their corresponding keycodes.
/// These keycodes are for keys that are independent of the keyboard layout (e.g., Return, Tab, Space).
///
/// # Returns
///
/// An iterator yielding references to `(&'static str, u8)` tuples.
fn literal_keycode() -> impl Iterator<Item = &'static (&'static str, u8)> {
    /* keycodes for keys that are independent of keyboard layout*/
    static LITERAL_KEYCODE: LazyLock<Vec<(&'static str, u8)>> = LazyLock::new(|| {
        vec![
            ("return", 0x24),
            ("tab", 0x30),
            ("space", 0x31),
            ("delete", 0x33),
            ("escape", 0x35),
            ("command", 0x37),
            ("shift", 0x38),
            ("capslock", 0x39),
            ("option", 0x3a),
            ("control", 0x3b),
            ("rightcommand", 0x36),
            ("rightshift", 0x3c),
            ("rightoption", 0x3d),
            ("rightcontrol", 0x3e),
            ("function", 0x3f),
            ("f17", 0x40),
            ("volumeup", 0x48),
            ("volumedown", 0x49),
            ("mute", 0x4a),
            ("f18", 0x4f),
            ("f19", 0x50),
            ("f20", 0x5a),
            ("f5", 0x60),
            ("f6", 0x61),
            ("f7", 0x62),
            ("f3", 0x63),
            ("f8", 0x64),
            ("f9", 0x65),
            ("f11", 0x67),
            ("f13", 0x69),
            ("f16", 0x6a),
            ("f14", 0x6b),
            ("f10", 0x6d),
            ("contextualmenu", 0x6e),
            ("f12", 0x6f),
            ("f15", 0x71),
            ("help", 0x72),
            ("home", 0x73),
            ("pageup", 0x74),
            ("forwarddelete", 0x75),
            ("f4", 0x76),
            ("end", 0x77),
            ("f2", 0x78),
            ("pagedown", 0x79),
            ("f1", 0x7a),
            ("leftarrow", 0x7b),
            ("rightarrow", 0x7c),
            ("downarrow", 0x7d),
            ("uparrow", 0x7e),
        ]
    });
    LITERAL_KEYCODE.iter()
}

/// Represents the action of a key, used in `UCKeyTranslate`.
#[cfg(any(test, feature = "lua", not(feature = "test-support")))]
enum UCKeyAction {
    /// The key is going down.
    Down = 0, // key is going down
              /*
              Up = 1,      // key is going up
              AutoKey = 2, // auto-key down
              Display = 3, // get information for key display (as in Key Caps)
              */
}

/// Generates a vector of (`key_name`, keycode) tuples for virtual keys based on the current ASCII-capable keyboard layout.
/// This involves using macOS Carbon API functions to translate virtual keycodes to Unicode characters.
///
/// # Returns
///
/// A `Vec<(String, u8)>` containing the translated key names and their keycodes. Returns an empty vector if an error occurs during keyboard layout fetching.
#[cfg(any(test, feature = "lua", not(feature = "test-support")))]
pub(super) fn generate_virtual_keymap() -> Vec<(String, u8)> {
    // macOS aborts the process when two threads use the keyboard layout API
    // at once, so only one thread builds a keymap at a time.
    static KEYBOARD_LAYOUT_API: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = KEYBOARD_LAYOUT_API
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // SAFETY: `KEYBOARD_LAYOUT_API` serializes Carbon TIS calls; the returned
    // `TISInputSourceRef` is owned per the CoreFoundation Copy rule and null-checked
    // by `AXUIWrapper::from_retained`.
    let Ok(keyboard) = (unsafe {
        AXUIWrapper::from_retained(TISCopyCurrentASCIICapableKeyboardLayoutInputSource())
    }) else {
        error!(
            "{}: problem fetching current virtual keyboard layout.",
            function_name!()
        );
        return vec![];
    };
    // Keep `keyboard` alive across the entire `UCKeyTranslate` loop:
    // `TISGetInputSourceProperty` follows the CoreFoundation Get rule and
    // returns a borrowed `CFDataRef` whose backing buffer is owned by `keyboard`.
    let keyboard_layout = NonNull::new(unsafe {
        // SAFETY: `KEYBOARD_LAYOUT_API` serializes TIS calls, `keyboard` is a live
        // `TISInputSourceRef`, and `kTISPropertyUnicodeKeyLayoutData` is a static
        // Carbon constant; `NonNull::new` checks the returned `CFData` pointer.
        TISGetInputSourceProperty(
            keyboard.as_ptr::<c_void>(),
            kTISPropertyUnicodeKeyLayoutData,
        )
    })
    .map(|uchr| {
        // SAFETY: `uchr` is a non-null `CFData` borrowed from `keyboard`, which stays
        // alive until after the `UCKeyTranslate` loop below completes.
        unsafe { CFData::byte_ptr(uchr.as_ref()) }
    })
    .filter(|ptr| !ptr.is_null());
    let Some(keyboard_layout) = keyboard_layout else {
        error!(
            "{}: problem fetching current virtual keyboard layout.",
            function_name!()
        );
        return vec![];
    };

    let mut state = 0u32;
    let mut chars = vec![0u16; 256];
    let mut got: isize = 0;
    let keymap = virtual_keycode()
        .filter_map(|(_, keycode)| {
            // SAFETY: `keyboard_layout` points to valid `UCKeyboardLayout` bytes owned
            // by `keyboard` (kept alive until `drop(keyboard)` below), `chars` has
            // capacity `chars.len()`, `state` and `got` are valid out-references, and
            // `KEYBOARD_LAYOUT_API` serializes Carbon calls.
            unsafe {
                UCKeyTranslate(
                    keyboard_layout,
                    (*keycode).into(),
                    UCKeyAction::Down as u16,
                    0,
                    LMGetKbdType().into(),
                    1,
                    &mut state,
                    chars.len(),
                    &mut got,
                    chars.as_mut_ptr(),
                )
            }
            .to_result(function_name!())
            .ok()
            .map(|()| {
                // SAFETY: `UCKeyTranslate` succeeded and wrote `got` UTF-16 code units
                // (at most `chars.len()`) into `chars`.
                let name = unsafe { CFString::with_characters(None, chars.as_ptr(), got) }
                    .map(|chars| chars.to_string());
                name.zip(Some(*keycode))
            })
        })
        .flatten()
        .collect();
    drop(keyboard);
    keymap
}

#[cfg(any(test, feature = "test-support"))]
pub(super) fn test_virtual_keymap() -> Vec<(String, u8)> {
    virtual_keycode()
        .map(|(key, code)| ((*key).to_string(), *code))
        .collect()
}
