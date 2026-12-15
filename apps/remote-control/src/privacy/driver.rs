use std::{
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow, bail};
use windows::Win32::{
    Devices::Display::{
        DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL, DISPLAYCONFIG_PATH_INFO, QDC_ALL_PATHS,
        SDC_ALLOW_CHANGES, SDC_APPLY, SDC_USE_SUPPLIED_DISPLAY_CONFIG,
    },
    Foundation::{ERROR_SUCCESS, LPARAM, LRESULT, POINTL, WPARAM},
    Graphics::Gdi::{DEVMODEW, DISPLAYCONFIG_PATH_ACTIVE, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW},
    System::{
        LibraryLoader::GetModuleHandleW,
        Shutdown::LockWorkStation,
        Threading::GetCurrentThreadId,
    },
    UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetMessageW, HHOOK, KBDLLHOOKSTRUCT, LLKHF_INJECTED,
        LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT, PostThreadMessageW, SetWindowsHookExW,
        TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_QUIT,
    },
};
use windows::core::HSTRING;

use crate::{
    ccd::{self, query_active_config, same_luid, set_display_config, source_device_name, source_rect},
    i18n::tr,
    log,
    vdisplay::{self, VirtualDisplayInfo, VirtualDisplayManager},
};

use super::LayoutNotReady;

pub(crate) fn confirmed_headless(vd: Option<&VirtualDisplayManager>) -> Result<bool> {
    crate::desktop::follow()?;
    let (paths, _) = query_active_config()?;
    let managed = vd.map(VirtualDisplayManager::list).unwrap_or_default();
    let (all, _) = ccd::query_display_config_raw(QDC_ALL_PATHS)?;
    Ok(super::recovery::confirmed_headless_now(&paths, &all, &managed))
}

/// An unrecognized target blocks auto-creation, but cannot justify deleting a working output.
pub(crate) fn physical_output_ready(paths: &[DISPLAYCONFIG_PATH_INFO], modes: &[DISPLAYCONFIG_MODE_INFO],
    managed: &[VirtualDisplayInfo]) -> bool {
    use windows::Win32::Devices::Display::{
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_OTHER,
    };
    paths.iter().any(|p| !is_headless_placeholder_path(p) && !path_is_virtual(p, managed)
        && !matches!(p.targetInfo.outputTechnology, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_OTHER
            | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL)
        && source_rect(p, modes).is_some_and(|(_, _, w, h)| w != 0 && h != 0)
        && super::target_signal(p, modes).is_some())
}

