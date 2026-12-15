//! macOS privacy screen: while a controller asks for it, every physical
//! display shows a cover ("this Mac is being controlled") and the Mac's own
//! keyboard and mouse do nothing, while the controller still sees and uses
//! the real desktop.
//!
//! The cover is a process of its own (`remote-control privacy-cover`): AppKit
//! windows need a main thread with an event loop, which a headless host does
//! not have. Its windows sit above everything (menu bar, Dock, full-screen
//! apps), let clicks through to what is under them, and are left out of the
//! capture (`sck` skips the windows of `cover_pid()`). Its event tap drops
//! every input event but those the host injects (`inject` marks them with
//! `INJECTED_MARK`).
//!
//! The rules are those of the Windows privacy screen: turned off by the
//! controller, the cover goes at once; when the controller drops, the host
//! waits `RECONNECT_GRACE` for it to come back, then locks the screen first
//! and only then takes the cover away, so nobody at the Mac sees the
//! unlocked desktop. The cover does the same by itself when the host goes
//! away without a word (a crash: its stdin closes; a hang: no ping for 15 s).

#![allow(dead_code)]

use std::{
    ffi::c_void,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};

use crate::{
    i18n::tr,
    log,
    proto::{VdisplayHello, VdisplaySpec},
    vdisplay::{self, DisplayKind, VirtualDisplayInfo, VirtualDisplayManager},
};

/// Grace period after an unexpected disconnect before locking and taking the cover away.
pub const RECONNECT_GRACE: Duration = Duration::from_secs(12);
/// Shorter grace period when QUIC already waited `IDLE_TIMEOUT` (10 s) to detect silence.
pub const TIMEOUT_RECONNECT_GRACE: Duration = Duration::from_secs(4);

/// `kCGEventSourceUserData` of every event the host injects: the cover's
/// event tap lets these through and drops the rest.
pub const INJECTED_MARK: i64 = 0x5243_494E_4A; // "RCINJ"

/// How often the host tells the cover it is still there, and how long the
/// cover waits for that before it locks the screen and goes.
const PING_EVERY: Duration = Duration::from_secs(2);
const PING_TIMEOUT: Duration = Duration::from_secs(15);

static COVER_PID: AtomicU32 = AtomicU32::new(0);
static COVER_GEN: AtomicU64 = AtomicU64::new(0);

/// The cover process while it is up (0: none): the capture leaves its windows out.
pub fn cover_pid() -> u32 {
    COVER_PID.load(Ordering::SeqCst)
}

/// Changes whenever the cover comes or goes: the capture loop then starts
/// again with the right windows left out.
pub fn cover_gen() -> u64 {
    COVER_GEN.load(Ordering::SeqCst)
}

pub fn recovery_path(key_path: &Path) -> PathBuf {
    key_path.with_file_name("privacy.recover")
}

pub(crate) fn should_cancel_grace(owner_peer: &str, connected_peer: &str) -> bool {
    !owner_peer.is_empty() && owner_peer == connected_peer
}

#[derive(Clone, Copy)]
pub(crate) enum PrivacyRequest {
    Manual,
    Automatic,
}

pub(crate) fn confirmed_headless(_vd: Option<&VirtualDisplayManager>) -> Result<bool> {
    Ok(false)
}

/// A saved custom size without permission to auto-create a headless display
/// (the viewer's `VdisplayHello::auto_mode`; same value as on Windows).
pub(crate) const PRIVACY_CUSTOM_ONLY: u8 = 3;

/// The privacy screen needs no virtual display on the Mac.
pub(crate) fn preferred_spec(_hello: &VdisplayHello) -> Option<VdisplaySpec> {
    None
}

/// A Windows pop-out waiting for a display layout; never on the Mac.
#[derive(Debug)]
pub(crate) struct LayoutNotReady;
impl std::fmt::Display for LayoutNotReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(tr("隐私屏副窗尚未就绪", "Private displays are not ready"))
    }
}
impl std::error::Error for LayoutNotReady {}

/// A Windows private pop-out without its grant; never on the Mac.
#[derive(Debug)]
pub(crate) struct PrivatePopoutNeedsGrant;
impl std::fmt::Display for PrivatePopoutNeedsGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(tr("此副窗未获得隐私屏授权", "This window has no private display authorization"))
    }
}
impl std::error::Error for PrivatePopoutNeedsGrant {}

