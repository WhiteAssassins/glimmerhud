//! Toggle hotkey via X11 using libxcb (`QueryKeymap`), loaded at runtime so the layer has
//! no hard dependency on X. Proton/Wine games use XWayland, so this works on Wayland
//! desktops too while the game window has focus.
//!
//! xcb rather than Xlib: if the X connection drops, Xlib's default IO error handler
//! calls exit() and would take the game down with it; xcb just reports an error.

use std::ffi::{CString, c_char, c_int, c_uint, c_void};

type Connection = c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct Cookie {
    sequence: c_uint,
}

type Connect = unsafe extern "C" fn(*const c_char, *mut c_int) -> *mut Connection;
type HasError = unsafe extern "C" fn(*mut Connection) -> c_int;
type Disconnect = unsafe extern "C" fn(*mut Connection);
type GetSetup = unsafe extern "C" fn(*mut Connection) -> *const u8;
type GetKeyboardMapping = unsafe extern "C" fn(*mut Connection, u8, u8) -> Cookie;
type GetKeyboardMappingReply =
    unsafe extern "C" fn(*mut Connection, Cookie, *mut *mut c_void) -> *mut u8;
type MappingKeysyms = unsafe extern "C" fn(*const u8) -> *const u32;
type MappingKeysymsLength = unsafe extern "C" fn(*const u8) -> c_int;
type QueryKeymap = unsafe extern "C" fn(*mut Connection) -> Cookie;
type QueryKeymapReply = unsafe extern "C" fn(*mut Connection, Cookie, *mut *mut c_void) -> *mut u8;
type KeysymFromName = unsafe extern "C" fn(*const c_char, c_int) -> u32;

unsafe extern "C" {
    fn free(p: *mut c_void);
}

// Offsets in the X11 wire structs (xcb_setup_t, xcb_get_keyboard_mapping_reply_t,
// xcb_query_keymap_reply_t).
const SETUP_MIN_KEYCODE: usize = 34;
const SETUP_MAX_KEYCODE: usize = 35;
const MAPPING_KEYSYMS_PER_KEYCODE: usize = 1;
const KEYMAP_KEYS: usize = 8;

pub struct Hotkey {
    _xcb: libloading::Library,
    conn: *mut Connection,
    has_error: HasError,
    disconnect: Disconnect,
    query: QueryKeymap,
    query_reply: QueryKeymapReply,
    keycodes: Vec<u8>,
    was_down: bool,
}

// The connection is created and used only by the sampler thread.
unsafe impl Send for Hotkey {}

