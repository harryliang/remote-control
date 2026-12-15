//! Display changes from UI and sessions share the same operation lock as privacy transitions.
use super::*;

impl PrivacyController {
    pub(crate) fn background<T>(gate: &Weak<Inner>, vd: &VirtualDisplayManager, expired: Option<&str>,
        op: impl FnOnce(bool) -> Result<T>) -> Result<Option<T>> {
        let Some(inner) = gate.upgrade() else { return Ok(None); };
        let ctrl = Self { inner };
        let Ok(_writer) = ctrl.inner.op_lock.try_lock() else { return Ok(None); };
        if ctrl.is_recovering() { return Ok(None); }
        let private = ctrl.is_active();
        if private && expired.is_none_or(|id| ctrl.restore_targets(vd).iter().any(|keep| keep == id)) { return Ok(None); }
        let result = op(private);
        if private { ctrl.verify_after_display_change(vd)?; }
        result.map(Some)
    }

    pub(crate) fn restore_persistent(gate: &Weak<Inner>) {
        let Some(inner) = gate.upgrade() else { return; };
        let ctrl = Self { inner };
        let _op = ctrl.inner.op_lock.lock().unwrap();
        if !ctrl.is_active() && let Some(vd) = &ctrl.inner.vdisplay {
            vd.restore_persistent_locked();
        }
    }

    pub(crate) fn set_display_dpi(&self, m: &crate::proto::MonitorDesc, percent: u16,
        peer: &str, session_id: usize) -> Result<()> {
        let _op = self.inner.op_lock.lock().unwrap();
        let vd = self.inner.vdisplay.as_ref().context("Display manager unavailable")?;
        let _topology = vd.lock_for_dpi();
        if self.is_recovering() { bail!("{}", restore_incomplete()); }
        let private = self.inner.state.lock().unwrap().as_ref().map(|a|
            (a.target_vdisp_id.clone(), !a.lock_failed && a.owner_peer_id == peer));
        if let Some((primary, allowed)) = private {
            if !m.is_virtual || !allowed { return Err(crate::monitors::DisplayUnavailable.into()); }
            let name = if primary == m.id { confirmed_private_source(vd, &m.id)? }
                else { confirmed_private_sibling(vd, &primary, &m.id, peer)? };
            if name != m.name { return Err(crate::monitors::DisplayUnavailable.into()); }
        }
        let _ = crate::desktop::follow();
        crate::host::with_dpi_session(Some(session_id), || crate::monitors::change_dpi(
            m, percent, &self.inner.recovery_file.with_file_name("dpi-restore.json"), vd))
    }

    pub(crate) fn restore_dpi_if_idle(&self) {
        let _op = self.inner.op_lock.lock().unwrap();
        self.restore_idle_dpi_locked();
    }

    pub(super) fn restore_idle_dpi_locked(&self) {
        if self.is_active() { return; }
        let file = self.inner.recovery_file.with_file_name("dpi-restore.json");
        let _topology = self.inner.vdisplay.as_ref().map(|vd| vd.lock_for_dpi());
        if let Err(e) = crate::host::with_dpi_session(None, || {
            if file.try_exists()? {
                let _ = crate::desktop::follow();
                crate::monitors::restore_all_physical_dpi(&file)?;
            }
            Ok(())
        }) { log!("dpi: restore pending: {e:#}"); }
    }

    fn check_display_close(&self, vd: &VirtualDisplayManager, id: &str) -> Result<()> {
        if self.is_recovering() { bail!("{}", restore_incomplete()); }
        let retired_created = {
            let state = self.inner.state.lock().unwrap();
            let Some(a) = state.as_ref() else { return Ok(()); };
            if a.target_vdisp_id.eq_ignore_ascii_case(id) || a.retiring_target().is_some_and(|p| p.eq_ignore_ascii_case(id)) {
                bail!("{}", tr("当前保护屏仍在使用，请保留最后一块输出或切换到另一块虚拟屏",
                    "The protected display is still in use; keep the last output or switch to another virtual display"));
            }
            a.created_vdisp_id.as_deref().is_some_and(|p| p.eq_ignore_ascii_case(id))
        };
        if vd.active_display_count() <= 1 {
            bail!("{}", tr("不能关闭最后一块隐私输出", "Cannot close the last private output"));
        }
        if retired_created {
            // GUIDs are reused. Disown the retired temporary screen on disk BEFORE freeing its slot.
            let file = &self.inner.recovery_file;
            let mut marker: RecoveryMarker = serde_json::from_slice(&std::fs::read(file)?)?;
            if !marker.created_vdisp_id.as_deref().is_some_and(|old| old.eq_ignore_ascii_case(id)) {
                bail!("Privacy recovery record changed; leaving display attached");
            }
            marker.created_vdisp_id = None;
            crate::store::write_atomic(file, &serde_json::to_vec(&marker)?)?;
            self.inner.state.lock().unwrap().as_mut().unwrap().created_vdisp_id = None;
        }
        Ok(())
    }