/// The close reason a Windows host gives when its display layout is not back
/// yet (viewers on a Mac show the text for it too).
pub(crate) const RESTORE_INCOMPLETE: &[u8] = b"privacy display restore incomplete";

pub(crate) fn restore_incomplete() -> &'static str {
    tr("屏幕布局尚未恢复，远程画面已停止；请重新连接以重试",
       "Display restore incomplete. Remote video stopped; reconnect to retry")
}

fn no_virtual_displays() -> anyhow::Error {
    anyhow!(tr("这台 Mac 暂不支持虚拟屏", "Virtual displays are not supported on this Mac yet"))
}

/// The helper either never started or was confirmed gone before it became ready.
#[derive(Debug)]
struct CoverNotStarted;
impl std::fmt::Display for CoverNotStarted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(tr("隐私屏没能打开", "The privacy screen did not start"))
    }
}

#[test]
fn only_a_confirmed_failed_cover_can_reopen_the_same_output_epoch() {
    let privacy = PrivacyController::default();
    let output = crate::video_tx::OutputFence::default();
    let epoch = cover_gen();
    let failure = anyhow!("startup timeout").context(CoverNotStarted);
    assert!(output.block());
    privacy.resume_failed_cover(&anyhow!("unknown child state"), epoch, &output);
    privacy.resume_failed_cover(&failure, epoch.wrapping_add(1), &output);
    assert_eq!(output.generation(), 1);
    privacy.resume_failed_cover(&failure, epoch, &output);
    assert!(output.permits(2));
}

struct Active {
    owner_peer_id: String,
    child: Child,
    stdin: Arc<Mutex<ChildStdin>>,
    /// Stops the pinger.
    done: Arc<AtomicBool>,
}

struct Inner {
    op_lock: Mutex<()>,
    state: Mutex<Option<Active>>,
    /// The controller whose "lock on disconnect" waits out its grace period.
    pending_lock_peer: Mutex<Option<String>>,
    /// Bumped to cancel a running grace timer.
    grace_gen: AtomicU64,
}

#[derive(Clone)]
pub struct PrivacyController {
    inner: Arc<Inner>,
}

impl Default for PrivacyController {
    fn default() -> Self {
        PrivacyController {
            inner: Arc::new(Inner {
                op_lock: Mutex::new(()),
                state: Mutex::new(None),
                pending_lock_peer: Mutex::new(None),
                grace_gen: AtomicU64::new(0),
            }),
        }
    }
}

impl PrivacyController {
    pub fn new(_key_path: PathBuf, _service: bool, _vdisplay: Option<VirtualDisplayManager>) -> Self {
        PrivacyController::default()
    }

    pub fn is_active(&self) -> bool {
        self.inner.state.lock().unwrap().is_some()
    }

    /// Nothing is left half restored on the Mac (see `recover_if_needed`).
    pub(crate) fn is_recovering(&self) -> bool {
        false
    }

    /// A controller's desktop session starts: true when the privacy screen is
    /// already on for it (it came back within the grace period).
    pub(crate) fn prepare_primary(&self, peer: &str, _trusted: bool) -> Result<bool> {
        let _op = self.inner.op_lock.lock().unwrap();
        if self.inner.state.lock().unwrap().as_ref().is_some_and(|a| a.owner_peer_id != peer) {
            bail!("{}", tr("另一台设备正在使用隐私屏", "Privacy screen belongs to a different controller"));
        }
        Ok(self.on_peer_connected(peer))
    }

    /// No remote scaling on the Mac (the host offers no range).
    pub(crate) fn set_display_dpi(&self, _m: &crate::proto::MonitorDesc, _percent: u16, _peer: &str, _session_id: usize) -> Result<()> {
        bail!("{}", tr("这台 Mac 不支持远程调整缩放", "This Mac does not support remote display scaling"))
    }

    pub(crate) fn restore_dpi_if_idle(&self) {}

    pub fn popout_grant(&self, _peer: &str, _conn: &iroh::endpoint::Connection) -> Option<crate::proto::Msg> {
        None
    }

    pub fn end_popout_parent(&self, _sid: usize) {}

    pub fn admit_detached(&self, _peer: &str, _id: &str, _grant: Option<&str>, _register: impl FnOnce(Option<(&str, bool)>)) -> Result<()> {
        Err(crate::monitors::DisplayUnavailable.into())
    }

