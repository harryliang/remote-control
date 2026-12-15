use super::*;
use super::recovery::structs_from_hex;

#[test]
fn issue11_only_an_unchanged_screen_can_resume_after_privacy_preflight_refusal() {
    let key = std::env::temp_dir().join(iroh::SecretKey::generate().public().to_string()).join("device.key");
    let p = PrivacyController::new(key, false, None);
    let err = p.enable("owner", "test", None, PrivacyRequest::Manual, || panic!("must not mutate")).unwrap_err();
    let fence = crate::video_tx::OutputFence::default();
    let screen = crate::proto::MonitorDesc { id: "monitor-a".into(), name: "DISPLAY1".into(), ..Default::default() };
    let swapped = crate::proto::MonitorDesc { id: "monitor-b".into(), ..screen.clone() };
    assert!(fence.block());
    let blocked = fence.generation();
    let same = || Some(screen.clone());
    p.resume_failed_enable(&anyhow!("rollback"), &fence, blocked, &screen, same);
    p.resume_failed_enable(&err, &fence, blocked, &screen, || None);
    p.resume_failed_enable(&err, &fence, blocked, &screen, || Some(swapped));
    for id in ["", screen.name.as_str()] {
        let unstable = crate::proto::MonitorDesc { id: id.into(), ..screen.clone() };
        p.resume_failed_enable(&err, &fence, blocked, &unstable, || Some(unstable.clone()));
    }
    assert_eq!(fence.generation(), blocked);
    p.resume_failed_enable(&err, &fence, blocked, &screen, same);
    assert!(fence.permits(blocked + 1));
    assert!(fence.block());
    p.resume_failed_enable(&err, &fence, blocked, &screen, same);
    *p.inner.recovery.lock().unwrap() = Some(PendingRestore {
        owner: None, target: None, lock_first: true, keep_extra: None,
    });
    p.resume_failed_enable(&err, &fence, blocked + 2, &screen, same);
    assert_eq!(fence.generation(), blocked + 2);
}

#[test]
fn private_primary_previous_source_retires_after_exact_capture_binds_or_session_ends() {
    let bound = Arc::new(AtomicBool::new(false));
    let ticket = ("A".to_string(), Arc::downgrade(&bound));
    assert_eq!(pending_source(Some(&ticket)), Some("A"));
    bound.store(true, Ordering::Release);
    assert_eq!(pending_source(Some(&ticket)), None);
    let next = Arc::new(AtomicBool::new(false));
    let second = ("B".to_string(), Arc::downgrade(&next));
    assert_eq!(pending_source(Some(&second)), Some("B"));
    drop(next);
    assert_eq!(pending_source(Some(&second)), None);
}

#[test]
fn issue34_private_grant_only_accepts_a_distinct_screen_for_its_live_owner() {
    let ok = private_sibling_allowed;
    assert!(ok(true, "owner", "owner", "screen-a", "screen-b", "grant", "grant", true));
    assert!(!ok(true, "owner", "visitor", "screen-a", "screen-b", "grant", "grant", true));
    assert!(!ok(false, "owner", "owner", "screen-a", "screen-b", "grant", "grant", true));
    assert!(!ok(true, "owner", "owner", "screen-a", "SCREEN-A", "grant", "grant", true));
    assert!(!ok(true, "owner", "owner", "screen-a", "screen-b", "grant", "old", true));
    assert!(!ok(true, "owner", "owner", "screen-a", "screen-b", "grant", "grant", false));
    let p = PrivacyController::new(PathBuf::from("private-popout-test.key"), false, None);
    assert!(p.admit_detached("owner", "screen-b", Some("stale"), |_| panic!("must not register")).is_err());
    let guard = p.inner.op_lock.lock().unwrap();
    assert!(p.admit_detached("owner", "screen-b", None, |_| panic!("transition")).is_err());
    drop(guard);
    p.admit_detached("owner", "screen-b", None, |private| assert!(private.is_none())).unwrap();
}

#[test]
fn restore_recovery_preserves_owner_and_retries_verified_headless_marker() {
    let dir = std::env::temp_dir().join(format!("rc-restore-test-{}", iroh::SecretKey::generate().public()));
    std::fs::create_dir(&dir).unwrap();
    let p = PrivacyController::new(dir.join("device.key"), false, None);
    *p.inner.recovery.lock().unwrap() = Some(PendingRestore {
        owner: Some("owner".into()), target: Some("virtual-a".into()), lock_first: false, keep_extra: None,
    });
    assert!(p.is_active());
    assert!(p.recover_local_layout().is_err(), "a missing journal cannot release remote capture");
    assert!(p.is_recovering());
    assert_eq!(p.protected_display().as_deref(), Some("virtual-a"));
    assert!(p.prepare_primary("other", true).is_err());
    assert!(p.prepare_primary("owner", false).is_err());
    assert!(p.admit_with_topology("owner", "virtual-b", None, |_| Ok(()), |_| unreachable!()).is_err());
    assert!(p.prepare_primary("owner", true).is_err()); // missing marker is not a successful restore
    assert!(p.is_active());

    // Synthetic headless snapshot: no CCD call, driver, lock, input hooks or icon restore.
    let marker = RecoveryMarker { version: 1, had_physical: false, created_vdisp_id: None,
        paths_hex: String::new(), modes_hex: String::new(), icon_snap: None,
        boot_id: None, path_device_paths: vec![] };
    std::fs::write(&p.inner.recovery_file, serde_json::to_vec(&marker).unwrap()).unwrap();
    p.recover_local_layout().expect("the local console can complete the journal without the original owner");
    assert!(!p.is_active());
    p.admit_detached("owner", "virtual-b", None, |lease| assert!(lease.is_none())).unwrap();
    assert!(!p.inner.recovery_file.exists());
    std::fs::remove_dir(dir).unwrap();
}