/// Clamps a physical primary display's `(width, height, hz)` into SudoVDA's
/// accepted bounds (even dimensions, long side 1280..=3840, short side 720..=2160,
/// hz 60..=240).
pub(crate) fn choose_virtual_spec(w: u32, h: u32, hz: u32) -> (u16, u16, u16) {
    if w == 0 || h == 0 {
        return (vdisplay::DEFAULT_WIDTH, vdisplay::DEFAULT_HEIGHT, vdisplay::DEFAULT_HZ);
    }
    let portrait = h > w;
    let long = w.max(h).clamp(1280, 3840) & !1;
    let short = h.min(w).clamp(720, 2160) & !1;
    let (cw, ch) = if portrait { (short as u16, long as u16) } else { (long as u16, short as u16) };
    let chz = (hz.clamp(60, 240)) as u16;
    vdisplay::validate_spec(cw, ch, chz).unwrap_or((vdisplay::DEFAULT_WIDTH, vdisplay::DEFAULT_HEIGHT, vdisplay::DEFAULT_HZ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ActiveTargetKey {
    pub luid_low: u32,
    pub luid_high: i32,
    pub target_id: u32,
}

pub(super) fn collect_active_targets(paths: &[DISPLAYCONFIG_PATH_INFO]) -> Vec<ActiveTargetKey> {
    paths
        .iter()
        .map(|p| ActiveTargetKey {
            luid_low: p.targetInfo.adapterId.LowPart,
            luid_high: p.targetInfo.adapterId.HighPart,
            target_id: p.targetInfo.id,
        })
        .collect()
}

pub(super) fn target_is_active(v: &VirtualDisplayInfo, active_targets: &[ActiveTargetKey]) -> bool {
    active_targets.iter().any(|t| {
        t.luid_low == v.adapter_luid.LowPart
            && t.luid_high == v.adapter_luid.HighPart
            && t.target_id == v.target_id
    })
}

/// Pure selection helper: picks the first virtual display whose `(adapter_luid, target_id)`
/// is genuinely present in Windows' active CCD paths. Never falls back to GDI device names
/// (which Windows can recycle across physical monitors).
pub(crate) fn select_active_virtual_display<'a>(
    vdisps: &'a [VirtualDisplayInfo],
    active_targets: &[ActiveTargetKey],
    eligible: impl Fn(&VirtualDisplayInfo) -> bool,
) -> Option<&'a VirtualDisplayInfo> {
    vdisps.iter().find(|v| target_is_active(v, active_targets) && eligible(v))
}

/// Picks an active owned/local virtual display for privacy mode: prefers one
/// matching `matches_preferred`, and falls back to the first active owned/local
/// virtual display so pre-existing virtual screens are reused instead of spawning
/// an extra temporary display (never hijacking another peer's Remote display).
pub(crate) fn pick_privacy_virtual_display<'a>(
    vdisps: &'a [VirtualDisplayInfo],
    active_targets: &[ActiveTargetKey],
    peer_id: &str,
    matches_preferred: impl Fn(&VirtualDisplayInfo) -> bool,
) -> Option<&'a VirtualDisplayInfo> {
    let is_owned = |v: &VirtualDisplayInfo| {
        !matches!(&v.source, vdisplay::DisplaySource::Remote { peer_id: owner, .. } if owner != peer_id)
    };
    select_active_virtual_display(vdisps, active_targets, |v| is_owned(v) && matches_preferred(v))
        .or_else(|| select_active_virtual_display(vdisps, active_targets, is_owned))
}

pub(super) fn path_is_virtual(path: &DISPLAYCONFIG_PATH_INFO, vdisps: &[VirtualDisplayInfo]) -> bool {
    vdisps
        .iter()
        .any(|v| same_luid(v.adapter_luid, path.targetInfo.adapterId) && v.target_id == path.targetInfo.id)
}

pub(super) fn virtual_output(path: &DISPLAYCONFIG_PATH_INFO, managed: &[VirtualDisplayInfo]) -> bool {
    path.targetInfo.outputTechnology == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL
        || path_is_virtual(path, managed)
}

/// Identify an unclaimed output by its adapter devnode, not its monitor name
/// or the generic INDIRECT_VIRTUAL connection technology.
pub(super) fn is_sudovda_adapter(luid: windows::Win32::Foundation::LUID) -> Result<bool> {
    use windows::{
        Win32::{
            Devices::{
                DeviceAndDriverInstallation::{
                    SP_DEVICE_INTERFACE_DATA, SP_DEVINFO_DATA, SPDRP_HARDWAREID,
                    SetupDiCreateDeviceInfoList, SetupDiDestroyDeviceInfoList,
                    SetupDiGetDeviceInterfaceDetailW, SetupDiGetDeviceRegistryPropertyW,
                    SetupDiOpenDeviceInterfaceW,
                },
                Display::{
                    DISPLAYCONFIG_ADAPTER_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
                    DISPLAYCONFIG_DEVICE_INFO_HEADER, DisplayConfigGetDeviceInfo,
                },
            },
            Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS},
        },
        core::PCWSTR,
    };

    let mut adapter = DISPLAYCONFIG_ADAPTER_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
            size: size_of::<DISPLAYCONFIG_ADAPTER_NAME>() as u32,
            adapterId: luid,
            id: 0,
        },
        ..Default::default()
    };
    let status = unsafe { DisplayConfigGetDeviceInfo(&mut adapter.header) };
    if status != ERROR_SUCCESS.0 as i32 { bail!("Could not identify indirect display adapter: {status}"); }
    if !adapter.adapterDevicePath.contains(&0) || adapter.adapterDevicePath[0] == 0 {
        bail!("Indirect display adapter returned an invalid device path");
    }
    let set = unsafe { SetupDiCreateDeviceInfoList(None, None)? };
    let result = (|| -> Result<bool> {
        let mut interface = SP_DEVICE_INTERFACE_DATA {
            cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
            ..Default::default()
        };
        let mut device = SP_DEVINFO_DATA {
            cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        let mut bytes = 0;
        unsafe {
            SetupDiOpenDeviceInterfaceW(set, PCWSTR(adapter.adapterDevicePath.as_ptr()), 0, Some(&mut interface))?;
            // SetupAPI fills DeviceInfoData even when no interface-detail buffer is requested.
            if let Err(e) = SetupDiGetDeviceInterfaceDetailW(set, &interface, None, 0, None, Some(&mut device))
                && e.code() != ERROR_INSUFFICIENT_BUFFER.to_hresult() { return Err(e.into()); }
            if let Err(e) = SetupDiGetDeviceRegistryPropertyW(set, &device, SPDRP_HARDWAREID, None, None, Some(&mut bytes))
                && e.code() != ERROR_INSUFFICIENT_BUFFER.to_hresult() { return Err(e.into()); }
        }
        let mut hwids = vec![0; bytes as usize];
        unsafe { SetupDiGetDeviceRegistryPropertyW(set, &device, SPDRP_HARDWAREID, None, Some(&mut hwids), None)?; }
        Ok(sudovda_hwids(&hwids))
    })();
    let cleanup = unsafe { SetupDiDestroyDeviceInfoList(set) };
    let found = result?;
    cleanup?;
    Ok(found)
}

