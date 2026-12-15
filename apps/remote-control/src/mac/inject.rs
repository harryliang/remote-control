//! macOS: the viewer's keyboard and mouse as CoreGraphics events (needs the
//! Accessibility permission). The protocol speaks PC keys (set-1 scan codes);
//! the modifiers map by what they do rather than where they sit, the same
//! way the Mac viewer maps them back, so shortcuts work in both directions:
//! PC Ctrl = ⌘ Command, PC Win = ⌃ Control, PC Alt = ⌥ Option. Ctrl+C on a
//! PC copies on the Mac; ⌘C on a Mac copies on the PC.

#![allow(dead_code)]

use std::{
    ffi::c_void,
    time::{Duration, Instant},
};

use crate::{log, macsys::Rect};

type CGEventRef = *mut c_void;
type CGEventSourceRef = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

const K_CG_EVENT_SOURCE_STATE_HID: i32 = 1;
const K_CG_HID_EVENT_TAP: u32 = 0;

const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
const K_CG_EVENT_OTHER_MOUSE_DRAGGED: u32 = 27;

const K_CG_MOUSE_EVENT_CLICK_STATE: u32 = 1;
const K_CG_MOUSE_EVENT_DELTA_X: u32 = 4;
const K_CG_MOUSE_EVENT_DELTA_Y: u32 = 5;
const K_CG_MOUSE_EVENT_PRESSURE: u32 = 2;
const K_CG_SCROLL_EVENT_UNIT_PIXEL: u32 = 0;

const FLAG_SHIFT: u64 = 0x0002_0000;
const FLAG_CONTROL: u64 = 0x0004_0000;
const FLAG_ALTERNATE: u64 = 0x0008_0000;
const FLAG_COMMAND: u64 = 0x0010_0000;
const FLAG_NUMERIC_PAD: u64 = 0x0020_0000;
const FLAG_SECONDARY_FN: u64 = 0x0080_0000;
/// The modifier flags, with the left / right ones a keyboard sets as well.
const MODIFIER_FLAGS: u64 = 0x00FF_0000 | 0x207F;

/// How long a modifier is held before the next key goes down. A shortcut sent
/// from a menu (or Force Quit for Ctrl+Alt+Del) arrives all at once, and macOS
/// may not take ⌥⌘Esc for its system shortcut when the keys come together.
const MOD_SETTLE: Duration = Duration::from_millis(30);

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventSourceCreate(state: i32) -> CGEventSourceRef;
    fn CGEventSourceSetLocalEventsSuppressionInterval(src: CGEventSourceRef, seconds: f64);
    fn CGEventSourceSetUserData(src: CGEventSourceRef, data: i64);
    fn CGEventCreate(src: CGEventSourceRef) -> CGEventRef;
    fn CGEventCreateMouseEvent(src: CGEventSourceRef, kind: u32, pos: CGPoint, button: u32) -> CGEventRef;
    fn CGEventCreateKeyboardEvent(src: CGEventSourceRef, key: u16, down: bool) -> CGEventRef;
    fn CGEventCreateScrollWheelEvent2(src: CGEventSourceRef, units: u32, count: u32, w1: i32, w2: i32, w3: i32) -> CGEventRef;
    fn CGEventKeyboardSetUnicodeString(e: CGEventRef, len: usize, s: *const u16);
    fn CGEventSetFlags(e: CGEventRef, flags: u64);
    fn CGEventGetFlags(e: CGEventRef) -> u64;
    fn CGEventSetIntegerValueField(e: CGEventRef, field: u32, v: i64);
    fn CGEventSetDoubleValueField(e: CGEventRef, field: u32, v: f64);
    fn CGEventGetLocation(e: CGEventRef) -> CGPoint;
    fn CGEventPost(tap: u32, e: CGEventRef);
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
}

fn post(e: CGEventRef) {
    if e.is_null() {
        return;
    }
    unsafe {
        CGEventPost(K_CG_HID_EVENT_TAP, e);
        CFRelease(e);
    }
}