#[test]
fn choose_virtual_spec_clamps_physical_modes() {
    assert_eq!(choose_virtual_spec(2560, 1600, 120), (2560, 1600, 120));
    assert_eq!(choose_virtual_spec(1920, 1080, 60), (1920, 1080, 60));
    assert_eq!(choose_virtual_spec(0, 0, 60), (1920, 1080, 60));
    // Odd / ultra-high physical resolution clamped cleanly to SudoVDA bounds.
    assert_eq!(choose_virtual_spec(5120, 2880, 300), (3840, 2160, 240));
    // Portrait panel preserved cleanly.
    assert_eq!(choose_virtual_spec(1080, 1920, 60), (1080, 1920, 60));
    // Below minimum clamped cleanly.
    assert_eq!(choose_virtual_spec(800, 600, 30), (1280, 720, 60));
}

#[test]
fn issue33_privacy_uses_only_explicit_specs() {
    let auto_spec = VdisplaySpec { width: 1920, height: 1080, hz: 60, dpi_percent: 100 };
    let saved_spec = VdisplaySpec { width: 2560, height: 1440, hz: 120, dpi_percent: 125 };
    let mut hello = VdisplayHello { auto_spec, saved_spec, ..Default::default() };
    for (mode, want) in [(0, None), (1, Some(auto_spec)), (2, Some(saved_spec)),
        (PRIVACY_CUSTOM_ONLY, Some(saved_spec)), (255, None)] {
        hello.auto_mode = mode;
        assert_eq!(preferred_spec(&hello), want);
    }
}

#[test]
fn recovery_marker_structs_round_trip() {
    let mut p = DISPLAYCONFIG_PATH_INFO::default();
    p.flags = DISPLAYCONFIG_PATH_ACTIVE;
    p.sourceInfo.id = 3;
    p.targetInfo.id = 77;
    let mut m = DISPLAYCONFIG_MODE_INFO::default();
    m.infoType = DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE;
    m.id = 3;
    let marker = RecoveryMarker {
        version: 1,
        had_physical: true,
        created_vdisp_id: Some("uuid-1".into()),
        paths_hex: structs_to_hex(&[p]),
        modes_hex: structs_to_hex(&[m]),
        icon_snap: Some(vec![("Google Chrome.lnk".into(), 26, 180)]),
        boot_id: Some(9), path_device_paths: vec![Some("fixture-monitor".into())],
    };
    let json = serde_json::to_string(&marker).unwrap();
    let back: RecoveryMarker = serde_json::from_str(&json).unwrap();
    assert_eq!(back, marker);
    // Older recovery markers without `icon_snap` still deserialize cleanly.
    let legacy_json = format!(
        r#"{{"version":1,"had_physical":true,"created_vdisp_id":"uuid-1","paths_hex":"{}","modes_hex":"{}"}}"#,
        marker.paths_hex, marker.modes_hex
    );
    let legacy: RecoveryMarker = serde_json::from_str(&legacy_json).unwrap();
    assert_eq!(legacy.icon_snap, None);
    let paths: Vec<DISPLAYCONFIG_PATH_INFO> = structs_from_hex(&back.paths_hex).unwrap();
    let modes: Vec<DISPLAYCONFIG_MODE_INFO> = structs_from_hex(&back.modes_hex).unwrap();
    assert_eq!(paths.len(), 1);
    assert_eq!(paths[0].targetInfo.id, 77);
    assert_eq!(modes.len(), 1);
    assert_eq!(modes[0].id, 3);
}

#[test]
fn waiting_disconnect_cannot_restore_across_owner_reconnect() {
    // No display, desktop or input API is called. Exercise the same transaction
    // guard used by the timer against a reconnect that holds the operation lock.
    let p = PrivacyController::new(PathBuf::from("stale-disconnect-test.key"), false, None);
    let owner = "stale-disconnect-test";
    *p.inner.state.lock().unwrap() = Some(ActivePrivacy {
        owner_peer_id: owner.into(), target_vdisp_id: "v1".into(), had_physical: true,
        popout_parent: None, handoff: None, created_vdisp_id: None,
        saved_paths: vec![], saved_modes: vec![], icon_snap: None, auto_guard_pause: None,
        input_blocker: None, lock_failed: false,
    });
    assert!(p.current_disconnect(0, owner).is_some());
    let held = p.inner.op_lock.lock().unwrap();
    let waiting = p.clone();
    let timer = thread::spawn(move || waiting.current_disconnect(0, owner).is_some());
    assert!(p.on_peer_connected(owner));
    drop(held);
    assert!(!timer.join().unwrap());
    assert!(p.current_disconnect(1, "different-peer").is_none());
}

#[test]
fn grace_cancellation_matches_owner_only() {
    assert!(should_cancel_grace("peer-a", "peer-a"));
    assert!(!should_cancel_grace("peer-a", "peer-b"));
    assert!(!should_cancel_grace("", ""));
}

#[test]
fn issue31_restore_requires_stability_after_vda_removal() {
    let mut samples = [true, true, true, false, false].into_iter();
    let mut attempts = 0;
    assert!(settle_saved_layout(|| Some(samples.next().unwrap_or(true)), || attempts += 1, || {}));
    assert_eq!(attempts, 1, "the initial briefly-correct layout was not accepted");
    let mut attempts = 0;
    assert!(!settle_saved_layout(|| Some(false), || attempts += 1, || {}));
    assert_eq!(attempts, 1, "no endless topology repairs");
    assert!(!settle_saved_layout(|| None, || panic!("query failure is not evidence of drift"), || {}));
}

fn fixture_signal(adapter: LUID, id: u32) -> DISPLAYCONFIG_MODE_INFO {
    let mut target = DISPLAYCONFIG_MODE_INFO { infoType: DISPLAYCONFIG_MODE_INFO_TYPE_TARGET, adapterId: adapter, id, ..Default::default() };
    target.Anonymous.targetMode.targetVideoSignalInfo.activeSize.cx = 1920;
    target.Anonymous.targetMode.targetVideoSignalInfo.activeSize.cy = 1080;
    target.Anonymous.targetMode.targetVideoSignalInfo.vSyncFreq = DISPLAYCONFIG_RATIONAL { Numerator: 60, Denominator: 1 };
    target
}

