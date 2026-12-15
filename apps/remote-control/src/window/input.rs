use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
};

use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::PtInRect,
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, GetFocus, GetKeyState, MAPVK_VK_TO_VSC_EX, MapVirtualKeyW, ReleaseCapture,
            SetCapture, VIRTUAL_KEY, VK_CAPITAL, VK_CONTROL, VK_ESCAPE, VK_LBUTTON, VK_MBUTTON,
            VK_LWIN, VK_MENU, VK_NUMLOCK, VK_RBUTTON, VK_RWIN, VK_SCROLL, VK_SHIFT,
        },
        WindowsAndMessaging::*,
    },
};

use crate::{
    hotkeys::Action,
    keys::{self, KeyRouter, Mods, Route},
    log,
    proto::Msg,
    vp::letterbox,
};

use super::{
    STATE, WM_APP_GAME_MOUSE, WM_APP_LOCK_KEYS, close, fullscreen, game_mouse, hand_off,
    hands_off_to, hwnd, invalidate_caption, pick_monitor, picture, refresh_cursor, send, set_host_cursor,
    show_title, sibling_foreground_state,
};

#[cfg(feature = "preview")]
use super::PREVIEW_MODE;

/// `dwExtraInfo` of injected key events that `--hook-test` treats as real ones.
pub const HOOK_TEST_MARK: usize = 0x5243_4B54;

/// Win32 `wParam` bitmask for all mouse buttons (`MK_LBUTTON | MK_RBUTTON |
/// MK_MBUTTON | MK_XBUTTON1 | MK_XBUTTON2`).
const MOUSE_BUTTONS_MASK: usize = 0x73;

// 0: old/disconnected host; 1: needs initial snapshot; 2: snapshot queued.
static LOCK_KEYS: AtomicU8 = AtomicU8::new(0);
static GAMEPAD_RESYNC_EPOCH: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct UiInputState {
    hook: Option<HHOOK>,
    router: KeyRouter,
    ordinary_shortcuts: HashSet<u32>,
    /// Suppresses WM_CAPTURECHANGED when we call ReleaseCapture ourselves.
    releasing_capture: bool,
}

// The hook runs on the window's thread, inside its message loop.
thread_local! {
    static UI_INPUT: RefCell<UiInputState> = RefCell::default();
    /// Buttons whose press recaptured input; their release is not sent either.
    pub(super) static SKIP_UP: Cell<u8> = const { Cell::new(0) };
}

pub fn lock_keys_enabled() -> bool {
    LOCK_KEYS.load(Ordering::Acquire) != 0
}

pub(super) fn lock_keys_pending() -> bool {
    LOCK_KEYS.load(Ordering::Acquire) == 1
}

/// Only the selected control writer enables this after draining its old input queue.
pub fn enable_lock_keys(enabled: bool) {
    LOCK_KEYS.store(u8::from(enabled), Ordering::Release);
    if enabled && !hwnd().is_invalid() {
        unsafe {
            let _ = PostMessageW(Some(hwnd()), WM_APP_LOCK_KEYS, WPARAM(0), LPARAM(0));
        }
    }
}

/// On the picture UI thread: GetKeyState belongs to the thread's input queue.
pub(super) fn sync_lock_keys() {
    if lock_keys_enabled()
        && active()
        && unsafe { GetFocus() } == picture()
        && !crate::toolbar::has_popup()
        && !crate::toolbar::has_modal_popup()
    {
        let _ = LOCK_KEYS.compare_exchange(1, 2, Ordering::AcqRel, Ordering::Acquire);
        if let Some(s) = STATE.get() {
            let _ = s.ctrl.send(Msg::LockKeys { mask: keys::lock_keys() });
        }
    }
}

pub fn request_game_mouse() {
    let h = hwnd();
    if !h.is_invalid() {
        unsafe {
            let _ = PostMessageW(Some(h), WM_APP_GAME_MOUSE, WPARAM(1), LPARAM(0));
        }
    }
}