/// The pointer's place on the desktop, in points.
pub fn cursor_location() -> (f64, f64) {
    unsafe {
        let e = CGEventCreate(std::ptr::null_mut());
        if e.is_null() {
            return (0.0, 0.0);
        }
        let p = CGEventGetLocation(e);
        CFRelease(e);
        (p.x, p.y)
    }
}

/// A modifier key: its Mac key code and the flag it sets.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mod {
    Shift,
    Control,
    Option,
    Command,
}

impl Mod {
    fn flag(self) -> u64 {
        match self {
            Mod::Shift => FLAG_SHIFT,
            Mod::Control => FLAG_CONTROL,
            Mod::Option => FLAG_ALTERNATE,
            Mod::Command => FLAG_COMMAND,
        }
    }
}

/// PC set-1 scan code (0xE0xx for extended keys) to a Mac virtual key code.
pub fn scan_to_mac(scan: u16) -> Option<u16> {
    Some(match scan {
        0x01 => 0x35, // Esc
        0x02 => 0x12,
        0x03 => 0x13,
        0x04 => 0x14,
        0x05 => 0x15,
        0x06 => 0x17,
        0x07 => 0x16,
        0x08 => 0x1A,
        0x09 => 0x1C,
        0x0A => 0x19,
        0x0B => 0x1D,
        0x0C => 0x1B, // -
        0x0D => 0x18, // =
        0x0E => 0x33, // Backspace
        0x0F => 0x30, // Tab
        0x10 => 0x0C, // Q
        0x11 => 0x0D,
        0x12 => 0x0E,
        0x13 => 0x0F,
        0x14 => 0x11,
        0x15 => 0x10,
        0x16 => 0x20,
        0x17 => 0x22,
        0x18 => 0x1F,
        0x19 => 0x23, // P
        0x1A => 0x21, // [
        0x1B => 0x1E, // ]
        0x1C => 0x24, // Return
        0x1D => 0x37, // Left Ctrl -> Command
        0x1E => 0x00, // A
        0x1F => 0x01,
        0x20 => 0x02,
        0x21 => 0x03,
        0x22 => 0x05,
        0x23 => 0x04,
        0x24 => 0x26,
        0x25 => 0x28,
        0x26 => 0x25, // L
        0x27 => 0x29, // ;
        0x28 => 0x27, // '
        0x29 => 0x32, // `
        0x2A => 0x38, // Left Shift
        0x2B => 0x2A, // backslash
        0x2C => 0x06, // Z
        0x2D => 0x07,
        0x2E => 0x08,
        0x2F => 0x09,
        0x30 => 0x0B,
        0x31 => 0x2D,
        0x32 => 0x2E, // M
        0x33 => 0x2B, // ,
        0x34 => 0x2F, // .
        0x35 => 0x2C, // /
        0x36 => 0x3C, // Right Shift
        0x37 => 0x43, // Keypad *
        0x38 => 0x3A, // Left Alt -> Option
        0x39 => 0x31, // Space
        0x3A => 0x39, // Caps Lock
        0x3B => 0x7A, // F1
        0x3C => 0x78,
        0x3D => 0x63,
        0x3E => 0x76,
        0x3F => 0x60,
        0x40 => 0x61,
        0x41 => 0x62,
        0x42 => 0x64,
        0x43 => 0x65,
        0x44 => 0x6D, // F10
        0x45 => 0x47, // Num Lock -> Keypad Clear
        0x46 => 0x6B, // Scroll Lock -> F14
        0x47 => 0x59, // Keypad 7
        0x48 => 0x5B,
        0x49 => 0x5C,
        0x4A => 0x4E, // Keypad -
        0x4B => 0x56,
        0x4C => 0x57,
        0x4D => 0x58,
        0x4E => 0x45, // Keypad +
        0x4F => 0x53,
        0x50 => 0x54,
        0x51 => 0x55,
        0x52 => 0x52, // Keypad 0
        0x53 => 0x41, // Keypad .
        0x56 => 0x0A, // ISO extra key
        0x57 => 0x67, // F11
        0x58 => 0x6F, // F12
        0x64 => 0x69, // F13
        0x65 => 0x6B,
        0x66 => 0x71,
        0x67 => 0x6A,
        0x68 => 0x40,
        0x69 => 0x4F,
        0x6A => 0x50,
        0x6B => 0x5A, // F20
        0x70 => 0x68, // JIS Kana
        0x73 => 0x5E, // JIS Ro (_)
        0x79 => 0x68, // Henkan -> Kana
        0x7B => 0x66, // Muhenkan -> Eisu
        0x7D => 0x5D, // JIS Yen
        0x7E => 0x5F, // Keypad , (JIS / Brazil)
        0xE01C => 0x4C, // Keypad Enter
        0xE01D => 0x36, // Right Ctrl -> right Command
        0xE020 => 0x4A, // Mute
        0xE02E => 0x49, // Volume down
        0xE030 => 0x48, // Volume up
        0xE035 => 0x4B, // Keypad /
        0xE037 => 0x69, // Print Screen -> F13
        0xE038 => 0x3D, // Right Alt -> right Option
        0xE047 => 0x73, // Home
        0xE048 => 0x7E, // Up
        0xE049 => 0x74, // Page Up
        0xE04B => 0x7B, // Left
        0xE04D => 0x7C, // Right
        0xE04F => 0x77, // End
        0xE050 => 0x7D, // Down
        0xE051 => 0x79, // Page Down
        0xE052 => 0x72, // Insert -> Help
        0xE053 => 0x75, // Delete -> forward delete
        0xE05B => 0x3B, // Left Win -> Control
        0xE05C => 0x3E, // Right Win -> right Control
        0xE05D => 0x6E, // Menu -> contextual menu
        _ => return None,
    })
}