#[test]
fn issue31_restore_compares_original_target_and_geometry_not_count() {
    let mut p = DISPLAYCONFIG_PATH_INFO::default();
    p.targetInfo.id = 41;
    p.targetInfo.targetAvailable = true.into();
    p.sourceInfo.Anonymous.modeInfoIdx = 0;
    let mut m = DISPLAYCONFIG_MODE_INFO::default();
    m.infoType = DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE;
    m.Anonymous.sourceMode.width = 1920;
    m.Anonymous.sourceMode.height = 1080;
    let sig = fixture_signal(LUID::default(), 41);
    p.targetInfo.Anonymous.modeInfoIdx = 1;
    let mut q = p; q.targetInfo.id = 42; q.targetInfo.Anonymous.modeInfoIdx = 2;
    assert!(!original_physical_visible(&[p], &[q], &[]));
    assert!(original_physical_visible(&[p], &[p], &[]));
    assert!(!same_saved_layout(&[p], &[m,sig], &[q], &[m,sig]));
    let modes = [m, sig, fixture_signal(LUID::default(), 42)];
    assert!(same_saved_layout(&[p, q], &modes, &[q, p], &modes));
    let mut shifted = m; shifted.Anonymous.sourceMode.position = POINTL { x: 1920, y: 0 };
    assert!(!same_saved_layout(&[p], &[m,sig], &[p], &[shifted,sig]));
    p.targetInfo.refreshRate.Numerator = 60; p.targetInfo.refreshRate.Denominator = 1;
    q = p; q.targetInfo.refreshRate.Numerator = 30;
    assert!(!same_saved_layout(&[p], &[m,sig], &[q], &[m,sig]));
    q.targetInfo.refreshRate.Numerator = 60000; q.targetInfo.refreshRate.Denominator = 1001;
    assert!(same_saved_layout(&[p], &[m,sig], &[q], &[m,sig]));
}

#[test]
fn issue43_visible_recovery_does_not_write_on_reconnect_and_rolls_back_a_failed_apply() {
    use std::cell::Cell;
    for (already_matches, temp, may_restore) in [(true, false, true), (false, false, false), (false, true, false)] {
        let result = recover_visible_layout(already_matches, temp, may_restore,
            |_| panic!("a verified layout or stale reconnect must not write display settings"),
            |_| Some(already_matches), || {});
        assert_eq!(result.is_ok(), already_matches);
    }

    let writes = Cell::new(0);
    assert!(recover_visible_layout(true, true, false, |rollback| {
        assert!(!rollback);
        writes.set(writes.get() + 1);
        Ok(())
    }, |_| Some(true), || {}).is_ok());
    assert_eq!(writes.replace(0), 1, "only retire the matching privacy temporary output");

    assert!(recover_visible_layout(false, false, true,
        |rollback| {
            assert_eq!(rollback, writes.get() == 1);
            writes.set(writes.get() + 1);
            Ok(())
        },
        |rollback| Some(rollback && writes.get() == 2), || {}).is_err());
    assert_eq!(writes.get(), 2, "one strict restore, then restore the pre-attempt mode");

    // Startup recovery with an orphaned temp display and woken/partial physical monitors.
    writes.set(0);
    assert!(recover_visible_layout(false, true, true, |rollback| {
        assert!(!rollback);
        writes.set(writes.get() + 1);
        Ok(())
    }, |_| Some(true), || {}).is_ok());
    assert_eq!(writes.get(), 1);
}

#[test]
fn issue43_rollback_allows_requested_wake_but_not_hotplug() {
    let a = ActiveTargetKey { luid_low: 1, luid_high: 0, target_id: 1 };
    let b = ActiveTargetKey { target_id: 2, ..a };
    let c = ActiveTargetKey { luid_low: 2, ..b };
    assert!(!rollback_covers_targets(&[a, b], &[a], &[]));
    assert!(rollback_covers_targets(&[a, b], &[a], &[a, b]));
    assert!(!rollback_covers_targets(&[a, b, c], &[a], &[a, b]));
}

#[test]
fn issue43_compares_the_active_signal_not_just_desktop_size_and_path_refresh() {
    let mut path = DISPLAYCONFIG_PATH_INFO::default();
    path.targetInfo.targetAvailable = true.into();
    path.targetInfo.id = 41;
    path.sourceInfo.Anonymous.modeInfoIdx = 0;
    path.targetInfo.Anonymous.modeInfoIdx = 1;
    path.targetInfo.refreshRate = DISPLAYCONFIG_RATIONAL { Numerator: 60, Denominator: 1 };
    let mut source = DISPLAYCONFIG_MODE_INFO { infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, ..Default::default() };
    source.Anonymous.sourceMode.width = 1920;
    source.Anonymous.sourceMode.height = 1080;
    let mut target = DISPLAYCONFIG_MODE_INFO { infoType: DISPLAYCONFIG_MODE_INFO_TYPE_TARGET, id: 41, ..Default::default() };
    target.Anonymous.targetMode.targetVideoSignalInfo.activeSize.cx = 1920;
    target.Anonymous.targetMode.targetVideoSignalInfo.activeSize.cy = 1080;
    target.Anonymous.targetMode.targetVideoSignalInfo.vSyncFreq = path.targetInfo.refreshRate;
    let saved = [source, target];
    assert!(check_saved_layout(&[path], &[source], &[path], &saved, &[]).unwrap_err().to_string().contains("saved target signal"));
    assert!(same_saved_layout(&[path], &saved, &[path], &saved));
    target.Anonymous.targetMode.targetVideoSignalInfo.activeSize.cx = 3840;
    target.Anonymous.targetMode.targetVideoSignalInfo.activeSize.cy = 2160;
    assert!(!same_saved_layout(&[path], &saved, &[path], &[source, target]));
    target.Anonymous.targetMode.targetVideoSignalInfo.activeSize = target_signal(&path, &saved).unwrap().activeSize;
    target.Anonymous.targetMode.targetVideoSignalInfo.vSyncFreq.Numerator = 30;
    assert!(!same_saved_layout(&[path], &saved, &[path], &[source, target]));
}

#[test]
fn unlock_restore_runs_whenever_winlogon_restore_failed() {
    assert!(should_spawn_unlock_restore(false, true, true));
    assert!(!should_spawn_unlock_restore(true, true, true));
    assert!(!should_spawn_unlock_restore(false, false, true));
    assert!(!should_spawn_unlock_restore(false, true, false));
}