pub(super) fn clear_router() {
    UI_INPUT.with_borrow_mut(|ui| ui.router.clear());
}

/// Ctrl+Alt+Del on the host (needs its service).
pub fn send_sas() {
    send(Msg::ReleaseAll);
    clear_router();
    send(Msg::SendSas);
}

/// A shortcut from a menu (a Mac host's ⌘Tab…): `scans` pressed in order,
/// then let go in reverse, after letting go of whatever is held.
pub fn send_chord(scans: &[u16]) {
    send(Msg::ReleaseAll);
    clear_router();
    for &scan in scans {
        send(Msg::Key { scan, down: true });
    }
    for &scan in scans.iter().rev() {
        send(Msg::Key { scan, down: false });
    }
}

/// Ends the session.
pub fn disconnect() {
    send(Msg::ReleaseAll);
    clear_router();
    close();
}

pub fn captured() -> bool {
    STATE.get().is_some_and(|s| s.input && s.captured.load(Ordering::Relaxed))
}

pub(super) fn active() -> bool {
    captured() && unsafe { GetForegroundWindow() } == hwnd()
}

fn hook_on() -> bool {
    UI_INPUT.with_borrow(|ui| ui.hook.is_some())
}

/// Low-level keyboard hook is active whenever input is captured and the viewer
/// window has focus (both windowed and full screen), so Win / Alt+Tab / remote
/// shortcuts work seamlessly until focus leaves the window or Ctrl+Alt+Shift+Z.
fn should_install_hook(captured: bool, _is_fullscreen: bool) -> bool {
    captured
}

pub(super) fn should_release_mouse_capture(has_capture: bool, buttons_mask: usize) -> bool {
    has_capture && (buttons_mask & MOUSE_BUTTONS_MASK) == 0
}

pub(super) fn install_hook() {
    #[cfg(feature = "preview")]
    if PREVIEW_MODE.load(Ordering::Relaxed) {
        return;
    }
    if hook_on() || !should_install_hook(captured(), fullscreen()) {
        return;
    }
    let r = unsafe {
        GetModuleHandleW(None)
            .and_then(|m| SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), Some(m.into()), 0))
    };
    match r {
        Ok(h) => UI_INPUT.with_borrow_mut(|ui| ui.hook = Some(h)),
        Err(e) => log!("keyboard hook not installed, system keys stay local: {e}"),
    }
}

pub(super) fn remove_hook() {
    if let Some(h) = UI_INPUT.with_borrow_mut(|ui| {
        ui.router.reset_shortcuts();
        ui.hook.take()
    }) {
        unsafe {
            let _ = UnhookWindowsHookEx(h);
        }
    }
}

/// Input goes to the host again (a click on the picture).
pub(super) fn capture() {
    let pic = picture();
    if let Some(s) = STATE.get() {
        s.captured.store(true, Ordering::Relaxed);
    }
    if unsafe { GetFocus() } == pic {
        install_hook();
    }
    sync_lock_keys();
    log!("input captured");
    show_title(hwnd());
    refresh_cursor(pic);
    if !crate::toolbar::has_popup() && !crate::toolbar::has_modal_popup() {
        game_mouse::sync_auto();
    }
}

pub fn release_mouse_capture() {
    UI_INPUT.with_borrow_mut(|ui| ui.releasing_capture = true);
    unsafe {
        let _ = ReleaseCapture();
    }
    UI_INPUT.with_borrow_mut(|ui| ui.releasing_capture = false);
}

pub(super) fn releasing_capture() -> bool {
    UI_INPUT.with_borrow(|ui| ui.releasing_capture)
}

/// Ctrl+Alt+Shift+Z: the host lets go of everything, the local system gets keys and mouse back.
pub(super) fn release() {
    game_mouse::manual_release();
    if let Some(s) = STATE.get() {
        s.captured.store(false, Ordering::Relaxed);
    }
    send(Msg::ReleaseAll);
    clear_router();
    SKIP_UP.set(0);
    remove_hook();
    release_mouse_capture();
    log!("input released");
    show_title(hwnd());
    refresh_cursor(picture());
}