pub(super) fn sudovda_hwids(bytes: &[u8]) -> bool {
    let words: Vec<_> = bytes.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
    words.split(|&c| c == 0).any(|id| {
        let id = String::from_utf16_lossy(id);
        id.eq_ignore_ascii_case(crate::vdisplay_driver::SUDOVDA_HWID)
            || id.eq_ignore_ascii_case("SudoVDA")
    })
}

pub(crate) fn only_managed_virtual_outputs(paths: &[DISPLAYCONFIG_PATH_INFO], managed: &[VirtualDisplayInfo]) -> bool {
    !paths.is_empty() && paths.iter().all(|p| {
        !is_headless_placeholder_path(p) && managed.iter().filter(|v|
            same_luid(v.adapter_luid, p.targetInfo.adapterId) && v.target_id == p.targetInfo.id).count() == 1
    })
}

pub(crate) fn needs_privacy_reapply_after_sibling_close(
    privacy_active: bool,
    live_paths: &[DISPLAYCONFIG_PATH_INFO],
    all_vdisps: &[VirtualDisplayInfo],
) -> bool {
    privacy_active && live_paths.iter().any(|p| !path_is_virtual(p, all_vdisps))
}

pub(super) fn primary_physical_spec(
    phys_paths: &[&DISPLAYCONFIG_PATH_INFO],
    modes: &[DISPLAYCONFIG_MODE_INFO],
) -> (u32, u32, u32, u16) {
    let mut fallback = (0u32, 0u32, 60u32, 0u16);
    for p in phys_paths {
        let idx = unsafe { p.sourceInfo.Anonymous.modeInfoIdx } as usize;
        let (w, h, pos) = if idx < modes.len() && modes[idx].infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
            let sm = unsafe { modes[idx].Anonymous.sourceMode };
            (sm.width, sm.height, sm.position)
        } else {
            (0, 0, POINTL { x: 1, y: 1 })
        };
        let hz = source_device_name(p)
            .and_then(|name| {
                let mut dm = DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
                unsafe { EnumDisplaySettingsW(&HSTRING::from(name), ENUM_CURRENT_SETTINGS, &mut dm) }
                    .as_bool()
                    .then_some(crate::monitors::normalize_refresh_hz(dm.dmDisplayFrequency) as u32)
            })
            .unwrap_or(60);
        let dpi = ccd::query_monitor_dpi(p.sourceInfo.adapterId, p.sourceInfo.id).unwrap_or(0);
        if pos.x == 0 && pos.y == 0 && w > 0 && h > 0 {
            return (w, h, hz, dpi);
        }
        if fallback.0 == 0 && w > 0 && h > 0 {
            fallback = (w, h, hz, dpi);
        }
    }
    fallback
}

