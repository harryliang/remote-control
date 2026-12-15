//! macOS: the displays the host can stream, and which one the viewer picked.
//! Same model as `monitors.rs` on Windows: the capture loop opens the wanted
//! display (`open`), the control stream changes the wish (`select`), and the
//! list is checked once a second for displays coming and going.
//!
//! A display's `id` is stable across reconnects (vendor, model and serial
//! number, as the system remembers arrangements by them); `name` is the
//! CoreGraphics display id of this boot. Sizes are in pixels; positions are
//! the display's place on the desktop in points times its own scale.

#![allow(dead_code)]

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::{Result, bail};

use crate::{
    log,
    macsys::{self, CGDirectDisplayID, Rect},
    proto::{MonitorDesc, Msg},
    vdisplay::VirtualDisplayManager,
};

const CHECK_EVERY: Duration = Duration::from_secs(1);

#[derive(Default)]
pub struct Selection(Mutex<State>);

/// The Windows API for detached (pop-out) and private displays. The Mac has
/// neither: its privacy screen covers the physical displays, so nothing is
/// pinned, and a detached session is never admitted (see `privacy.rs`).
impl Selection {
    pub fn detached(id: String) -> Self {
        Self(Mutex::new(State { wanted_id: Some(id), ..Default::default() }))
    }

    /// No native touch on the Mac.
    pub fn touch_output_ready(&self, _rect: Rect, _windowed: bool) -> bool {
        false
    }

    pub fn is_detached(&self) -> bool {
        false
    }

    pub fn requires_exact_output(&self) -> bool {
        false
    }

    /// Only a Windows host pins a private display; here it is a plain choice.
    pub fn protect(&self, id: String, trigger_switch: bool) {
        set_wanted_id(self, Some(id), trigger_switch);
    }

    pub fn protect_sibling(&self, _id: &str, _primary: &str, _owner: &str, _physical_at_start: bool) {}

    pub(crate) fn update_private_witness(&self, _owner: &str, _old: &str, _new_id: &str) {}

    pub fn needs_output_bound_capture(&self) -> bool {
        false
    }

    pub(crate) fn switch_private_primary(
        &self,
        _index: u8,
        _authorize: impl FnOnce(&str, &MonitorDesc, &std::sync::Arc<std::sync::atomic::AtomicBool>) -> Result<bool>,
    ) -> Result<bool> {
        Err(DisplayUnavailable.into())
    }

    /// The privacy screen goes; the display the viewer looks at stays.
    pub fn restore_privacy(&self, restore: impl FnOnce() -> Result<()>) -> Result<()> {
        restore()
    }

    pub fn active_id(&self) -> Option<String> {
        let s = self.0.lock().unwrap();
        s.wanted_id.clone().or_else(|| s.list.get(s.current).map(|m| m.id.clone()))
    }
}

/// A pinned display went away (Windows pop-outs); never happens on the Mac.
#[derive(Debug)]
pub struct DisplayUnavailable;

impl std::fmt::Display for DisplayUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("pinned display unavailable")
    }
}

impl std::error::Error for DisplayUnavailable {}

/// The display a private session streams. The Mac privacy screen answers an
/// empty id ("any"): the display looked at, or the main one.
pub(crate) fn private_index(list: &[MonitorDesc], id: &str) -> Result<usize, DisplayUnavailable> {
    if id.is_empty() {
        return choose(list, None).map(|(i, _)| i).ok_or(DisplayUnavailable);
    }
    list.iter().position(|m| m.id == id).ok_or(DisplayUnavailable)
}

/// On Windows a private roster is virtual displays only; the Mac covers its
/// real ones, so every roster may be shown.
pub(crate) fn roster_allowed(_private: bool, _list: &[MonitorDesc]) -> bool {
    true
}

pub(crate) fn publish_after_privacy(msg: &Msg, private: &mut bool) -> bool {
    if let Msg::PrivacyScreenState { on, .. } = msg {
        *private = *on;
    }
    true
}