impl Hotkey {
    /// `spec` is a `+`-separated list of X keysym names, e.g. `Shift_R+F12`.
    pub fn new(spec: &str) -> Option<Self> {
        unsafe {
            let xcb = libloading::Library::new("libxcb.so.1").ok()?;
            let xkb = libloading::Library::new("libxkbcommon.so.0").ok()?;
            let connect: Connect = *xcb.get(b"xcb_connect\0").ok()?;
            let has_error: HasError = *xcb.get(b"xcb_connection_has_error\0").ok()?;
            let disconnect: Disconnect = *xcb.get(b"xcb_disconnect\0").ok()?;
            let get_setup: GetSetup = *xcb.get(b"xcb_get_setup\0").ok()?;
            let get_mapping: GetKeyboardMapping = *xcb.get(b"xcb_get_keyboard_mapping\0").ok()?;
            let get_mapping_reply: GetKeyboardMappingReply =
                *xcb.get(b"xcb_get_keyboard_mapping_reply\0").ok()?;
            let mapping_keysyms: MappingKeysyms =
                *xcb.get(b"xcb_get_keyboard_mapping_keysyms\0").ok()?;
            let mapping_len: MappingKeysymsLength =
                *xcb.get(b"xcb_get_keyboard_mapping_keysyms_length\0").ok()?;
            let query: QueryKeymap = *xcb.get(b"xcb_query_keymap\0").ok()?;
            let query_reply: QueryKeymapReply = *xcb.get(b"xcb_query_keymap_reply\0").ok()?;
            let keysym_from_name: KeysymFromName = *xkb.get(b"xkb_keysym_from_name\0").ok()?;

            let conn = connect(std::ptr::null(), std::ptr::null_mut());
            if conn.is_null() || has_error(conn) != 0 {
                if !conn.is_null() {
                    disconnect(conn);
                }
                return None;
            }
            let hotkey = |keycodes| Hotkey {
                _xcb: xcb,
                conn,
                has_error,
                disconnect,
                query,
                query_reply,
                keycodes,
                was_down: false,
            };

            let setup = get_setup(conn);
            let (min, max) = (*setup.add(SETUP_MIN_KEYCODE), *setup.add(SETUP_MAX_KEYCODE));
            let reply = get_mapping_reply(
                conn,
                get_mapping(conn, min, max - min + 1),
                std::ptr::null_mut(),
            );
            if reply.is_null() {
                drop(hotkey(Vec::new()));
                return None;
            }
            let per = *reply.add(MAPPING_KEYSYMS_PER_KEYCODE) as usize;
            let syms = std::slice::from_raw_parts(
                mapping_keysyms(reply),
                mapping_len(reply).max(0) as usize,
            );

            let mut keycodes = Vec::new();
            let mut ok = per > 0;
            for name in spec.split('+').map(str::trim) {
                let Ok(cname) = CString::new(name) else {
                    ok = false;
                    break;
                };
                let sym = keysym_from_name(cname.as_ptr(), 0);
                let code = syms
                    .chunks(per.max(1))
                    .position(|c| sym != 0 && c.contains(&sym));
                match code {
                    Some(i) => keycodes.push(min + i as u8),
                    None => {
                        eprintln!("glimmerhud: tecla desconocida en toggle_key: {name}");
                        ok = false;
                        break;
                    }
                }
            }
            free(reply as *mut c_void);
            let h = hotkey(keycodes);
            ok.then_some(h)
        }
    }

    /// True once per press of the whole combination.
    pub fn pressed(&mut self) -> bool {
        unsafe {
            if (self.has_error)(self.conn) != 0 {
                return false;
            }
            let reply =
                (self.query_reply)(self.conn, (self.query)(self.conn), std::ptr::null_mut());
            if reply.is_null() {
                return false;
            }
            let keys = std::slice::from_raw_parts(reply.add(KEYMAP_KEYS), 32);
            let down = combo_down(keys, &self.keycodes);
            free(reply as *mut c_void);
            edge(&mut self.was_down, down)
        }
    }
}

fn combo_down(keys: &[u8], keycodes: &[u8]) -> bool {
    keycodes.iter().all(|&k| key_down(keys, k))
}

/// True only on the transition from released to held.
fn edge(was_down: &mut bool, down: bool) -> bool {
    let e = down && !*was_down;
    *was_down = down;
    e
}

fn key_down(keys: &[u8], k: u8) -> bool {
    keys.get((k / 8) as usize)
        .is_some_and(|b| b & (1 << (k % 8)) != 0)
}

impl Drop for Hotkey {
    fn drop(&mut self) {
        unsafe { (self.disconnect)(self.conn) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keymap_bit_positions_and_combos() {
        let mut keys = [0u8; 32];
        keys[97 / 8] |= 1 << (97 % 8);
        keys[62 / 8] |= 1 << (62 % 8);
        assert!(key_down(&keys, 97));
        assert!(!key_down(&keys, 96));
        assert!(!key_down(&keys, 98));
        assert!(combo_down(&keys, &[62, 97]));
        assert!(!combo_down(&keys, &[62, 96]));
    }

    #[test]
    fn edge_fires_once_per_press() {
        let mut was = false;
        let seq: Vec<bool> = [false, true, true, false, true]
            .iter()
            .map(|&d| edge(&mut was, d))
            .collect();
        assert_eq!(seq, [false, true, false, false, true]);
    }

    #[test]
    fn keymap_bits() {
        let mut keys = [0u8; 32];
        keys[96 / 8] |= 1 << (96 % 8); // F12 on most layouts
        assert!(key_down(&keys, 96));
        assert!(!key_down(&keys, 95));
        assert!(!key_down(&keys[..4], 255));
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    #[kani::proof]
    fn key_down_in_bounds() {
        let keys: [u8; 32] = kani::any();
        let k: u8 = kani::any();
        let _ = key_down(&keys, k);
    }
}