#[test]
fn select_active_virtual_display_skips_ghosts_and_ignores_recycled_names() {
    use crate::vdisplay::DisplaySource;
    let virt_luid = LUID { LowPart: 100, HighPart: 0 };
    let phys_luid = LUID { LowPart: 200, HighPart: 0 };
    let make = |slot: u8, id: &str, dev: &str, target_id: u32| VirtualDisplayInfo {
        slot,
        id: id.into(),
        guid: windows::core::GUID::from_u128(slot as u128),
        device_name: dev.into(),
        adapter_luid: virt_luid,
        target_id,
        width: 1920,
        height: 1080,
        hz: 60,
        dpi_percent: 100,
        kind: DisplayKind::Persistent,
        source: DisplaySource::Local,
        peer_slot: 0,
        expires_at: None,
    };
    let v1 = make(1, "slot-1", r"\\.\DISPLAY1", 261);
    let v2 = make(2, "slot-2", r"\\.\DISPLAY2", 262);
    let vdisps = [v1.clone(), v2.clone()];

    // 1. Only physical targets active (even if a physical display shares a GDI name) -> None.
    let phys_only = [
        ActiveTargetKey { luid_low: phys_luid.LowPart, luid_high: 0, target_id: 10 },
        ActiveTargetKey { luid_low: phys_luid.LowPart, luid_high: 0, target_id: 11 },
    ];
    assert!(select_active_virtual_display(&vdisps, &phys_only, |_| true).is_none());

    // 2. Slot 1 inactive ghost + slot 2 active -> selects slot 2.
    let slot2_active = [
        ActiveTargetKey { luid_low: phys_luid.LowPart, luid_high: 0, target_id: 10 },
        ActiveTargetKey { luid_low: virt_luid.LowPart, luid_high: 0, target_id: 262 },
    ];
    let picked = select_active_virtual_display(&vdisps, &slot2_active, |_| true).expect("slot 2 active");
    assert_eq!(picked.id, "slot-2");

    // 3. `path_is_virtual` strictly checks `(adapter_luid, target_id)`, never physical paths.
    let mut phys_path = DISPLAYCONFIG_PATH_INFO::default();
    phys_path.targetInfo.adapterId = phys_luid;
    phys_path.targetInfo.id = 10;
    assert!(!path_is_virtual(&phys_path, &vdisps));

    let mut virt_path = DISPLAYCONFIG_PATH_INFO::default();
    virt_path.targetInfo.adapterId = virt_luid;
    virt_path.targetInfo.id = 262;
    assert!(path_is_virtual(&virt_path, &vdisps));
    assert!(confirmed_private_path(&[virt_path], &vdisps, "slot-2").is_err(), "unavailable target");
    virt_path.targetInfo.targetAvailable = true.into();
    assert!(confirmed_private_path(&[phys_path, virt_path], &vdisps, "slot-2").is_err(),
        "a shared GDI source can drive a physical clone; inspect its CCD target");
    assert!(confirmed_private_path(&[virt_path], &vdisps, "slot-1").is_err());
    assert!(confirmed_private_path(&[virt_path], &vdisps, "slot-2").is_ok());
    let mut first = virt_path;
    first.targetInfo.id = 261;
    first.sourceInfo.id = 1;
    virt_path.sourceInfo.id = 2;
    first.sourceInfo.Anonymous.modeInfoIdx = 0;
    virt_path.sourceInfo.Anonymous.modeInfoIdx = 1;
    let paths = [first, virt_path];
    let mut modes = [DISPLAYCONFIG_MODE_INFO::default(); 2];
    for (i, m) in modes.iter_mut().enumerate() {
        m.infoType = DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE;
        m.id = paths[i].sourceInfo.id;
        m.adapterId = paths[i].sourceInfo.adapterId;
        m.Anonymous.sourceMode = windows::Win32::Devices::Display::DISPLAYCONFIG_SOURCE_MODE {
            width: 1920, height: 1080, position: POINTL { x: (i * 1920) as i32, y: 0 },
            ..Default::default()
        };
    }
    assert!(distinct_desktops(&paths, &modes));
    let mut overlapping = unsafe { modes[1].Anonymous.sourceMode };
    overlapping.position.x = 0;
    modes[1].Anonymous.sourceMode = overlapping;
    assert!(!distinct_desktops(&paths, &modes));
    assert!(!distinct_desktops(&paths, &[]));
    let second = confirmed_private_path(&paths, &vdisps, "slot-2").unwrap();
    assert_eq!(second.targetInfo.id, 262);
    // The current topology, not whether panels were previously suspended,
    // must prove the original privacy output and the requested sibling together.
    assert!(private_sibling_path(&paths, &vdisps, "slot-1", "slot-2", "owner").is_ok());
    assert!(private_sibling_path(&paths, &vdisps, "slot-1", "slot-1", "owner").is_err());
    assert!(private_sibling_path(&[virt_path], &vdisps, "slot-1", "slot-2", "owner").is_err());
    assert!(private_sibling_path(&[phys_path, first, virt_path], &vdisps, "slot-1", "slot-2", "owner").is_err());
    let mut other = vdisps.clone();
    other[1].source = DisplaySource::Remote { peer_id: "other".into(), peer_name: "Other".into() };
    assert!(private_sibling_path(&paths, &other, "slot-1", "slot-2", "owner").is_err());
    assert!(independent_source(&paths, second));
    first.sourceInfo.id = 2;
    assert!(!independent_source(&[first, virt_path], &virt_path));
    assert!(private_sibling_path(&[first, virt_path], &vdisps, "slot-1", "slot-2", "owner").is_err());
    assert!(privacy_path_index(&[virt_path], &v1).is_err(), "never promote another virtual target");
    assert_eq!(privacy_path_index(&[phys_path, virt_path], &v2).unwrap(), 1);
    assert!(select_active_virtual_display(&vdisps, &slot2_active, |v| v.id == "slot-1").is_none());
}