pub(crate) fn confirm_private_source(_vd: Option<&VirtualDisplayManager>, _id: &str, _name: &str) -> Result<(), DisplayUnavailable> {
    Ok(())
}

/// The displays now, without changing the selection's state.
pub(crate) fn observe_now(_sel: &Selection) -> Vec<MonitorDesc> {
    enumerate().into_iter().map(|(_, m)| m).collect()
}

#[derive(Default)]
struct State {
    wanted_id: Option<String>,
    list: Vec<MonitorDesc>,
    current: usize,
    switch: bool,
    checked: Option<Instant>,
}

pub const NO_DISPLAY: &str = "no display attached to the desktop";

/// Clamps odd refresh rates (59.94) to the usual ones.
pub(crate) fn normalize_refresh_hz(raw: u32) -> u16 {
    match raw {
        0 | 1 => 60,
        59 => 60,
        119 => 120,
        143 => 144,
        r => r.min(1000) as u16,
    }
}

fn stable_id(d: CGDirectDisplayID) -> String {
    unsafe {
        let (v, m, s) = (macsys::CGDisplayVendorNumber(d), macsys::CGDisplayModelNumber(d), macsys::CGDisplaySerialNumber(d));
        if macsys::CGDisplayIsBuiltin(d) != 0 {
            format!("mac-builtin-{v:x}-{m:x}")
        } else {
            format!("mac-{v:x}-{m:x}-{s:x}")
        }
    }
}

fn describe(d: CGDirectDisplayID) -> MonitorDesc {
    let b = macsys::display_bounds(d);
    let (pw, ph) = macsys::display_pixels(d);
    let scale = if b.width() > 0 { pw as f64 / b.width() as f64 } else { 1.0 };
    MonitorDesc {
        name: d.to_string(),
        id: stable_id(d),
        x: (b.left as f64 * scale).round() as i32,
        y: (b.top as f64 * scale).round() as i32,
        width: pw,
        height: ph,
        primary: unsafe { macsys::CGDisplayIsMain(d) } != 0,
        rotation: (unsafe { macsys::CGDisplayRotation(d) }.round() as i32).rem_euclid(360) as u16,
        hz: normalize_refresh_hz(macsys::display_hz(d)),
        is_virtual: false,
        kind: crate::proto::VDISP_KIND_NONE,
        slot: 0,
        // No remote scaling control on the Mac.
        dpi_percent: 0,
        dpi_min_percent: 0,
        dpi_max_percent: 0,
    }
}

/// The active displays, left to right (then top to bottom), as on Windows.
fn enumerate() -> Vec<(CGDirectDisplayID, MonitorDesc)> {
    let mut v: Vec<(CGDirectDisplayID, MonitorDesc)> = macsys::active_displays()
        .into_iter()
        .filter(|&d| unsafe { macsys::CGDisplayIsAsleep(d) } == 0 || macsys::active_displays().len() == 1)
        .map(|d| (d, describe(d)))
        .collect();
    v.sort_by_key(|(_, m)| (m.x, m.y));
    v
}

fn choose(list: &[MonitorDesc], wanted_id: Option<&str>) -> Option<(usize, bool)> {
    if let Some(w) = wanted_id
        && let Some(i) = list.iter().position(|m| m.id == w || m.name == w)
    {
        return Some((i, false));
    }
    let i = list.iter().position(|m| m.primary).unwrap_or(0);
    (!list.is_empty()).then_some((i, wanted_id.is_some()))
}

pub fn set_vdisplay_manager(_sel: &Selection, _mgr: Option<VirtualDisplayManager>) {}

pub fn set_wanted_id(sel: &Selection, id: Option<String>, trigger_switch: bool) {
    let mut s = sel.0.lock().unwrap();
    s.wanted_id = id;
    if trigger_switch {
        s.switch = true;
    }
}

pub fn probe(sel: &Selection) -> Vec<MonitorDesc> {
    let list: Vec<MonitorDesc> = enumerate().into_iter().map(|(_, m)| m).collect();
    let mut s = sel.0.lock().unwrap();
    s.list = list.clone();
    s.checked = Some(Instant::now());
    list
}