/// Releases any keys currently held on the host (called when a local toolbar
/// popup takes over keyboard routing so modifiers never stick remotely).
pub fn release_remote_keys() {
    game_mouse::stop("toolbar popup");
    send(Msg::ReleaseAll);
    clear_router();
    bump_gamepad_resync();
}

pub(super) fn bump_gamepad_resync() {
    GAMEPAD_RESYNC_EPOCH.fetch_add(1, Ordering::AcqRel);
}

/// Live gamepad focus query for the primary window's `GamepadViewer`:
/// `(group_focused, has_detached_windows, resync_epoch)`.
///
/// Combines this window's own focus flag with a live `GetForegroundWindow()`
/// check against this session group's popped-out display windows so switching
/// between displays keeps the shared gamepad active without ever getting stuck
/// if a child window crashes or is terminated.
pub fn gamepad_focus_state(self_focused: &AtomicBool) -> (bool, bool, u64) {
    let epoch = GAMEPAD_RESYNC_EPOCH.load(Ordering::Acquire);
    let input_ok = STATE.get().is_none_or(|s| s.input);
    let self_on = input_ok && self_focused.load(Ordering::Acquire);
    let (sibling_on, has_siblings) = sibling_foreground_state(input_ok);
    (self_on || sibling_on, has_siblings, epoch)
}

pub(super) fn set_focused(on: bool) {
    if let Some(s) = STATE.get() {
        s.focused.store(on && s.input, Ordering::Release);
    }
}

/// Releases held keys/buttons when this window loses focus. When focus moved to
/// one of our own detached display windows on the same host, release only
/// tracked keyboard keys instead of sending `Msg::ReleaseAll`, which would
/// unplug the shared virtual gamepad on the host.
pub(super) fn release_on_focus_loss() {
    game_mouse::stop("focus lost");
    if sibling_foreground_state(true).0 {
        let held = UI_INPUT.with_borrow_mut(|ui| ui.router.drain_remote());
        for scan in held {
            send(Msg::Key { scan, down: false });
        }
    } else {
        send(Msg::ReleaseAll);
        clear_router();
        bump_gamepad_resync();
    }
}

/// The session window lost foreground/activation: release held input, clear
/// local hook/capture, and restore captured state so switching back resumes control.
/// Toolbar popups stay open (they are owned non-topmost windows, so other apps
/// cover them naturally while local screenshot tools can capture them cleanly).
pub(super) fn deactivate() {
    set_focused(false);
    release_on_focus_loss();
    SKIP_UP.set(0);
    remove_hook();
    release_mouse_capture();
    if let Some(s) = STATE.get()
        && s.input
    {
        s.captured.store(true, Ordering::Relaxed);
    }
    invalidate_caption(hwnd());
    crate::toolbar::refresh();
    refresh_cursor(picture());
}

fn down(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetKeyState(vk.0 as i32) < 0 }
}

fn async_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetAsyncKeyState(vk.0 as i32) < 0 }
}

pub(super) fn mouse_down_outside_picture(pic: HWND) -> bool {
    if !async_down(VK_LBUTTON) && !async_down(VK_RBUTTON) && !async_down(VK_MBUTTON) {
        return false;
    }
    let mut r = RECT::default();
    let mut p = POINT::default();
    unsafe {
        if GetWindowRect(pic, &mut r).is_err() || GetCursorPos(&mut p).is_err() {
            return false;
        }
        !PtInRect(&r, p).as_bool()
    }
}

/// Whether the point is outside the client area: the pointer has left the
/// picture (as it does while the drag it started is captured).
pub(super) fn outside(x: i32, y: i32, c: RECT) -> bool {
    x < 0 || y < 0 || x >= c.right || y >= c.bottom
}