pub(super) fn private_virtual_metrics(vd: &VirtualDisplayManager, target: &VirtualDisplayInfo,
    wanted: Option<u16>, reused: bool) -> Option<(u32, u32, u16)> {
    let metrics = vd.with_stable_topology(|| {
        let (paths, modes) = query_active_config()?;
        let managed = vd.list();
        let p = confirmed_private_path(&paths, &managed, &target.id)?;
        if !same_luid(p.targetInfo.adapterId, target.adapter_luid) || p.targetInfo.id != target.target_id
            || !independent_source(&paths, p) {
            return Err(LayoutNotReady.into());
        }
        let src = p.sourceInfo;
        let observed = ccd::query_monitor_dpi(src.adapterId, src.id);
        let effective = if let (Some(want), Some(now)) = (wanted, observed) && want != now {
            ccd::set_monitor_dpi(src.adapterId, src.id, want, reused.then_some(now));
            ccd::query_monitor_dpi(src.adapterId, src.id)
        } else { observed };
        let size = source_rect(p, &modes).map(|(_, _, w, h)| (w, h));
        log!("privacy: virtual {} size={size:?} dpi wanted={wanted:?} observed={observed:?} effective={effective:?} reused={reused}", target.id);
        Ok(size.zip(effective).map(|((w, h), dpi)| (w, h, dpi)))
    });
    match metrics {
        Ok(value) => value,
        Err(e) => { log!("privacy: virtual {} scale unavailable: {e:#}", target.id); None }
    }
}

pub(super) fn privacy_path_index(paths: &[DISPLAYCONFIG_PATH_INFO], target: &VirtualDisplayInfo) -> Result<usize> {
    paths.iter().position(|p| {
        same_luid(p.targetInfo.adapterId, target.adapter_luid) && p.targetInfo.id == target.target_id
    }).ok_or_else(|| anyhow!("{}", tr("目标虚拟屏已断开，已取消开启隐私屏",
        "The selected virtual display is no longer active; privacy screen was cancelled")))
}

/// A capture boundary must not trust cached GDI names or infer that DXGI's single
/// output means a physical clone is off. Inspect every active CCD target together.
pub(crate) fn confirmed_private_source(vd: &VirtualDisplayManager, id: &str) -> Result<String> {
    let displays = vd.list();
    let (paths, _) = query_active_config()?;
    let selected = confirmed_private_path(&paths, &displays, id)?;
    source_device_name(selected).filter(|name| !name.is_empty())
        .ok_or_else(|| anyhow!("无法确认隐私屏采集源 / Privacy capture source unavailable"))
}

/// After the old display is retired it need not still exist; the new source
/// must remain isolated and independently addressable on every subsequent reopen.
pub(crate) fn confirmed_handoff_source(vd: &VirtualDisplayManager, id: &str) -> Result<String> {
    let displays = vd.list();
    let (paths, modes) = query_active_config()?;
    let p = confirmed_private_path(&paths, &displays, id)?;
    if !independent_source(&paths, p) || (paths.len() > 1 && !distinct_desktops(&paths, &modes)) {
        return Err(crate::monitors::DisplayUnavailable.into());
    }
    source_device_name(p).filter(|s| !s.is_empty()).ok_or_else(|| crate::monitors::DisplayUnavailable.into())
}

/// A sibling must be independently addressable: two virtual targets cloned
/// from one CCD source do not represent two different capturable desktops.
pub(crate) fn confirmed_private_sibling(vd: &VirtualDisplayManager, primary: &str, id: &str, owner: &str) -> Result<String> {
    let displays = vd.list();
    let (paths, modes) = query_active_config()?;
    if !distinct_desktops(&paths, &modes) { return Err(crate::monitors::DisplayUnavailable.into()); }
    let selected = private_sibling_path(&paths, &displays, primary, id, owner)?;
    source_device_name(selected).filter(|s| !s.is_empty()).ok_or_else(|| crate::monitors::DisplayUnavailable.into())
}