#[test]
fn background_work_holds_the_display_gate_until_the_last_write() {
    let vd = VirtualDisplayManager::new("gate-test".into(), PathBuf::from("gate-test.txt"), None);
    let p = PrivacyController::new(PathBuf::from("gate.key"), false, Some(vd.clone()));
    let gate = Arc::downgrade(&p.inner);
    let run = || PrivacyController::background(&gate, &vd, None, |_| Ok(p.inner.op_lock.try_lock().is_err())).unwrap();
    assert_eq!(run(), Some(true));
    let held = p.inner.op_lock.lock().unwrap();
    assert_eq!(run(), None);
    drop(held);
    *p.inner.recovery.lock().unwrap() = Some(PendingRestore { owner: None, target: None, lock_first: false, keep_extra: None });
    assert_eq!(run(), None);
    vd.shutdown(false);
}

#[test]
fn headless_placeholder_detection_is_fail_closed() {
    let cases = [
        // (target_available, status_flags, expected_placeholder)
        (true, 0x0000_0000u32, false),
        (false, 0x0000_0000, true),
        (true, 0x0000_0004, true),  // FORCED_AVAILABILITY_BOOT
        (true, 0x0000_0008, true),  // FORCED_AVAILABILITY_PATH
        (true, 0x0000_0010, true),  // FORCED_AVAILABILITY_SYSTEM
        (true, 0x0000_0020, false), // unrelated flag stays fail-closed
    ];
    for (avail, flags, expected) in cases {
        let mut p = DISPLAYCONFIG_PATH_INFO::default();
        p.targetInfo.targetAvailable = avail.into();
        p.targetInfo.statusFlags = flags;
        assert_eq!(
            is_headless_placeholder_path(&p),
            expected,
            "avail={avail}, flags={flags:#x}"
        );
    }
}

#[test]
fn same_saved_layout_allows_extra_managed_virtual_but_rejects_extra_physical() {
    let make_mode = |adapter: LUID, source_id: u32, x: i32, w: u32, h: u32| {
        let mut m = DISPLAYCONFIG_MODE_INFO::default();
        m.infoType = DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE;
        m.id = source_id;
        m.adapterId = adapter;
        m.Anonymous.sourceMode = windows::Win32::Devices::Display::DISPLAYCONFIG_SOURCE_MODE {
            width: w,
            height: h,
            position: POINTL { x, y: 0 },
            ..Default::default()
        };
        m
    };
    let make_path = |adapter: LUID, source_id: u32, target_id: u32, mode_idx: u32| {
        let mut p = DISPLAYCONFIG_PATH_INFO::default();
        p.sourceInfo.adapterId = adapter;
        p.sourceInfo.id = source_id;
        p.sourceInfo.Anonymous.modeInfoIdx = mode_idx;
        p.targetInfo.adapterId = adapter;
        p.targetInfo.id = target_id;
        p.targetInfo.Anonymous.modeInfoIdx = 2;
        p.targetInfo.targetAvailable = true.into();
        p
    };

    let gpu = LUID { LowPart: 1, HighPart: 0 };
    let vda = LUID { LowPart: 2, HighPart: 0 };
    let saved_paths = [make_path(gpu, 0, 10, 0)];
    let sig = fixture_signal(gpu, 10);
    let saved_modes = [make_mode(gpu, 0, 0, 1920, 1080), Default::default(), sig];

    let v_extra = VirtualDisplayInfo {
        slot: 2,
        id: "v-extra".into(),
        guid: windows::core::GUID::zeroed(),
        device_name: r"\\.\DISPLAY5".into(),
        adapter_luid: vda,
        target_id: 262,
        width: 1920,
        height: 1080,
        hz: 60,
        dpi_percent: 100,
        kind: DisplayKind::Temporary,
        source: crate::vdisplay::DisplaySource::Remote { peer_id: "owner".into(), peer_name: "Owner".into() },
        peer_slot: 0,
        expires_at: None,
    };

    // 1. Original physical restored + extra managed virtual display -> allowed
    let live_with_vextra = [make_path(gpu, 0, 10, 0), make_path(vda, 1, 262, 1)];
    let live_modes = [make_mode(gpu, 0, 0, 1920, 1080), make_mode(vda, 1, 1920, 1920, 1080), sig];
    assert!(same_saved_layout_with_managed(
        &saved_paths, &saved_modes, &live_with_vextra, &live_modes, &[v_extra.clone()]
    ));

    // Restoring the entry snapshot alone loses v-extra; bringing it back as
    // a mirror is not a restoration of its previously independent desktop.
    assert!(!extra_is_restored(&v_extra, true, &saved_paths, &saved_modes));
    assert!(extra_is_restored(&v_extra, true, &live_with_vextra, &live_modes));
    let mirrored = [make_mode(gpu, 0, 0, 1920, 1080), make_mode(vda, 1, 0, 1920, 1080)];
    assert!(!extra_is_restored(&v_extra, true, &live_with_vextra, &mirrored));
    assert!(extra_is_restored(&v_extra, false, &live_with_vextra, &mirrored));

    // 2. Same extra path if NOT managed -> rejected
    assert!(!same_saved_layout_with_managed(
        &saved_paths, &saved_modes, &live_with_vextra, &live_modes, &[]
    ));

    // 3. Original physical geometry drifted -> rejected even if extra is managed
    let drifted_modes = [make_mode(gpu, 0, 100, 1920, 1080), make_mode(vda, 1, 2020, 1920, 1080), sig];
    assert!(!same_saved_layout_with_managed(
        &saved_paths, &saved_modes, &live_with_vextra, &drifted_modes, &[v_extra.clone()]
    ));

    // 4. Legacy snapshot containing a pre-existing managed virtual display still
    // verifies when that virtual display is closed or resized/moved.
    assert!(same_saved_layout_with_managed(
        &live_with_vextra, &live_modes, &saved_paths, &saved_modes, &[v_extra.clone()]
    ));
    let resized_vextra_modes = [make_mode(gpu, 0, 0, 1920, 1080), make_mode(vda, 1, 1920, 2560, 1440), sig];
    assert!(same_saved_layout_with_managed(
        &live_with_vextra, &live_modes, &live_with_vextra, &resized_vextra_modes, &[v_extra.clone()]
    ));

    // 5. physical_recovery_snapshot strips pre-existing virtual displays and
    // re-anchors physical outputs to (0, 0) when a virtual display was primary.
    let (stripped_paths, stripped_modes) = physical_recovery_snapshot(
        &live_with_vextra, &live_modes, &[v_extra.clone()]
    );
    assert_eq!(stripped_paths.len(), 1);
    assert_eq!(source_rect(&stripped_paths[0], &stripped_modes), Some((0, 0, 1920, 1080)));

    let vprimary_paths = [make_path(vda, 0, 262, 0), make_path(gpu, 1, 10, 1)];
    let vprimary_modes = [make_mode(vda, 0, 0, 1920, 1080), make_mode(gpu, 1, 1920, 2560, 1440), sig];
    let (reanchored_paths, reanchored_modes) = physical_recovery_snapshot(
        &vprimary_paths, &vprimary_modes, &[v_extra.clone()]
    );
    assert_eq!(reanchored_paths.len(), 1);
    assert_eq!(source_rect(&reanchored_paths[0], &reanchored_modes), Some((0, 0, 2560, 1440)));

    // When Windows restores [V@(0,0), P@(1920,0)], re-anchored saved P@(0,0) still matches.
    assert!(same_saved_layout_with_managed(
        &reanchored_paths, &reanchored_modes, &vprimary_paths, &vprimary_modes, &[v_extra.clone()]
    ));

    // Legacy snapshot with an indirect virtual display no longer in `managed` still strips cleanly.
    let mut stale_v = make_path(LUID { LowPart: 999, HighPart: 0 }, 0, 500, 0);
    stale_v.targetInfo.outputTechnology = DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL;
    let legacy_paths = [stale_v, make_path(gpu, 1, 10, 1)];
    let (legacy_clean, legacy_modes) = physical_recovery_snapshot(&legacy_paths, &vprimary_modes, &[]);
    assert_eq!(legacy_clean.len(), 1);
    assert_eq!(source_rect(&legacy_clean[0], &legacy_modes), Some((0, 0, 2560, 1440)));

    // Virtual display sitting between two physical monitors compacts the gap on strip.
    let sand_paths = [make_path(gpu, 0, 10, 0), make_path(vda, 1, 262, 1), make_path(gpu, 2, 11, 2)];
    let sand_modes = [
        make_mode(gpu, 0, 0, 1920, 1080),
        make_mode(vda, 1, 1920, 1920, 1080),
        make_mode(gpu, 2, 3840, 1920, 1080),
    ];
    let (compact_paths, compact_modes) = physical_recovery_snapshot(&sand_paths, &sand_modes, &[v_extra]);
    assert_eq!(compact_paths.len(), 2);
    assert_eq!(source_rect(&compact_paths[0], &compact_modes), Some((0, 0, 1920, 1080)));
    assert_eq!(source_rect(&compact_paths[1], &compact_modes), Some((1920, 0, 1920, 1080)));
}

