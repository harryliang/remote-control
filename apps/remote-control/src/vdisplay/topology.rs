use std::{
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};
use windows::{
    Win32::{
        Devices::Display::{
            DISPLAYCONFIG_MODE_INFO,
            DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL,
            DISPLAYCONFIG_PATH_INFO,
            QDC_ALL_PATHS, QDC_ONLY_ACTIVE_PATHS,
            QDC_VIRTUAL_MODE_AWARE, SDC_ALLOW_CHANGES, SDC_APPLY, SDC_SAVE_TO_DATABASE,
            SDC_USE_SUPPLIED_DISPLAY_CONFIG, SET_DISPLAY_CONFIG_FLAGS,
        },
        Foundation::{ERROR_SUCCESS, LUID, POINTL, RECT},
        Graphics::Gdi::{
            CDS_NORESET, CDS_SET_PRIMARY, CDS_TYPE, CDS_UPDATEREGISTRY, ChangeDisplaySettingsExW,
            DEVMODEW, DISP_CHANGE_SUCCESSFUL, DISPLAYCONFIG_PATH_ACTIVE,
            DISPLAYCONFIG_PATH_MODE_IDX_INVALID, DM_DISPLAYFREQUENCY, DM_PELSHEIGHT,
            DM_PELSWIDTH, DM_POSITION, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW,
        },
    },
    core::{HSTRING, PCWSTR},
};

use super::{
    config::VirtualDisplayInfo,
    driver::{SudoAddOut, sudo_ping},
};
use crate::{
    ccd::{
        self, normalize_topology_positions, query_display_config_raw, query_monitor_dpi_info,
        query_supplied_topology, same_luid, set_monitor_dpi,
    },
    log,
};

#[derive(Clone, Debug)]
#[cfg_attr(test, derive(Default))]
pub(crate) struct ActivePath {
    pub(crate) device_name: String,
    pub(crate) placeholder: bool,
    pub(super) source_adapter_luid: LUID,
    pub(super) adapter_luid: LUID,
    pub(super) source_id: u32,
    pub(super) target_id: u32,
}