// Different adapters may assign different source IDs to the same mirrored
// desktop. Use the active source modes in this same CCD result, not the
// persisted Windows topology. Reject incomplete, overlapping or empty sources.
pub(super) fn distinct_desktops(paths: &[DISPLAYCONFIG_PATH_INFO], modes: &[DISPLAYCONFIG_MODE_INFO]) -> bool {
    paths.len() >= 2 && disjoint_desktops(paths, modes, None)
}

pub(super) fn extra_is_restored(d: &VirtualDisplayInfo, independent: bool, paths: &[DISPLAYCONFIG_PATH_INFO],
    modes: &[DISPLAYCONFIG_MODE_INFO]) -> bool {
    let Some(i) = paths.iter().position(|p| same_luid(p.targetInfo.adapterId, d.adapter_luid)
        && p.targetInfo.id == d.target_id) else { return false; };
    !independent || (independent_source(paths, &paths[i]) && disjoint_desktops(paths, modes, Some(i)))
}

// When checking a single restored display, keep unrelated existing mirrors legal.
fn disjoint_desktops(paths: &[DISPLAYCONFIG_PATH_INFO], modes: &[DISPLAYCONFIG_MODE_INFO], only: Option<usize>) -> bool {
    let mut rects = Vec::with_capacity(paths.len());
    for (i, p) in paths.iter().enumerate() {
        let Some(mode) = modes.get(unsafe { p.sourceInfo.Anonymous.modeInfoIdx } as usize) else { return false; };
        if mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE ||
            !same_luid(mode.adapterId, p.sourceInfo.adapterId) || mode.id != p.sourceInfo.id { return false; }
        let s = unsafe { mode.Anonymous.sourceMode };
        if s.width == 0 || s.height == 0 { return false; }
        let (x, y) = (i64::from(s.position.x), i64::from(s.position.y));
        let (right, bottom) = (x + i64::from(s.width), y + i64::from(s.height));
        if rects.iter().enumerate().any(|(j, &(l, t, r, b))| only.is_none_or(|n| n == i || n == j)
            && x < r && l < right && y < b && t < bottom) { return false; }
        rects.push((x, y, right, bottom));
    }
    !rects.is_empty()
}

pub(super) fn private_sibling_path<'a>(paths: &'a [DISPLAYCONFIG_PATH_INFO], displays: &[VirtualDisplayInfo],
    primary: &str, id: &str, owner: &str) -> Result<&'a DISPLAYCONFIG_PATH_INFO> {
    let owned = |key: &str| displays.iter().filter(|d| d.id == key).count() == 1
        && displays.iter().any(|d| d.id == key &&
            !matches!(&d.source, vdisplay::DisplaySource::Remote { peer_id, .. } if peer_id != owner));
    if id.eq_ignore_ascii_case(primary) || !owned(primary) || !owned(id)
        || paths.iter().any(|p| !independent_source(paths, p)) {
        return Err(crate::monitors::DisplayUnavailable.into());
    }
    let main = confirmed_private_path(paths, displays, primary)?;
    let child = confirmed_private_path(paths, displays, id)?;
    if same_luid(main.targetInfo.adapterId, child.targetInfo.adapterId)
        && main.targetInfo.id == child.targetInfo.id {
        return Err(crate::monitors::DisplayUnavailable.into());
    }
    Ok(child)
}

pub(super) fn independent_source(paths: &[DISPLAYCONFIG_PATH_INFO], selected: &DISPLAYCONFIG_PATH_INFO) -> bool {
    paths.iter().filter(|p| same_luid(p.sourceInfo.adapterId, selected.sourceInfo.adapterId)
        && p.sourceInfo.id == selected.sourceInfo.id).count() == 1
}

pub(super) fn confirmed_private_path<'a>(paths: &'a [DISPLAYCONFIG_PATH_INFO], displays: &[VirtualDisplayInfo], id: &str)
    -> Result<&'a DISPLAYCONFIG_PATH_INFO>
{
    let target = displays.iter().find(|v| v.id.eq_ignore_ascii_case(id))
        .ok_or_else(|| anyhow!("未找到目标虚拟屏 / Privacy target not found"))?;
    if !only_managed_virtual_outputs(paths, displays) {
        bail!("存在未受保护的活动输出 / An unprotected display output is active");
    }
    Ok(&paths[privacy_path_index(paths, target)?])
}