/// The flag a keyboard sets for which of the two keys of a modifier is held.
fn side_flag(mac_key: u16) -> u64 {
    match mac_key {
        0x3B => 0x0001,
        0x38 => 0x0002,
        0x3C => 0x0004,
        0x37 => 0x0008,
        0x36 => 0x0010,
        0x3A => 0x0020,
        0x3D => 0x0040,
        0x3E => 0x2000,
        _ => 0,
    }
}

/// The modifier flags for these held Mac keys, as a keyboard sets them.
fn flags_of(keys: &[u16]) -> u64 {
    keys.iter().filter_map(|&k| modifier_of(k).map(|m| m.flag() | side_flag(k))).fold(0, |f, k| f | k)
}

fn modifier_of(mac_key: u16) -> Option<Mod> {
    match mac_key {
        0x38 | 0x3C => Some(Mod::Shift),
        0x3B | 0x3E => Some(Mod::Control),
        0x3A | 0x3D => Some(Mod::Option),
        0x37 | 0x36 => Some(Mod::Command),
        _ => None,
    }
}

/// Keys that macOS flags as keypad or function keys (arrows need both).
fn key_flags(mac_key: u16) -> u64 {
    match mac_key {
        0x7B..=0x7E => FLAG_NUMERIC_PAD | FLAG_SECONDARY_FN,
        0x72..=0x79 => FLAG_SECONDARY_FN,
        0x41 | 0x43 | 0x45 | 0x47 | 0x4B | 0x4C | 0x4E | 0x51..=0x5C => FLAG_NUMERIC_PAD,
        _ => 0,
    }
}

pub struct Injector {
    src: CGEventSourceRef,
    display: Rect,
    /// Mac keys held down (to let go of them in `release_all`).
    keys: Vec<u16>,
    /// Buttons held: bit 0 left, 1 right, 2 middle, 3 back, 4 forward.
    buttons: u8,
    pos: (f64, f64),
    /// For double clicks: when and where the last press was, and its count.
    last_click: Option<(Instant, u8, (f64, f64), i64)>,
    pen_down: bool,
    /// When a modifier last went down or up (`MOD_SETTLE`).
    mod_changed: Option<Instant>,
}

unsafe impl Send for Injector {}

