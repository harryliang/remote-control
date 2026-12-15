//! The lobby's icon in the taskbar's notification area, while it runs: a
//! click opens the window, the menu opens it or quits. Closing the window
//! only hides it. A second lobby started asks this one to show its window.

use std::{cell::Cell, path::Path, sync::{
    OnceLock,
    atomic::{AtomicBool, AtomicIsize, Ordering},
}};

use windows::{
    Win32::{
        Foundation::{HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey},
            Shell::{
                NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIN_BALLOONUSERCLICK, NOTIFYICONDATAW,
                Shell_NotifyIconW,
            },
            WindowsAndMessaging::{
                AllowSetForegroundWindow, AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
                DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics, HICON,
                IMAGE_ICON, IsIconic, IsWindowVisible, LR_DEFAULTCOLOR, LR_SHARED, LoadImageW, MF_SEPARATOR, MF_STRING, MSG,
                PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SM_CXSMICON, SM_CYSMICON,
                SMTO_ABORTIFHUNG, SMTO_BLOCK, SW_HIDE, SW_RESTORE, SW_SHOW, SendMessageTimeoutW, SetForegroundWindow,
                ShowWindow, TPM_BOTTOMALIGN, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WINDOW_EX_STYLE,
                RemovePropW, SetPropW, ShowWindowAsync, WM_HOTKEY, WM_APP, WM_COMMAND, WM_CONTEXTMENU, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW, WS_POPUP,
            },
        },
    },
    core::{HSTRING, PCWSTR, w},
};

pub(super) const CLASS: PCWSTR = w!("remote-control-tray");
/// From the icon (`uCallbackMessage`).
const WM_TRAY: u32 = WM_APP + 1;
/// From a second lobby: show the window.
const WM_OPEN: u32 = WM_APP + 2;
const CMD_OPEN: usize = 1;
const CMD_QUIT: usize = 2;
const CMD_RESTORE: usize = 3;
const WM_BIND_BOSS: u32 = WM_APP + 3;
// Read by viewers spawned while the group is hidden.
const BOSS_HIDDEN_PROP: PCWSTR = w!("remote-control.boss-hidden");
use crate::hotkeys::{Action, Hotkey, Hotkeys, win};

thread_local! {
    static BINDING: Cell<Option<(i32, Hotkey)>> = const { Cell::new(None) };
    static BOSS: Cell<Option<bool>> = const { Cell::new(None) };
}
static PROFILE: OnceLock<usize> = OnceLock::new();

fn register_boss(hwnd: HWND, next: Option<Hotkey>) -> windows::core::Result<()> {
    BINDING.with(|binding| {
        let old = binding.get();
        if old.map(|(_, key)| key) == next { return Ok(()); }
        let new = if let Some(key) = next {
            let id = if old.is_some_and(|(id, _)| id == 1) { 2 } else { 1 };
            unsafe { RegisterHotKey(Some(hwnd), id, win::win32_mods(key), key.vk().into())? };
            Some((id, key))
        } else { None };
        if let Some((id, _)) = old
            && let Err(e) = unsafe { UnregisterHotKey(Some(hwnd), id) }
        {
            if let Some((id, _)) = new
                && let Err(cleanup) = unsafe { UnregisterHotKey(Some(hwnd), id) }
            {
                crate::log!("tray: remove trial registration: {cleanup}");
            }
            return Err(e);
        }
        binding.set(new);
        Ok(())
    })
}

pub(super) fn set_boss_key(key: Option<Hotkey>) -> anyhow::Result<()> {
    let hwnd = ICON.load(Ordering::SeqCst);
    anyhow::ensure!(hwnd != 0, "{}", crate::i18n::tr("托盘尚未启动", "Tray is not ready"));
    let packed = key.map_or(0, |key| usize::from(key.vk()) | usize::from(key.modifiers()) << 8);
    let mut result = 0;
    let sent = unsafe {
        SendMessageTimeoutW(HWND(hwnd as *mut _), WM_BIND_BOSS, WPARAM(packed), LPARAM(0),
            SMTO_ABORTIFHUNG | SMTO_BLOCK, 500, Some(&mut result))
    };
    anyhow::ensure!(sent.0 != 0 && result == 1, "{}",
        crate::i18n::tr("无法注册全局快捷键，可能已被系统或其他程序占用",
                       "Cannot register global shortcut. It may be in use by Windows or another app."));
    Ok(())
}