/// Window position to stream position (0..=65535), clamped to the picture, and
/// whether the pointer has left the window altogether (as it does while the
/// drag it started is captured).
pub(super) fn to_stream(hwnd: HWND, lparam: LPARAM) -> (u16, u16, bool) {
    let x = (lparam.0 & 0xffff) as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
    let mut c = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut c);
    }
    let stream = STATE.get().map(|s| *s.stream.lock().unwrap()).unwrap_or((1, 1));
    let r = letterbox(stream, (c.right.max(1) as u32, c.bottom.max(1) as u32));
    let norm = |v: i32, a: i32, b: i32| -> u16 {
        let span = (b - a - 1).max(1) as i64;
        ((v - a).clamp(0, span as i32) as i64 * 65535 / span) as u16
    };
    (norm(x, r.left, r.right), norm(y, r.top, r.bottom), outside(x, y, c))
}

unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && hook_key(unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) }) {
        return LRESULT(1);
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// True to keep the event from the local system.
fn hook_key(kb: &KBDLLHOOKSTRUCT) -> bool {
    let hwnd = hwnd();
    if crate::toolbar::wants_keyboard() || crate::toolbar::has_popup() {
        return false;
    }
    let test = STATE.get().is_some_and(|s| s.hook_test) && kb.dwExtraInfo == HOOK_TEST_MARK;
    // Injected events include a host on this same computer replaying our own
    // keys; sending them again would loop.
    if (kb.flags.0 & (LLKHF_INJECTED.0 | LLKHF_LOWER_IL_INJECTED.0) != 0 && !test) || !active() {
        return false;
    }
    let down = kb.flags.0 & LLKHF_UP.0 == 0;
    // Esc still goes to the host; held long enough, it also ends game mouse.
    if kb.vkCode == u32::from(VK_ESCAPE.0) && game_mouse::esc_held(down, kb.time) {
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_APP_GAME_MOUSE, WPARAM(4), LPARAM(0));
        }
    }
    let scan = event_scan(kb.vkCode, kb.scanCode, kb.flags.0 & LLKHF_EXTENDED.0 != 0);
    // Keys the hook swallows never reach this state, so it holds only what
    // the local system saw.
    let local = Mods {
        ctrl: async_down(VK_CONTROL), alt: async_down(VK_MENU), shift: async_down(VK_SHIFT),
        win: async_down(VK_LWIN) || async_down(VK_RWIN),
    };
    let mut bindings = super::viewer_hotkeys();
    if !super::boss_available() {
        bindings = bindings.with(Action::Boss, None).unwrap_or(bindings);
    }
    let route = UI_INPUT.with_borrow_mut(|ui| ui.router.route(kb.vkCode, scan, down, local, bindings));
    if STATE.get().is_some_and(|s| s.hook_test) {
        log!(
            "hook: vk {:#04x} scan {scan:#06x} {} -> {route:?}",
            kb.vkCode,
            if down { "down" } else { "up" }
        );
    }
    match route {
        Route::Local => false,
        Route::Remote { scan, down } => {
            send(Msg::Key { scan, down });
            // Our own keyboard must see the lock toggle too, or refocusing would undo it.
            // The hook still forwards it here, in order before the next keypad key.
            !(lock_keys_enabled()
                && [VK_CAPITAL, VK_NUMLOCK, VK_SCROLL].iter().any(|k| u32::from(k.0) == kb.vkCode))
        }
        Route::Drop => true,
        Route::Monitor(_) => {
            // The UI may write the selected display to disk; keep it out of the low-level hook.
            unsafe {
                let _ = PostMessageW(Some(hwnd), super::WM_APP_PICK_MONITOR, WPARAM(kb.vkCode as usize), LPARAM(0));
            }
            true
        }
        Route::Shortcut(action) => {
            // Do not close a window, switch fullscreen or contact the tray inside the hook.
            if action == Action::Release && let Some(s) = STATE.get() {
                s.captured.store(false, Ordering::Relaxed);
            }
            if let Err(err) = unsafe {
                PostMessageW(Some(hwnd), super::WM_APP_SESSION_SHORTCUT, WPARAM(action as usize), LPARAM(0))
            } {
                log!("shortcut dispatch: {err}");
            }
            true
        }
    }
}