/// Never classify an unknown/forced target as safe to stream. If any non-managed
/// output is active, suppress it temporarily and verify a fresh CCD snapshot.
pub(super) fn ensure_private_output(vd: &VirtualDisplayManager, id: &str, can_restore_outputs: bool) -> Result<()> {
    let can_suppress = can_restore_outputs || query_active_config().is_ok_and(|(paths, _)| {
        let displays = vd.list();
        paths.iter().all(|p| is_headless_placeholder_path(p) || virtual_output(p, &displays))
    });
    confirm_or_suppress(can_suppress, || {
        let displays = vd.list();
        let (paths, _) = query_active_config()?;
        if needs_privacy_reapply_after_sibling_close(true, &paths, &displays) { return Ok(false); }
        let selected = confirmed_private_path(&paths, &displays, id)?;
        source_device_name(selected).filter(|name| !name.is_empty())
            .ok_or_else(|| anyhow!("无法确认隐私屏采集源 / Privacy capture source unavailable"))?;
        Ok(true)
    }, || {
        let displays = vd.list();
        let target = displays.iter().find(|v| v.id.eq_ignore_ascii_case(id))
            .ok_or_else(|| anyhow!("未找到目标虚拟屏 / Privacy target not found"))?;
        disable_physical_keep_virtual(target, &displays)
    })
}

pub(super) fn confirm_or_suppress(can_restore: bool, mut confirmed: impl FnMut() -> Result<bool>,
    suppress: impl FnOnce() -> Result<()>) -> Result<()> {
    if confirmed()? { return Ok(()); }
    // A forced/unknown output may be a real connector. Do not send its pixels
    // or disable it without a restorable layout.
    if !can_restore { bail!("仍有无法识别的活动输出 / An unidentified display is active"); }
    suppress()?;
    if !confirmed()? { bail!("无法确认所有物理屏已关闭 / A display is still active after re-suppression"); }
    Ok(())
}

/// Applies a CCD display topology containing ONLY virtual display path(s), with
/// `target_vd` positioned at `(0, 0)` as the primary desktop, WITHOUT saving to
/// Windows' persistent display database.
fn disable_physical_keep_virtual(
    target_vd: &VirtualDisplayInfo,
    all_vdisps: &[VirtualDisplayInfo],
) -> Result<()> {
    let (paths, mut modes) = query_active_config()?;
    let mut virt_paths: Vec<DISPLAYCONFIG_PATH_INFO> = paths
        .into_iter()
        .filter(|p| path_is_virtual(p, all_vdisps))
        .collect();
    // Place the target virtual display at (0, 0) so Windows designates it as primary,
    // and shift any other active virtual displays cleanly to its right.
    let primary_idx = privacy_path_index(&virt_paths, target_vd)?;
    let mut primary_sidx: Option<usize> = None;
    let mut next_x = 0i32;
    for (i, p) in virt_paths.iter_mut().enumerate() {
        p.flags |= DISPLAYCONFIG_PATH_ACTIVE;
        let sidx = unsafe { p.sourceInfo.Anonymous.modeInfoIdx } as usize;
        if sidx < modes.len() && modes[sidx].infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
            if i == primary_idx {
                modes[sidx].Anonymous.sourceMode.position = POINTL { x: 0, y: 0 };
                let w = unsafe { modes[sidx].Anonymous.sourceMode.width } as i32;
                next_x = next_x.max(w);
                primary_sidx = Some(sidx);
            }
        }
    }
    for (i, p) in virt_paths.iter().enumerate() {
        if i == primary_idx {
            continue;
        }
        let sidx = unsafe { p.sourceInfo.Anonymous.modeInfoIdx } as usize;
        if Some(sidx) == primary_sidx {
            continue;
        }
        if sidx < modes.len() && modes[sidx].infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
            modes[sidx].Anonymous.sourceMode.position = POINTL { x: next_x, y: 0 };
            let w = unsafe { modes[sidx].Anonymous.sourceMode.width } as i32;
            next_x += w;
        }
    }

    // IMPORTANT: omit SDC_SAVE_TO_DATABASE so a power loss or reboot restores physical monitors automatically.
    let rc = set_display_config(Some(&virt_paths), Some(&modes), SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES);
    if rc != ERROR_SUCCESS.0 as i32 {
        bail!(
            "{} (SetDisplayConfig={rc})",
            tr("无法关闭物理显示器", "Failed to disable physical displays")
        );
    }
    Ok(())
}