#[test]
fn issue38_pick_privacy_virtual_display_reuses_existing_even_when_preferred_mismatches() {
    use crate::vdisplay::DisplaySource;
    let virt_luid = LUID { LowPart: 100, HighPart: 0 };
    let make = |slot: u8, id: &str, target_id: u32, width: u16, height: u16, source: DisplaySource| VirtualDisplayInfo {
        slot,
        id: id.into(),
        guid: windows::core::GUID::from_u128(slot as u128),
        device_name: format!(r"\\.\DISPLAY{slot}"),
        adapter_luid: virt_luid,
        target_id,
        width,
        height,
        hz: 60,
        dpi_percent: 100,
        kind: DisplayKind::Persistent,
        source,
        peer_slot: 0,
        expires_at: None,
    };
    let v1 = make(1, "slot-1", 261, 1920, 1080, DisplaySource::Local);
    let v2 = make(2, "slot-2", 262, 2560, 1600, DisplaySource::Local);
    let other = make(
        3,
        "slot-3",
        263,
        2560,
        1600,
        DisplaySource::Remote { peer_id: "other-peer".into(), peer_name: "Other".into() },
    );
    let active = [
        ActiveTargetKey { luid_low: virt_luid.LowPart, luid_high: 0, target_id: 261 },
        ActiveTargetKey { luid_low: virt_luid.LowPart, luid_high: 0, target_id: 262 },
        ActiveTargetKey { luid_low: virt_luid.LowPart, luid_high: 0, target_id: 263 },
    ];

    // 1. Two local virtual displays, neither matches preferred -> still reuses first local virtual display.
    let vdisps = [v1.clone(), v2.clone()];
    let picked = pick_privacy_virtual_display(&vdisps, &active, "owner", |_| false)
        .expect("should reuse existing virtual display instead of creating a 3rd one");
    assert_eq!(picked.id, "slot-1");

    // 2. Second virtual display matches preferred -> prefers the matching one.
    let picked = pick_privacy_virtual_display(&vdisps, &active, "owner", |v| v.width == 2560)
        .expect("should prefer matching virtual display");
    assert_eq!(picked.id, "slot-2");

    // 3. Another peer's Remote virtual display is never hijacked even if it matches preferred.
    let other_only = [other];
    assert!(pick_privacy_virtual_display(&other_only, &active, "owner", |_| true).is_none());
}

#[test]
fn mutation_requires_observed_isolation_not_a_successful_driver_call() {
    assert!(confirm_or_suppress(false, || Ok(true), || panic!("already private")).is_ok());
    assert!(confirm_or_suppress(false, || Ok(false), || panic!("no restorable layout")).is_err());
    assert!(confirm_or_suppress(true, || Err(anyhow!("CCD unavailable")), || panic!("unknown layout")).is_err());
    assert!(confirm_or_suppress(true, || Ok(false), || Err(anyhow!("driver rejected"))).is_err());
    assert!(confirm_or_suppress(true, || Ok(false), || Ok(())).is_err());
    let mut observations = [false, true].into_iter();
    assert!(confirm_or_suppress(true, || Ok(observations.next().unwrap()), || Ok(())).is_ok());
}