    /// Virtual displays a disconnect must keep: none on the Mac.
    pub(crate) fn restore_targets(&self, _vd: &VirtualDisplayManager) -> Vec<String> {
        Vec::new()
    }

    pub(crate) fn move_primary(
        &self,
        _peer: &str,
        _sid: usize,
        _old: &str,
        _target: &crate::proto::MonitorDesc,
        _bound: &Arc<AtomicBool>,
        _for_close: bool,
    ) -> Result<bool> {
        Err(crate::monitors::DisplayUnavailable.into())
    }

    pub(crate) fn recover_local_layout(&self) -> Result<()> {
        Err(no_virtual_displays())
    }

    pub(crate) fn accept_current_layout_local(&self) -> Result<()> {
        Err(no_virtual_displays())
    }

    pub(crate) fn create_local_display(
        &self,
        _vd: &VirtualDisplayManager,
        _w: u16,
        _h: u16,
        _hz: u16,
    ) -> Result<VirtualDisplayInfo> {
        Err(no_virtual_displays())
    }

    pub(crate) fn close_local_display(
        &self,
        _vd: &VirtualDisplayManager,
        _id: &str,
    ) -> Result<VirtualDisplayInfo> {
        Err(no_virtual_displays())
    }

    pub(crate) fn restore_remembered_displays(
        &self,
        _vd: &VirtualDisplayManager,
        _peer: &str,
        _name: &str,
        _req: &[VdisplaySpec],
        _cancelled: impl Fn() -> bool,
    ) -> vdisplay::RestoreOutcome {
        vdisplay::RestoreOutcome { snapshot: Vec::new(), error: None }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_display(
        &self,
        _vd: &VirtualDisplayManager,
        _peer_id: &str,
        _peer_name: &str,
        _kind: DisplayKind,
        _width: u16,
        _height: u16,
        _hz: u16,
        _dpi_percent: u16,
    ) -> Result<VirtualDisplayInfo> {
        Err(no_virtual_displays())
    }

    pub fn close_display_if_present(&self, _vd: &VirtualDisplayManager, _id: &str, _before: impl FnOnce()) -> Result<Option<VirtualDisplayInfo>> {
        Ok(None)
    }

    pub fn close_display_by_slot(&self, _vd: &VirtualDisplayManager, _slot: u8) -> Result<VirtualDisplayInfo> {
        Err(no_virtual_displays())
    }

    /// Nothing to put back after a crash: the cover is a process, and it
    /// locks the screen and goes when the host does.
    pub fn recover_if_needed(&self) {}

    /// Turns the privacy screen on for `peer_id`. The answer is the display
    /// the controller should look at: always `Some("")` here, whichever it
    /// looks at now (Windows answers its private virtual display, or `None`
    /// when it did not turn on). There are no pop-out windows to close first.
    pub fn enable(
        &self,
        peer_id: &str,
        peer_name: &str,
        _preferred: Option<VdisplaySpec>,
        _request: PrivacyRequest,
        _close_detached: impl FnOnce(),
    ) -> Result<Option<String>> {
        self.cover(peer_id, peer_name).map(Some)
    }

    pub(crate) fn resume_failed_cover(&self, err: &anyhow::Error, epoch: u64, output: &crate::video_tx::OutputFence) {
        if err.is::<CoverNotStarted>() && let Ok(_op) = self.inner.op_lock.try_lock()
            && cover_gen() == epoch && !self.is_active()
        {
            output.resume();
        }
    }

    fn cover(&self, peer_id: &str, peer_name: &str) -> Result<String> {
        let _op = self.inner.op_lock.lock().unwrap();
        if let Some(active) = self.inner.state.lock().unwrap().as_ref() {
            if active.owner_peer_id == peer_id {
                self.inner.grace_gen.fetch_add(1, Ordering::SeqCst);
                return Ok(String::new());
            }
            bail!("{}", tr("另一台设备正在使用隐私屏", "Privacy screen is already active for another controller"));
        }
        let exe = std::env::current_exe().context("this program's path").context(CoverNotStarted)?;
        let mut child = Command::new(exe)
            .args(["privacy-cover", "--name", peer_name])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .context("starting the privacy cover").context(CoverNotStarted)?;
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("no cover stdout"))?;
        let stdin = Arc::new(Mutex::new(child.stdin.take().ok_or_else(|| anyhow!("no cover stdin"))?));
        // The cover says "ready" once its windows are up.
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let _ = thread::Builder::new().name("privacy-cover-out".into()).spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let ready = match rx.recv_timeout(Duration::from_secs(8)) {
            Ok(l) if l.starts_with("ready") => l,
            other => {
                if child.try_wait()?.is_none() {
                    child.kill().context("stop unready privacy cover")?;
                    child.wait().context("confirm privacy cover stopped")?;
                }
                return Err(anyhow!("{other:?}").context(CoverNotStarted));
            }
        };
        COVER_PID.store(child.id(), Ordering::SeqCst);
        COVER_GEN.fetch_add(1, Ordering::SeqCst);
        let done = Arc::new(AtomicBool::new(false));
        {
            let (stdin, done) = (stdin.clone(), done.clone());
            let _ = thread::Builder::new().name("privacy-ping".into()).spawn(move || {
                while !done.load(Ordering::SeqCst) {
                    if writeln!(stdin.lock().unwrap(), "ping").is_err() {
                        break;
                    }
                    thread::sleep(PING_EVERY);
                }
            });
        }
        log!("privacy: cover up for {peer_name} ({peer_id}); {ready}");
        *self.inner.state.lock().unwrap() = Some(Active { owner_peer_id: peer_id.to_string(), child, stdin, done });
        Ok(String::new())
    }

