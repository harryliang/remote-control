//! macOS: the Windows input-desktop and session tracking has no counterpart.
//! There is one desktop per logged-in user; the lock screen is detected so
//! the viewer can be told why the picture is black.

use anyhow::Result;

pub fn enable() {}

pub fn enabled() -> bool {
    false
}

pub fn follow() -> Result<Option<String>> {
    Ok(None)
}

/// The user's desktop is what the screen shows (not the lock screen).
pub fn user_desktop_shown() -> bool {
    !screen_locked()
}

/// The lock screen is up (Windows: so the session picks the main display).
pub fn lock_screen_shown() -> bool {
    screen_locked()
}

pub fn switched() -> bool {
    false
}

pub fn active_rdp_session() -> bool {
    false
}

/// `HINT_LOCKED` while the Mac shows its lock screen.
pub fn secure_screen_hint() -> u8 {
    if !crate::macsys::can_capture_screen() {
        crate::proto::HINT_MAC_PERMISSION
    } else if screen_locked() {
        crate::proto::HINT_LOCKED
    } else {
        crate::proto::HINT_NONE
    }
}

pub fn screen_locked() -> bool {
    session_snapshot().and_then(|(_, locked)| locked).unwrap_or(false)
}

pub(crate) fn unlocked_for_access() -> bool {
    session_snapshot().and_then(|(_, locked)| locked) == Some(false)
}

/// (On the console, locked) from one Quartz snapshot. No dictionary is not a GUI session.
pub(crate) fn session_state() -> (bool, bool) {
    session_snapshot().map(|(on_console, locked)| (on_console, locked.unwrap_or(false))).unwrap_or((false, false))
}

/// A missing lock key means unlocked; a missing session is not a grant.
fn session_snapshot() -> Option<(bool, Option<bool>)> {
    use std::ffi::c_void;
    type CFDictionaryRef = *const c_void;
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGSessionCopyCurrentDictionary() -> CFDictionaryRef;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFDictionaryGetValue(d: CFDictionaryRef, key: *const c_void) -> *const c_void;
        fn CFRelease(cf: *const c_void);
        fn CFBooleanGetValue(b: *const c_void) -> bool;
        fn CFGetTypeID(cf: *const c_void) -> usize;
        fn CFBooleanGetTypeID() -> usize;
    }
    unsafe {
        let d = CGSessionCopyCurrentDictionary();
        if d.is_null() {
            return None;
        }
        let bool_key = |name| {
            let key = crate::macsys::cf_string(name);
            if key.is_null() { return None; }
            let v = CFDictionaryGetValue(d, key);
            CFRelease(key);
            if v.is_null() {
                Some(false)
            } else {
                (CFGetTypeID(v) == CFBooleanGetTypeID()).then(|| CFBooleanGetValue(v))
            }
        };
        // CGSession.h defines kCGSessionOnConsoleKey with the extra S in the CFString.
        let on_console = bool_key("kCGSSessionOnConsoleKey").unwrap_or(false);
        let locked = bool_key("CGSSessionScreenIsLocked");
        CFRelease(d);
        Some((on_console, locked))
    }
}