#[test]
fn needs_privacy_reapply_after_sibling_close_detects_woken_physical() {
    let phys_luid = LUID { LowPart: 10, HighPart: 0 };
    let virt_luid = LUID { LowPart: 99, HighPart: 0 };
    let mk_path = |adapter: LUID, target_id: u32| {
        let mut p = DISPLAYCONFIG_PATH_INFO::default();
        p.targetInfo.adapterId = adapter;
        p.targetInfo.id = target_id;
        p.targetInfo.targetAvailable = true.into();
        p
    };
    let v1 = VirtualDisplayInfo {
        slot: 1,
        id: "v1".into(),
        guid: windows::core::GUID::from_u128(1),
        device_name: r"\\.\DISPLAY1".into(),
        adapter_luid: virt_luid,
        target_id: 261,
        width: 1920,
        height: 1080,
        hz: 60,
        dpi_percent: 100,
        kind: DisplayKind::Temporary,
        source: crate::vdisplay::DisplaySource::Remote {
            peer_id: "owner".into(),
            peer_name: "Owner".into(),
        },
        peer_slot: 0,
        expires_at: None,
    };
    let p_phys = mk_path(phys_luid, 300);
    let p_v1 = mk_path(virt_luid, 261);

    // Privacy active + woken physical path -> must re-apply suppression.
    assert!(needs_privacy_reapply_after_sibling_close(true, &[p_phys, p_v1], &[v1.clone()]));
    // Privacy active + only virtual path active -> no re-apply needed.
    assert!(!needs_privacy_reapply_after_sibling_close(true, &[p_v1], &[v1.clone()]));
    // Privacy off + physical path active -> no re-apply needed.
    assert!(!needs_privacy_reapply_after_sibling_close(false, &[p_phys, p_v1], &[v1]));
}

#[test]
fn evaluate_create_display_policy_guards_recovery_auto_and_persistence() {
    assert!(evaluate_create_display_policy(true, false, false, false, DisplayKind::Temporary).is_err());
    assert!(evaluate_create_display_policy(false, true, true, false, DisplayKind::Auto).is_err());
    assert!(evaluate_create_display_policy(false, false, false, true, DisplayKind::Auto).is_err());

    let temp_in_privacy = evaluate_create_display_policy(false, true, true, false, DisplayKind::Temporary).unwrap();
    assert!(!temp_in_privacy.persist_topology);

    let temp_normal = evaluate_create_display_policy(false, false, false, true, DisplayKind::Temporary).unwrap();
    assert!(temp_normal.persist_topology);
}

#[test]
fn recovery_boot_change_requires_two_observations() {
    use super::recovery::is_new_boot;
    assert!(is_new_boot(Some(1), Some(2)));
    assert!(!is_new_boot(Some(1), Some(1)));
    assert!(!is_new_boot(Some(1), None));
    assert!(!is_new_boot(None, Some(2)));
}

#[test]
fn recovery_remaps_only_one_known_target_and_source() {
    use super::recovery::remap_saved_targets;
    let old = LUID { HighPart: 0, LowPart: 3 };
    let new = LUID { HighPart: 0, LowPart: 4 };
    let mut p = DISPLAYCONFIG_PATH_INFO::default();
    p.sourceInfo.adapterId = old;
    p.sourceInfo.id = 1;
    p.sourceInfo.Anonymous.modeInfoIdx = 0;
    p.targetInfo.adapterId = old;
    p.targetInfo.id = 2;
    p.targetInfo.targetAvailable = true.into();
    p.targetInfo.Anonymous.modeInfoIdx = 1;
    let mut q = p;
    q.sourceInfo.adapterId = new;
    q.sourceInfo.id = 10;
    q.targetInfo.adapterId = new;
    q.targetInfo.id = 20;
    let modes = [
        DISPLAYCONFIG_MODE_INFO { infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, id: 1, adapterId: old, ..Default::default() },
        fixture_signal(old, 2),
    ];
    let id = Some("fixture-monitor".into());
    let (paths, updated) = remap_saved_targets(&[p], &modes, &[id.clone()], &[(q, id.clone())]).unwrap();
    assert_eq!((paths[0].sourceInfo.id, paths[0].targetInfo.id), (10, 20));
    assert_eq!((updated[2].adapterId.LowPart, updated[3].adapterId.LowPart), (4, 4));
    assert_eq!((updated[0].id, updated[1].id), (1, 2));
    let mut second = p;
    second.targetInfo.id = 3;
    second.targetInfo.Anonymous.modeInfoIdx = 2;
    let mut live_second = q;
    live_second.targetInfo.id = 21;
    let other_id = Some("second-fixture-monitor".into());
    let cloned_modes = [modes[0], modes[1], fixture_signal(old, 3)];
    let (clone, _) = remap_saved_targets(&[p, second], &cloned_modes, &[id.clone(), other_id.clone()],
        &[(q, id.clone()), (live_second, other_id)]).unwrap();
    assert_eq!(unsafe { clone[0].sourceInfo.Anonymous.modeInfoIdx }, unsafe { clone[1].sourceInfo.Anonymous.modeInfoIdx });
    let mut rival = q;
    rival.sourceInfo.id += 1;
    assert!(remap_saved_targets(&[p], &modes, &[id.clone()], &[(q, id.clone()), (rival, id)]).is_err());
}

#[test]
fn recovery_filters_only_observed_unavailable_targets_and_checks_current_layout() {
    use super::recovery::{accepted_layout, check_saved_layout_with_all, has_visible_physical_output};
    use windows::Win32::Devices::Display::DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED;
    let mut p = DISPLAYCONFIG_PATH_INFO::default();
    p.targetInfo.id = 41;
    p.targetInfo.targetAvailable = true.into();
    p.targetInfo.outputTechnology = DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED;
    p.targetInfo.Anonymous.modeInfoIdx = 1;
    let mut source = DISPLAYCONFIG_MODE_INFO { infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, ..Default::default() };
    source.Anonymous.sourceMode.width = 1920;
    source.Anonymous.sourceMode.height = 1080;
    let modes = [source, fixture_signal(LUID::default(), 41)];
    let mut down = p;
    down.targetInfo.targetAvailable = false.into();
    let mut vda = p;
    vda.targetInfo.id = 42;
    vda.targetInfo.outputTechnology = DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL;
    assert!(has_visible_physical_output(&[p], &[]));
    assert!(!has_visible_physical_output(&[vda], &[]));
    assert!(check_saved_layout_with_all(&[p], &modes, &[], &[], &[], Some(&[down])).is_ok());
    assert!(check_saved_layout_with_all(&[p], &modes, &[], &[], &[], Some(&[down, p])).is_err());
    assert!(check_saved_layout_with_all(&[p], &modes, &[], &[], &[], Some(&[vda])).is_err());
    assert!(accepted_layout(&[p], &modes, &[p], &[], None));
    assert!(!accepted_layout(&[down], &modes, &[p], &[], None));
    assert!(accepted_layout(&[vda], &[], &[down, vda], &[], None));
    assert!(!accepted_layout(&[vda], &[], &[down, vda], &[], Some(&vda)));
    assert!(!accepted_layout(&[], &[], &[], &[], None));
}