fn set_boss_hidden(hidden: bool) {
    let Some(&hash) = PROFILE.get() else { return };
    BOSS.with(|boss| {
        if hidden && boss.get().is_some() { return; }
        let icon = HWND(ICON.load(Ordering::SeqCst) as *mut _);
        if hidden {
            if let Err(e) = unsafe { SetPropW(icon, BOSS_HIDDEN_PROP, Some(HANDLE(1 as *mut _))) } {
                crate::log!("tray: publish boss mode state: {e}");
                return;
            }
        } else {
            let _ = unsafe { RemovePropW(icon, BOSS_HIDDEN_PROP) };
        }
        let msg = win::wm_boss_set();
        if msg != 0 {
            for hwnd in win::enum_session_windows(hash) {
                if let Err(e) = unsafe { PostMessageW(Some(hwnd), msg, WPARAM(hidden as usize), LPARAM(hash as isize)) } {
                    crate::log!("tray: boss mode notification failed: {e}");
                }
            }
        }
        if hidden {
            let visible = window().is_some_and(|h| unsafe { IsWindowVisible(h).as_bool() });
            boss.set(Some(visible));
            if visible && let Some(h) = window() {
                let _ = unsafe { ShowWindowAsync(h, SW_HIDE) };
            }
        } else if boss.take() == Some(true) && let Some(h) = window() {
            let _ = unsafe { ShowWindowAsync(h, SW_SHOW) };
        }
    });
}

fn toggle_boss() {
    set_boss_hidden(BOSS.with(|boss| boss.get().is_none()));
}

/// The lobby window, once it exists.
static LOBBY: AtomicIsize = AtomicIsize::new(0);
/// The icon's window, once it is up.
static ICON: AtomicIsize = AtomicIsize::new(0);
static TOLD: AtomicBool = AtomicBool::new(false);
static QUITTING: AtomicBool = AtomicBool::new(false);

struct Handlers {
    shown: Box<dyn Fn() + Send + Sync>,
    quit: Box<dyn Fn() + Send + Sync>,
}

static HANDLERS: OnceLock<Handlers> = OnceLock::new();
static TASKBAR_CREATED: OnceLock<u32> = OnceLock::new();

pub fn set_window(hwnd: HWND) {
    LOBBY.store(hwnd.0 as isize, Ordering::SeqCst);
}

fn window() -> Option<HWND> {
    let h = LOBBY.load(Ordering::SeqCst);
    (h != 0).then_some(HWND(h as *mut _))
}

/// Set when `show()` is requested (including if clicked before the window handle
/// is registered during startup).
static WANT_VISIBLE: AtomicBool = AtomicBool::new(false);

pub fn want_visible() -> bool {
    WANT_VISIBLE.load(Ordering::SeqCst)
}

/// Shows the lobby window in front, and tells the backend.
pub fn show() {
    set_boss_hidden(false);
    WANT_VISIBLE.store(true, Ordering::SeqCst);
    if let Some(h) = window() {
        unsafe {
            let _ = ShowWindow(h, if IsIconic(h).as_bool() { SW_RESTORE } else { SW_SHOW });
            let _ = SetForegroundWindow(h);
        }
    }
    if let Some(hs) = HANDLERS.get() {
        (hs.shown)();
    }
}

/// Hides the lobby window (the icon stays). The first time, a notification
/// says where it went.
pub fn hide() {
    WANT_VISIBLE.store(false, Ordering::SeqCst);
    if let Some(h) = window() {
        unsafe {
            let _ = ShowWindow(h, SW_HIDE);
        }
    }
    if !TOLD.swap(true, Ordering::SeqCst) {
        notify(
            crate::i18n::tr("Remote Control 还在运行", "Remote Control is still running"),
            crate::i18n::tr("点这里的图标打开窗口，右键可以退出", "Click this icon to open the window, or right-click to quit"),
        );
    }
}