// Windows CCD marks headless placeholder / forced-availability outputs with
// targetAvailable == FALSE or DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_{BOOT,PATH,SYSTEM}.
const DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_MASK: u32 = 0x0000_0004 | 0x0000_0008 | 0x0000_0010;

pub(crate) fn is_headless_placeholder_path(p: &DISPLAYCONFIG_PATH_INFO) -> bool {
    !p.targetInfo.targetAvailable.as_bool()
        || (p.targetInfo.statusFlags & DISPLAYCONFIG_TARGET_FORCED_AVAILABILITY_MASK) != 0
}

/// A secure desktop can also be a UAC prompt. Only WTS can confirm the session lock.
fn session_locked(service: bool) -> bool {
    use windows::Win32::System::RemoteDesktop::{
        WTSFreeMemory, WTSGetActiveConsoleSessionId, WTSINFOEXW, WTSQuerySessionInformationW,
        WTSSessionInfoEx, WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK,
    };
    let mut buf = windows::core::PWSTR::null();
    let mut len = 0;
    unsafe {
        let session_id = if service {
            let console = WTSGetActiveConsoleSessionId();
            if console != u32::MAX { console } else { WTS_CURRENT_SESSION }
        } else {
            WTS_CURRENT_SESSION
        };
        if WTSQuerySessionInformationW(Some(WTS_CURRENT_SERVER_HANDLE), session_id,
            WTSSessionInfoEx, &mut buf, &mut len).is_err() || buf.is_null() { return false; }
        let locked = len as usize >= size_of::<WTSINFOEXW>() && {
            let info = &*buf.0.cast::<WTSINFOEXW>();
            info.Level == 1 && info.Data.WTSInfoExLevel1.SessionFlags == WTS_SESSIONSTATE_LOCK as i32
        };
        WTSFreeMemory(buf.0.cast());
        locked
    }
}

fn wait_for_session_lock(service: bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if session_locked(service) {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    session_locked(service)
}

pub(super) fn lock_workstation_and_wait(service: bool) -> bool {
    if session_locked(service) {
        return true;
    }
    if service {
        // In service mode (SYSTEM), spawning rundll32 in the interactive user's
        // session is far more reliable than impersonated LockWorkStation.
        match spawn_lock_as_user() {
            Ok(()) => {
                if wait_for_session_lock(true, Duration::from_millis(2500)) {
                    log!("privacy: workstation locked via user helper before restoring physical displays");
                    return true;
                }
            }
            Err(e) => {
                log!("privacy: spawn_lock_as_user failed: {e:#}; trying impersonated LockWorkStation");
            }
        }
        match crate::term_proc::as_user(true, || unsafe { LockWorkStation() }) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => log!("privacy: impersonated LockWorkStation failed: {e}"),
            Err(e) => log!("privacy: as_user(LockWorkStation) failed: {e:#}"),
        }
        if wait_for_session_lock(true, Duration::from_millis(1500)) {
            log!("privacy: workstation locked via impersonation fallback");
            return true;
        }
        return false;
    }

    if let Err(e) = unsafe { LockWorkStation() } {
        log!("privacy: LockWorkStation failed: {e}; waiting briefly for desktop transition");
    }
    if wait_for_session_lock(false, Duration::from_millis(4000)) {
        log!("privacy: workstation locked before restoring physical displays");
        return true;
    }
    false
}