#[test]
fn issue11_headless_indirect_virtual_never_deadlocks_recovery() {
    use super::driver::virtual_output;
    use super::recovery::check_saved_layout_with_all;
    use windows::Win32::Devices::Display::DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED;

    let mut indirect_virtual = DISPLAYCONFIG_PATH_INFO::default();
    indirect_virtual.targetInfo.adapterId = LUID { LowPart: 0x81234, HighPart: 0 };
    indirect_virtual.targetInfo.id = 256;
    indirect_virtual.targetInfo.targetAvailable = true.into();
    indirect_virtual.targetInfo.outputTechnology = DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL;
    indirect_virtual.targetInfo.Anonymous.modeInfoIdx = 1;

    let mut wired = indirect_virtual;
    wired.targetInfo.id = 257;
    wired.targetInfo.outputTechnology = DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED;

    let mut source = DISPLAYCONFIG_MODE_INFO { infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, ..Default::default() };
    source.Anonymous.sourceMode.width = 1920;
    source.Anonymous.sourceMode.height = 1080;
    let modes = [source, fixture_signal(indirect_virtual.targetInfo.adapterId, 256)];

    // Unmanaged INDIRECT_VIRTUAL is virtual (never miscounted as had_physical=true),
    // while INDIRECT_WIRED remains physical.
    assert!(virtual_output(&indirect_virtual, &[]));
    assert!(!virtual_output(&wired, &[]));

    // Even if a legacy marker saved an INDIRECT_VIRTUAL path (with or without a now-disconnected
    // physical output), a confirmed-headless live state with that virtual path gone must succeed.
    let mut headless_placeholder = wired;
    headless_placeholder.targetInfo.targetAvailable = false.into();
    assert!(check_saved_layout_with_all(
        &[indirect_virtual],
        &modes,
        &[headless_placeholder],
        &[],
        &[],
        Some(&[headless_placeholder]),
    ).is_ok());
    assert!(check_saved_layout_with_all(
        &[wired, indirect_virtual],
        &modes,
        &[headless_placeholder],
        &[],
        &[],
        Some(&[headless_placeholder]),
    ).is_ok());
}
#[test]
fn issue11_headless_snapshot_omits_virtual_and_placeholder_modes() {
    let mut vda = DISPLAYCONFIG_PATH_INFO::default();
    vda.targetInfo.targetAvailable = true.into();
    vda.targetInfo.outputTechnology = DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL;
    let placeholder = DISPLAYCONFIG_PATH_INFO::default();
    let (paths, modes) = physical_recovery_snapshot(&[vda, placeholder], &[DISPLAYCONFIG_MODE_INFO::default()], &[]);
    assert!(paths.is_empty() && modes.is_empty());
    assert!(super::recovery::confirmed_headless_now(&[vda], &[vda, placeholder], &[]));
    assert!(!super::recovery::confirmed_headless_now(&[vda], &[], &[]));
    assert!(super::recovery::check_saved_layout_with_all(&[vda], &[], &[vda], &[], &[], None).is_err());
}

#[test]
fn issue11_only_exact_sudovda_hardware_id_matches() {
    let hwids = |ids: &str| ids.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>();
    assert!(super::driver::sudovda_hwids(&hwids("other\0ROOT\\SUDOMAKER\\SUDOVDA\0\0")));
    assert!(super::driver::sudovda_hwids(&hwids("SudoVDA\0\0")));
    for other in ["ROOT\\PARSEC\\VDD", "ROOT\\SUNSHINE\\VDD", "ROOT\\IDDSAMPLEDRIVER", "ROOT\\SUDOMAKER\\SUDOVDA-OTHER"] {
        assert!(!super::driver::sudovda_hwids(&hwids(other)));
    }
}

#[test]
fn issue11_virtual_between_physical_monitors_preserves_positions() {
    use windows::Win32::Devices::Display::DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI;

    let adapter = LUID { LowPart: 1, HighPart: 0 };
    let v_adapter = LUID { LowPart: 2, HighPart: 0 };
    let mk_path = |luid, id, tech, src_idx, tgt_idx| {
        let mut p = DISPLAYCONFIG_PATH_INFO::default();
        p.sourceInfo.adapterId = luid;
        p.sourceInfo.id = id;
        p.sourceInfo.Anonymous.modeInfoIdx = src_idx;
        p.targetInfo.adapterId = luid;
        p.targetInfo.id = id;
        p.targetInfo.targetAvailable = true.into();
        p.targetInfo.outputTechnology = tech;
        p.targetInfo.Anonymous.modeInfoIdx = tgt_idx;
        p
    };
    let mk_src = |luid, id, x| {
        let mut m = DISPLAYCONFIG_MODE_INFO { infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, adapterId: luid, id, ..Default::default() };
        m.Anonymous.sourceMode.width = 1920;
        m.Anonymous.sourceMode.height = 1080;
        m.Anonymous.sourceMode.position.x = x;
        m
    };

    let p1 = mk_path(adapter, 1, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI, 0, 1);
    let v = mk_path(v_adapter, 10, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL, 2, 3);
    let p2 = mk_path(adapter, 2, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI, 4, 5);
    let paths = [p1, v, p2];
    let modes = [
        mk_src(adapter, 1, 0), fixture_signal(adapter, 1),
        mk_src(v_adapter, 10, 1920), fixture_signal(v_adapter, 10),
        mk_src(adapter, 2, 3840), fixture_signal(adapter, 2),
    ];

    assert!(super::recovery::check_saved_layout_with_all(&paths, &modes, &paths, &modes, &[], None).is_ok());
    assert!(super::recovery::check_saved_layout_with_all(&paths, &modes, &paths, &modes, &[], Some(&paths)).is_ok());
}