pub(super) fn mouse_move(hwnd: HWND, lparam: LPARAM) {
    if game_mouse::active() || !active() || crate::toolbar::has_popup() {
        return;
    }
    let (x, y, outside) = to_stream(hwnd, lparam);
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    // A drag is captured by this window, so every move comes here even while
    // another window is over the pointer. If that window can carry the drag it
    // takes the pointer, as `hand_pointer_in` decides on the way in; if it
    // cannot, this one keeps the pointer and clamps it to its picture instead
    // of freezing it wherever another application happens to lie.
    let mine = unsafe { GetAncestor(hwnd, GA_ROOT) };
    let (sx, sy) = (p.x, p.y);
    let away = outside || hands_off_to(sx, sy, mine);
    if let Some(s) = STATE.get() {
        let mut last = s.last_pos.lock().unwrap();
        if *last == (x, y, sx, sy) {
            return;
        }
        *last = (x, y, sx, sy);
    }
    set_host_cursor(None);
    if away {
        // The windows on this desktop are not laid out the way the displays
        // are: the display under the mouse takes the pointer at the point the
        // mouse is over, so nothing is carried over from the gap between the
        // two windows.
        hand_off(sx, sy);
    } else {
        send(Msg::MouseMove { x, y });
    }
}

// A Down whose matching Up was delivered outside the window must not consume
// the Up of the next gesture (e.g. after dismissing a popup or recapturing).
pub(super) fn skip_button_up(mask: &'static std::thread::LocalKey<Cell<u8>>, bit: u8, down: bool) -> bool {
    let was = mask.get();
    mask.set(was & !bit);
    !down && was & bit != 0
}

pub(super) fn button(pic: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) {
    let x = ((wparam.0 >> 16) & 0xffff) as u16;
    let (b, pressed) = match msg {
        WM_LBUTTONDOWN => (0, true),
        WM_LBUTTONUP => (0, false),
        WM_RBUTTONDOWN => (1, true),
        WM_RBUTTONUP => (1, false),
        WM_MBUTTONDOWN => (2, true),
        WM_MBUTTONUP => (2, false),
        WM_XBUTTONDOWN => (if x == XBUTTON1 { 3 } else { 4 }, true),
        WM_XBUTTONUP => (if x == XBUTTON1 { 3 } else { 4 }, false),
        _ => return,
    };
    let bit = 1u8 << b;
    if game_mouse::stale_button_up(bit, pressed) {
        return;
    }
    if skip_button_up(&SKIP_UP, bit, pressed) {
        return;
    }
    if unsafe { GetForegroundWindow() } != hwnd() {
        return;
    }
    if game_mouse::active() {
        if captured() {
            game_mouse::button(b, pressed);
        }
        return;
    }
    if !captured() {
        if pressed && STATE.get().is_some_and(|s| s.input) {
            SKIP_UP.set(SKIP_UP.get() | bit);
            capture();
        }
        return;
    }
    mouse_move(pic, lparam);
    unsafe {
        if pressed {
            SetCapture(pic);
        } else if wparam.0 & MOUSE_BUTTONS_MASK == 0 {
            // No button left down (MK_LBUTTON | MK_RBUTTON | MK_MBUTTON | MK_XBUTTON1 | MK_XBUTTON2).
            release_mouse_capture();
        }
    }
    send(Msg::MouseButton { button: b, down: pressed });
}

fn event_scan(vk: u32, raw: u32, extended: bool) -> u16 {
    if raw == 0 {
        // Preserve full legacy mappings (including E1) when Windows omitted the scan.
        let mapped = unsafe { MapVirtualKeyW(vk, MAPVK_VK_TO_VSC_EX) } as u16;
        if vk == u32::from(VK_NUMLOCK.0) {
            return keys::event_scan_code(vk, u32::from(mapped & 0xff), true);
        }
        return mapped;
    }
    keys::event_scan_code(vk, raw, extended)
}