impl ActivePath {
    pub(crate) fn unique<'a>(paths: &'a [Self], name: &str) -> Option<&'a Self> {
        let mut found = paths.iter().filter(|p| p.device_name.eq_ignore_ascii_case(name));
        let path = found.next()?;
        // DPI belongs to the source; cloned targets cannot be scaled independently.
        found.next().is_none().then_some(path)
    }

    pub(crate) fn physical_id(&self) -> Option<String> {
        let path = crate::ccd::target_device_path(self.adapter_luid, self.target_id)?;
        Some(format!(
            "monitor-{}",
            crate::term::encode_hex_32(&Sha256::digest(path.as_bytes()).into())
        ))
    }

    pub(crate) fn dpi(&self) -> Option<(u16, u16, u16)> {
        query_monitor_dpi_info(self.source_adapter_luid, self.source_id)
    }

    pub(crate) fn apply_dpi(&self, percent: u16, current: u16, physical_id: Option<&str>) -> Result<()> {
        let same_target = |p: &Self| {
            p.source_id == self.source_id
                && same_luid(p.source_adapter_luid, self.source_adapter_luid)
                && TargetKey::from_path(p) == TargetKey::from_path(self)
                && physical_id.is_none_or(|id| p.physical_id().as_deref() == Some(id))
        };
        let before = list_active_paths_result()?;
        if !Self::unique(&before, &self.device_name).is_some_and(same_target)
            || !set_monitor_dpi(self.source_adapter_luid, self.source_id, percent, Some(current))
        {
            bail!("Cannot set {} to {percent}%", self.device_name);
        }
        let after = list_active_paths_result()?;
        if Self::unique(&after, &self.device_name)
            .filter(|p| same_target(p))
            .and_then(Self::dpi)
            .map(|i| i.0)
            != Some(percent)
        {
            bail!("Windows did not confirm {percent}% on {}", self.device_name);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TargetKey {
    pub(crate) luid_low: u32,
    pub(crate) luid_high: i32,
    pub(crate) target_id: u32,
}

impl TargetKey {
    pub(super) fn from_parts(luid: LUID, target_id: u32) -> Self {
        Self {
            luid_low: luid.LowPart,
            luid_high: luid.HighPart,
            target_id,
        }
    }

    pub(super) fn from_path(p: &ActivePath) -> Self {
        Self::from_parts(p.adapter_luid, p.target_id)
    }
}

#[derive(Clone, Debug)]
pub(super) struct BeforeDisplay {
    pub(super) path: ActivePath,
    pub(super) mode: Option<DisplayModeInfo>,
}

#[derive(Clone, Copy)]
pub(super) struct RetainedOutput {
    pub(super) key: TargetKey,
    pub(super) managed: bool,
}

pub(super) fn path_key(p: &DISPLAYCONFIG_PATH_INFO) -> TargetKey {
    TargetKey::from_parts(p.targetInfo.adapterId, p.targetInfo.id)
}

fn retain_output(path: &DISPLAYCONFIG_PATH_INFO, managed: bool, private: bool) -> bool {
    managed || (!private
        && path.targetInfo.outputTechnology != DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL
        && !crate::privacy::is_headless_placeholder_path(path))
}

// Unplugging an *active* indirect monitor can make Windows recall a different saved
// monitor combination. Remove it from the current topology before the driver unplug.
// Never apply an empty topology, activate the global Extend preset, or save a preference.
pub(super) struct CloseLayout {
    retained: Vec<RetainedOutput>,
    pub(super) dormant: Vec<TargetKey>,
    pub(super) detached: bool,
    pub(super) private: bool,
}

impl CloseLayout {
    pub(super) fn plan(
        all: &[DISPLAYCONFIG_PATH_INFO],
        target: TargetKey,
        managed: &[VirtualDisplayInfo],
        private: bool,
    ) -> Option<(Self, Vec<DISPLAYCONFIG_PATH_INFO>)> {
        let active = |p: &DISPLAYCONFIG_PATH_INFO| p.flags & DISPLAYCONFIG_PATH_ACTIVE != 0;
        let owned = |k| managed.iter().any(|d| TargetKey::from_parts(d.adapter_luid, d.target_id) == k);
        if !all.iter().any(|p| active(p) && path_key(p) == target) {
            return None;
        }
        let keep: Vec<_> = all
            .iter()
            .copied()
            .filter(|p| active(p) && path_key(p) != target && (!private || owned(path_key(p))))
            .collect();
        let retained: Vec<_> = keep
            .iter()
            .filter_map(|p| {
                let key = path_key(p);
                let managed = owned(key);
                retain_output(p, managed, private)
                    .then_some(RetainedOutput { key, managed })
            })
            .collect();
        if retained.is_empty() {
            return None; // Last real display: let Windows provide its headless fallback.
        }
        let mut dormant = Vec::new();
        for p in all {
            let k = path_key(p);
            if (!active(p) || private)
                && !crate::privacy::is_headless_placeholder_path(p)
                && k != target
                && !owned(k)
                && !keep.iter().any(|q| path_key(q) == k)
                && !dormant.contains(&k)
            {
                dormant.push(k);
            }
        }
        Some((
            Self {
                retained,
                dormant,
                detached: false,
                private,
            },
            keep,
        ))
    }

    pub(super) fn prepare(
        item: &VirtualDisplayInfo,
        managed: &[VirtualDisplayInfo],
        private: bool,
    ) -> Result<Option<Self>> {
        let (all, mut modes, flags) = query_supplied_topology(QDC_ALL_PATHS)?;
        let Some((mut guard, keep)) = Self::plan(
            &all,
            TargetKey::from_parts(item.adapter_luid, item.target_id),
            managed,
            private,
        ) else {
            return Ok(None);
        };
        // Normal machines have no connected-but-disabled monitors to accidentally light.
        if !guard.dormant.is_empty() {
            normalize_topology_positions(&keep, &mut modes);
            let rc = ccd::set_display_config(Some(&keep), Some(&modes), SDC_APPLY | flags);
            guard.detached = rc == ERROR_SUCCESS.0 as i32;
            if !guard.detached {
                log!(
                    "vdisplay: targeted pre-detach unavailable ({rc}); checking layout after driver removal"
                );
            }
        }
        Ok(Some(guard))
    }

    pub(super) fn finish(&self) -> Result<()> {
        // With no dormant connector this is just a survivor check. Otherwise account for
        // the asynchronous driver unplug even when pre-detach already removed the path.
        let mut settle = Instant::now() + Duration::from_millis(if self.dormant.is_empty() { 0 } else { 300 });
        let deadline = settle + Duration::from_millis(3000);
        let mut repairs = 0u8;
        loop {
            let (mut active, mut modes, flags) = query_supplied_topology(QDC_ONLY_ACTIVE_PATHS)?;
            if self.retained.iter().any(|k| !active.iter().any(|p| path_key(p) == k.key))
                && update_retained_outputs(&self.retained, true, &[])?
            {
                // A mutation invalidates this snapshot, including its mode indices.
                confirm_retained_outputs(&self.retained)?;
                repairs += 1;
                if repairs > 3 || Instant::now() >= deadline {
                    bail!("关闭虚拟屏后布局未稳定 / Display layout did not settle after close");
                }
                settle = Instant::now() + Duration::from_millis(200);
                continue;
            }
            if active.iter().any(|p| self.dormant.contains(&path_key(p))) {
                // Keep genuine hotplugs: only targets already attached *and inactive*
                // in the pre-close snapshot can be unwanted. Never disable the last display.
                if !active.iter().any(|p| self.retained.iter().any(|k| k.key == path_key(p))) {
                    bail!("关闭虚拟屏后，原显示器已不可用 / No previous display available after close");
                }
                if repairs >= 3 {
                    bail!("关闭虚拟屏后布局未稳定 / Display layout did not settle after close");
                }
                active.retain(|p| !self.dormant.contains(&path_key(p)));
                normalize_topology_positions(&active, &mut modes);
                let mut rc = ccd::set_display_config(Some(&active), Some(&modes), SDC_APPLY | flags);
                if rc != ERROR_SUCCESS.0 as i32 {
                    // Virtual-mode/VRR flags cannot always be combined with SDC_ALLOW_CHANGES or
                    // may be rejected after a topology shift; fall back to a plain active snapshot
                    // with SDC_ALLOW_CHANGES (same pattern as privacy::disable_physical_keep_virtual).
                    if let Ok((mut plain_active, mut plain_modes)) =
                        query_display_config_raw(QDC_ONLY_ACTIVE_PATHS)
                    {
                        plain_active.retain(|p| !self.dormant.contains(&path_key(p)));
                        if plain_active
                            .iter()
                            .any(|p| self.retained.iter().any(|k| k.key == path_key(p)))
                        {
                            normalize_topology_positions(&plain_active, &mut plain_modes);
                            let fallback_rc = ccd::set_display_config(
                                Some(&plain_active),
                                Some(&plain_modes),
                                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
                            );
                            if fallback_rc != ERROR_SUCCESS.0 as i32 {
                                log!(
                                    "vdisplay: close-layout fallback failed (primary={rc}, fallback={fallback_rc})"
                                );
                            }
                            rc = fallback_rc;
                        }
                    }
                }
                if rc != ERROR_SUCCESS.0 as i32 {
                    bail!(
                        "关闭虚拟屏后无法保留原布局 / Keep existing outputs after close: SetDisplayConfig={rc}"
                    );
                }
                // Modeset succeeded; always observe the settled layout on the next iteration
                // rather than bailing immediately if SetDisplayConfig consumed the initial budget.
                repairs += 1;
                settle = Instant::now() + Duration::from_millis(200);
                continue;
            } else if Instant::now() >= settle {
                return confirm_retained_outputs(&self.retained);
            }
            if Instant::now() >= deadline {
                return confirm_retained_outputs(&self.retained);
            }
            thread::sleep(Duration::from_millis(75));
        }
    }
}

pub(super) fn snapshot_active_displays(
    managed: &[VirtualDisplayInfo],
    private: bool,
) -> Result<(Vec<BeforeDisplay>, Vec<RetainedOutput>)> {
    let (paths, _) = query_display_config_raw(QDC_ONLY_ACTIVE_PATHS | QDC_VIRTUAL_MODE_AWARE)?;
    let mut retained = Vec::new();
    for p in &paths {
        let key = TargetKey::from_parts(p.targetInfo.adapterId, p.targetInfo.id);
        let managed = managed
            .iter()
            .any(|v| TargetKey::from_parts(v.adapter_luid, v.target_id) == key);
        // A lost privacy target can temporarily expose a physical fallback. Let
        // self-heal recreate the private screen, but never sponsor the fallback.
        if retain_output(p, managed, private) {
            retained.push(RetainedOutput { key, managed });
        }
    }
    let named = named_active_paths(&paths);
    if retained.iter().any(|k| !named.iter().any(|p| TargetKey::from_path(p) == k.key)) {
        bail!(
            "无法读取原显示器信息，未添加虚拟屏 / Cannot identify a connected display; no display was added"
        );
    }
    let before = named
        .into_iter()
        .map(|path| {
            let mode = query_display_mode(&path.device_name);
            BeforeDisplay { path, mode }
        })
        .collect();
    Ok((before, retained))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Devices::Display::{
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_OTHER,
    };

    #[test]
    fn unmanaged_virtual_output_is_not_a_retention_anchor() {
        let mut path = DISPLAYCONFIG_PATH_INFO::default();
        path.targetInfo.targetAvailable = true.into();
        path.targetInfo.outputTechnology = DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL;
        assert!(!retain_output(&path, false, false));
        assert!(retain_output(&path, true, false));
        assert!(retain_output(&path, true, true));
        for technology in [
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_OTHER,
        ] {
            path.targetInfo.outputTechnology = technology;
            assert!(retain_output(&path, false, false));
            assert!(!retain_output(&path, false, true));
        }
    }

    #[test]
    fn close_layout_excludes_forced_availability_from_dormant() {
        let path = |id, flags, status_flags| {
            let mut p = DISPLAYCONFIG_PATH_INFO::default();
            p.targetInfo.id = id;
            p.targetInfo.targetAvailable = true.into();
            p.targetInfo.statusFlags = status_flags;
            p.flags = flags;
            p
        };
        let target = path(1, DISPLAYCONFIG_PATH_ACTIVE, 0);
        let mut unknown_virtual = path(3, DISPLAYCONFIG_PATH_ACTIVE, 0);
        unknown_virtual.targetInfo.outputTechnology = DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL;
        assert!(CloseLayout::plan(&[target, unknown_virtual], path_key(&target), &[], false).is_none());

        let dormant = path(4, 0, 0);
        let all = [
            target, path(2, DISPLAYCONFIG_PATH_ACTIVE, 0), unknown_virtual, dormant,
            path(5, 0, 4), path(6, 0, 8), path(7, 0, 16),
        ];
        let (layout, _) = CloseLayout::plan(&all, path_key(&target), &[], false).unwrap();
        assert_eq!(layout.retained.len(), 1);
        assert_eq!(layout.retained[0].key, path_key(&all[1]));
        assert_eq!(layout.dormant, vec![path_key(&dormant)]);
    }
}

// Success means Windows accepted the request, not that the target actually extended.
pub(super) fn retry_unconfirmed_extend(rc: i32, independent: bool) -> bool {
    !independent
        && (rc == ERROR_SUCCESS.0 as i32
            || rc == windows::Win32::Foundation::ERROR_GEN_FAILURE.0 as i32)
}

// QDC_ALL_PATHS is expensive; only consult it after the ordinary Extend didn't attach the target.
// Indexes belong to this one snapshot. All existing outputs keep their modes and priority;
// Windows may choose a mode only for the new target, never rewrite an existing mode.
pub(super) fn free_source_plan(
    all: &[DISPLAYCONFIG_PATH_INFO],
    modes: &[DISPLAYCONFIG_MODE_INFO],
    before: &[BeforeDisplay],
    out: &SudoAddOut,
) -> Result<Vec<DISPLAYCONFIG_PATH_INFO>> {
    use windows::Win32::{
        Devices::Display::DISPLAYCONFIG_MODE_INFO_TYPE_TARGET,
        Graphics::Gdi::DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE,
    };
    let target = |p: &DISPLAYCONFIG_PATH_INFO| {
        same_luid(p.targetInfo.adapterId, out.adapter_luid) && p.targetInfo.id == out.target_id
    };
    let active = |p: &DISPLAYCONFIG_PATH_INFO| p.flags & DISPLAYCONFIG_PATH_ACTIVE != 0;
    let mut keep: Vec<_> = all.iter().copied().filter(|p| active(p) && !target(p)).collect();
    if before.is_empty()
        || keep.len() != before.len()
        || all.iter().filter(|p| active(p) && target(p)).count() != 1
    {
        bail!("active target set changed");
    }
    for old in before {
        let p = keep
            .iter()
            .find(|p| {
                TargetKey::from_parts(p.targetInfo.adapterId, p.targetInfo.id)
                    == TargetKey::from_path(&old.path)
            })
            .context("previous output missing")?;
        if !p.targetInfo.targetAvailable.as_bool()
            || p.sourceInfo.id != old.path.source_id
            || !same_luid(p.sourceInfo.adapterId, old.path.source_adapter_luid)
        {
            bail!("previous output moved to another source");
        }
        let mode_index = |idx: u32| {
            if p.flags & DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE != 0 {
                (idx >> 16) as usize
            } else {
                idx as usize
            }
        };
        let (si, ti) = unsafe {
            (
                mode_index(p.sourceInfo.Anonymous.modeInfoIdx),
                mode_index(p.targetInfo.Anonymous.modeInfoIdx),
            )
        };
        let src = modes
            .get(si)
            .filter(|m| {
                m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
                    && m.id == p.sourceInfo.id
                    && same_luid(m.adapterId, p.sourceInfo.adapterId)
            })
            .context("active source mode unavailable")?;
        let tgt = modes
            .get(ti)
            .filter(|m| {
                m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_TARGET
                    && m.id == p.targetInfo.id
                    && same_luid(m.adapterId, p.targetInfo.adapterId)
            })
            .context("active target mode unavailable")?;
        let baseline = old.mode.context("previous desktop mode unavailable")?;
        let sm = unsafe { src.Anonymous.sourceMode };
        let hz = unsafe { tgt.Anonymous.targetMode.targetVideoSignalInfo.vSyncFreq };
        let hz = hz.Numerator.checked_div(hz.Denominator).unwrap_or(0);
        if (sm.width, sm.height, sm.position.x, sm.position.y)
            != (
                baseline.width,
                baseline.height,
                baseline.rect.left,
                baseline.rect.top,
            )
            || !refresh_matches(hz, u32::from(crate::monitors::normalize_refresh_hz(baseline.hz)))
        {
            bail!("previous desktop mode changed");
        }
    }
    let mut spare = all
        .iter()
        .copied()
        .find(|p| {
            target(p)
                && !active(p)
                && p.targetInfo.targetAvailable.as_bool()
                && same_luid(p.sourceInfo.adapterId, out.adapter_luid)
                && !all.iter().any(|a| {
                    active(a)
                        && same_luid(a.sourceInfo.adapterId, p.sourceInfo.adapterId)
                        && a.sourceInfo.id == p.sourceInfo.id
                })
        })
        .context("Windows offered no unused source for this target")?;
    spare.flags |= DISPLAYCONFIG_PATH_ACTIVE;
    spare.sourceInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
    spare.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
    keep.push(spare);
    Ok(keep)
}

pub(super) fn retry_clone_on_free_source(before: &[BeforeDisplay], out: &SudoAddOut) -> Result<()> {
    use windows::Win32::Devices::Display::SDC_VALIDATE;
    let (all, modes, flags) = query_supplied_topology(QDC_ALL_PATHS)?;
    let plan = free_source_plan(&all, &modes, before, out)?;
    let _ = sudo_ping();
    for (step, action) in [("validate", SDC_VALIDATE), ("apply", SDC_APPLY)] {
        let rc = ccd::set_display_config(Some(&plan), Some(&modes), flags | action);
        if rc != ERROR_SUCCESS.0 as i32 {
            bail!("temporary independent path {step} returned Windows {rc}");
        }
    }
    log!(
        "vdisplay: explicitly attached target {} on free source {}",
        out.target_id,
        plan.last().unwrap().sourceInfo.id
    );
    Ok(())
}

pub(crate) fn activate_inactive_target(adapter_luid: LUID, target_id: u32, allow_changes: bool) -> bool {
    let Ok((all_paths, modes)) = query_display_config_raw(QDC_ALL_PATHS) else {
        return false;
    };
    let mut active_paths: Vec<DISPLAYCONFIG_PATH_INFO> = all_paths
        .iter()
        .copied()
        .filter(|p| (p.flags & DISPLAYCONFIG_PATH_ACTIVE) != 0)
        .collect();
    if active_paths
        .iter()
        .any(|p| same_luid(p.targetInfo.adapterId, adapter_luid) && p.targetInfo.id == target_id)
    {
        return true;
    }
    let candidate = all_paths.iter().copied().find(|p| {
        (p.flags & DISPLAYCONFIG_PATH_ACTIVE) == 0
            && p.targetInfo.targetAvailable.as_bool()
            && same_luid(p.targetInfo.adapterId, adapter_luid)
            && p.targetInfo.id == target_id
            && !active_paths.iter().any(|a| {
                same_luid(a.sourceInfo.adapterId, p.sourceInfo.adapterId)
                    && a.sourceInfo.id == p.sourceInfo.id
            })
    });
    let Some(mut chosen) = candidate else {
        return false;
    };
    chosen.flags |= DISPLAYCONFIG_PATH_ACTIVE;
    chosen.sourceInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
    chosen.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
    active_paths.push(chosen);
    let mode_arg = (!modes.is_empty()).then_some(modes.as_slice());
    let mut flags = SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG;
    if allow_changes {
        flags |= SDC_ALLOW_CHANGES;
    }
    let rc = ccd::set_display_config(Some(&active_paths), mode_arg, flags);
    if rc == ERROR_SUCCESS.0 as i32 {
        log!(
            "vdisplay: explicitly activated inactive CCD target {} on source {}",
            target_id,
            chosen.sourceInfo.id
        );
        return true;
    }
    log!(
        "vdisplay: explicit CCD activation for target {} returned {rc}",
        target_id
    );
    false
}

/// Returns pre-attach display targets that were active `before` but are no longer
/// present in `current_active` (e.g. when Windows CCD applies a cached topology
/// that silently drops an existing physical display while adding a 2nd virtual display).
#[cfg(test)]
pub(crate) fn find_dropped_before_targets(
    before: &[TargetKey],
    current_active: &[TargetKey],
) -> Vec<TargetKey> {
    let mut dropped = Vec::new();
    for &k in before {
        if !current_active.contains(&k) && !dropped.contains(&k) {
            dropped.push(k);
        }
    }
    dropped
}

/// Builds a conflict-free CCD active path set that keeps currently active targets
/// in `keep_active_targets` (or all currently active targets when empty) and
/// re-activates each target in `dropped_targets` on an unused source ID.
pub(crate) fn build_restore_dropped_paths(
    all_paths: &[DISPLAYCONFIG_PATH_INFO],
    dropped_targets: &[TargetKey],
    keep_active_targets: &[TargetKey],
) -> Option<Vec<DISPLAYCONFIG_PATH_INFO>> {
    if dropped_targets.is_empty() {
        return None;
    }
    let mut result: Vec<DISPLAYCONFIG_PATH_INFO> = all_paths
        .iter()
        .copied()
        .filter(|p| {
            (p.flags & DISPLAYCONFIG_PATH_ACTIVE) != 0
                && (keep_active_targets.is_empty()
                    || keep_active_targets.contains(&TargetKey::from_parts(
                        p.targetInfo.adapterId,
                        p.targetInfo.id,
                    )))
        })
        .collect();
    let source = |p: &DISPLAYCONFIG_PATH_INFO| {
        (p.sourceInfo.adapterId.LowPart, p.sourceInfo.adapterId.HighPart, p.sourceInfo.id)
    };
    let key = |p: &DISPLAYCONFIG_PATH_INFO| TargetKey::from_parts(p.targetInfo.adapterId, p.targetInfo.id);
    let mut choices = Vec::new();
    for &k in dropped_targets {
        if result.iter().any(|p| key(p) == k) {
            continue;
        }
        choices.push(
            all_paths
                .iter()
                .filter(|p| {
                    key(p) == k
                        && p.flags & DISPLAYCONFIG_PATH_ACTIVE == 0
                        && p.targetInfo.targetAvailable.as_bool()
                        && !result.iter().any(|q| source(p) == source(q))
                })
                .map(|p| (source(p), *p))
                .collect::<Vec<_>>(),
        );
    }
    if choices.is_empty() {
        return None;
    }

    // Reassign a source if another target needs it. Returning a partial set would
    // let a successful SetDisplayConfig hide the fact that an old screen is dark.
    type Choice = ((u32, i32, u32), DISPLAYCONFIG_PATH_INFO);
    fn assign(
        i: usize,
        choices: &[Vec<Choice>],
        chosen: &mut [Option<Choice>],
        seen: &mut Vec<(u32, i32, u32)>,
    ) -> bool {
        for &c in &choices[i] {
            if seen.contains(&c.0) {
                continue;
            }
            seen.push(c.0);
            if let Some(j) = chosen.iter().position(|old| old.is_some_and(|v| v.0 == c.0))
                && !assign(j, choices, chosen, seen)
            {
                continue;
            }
            chosen[i] = Some(c);
            return true;
        }
        false
    }
    let mut chosen = vec![None; choices.len()];
    for i in 0..chosen.len() {
        if !assign(i, &choices, &mut chosen, &mut Vec::new()) {
            return None;
        }
    }
    for (_, mut p) in chosen.into_iter().flatten() {
        p.flags |= DISPLAYCONFIG_PATH_ACTIVE;
        p.sourceInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
        p.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
        result.push(p);
    }
    Some(result)
}

pub(super) fn missing_retained(
    before: &[RetainedOutput],
    all: &[DISPLAYCONFIG_PATH_INFO],
) -> Vec<TargetKey> {
    before
        .iter()
        .filter_map(|d| {
            let mut rows = all
                .iter()
                .filter(|p| TargetKey::from_parts(p.targetInfo.adapterId, p.targetInfo.id) == d.key);
            if rows.clone().any(|p| p.flags & DISPLAYCONFIG_PATH_ACTIVE != 0) {
                return None;
            }
            // Only a known physical target with explicit "unavailable" rows counts as
            // unplugged. A disappearing managed screen (or an unidentifiable target) is a failure.
            let unplugged = !d.managed
                && rows.clone().next().is_some()
                && rows.all(|p| !p.targetInfo.targetAvailable.as_bool());
            (!unplugged).then_some(d.key)
        })
        .collect()
}

// Fast path: one cheap active-path read. Look at all paths only to distinguish
// an inactive attached connector from a disconnected one, or build a repair.
pub(super) fn update_retained_outputs(
    before: &[RetainedOutput],
    repair: bool,
    keep_active: &[TargetKey],
) -> Result<bool> {
    if before.is_empty() {
        return Ok(false);
    }
    let (active, _) = query_display_config_raw(QDC_ONLY_ACTIVE_PATHS)?;
    if before.iter().all(|d| {
        active
            .iter()
            .any(|p| TargetKey::from_parts(p.targetInfo.adapterId, p.targetInfo.id) == d.key)
    }) {
        return Ok(false);
    }
    let (all, modes) = query_display_config_raw(QDC_ALL_PATHS)?;
    let missing = missing_retained(before, &all);
    if missing.is_empty() {
        return Ok(false);
    }
    if !repair {
        bail!("原显示器未全部激活 / Previous outputs not all active: {missing:?}");
    }
    let plan = build_restore_dropped_paths(&all, &missing, keep_active).ok_or_else(|| {
        anyhow!("无法同时恢复原显示器 / Cannot restore all previous outputs together: {missing:?}")
    })?;
    let rc = ccd::set_display_config(
        Some(&plan),
        (!modes.is_empty()).then_some(modes.as_slice()),
        SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES,
    );
    if rc != ERROR_SUCCESS.0 as i32 {
        bail!("Restore previous outputs: SetDisplayConfig={rc}");
    }
    Ok(true) // requested, not yet observed
}

pub(super) fn confirm_retained_outputs(before: &[RetainedOutput]) -> Result<()> {
    let deadline = Instant::now() + Duration::from_millis(400);
    loop {
        match update_retained_outputs(before, false, &[]) {
            Ok(_) => return Ok(()),
            Err(e) if Instant::now() >= deadline => return Err(e),
            Err(_) => thread::sleep(Duration::from_millis(80)),
        }
    }
}

pub(super) fn repair_and_confirm(before: &[RetainedOutput]) -> Result<()> {
    update_retained_outputs(before, true, &[])?;
    confirm_retained_outputs(before)
}

pub(crate) fn list_active_paths_result() -> Result<Vec<ActivePath>> {
    Ok(active_path_snapshot()?.0)
}

pub(crate) fn active_path_snapshot() -> Result<(Vec<ActivePath>, bool)> {
    let (paths, _) = query_display_config_raw(QDC_ONLY_ACTIVE_PATHS | QDC_VIRTUAL_MODE_AWARE)?;
    // An unnamed CCD path must still count when deciding that the desktop is empty.
    let has_output = paths.iter().any(|p| !crate::privacy::is_headless_placeholder_path(p));
    Ok((named_active_paths(&paths), has_output))
}

fn named_active_paths(paths: &[DISPLAYCONFIG_PATH_INFO]) -> Vec<ActivePath> {
    paths
        .iter()
        .filter_map(|p| {
            Some(ActivePath {
                device_name: crate::ccd::source_device_name(p)?,
                placeholder: crate::privacy::is_headless_placeholder_path(p),
                source_adapter_luid: p.sourceInfo.adapterId,
                adapter_luid: p.targetInfo.adapterId,
                source_id: p.sourceInfo.id,
                target_id: p.targetInfo.id,
            })
        })
        .collect()
}

pub(crate) fn list_active_paths() -> Vec<ActivePath> {
    list_active_paths_result().unwrap_or_default()
}

pub(super) fn attaching_device_names_for(
    targets: &[TargetKey],
    active_paths: &[ActivePath],
) -> Vec<String> {
    if targets.is_empty() {
        return Vec::new();
    }
    let mut names = Vec::new();
    for path in active_paths {
        let key = TargetKey::from_path(path);
        if targets.contains(&key)
            && !names
                .iter()
                .any(|n: &String| n.eq_ignore_ascii_case(&path.device_name))
        {
            names.push(path.device_name.clone());
        }
    }
    names
}

/// Turns off the screens that came on with the new display (`keep_*`) but were
/// off `before`: Windows gives a new monitor combination its default "extend
/// all", which also lights up screens the user turned off (ROG's own panel).
/// Preserves the pre-attach primary monitor and physical screen positions in the
/// same `SetDisplayConfig` call and saves the clean layout to Windows' database.
pub(crate) fn turn_off_woken_flags(persist_topology: bool) -> SET_DISPLAY_CONFIG_FLAGS {
    let base = SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES;
    if persist_topology {
        base | SDC_SAVE_TO_DATABASE
    } else {
        base
    }
}

pub(super) fn turn_off_woken(
    before: &[BeforeDisplay],
    keep_luid: LUID,
    keep_target: u32,
    persist_topology: bool,
) -> bool {
    let find_before = |luid: LUID, id: u32| {
        before
            .iter()
            .find(|b| same_luid(b.path.adapter_luid, luid) && b.path.target_id == id)
    };
    let was_on = |luid: LUID, id: u32| find_before(luid, id).is_some();
    let woken = |luid: LUID, id: u32| {
        !(same_luid(luid, keep_luid) && id == keep_target) && !was_on(luid, id)
    };
    unsafe {
        let Ok((mut paths, mut modes)) = crate::ccd::query_active_config() else {
            return false;
        };
        // None of the screens from before is on (or there was none): the
        // screens changed some other way, leave them.
        if !paths
            .iter()
            .any(|p| was_on(p.targetInfo.adapterId, p.targetInfo.id))
        {
            return false;
        }
        let names: Vec<String> = list_active_paths()
            .into_iter()
            .filter(|a| woken(a.adapter_luid, a.target_id))
            .map(|a| a.device_name)
            .collect();
        let mut count = 0;
        for p in &mut paths {
            if woken(p.targetInfo.adapterId, p.targetInfo.id) {
                p.flags &= !DISPLAYCONFIG_PATH_ACTIVE;
                p.sourceInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
                p.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
                count += 1;
            }
        }
        if count == 0 {
            return false;
        }

        // Restore pre-attach source positions (especially primary at (0, 0))
        // and place the new virtual display flush on the right edge so Windows
        // does not arbitrarily promote a woken or virtual display to primary.
        let orig_modes = modes.clone();
        let mut restored_positions = false;
        let mut planned_sources: Vec<(usize, RECT)> = Vec::new();
        let mut keep_src_idx: Option<usize> = None;
        for p in &paths {
            if (p.flags & DISPLAYCONFIG_PATH_ACTIVE) == 0 {
                continue;
            }
            let src_idx = p.sourceInfo.Anonymous.modeInfoIdx as usize;
            if src_idx >= modes.len()
                || modes[src_idx].infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
            {
                continue;
            }
            if same_luid(p.targetInfo.adapterId, keep_luid) && p.targetInfo.id == keep_target {
                keep_src_idx = Some(src_idx);
                continue;
            }
            if planned_sources.iter().any(|(idx, _)| *idx == src_idx) {
                continue;
            }
            let sm = modes[src_idx].Anonymous.sourceMode;
            let pos = find_before(p.targetInfo.adapterId, p.targetInfo.id)
                .and_then(|b| b.mode)
                .map(|m| POINTL {
                    x: m.rect.left,
                    y: m.rect.top,
                })
                .unwrap_or(sm.position);
            planned_sources.push((
                src_idx,
                RECT {
                    left: pos.x,
                    top: pos.y,
                    right: pos.x + sm.width as i32,
                    bottom: pos.y + sm.height as i32,
                },
            ));
        }
        let has_primary = planned_sources
            .iter()
            .filter(|(_, r)| r.left == 0 && r.top == 0)
            .count()
            == 1;
        let no_overlaps = !planned_sources.iter().enumerate().any(|(i, (_, a))| {
            planned_sources[i + 1..]
                .iter()
                .any(|(_, b)| rects_overlap(*a, *b))
        });
        if has_primary && no_overlaps {
            for (src_idx, r) in &planned_sources {
                modes[*src_idx].Anonymous.sourceMode.position = POINTL {
                    x: r.left,
                    y: r.top,
                };
            }
            if let Some(kidx) = keep_src_idx
                && !planned_sources.iter().any(|(idx, _)| *idx == kidx)
            {
                let max_right = planned_sources.iter().map(|(_, r)| r.right).max().unwrap_or(0);
                modes[kidx].Anonymous.sourceMode.position = POINTL {
                    x: max_right,
                    y: 0,
                };
            }
            restored_positions = true;
        }

        let sdc_flags = turn_off_woken_flags(persist_topology);
        let mut rc = ccd::set_display_config(Some(&paths), Some(&modes), sdc_flags);
        if rc != ERROR_SUCCESS.0 as i32 && restored_positions {
            log!(
                "vdisplay: position-preserving turn_off_woken returned {rc}; retrying with default positions"
            );
            rc = ccd::set_display_config(Some(&paths), Some(&orig_modes), sdc_flags);
        }
        if rc == ERROR_SUCCESS.0 as i32 {
            log!(
                "vdisplay: turned {} back off ({count} screen(s) Windows switched on with the new display)",
                names.join(", ")
            );
        } else {
            log!(
                "vdisplay: turning {} back off failed: SetDisplayConfig returned {rc}",
                names.join(", ")
            );
        }
        true
    }
}

fn find_target_path(adapter_luid: LUID, target_id: u32) -> Option<ActivePath> {
    list_active_paths()
        .into_iter()
        .find(|p| same_luid(p.adapter_luid, adapter_luid) && p.target_id == target_id)
}

pub(super) fn independent_target_path(adapter_luid: LUID, target_id: u32) -> Option<ActivePath> {
    let paths = list_active_paths_result().ok()?;
    independent_path(&paths, TargetKey::from_parts(adapter_luid, target_id)).cloned()
}

pub(super) fn independent_path(paths: &[ActivePath], key: TargetKey) -> Option<&ActivePath> {
    let p = paths.iter().find(|p| TargetKey::from_path(p) == key)?;
    let shared = paths.iter().any(|o| {
        TargetKey::from_path(o) != key
            && ((same_luid(o.source_adapter_luid, p.source_adapter_luid)
                && o.source_id == p.source_id)
                || o.device_name.eq_ignore_ascii_case(&p.device_name))
    });
    (!shared).then_some(p)
}

pub(super) fn wait_for_target_path(
    adapter_luid: LUID,
    target_id: u32,
    timeout: Duration,
) -> Option<ActivePath> {
    let deadline = Instant::now() + timeout;
    let mut last_ping = Instant::now();
    while Instant::now() < deadline {
        if let Some(p) = find_target_path(adapter_luid, target_id) {
            return Some(p);
        }
        if last_ping.elapsed() >= Duration::from_millis(500) {
            let _ = sudo_ping();
            last_ping = Instant::now();
        }
        thread::sleep(Duration::from_millis(50));
    }
    find_target_path(adapter_luid, target_id)
}

pub(super) fn wait_for_extended_path(
    adapter_luid: LUID,
    target_id: u32,
    timeout: Duration,
) -> Option<ActivePath> {
    let deadline = Instant::now() + timeout;
    let mut last_ping = Instant::now();
    while Instant::now() < deadline {
        if let Some(p) = independent_target_path(adapter_luid, target_id)
            && query_display_mode(&p.device_name).is_some()
        {
            return Some(p);
        }
        if last_ping.elapsed() >= Duration::from_millis(500) {
            let _ = sudo_ping();
            last_ping = Instant::now();
        }
        thread::sleep(Duration::from_millis(50));
    }
    independent_target_path(adapter_luid, target_id)
        .filter(|p| query_display_mode(&p.device_name).is_some())
}

pub(super) fn confirm_path_removed(item: &VirtualDisplayInfo) -> Result<()> {
    confirm_target_removed(item.adapter_luid, item.target_id)
}

pub(super) fn confirm_target_removed(adapter: LUID, target: u32) -> Result<()> {
    wait_path_removed_with_ping(
        Duration::from_millis(1500),
        || {
            let (paths, _) = query_display_config_raw(QDC_ONLY_ACTIVE_PATHS | QDC_VIRTUAL_MODE_AWARE)?;
            Ok(raw_target_present(&paths, adapter, target))
        },
        || {
            let _ = sudo_ping();
        },
    )
}

pub(super) fn raw_target_present(paths: &[DISPLAYCONFIG_PATH_INFO], luid: LUID, id: u32) -> bool {
    paths
        .iter()
        .any(|p| p.targetInfo.id == id && same_luid(p.targetInfo.adapterId, luid))
}

#[cfg(test)]
pub(super) fn wait_path_removed(timeout: Duration, present: impl FnMut() -> Result<bool>) -> Result<()> {
    wait_path_removed_with_ping(timeout, present, || {})
}

pub(super) fn wait_path_removed_with_ping(
    timeout: Duration,
    mut present: impl FnMut() -> Result<bool>,
    mut ping: impl FnMut(),
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let mut last_ping = Instant::now();
    loop {
        let observed = present();
        if matches!(observed, Ok(false)) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            observed.context("无法确认虚拟屏是否关闭 / Could not query the active display topology")?;
            bail!("Windows 仍显示此虚拟屏处于活动状态 / Display is still active");
        }
        if last_ping.elapsed() >= Duration::from_millis(500) {
            ping();
            last_ping = Instant::now();
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct DisplayModeInfo {
    pub(crate) rect: RECT,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) hz: u32,
}

fn refresh_matches(observed: u32, wanted: u32) -> bool {
    observed > 1
        && (observed == wanted
            || u32::from(crate::monitors::normalize_refresh_hz(observed)) == wanted)
}

pub(super) fn require_attached_mode(
    actual: Option<DisplayModeInfo>,
    w: u16,
    h: u16,
    hz: u16,
) -> Result<DisplayModeInfo> {
    let m = actual.ok_or_else(|| anyhow!("无法读取虚拟屏的实际模式（请求 {w}×{h}@{hz} Hz）"))?;
    if m.width != u32::from(w) || m.height != u32::from(h) || !refresh_matches(m.hz, u32::from(hz)) {
        bail!(
            "虚拟屏模式未生效：请求 {w}×{h}@{hz} Hz，Windows 实际为 {}×{}@{} Hz",
            m.width,
            m.height,
            m.hz
        );
    }
    Ok(m)
}

pub(crate) fn active_mode_matches(name: &str, spec: crate::proto::VdisplaySpec) -> bool {
    require_attached_mode(query_display_mode(name), spec.width, spec.height, spec.hz).is_ok()
}

fn rects_overlap(a: RECT, b: RECT) -> bool {
    a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
}

pub(super) fn query_display_mode(device_name: &str) -> Option<DisplayModeInfo> {
    let mut dm = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let wide = HSTRING::from(device_name);
    let ok = unsafe { EnumDisplaySettingsW(&wide, ENUM_CURRENT_SETTINGS, &mut dm) }.as_bool();
    if !ok || dm.dmPelsWidth == 0 || dm.dmPelsHeight == 0 {
        return None;
    }
    let pos = unsafe { dm.Anonymous1.Anonymous2.dmPosition };
    Some(DisplayModeInfo {
        rect: RECT {
            left: pos.x,
            top: pos.y,
            right: pos.x + dm.dmPelsWidth as i32,
            bottom: pos.y + dm.dmPelsHeight as i32,
        },
        width: dm.dmPelsWidth,
        height: dm.dmPelsHeight,
        hz: dm.dmDisplayFrequency,
    })
}

/// Collects currently attached non-virtual-target displays, deduplicated by GDI
/// device name (preferring targets that were active before attach).
pub(super) fn collect_other_displays(
    before: &[(TargetKey, RECT)],
    exclude_key: TargetKey,
    exclude_name: &str,
) -> Vec<(TargetKey, String, RECT)> {
    let mut others: Vec<(TargetKey, String, RECT)> = Vec::new();
    for p in list_active_paths() {
        let key = TargetKey::from_path(&p);
        if key == exclude_key || p.device_name.eq_ignore_ascii_case(exclude_name) {
            continue;
        }
        let Some(m) = query_display_mode(&p.device_name) else {
            continue;
        };
        if let Some(existing) = others
            .iter_mut()
            .find(|(_, name, _)| name.eq_ignore_ascii_case(&p.device_name))
        {
            let existing_known = before.iter().any(|(bk, _)| *bk == existing.0);
            let cur_known = before.iter().any(|(bk, _)| *bk == key);
            if !existing_known && cur_known {
                *existing = (key, p.device_name, m.rect);
            }
            continue;
        }
        others.push((key, p.device_name, m.rect));
    }
    others
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DisplayMove {
    pub(crate) device_name: String,
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) set_primary: bool,
    pub(crate) restore_size: Option<(u32, u32)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VirtualDisplayChange {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) set_primary: bool,
    pub(crate) apply_mode: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct LayoutPlan {
    pub(crate) other_moves: Vec<DisplayMove>,
    pub(crate) vdisp_change: Option<VirtualDisplayChange>,
}

impl LayoutPlan {
    pub(crate) fn is_empty(&self) -> bool {
        self.other_moves.is_empty() && self.vdisp_change.is_none()
    }
}

/// Computes the minimal atomic display layout adjustment needed after attaching
/// a virtual display:
/// - Restores pre-attach physical display coordinates and primary `(0, 0)` if
///   Windows topology/clone switching moved them (and the restored layout is
///   still non-overlapping with a unique primary).
/// - Moves the virtual display flush to the rightmost edge when it would
///   overlap another display, steal `(0, 0)` from existing displays, shift the
///   virtual desktop origin further negative, or become disconnected after
///   restoring pre-attach physical displays.
/// - Preserves valid positive/remembered placements when no mode change or
///   reposition is needed.
pub(crate) fn plan_display_layout(
    before: &[(TargetKey, RECT)],
    current_others: &[(TargetKey, String, RECT)],
    vdisp_mode: Option<DisplayModeInfo>,
    wanted_w: u32,
    wanted_h: u32,
    wanted_hz: u32,
) -> LayoutPlan {
    let before_primary_present = before.iter().any(|(bk, br)| {
        br.left == 0
            && br.top == 0
            && current_others.iter().any(|(ck, _, _)| ck == bk)
    });

    let mut planned_others: Vec<(String, RECT, RECT)> = current_others
        .iter()
        .map(|(k, name, cur)| {
            let target = if before_primary_present
                && let Some((_, br)) = before.iter().find(|(bk, _)| bk == k)
                && br.right > br.left
                && br.bottom > br.top
            {
                *br
            } else {
                *cur
            };
            (name.clone(), *cur, target)
        })
        .collect();

    if before_primary_present {
        let primary_count = planned_others
            .iter()
            .filter(|(_, _, t)| t.left == 0 && t.top == 0)
            .count();
        let has_overlap = planned_others.iter().enumerate().any(|(i, (_, _, a))| {
            planned_others[i + 1..].iter().any(|(_, _, b)| rects_overlap(*a, *b))
        });
        if primary_count != 1 || has_overlap {
            for (_, cur, target) in &mut planned_others {
                *target = *cur;
            }
        }
    }

    let other_moves: Vec<DisplayMove> = planned_others
        .iter()
        .filter_map(|(name, cur, target)| {
            let cur_w = cur.right - cur.left;
            let cur_h = cur.bottom - cur.top;
            let tgt_w = target.right - target.left;
            let tgt_h = target.bottom - target.top;
            let size_drifted = tgt_w > 0 && tgt_h > 0 && (cur_w != tgt_w || cur_h != tgt_h);
            let pos_drifted = cur.left != target.left || cur.top != target.top;
            if !pos_drifted && !size_drifted {
                return None;
            }
            Some(DisplayMove {
                device_name: name.clone(),
                x: target.left,
                y: target.top,
                set_primary: target.left == 0 && target.top == 0,
                restore_size: size_drifted.then_some((tgt_w as u32, tgt_h as u32)),
            })
        })
        .collect();

    let mode_mismatch = vdisp_mode.is_none_or(|m| {
        m.width != wanted_w || m.height != wanted_h || !refresh_matches(m.hz, wanted_hz)
    });

    let vdisp_change = if planned_others.is_empty() {
        let needs_reposition = vdisp_mode.is_none_or(|m| m.rect.left != 0 || m.rect.top != 0);
        if mode_mismatch || needs_reposition {
            Some(VirtualDisplayChange {
                x: 0,
                y: 0,
                set_primary: needs_reposition,
                apply_mode: mode_mismatch,
            })
        } else {
            None
        }
    } else {
        let min_left = planned_others.iter().map(|(_, _, t)| t.left).min().unwrap_or(0);
        let min_top = planned_others.iter().map(|(_, _, t)| t.top).min().unwrap_or(0);
        let max_right = planned_others.iter().map(|(_, _, t)| t.right).max().unwrap_or(0);
        let candidate_rect = vdisp_mode.map(|m| RECT {
            left: m.rect.left,
            top: m.rect.top,
            right: m.rect.left + wanted_w as i32,
            bottom: m.rect.top + wanted_h as i32,
        });
        let needs_reposition = match candidate_rect {
            None => true,
            Some(r) => {
                !other_moves.is_empty()
                    || (r.left == 0 && r.top == 0)
                    || r.left < min_left
                    || r.top < min_top
                    || planned_others.iter().any(|(_, _, t)| rects_overlap(r, *t))
            }
        };
        if mode_mismatch || needs_reposition {
            let (x, y) = if needs_reposition {
                (max_right, 0)
            } else {
                let m = vdisp_mode.unwrap();
                (m.rect.left, m.rect.top)
            };
            Some(VirtualDisplayChange {
                x,
                y,
                set_primary: false,
                apply_mode: mode_mismatch,
            })
        } else {
            None
        }
    };

    LayoutPlan {
        other_moves,
        vdisp_change,
    }
}

fn stage_and_commit_layout(
    vdisp_name: &str,
    w: u32,
    h: u32,
    hz: u32,
    plan: &LayoutPlan,
    include_hz: bool,
) -> std::result::Result<(), String> {
    // Win32 ChangeDisplaySettingsExW requires CDS_NORESET to be paired with CDS_UPDATEREGISTRY,
    // and staging the new primary (0, 0) first with explicit width/height avoids DISP_CHANGE_FAILED
    // on displays that were just re-activated via SetDisplayConfig without updating the GDI registry.
    let base_flags = CDS_UPDATEREGISTRY | CDS_NORESET;
    let mut ordered_moves: Vec<&DisplayMove> = plan.other_moves.iter().collect();
    ordered_moves.sort_by_key(|m| !m.set_primary);

    for mv in ordered_moves {
        let wide = HSTRING::from(mv.device_name.as_str());
        let mut dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        if !unsafe { EnumDisplaySettingsW(&wide, ENUM_CURRENT_SETTINGS, &mut dm) }.as_bool() {
            return Err(format!("EnumDisplaySettingsW({}) failed", mv.device_name));
        }
        dm.dmSize = size_of::<DEVMODEW>() as u16;
        if let Some((rw, rh)) = mv.restore_size {
            dm.dmFields = DM_POSITION | DM_PELSWIDTH | DM_PELSHEIGHT;
            dm.dmPelsWidth = rw;
            dm.dmPelsHeight = rh;
        } else if dm.dmPelsWidth > 0 && dm.dmPelsHeight > 0 {
            dm.dmFields = DM_POSITION | DM_PELSWIDTH | DM_PELSHEIGHT;
        } else {
            dm.dmFields = DM_POSITION;
        }
        dm.Anonymous1.Anonymous2.dmPosition = POINTL { x: mv.x, y: mv.y };
        let mut flags = base_flags;
        if mv.set_primary {
            flags |= CDS_SET_PRIMARY;
        }
        let r = unsafe { ChangeDisplaySettingsExW(&wide, Some(&dm), None, flags, None) };
        if r != DISP_CHANGE_SUCCESSFUL {
            return Err(format!(
                "stage {} at ({}, {}) failed: {r:?}",
                mv.device_name, mv.x, mv.y
            ));
        }
    }

    if let Some(vc) = &plan.vdisp_change {
        let wide = HSTRING::from(vdisp_name);
        let mut dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let _ = unsafe { EnumDisplaySettingsW(&wide, ENUM_CURRENT_SETTINGS, &mut dm) };
        dm.dmSize = size_of::<DEVMODEW>() as u16;
        if vc.apply_mode {
            dm.dmFields = if include_hz {
                DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY | DM_POSITION
            } else {
                DM_PELSWIDTH | DM_PELSHEIGHT | DM_POSITION
            };
            dm.dmPelsWidth = w;
            dm.dmPelsHeight = h;
            dm.dmDisplayFrequency = hz;
        } else if dm.dmPelsWidth > 0 && dm.dmPelsHeight > 0 {
            dm.dmFields = DM_POSITION | DM_PELSWIDTH | DM_PELSHEIGHT;
        } else {
            dm.dmFields = DM_POSITION;
        }
        dm.Anonymous1.Anonymous2.dmPosition = POINTL { x: vc.x, y: vc.y };
        let mut flags = base_flags;
        if vc.set_primary {
            flags |= CDS_SET_PRIMARY;
        }
        let r = unsafe { ChangeDisplaySettingsExW(&wide, Some(&dm), None, flags, None) };
        if r != DISP_CHANGE_SUCCESSFUL {
            return Err(format!("stage {vdisp_name} at ({}, {}) failed: {r:?}", vc.x, vc.y));
        }
    }

    let commit = unsafe { ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_TYPE(0), None) };
    if commit != DISP_CHANGE_SUCCESSFUL {
        return Err(format!("commit ChangeDisplaySettingsExW failed: {commit:?}"));
    }
    Ok(())
}

pub(crate) fn patch_ccd_modes_for_layout(
    paths: &mut [DISPLAYCONFIG_PATH_INFO],
    modes: &mut [DISPLAYCONFIG_MODE_INFO],
    path_names: &[String],
    vdisp_name: &str,
    w: u32,
    h: u32,
    plan: &LayoutPlan,
) -> bool {
    let mut touched = false;
    let apply_for_name = |paths: &mut [DISPLAYCONFIG_PATH_INFO],
                          modes: &mut [DISPLAYCONFIG_MODE_INFO],
                          dev: &str,
                          x: i32,
                          y: i32,
                          size: Option<(u32, u32)>|
     -> bool {
        let mut hit = false;
        for (p, name) in paths.iter_mut().zip(path_names.iter()) {
            if !name.eq_ignore_ascii_case(dev) {
                continue;
            }
            let src_idx = unsafe { p.sourceInfo.Anonymous.modeInfoIdx } as usize;
            if src_idx >= modes.len()
                || modes[src_idx].infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
            {
                continue;
            }
            modes[src_idx].Anonymous.sourceMode.position = POINTL { x, y };
            if let Some((rw, rh)) = size {
                modes[src_idx].Anonymous.sourceMode.width = rw;
                modes[src_idx].Anonymous.sourceMode.height = rh;
                p.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
            }
            hit = true;
        }
        hit
    };

    for mv in &plan.other_moves {
        if apply_for_name(paths, modes, &mv.device_name, mv.x, mv.y, mv.restore_size) {
            touched = true;
        }
    }
    if let Some(vc) = &plan.vdisp_change {
        let size = vc.apply_mode.then_some((w, h));
        if apply_for_name(paths, modes, vdisp_name, vc.x, vc.y, size) {
            touched = true;
        }
    }
    touched
}

fn apply_layout_via_ccd(
    vdisp_name: &str,
    w: u32,
    h: u32,
    hz: u32,
    plan: &LayoutPlan,
    persist_topology: bool,
) -> Result<()> {
    let (mut paths, mut modes) = query_display_config_raw(QDC_ONLY_ACTIVE_PATHS)?;
    let path_names: Vec<_> = paths
        .iter()
        .map(|p| crate::ccd::source_device_name(p).unwrap_or_default())
        .collect();
    if !patch_ccd_modes_for_layout(&mut paths, &mut modes, &path_names, vdisp_name, w, h, plan) {
        bail!("SetDisplayConfig layout patch matched no active displays");
    }
    let flags = turn_off_woken_flags(persist_topology);
    let rc = ccd::set_display_config(Some(&paths), Some(&modes), flags);
    if rc != ERROR_SUCCESS.0 as i32 {
        bail!("SetDisplayConfig layout commit failed: {rc}");
    }
    if plan.vdisp_change.as_ref().is_some_and(|v| v.apply_mode) && hz > 0 {
        let wide = HSTRING::from(vdisp_name);
        let mut dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        if unsafe { EnumDisplaySettingsW(&wide, ENUM_CURRENT_SETTINGS, &mut dm) }.as_bool()
            && dm.dmDisplayFrequency != hz
        {
            dm.dmSize = size_of::<DEVMODEW>() as u16;
            dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
            dm.dmPelsWidth = w;
            dm.dmPelsHeight = h;
            dm.dmDisplayFrequency = hz;
            let f = if persist_topology {
                CDS_UPDATEREGISTRY
            } else {
                CDS_TYPE(0)
            };
            let r = unsafe { ChangeDisplaySettingsExW(&wide, Some(&dm), None, f, None) };
            if r != DISP_CHANGE_SUCCESSFUL {
                log!(
                    "vdisplay: post-CCD refresh rate set {w}x{h}@{hz} on {vdisp_name} returned {r:?}"
                );
            }
        }
    }
    Ok(())
}

pub(super) fn apply_layout_plan(
    vdisp_name: &str,
    w: u32,
    h: u32,
    hz: u32,
    plan: &LayoutPlan,
    persist_topology: bool,
) -> Result<()> {
    if !persist_topology {
        return apply_layout_via_ccd(vdisp_name, w, h, hz, plan, false);
    }
    let gdi_res = match stage_and_commit_layout(vdisp_name, w, h, hz, plan, true) {
        Ok(()) => Ok(()),
        Err(first_err) if plan.vdisp_change.as_ref().is_some_and(|v| v.apply_mode) => {
            stage_and_commit_layout(vdisp_name, w, h, hz, plan, false).map_err(|retry_err| {
                format!(
                    "ChangeDisplaySettingsExW({vdisp_name} {w}x{h}@{hz}) failed: {first_err}; retry: {retry_err}"
                )
            })
        }
        Err(first_err) => Err(format!("ChangeDisplaySettingsExW({vdisp_name}) failed: {first_err}")),
    };
    match gdi_res {
        Ok(()) => Ok(()),
        Err(gdi_err) => {
            log!("vdisplay: {gdi_err}; falling back to atomic SetDisplayConfig layout commit");
            apply_layout_via_ccd(vdisp_name, w, h, hz, plan, true)
                .with_context(|| format!("{gdi_err}; CCD fallback also failed"))
        }
    }
}

/// Returns `(device_name, target_hz)` for pre-attach displays whose actual
/// refresh rate drifted (for example `180Hz -> 60Hz` or `180Hz -> 120Hz`) when
/// Windows CCD loaded a cached topology for the newly added virtual display.
pub(crate) fn plan_other_hz_restores(
    before: &[(TargetKey, u32)],
    current_others: &[(TargetKey, String, u32)],
) -> Vec<(String, u32)> {
    let mut restores = Vec::new();
    for (key, name, cur_hz) in current_others {
        let Some(&(_, before_hz)) = before.iter().find(|(bk, _)| bk == key) else {
            continue;
        };
        if before_hz <= 1 {
            continue;
        }
        let same = *cur_hz == before_hz
            || (*cur_hz > 1
                && crate::monitors::normalize_refresh_hz(*cur_hz)
                    == crate::monitors::normalize_refresh_hz(before_hz));
        if !same {
            restores.push((name.clone(), before_hz));
        }
    }
    restores
}

pub(super) fn restore_other_display_hz(
    before: &[BeforeDisplay],
    exclude_key: TargetKey,
    exclude_name: &str,
    persist_topology: bool,
) -> bool {
    let before_hz: Vec<(TargetKey, u32)> = before
        .iter()
        .filter_map(|b| b.mode.map(|m| (TargetKey::from_path(&b.path), m.hz)))
        .collect();
    if before_hz.is_empty() {
        return false;
    }
    let mut current_others: Vec<(TargetKey, String, u32)> = Vec::new();
    for p in list_active_paths() {
        let key = TargetKey::from_path(&p);
        if key == exclude_key || p.device_name.eq_ignore_ascii_case(exclude_name) {
            continue;
        }
        let Some(m) = query_display_mode(&p.device_name) else {
            continue;
        };
        if current_others
            .iter()
            .any(|(_, name, _)| name.eq_ignore_ascii_case(&p.device_name))
        {
            continue;
        }
        current_others.push((key, p.device_name, m.hz));
    }
    let restores = plan_other_hz_restores(&before_hz, &current_others);
    if restores.is_empty() {
        return false;
    }
    let flags = if persist_topology {
        CDS_UPDATEREGISTRY
    } else {
        CDS_TYPE(0)
    };
    let mut changed = false;
    for (dev_name, target_hz) in restores {
        let wide = HSTRING::from(dev_name.as_str());
        let mut dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        if !unsafe { EnumDisplaySettingsW(&wide, ENUM_CURRENT_SETTINGS, &mut dm) }.as_bool() {
            continue;
        }
        let prev_hz = dm.dmDisplayFrequency;
        dm.dmSize = size_of::<DEVMODEW>() as u16;
        dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
        dm.dmDisplayFrequency = target_hz;
        let r = unsafe { ChangeDisplaySettingsExW(&wide, Some(&dm), None, flags, None) };
        if r == DISP_CHANGE_SUCCESSFUL {
            log!(
                "vdisplay: restored pre-attach refresh rate on {dev_name}: {prev_hz}Hz -> {target_hz}Hz"
            );
            changed = true;
        } else {
            log!(
                "vdisplay: restoring pre-attach refresh rate {target_hz}Hz on {dev_name} (was {prev_hz}Hz) returned {r:?}"
            );
        }
    }
    changed
}