pub fn notify_text() {
    if window().is_some_and(|h| unsafe { IsWindowVisible(h).as_bool() && !IsIconic(h).as_bool() }) {
        return;
    }
    notify("Remote Control", crate::i18n::tr("收到新文字，点击查看", "New text received. Click to view."));
}

fn notify(title: &str, message: &str) {
    let icon = ICON.load(Ordering::SeqCst);
    if icon == 0 { return; }
    let mut nid = notify_data(HWND(icon as *mut _));
    nid.uFlags = NIF_INFO;
    nid.dwInfoFlags = NIIF_INFO;
    for (dst, s) in [(&mut nid.szInfoTitle[..], title), (&mut nid.szInfo[..], message)] {
        let max = dst.len().saturating_sub(1);
        let mut n = 0;
        for unit in s.encode_utf16().take(max) {
            dst[n] = unit;
            n += 1;
        }
        if n > 0 && (0xD800..=0xDBFF).contains(&dst[n - 1]) {
            dst[n - 1] = 0;
        }
    }
    if !unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) }.as_bool() {
        crate::log!("tray: notification unavailable");
    }
}

/// Asks the lobby already running to show its window; false if there is none
/// or it is currently shutting down.
pub fn open_running(key: &Path) -> bool {
    unsafe {
        let Some(h) = win::find_tray_window(win::profile_hash(key)) else { return false };
        // The running lobby may come to the front: this process was just started by the user.
        let _ = AllowSetForegroundWindow(u32::MAX);
        let mut res = 0usize;
        let ok = SendMessageTimeoutW(
            h,
            WM_OPEN,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            500,
            Some(&mut res),
        );
        ok.0 != 0 && res == 1
    }
}

fn notify_data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        ..Default::default()
    }
}

fn icon_data(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut nid = notify_data(hwnd);
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    unsafe {
        // Id 1: the exe's icon (build.rs), at the size the tray draws.
        // LR_SHARED reuses the shared icon handle without leaking GDI handles.
        if let Ok(m) = GetModuleHandleW(None)
            && let Ok(icon) = LoadImageW(
                Some(m.into()),
                PCWSTR(1 as _),
                IMAGE_ICON,
                GetSystemMetrics(SM_CXSMICON),
                GetSystemMetrics(SM_CYSMICON),
                LR_DEFAULTCOLOR | LR_SHARED,
            )
        {
            nid.hIcon = HICON(icon.0);
        }
    }
    let tip: Vec<u16> = "Remote Control".encode_utf16().collect();
    nid.szTip[..tip.len()].copy_from_slice(&tip);
    nid
}