fn spawn_lock_as_user() -> Result<()> {
    use windows::Win32::{
        Foundation::CloseHandle,
        Security::{DuplicateTokenEx, SecurityIdentification, TOKEN_ALL_ACCESS, TokenPrimary},
        System::{
            RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken},
            Threading::{CREATE_NO_WINDOW, CreateProcessAsUserW, PROCESS_INFORMATION, STARTUPINFOW},
        },
    };
    use windows::core::{PCWSTR, PWSTR};
    unsafe {
        let session = WTSGetActiveConsoleSessionId();
        if session == u32::MAX {
            bail!("no active console session");
        }
        let mut user_tok = windows::Win32::Foundation::HANDLE::default();
        WTSQueryUserToken(session, &mut user_tok).map_err(|e| anyhow!("WTSQueryUserToken: {e}"))?;
        let mut primary = windows::Win32::Foundation::HANDLE::default();
        let dup = DuplicateTokenEx(user_tok, TOKEN_ALL_ACCESS, None, SecurityIdentification, TokenPrimary, &mut primary);
        let _ = CloseHandle(user_tok);
        dup.map_err(|e| anyhow!("DuplicateTokenEx: {e}"))?;

        let sysroot = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
        let cmd_str = format!("\"{sysroot}\\System32\\rundll32.exe\" user32.dll,LockWorkStation\0");
        let mut cmd: Vec<u16> = cmd_str.encode_utf16().collect();
        let mut desktop: Vec<u16> = "winsta0\\default\0".encode_utf16().collect();
        let si = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            ..Default::default()
        };
        let mut pi = PROCESS_INFORMATION::default();
        let res = CreateProcessAsUserW(
            Some(primary),
            PCWSTR::null(),
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW,
            None,
            PCWSTR::null(),
            &si,
            &mut pi,
        );
        let _ = CloseHandle(primary);
        res.map_err(|e| anyhow!("CreateProcessAsUserW(LockWorkStation): {e}"))?;
        let _ = CloseHandle(pi.hThread);
        let _ = CloseHandle(pi.hProcess);
        Ok(())
    }
}

/// Blocks physical local keyboard and mouse input on the host while allowing
/// all `SendInput`-injected remote control events through. `Ctrl+Alt+Del`
/// bypasses `WH_KEYBOARD_LL` at the Windows kernel level.
pub(super) struct InputBlocker {
    tid: u32,
    join: Option<JoinHandle<()>>,
}

impl InputBlocker {
    pub(super) fn start() -> Option<Self> {
        let (tx, rx) = std::sync::mpsc::channel::<u32>();
        let handle = thread::Builder::new()
            .name("privacy-input-block".into())
            .spawn(move || unsafe {
                let _ = crate::desktop::follow();
                let tid = GetCurrentThreadId();
                let inst = GetModuleHandleW(None).ok();
                let kb = SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_block_proc), inst.map(Into::into), 0).ok();
                let ms = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_block_proc), inst.map(Into::into), 0).ok();
                let _ = tx.send(tid);
                if kb.is_none() && ms.is_none() {
                    return;
                }
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                if let Some(h) = kb {
                    let _ = UnhookWindowsHookEx(h);
                }
                if let Some(h) = ms {
                    let _ = UnhookWindowsHookEx(h);
                }
            })
            .ok()?;
        let tid = rx.recv_timeout(Duration::from_secs(2)).ok()?;
        Some(Self { tid, join: Some(handle) })
    }
}

impl Drop for InputBlocker {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(h) = self.join.take() {
            let _ = h.join();
        }
    }
}

unsafe extern "system" fn kb_block_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0 {
            let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            if (kb.flags.0 & LLKHF_INJECTED.0) == 0 {
                return LRESULT(1);
            }
        }
        CallNextHookEx(Some(HHOOK::default()), code, wparam, lparam)
    }
}

unsafe extern "system" fn mouse_block_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0 {
            let ms = &*(lparam.0 as *const MSLLHOOKSTRUCT);
            if (ms.flags & LLMHF_INJECTED) == 0 {
                return LRESULT(1);
            }
        }
        CallNextHookEx(Some(HHOOK::default()), code, wparam, lparam)
    }
}