    pub fn close_display_if_present(
        &self,
        vd: &VirtualDisplayManager,
        id: &str,
        before: impl FnOnce(),
    ) -> Result<Option<VirtualDisplayInfo>> {
        let _op = self.inner.op_lock.lock().unwrap();
        self.check_display_close(vd, id)?;
        if vd.list().iter().any(|d| d.id.eq_ignore_ascii_case(id)) {
            before();
        }
        let removed = vd.close_by_id_if_present(id, self.is_active());
        if !matches!(removed, Ok(None)) {
            self.verify_after_display_change(vd)?;
        }
        removed
    }

    pub(crate) fn recover_local_layout(&self) -> Result<()> {
        let _op = self.inner.op_lock.lock().unwrap();
        if !self.is_recovering() { return Ok(()); }
        crate::host::stop_desktops_for_recovery();
        self.recover_if_needed(false)
    }

    pub(crate) fn accept_current_layout_local(&self) -> Result<()> {
        let _op = self.inner.op_lock.lock().unwrap();
        let (active, owned, saved_icons) = {
            let state = self.inner.state.lock().unwrap();
            if state.as_ref().is_some_and(|a| !a.lock_failed) {
                bail!("Cannot accept a new layout while privacy is active");
            }
            (state.is_some(), state.as_ref().and_then(|a| a.created_vdisp_id.clone()),
                state.as_ref().and_then(|a| a.icon_snap.clone()))
        };
        if !active && !self.is_recovering() { return Ok(()); }
        if crate::desktop::active_rdp_session() || !crate::desktop::user_desktop_shown() ||
            crate::desktop::lock_screen_shown() ||
            crate::desktop::session_locked(self.inner.service) != Some(false) {
            bail!("Accept the layout on the unlocked local Windows console");
        }
        crate::host::stop_desktops_for_recovery();
        let marker = match self.read_recovery_marker() {
            Ok(marker) => marker,
            Err(e) => {
                log!("privacy: cannot read the original recovery layout: {e:#}");
                None
            }
        };
        let temporary = owned.as_deref().or_else(|| marker.as_ref().and_then(|m| m.created_vdisp_id.as_deref()));
        self.verify_current_layout(temporary, true, false, marker.is_none() && temporary.is_none())?;
        let icons = saved_icons.or_else(|| marker.and_then(|m| m.icon_snap));
        self.finish_marker_recovery(icons)
    }

    pub(crate) fn create_local_display(&self, vd: &VirtualDisplayManager, w: u16, h: u16, hz: u16) -> Result<VirtualDisplayInfo> {
        let _op = self.inner.op_lock.lock().unwrap();
        if self.is_recovering() { bail!("{}", restore_incomplete()); }
        let private = self.is_active();
        let info = vd.add_persistent(w, h, hz, !private);
        if private { self.verify_after_display_change(vd)?; }
        info
    }

    fn check_local_close(&self, vd: &VirtualDisplayManager, id: &str) -> Result<()> {
        if self.is_recovering() {
            crate::host::stop_desktops_for_recovery();
            if let Some(d) = vd.list().iter().find(|d| d.id.eq_ignore_ascii_case(id)) {
                crate::desktop::follow()?;
                let (paths, _) = query_active_config()?;
                let is_target = |p: &DISPLAYCONFIG_PATH_INFO| same_luid(p.targetInfo.adapterId, d.adapter_luid) && p.targetInfo.id == d.target_id;
                if paths.iter().any(is_target) && !paths.iter().any(|p| !is_target(p) && !is_headless_placeholder_path(p)) {
                    bail!("{}", tr("这是最后一块可用显示器，请先恢复显示布局", "Restore the display layout before closing the last output"));
                }
            }
        } else {
            self.check_display_close(vd, id)?;
        }
        crate::host::close_detached_for_display(id);
        Ok(())
    }