fn menu(hwnd: HWND) {
    unsafe {
        let Ok(m) = CreatePopupMenu() else { return };
        let open_label = HSTRING::from(crate::i18n::tr("打开", "Open"));
        let quit_label = HSTRING::from(crate::i18n::tr("退出", "Quit"));
        let _ = AppendMenuW(m, MF_STRING, CMD_OPEN, &open_label);
        if BOSS.with(|boss| boss.get().is_some()) {
            let label = HSTRING::from(crate::i18n::tr("恢复隐藏窗口", "Restore hidden windows"));
            let _ = AppendMenuW(m, MF_STRING, CMD_RESTORE, &label);
        }
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(m, MF_STRING, CMD_QUIT, &quit_label);
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        // Without this the menu stays open when clicking elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(m, TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, p.x, p.y, Some(0), hwnd, None);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(m);
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => match (lp.0 & 0xffff) as u32 {
            WM_LBUTTONUP | NIN_BALLOONUSERCLICK => show(),
            WM_RBUTTONUP | WM_CONTEXTMENU => menu(hwnd),
            _ => {}
        },
        WM_OPEN => {
            if QUITTING.load(Ordering::SeqCst) {
                return LRESULT(0);
            }
            show();
            return LRESULT(1);
        }
        WM_BIND_BOSS => {
            let key = if wp.0 == 0 { None } else {
                let Ok(key) = Hotkey::from_vk(wp.0 as u8, (wp.0 >> 8) as u8) else { return LRESULT(0) };
                Some(key)
            };
            return match register_boss(hwnd, key) {
                Ok(()) => LRESULT(1),
                Err(e) => {
                    crate::log!("tray: register boss key: {e}");
                    LRESULT(0)
                }
            };
        }
        WM_HOTKEY if BINDING.with(|b| b.get().is_some_and(|(id, _)| id as usize == wp.0)) => toggle_boss(),
        m if m != 0 && m == win::wm_boss_toggle() => {
            if PROFILE.get().copied() == Some(lp.0 as usize) && BINDING.with(|b| b.get().is_some()) {
                toggle_boss();
            }
        }
        WM_COMMAND if wp.0 & 0xffff == CMD_OPEN => show(),
        WM_COMMAND if wp.0 & 0xffff == CMD_RESTORE => set_boss_hidden(false),
        WM_COMMAND if wp.0 & 0xffff == CMD_QUIT => {
            if !QUITTING.swap(true, Ordering::SeqCst) {
                set_boss_hidden(false);
                unsafe {
                    let _ = Shell_NotifyIconW(NIM_DELETE, &notify_data(hwnd));
                    ICON.store(0, Ordering::SeqCst);
                    if let Some(h) = window() {
                        let _ = ShowWindow(h, SW_HIDE);
                    }
                    let _ = register_boss(hwnd, None);
                    win::clear_window_profile(hwnd);
                    let _ = DestroyWindow(hwnd);
                    PostQuitMessage(0);
                }
                if HANDLERS.get().is_some() {
                    std::thread::spawn(|| {
                        if let Some(hs) = HANDLERS.get() {
                            (hs.quit)();
                        }
                    });
                }
            }
            return LRESULT(0);
        }
        // Explorer restarted: the icon is gone from the new taskbar.
        m if Some(&m) == TASKBAR_CREATED.get() => unsafe {
            let _ = Shell_NotifyIconW(NIM_ADD, &icon_data(hwnd));
        },
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

/// Puts the icon up, on a thread of its own. `shown`: the window was shown
/// from the icon (or by a second lobby); `quit`: 退出 in the menu.
pub fn spawn(key: &Path, shown: impl Fn() + Send + Sync + 'static, quit: impl Fn() + Send + Sync + 'static) {
    let _ = PROFILE.set(win::profile_hash(key));
    let boss_key = Hotkeys::load_for_key(key).get(Action::Boss);
    let _ = HANDLERS.set(Handlers { shown: Box::new(shown), quit: Box::new(quit) });
    std::thread::Builder::new()
        .name("tray".into())
        .spawn(move || unsafe {
            let _ = TASKBAR_CREATED.set(RegisterWindowMessageW(&HSTRING::from("TaskbarCreated")));
            let Ok(module) = GetModuleHandleW(None) else { return };
            let class = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: module.into(), lpszClassName: CLASS, ..Default::default() };
            RegisterClassW(&class);
            // A hidden top-level window: message-only windows miss TaskbarCreated.
            let Ok(hwnd) =
                CreateWindowExW(WINDOW_EX_STYLE(0), CLASS, w!("remote control tray"), WS_POPUP, 0, 0, 0, 0, None, None, Some(module.into()), None)
            else {
                return;
            };
            win::set_window_profile(hwnd, *PROFILE.get().unwrap());
            if let Err(e) = register_boss(hwnd, boss_key) {
                crate::log!("tray: register startup boss key: {e}");
            }
            let _ = Shell_NotifyIconW(NIM_ADD, &icon_data(hwnd));
            ICON.store(hwnd.0 as isize, Ordering::SeqCst);
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        })
        .expect("tray thread");
}