    /// Only the current owner's request or revocation may lower its cover.
    pub fn disable_from_peer(&self, peer: &str, lock_first: bool) -> Result<()> {
        let _op = self.inner.op_lock.lock().unwrap();
        if lock_first && !self.is_active() { return Ok(()); }
        if self.inner.state.lock().unwrap().as_ref().is_some_and(|a| a.owner_peer_id != peer) {
            bail!("仅原主控可关闭隐私屏 / Only the owning controller may disable privacy screen");
        }
        self.disable_locked(lock_first)
    }

    /// Turns the privacy screen off. `lock_first`: the controller left or
    /// the host stops, so the screen is locked before the cover goes (the
    /// cover waits for the lock screen); else the cover goes at once.
    pub fn disable(&self, lock_first: bool) -> Result<()> {
        let _op = self.inner.op_lock.lock().unwrap();
        self.disable_locked(lock_first)
    }

    fn disable_locked(&self, lock_first: bool) -> Result<()> {
        self.inner.grace_gen.fetch_add(1, Ordering::SeqCst);
        let Some(mut active) = self.inner.state.lock().unwrap().take() else { return Ok(()) };
        active.done.store(true, Ordering::SeqCst);
        let word = if lock_first { "lock" } else { "off" };
        let _ = writeln!(active.stdin.lock().unwrap(), "{word}");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match active.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
                _ => {
                    if lock_first {
                        lock_screen();
                    }
                    let _ = active.child.kill();
                    let _ = active.child.wait();
                    break;
                }
            }
        }
        COVER_PID.store(0, Ordering::SeqCst);
        COVER_GEN.fetch_add(1, Ordering::SeqCst);
        log!("privacy: cover down{}", if lock_first { " (screen locked first)" } else { "" });
        Ok(())
    }

    /// The display a reconnecting owner looks at: `Some("")` (any) while the
    /// cover is up, as every display is covered.
    pub fn protected_display(&self) -> Option<String> {
        self.is_active().then(String::new)
    }

    pub fn lock_error(&self) -> String {
        String::new()
    }

    /// `peer_id` connected: a grace timer it left running stops. True when
    /// the privacy screen is on for it.
    pub fn on_peer_connected(&self, peer_id: &str) -> bool {
        {
            let mut pending = self.inner.pending_lock_peer.lock().unwrap();
            if pending.as_deref().is_some_and(|p| should_cancel_grace(p, peer_id)) {
                *pending = None;
                self.inner.grace_gen.fetch_add(1, Ordering::SeqCst);
                log!("privacy: the controller came back in time; no lock");
            }
        }
        let active_for_peer =
            self.inner.state.lock().unwrap().as_ref().is_some_and(|a| should_cancel_grace(&a.owner_peer_id, peer_id));
        if active_for_peer {
            self.inner.grace_gen.fetch_add(1, Ordering::SeqCst);
            log!("privacy: the controller came back in time; the cover stays");
        }
        active_for_peer
    }

    /// Locks the Mac after the controller left with "lock on disconnect" (no
    /// privacy screen), unless it comes back within `grace`.
    pub fn lock_on_disconnect(&self, peer_id: &str, grace: Duration) {
        if self.is_active() {
            return;
        }
        *self.inner.pending_lock_peer.lock().unwrap() = Some(peer_id.to_string());
        let epoch = self.inner.grace_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let ctrl = self.clone();
        log!("privacy: lock on disconnect in {} s unless the controller comes back", grace.as_secs());
        let _ = thread::Builder::new().name("disconnect-lock".into()).spawn(move || {
            if !ctrl.wait_grace(epoch, grace) {
                return;
            }
            *ctrl.inner.pending_lock_peer.lock().unwrap() = None;
            log!("privacy: locking the screen (the controller left)");
            lock_screen();
        });
    }

    /// `peer_id` has no session left: with the privacy screen on for it, the
    /// screen locks and the cover goes, at once (`grace` zero: closed on
    /// purpose) or unless it comes back within `grace`.
    pub fn on_peer_disconnected(&self, peer_id: &str, grace: Duration) {
        let matches = self.inner.state.lock().unwrap().as_ref().is_some_and(|a| a.owner_peer_id == peer_id);
        if !matches {
            return;
        }
        let epoch = self.inner.grace_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let ctrl = self.clone();
        log!("privacy: the controller left; lock and cover down in {} s unless it comes back", grace.as_secs());
        let _ = thread::Builder::new().name("privacy-grace".into()).spawn(move || {
            if ctrl.wait_grace(epoch, grace) {
                let _ = ctrl.disable(true);
            }
        });
    }

    /// Waits `grace` unless another grace timer (or a reconnect) takes over:
    /// true when it ran out and this one still counts.
    fn wait_grace(&self, epoch: u64, grace: Duration) -> bool {
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            if self.inner.grace_gen.load(Ordering::SeqCst) != epoch {
                return false;
            }
            thread::sleep(Duration::from_millis(200));
        }
        self.inner.grace_gen.load(Ordering::SeqCst) == epoch
    }

    /// The host ended the session (or turned the controller away).
    pub fn on_host_disconnect(&self) {
        if self.is_active() {
            let _ = self.disable(true);
        }
    }

    /// The node stops. On logout, restart or shutdown nothing is locked.
    pub fn shutdown(&self, os_shutdown: bool) {
        if self.is_active() {
            let _ = self.disable(!os_shutdown);
        }
    }
}