impl Injector {
    pub fn new(display: Rect) -> Injector {
        let src = unsafe { CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_HID) };
        if !src.is_null() {
            unsafe {
                CGEventSourceSetLocalEventsSuppressionInterval(src, 0.0);
                // The privacy screen's event tap lets these through (and drops the Mac's own).
                CGEventSourceSetUserData(src, crate::privacy::INJECTED_MARK);
            }
        }
        // View-only sessions also create an injector. Only ask from an explicit local action.
        if !crate::macsys::can_post_events() {
            log!("input: this app may not control the Mac yet (System Settings > Privacy & Security > Accessibility)");
        }
        Injector {
            src,
            display,
            keys: Vec::new(),
            buttons: 0,
            pos: cursor_location(),
            last_click: None,
            pen_down: false,
            mod_changed: None,
        }
    }

    pub fn set_display(&mut self, display: Rect) {
        self.display = display;
    }

    fn flags(&self) -> u64 {
        flags_of(&self.keys)
    }

    fn stream_to_desktop(&self, x: u16, y: u16) -> (f64, f64) {
        let d = &self.display;
        let w = (d.right - d.left).max(1) as f64;
        let h = (d.bottom - d.top).max(1) as f64;
        // The last point stays inside the display.
        let px = d.left as f64 + (x as f64 / 65535.0) * (w - 0.5);
        let py = d.top as f64 + (y as f64 / 65535.0) * (h - 0.5);
        (px, py)
    }

    fn mouse_event(&self, kind: u32, button: u32, pos: (f64, f64)) -> CGEventRef {
        let e = unsafe { CGEventCreateMouseEvent(self.src, kind, CGPoint { x: pos.0, y: pos.1 }, button) };
        if !e.is_null() {
            unsafe { CGEventSetFlags(e, self.flags()) };
        }
        e
    }

    /// The move event kind for the buttons held (macOS wants drags for drags).
    fn move_kind(&self) -> (u32, u32) {
        if self.buttons & 1 != 0 {
            (K_CG_EVENT_LEFT_MOUSE_DRAGGED, 0)
        } else if self.buttons & 2 != 0 {
            (K_CG_EVENT_RIGHT_MOUSE_DRAGGED, 1)
        } else if self.buttons & 0b11100 != 0 {
            (K_CG_EVENT_OTHER_MOUSE_DRAGGED, 2)
        } else {
            (K_CG_EVENT_MOUSE_MOVED, 0)
        }
    }

    fn move_abs(&mut self, pos: (f64, f64), delta: Option<(i16, i16)>) {
        let (kind, button) = self.move_kind();
        let e = self.mouse_event(kind, button, pos);
        if !e.is_null()
            && let Some((dx, dy)) = delta
        {
            unsafe {
                CGEventSetIntegerValueField(e, K_CG_MOUSE_EVENT_DELTA_X, dx as i64);
                CGEventSetIntegerValueField(e, K_CG_MOUSE_EVENT_DELTA_Y, dy as i64);
            }
        }
        post(e);
        self.pos = pos;
    }

    pub fn move_to(&mut self, x: u16, y: u16) {
        let p = self.stream_to_desktop(x, y);
        self.move_abs(p, None);
    }

    pub fn move_delta(&mut self, dx: i16, dy: i16) {
        let (cx, cy) = cursor_location();
        let d = &self.display;
        let nx = (cx + dx as f64).clamp(d.left as f64, (d.right - 1) as f64);
        let ny = (cy + dy as f64).clamp(d.top as f64, (d.bottom - 1) as f64);
        self.move_abs((nx, ny), Some((dx, dy)));
    }

    pub fn button(&mut self, button: u8, down: bool) {
        let bit = 1u8 << button.min(4);
        if down == (self.buttons & bit != 0) {
            // Already so: a repeated down or a stray up.
            if !down {
                return;
            }
        }
        let pos = cursor_location();
        let (kind, cg_button) = match (button, down) {
            (0, true) => (K_CG_EVENT_LEFT_MOUSE_DOWN, 0),
            (0, false) => (K_CG_EVENT_LEFT_MOUSE_UP, 0),
            (1, true) => (K_CG_EVENT_RIGHT_MOUSE_DOWN, 1),
            (1, false) => (K_CG_EVENT_RIGHT_MOUSE_UP, 1),
            (2, true) => (K_CG_EVENT_OTHER_MOUSE_DOWN, 2),
            (2, false) => (K_CG_EVENT_OTHER_MOUSE_UP, 2),
            (3, true) => (K_CG_EVENT_OTHER_MOUSE_DOWN, 3),
            (3, false) => (K_CG_EVENT_OTHER_MOUSE_UP, 3),
            (_, true) => (K_CG_EVENT_OTHER_MOUSE_DOWN, 4),
            (_, false) => (K_CG_EVENT_OTHER_MOUSE_UP, 4),
        };
        // macOS counts clicks itself only for real hardware: a double click
        // needs the click state set on both presses and releases.
        let clicks = if down {
            let n = match self.last_click {
                Some((t, b, p, n))
                    if b == button
                        && t.elapsed().as_secs_f64() < double_click_interval()
                        && (p.0 - pos.0).abs() < 5.0
                        && (p.1 - pos.1).abs() < 5.0 =>
                {
                    n + 1
                }
                _ => 1,
            };
            self.last_click = Some((Instant::now(), button, pos, n));
            n
        } else {
            self.last_click.filter(|c| c.1 == button).map_or(1, |c| c.3)
        };
        if down {
            self.buttons |= bit;
        } else {
            self.buttons &= !bit;
        }
        let e = self.mouse_event(kind, cg_button, pos);
        if !e.is_null() {
            unsafe { CGEventSetIntegerValueField(e, K_CG_MOUSE_EVENT_CLICK_STATE, clicks) };
        }
        post(e);
    }

    /// A pen as the left button with pressure (macOS takes tablet events only
    /// from real tablets; drawing apps still see the pressure field).
    #[allow(clippy::too_many_arguments)]
    pub fn pen(&mut self, phase: u8, x: u16, y: u16, pressure: u16, _tilt_x: i8, _tilt_y: i8, _flags: u8) {
        let p = self.stream_to_desktop(x, y);
        match phase {
            0 | 2 => {
                let (kind, button) = self.move_kind();
                let e = self.mouse_event(kind, button, p);
                if !e.is_null() && self.pen_down {
                    unsafe { CGEventSetDoubleValueField(e, K_CG_MOUSE_EVENT_PRESSURE, pressure as f64 / 1024.0) };
                }
                post(e);
                self.pos = p;
            }
            1 => {
                self.move_abs(p, None);
                self.pen_down = true;
                self.button(0, true);
            }
            _ => {
                self.move_abs(p, None);
                if self.pen_down {
                    self.pen_down = false;
                    self.button(0, false);
                }
            }
        }
    }

    /// Wheel in Windows units (120 a notch, positive = up / right).
    pub fn wheel(&self, delta: i16, horizontal: bool) {
        // A notch scrolls about three lines (~40 pixels), as on Windows.
        let px = (delta as f64 / 120.0 * 40.0).round() as i32;
        let px = if px == 0 { delta.signum() as i32 } else { px };
        let e = unsafe {
            if horizontal {
                CGEventCreateScrollWheelEvent2(self.src, K_CG_SCROLL_EVENT_UNIT_PIXEL, 2, 0, -px, 0)
            } else {
                CGEventCreateScrollWheelEvent2(self.src, K_CG_SCROLL_EVENT_UNIT_PIXEL, 1, px, 0, 0)
            }
        };
        if !e.is_null() {
            unsafe { CGEventSetFlags(e, self.flags()) };
        }
        post(e);
    }

    pub fn key(&mut self, scan: u16, down: bool) {
        let Some(mac) = scan_to_mac(scan) else {
            log!("input: no Mac key for scan code 0x{scan:04x}");
            return;
        };
        let modifier = modifier_of(mac).is_some();
        if down && !modifier {
            let wait = self.mod_changed.map_or(Duration::ZERO, |t| MOD_SETTLE.saturating_sub(t.elapsed()));
            if !wait.is_zero() {
                std::thread::sleep(wait);
            }
        }
        if down {
            if !self.keys.contains(&mac) {
                self.keys.push(mac);
            }
        } else {
            self.keys.retain(|&k| k != mac);
        }
        // A modifier's event is a "flags changed" one; its flags say which are held after it.
        let e = unsafe { CGEventCreateKeyboardEvent(self.src, mac, down) };
        if !e.is_null() {
            unsafe {
                let other = CGEventGetFlags(e) & !MODIFIER_FLAGS;
                CGEventSetFlags(e, other | self.flags() | key_flags(mac));
            }
        }
        post(e);
        if modifier {
            self.mod_changed = Some(Instant::now());
        }
    }

    /// Text from the viewer's input method, typed as Unicode.
    pub fn text(&mut self, text: &str) {
        let units: Vec<u16> = text.encode_utf16().collect();
        // At most 20 UTF-16 units per event; do not split surrogate pairs.
        let mut i = 0;
        while i < units.len() {
            let mut end = (i + 20).min(units.len());
            if end < units.len() && (0xD800..0xDC00).contains(&units[end - 1]) {
                end -= 1;
            }
            for down in [true, false] {
                let e = unsafe { CGEventCreateKeyboardEvent(self.src, 0, down) };
                if !e.is_null() {
                    unsafe {
                        CGEventSetFlags(e, 0);
                        CGEventKeyboardSetUnicodeString(e, end - i, units[i..].as_ptr());
                    }
                }
                post(e);
            }
            i = end;
        }
    }

    pub fn release_all(&mut self) {
        for k in std::mem::take(&mut self.keys).into_iter().rev() {
            let e = unsafe { CGEventCreateKeyboardEvent(self.src, k, false) };
            post(e);
        }
        for b in 0..5u8 {
            if self.buttons & (1 << b) != 0 {
                self.button(b, false);
            }
        }
        self.buttons = 0;
    }

    /// Where the pointer is, over the streamed display (0..=65535).
    pub fn cursor(&self) -> (u16, u16) {
        let (x, y) = cursor_location();
        desktop_to_stream(&self.display, x, y)
    }

    // Native multitouch is Windows only: the Mac host never offers it
    // (`Streaming::multi_touch_supported`), so no touch frame is applied.
    pub fn touching(&self) -> bool {
        false
    }

    pub fn touch_flush_deadline(&self) -> Option<Instant> {
        None
    }

    pub fn flush_touch_update(&mut self, _ready: &impl Fn(Rect) -> bool) {}

    pub fn cancel_touch(&mut self) {}

    pub fn touch(&mut self, _frame: &crate::proto::TouchFrame, _ready: &impl Fn(Rect) -> bool) {}

    /// Caps Lock goes through as a key; the Mac has no Num or Scroll Lock to line up.
    pub fn sync_lock_keys(&mut self, _target: u8) {}
}