/// Keys that reach the window: all of them when the hook is not installed,
/// none while it is (it swallows what it sends). False to let Windows handle the key.
pub(super) fn key(wparam: WPARAM, lparam: LPARAM, pressed: bool) -> bool {
    let vk = wparam.0 as u32;
    let repeated = pressed && (lparam.0 & (1 << 30)) != 0;
    let was_shortcut = UI_INPUT.with_borrow_mut(|ui| {
        if repeated {
            ui.ordinary_shortcuts.contains(&vk)
        } else {
            let consumed = ui.ordinary_shortcuts.remove(&vk);
            !pressed && consumed
        }
    });
    if was_shortcut {
        return true;
    }
    if hook_on() {
        return true;
    }
    let mods = Mods {
        ctrl: down(VK_CONTROL), alt: down(VK_MENU), shift: down(VK_SHIFT),
        win: down(VK_LWIN) || down(VK_RWIN),
    };
    if pressed && let Some(action) = keys::shortcut(super::viewer_hotkeys(), vk, mods, false) {
        if !repeated {
            UI_INPUT.with_borrow_mut(|ui| ui.ordinary_shortcuts.insert(vk));
            run_shortcut(action);
        }
        return true;
    }
    if pressed && mods.ctrl && mods.alt && mods.shift && !mods.win && let Some(m) = keys::monitor_key(vk) {
        pick_monitor(m);
        return true;
    }
    if !active() {
        return false;
    }
    let scan = event_scan(vk, ((lparam.0 >> 16) & 0xff) as u32, (lparam.0 >> 24) & 1 == 1);
    if scan == 0 {
        return true;
    }
    send(Msg::Key { scan, down: pressed });
    true
}

pub(super) fn run_shortcut(action: Action) {
    if super::boss_hidden() {
        return;
    }
    match action {
        Action::Boss => super::ask_tray_to_toggle_boss(),
        Action::Fullscreen => {
            send(Msg::ReleaseAll);
            clear_router();
            super::toggle_fullscreen();
        }
        Action::Release => release(),
        Action::Sas => send_sas(),
        Action::Quit => disconnect(),
    }
}

#[cfg(test)]
mod tests {
    use super::{outside, should_install_hook, should_release_mouse_capture};
    use crate::window::cursor_state::should_hide_cursor;
    use windows::Win32::Foundation::RECT;

    #[test]
    fn a_pointer_outside_the_client_area_has_left_the_picture() {
        let c = RECT { left: 0, top: 0, right: 800, bottom: 600 };
        assert!(!outside(0, 0, c));
        assert!(!outside(799, 599, c));
        assert!(outside(800, 300, c), "the client area ends before its width");
        assert!(outside(300, 600, c));
        assert!(outside(-1, 300, c));
    }

    #[test]
    fn hook_installs_whenever_captured_and_windowed_keeps_cursor_visible() {
        assert!(should_install_hook(true, false));
        assert!(!should_install_hook(false, true));
        assert!(should_install_hook(true, true));

        assert!(!should_hide_cursor(false));
        assert!(should_hide_cursor(true));
    }

    #[test]
    fn mouse_capture_releases_whenever_no_buttons_are_held() {
        assert!(!should_release_mouse_capture(false, 0));
        assert!(!should_release_mouse_capture(false, 0x01));
        assert!(should_release_mouse_capture(true, 0));
        assert!(should_release_mouse_capture(true, 0x04 | 0x08));
        for bit in [0x01usize, 0x02, 0x10, 0x20, 0x40] {
            assert!(!should_release_mouse_capture(true, bit), "button bit {bit:#x} must keep capture");
            assert!(!should_release_mouse_capture(true, bit | 0x0C));
        }
    }
}