/// Locks the screen (as ⌃⌘Q does): `SACLockScreenImmediate` from the
/// system's private login framework, looked up at run time; else the display
/// sleeps (which locks when a password is required after sleep).
pub fn lock_screen() {
    const LOGIN: &std::ffi::CStr = c"/System/Library/PrivateFrameworks/login.framework/Versions/Current/login";
    unsafe {
        let lib = libc::dlopen(LOGIN.as_ptr(), libc::RTLD_LAZY);
        if !lib.is_null() {
            let f = libc::dlsym(lib, c"SACLockScreenImmediate".as_ptr());
            if !f.is_null() {
                let lock: extern "C" fn() -> i32 = std::mem::transmute(f);
                lock();
                return;
            }
        }
    }
    let _ = std::process::Command::new("/usr/bin/pmset").arg("displaysleepnow").status();
}

/// Locks the screen and waits (up to `wait`) until the lock screen is up.
fn lock_and_wait(wait: Duration) -> bool {
    lock_screen();
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        if crate::desktop::screen_locked() {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    crate::desktop::screen_locked()
}

// ---- the cover process

type CGEventRef = *mut c_void;
type CFMachPortRef = *mut c_void;
type CFRunLoopSourceRef = *mut c_void;
type CGEventTapCallBack = extern "C" fn(*mut c_void, u32, CGEventRef, *mut c_void) -> CGEventRef;

const K_CG_HID_EVENT_TAP: u32 = 0;
const K_CG_SESSION_EVENT_TAP: u32 = 1;
const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
const K_CG_EVENT_TAP_OPTION_DEFAULT: u32 = 0;
const K_CG_EVENT_SOURCE_USER_DATA: u32 = 42;
const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: CGEventTapCallBack,
        user_info: *mut c_void,
    ) -> CFMachPortRef;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
    fn CGShieldingWindowLevel() -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFMachPortCreateRunLoopSource(alloc: *const c_void, port: CFMachPortRef, order: isize) -> CFRunLoopSourceRef;
    fn CFRunLoopGetMain() -> *mut c_void;
    fn CFRunLoopAddSource(rl: *mut c_void, source: CFRunLoopSourceRef, mode: *const c_void);
    static kCFRunLoopCommonModes: *const c_void;
}