    pub(crate) fn close_local_display(&self, vd: &VirtualDisplayManager, id: &str) -> Result<VirtualDisplayInfo> {
        let _op = self.inner.op_lock.lock().unwrap();
        self.check_local_close(vd, id)?;
        let removed = vd.close_by_id_if_present(id, self.is_active() && !self.is_recovering());
        self.verify_after_display_change(vd)?;
        removed?.with_context(|| format!("虚拟屏不存在: {id}"))
    }

    pub(crate) fn close_display_by_slot(&self, vd: &VirtualDisplayManager, slot: u8) -> Result<VirtualDisplayInfo> {
        let _op = self.inner.op_lock.lock().unwrap();
        let removed = vd.close_by_slot(slot, self.is_active() && !self.is_recovering(), |id| self.check_local_close(vd, id));
        self.verify_after_display_change(vd)?;
        removed
    }

    pub(crate) fn restore_remembered_displays(
        &self, vd: &VirtualDisplayManager, peer: &str, name: &str, req: &[crate::proto::VdisplaySpec],
        cancelled: impl Fn() -> bool,
    ) -> vdisplay::RestoreOutcome {
        let _op = self.inner.op_lock.lock().unwrap();
        let owner = self.inner.state.lock().unwrap().as_ref()
            .map(|a| a.owner_peer_id == peer && !a.lock_failed);
        if self.is_recovering() || owner == Some(false) {
            return vdisplay::RestoreOutcome {
                snapshot: vd.owned_temporary_snapshot_matched(peer, req),
                error: (!req.is_empty()).then(|| tr("隐私屏由其他会话使用或正在恢复",
                    "Private display unavailable or recovering").into()),
            };
        }
        let private = owner.is_some();
        vd.restore_remote_displays(peer, name, req, || cancelled() || self.is_recovering() || (private && !self.is_active()), |spec| {
            let info = vd.add_remote_with_options(peer, name, DisplayKind::Temporary,
                spec.width, spec.height, spec.hz, spec.dpi_percent, !private);
            if private { self.verify_after_display_change(vd)?; }
            info
        })
    }

    /// Creates a remote virtual display serialized under `privacy.op_lock`.
    /// Rejects creation during `PendingRestore` recovery and rejects `Auto`
    /// displays when physical monitors exist (including suppressed physical
    /// monitors during active privacy mode). While privacy is active, topology
    /// persistence is disabled and woken physical monitors are re-suppressed.
    #[allow(clippy::too_many_arguments)]
    pub fn create_display(
        &self,
        vd: &VirtualDisplayManager,
        peer_id: &str,
        peer_name: &str,
        kind: DisplayKind,
        width: u16,
        height: u16,
        hz: u16,
        dpi_percent: u16,
    ) -> Result<VirtualDisplayInfo> {
        let _op = self.inner.op_lock.lock().unwrap();
        let is_recovering = self.is_recovering();
        let (privacy_active, privacy_had_physical) = {
            let st = self.inner.state.lock().unwrap();
            match st.as_ref() {
                Some(a) => (true, a.had_physical),
                None => (false, false),
            }
        };
        let decision = evaluate_create_display_policy(
            is_recovering,
            privacy_active,
            privacy_had_physical,
            kind == DisplayKind::Auto && (crate::desktop::active_rdp_session() || !confirmed_headless(Some(vd))?),
            kind,
        )?;
        let info = vd.add_remote_with_options(
            peer_id,
            peer_name,
            kind,
            width,
            height,
            hz,
            dpi_percent,
            decision.persist_topology,
        );
        if privacy_active {
            self.verify_after_display_change(vd)?;
        }
        info
    }

    // Called under op_lock, even after a driver operation returned an error: Windows may
    // already have changed the topology. Don't report a private session we cannot verify.
    fn verify_after_display_change(&self, vd: &VirtualDisplayManager) -> Result<()> {
        let target = self.inner.state.lock().unwrap().as_ref().map(|a| (a.target_vdisp_id.clone(), a.had_physical));
        let Some((id, had_physical)) = target else { return Ok(()); };
        let Err(e) = ensure_private_output(vd, &id, had_physical) else { return Ok(()); };

        crate::host::stop_desktops_for_recovery();
        // Keep the existing input guard until Windows confirms a lock; a stale
        // headless snapshot is not proof that no physical display is visible now.
        if let Err(recovery) = self.restore_locked(true, true) {
            bail!("{}: {e:#}; {recovery:#}", restore_incomplete());
        }
        Err(e.context("无法保持隐私，已停止远程画面 / Could not keep the desktop private; streaming stopped"))
    }
}