impl Drop for Injector {
    fn drop(&mut self) {
        self.release_all();
        if !self.src.is_null() {
            unsafe { CFRelease(self.src) };
        }
    }
}

/// A desktop point (points) as a stream position (0..=65535 on each axis).
pub fn desktop_to_stream(d: &Rect, px: f64, py: f64) -> (u16, u16) {
    let w = (d.right - d.left).max(1) as f64;
    let h = (d.bottom - d.top).max(1) as f64;
    let x = ((px - d.left as f64) / w * 65535.0).round().clamp(0.0, 65535.0) as u16;
    let y = ((py - d.top as f64) / h * 65535.0).round().clamp(0.0, 65535.0) as u16;
    (x, y)
}

/// The system's double-click time, in seconds.
fn double_click_interval() -> f64 {
    static V: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        let v = objc2_app_kit::NSEvent::doubleClickInterval();
        if v > 0.05 && v < 5.0 { v } else { 0.5 }
    })
}

pub fn nudge() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifier_flags_say_which_side_as_a_keyboard_does() {
        // ⌥⌘ from a PC's left Alt and left Ctrl.
        let held = [scan_to_mac(0x38).unwrap(), scan_to_mac(0x1D).unwrap()];
        assert_eq!(flags_of(&held), FLAG_ALTERNATE | 0x20 | FLAG_COMMAND | 0x08);
        assert_eq!(flags_of(&[0x36, 0x3E]), FLAG_COMMAND | 0x10 | FLAG_CONTROL | 0x2000);
        assert_eq!(flags_of(&[0x35, 0x0C]), 0);
        assert_eq!(flags_of(&held) & !MODIFIER_FLAGS, 0);
    }
}