/// The event tap, so the callback can turn it back on.
static TAP: AtomicU64 = AtomicU64::new(0);

extern "C" fn tap_cb(_proxy: *mut c_void, ty: u32, ev: CGEventRef, _info: *mut c_void) -> CGEventRef {
    if ty == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT || ty == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT {
        let tap = TAP.load(Ordering::SeqCst) as CFMachPortRef;
        if !tap.is_null() {
            unsafe { CGEventTapEnable(tap, true) };
        }
        return ev;
    }
    if ev.is_null() || unsafe { CGEventGetIntegerValueField(ev, K_CG_EVENT_SOURCE_USER_DATA) } == INJECTED_MARK {
        return ev;
    }
    std::ptr::null_mut()
}

/// Drops the Mac's own keyboard and mouse (all but the injected events):
/// at the HID level where allowed (the pointer stays put), else at the
/// session level. Needs Accessibility.
fn block_local_input() -> Result<&'static str> {
    for (tap, name) in [(K_CG_HID_EVENT_TAP, "HID"), (K_CG_SESSION_EVENT_TAP, "session")] {
        let port = unsafe {
            CGEventTapCreate(tap, K_CG_HEAD_INSERT_EVENT_TAP, K_CG_EVENT_TAP_OPTION_DEFAULT, !0u64, tap_cb, std::ptr::null_mut())
        };
        if port.is_null() {
            continue;
        }
        unsafe {
            let src = CFMachPortCreateRunLoopSource(std::ptr::null(), port, 0);
            CFRunLoopAddSource(CFRunLoopGetMain(), src, kCFRunLoopCommonModes);
            CGEventTapEnable(port, true);
        }
        TAP.store(port as u64, Ordering::SeqCst);
        return Ok(name);
    }
    bail!("no event tap (Accessibility permission missing?)")
}

/// What the host told the cover (stdin), as the main loop reads it.
static LAST_PING: Mutex<Option<Instant>> = Mutex::new(None);
/// 1: take the cover away; 2: lock first, then take it away.
static EXIT: AtomicU32 = AtomicU32::new(0);

/// `remote-control privacy-cover --name <controller>`: the cover itself,
/// until the host says "off" or "lock" (or goes away).
pub fn run_cover(name: &str) -> Result<()> {
    use objc2::{MainThreadMarker, rc::autoreleasepool};
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSEventMask};
    use objc2_foundation::{NSDate, NSDefaultRunLoopMode};

    let mtm = MainThreadMarker::new().ok_or_else(|| anyhow!("the cover must run on the main thread"))?;
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    app.finishLaunching();

    *LAST_PING.lock().unwrap() = Some(Instant::now());
    thread::Builder::new().name("cover-stdin".into()).spawn(|| {
        for line in std::io::stdin().lock().lines() {
            match line.as_deref().map(str::trim) {
                Ok("ping") => *LAST_PING.lock().unwrap() = Some(Instant::now()),
                Ok("off") => return EXIT.store(1, Ordering::SeqCst),
                Ok("lock") => return EXIT.store(2, Ordering::SeqCst),
                Ok(_) => {}
                Err(_) => break,
            }
        }
        // The host is gone without a word.
        EXIT.store(2, Ordering::SeqCst);
    })?;

    let mut windows = cover_windows(mtm, name);
    let input = match block_local_input() {
        Ok(level) => format!("local input blocked ({level} tap)"),
        Err(e) => {
            log!("privacy cover: {e:#}");
            "local input NOT blocked".to_string()
        }
    };
    println!("ready: {} display(s), {input}", windows.len());
    let _ = std::io::stdout().flush();

    let mut screens = screen_frames(mtm);
    let mut checked = Instant::now();
    loop {
        autoreleasepool(|_| {
            let until = NSDate::dateWithTimeIntervalSinceNow(0.2);
            let mode = unsafe { NSDefaultRunLoopMode };
            if let Some(ev) = app.nextEventMatchingMask_untilDate_inMode_dequeue(NSEventMask::Any, Some(&until), mode, true) {
                app.sendEvent(&ev);
            }
        });
        let pinged = LAST_PING.lock().unwrap().is_some_and(|t| t.elapsed() < PING_TIMEOUT);
        if !pinged {
            log!("privacy cover: no word from the host for {} s", PING_TIMEOUT.as_secs());
            EXIT.store(2, Ordering::SeqCst);
        }
        match EXIT.load(Ordering::SeqCst) {
            1 => return Ok(()),
            2 => {
                // The windows stay up until the lock screen is.
                let locked = lock_and_wait(Duration::from_secs(5));
                log!("privacy cover: screen {}", if locked { "locked" } else { "NOT confirmed locked" });
                return Ok(());
            }
            _ => {}
        }
        // Displays come and go: cover what there is now.
        if checked.elapsed() >= Duration::from_secs(1) {
            checked = Instant::now();
            let now = screen_frames(mtm);
            if now != screens {
                screens = now;
                for w in &windows {
                    w.orderOut(None);
                }
                windows = cover_windows(mtm, name);
            }
        }
    }
}