pub fn refresh_after_change(sel: &Selection) -> Msg {
    let list: Vec<MonitorDesc> = enumerate().into_iter().map(|(_, m)| m).collect();
    let mut s = sel.0.lock().unwrap();
    let prev_id = s.list.get(s.current).map(|m| m.id.clone());
    let list_changed = s.list != list;
    s.list = list.clone();
    s.checked = Some(Instant::now());
    if let Some((idx, gone)) = choose(&s.list, s.wanted_id.as_deref()) {
        if gone {
            s.wanted_id = None;
        }
        if list_changed || prev_id.as_deref() != Some(s.list[idx].id.as_str()) {
            s.switch = true;
        }
        s.current = idx;
    } else {
        s.wanted_id = None;
        s.current = 0;
        s.switch = true;
    }
    Msg::Monitors { list, current: s.current as u8 }
}

/// The display to stream now: its CoreGraphics id, its place on the desktop
/// in points (for input), and the list as it is now (the viewer is sent it).
pub fn open(sel: &Selection) -> Result<(CGDirectDisplayID, Rect, Msg)> {
    let found = enumerate();
    let mut s = sel.0.lock().unwrap();
    s.list = found.iter().map(|(_, m)| m.clone()).collect();
    s.checked = Some(Instant::now());
    s.switch = false;
    let Some((idx, gone)) = choose(&s.list, s.wanted_id.as_deref()) else {
        bail!("{NO_DISPLAY}");
    };
    if gone {
        log!("the display the viewer picked is gone: streaming the main display");
        s.wanted_id = None;
    }
    s.current = idx;
    let d = found[idx].0;
    let msg = Msg::Monitors { list: s.list.clone(), current: idx as u8 };
    Ok((d, macsys::display_bounds(d), msg))
}

pub fn message(sel: &Selection) -> Msg {
    let s = sel.0.lock().unwrap();
    Msg::Monitors { list: s.list.clone(), current: s.current as u8 }
}

pub fn snapshot(sel: &Selection) -> Vec<MonitorDesc> {
    sel.0.lock().unwrap().list.clone()
}

/// The streamed display's refresh rate in Hz.
pub fn refresh_hz(sel: &Selection) -> u32 {
    let s = sel.0.lock().unwrap();
    s.list.get(s.current).map_or(60, |m| m.hz.max(30) as u32)
}

pub fn select(sel: &Selection, index: u8) -> Result<bool> {
    let mut s = sel.0.lock().unwrap();
    let i = index as usize;
    if i >= s.list.len() {
        bail!("the viewer asked for display {}, but there are {}", i + 1, s.list.len());
    }
    let target = s.list[i].clone();
    let already = s.list.get(s.current).is_some_and(|m| m.id == target.id && m.name == target.name);
    s.wanted_id = Some(target.id);
    if already {
        return Ok(false);
    }
    s.switch = true;
    Ok(true)
}

pub fn switch_pending(sel: &Selection) -> bool {
    sel.0.lock().unwrap().switch
}

/// True when the capture should reopen: another display was picked, or the
/// displays changed (plugged, unplugged, resolution or arrangement).
pub fn should_reopen(sel: &Selection) -> bool {
    {
        let mut s = sel.0.lock().unwrap();
        if s.switch {
            return true;
        }
        if s.checked.is_some_and(|t| t.elapsed() < CHECK_EVERY) {
            return false;
        }
        s.checked = Some(Instant::now());
    }
    let found: Vec<MonitorDesc> = enumerate().into_iter().map(|(_, m)| m).collect();
    let s = sel.0.lock().unwrap();
    let changed = found != s.list;
    if changed {
        log!("displays changed ({} now)", found.len());
    }
    changed
}

pub fn cycle(current: usize, count: usize, step: i32) -> usize {
    if count == 0 {
        return 0;
    }
    (current as i64 + step as i64).rem_euclid(count as i64) as usize
}