fn screen_frames(mtm: objc2::MainThreadMarker) -> Vec<(i64, i64, i64, i64)> {
    objc2_app_kit::NSScreen::screens(mtm)
        .iter()
        .map(|s| {
            let f = s.frame();
            (f.origin.x as i64, f.origin.y as i64, f.size.width as i64, f.size.height as i64)
        })
        .collect()
}

/// One cover window per screen: above everything, on every Space, clicks
/// pass through, never key or main (the controller's typing goes to the app
/// under it).
fn cover_windows(mtm: objc2::MainThreadMarker, name: &str) -> Vec<objc2::rc::Retained<objc2_app_kit::NSWindow>> {
    use objc2::{MainThreadOnly, rc::Retained};
    use objc2_app_kit::{
        NSBackingStoreType, NSColor, NSFont, NSScreen, NSTextAlignment, NSTextField, NSWindow, NSWindowCollectionBehavior,
        NSWindowSharingType, NSWindowStyleMask,
    };
    use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};

    let title = tr("这台 Mac 正在被远程控制", "This Mac is being controlled remotely");
    let sub = if crate::i18n::is_en() {
        format!("Privacy screen is on for \"{name}\". The keyboard and mouse here are paused.")
    } else {
        format!("「{name}」开启了隐私屏，本机键盘鼠标暂时不可用")
    };
    let mut out = Vec::new();
    for screen in NSScreen::screens(mtm).iter() {
        let frame = screen.frame();
        let win: Retained<NSWindow> = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                frame,
                NSWindowStyleMask::Borderless,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        unsafe { win.setReleasedWhenClosed(false) };
        win.setLevel(unsafe { CGShieldingWindowLevel() } as isize);
        win.setBackgroundColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(0.06, 0.07, 0.09, 1.0)));
        win.setOpaque(true);
        win.setHasShadow(false);
        win.setIgnoresMouseEvents(true);
        win.setSharingType(NSWindowSharingType::None);
        win.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
        win.setFrame_display(frame, false);
        if let Some(view) = win.contentView() {
            let (w, h) = (frame.size.width, frame.size.height);
            let label = |text: &str, font: Retained<NSFont>, alpha: f64, y: f64, height: f64| {
                let l = NSTextField::labelWithString(&NSString::from_str(text), mtm);
                l.setFont(Some(&font));
                l.setTextColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, alpha)));
                l.setAlignment(NSTextAlignment::Center);
                l.setFrame(NSRect::new(NSPoint::new(0.0, y), NSSize::new(w, height)));
                view.addSubview(&l);
            };
            label(title, NSFont::boldSystemFontOfSize(34.0), 0.92, h / 2.0 + 4.0, 46.0);
            label(&sub, NSFont::systemFontOfSize(17.0), 0.6, h / 2.0 - 34.0, 26.0);
        }
        win.orderFrontRegardless();
        out.push(win);
    }
    out
}
