//! Persistent mobile controller engine: LAN discovery, `rc/meet/1` handshakes,
//! connection codes (`rc1...`), self-hosted relay codes (`rcr1...`), and desktop sessions.

use std::{
    collections::{BTreeMap, HashSet},
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow};
use iroh::{Endpoint, EndpointId, RelayUrl, SecretKey, endpoint::Connection};
use rc_ident::{
    conn_code::{ConnCode, Find},
    relay_code::RelayCode,
};
use rc_audio::{SAMPLE_RATE, normalize_lossless_rate};
use rc_net::{discovery, net::selected_path_sample, read_msg};
use rc_node::peer_book::{Ask, KEEP_WAIT, KeeperState, MeetRtt, Remember, keep_wanted, keeper_state, relay_switch};
use rc_proto::proto::{
    AudioCfg, EVENT_ASK, EVENT_FORGET, EVENT_NO, EVENT_NONE, EVENT_REMEMBER, FORM_PHONE,
    FORM_TABLET, FORM_UNKNOWN, GamepadState, HOST_VOL_UNCHANGED, MEET_ALPN, Msg,
    PLATFORM_ANDROID, REFUSE_FORGOTTEN, REFUSE_UNKNOWN, THROTTLE_AWAY, VdisplayHello, VdisplaySpec, form_word,
    normalize_form, MonitorDesc, VDISP_KIND_AUTO, WIN_WATCH_FULL,
};
use rc_relay::api::{Guest, Kind as GuestKind};
use serde::Serialize;
use tokio::{
    runtime::Runtime,
    sync::{Notify, watch},
};

use crate::{
    net_util::{self, PathKind},
    store::Store,
};
use rc_viewer::{
    audio::AudioRuntime,
    session::{ActiveSession, AudioHook, Callback, LobbyEndpoint, NetHook, PeerCandidates, VdisplayHook},
};

const LAN_SCAN_INTERVAL: Duration = Duration::from_millis(2500);
const LAN_SCAN_WAIT: Duration = Duration::from_millis(700);
const LAN_FORGET: Duration = Duration::from_secs(12);
const MEET_TIMEOUT: Duration = Duration::from_secs(6);
const CODE_NET_TIMEOUT: Duration = Duration::from_secs(12);
/// How often `keep_loop` looks at the computers.
const KEEP_EVERY: Duration = Duration::from_secs(5);
const KEEP_CONNECT_WAIT: Duration = Duration::from_secs(10);
/// After this long in the background a control session ends (as if the user
/// left it); until then the host only pauses the picture.
const BACKGROUND_LIMIT: Duration = Duration::from_secs(180);
/// Stuck on a public relay without a direct path for this long: `Unreachable`
/// (matching Windows `node::UNREACHABLE_AFTER`).
const UNREACHABLE_AFTER: Duration = Duration::from_secs(10);
/// Cooldown before closing a public-only lobby connection to redial over a
/// newly available self-hosted relay.
const RELAY_UPGRADE_COOLDOWN: Duration = Duration::from_secs(20);
/// Own relays down for this long before temporarily adding public relays.
const FALLBACK_AFTER: Duration = Duration::from_secs(10);
const FALLBACK_EVERY: Duration = Duration::from_secs(5);
const GUESTS_RETRY: Duration = Duration::from_secs(30);

fn pairing_feedback(meet: Result<()>, has_direct: bool) -> Result<&'static str> {
    let mapped = meet.map_err(|e| {
        if e.is::<rc_relay::client::RelayUnreachable>() {
            rc_node::peer_book::PairingMeetError::RelayUnreachable
        } else if e.downcast_ref::<rc_relay::api::Refusal>()
            == Some(&rc_relay::api::Refusal::UnknownInvite)
        {
            rc_node::peer_book::PairingMeetError::UnknownInvite
        } else {
            rc_node::peer_book::PairingMeetError::Other(e)
        }
    });
    rc_node::peer_book::pairing_feedback(mapped, has_direct)
}

/// Decides whether a lobby connection stuck on a public relay without a direct
/// path should be closed and redialed over a self-hosted relay.
fn should_upgrade_public_relay(
    kind: PathKind,
    has_direct: bool,
    elapsed: Duration,
    peer_has_self_hosted: bool,
    own_has_self_hosted: bool,
    cooldown_ok: bool,
) -> bool {
    kind == PathKind::Public
        && !has_direct
        && cooldown_ok
        && rc_node::policy::RelayUpgradePolicy::mobile()
            .should_upgrade_public_relay(peer_has_self_hosted, own_has_self_hosted, elapsed)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PeerStatus {
    Checking,
    Online { rtt_ms: i32, path: PathKind },
    Unreachable,
    Offline,
    Refused(String),
}

struct PeerState {
    files: Option<files::Handle>,
    name: String,
    form: u8,
    lan: Option<(SocketAddr, Instant)>,
    /// Found by a LAN scan while unlisted and without a code: it is only
    /// wanted while on the LAN (Windows `Met::Lan`).
    met_lan: bool,
    saved_addrs: Vec<SocketAddr>,
    code_addrs: Vec<SocketAddr>,
    token: Option<[u8; 8]>,
    invite_relays: Vec<RelayUrl>,
    home_relays: Vec<RelayUrl>,
    reached_at: Option<SocketAddr>,
    remembered: bool,
    tell_remember: bool,
    ask: Ask,
    say_no: bool,
    status: PeerStatus,
    rtt_filter: MeetRtt,
    conn: Option<Connection>,
    /// When `conn` (current `stable_id`) first came up, for `UNREACHABLE_AFTER`.
    conn_since: Option<Instant>,
    /// Last time we closed a public-only lobby connection to upgrade to a self-hosted relay.
    last_relay_upgrade: Option<Instant>,
    /// Last time LAN discovery woke `peer_loop` to upgrade a relay-only lobby connection.
    last_lan_upgrade: Option<Instant>,
    /// Invalidates asynchronous dial and hello results when the code or network changes.
    redial_gen: u64,
    wake: Arc<Notify>,
    running: bool,
    /// Failed dials in a row; sets the redial wait (`rc_node::peer_book::redial_wait`).
    fails: u32,
    /// The open meet connection (its `stable_id`) and when `keep_loop` first saw it.
    main_since: Option<(usize, Instant)>,
    /// A second meet connection over its self-hosted relay (`keep_loop`).
    keeper: Option<Keeper>,
    /// No new keeper before this: one is on its way, or the last one failed.
    keep_after: Option<Instant>,
    keep_wait: Duration,
}

/// A meet connection that only holds a path through a computer's self-hosted
/// relay (it says no hello), so this phone stays at that relay. Closed when
/// dropped: taken, replaced, or its peer removed.
struct Keeper {
    conn: Connection,
    /// The relay's addresses it was opened for.
    relay: Vec<RelayUrl>,
    since: Instant,
    /// Its path through the relay came up.
    held: bool,
}

impl Drop for Keeper {
    fn drop(&mut self) {
        self.conn.close(0u32.into(), b"bye");
    }
}

impl PeerState {
    fn new() -> Self {
        Self {
            files: None,
            name: String::new(),
            form: FORM_UNKNOWN,
            lan: None,
            met_lan: false,
            saved_addrs: Vec::new(),
            code_addrs: Vec::new(),
            token: None,
            invite_relays: Vec::new(),
            home_relays: Vec::new(),
            reached_at: None,
            remembered: false,
            tell_remember: false,
            ask: Ask::None,
            say_no: false,
            status: PeerStatus::Checking,
            rtt_filter: MeetRtt::default(),
            conn: None,
            conn_since: None,
            last_relay_upgrade: None,
            last_lan_upgrade: None,
            redial_gen: 0,
            wake: Arc::new(Notify::new()),
            running: false,
            fails: 0,
            main_since: None,
            keeper: None,
            keep_after: None,
            keep_wait: KEEP_WAIT,
        }
    }

    fn redial(&mut self) -> Arc<Notify> {
        self.redial_gen = self.redial_gen.wrapping_add(1);
        self.fails = 0;
        self.keep_after = None;
        self.keep_wait = KEEP_WAIT;
        self.wake.clone()
    }

    fn dial_key(&self) -> (Arc<Notify>, u64) {
        (self.wake.clone(), self.redial_gen)
    }

    fn matches_dial(&self, key: &(Arc<Notify>, u64)) -> bool {
        self.redial_gen == key.1 && Arc::ptr_eq(&self.wake, &key.0)
    }

    fn replace_code(&mut self, token: [u8; 8], addrs: Vec<SocketAddr>, invite: Vec<RelayUrl>, home: &[RelayUrl]) -> Arc<Notify> {
        self.code_addrs = addrs;
        self.token = Some(token);
        self.met_lan = false;
        self.invite_relays = invite;
        if !home.is_empty() {
            self.home_relays = home.to_vec();
        }
        self.status = PeerStatus::Checking;
        self.ask = Ask::None;
        self.say_no = false;
        self.keeper = None;
        if let Some(old) = self.conn.take() {
            old.close(0u32.into(), b"redial with code");
        }
        self.redial()
    }

    fn lan_addr(&self) -> Option<SocketAddr> {
        self.lan
            .filter(|(_, t)| t.elapsed() < LAN_FORGET)
            .map(|(a, _)| a)
    }

    fn candidate_addrs(&self) -> Vec<SocketAddr> {
        let mut out = Vec::new();
        let mut push = |a: SocketAddr| {
            if !out.contains(&a) {
                out.push(a);
            }
        };
        if let Some(a) = self.reached_at {
            push(a);
        }
        for &a in &self.code_addrs {
            push(a);
        }
        for &a in &self.saved_addrs {
            push(a);
        }
        // A remembered home-LAN address is useless on mobile data.
        let mut out = net_util::usable_here(out);
        // Just seen on this LAN: always worth a try.
        if let Some(a) = self.lan_addr() {
            out.retain(|&b| b != a);
            out.insert(0, a);
        }
        out
    }

    fn candidate_relays(&self) -> Vec<RelayUrl> {
        let mut out = Vec::new();
        let mut push = |u: &RelayUrl| {
            if !out.contains(u) {
                out.push(u.clone());
            }
        };
        for u in &self.invite_relays {
            push(u);
        }
        for u in &self.home_relays {
            push(u);
        }
        out
    }

    /// Whether this peer is an unlisted LAN-only temporary computer: stay on LAN,
    /// never dial it via relays (matching Windows `node::dial_plan`).
    fn is_lan_only_temp(&self) -> bool {
        self.met_lan && !self.remembered && self.token.is_none() && self.invite_relays.is_empty()
    }

    /// The relays for a lobby dial, aligned with Windows `node::dial_plan`:
    /// peer's home/invite relays + this phone's own self-hosted relays (`own`),
    /// with every public relay on `net_util::public_round`.
    fn dial_relays(&self, own: &[RelayUrl]) -> Vec<RelayUrl> {
        if self.is_lan_only_temp() {
            return Vec::new();
        }
        let home = self.candidate_relays();
        let mut out = Vec::new();
        let mut push = |u: &RelayUrl| {
            if !out.iter().any(|x| net_util::same_relay(x, u)) {
                out.push(u.clone());
            }
        };
        for u in home.iter().chain(own) {
            push(u);
        }
        if net_util::public_round(&home, self.fails) {
            for u in net_util::public_relays() {
                push(&u);
            }
        }
        out
    }
}

#[derive(Serialize)]
struct DeviceItemJson {
    id: String,
    short_id: String,
    name: String,
    form: String,
    status: String,
    rtt_ms: i32,
    path: String,
    on_lan: bool,
    remembered: bool,
    has_self_hosted_relay: bool,
    ask: String,
    error: String,
}

#[derive(Serialize)]
struct OwnRelayJson {
    /// The relay's first URL (what `set_primary_relay` takes).
    url: String,
    host: String,
    primary: bool,
}

#[derive(Serialize)]
struct DevicesPayloadJson {
    device_id: String,
    own_relay_count: usize,
    own_relays: Vec<OwnRelayJson>,
    devices: Vec<DeviceItemJson>,
}

#[derive(Serialize)]
pub struct PasteResult {
    pub ok: bool,
    pub kind: String,
    pub message: String,
    pub device_id: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AudioStateJson {
    enabled: bool,
    volume: u8,
    last_nonzero_vol: u8,
    channels: u8,
    lossless: bool,
    active_rate_hz: u32,
    host_volume: u8,
    host_last_nonzero_vol: u8,
}

struct AudioEngineState {
    session_token: u64,
    device_id: Option<String>,
    /// App-wide playback gate (always open on Android, opt-in on iOS).
    allowed: bool,
    enabled: bool,
    volume: u8,
    last_nonzero_vol: u8,
    channels: u8,
    lossless: bool,
    active_rate_hz: u32,
    device_max_rate_hz: u32,
    host_volume: u8,
    reported_host_vol: Option<u8>,
    reported_host_muted: Option<bool>,
    last_nonzero_host_vol: u8,
    host_vol_dragging: bool,
    last_host_vol_sent: Option<Instant>,
    last_host_vol_sent_val: Option<u8>,
    last_host_vol_cmd_at: Option<Instant>,
}

impl Default for AudioEngineState {
    fn default() -> Self {
        Self {
            session_token: 0,
            device_id: None,
            allowed: true,
            enabled: true,
            volume: 100,
            last_nonzero_vol: 100,
            channels: 2,
            lossless: false,
            active_rate_hz: SAMPLE_RATE,
            device_max_rate_hz: 0,
            host_volume: HOST_VOL_UNCHANGED,
            reported_host_vol: None,
            reported_host_muted: None,
            last_nonzero_host_vol: 100,
            host_vol_dragging: false,
            last_host_vol_sent: None,
            last_host_vol_sent_val: None,
            last_host_vol_cmd_at: None,
        }
    }
}

impl AudioEngineState {
    fn display_host_volume(&self) -> u8 {
        if self.reported_host_muted == Some(true) {
            0
        } else if self.host_volume <= 100 {
            self.host_volume
        } else {
            self.reported_host_vol.unwrap_or(100).min(100)
        }
    }

    fn set_host_volume_target(&mut self, vol: u8) {
        self.reported_host_muted = None;
        self.host_volume = vol;
        if vol > 0 {
            self.last_nonzero_host_vol = vol;
        }
    }

    fn on_host_audio_state(&mut self, volume: u8, muted: bool) -> bool {
        if self.host_vol_dragging
            || self.last_host_vol_cmd_at.is_some_and(|t| t.elapsed() < Duration::from_millis(400))
        {
            return false;
        }
        let prev_display = self.display_host_volume();
        let prev_last_nz = self.last_nonzero_host_vol;
        let vol = volume.min(100);
        self.reported_host_vol = Some(vol);
        self.reported_host_muted = Some(muted);
        if vol > 0 {
            self.last_nonzero_host_vol = vol;
        }
        if !muted && self.host_volume <= 100 {
            self.host_volume = vol;
        }
        let changed = self.display_host_volume() != prev_display;
        if changed {
            self.last_host_vol_sent_val = None;
        }
        changed || self.last_nonzero_host_vol != prev_last_nz
    }

    fn is_host_muted(&self) -> bool {
        self.display_host_volume() == 0
    }

    fn to_pref(&self) -> crate::store::AudioPref {
        crate::store::AudioPref {
            enabled: self.enabled,
            volume: self.volume,
            channels: self.channels.clamp(1, 2),
            lossless: self.lossless,
            host_volume: self.host_volume,
            ..Default::default()
        }
    }

    fn playback_enabled(&self) -> bool {
        self.allowed && self.enabled
    }

    fn to_cfg(&self) -> AudioCfg {
        let mut cfg = self.to_pref().to_cfg(self.device_max_rate_hz);
        cfg.enabled = self.playback_enabled();
        // Keep the saved target, but don't unmute the host on reconnect or a stream edit.
        if self.reported_host_muted == Some(true) {
            cfg.host_volume = HOST_VOL_UNCHANGED;
        }
        cfg
    }

    fn to_json(&self) -> AudioStateJson {
        AudioStateJson {
            enabled: self.enabled,
            volume: self.volume,
            last_nonzero_vol: self.last_nonzero_vol,
            channels: self.channels.clamp(1, 2),
            lossless: self.lossless,
            active_rate_hz: self.active_rate_hz,
            host_volume: self.display_host_volume(),
            host_last_nonzero_vol: self.last_nonzero_host_vol,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingAutoVdisplay {
    session_token: u64,
    device_id: String,
    known_virtual_ids: HashSet<String>,
    mark_has_auto: bool,
    auto_mode: bool,
    custom_w: u16,
    custom_h: u16,
    custom_hz: u16,
}

struct Inner {
    secret: SecretKey,
    me: EndpointId,
    device_name: Mutex<String>,
    self_form: AtomicU8,
    store: Mutex<Store>,
    relay_active: Mutex<BTreeMap<String, RelayUrl>>,
    fallback: AtomicBool,
    endpoint: Mutex<Option<Endpoint>>,
    rebuild_lock: tokio::sync::Mutex<()>,
    peers: Mutex<BTreeMap<EndpointId, PeerState>>,
    broadcasts: Mutex<Vec<Ipv4Addr>>,
    last_lan_ifaces: Mutex<Option<Vec<(Ipv4Addr, u8)>>>,
    session: Mutex<Option<ActiveSession>>,
    session_gen: AtomicU64,
    display_save_revision: AtomicU64,
    confirmed_display_writes: Mutex<BTreeMap<String, (u64, String)>>,
    known_virtual_ids: Mutex<HashSet<String>>,
    pending_vdisplay: Mutex<Option<PendingAutoVdisplay>>,
    session_monitor_dpi: Mutex<BTreeMap<String, u16>>,
    audio: Mutex<AudioEngineState>,
    audio_runtime: Arc<AudioRuntime>,
    cb: Arc<dyn Callback>,
    /// The lobby endpoint was built without IPv6 (`net_util::ipv6_detour`).
    detoured: AtomicBool,
    /// The app is in the background (Android blocks its network unless a
    /// session's foreground service runs): no LAN scans, redials or keepers.
    /// `background_gen` tells which time (a timer from an earlier one does
    /// nothing).
    bg_tx: watch::Sender<bool>,
    background_gen: AtomicU64,
    guests_wake: Arc<Notify>,
}

impl Inner {
    fn is_background(&self) -> bool {
        *self.bg_tx.borrow()
    }
}

fn display_setting_matches(id: &str, token: u64, target: EndpointId, active_token: u64) -> bool {
    token != 0 && token == active_token && id.trim().parse::<EndpointId>().is_ok_and(|id| id == target)
}

/// Overlay accepted choices while their disk writes are still queued.
fn current_vdisplay_pref(inner: &Inner, store: &Store, device_id: &str) -> crate::store::VdisplayPref {
    let mut pref = store.vdisplay_pref(device_id);
    if let Some((_, id)) = inner.confirmed_display_writes.lock().unwrap().get(device_id) {
        pref.last_display_id.clone_from(id);
    }
    pref
}

/// A normal monitor report may refresh the preference, but must not race a pending commit.
fn save_active_display(inner: &Inner, device_id: &str, generation: u64, disp_id: &str, still_current: impl FnOnce() -> bool) -> Option<crate::store::VdisplayPref> {
    let mut store = inner.store.lock().unwrap();
    let writes = inner.confirmed_display_writes.lock().unwrap();
    if inner.session_gen.load(Ordering::SeqCst) != generation
        || !still_current()
        || writes.contains_key(device_id)
        || store.vdisplay_pref(device_id).last_display_id == disp_id
    {
        return None;
    }
    drop(writes);
    Some(store.save_vdisplay_pref(device_id, |p| p.last_display_id = disp_id.to_owned()))
}

/// Persist an accepted display even if the connection has since closed. Each device's
/// newest confirmation supersedes its older workers, not confirmations for other devices.
fn save_confirmed_display(inner: &Inner, device_id: &str, revision: u64) -> Option<crate::store::VdisplayPref> {
    let mut store = inner.store.lock().unwrap();
    let id = {
        let writes = inner.confirmed_display_writes.lock().unwrap();
        let (latest, id) = writes.get(device_id)?;
        if *latest != revision { return None; }
        id.clone()
    };
    // Keep the pending entry visible during disk I/O without holding its mutex across fsync.
    let pref = store.save_vdisplay_pref(device_id, |p| p.last_display_id = id);
    let mut writes = inner.confirmed_display_writes.lock().unwrap();
    if writes.get(device_id).is_some_and(|(latest, _)| *latest == revision) {
        writes.remove(device_id);
        Some(pref)
    } else {
        None
    }
}

fn take_session(inner: &Inner, generation: Option<u64>) -> Option<ActiveSession> {
    let mut session = inner.session.lock().unwrap();
    if generation.is_some_and(|g| session.as_ref().is_none_or(|s| s.generation != g)) {
        return None;
    }
    let old = session.take();
    *inner.pending_vdisplay.lock().unwrap() = None;
    inner.known_virtual_ids.lock().unwrap().clear();
    inner.session_monitor_dpi.lock().unwrap().clear();
    let mut audio = inner.audio.lock().unwrap();
    audio.session_token = 0;
    audio.device_id = None;
    audio.host_vol_dragging = false;
    old
}


#[path = "files.rs"]
pub mod files;

pub struct Engine {
    rt: Runtime,
    inner: Arc<Inner>,
}

impl Engine {
    pub fn start(files_dir: PathBuf, device_name: String, cb: Arc<dyn Callback>) -> Result<Self> {
        Self::start_with_audio_allowed(files_dir, device_name, cb, true)
    }

    pub fn start_with_audio_allowed(
        files_dir: PathBuf,
        device_name: String,
        cb: Arc<dyn Callback>,
        audio_allowed: bool,
    ) -> Result<Self> {
        let (eng, notices) = Self::start_deferred(files_dir, device_name, cb.clone(), audio_allowed)?;
        for msg in notices {
            cb.on_notice(0, &msg);
        }
        emit_devices(&eng.inner);
        Ok(eng)
    }

    pub fn start_deferred(
        files_dir: PathBuf,
        device_name: String,
        cb: Arc<dyn Callback>,
        audio_allowed: bool,
    ) -> Result<(Self, Vec<String>)> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(4)
            .thread_name("rc-android-rt")
            .build()?;

        let mut startup_notices = Vec::new();
        let (secret, store) = Store::load_with_notice(&files_dir, |message| {
            startup_notices.push(message.to_string());
        })?;
        let me = secret.public();
        let own_relays = store.own_relay_map_urls(&BTreeMap::new());
        rc_net::select::set_primary(store.primary_group().unwrap_or_default());

        let mut initial_peers = BTreeMap::new();
        for d in &store.data.devices {
            if let Ok(id) = d.id.parse::<EndpointId>() {
                let mut ps = PeerState::new();
                ps.name = d.name.clone();
                ps.form = d.form;
                ps.saved_addrs = d
                    .addrs
                    .iter()
                    .filter_map(|s| s.parse::<SocketAddr>().ok())
                    .collect();
                ps.home_relays = d
                    .home_relays
                    .iter()
                    .filter_map(|s| s.parse::<RelayUrl>().ok())
                    .collect();
                rc_relay::tls::learn_all(&ps.home_relays);
                ps.remembered = d.remembered;
                ps.tell_remember = d.tell_remember;
                initial_peers.insert(id, ps);
            }
        }

        let detoured = net_util::ipv6_detour().is_some();
        let ep = rt.block_on(net_util::create_endpoint(
            secret.clone(),
            &own_relays,
            detoured,
        ))?;

        let inner = Arc::new(Inner {
            secret,
            me,
            device_name: Mutex::new(device_name),
            self_form: AtomicU8::new(FORM_PHONE),
            store: Mutex::new(store),
            relay_active: Mutex::new(BTreeMap::new()),
            fallback: AtomicBool::new(false),
            endpoint: Mutex::new(Some(ep.clone())),
            rebuild_lock: tokio::sync::Mutex::new(()),
            peers: Mutex::new(initial_peers),
            broadcasts: Mutex::new(Vec::new()),
            last_lan_ifaces: Mutex::new(None),
            session: Mutex::new(None),
            session_gen: AtomicU64::new(0),
            display_save_revision: AtomicU64::new(0),
            confirmed_display_writes: Mutex::new(BTreeMap::new()),
            known_virtual_ids: Mutex::new(HashSet::new()),
            pending_vdisplay: Mutex::new(None),
            session_monitor_dpi: Mutex::new(BTreeMap::new()),
            audio: Mutex::new(AudioEngineState { allowed: audio_allowed, ..Default::default() }),
            audio_runtime: Arc::new(AudioRuntime::new(audio_allowed, 100)),
            cb,
            detoured: AtomicBool::new(detoured),
            bg_tx: watch::channel(false).0,
            background_gen: AtomicU64::new(0),
            guests_wake: Arc::new(Notify::new()),
        });

        spawn_endpoint_loops(&rt, inner.clone(), ep);

        // Start peer loops for already-saved computers.
        let ids: Vec<EndpointId> = inner.peers.lock().unwrap().keys().copied().collect();
        for id in ids {
            ensure_peer_loop(&rt, inner.clone(), id);
        }

        // Start background LAN discovery, keeper, guest-sync, and fallback loops.
        let lan_inner = inner.clone();
        rt.spawn(async move {
            lan_discovery_loop(lan_inner).await;
        });
        rt.spawn(keep_loop(inner.clone()));
        rt.spawn(guests_loop(inner.clone()));
        rt.spawn(fallback_loop(inner.clone()));

        Ok((Self { rt, inner }, startup_notices))
    }

    pub fn emit_notice(&self, message: &str) {
        self.inner.cb.on_notice(0, message);
    }

    /// A recreated ViewModel took over the callback. It starts on the device
    /// list and cannot show a session the old one left running in the
    /// background (the app was swiped away and reopened), so that session ends.
    pub fn callback_replaced(&self) {
        if self.inner.session.lock().unwrap().is_some() {
            tracing::info!("the app was reopened: ending the session its old screen left running");
        }
        self.disconnect();
        self.refresh_devices();
        for sender in self.inner.peers.lock().unwrap().values().filter_map(|p| p.files.as_ref()) {
            let _ = sender.send(files::Command::Refresh);
        }
    }

    /// Publishes the current lobby state after the app has swapped its callback table.
    pub fn refresh_devices(&self) {
        emit_devices(&self.inner);
        self.trigger_scan();
    }

    pub fn set_broadcast_addrs(&self, addrs: Vec<Ipv4Addr>) {
        *self.inner.broadcasts.lock().unwrap() = addrs;
    }

    /// Updates IPv4 reachability hints from the current mobile interface addresses.
    pub fn set_local_subnets(&self, csv: &str) {
        let subnets = csv
            .split(',')
            .filter_map(|s| {
                let (ip, prefix) = s.trim().split_once('/')?;
                let (ip, prefix) = (ip.parse::<Ipv4Addr>().ok()?, prefix.parse::<u8>().ok()?);
                // Wider than /16 is no LAN (carrier NAT); /31 and /32 have no neighbors.
                (16..=30).contains(&prefix).then_some((ip, prefix))
            })
            .collect();
        net_util::set_local_v4_subnets(subnets);
    }

    pub fn trigger_scan(&self) {
        let inner = self.inner.clone();
        self.rt.spawn(async move {
            scan_once(&inner).await;
        });
    }

    /// Sets the primary relay (one of the own relays, by any of its URLs), or
    /// clears it with an empty `url`: then every connection takes the best relay.
    pub fn set_primary_relay(&self, url: &str) {
        let group = {
            let mut st = self.inner.store.lock().unwrap();
            st.set_primary((!url.is_empty()).then_some(url));
            st.primary_group()
        };
        tracing::info!("primary relay: {}", group.as_ref().and_then(|g| g.first()).map_or_else(|| "none (best relay per connection)".to_string(), ToString::to_string));
        rc_net::select::set_primary(group.unwrap_or_default());
        redial_all(&self.inner);
        emit_devices(&self.inner);
    }

    /// Removes a self-hosted relay by any URL in its group and rebuilds the lobby endpoint.
    pub fn remove_own_relay(&self, url: &str) {
        let trimmed = url.trim();
        if trimmed.is_empty() {
            return;
        }
        let (removed, primary_group) = {
            let mut st = self.inner.store.lock().unwrap();
            let removed = st.remove_own_relay(trimmed);
            (removed, st.primary_group())
        };
        if !removed {
            return;
        }
        rc_net::select::set_primary(primary_group.unwrap_or_default());
        emit_devices(&self.inner);
        let inner = self.inner.clone();
        self.rt.spawn(async move {
            if let Err(err) = rebuild_endpoint(&inner).await {
                tracing::warn!("rebuild endpoint after removing own relay failed: {err:#}");
            }
            inner.guests_wake.notify_one();
            emit_devices(&inner);
        });
    }

    /// The phone's default network changed (Wi-Fi ⇄ mobile data, VPN on/off,
    /// new addresses). Android gives native code no such signal, so the app
    /// calls this from a `ConnectivityManager` callback.
    pub fn network_changed(&self) {
        let inner = self.inner.clone();
        self.rt.spawn(async move {
            // Clear stale LAN addresses from the previous network (matching Windows `on_addr_change`).
            {
                let mut peers = inner.peers.lock().unwrap();
                for p in peers.values_mut() {
                    p.lan = None;
                }
            }
            // The session may be redialing, or on 只走中转 with an endpoint of its own.
            if let Some(s) = inner.session.lock().unwrap().as_ref() {
                s.network_change();
            }
            if !recheck_v6(&inner).await {
                // Same endpoint: let iroh rebind, re-check relays and addresses.
                let ep = inner.endpoint.lock().unwrap().clone();
                if let Some(ep) = ep {
                    ep.network_change().await;
                }
                if inner.is_background() {
                    return;
                }
                redial_all(&inner);
            } else if inner.is_background() {
                return;
            }
            inner.guests_wake.notify_one();
            scan_once(&inner).await;
        });
    }

    /// The app came back to the foreground: redial now instead of waiting out
    /// the backoff. Android blocks a background app's network (no foreground
    /// service), so the relays have been failing and backing off up to 16 s;
    /// they retry at once too, and the DNS resolver forgets its timeouts.
    pub fn on_foreground(&self) {
        // Called on a Java thread; `check_relays` spawns for a 只走中转 line's own endpoint.
        let _guard = self.rt.enter();
        let was_background = self.inner.bg_tx.send_replace(false);
        self.inner.background_gen.fetch_add(1, Ordering::SeqCst);
        self.inner.audio_runtime.set_away(false);
        if let Some(s) = self.inner.session.lock().unwrap().as_ref() {
            if was_background {
                // The picture goes on, starting with a key frame.
                s.send(Msg::Throttle { fps: 0 });
                s.send(Msg::RequestKeyframe);
            }
            s.check_relays();
        }
        let inner = self.inner.clone();
        self.rt.spawn(async move {
            if !recheck_v6(&inner).await {
                let ep = inner.endpoint.lock().unwrap().clone();
                if let Some(ep) = ep {
                    ep.check_relays().await;
                }
                redial_all(&inner);
            }
            inner.guests_wake.notify_one();
            scan_once(&inner).await;
        });
    }

    /// The app left the screen (or the screen went off): the host pauses the
    /// picture at once; after `BACKGROUND_LIMIT` the session ends.
    pub fn on_background(&self) {
        let inner = self.inner.clone();
        inner.bg_tx.send_replace(true);
        inner.audio_runtime.set_away(true);
        let generation = inner.background_gen.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(s) = inner.session.lock().unwrap().as_ref() {
            s.send(Msg::Throttle { fps: THROTTLE_AWAY });
        }
        let mut bg_rx = inner.bg_tx.subscribe();
        let bg_sess_gen = inner.session.lock().unwrap().as_ref().map(|s| s.generation);
        self.rt.spawn(async move {
            tokio::select! {
                _ = tokio::time::sleep(BACKGROUND_LIMIT) => {}
                _ = bg_rx.wait_for(|&bg| !bg) => return,
            }
            if !inner.is_background()
                || inner.background_gen.load(Ordering::SeqCst) != generation
            {
                return;
            }
            if let Some(sess) = bg_sess_gen.and_then(|g| take_session(&inner, Some(g))) {
                let token = sess.token;
                tracing::info!("in the background for {} s: ending the session", BACKGROUND_LIMIT.as_secs());
                sess.close();
                inner
                    .cb
                    .on_session_state(token, "disconnected", "手机在后台超过 3 分钟，已断开连接");
                recheck_v6(&inner).await;
            }
        });
    }

    pub fn paste_code(&self, text: &str) -> PasteResult {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return PasteResult {
                ok: false,
                kind: "none".into(),
                message: "请先粘贴连接码或自建中转码".into(),
                device_id: None,
            };
        }

        // 1. Self-hosted relay code (`rcr1...`)
        if let Some(rc) = RelayCode::find(trimmed) {
            let inner = self.inner.clone();
            let my_name = inner.device_name.lock().unwrap().clone();
            let res = self.rt.block_on(async move {
                let urls = tokio::time::timeout(
                    CODE_NET_TIMEOUT,
                    rc_relay::client::claim(
                        &rc,
                        &inner.secret,
                        &my_name,
                        &rc_relay::tls::ca(),
                    ),
                )
                .await
                .map_err(|_| anyhow!("连接自建中转服务器超时"))??;
                {
                    let mut st = inner.store.lock().unwrap();
                    st.add_own_relay(&urls);
                }
                rebuild_endpoint(&inner).await?;
                inner.guests_wake.notify_one();
                emit_devices(&inner);
                Ok::<usize, anyhow::Error>(urls.len())
            });
            return match res {
                Ok(_) => PasteResult {
                    ok: true,
                    kind: "relay".into(),
                    message: "已加入自建中转服务器".into(),
                    device_id: None,
                },
                Err(e) => PasteResult {
                    ok: false,
                    kind: "relay".into(),
                    message: format!("加入自建中转失败: {e:#}"),
                    device_id: None,
                },
            };
        }

        // 2. Computer connection code (`rc1...`)
        if let Some((cc, _)) = ConnCode::find(trimmed) {
            if cc.device == self.inner.me {
                return PasteResult {
                    ok: false,
                    kind: "conn".into(),
                    message: "这是当前手机自己的连接码".into(),
                    device_id: None,
                };
            }
            let inner = self.inner.clone();
            let target = cc.device;
            let my_name = inner.device_name.lock().unwrap().clone();
            let previous = inner.peers.lock().unwrap().get(&target).map(PeerState::dial_key);
            let res = self.rt.block_on(async move {
                let mut invite_relays = Vec::new();
                let mut home_relays = Vec::new();
                let mut meet = Ok(());
                match &cc.find {
                    Find::Relay(urls) => {
                        rc_relay::tls::learn_all(urls);
                        meet = tokio::time::timeout(
                            CODE_NET_TIMEOUT,
                            rc_relay::client::meet(
                                urls,
                                &inner.secret,
                                &my_name,
                                &rc_relay::tls::ca(),
                                cc.device,
                                cc.token,
                            ),
                        )
                        .await
                        .unwrap_or_else(|_| Err(rc_relay::client::RelayUnreachable.into()));
                        invite_relays = urls.clone();
                        home_relays = urls.clone();
                    }
                    Find::Public(n) => {
                        if let Some(u) = net_util::public_relay(*n) {
                            home_relays.push(u);
                        }
                    }
                    Find::Nowhere => {}
                }

                let has_direct = meet.is_err() && (
                    inner.peers.lock().unwrap().get(&target).and_then(PeerState::lan_addr).is_some()
                    || !net_util::usable_here(cc.addrs.clone()).is_empty()
                );
                let feedback = pairing_feedback(meet, has_direct)?;
                let wake = {
                    let mut st = inner.store.lock().unwrap();
                    let mut peers = inner.peers.lock().unwrap();
                    let current = peers.get(&target);
                    let stale = match previous {
                        Some(ref key) => current.is_none_or(|p| !p.matches_dial(key)),
                        None => current.is_some_and(|p| p.redial_gen != 0),
                    };
                    if stale {
                        return Err(anyhow!("设备状态已更新，请重新粘贴连接码"));
                    }
                    st.upsert_device(
                        &target,
                        None,
                        cc.addrs.first().copied(),
                        &home_relays,
                        None,
                        FORM_UNKNOWN,
                    );
                    peers.entry(target).or_insert_with(PeerState::new)
                        .replace_code(cc.token, cc.addrs, invite_relays, &home_relays)
                };
                inner.guests_wake.notify_one();
                emit_devices(&inner);
                wake.notify_one();
                Ok::<_, anyhow::Error>(feedback)
            });
            return match res {
                Ok(message) => {
                    ensure_peer_loop(&self.rt, self.inner.clone(), target);
                    PasteResult {
                        ok: true,
                        kind: "conn".into(),
                        message: message.into(),
                        device_id: Some(target.to_string()),
                    }
                }
                Err(e) => PasteResult {
                    ok: false,
                    kind: "conn".into(),
                    message: e.to_string(),
                    device_id: None,
                },
            };
        }

        PasteResult {
            ok: false,
            kind: "unknown".into(),
            message: "未识别到有效的连接码（rc1...）或自建中转码（rcr1...）".into(),
            device_id: None,
        }
    }

    pub fn diagnose_network(&self, env: crate::doctor::AndroidNetInfo) -> crate::doctor::DoctorReport {
        let own_relays = self.inner.store.lock().unwrap().own_relay_groups();
        self.rt.block_on(crate::doctor::diagnose(env, own_relays))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn connect(
        &self,
        id_hex: &str,
        fit_w: u16,
        fit_h: u16,
        fps: u8,
        relay_only: bool,
        screen_w: u16,
        screen_h: u16,
        screen_hz: u16,
    ) -> Result<()> {
        self.connect_with_watch_windows(
            id_hex, fit_w, fit_h, fps, relay_only, screen_w, screen_h, screen_hz, WIN_WATCH_FULL,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn connect_with_watch_windows(
        &self,
        id_hex: &str,
        fit_w: u16,
        fit_h: u16,
        fps: u8,
        relay_only: bool,
        screen_w: u16,
        screen_h: u16,
        screen_hz: u16,
        watch_windows: u8,
    ) -> Result<()> {
        self.connect_with_watch_windows_token(
            id_hex, fit_w, fit_h, fps, relay_only, screen_w, screen_h, screen_hz, watch_windows, 0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn connect_with_watch_windows_token(
        &self,
        id_hex: &str,
        fit_w: u16,
        fit_h: u16,
        fps: u8,
        relay_only: bool,
        screen_w: u16,
        screen_h: u16,
        screen_hz: u16,
        watch_windows: u8,
        session_token: u64,
    ) -> Result<()> {
        self.connect_with_initial_display(
            id_hex, fit_w, fit_h, fps, relay_only, screen_w, screen_h, screen_hz,
            watch_windows, session_token, None,
        )
    }

    /// Use a per-connection override instead of changing the saved display before it is confirmed.
    #[allow(clippy::too_many_arguments)]
    pub fn connect_with_initial_display(
        &self,
        id_hex: &str,
        fit_w: u16,
        fit_h: u16,
        fps: u8,
        relay_only: bool,
        screen_w: u16,
        screen_h: u16,
        screen_hz: u16,
        watch_windows: u8,
        session_token: u64,
        display_override: Option<String>,
    ) -> Result<()> {
        let target: EndpointId = id_hex
            .trim()
            .parse()
            .map_err(|_| anyhow!("无效的设备 ID"))?;
        if display_override.as_ref().is_some_and(|id| id.is_empty() || session_token == 0) {
            return Err(anyhow!("An explicit display requires a nonempty ID and a nonzero session token"));
        }
        let generation = self.inner.session_gen.fetch_add(1, Ordering::SeqCst) + 1;
        // Replacing a session must not schedule the idle-only IPv6 endpoint rebuild.
        let _guard = self.rt.enter();
        if let Some(old) = take_session(&self.inner, None) {
            old.close();
        }
        let target_str = target.to_string();
        let (initial_pref, initial_audio) = {
            let st = self.inner.store.lock().unwrap();
            (
                current_vdisplay_pref(&self.inner, &st, &target_str),
                st.audio_pref(&target_str),
            )
        };
        if let Ok(json) = serde_json::to_string(&initial_pref) {
            self.inner.cb.on_vdisplay_pref(session_token, &json);
        }
        let audio_json = {
            let mut a = self.inner.audio.lock().unwrap();
            a.session_token = session_token;
            a.device_id = Some(target_str.clone());
            a.enabled = initial_audio.enabled;
            a.volume = initial_audio.volume;
            a.last_nonzero_vol = initial_audio.volume;
            a.channels = initial_audio.channels;
            a.lossless = initial_audio.lossless;
            a.active_rate_hz = SAMPLE_RATE;
            a.host_volume = initial_audio.host_volume;
            a.reported_host_vol = None;
            a.reported_host_muted = None;
            a.last_nonzero_host_vol = if initial_audio.host_volume > 0 && initial_audio.host_volume <= 100 {
                initial_audio.host_volume
            } else {
                100
            };
            a.host_vol_dragging = false;
            a.last_host_vol_sent = None;
            a.last_host_vol_sent_val = None;
            a.last_host_vol_cmd_at = None;
            self.inner.audio_runtime.set_enabled(a.playback_enabled());
            self.inner.audio_runtime.set_volume(a.volume);
            self.inner.audio_runtime.set_active_rate_hz(SAMPLE_RATE);
            self.inner
                .audio_runtime
                .set_away(self.inner.is_background());
            self.inner.audio_runtime.request_reset();
            serde_json::to_string(&a.to_json()).ok()
        };
        if let Some(json) = audio_json {
            self.inner.cb.on_audio_state(session_token, &json);
        }

        {
            let mut peers = self.inner.peers.lock().unwrap();
            if let Some(p) = peers.get_mut(&target) {
                // A tap is a manual retry: the card should not sit out a long backoff.
                p.fails = 0;
                if matches!(p.status, PeerStatus::Offline | PeerStatus::Unreachable) {
                    p.wake.notify_one();
                }
            }
        }

        let auto_spec = normalize_phone_spec(screen_w, screen_h, screen_hz);
        let inner_hello = self.inner.clone();
        let target_hello = target_str.clone();
        let inner_active = self.inner.clone();
        let inner_dpi = self.inner.clone();
        let target_dpi = target_str.clone();
        let target_mon = target_str.clone();
        let target_active = target_str;
        let inner_mon = self.inner.clone();
        let inner_vd_err = self.inner.clone();
        let vdisplay = VdisplayHook {
            save_monitor_dpi: Arc::new(move |id, dpi| {
                {
                    let mut sess_dpi = inner_dpi.session_monitor_dpi.lock().unwrap();
                    if inner_dpi.session_gen.load(Ordering::SeqCst) != generation { return; }
                    if dpi == 0 {
                        sess_dpi.remove(id);
                    } else {
                        sess_dpi.insert(id.to_owned(), dpi);
                    }
                }
                let updated = {
                    let mut st = inner_dpi.store.lock().unwrap();
                    if inner_dpi.session_gen.load(Ordering::SeqCst) != generation { return; }
                    let cur = st.vdisplay_pref(&target_dpi);
                    if cur.remember_monitor_dpi || dpi == 0 {
                        let before = cur.monitor_dpi.get(id).copied();
                        let pref = st.save_vdisplay_pref(&target_dpi, |p| {
                            if dpi == 0 {
                                p.monitor_dpi.remove(id);
                            } else {
                                p.monitor_dpi.insert(id.to_owned(), dpi);
                            }
                        });
                        if pref.monitor_dpi.get(id).copied() != before {
                            Some(pref)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };
                if let Some(pref) = updated
                    && let Ok(json) = serde_json::to_string(&pref)
                {
                    inner_dpi.cb.on_vdisplay_pref(session_token, &json);
                }
            }),
            build_hello: Arc::new(move || {
                let pref = current_vdisplay_pref(&inner_hello, &inner_hello.store.lock().unwrap(), &target_hello);
                let auto_mode = if !pref.has_auto {
                    0
                } else if pref.auto_mode {
                    1
                } else {
                    2
                };
                VdisplayHello {
                    auto_spec,
                    auto_mode,
                    saved_spec: VdisplaySpec {
                        width: pref.custom_w,
                        height: pref.custom_h,
                        hz: pref.custom_hz,
                        dpi_percent: 100,
                    },
                    last_display_id: pref.last_display_id,
                    read_only: false,
                    auto_privacy: pref.auto_privacy,
                }
            }),
            on_active_display_id: Arc::new(move |disp_id| {
                let revision = {
                    let session = inner_active.session.lock().unwrap();
                    if !session.as_ref().is_some_and(|s| s.generation == generation && s.can_commit_display()) {
                        return;
                    }
                    inner_active.display_save_revision.fetch_add(1, Ordering::SeqCst) + 1
                };
                if let Some(pref) = save_active_display(&inner_active, &target_active, generation, disp_id, || {
                    inner_active.display_save_revision.load(Ordering::SeqCst) == revision
                }) && let Ok(json) = serde_json::to_string(&pref)
                {
                    inner_active.cb.on_vdisplay_pref(session_token, &json);
                }
            }),
            on_monitors: Arc::new(move |list| {
                apply_vdisplay_monitors(&inner_mon, session_token, list);
                let pref = inner_mon.store.lock().unwrap().vdisplay_pref(&target_mon);
                if pref.remember_monitor_dpi {
                    pref.monitor_dpi
                } else {
                    BTreeMap::new()
                }
            }),
            on_vdisplay_error: Arc::new(move || {
                let mut pending = inner_vd_err.pending_vdisplay.lock().unwrap();
                if pending.as_ref().is_some_and(|p| p.session_token == session_token) {
                    *pending = None;
                }
            }),
        };

        let inner_audio_cfg = self.inner.clone();
        let inner_audio_rate = self.inner.clone();
        let inner_host_audio = self.inner.clone();
        let audio = AudioHook {
            build_cfg: Arc::new(move || inner_audio_cfg.audio.lock().unwrap().to_cfg()),
            runtime: self.inner.audio_runtime.clone(),
            on_active_rate: Arc::new(move |rate_hz| {
                let json = {
                    let mut a = inner_audio_rate.audio.lock().unwrap();
                    if a.session_token != session_token || a.device_id.is_none() {
                        return;
                    }
                    let clamped = rate_hz.clamp(44_100, 192_000);
                    if a.active_rate_hz == clamped {
                        None
                    } else {
                        a.active_rate_hz = clamped;
                        serde_json::to_string(&a.to_json()).ok()
                    }
                };
                if let Some(json) = json {
                    inner_audio_rate.cb.on_audio_state(session_token, &json);
                }
            }),
            on_host_audio_state: Arc::new(move |volume, muted| {
                let json = {
                    let mut a = inner_host_audio.audio.lock().unwrap();
                    if a.session_token != session_token || a.device_id.is_none() {
                        return;
                    }
                    if a.on_host_audio_state(volume, muted) {
                        serde_json::to_string(&a.to_json()).ok()
                    } else {
                        None
                    }
                };
                if let Some(json) = json {
                    inner_host_audio.cb.on_audio_state(session_token, &json);
                }
            }),
        };

        // Weak: the session lives in `inner`.
        let weak = Arc::downgrade(&self.inner);
        let lobby: LobbyEndpoint = Arc::new(move || weak.upgrade().and_then(|i| i.endpoint.lock().unwrap().clone()));
        // Read again on every dial: after a network change the session redials
        // with the addresses and relay addresses that work on the new network.
        let weak = Arc::downgrade(&self.inner);
        let dial_key = Arc::new(Mutex::new(None));
        let key_for_dial = dial_key.clone();
        let candidates: PeerCandidates = Arc::new(move || {
            let Some(i) = weak.upgrade() else {
                return (Vec::new(), Vec::new(), Vec::new());
            };
            let (addrs, extra) = match i.peers.lock().unwrap().get(&target) {
                Some(p) => {
                    *key_for_dial.lock().unwrap() = Some(p.dial_key());
                    let live = p
                        .conn
                        .as_ref()
                        .filter(|c| c.close_reason().is_none())
                        .and_then(net_util::direct_addr);
                    let existing = p.candidate_addrs();
                    let addrs = if live.is_some() {
                        rc_net::net::merge_live_addrs(live, p.lan_addr(), &existing)
                    } else {
                        existing
                    };
                    (addrs, p.candidate_relays())
                }
                None => (Vec::new(), Vec::new()),
            };
            (addrs, own_map_urls(&i), extra)
        });
        let weak_purge = Arc::downgrade(&self.inner);
        let on_poisoned_addrs: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(i) = weak_purge.upgrade()
                && i.session_gen.load(Ordering::SeqCst) == generation
            {
                let key = dial_key.lock().unwrap().take();
                if let Some(key) = key {
                    purge_cached_addrs(&i, &target, &key);
                }
            }
        });
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let weak = Arc::downgrade(&self.inner);
        let on_finished = move || {
            if let Some(inner) = weak.upgrade()
                && take_session(&inner, Some(generation)).is_some()
            {
                tokio::spawn(async move { recheck_v6(&inner).await; });
            }
        };
        let net = NetHook {
            create_session_endpoint: Arc::new(|secret, own, extra, relay_only, token| {
                Box::pin(async move {
                    net_util::create_session_endpoint(secret, &own, &extra, relay_only, &token).await
                })
            }),
            learn_relays: Arc::new(|relays| {
                rc_relay::tls::learn_all(relays);
            }),
        };
        let sess = ActiveSession::start(
            self.inner.secret.clone(),
            target,
            candidates,
            on_poisoned_addrs,
            fit_w,
            fit_h,
            fps,
            relay_only,
            lobby,
            vdisplay,
            audio,
            net,
            self.inner.cb.clone(),
            watch_windows,
            session_token,
            generation,
            display_override,
            on_finished,
            ready_rx,
        );
        {
            let mut slot = self.inner.session.lock().unwrap();
            if self.inner.session_gen.load(Ordering::SeqCst) != generation {
                sess.close();
                return Err(anyhow!("The connection was superseded"));
            }
            let away = self.inner.is_background();
            sess.send(Msg::Throttle { fps: if away { THROTTLE_AWAY } else { 0 } });
            *slot = Some(sess);
        }
        let inner = self.inner.clone();
        // If a rebuild was already in progress, get the endpoint only after it finishes.
        self.rt.spawn(async move {
            let _rebuild_guard = inner.rebuild_lock.lock().await;
            let _ = ready_tx.send(());
        });
        Ok(())
    }

    pub fn set_relay_only(&self, relay_only: bool) {
        if let Some(s) = self.inner.session.lock().unwrap().as_ref() {
            s.set_relay_only(relay_only);
        }
    }

    pub fn disconnect(&self) {
        // Called from a Java thread: closing spawns the endpoint shutdown on the runtime.
        let _guard = self.rt.enter();
        self.inner.session_gen.fetch_add(1, Ordering::SeqCst);
        if let Some(sess) = take_session(&self.inner, None) {
            sess.close();
            // An IPv6 change seen during the session waited for it to end.
            let inner = self.inner.clone();
            self.rt.spawn(async move {
                recheck_v6(&inner).await;
            });
        }
    }

    /// Serializes `Msg::Audio` construction and session send under `session -> audio` lock
    /// order so concurrent route-rate updates and option/volume setters cannot revert each other.
    fn send_current_audio_cfg(&self) {
        let sess = self.inner.session.lock().unwrap();
        if let Some(s) = sess.as_ref() {
            let cfg = self.inner.audio.lock().unwrap().to_cfg();
            s.send(Msg::Audio(cfg));
        }
    }

    /// Sets the app-wide playback gate without rewriting any device's audio preferences.
    pub fn set_audio_allowed(&self, allowed: bool) {
        {
            let mut a = self.inner.audio.lock().unwrap();
            if a.allowed == allowed {
                return;
            }
            a.allowed = allowed;
            self.inner.audio_runtime.set_enabled(a.playback_enabled());
            self.inner.audio_runtime.request_reset();
        }
        self.send_current_audio_cfg();
    }

    pub fn set_audio_device_rate(&self, rate_hz: i32) {
        let rate = if rate_hz <= 0 {
            0
        } else {
            normalize_lossless_rate(rate_hz as u32)
        };
        {
            let mut a = self.inner.audio.lock().unwrap();
            if a.device_max_rate_hz == rate {
                return;
            }
            a.device_max_rate_hz = rate;
        }
        self.send_current_audio_cfg();
    }

    pub fn toggle_audio_enabled(&self) {
        let (token, device_id, pref, json) = {
            let mut a = self.inner.audio.lock().unwrap();
            a.enabled = !a.enabled;
            if a.enabled && a.volume == 0 {
                a.volume = a.last_nonzero_vol.max(1);
            }
            self.inner.audio_runtime.set_enabled(a.playback_enabled());
            self.inner.audio_runtime.set_volume(a.volume);
            (
                a.session_token,
                a.device_id.clone(),
                a.to_pref(),
                serde_json::to_string(&a.to_json()).ok(),
            )
        };
        if let Some(dev_id) = device_id {
            self.inner.store.lock().unwrap().save_audio_pref(&dev_id, |p| {
                *p = pref;
            });
        }
        self.send_current_audio_cfg();
        if let Some(json) = json {
            self.inner.cb.on_audio_state(token, &json);
        }
    }

    pub fn set_audio_volume(&self, volume: i32, commit: bool) {
        let vol = volume.clamp(0, 100) as u8;
        let (token, device_id, persist_pref, send_cfg, changed, json) = {
            let mut a = self.inner.audio.lock().unwrap();
            let prev_vol = a.volume;
            let prev_en = a.enabled;
            let mut send_cfg = false;

            a.volume = vol;
            self.inner.audio_runtime.set_volume(vol);
            if vol > 0 {
                a.last_nonzero_vol = vol;
                if !a.enabled {
                    a.enabled = true;
                    self.inner.audio_runtime.set_enabled(a.playback_enabled());
                    send_cfg = true;
                }
            }

            if commit && a.volume == 0 {
                if a.enabled {
                    a.enabled = false;
                    self.inner.audio_runtime.set_enabled(false);
                    send_cfg = true;
                }
                a.volume = a.last_nonzero_vol.max(1);
                self.inner.audio_runtime.set_volume(a.volume);
            }

            let changed = commit || a.volume != prev_vol || a.enabled != prev_en;
            let persist_pref = if commit { Some(a.to_pref()) } else { None };
            (
                a.session_token,
                a.device_id.clone(),
                persist_pref,
                send_cfg,
                changed,
                if changed {
                    serde_json::to_string(&a.to_json()).ok()
                } else {
                    None
                },
            )
        };

        if let (Some(dev_id), Some(pref)) = (device_id, persist_pref) {
            self.inner.store.lock().unwrap().save_audio_pref(&dev_id, |p| {
                *p = pref;
            });
        }
        if send_cfg {
            self.send_current_audio_cfg();
        }
        if changed
            && let Some(json) = json
        {
            self.inner.cb.on_audio_state(token, &json);
        }
    }

    pub fn set_host_audio_volume(&self, volume: i32, commit: bool) {
        let vol = volume.clamp(0, 100) as u8;
        let now = Instant::now();
        let (token, device_id, persist_pref, send_cfg, json) = {
            let mut a = self.inner.audio.lock().unwrap();
            let prev_display = a.display_host_volume();
            let prev_muted = a.is_host_muted();
            let prev_last_nz = a.last_nonzero_host_vol;

            a.set_host_volume_target(vol);
            a.host_vol_dragging = !commit;
            a.last_host_vol_cmd_at = Some(now);

            let val_changed = a.last_host_vol_sent_val != Some(vol);
            let throttle_elapsed = a
                .last_host_vol_sent
                .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_millis(35));
            let should_send = val_changed && (commit || vol == 0 || throttle_elapsed);
            if should_send {
                a.last_host_vol_sent = Some(now);
                a.last_host_vol_sent_val = Some(vol);
            }

            let changed = commit
                || a.display_host_volume() != prev_display
                || a.is_host_muted() != prev_muted
                || a.last_nonzero_host_vol != prev_last_nz;
            let persist_pref = if commit { Some(a.to_pref()) } else { None };
            (
                a.session_token,
                a.device_id.clone(),
                persist_pref,
                should_send,
                if changed {
                    serde_json::to_string(&a.to_json()).ok()
                } else {
                    None
                },
            )
        };

        if let (Some(dev_id), Some(pref)) = (device_id, persist_pref) {
            self.inner.store.lock().unwrap().save_audio_pref(&dev_id, |p| {
                *p = pref;
            });
        }
        if send_cfg {
            self.send_current_audio_cfg();
        }
        if let Some(json) = json {
            self.inner.cb.on_audio_state(token, &json);
        }
    }

    pub fn toggle_host_audio_mute(&self) {
        let now = Instant::now();
        let (token, device_id, pref, json) = {
            let mut a = self.inner.audio.lock().unwrap();
            let cur = a.display_host_volume();
            if cur > 0 {
                a.last_nonzero_host_vol = cur;
                a.set_host_volume_target(0);
            } else {
                let restore = a.last_nonzero_host_vol.clamp(1, 100);
                a.set_host_volume_target(restore);
            }
            a.host_vol_dragging = false;
            a.last_host_vol_cmd_at = Some(now);
            a.last_host_vol_sent = Some(now);
            a.last_host_vol_sent_val = Some(a.host_volume);
            (
                a.session_token,
                a.device_id.clone(),
                a.to_pref(),
                serde_json::to_string(&a.to_json()).ok(),
            )
        };
        if let Some(dev_id) = device_id {
            self.inner.store.lock().unwrap().save_audio_pref(&dev_id, |p| {
                *p = pref;
            });
        }
        self.send_current_audio_cfg();
        if let Some(json) = json {
            self.inner.cb.on_audio_state(token, &json);
        }
    }

    pub fn set_audio_options(&self, lossless: bool, channels: i32) {
        let ch = channels.clamp(1, 2) as u8;
        let (token, device_id, pref, json) = {
            let mut a = self.inner.audio.lock().unwrap();
            if a.lossless == lossless && a.channels == ch {
                return;
            }
            a.lossless = lossless;
            a.channels = ch;
            (
                a.session_token,
                a.device_id.clone(),
                a.to_pref(),
                serde_json::to_string(&a.to_json()).ok(),
            )
        };
        if let Some(dev_id) = device_id {
            self.inner.store.lock().unwrap().save_audio_pref(&dev_id, |p| {
                *p = pref;
            });
        }
        self.send_current_audio_cfg();
        if let Some(json) = json {
            self.inner.cb.on_audio_state(token, &json);
        }
    }

    pub fn set_monitor_dpi(&self, id: String, dpi: u16) {
        if let Some(s) = self.inner.session.lock().unwrap().as_ref() {
            s.send(Msg::SetMonitorDpi { monitor_id: id, dpi_percent: dpi });
        }
    }

    pub fn set_remember_monitor_dpi(&self, id_hex: &str, token: u64, enabled: bool) {
        let dpi = enabled.then(|| self.inner.session_monitor_dpi.lock().unwrap().clone());
        self.save_display_setting(id_hex, token, |p| {
            p.remember_monitor_dpi = enabled;
            if let Some(dpi) = dpi {
                p.monitor_dpi.extend(dpi);
            } else {
                p.monitor_dpi.clear();
            }
        });
    }

    /// Commit the explicit target only once the caller has presented the new picture.
    pub fn confirm_initial_display(&self, token: u64) -> bool {
        let (device_id, revision) = {
            let session = self.inner.session.lock().unwrap();
            let Some(s) = session.as_ref().filter(|s| s.token == token && token != 0 && s.generation == self.inner.session_gen.load(Ordering::SeqCst)) else { return false };
            let Some(id) = s.confirm_initial_display() else { return false };
            let device_id = s.target.to_string();
            let revision = self.inner.display_save_revision.fetch_add(1, Ordering::SeqCst) + 1;
            self.inner.confirmed_display_writes.lock().unwrap().insert(device_id.clone(), (revision, id));
            (device_id, revision)
        };
        let inner = self.inner.clone();
        self.rt.spawn_blocking(move || {
            let updated = save_confirmed_display(&inner, &device_id, revision);
            if let Some(pref) = updated && let Ok(json) = serde_json::to_string(&pref) {
                inner.cb.on_vdisplay_pref(token, &json);
            }
        });
        true
    }

    pub fn select_monitor(&self, index: u8) {
        if let Some(s) = self.inner.session.lock().unwrap().as_ref() {
            s.send(Msg::SelectMonitor { index });
        }
    }

    pub fn focus_window_for_preview(&self, token: u64, hwnd: u64) {
        if let Some(s) = self.inner.session.lock().unwrap().as_ref().filter(|s| s.token == token) {
            s.focus_window_for_preview(hwnd);
        }
    }

    pub fn finish_live_preview_focus(&self, token: u64) {
        if let Some(s) = self.inner.session.lock().unwrap().as_ref().filter(|s| s.token == token) {
            s.finish_live_preview_focus();
        }
    }

    pub fn focus_window(&self, hwnd: u64) {
        if let Some(s) = self.inner.session.lock().unwrap().as_ref() {
            s.send(Msg::FocusWindow { hwnd });
        }
    }

    pub fn move_window_to_monitor(&self, hwnd: u64, monitor: u8) {
        if let Some(s) = self.inner.session.lock().unwrap().as_ref() {
            s.send(Msg::MoveWindowToMonitor { hwnd, monitor });
        }
    }

    pub fn set_watch_windows(&self, mode: u8) {
        if let Some(s) = self.inner.session.lock().unwrap().as_ref() {
            s.send(Msg::WatchWindows { mode });
        }
    }

    pub fn send_text(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Some(s) = self.inner.session.lock().unwrap().as_ref() {
            s.send_input(Msg::TextInput {
                text: text.to_string(),
            });
        }
    }

    pub fn request_keyframe(&self) {
        if let Some(s) = self.inner.session.lock().unwrap().as_ref() {
            s.send(Msg::RequestKeyframe);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_quality(
        &self,
        fit_w: u16,
        fit_h: u16,
        short: u16,
        fps: u8,
        kbps: u32,
        yuv444: bool,
        auto_fps: bool,
    ) {
        if let Some(s) = self.inner.session.lock().unwrap().as_ref() {
            s.send(Msg::Quality(rc_proto::proto::Quality {
                fit_w,
                fit_h,
                short,
                fps,
                kbps,
                yuv444,
                auto_fps,
            }));
        }
    }

    pub fn send_mouse_move(&self, x: u16, y: u16) {
        if let Some(s) = self.inner.session.lock().unwrap().as_ref() {
            s.send_input(Msg::MouseMove { x, y });
        }
    }

    pub fn send_mouse_button(&self, button: u8, down: bool) {
        if let Some(s) = self.inner.session.lock().unwrap().as_ref() {
            s.send_input(Msg::MouseButton { button, down });
        }
    }

    pub fn send_touch_frame(&self, frame: rc_proto::proto::TouchFrame) {
        if let Some(s) = self.inner.session.lock().unwrap().as_ref() {
            s.send_input(Msg::TouchFrame(frame));
        }
    }

    pub fn send_pen(&self, phase: u8, x: u16, y: u16, pressure: u16, tilt_x: i8, tilt_y: i8, flags: u8) {
        if let Some(s) = self.inner.session.lock().unwrap().as_ref() {
            s.send_input(Msg::Pen {
                phase,
                x,
                y,
                pressure,
                tilt_x,
                tilt_y,
                flags,
            });
        }
    }

    pub fn send_gamepad_state(&self, state: GamepadState) {
        if let Some(s) = self.inner.session.lock().unwrap().as_ref() {
            s.send_input(Msg::GamepadState(state));
        }
    }

    pub fn send_mouse_delta(&self, dx: i16, dy: i16) {
        if let Some(s) = self.inner.session.lock().unwrap().as_ref() {
            s.send_input(Msg::MouseDelta { dx, dy });
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_virtual_display(
        &self,
        id_hex: &str,
        follow_controller: bool,
        width: u16,
        height: u16,
        hz: u16,
        mark_has_auto: bool,
        is_auto_kind: bool,
    ) {
        let w = (width & !1).max(2);
        let h = (height & !1).max(2);
        let hz = hz.clamp(60, 240);
        let sess = self.inner.session.lock().unwrap();
        let Some(s) = sess.as_ref() else {
            return;
        };
        if (mark_has_auto || is_auto_kind)
            && let Ok(target) = id_hex.trim().parse::<EndpointId>()
        {
            let known = self.inner.known_virtual_ids.lock().unwrap().clone();
            *self.inner.pending_vdisplay.lock().unwrap() = Some(PendingAutoVdisplay {
                session_token: s.token,
                device_id: target.to_string(),
                known_virtual_ids: known,
                mark_has_auto,
                auto_mode: follow_controller,
                custom_w: w,
                custom_h: h,
                custom_hz: hz,
            });
        }
        s.send(Msg::VirtualDisplayCreate {
            width: w,
            height: h,
            hz,
            dpi_percent: 100,
            auto: is_auto_kind,
        });
    }

    pub fn close_virtual_display(&self, id: &str) {
        if let Some(s) = self.inner.session.lock().unwrap().as_ref() {
            s.send(Msg::VirtualDisplayClose { id: id.to_string() });
        }
    }

    pub fn install_virtual_display_driver(&self) {
        if let Some(s) = self.inner.session.lock().unwrap().as_ref() {
            s.send(Msg::VirtualDisplayDriverInstall);
        }
    }

    pub fn install_gamepad_driver(&self) {
        if let Some(s) = self.inner.session.lock().unwrap().as_ref() {
            s.send(Msg::GamepadDriverInstall);
        }
    }

    pub fn set_privacy_screen(&self, on: bool) {
        if let Some(s) = self.inner.session.lock().unwrap().as_ref() {
            s.send(Msg::SetPrivacyScreen { on });
        }
    }

    fn save_display_setting(&self, id: &str, token: u64, update: impl FnOnce(&mut crate::store::VdisplayPref)) {
        let (target, generation) = {
            let guard = self.inner.session.lock().unwrap();
            let Some(s) = guard.as_ref().filter(|s| display_setting_matches(id, token, s.target, s.token)) else {
                return;
            };
            (s.target, s.generation)
        };
        let pref = {
            let mut store = self.inner.store.lock().unwrap();
            if self.inner.session_gen.load(Ordering::SeqCst) != generation { return; }
            store.save_vdisplay_pref(&target.to_string(), update)
        };
        if let Ok(json) = serde_json::to_string(&pref) {
            self.inner.cb.on_vdisplay_pref(token, &json);
        }
    }

    pub fn set_auto_privacy(&self, id_hex: &str, on: bool) {
        let Some(token) = self.inner.session.lock().unwrap().as_ref().map(|s| s.token) else { return };
        self.set_session_auto_privacy(id_hex, token, on);
    }

    pub fn set_session_auto_privacy(&self, id_hex: &str, token: u64, on: bool) {
        self.save_display_setting(id_hex, token, |p| p.auto_privacy = on);
    }

    pub fn set_lock_on_disconnect(&self, id_hex: &str, token: u64, on: bool) {
        self.save_display_setting(id_hex, token, |p| p.lock_on_disconnect = on);
        self.send_lock_on_disconnect(id_hex, token, on);
    }

    pub fn send_lock_on_disconnect(&self, id_hex: &str, token: u64, on: bool) {
        if let Some(s) = self.inner.session.lock().unwrap().as_ref()
            && display_setting_matches(id_hex, token, s.target, s.token)
            && s.generation == self.inner.session_gen.load(Ordering::SeqCst)
        {
            s.send(Msg::SetLockOnDisconnect { on });
        }
    }

    pub fn send_wheel(&self, delta: i16, horizontal: bool) {
        if let Some(s) = self.inner.session.lock().unwrap().as_ref() {
            s.send_input(Msg::Wheel { delta, horizontal });
        }
    }

    pub fn send_key(&self, scan: u16, down: bool) {
        if let Some(s) = self.inner.session.lock().unwrap().as_ref() {
            s.send_input(Msg::Key { scan, down });
        }
    }

    pub fn send_release_all(&self) {
        if let Some(s) = self.inner.session.lock().unwrap().as_ref() {
            s.send(Msg::ReleaseAll);
        }
    }

    pub fn send_clipboard(&self, format: u8, data: Vec<u8>) {
        if !rc_viewer::clipboard::validate_payload(format, data.len()) {
            return;
        }
        if let Some(s) = self.inner.session.lock().unwrap().as_ref() {
            s.send_clipboard(format, data);
        }
    }

    pub fn remember_device(&self, id_hex: &str) {
        let Ok(target) = id_hex.trim().parse::<EndpointId>() else {
            return;
        };
        enum Act {
            None,
            Both,
            Asked(Arc<Notify>),
        }
        let act = {
            let mut st = self.inner.store.lock().unwrap();
            if st.is_remembered(&target) {
                Act::None
            } else {
                st.clear_forgotten(&target);
                let mut peers = self.inner.peers.lock().unwrap();
                match peers.get_mut(&target) {
                    Some(p) if p.ask == Ask::In => {
                        befriend(&mut st, p, target, true, &self.inner.guests_wake);
                        Act::Both
                    }
                    Some(p) => {
                        p.ask = Ask::Out;
                        p.say_no = false;
                        Act::Asked(p.wake.clone())
                    }
                    None => Act::None,
                }
            }
        };
        match act {
            Act::Both => {
                let name = shown_name(&self.inner, &target);
                self.inner.cb.on_notice(0, &format!("已和「{name}」互相记住"));
                emit_devices(&self.inner);
            }
            Act::Asked(wake) => {
                wake.notify_one();
                emit_devices(&self.inner);
            }
            Act::None => {}
        }
    }

    pub fn agree_remember(&self, id_hex: &str) {
        let Ok(target) = id_hex.trim().parse::<EndpointId>() else {
            return;
        };
        {
            let mut st = self.inner.store.lock().unwrap();
            let mut peers = self.inner.peers.lock().unwrap();
            let Some(p) = peers.get_mut(&target).filter(|p| p.ask == Ask::In) else { return };
            befriend(&mut st, p, target, true, &self.inner.guests_wake);
        }
        let name = shown_name(&self.inner, &target);
        self.inner.cb.on_notice(0, &format!("已和「{name}」互相记住"));
        emit_devices(&self.inner);
    }

    pub fn refuse_remember(&self, id_hex: &str) {
        let Ok(target) = id_hex.trim().parse::<EndpointId>() else {
            return;
        };
        let wake = {
            let mut peers = self.inner.peers.lock().unwrap();
            peers
                .get_mut(&target)
                .filter(|p| p.ask == Ask::In)
                .map(|p| {
                    p.ask = Ask::None;
                    p.say_no = true;
                    p.wake.clone()
                })
        };
        if let Some(w) = wake {
            w.notify_one();
            emit_devices(&self.inner);
        }
    }

    pub fn cancel_remember(&self, id_hex: &str) {
        let Ok(target) = id_hex.trim().parse::<EndpointId>() else {
            return;
        };
        let wake = {
            let mut peers = self.inner.peers.lock().unwrap();
            peers
                .get_mut(&target)
                .filter(|p| p.ask == Ask::Out)
                .map(|p| {
                    p.ask = Ask::None;
                    p.say_no = true;
                    p.wake.clone()
                })
        };
        if let Some(w) = wake {
            w.notify_one();
            emit_devices(&self.inner);
        }
    }

    pub fn retry_device(&self, id_hex: &str) {
        let Ok(target) = id_hex.trim().parse::<EndpointId>() else {
            return;
        };
        let wake = {
            let mut peers = self.inner.peers.lock().unwrap();
            peers.get_mut(&target).map(|p| {
                if let Some(c) = p.conn.take() {
                    c.close(0u32.into(), b"retry");
                }
                p.status = PeerStatus::Checking;
                p.redial()
            })
        };
        if let Some(w) = wake {
            w.notify_one();
            emit_devices(&self.inner);
        }
    }

    /// Rename this phone. Computers learn names during the meet handshake, so every
    /// live meet connection is redialed to show the new name right away.
    pub fn set_device_name(&self, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        {
            let mut cur = self.inner.device_name.lock().unwrap();
            if *cur == name {
                return;
            }
            *cur = name.to_string();
        }
        let wakes: Vec<_> = {
            let mut peers = self.inner.peers.lock().unwrap();
            peers
                .values_mut()
                .filter_map(|p| {
                    let c = p.conn.take()?;
                    c.close(0u32.into(), b"rename");
                    Some(p.redial())
                })
                .collect()
        };
        for w in wakes {
            w.notify_one();
        }
    }

    /// Sets this Android device's hardware form factor (`FORM_PHONE` or `FORM_TABLET`)
    /// so peers show the right icon. Redials live meet connections if it changed.
    pub fn set_self_form(&self, form: u8) {
        let normalized = match form {
            FORM_TABLET => FORM_TABLET,
            _ => FORM_PHONE,
        };
        let prev = self.inner.self_form.swap(normalized, Ordering::Relaxed);
        if prev == normalized {
            return;
        }
        let wakes: Vec<_> = {
            let mut peers = self.inner.peers.lock().unwrap();
            peers
                .values_mut()
                .filter_map(|p| {
                    let c = p.conn.take()?;
                    c.close(0u32.into(), b"form");
                    Some(p.redial())
                })
                .collect()
        };
        for w in wakes {
            w.notify_one();
        }
    }

    /// Sets or clears a local display alias for peer `id_hex`.
    pub fn rename_device(&self, id_hex: &str, alias: &str) {
        let Ok(target) = id_hex.trim().parse::<EndpointId>() else {
            return;
        };
        let id_str = target.to_string();
        let changed = self.inner.store.lock().unwrap().set_alias(&id_str, alias);
        if changed {
            emit_devices(&self.inner);
        }
    }

    pub fn forget_device(&self, id_hex: &str) {
        let Ok(target) = id_hex.trim().parse::<EndpointId>() else {
            return;
        };
        let wake = {
            let mut st = self.inner.store.lock().unwrap();
            let was_remembered = st.is_remembered(&target);
            if was_remembered {
                st.mark_forgotten(&target);
            } else {
                st.remove_device(&target);
            }
            let mut peers = self.inner.peers.lock().unwrap();
            if let Some(sender) = peers.get_mut(&target).and_then(|p| p.files.take()) {
                let _ = sender.send(files::Command::Stop);
            }
            if was_remembered {
                peers.get_mut(&target).map(|p| {
                    p.remembered = false;
                    p.tell_remember = false;
                    p.ask = Ask::None;
                    p.say_no = false;
                    p.keeper = None;
                    p.token = None;
                    p.invite_relays.clear();
                    // Close an incoming connection opened by the peer (matching Windows
                    // `drop_guest`) so it redials, receives REFUSE_FORGOTTEN, and drops us.
                    if let Some(c) = p.conn.take_if(|c| c.side().is_server()) {
                        c.close(0u32.into(), b"forgotten");
                        p.conn_since = None;
                        p.file_peer_offline();
                    }
                    p.redial()
                })
            } else {
                if let Some(p) = peers.get_mut(&target) {
                    reset_peer_for_lan(p);
                    if p.lan_addr().is_none() {
                        if let Some(c) = p.conn.take() {
                            c.close(0u32.into(), b"removed");
                        }
                        peers.remove(&target);
                    }
                }
                None
            }
        };
        if let Some(w) = wake {
            w.notify_one();
        }
        self.inner.guests_wake.notify_one();
        emit_devices(&self.inner);
    }
}

/// The own relays the lobby endpoint is at, each at its active address.
fn own_map_urls(inner: &Inner) -> Vec<RelayUrl> {
    let active = inner.relay_active.lock().unwrap().clone();
    inner.store.lock().unwrap().own_relay_map_urls(&active)
}

async fn rebuild_endpoint(inner: &Arc<Inner>) -> Result<()> {
    let _rebuild_guard = inner.rebuild_lock.lock().await;
    rebuild_endpoint_locked(inner).await
}

async fn rebuild_endpoint_locked(inner: &Arc<Inner>) -> Result<()> {
    // Close the old endpoint BEFORE binding the new one (matching Windows `renew`)
    // so the relay never sees two endpoints with the same device key at once.
    let old = inner.endpoint.lock().unwrap().take();
    if let Some(ep) = old {
        let _ = tokio::time::timeout(Duration::from_millis(1500), ep.close()).await;
    }
    let own = own_map_urls(inner);
    let detoured = inner.detoured.load(Ordering::SeqCst);
    // The new endpoint starts without the public relays `fallback_loop` may have added.
    inner.fallback.store(false, Ordering::SeqCst);
    let new_ep = net_util::create_endpoint(inner.secret.clone(), &own, detoured).await?;
    let ep_for_loops = new_ep.clone();
    *inner.endpoint.lock().unwrap() = Some(new_ep);
    spawn_endpoint_loops_current(inner.clone(), ep_for_loops);
    let wakes: Vec<Arc<Notify>> = inner
        .peers
        .lock()
        .unwrap()
        .values_mut()
        .map(|p| {
            // Connections and keepers ran on the old endpoint.
            p.conn = None;
            p.conn_since = None;
            p.keeper = None;
            p.redial()
        })
        .collect();
    for w in wakes {
        w.notify_one();
    }
    Ok(())
}

/// Every computer is tried again now instead of after its backoff, and so is
/// a keeper that did not get through (on another network a relay that did
/// not answer may answer now).
fn redial_all(inner: &Arc<Inner>) {
    let wakes: Vec<Arc<Notify>> = inner
        .peers
        .lock()
        .unwrap()
        .values_mut()
        .map(PeerState::redial)
        .collect();
    for w in wakes {
        w.notify_one();
    }
}

/// The lobby endpoint takes part in IPv6 or not from its start
/// (`net_util::ipv6_detour`). When the answer changed (a VPN came or went, a
/// router handing out ULA), a new endpoint, once no session runs: the cards go
/// offline for a moment and come back. True if it rebuilt.
async fn recheck_v6(inner: &Arc<Inner>) -> bool {
    let now = net_util::ipv6_detour().is_some();
    if now == inner.detoured.load(Ordering::SeqCst) {
        return false;
    }
    let _rebuild_guard = inner.rebuild_lock.lock().await;
    if now == inner.detoured.load(Ordering::SeqCst) || inner.session.lock().unwrap().is_some() {
        return false;
    }
    if inner
        .detoured
        .compare_exchange(!now, now, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return false;
    }
    match rebuild_endpoint_locked(inner).await {
        Ok(()) => true,
        Err(_) => {
            inner.detoured.store(!now, Ordering::SeqCst);
            false
        }
    }
}

/// `home`'s self-hosted relays (the computer's home as last heard), if any.
fn their_relay(home: &[RelayUrl]) -> Option<Vec<RelayUrl>> {
    let own: Vec<RelayUrl> = home
        .iter()
        .filter(|u| net_util::public_index(u).is_none())
        .cloned()
        .collect();
    (!own.is_empty()).then_some(own)
}

/// Parks while the app is in the background.
/// Returns `Some(false)` if already foreground, `Some(true)` after waking from
/// a background pause, or `None` if the watch channel closed.
async fn wait_foreground(bg_rx: &mut watch::Receiver<bool>) -> Option<bool> {
    if !*bg_rx.borrow_and_update() {
        return Some(false);
    }
    bg_rx.wait_for(|&bg| !bg).await.ok().map(|_| true)
}

/// Sleeps for `dur` while the app remains in the foreground.
/// Returns `Some(true)` if the full duration completed in the foreground,
/// `Some(false)` if the app entered the background first, or `None` if closed.
async fn sleep_while_foreground(dur: Duration, bg_rx: &mut watch::Receiver<bool>) -> Option<bool> {
    tokio::select! {
        biased;
        res = bg_rx.wait_for(|&bg| bg) => res.ok().map(|_| false),
        _ = tokio::time::sleep(dur) => Some(true),
    }
}

/// iroh keeps a relay that is not its home only while it sends through it,
/// and idles its connection there out after 60 s. So while a computer whose
/// home is a self-hosted relay is online, this phone stays at that relay too
/// (the computer dials this phone through its own relay), without making it
/// its home or telling others of it. The meet connection usually has a path
/// through it; when it has none (the relay restarted, the phone changed
/// networks), a keeper opens one: a second meet connection that says no
/// hello. Tried again later and later while it does not get through. Same
/// rule as the Windows app (`node::keep_loop`).
async fn keep_loop(inner: Arc<Inner>) {
    let mut bg_rx = inner.bg_tx.subscribe();
    loop {
        match sleep_while_foreground(KEEP_EVERY, &mut bg_rx).await {
            None => break,
            Some(false) => {
                if wait_foreground(&mut bg_rx).await.is_none() {
                    break;
                }
                continue;
            }
            Some(true) => {}
        }
        let Some(ep) = inner.endpoint.lock().unwrap().clone() else {
            continue;
        };
        let home = ep.addr().relay_urls().next().cloned();
        let mut dial = Vec::new();
        {
            let st = inner.store.lock().unwrap();
            let own = st.own_relay_urls();
            let at_own = home
                .as_ref()
                .is_some_and(|h| own.iter().any(|o| net_util::same_relay(o, h)));
            let mut peers = inner.peers.lock().unwrap();
            let now = Instant::now();
            for (id, p) in peers.iter_mut() {
                let main = p
                    .conn
                    .as_ref()
                    .filter(|c| c.close_reason().is_none())
                    .cloned();
                let prev = p.main_since;
                p.main_since = main.as_ref().map(|c| match prev {
                    Some((sid, t)) if sid == c.stable_id() => (sid, t),
                    _ => (c.stable_id(), now),
                });
                let id_str = id.to_string();
                let listed_or_code =
                    st.data.devices.iter().any(|d| d.id == id_str) || p.token.is_some();
                let want = match &main {
                    Some(c) if !at_own && listed_or_code => their_relay(&p.home_relays).filter(|r| {
                        keep_wanted(
                            net_util::through_relay(c, r),
                            p.main_since.map(|(_, t)| t.elapsed()),
                        )
                    }),
                    _ => None,
                };
                if let (Some(r), Some(k)) = (&want, &mut p.keeper)
                    && k.relay == *r
                {
                    let state = keeper_state(
                        k.conn.close_reason().is_none(),
                        net_util::through_relay(&k.conn, r),
                        k.since.elapsed(),
                    );
                    match state {
                        KeeperState::Holds => {
                            if !k.held {
                                k.held = true;
                                p.keep_wait = KEEP_WAIT;
                            }
                            continue;
                        }
                        KeeperState::Opening => continue,
                        KeeperState::Failed => {}
                    }
                }
                // Not wanted any more (offline, at a public relay, the main
                // connection got its path back) or failed: dropping closes it.
                p.keeper = None;
                if let Some(r) = want
                    && p.keep_after.is_none_or(|t| now >= t)
                {
                    p.keep_after = Some(now + p.keep_wait);
                    p.keep_wait = rc_node::peer_book::keep_wait(p.keep_wait);
                    dial.push((*id, r, p.dial_key()));
                }
            }
        }
        for (id, relay, key) in dial {
            tokio::spawn(keep_dial(inner.clone(), ep.clone(), id, relay, key));
        }
    }
}

/// Opens a keeper to `id` over `relay` only (see `keep_loop`).
async fn keep_dial(inner: Arc<Inner>, ep: Endpoint, id: EndpointId, relay: Vec<RelayUrl>, key: (Arc<Notify>, u64)) {
    rc_relay::tls::learn_all(&relay);
    let target = net_util::endpoint_addr(id, &[], &relay);
    let Ok(Ok(conn)) = tokio::time::timeout(KEEP_CONNECT_WAIT, ep.connect(target, MEET_ALPN)).await
    else {
        return;
    };
    let mut peers = inner.peers.lock().unwrap();
    match peers.get_mut(&id) {
        Some(p) if p.matches_dial(&key) && p.keeper.is_none() => {
            p.keeper = Some(Keeper {
                conn,
                relay,
                since: Instant::now(),
                held: false,
            })
        }
        _ => conn.close(0u32.into(), b"bye"),
    }
}

fn guest_roster(st: &Store) -> Option<Vec<Guest>> {
    st.data.devices.iter().map(|d| {
        let id = d.id.parse::<EndpointId>().ok()?;
        let kind = if d.remembered { GuestKind::Trusted } else { GuestKind::Temp };
        Some(Guest::new(id, d.name.clone(), kind).with_form(d.form))
    }).collect()
}

/// Pushes the device list to all own self-hosted relays, returns `true` when
/// every relay accepted it. Kicked guests returned by a relay are forgotten.
async fn sync_own_relay_guests(inner: &Arc<Inner>) -> bool {
    let (relay_groups, guests, mut sent) = {
        let st = inner.store.lock().unwrap();
        let groups = st.own_relay_groups();
        if groups.is_empty() { return true; }
        let Some(guests) = guest_roster(&st) else {
            tracing::warn!("cannot sync guests: invalid device ID in local roster");
            return false;
        };
        let peers = inner.peers.lock().unwrap();
        let sent: BTreeMap<_, _> = guests.iter().filter_map(|g| {
            peers.get(&g.id).map(|p| (g.id, p.dial_key()))
        }).collect();
        (groups, guests, sent)
    };
    let ca = rc_relay::tls::ca();
    let mut all_ok = true;
    let mut dropped_any = Vec::new();
    for g in relay_groups {
        match rc_relay::client::set_guests(&g, &inner.secret, &ca, &guests).await {
            Ok(dropped) => dropped_any.extend(dropped),
            Err(e) => {
                tracing::info!("sync guests to {} failed: {e:#}", g[0]);
                all_ok = false;
            }
        }
    }
    if !dropped_any.is_empty() {
        for id in dropped_any {
            let name = shown_name(inner, &id);
            {
                let mut st = inner.store.lock().unwrap();
                let mut peers = inner.peers.lock().unwrap();
                let Some(key) = sent.remove(&id) else { continue };
                if peers.get(&id).is_none_or(|p| !p.matches_dial(&key)) { continue; }
                forget_peer_local(&mut st, &mut peers, &id, &inner.guests_wake);
            }
            inner.cb.on_notice(0, &format!("中转服务器已移除了「{name}」"));
        }
        emit_devices(inner);
    }
    all_ok
}

/// Keeps own self-hosted relays' guest rosters in sync: runs on startup,
/// whenever the device list or network changes, and retries every `GUESTS_RETRY`
/// while any relay failed (matching Windows `guests_loop`).
async fn guests_loop(inner: Arc<Inner>) {
    loop {
        if inner.is_background() {
            inner.guests_wake.notified().await;
            continue;
        }
        let ok = sync_own_relay_guests(&inner).await;
        if ok {
            inner.guests_wake.notified().await;
        } else {
            tokio::select! {
                _ = inner.guests_wake.notified() => {}
                _ = tokio::time::sleep(GUESTS_RETRY) => {}
            }
        }
    }
}

/// Temporarily adds public relays to the lobby endpoint when all own relays
/// have been unreachable for `FALLBACK_AFTER`, and removes them once any own
/// relay answers again (matching Windows `fallback_loop`). While the endpoint
/// is at none of its own relays, each one is asked at all its addresses, and
/// one answering at another address than the one in use (an IPv6 address on
/// IPv4-only Wi-Fi) moves there, as on Windows.
async fn fallback_loop(inner: Arc<Inner>) {
    let mut bg_rx = inner.bg_tx.subscribe();
    let mut down_since: Option<Instant> = None;
    let mut pending = BTreeMap::new();
    loop {
        match sleep_while_foreground(FALLBACK_EVERY, &mut bg_rx).await {
            None => break,
            Some(false) => {
                down_since = None;
                pending.clear();
                if wait_foreground(&mut bg_rx).await.is_none() {
                    break;
                }
                continue;
            }
            Some(true) => {}
        }
        let groups = inner.store.lock().unwrap().own_relay_groups();
        if groups.is_empty() {
            down_since = None;
            pending.clear();
            inner.fallback.store(false, Ordering::SeqCst);
            continue;
        }
        let Some(ep) = inner.endpoint.lock().unwrap().clone() else {
            pending.clear();
            continue;
        };
        let fallback = inner.fallback.load(Ordering::SeqCst);
        let own_urls = own_map_urls(&inner);
        let on_own = ep
            .addr()
            .relay_urls()
            .any(|h| own_urls.iter().any(|o| net_util::same_relay(o, h)));
        if on_own && !fallback {
            down_since = None;
            pending.clear();
            continue;
        }
        let ca = rc_relay::tls::ca();
        let active = inner.relay_active.lock().unwrap().clone();
        let mut probes = tokio::task::JoinSet::new();
        let background_gen = inner.background_gen.load(Ordering::SeqCst);
        for g in groups.iter().cloned() {
            let ca = ca.clone();
            let cur = rc_node::peer_book::active_url(&g, &active).unwrap();
            probes.spawn(async move {
                let result = rc_relay::client::ping_rtt_url(&g, &ca, Duration::from_secs(3)).await;
                let up = result.is_ok();
                let alternative = if let Ok((winner, _)) = result && winner != cur {
                    let dead = rc_relay::client::ping_rtt(std::slice::from_ref(&cur), &ca, Duration::from_secs(2)).await.is_err();
                    Some((cur, winner, dead))
                } else {
                    None
                };
                (g[0].to_string(), up, alternative)
            });
        }
        let mut any_up = false;
        let mut moved = Vec::new();
        pending.retain(|key, _| groups.iter().any(|g| g[0].to_string() == *key));
        while let Some(res) = probes.join_next().await {
            let Ok((key, up, alternative)) = res else {
                pending.clear();
                continue;
            };
            any_up |= up;
            if let Some((cur, at)) = relay_switch(&mut pending, &key, alternative) {
                moved.push((key, cur, at));
            }
        }
        let _rebuild = inner.rebuild_lock.lock().await;
        if inner.is_background() || background_gen != inner.background_gen.load(Ordering::SeqCst)
            || ep.is_closed() || groups != inner.store.lock().unwrap().own_relay_groups()
        {
            down_since = None;
            pending.clear();
            continue;
        }
        let mut changed = !moved.is_empty();
        for (key, cur, at) in moved {
            tracing::info!("relay {key}: switching endpoint address {cur} -> {at}");
            inner.relay_active.lock().unwrap().insert(key, at.clone());
            ep.remove_relay(&cur).await;
            ep.insert_relay(at.clone(), Arc::new(iroh::RelayConfig::from(at).keep_connected())).await;
        }
        if any_up {
            down_since = None;
            if fallback {
                tracing::info!("an own relay answers again: removing temporary public relays");
                for u in net_util::public_relays() {
                    ep.remove_relay(&u).await;
                }
                inner.fallback.store(false, Ordering::SeqCst);
                changed = true;
            }
        } else if !fallback {
            let since = *down_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= FALLBACK_AFTER {
                tracing::info!(
                    "no own relay connected for {} s: temporarily adding public relays",
                    since.elapsed().as_secs()
                );
                for u in net_util::public_relays() {
                    ep.insert_relay(u.clone(), Arc::new(iroh::RelayConfig::from(u))).await;
                }
                inner.fallback.store(true, Ordering::SeqCst);
                changed = true;
            }
        }
        if changed {
            redial_all(&inner);
        }
    }
}

async fn lan_discovery_loop(inner: Arc<Inner>) {
    let mut bg_rx = inner.bg_tx.subscribe();
    let mut wait_first = false;
    loop {
        // Android blocks a background app's network: park until foreground.
        match wait_foreground(&mut bg_rx).await {
            None => break,
            // `on_foreground()` already runs an immediate `scan_once`; wait a
            // full interval before resuming periodic scans.
            Some(true) => wait_first = true,
            Some(false) => {}
        }
        if wait_first {
            match sleep_while_foreground(LAN_SCAN_INTERVAL, &mut bg_rx).await {
                None => break,
                Some(false) => continue,
                Some(true) => {}
            }
        }
        scan_once(&inner).await;
        wait_first = true;
    }
}

async fn scan_once(inner: &Arc<Inner>) {
    let live_ifaces = net_util::local_lan_v4_ifaces();
    let iface_key: Vec<(Ipv4Addr, u8)> = live_ifaces.iter().map(|&(ip, p, _)| (ip, p)).collect();
    let ifaces_changed = {
        let mut last = inner.last_lan_ifaces.lock().unwrap();
        let changed = last.as_ref().is_some_and(|prev| prev != &iface_key);
        *last = Some(iface_key);
        changed
    };
    // Tethering / hotspot toggles do not trigger ConnectivityManager's default network callback;
    // when local LAN interfaces appear or vanish while no desktop session runs, refresh iroh too.
    if ifaces_changed && inner.session.lock().unwrap().is_none() {
        let ep = inner.endpoint.lock().unwrap().clone();
        if let Some(ep) = ep {
            ep.network_change().await;
        }
    }

    let ifaces: Vec<(Ipv4Addr, Ipv4Addr)> = live_ifaces
        .iter()
        .map(|&(ip, _, bcast)| (ip, bcast))
        .collect();
    let broadcasts = inner.broadcasts.lock().unwrap().clone();
    let found = match discovery::scan_ifaces(LAN_SCAN_WAIT, &inner.me, &ifaces, &broadcasts).await {
        Ok(v) => v,
        Err(_) => return,
    };
    let now = Instant::now();
    let mut new_ids = Vec::new();
    let mut try_direct = Vec::new();
    let mut changed = false;
    {
        let mut st = inner.store.lock().unwrap();
        let mut peers = inner.peers.lock().unwrap();
        for f in found {
            if matches!(f.form, rc_proto::proto::FORM_PHONE | rc_proto::proto::FORM_TABLET) {
                continue;
            }
            let forgotten = st.is_forgotten(&f.id);
            let p = peers.entry(f.id).or_insert_with(|| {
                if !forgotten {
                    changed = true;
                }
                PeerState { met_lan: !forgotten, ..PeerState::new() }
            });
            if p.name.is_empty() && !f.name.is_empty() {
                p.name = f.name.clone();
                if !forgotten {
                    changed = true;
                }
            }
            if f.form != FORM_UNKNOWN && p.form != f.form {
                p.form = f.form;
                if !forgotten {
                    changed = true;
                }
                let id_str = f.id.to_string();
                if st.data.devices.iter().any(|d| d.id == id_str) {
                    st.upsert_device(&f.id, None, None, &[], None, f.form);
                }
            }
            let was_seen = p.lan.is_some();
            let addr_changed = p.lan.is_none_or(|(a, _)| a != f.addr);
            p.lan = Some((f.addr, now));
            let no_direct = p
                .conn
                .as_ref()
                .filter(|c| c.close_reason().is_none())
                .is_some_and(|c| !net_util::has_direct_path(c));
            if let Some(conn) = p.conn.as_ref().filter(|c| c.close_reason().is_none())
                && (!was_seen || addr_changed || !net_util::has_direct_path(conn))
            {
                try_direct.push((f.id, f.addr));
            }
            let lan_upgrade = no_direct
                && (!was_seen
                    || addr_changed
                    || p.last_lan_upgrade
                        .is_none_or(|t| t.elapsed() >= RELAY_UPGRADE_COOLDOWN));
            if lan_upgrade {
                p.last_lan_upgrade = Some(now);
            }
            if addr_changed || lan_upgrade || matches!(p.status, PeerStatus::Offline) || forgotten {
                if addr_changed && !forgotten {
                    changed = true;
                }
                // It answered on the LAN: worth a dial now, whatever the backoff. For a
                // pending-delete (`forgotten`) peer, waking lets `peer_loop` deliver
                // `EVENT_FORGET` and clear the tombstone (matching Windows `discovery_loop`).
                p.fails = 0;
                p.wake.notify_one();
            }
            if !p.running {
                p.running = true;
                new_ids.push((f.id, p.wake.clone()));
            }
        }
        // Expire stale LAN-only peers that are no longer online.
        for p in peers.values_mut() {
            if p.lan.is_some_and(|(_, t)| t.elapsed() >= LAN_FORGET) {
                p.lan = None;
                changed = true;
            }
        }
        // A computer only met on the LAN goes with it (as on Windows), unless
        // it is connected or asking.
        peers.retain(|_, p| {
            let gone = p.is_lan_only_temp()
                && p.lan.is_none()
                && matches!(p.ask, Ask::None)
                && p.conn.as_ref().is_none_or(|c| c.close_reason().is_some());
            if gone {
                p.wake.notify_one();
                changed = true;
            }
            !gone
        });
    }
    if !try_direct.is_empty()
        && let Some(ep) = inner.endpoint.lock().unwrap().clone()
    {
        for (id, addr) in try_direct {
            ep.try_direct_addr(id, addr);
        }
    }
    for (id, wake) in new_ids {
        tokio::spawn(peer_loop(inner.clone(), id, wake));
    }
    if changed {
        emit_devices(inner);
    }
}

fn spawn_endpoint_loops(rt: &Runtime, inner: Arc<Inner>, ep: Endpoint) {
    let _guard = rt.enter();
    spawn_endpoint_loops_current(inner, ep);
}

fn spawn_endpoint_loops_current(inner: Arc<Inner>, ep: Endpoint) {
    let accept_inner = inner.clone();
    let accept_ep = ep.clone();
    tokio::spawn(async move {
        accept_loop(accept_inner, accept_ep).await;
    });
    tokio::spawn(async move {
        let r = discovery::respond_until_closed(ep, move |_asker| {
            if inner.is_background() {
                return None;
            }
            let name = inner.device_name.lock().unwrap().clone();
            let form = inner.self_form.load(Ordering::Relaxed);
            Some((name, form))
        })
        .await;
        if let Err(e) = r {
            tracing::info!("LAN discovery responder off: UDP port {}: {e}", discovery::PORT);
        }
    });
}

async fn accept_loop(inner: Arc<Inner>, ep: Endpoint) {
    while let Some(incoming) = ep.accept().await {
        let inner = inner.clone();
        tokio::spawn(async move {
            let Ok(conn) = incoming.await else {
                return;
            };
            if conn.alpn() == MEET_ALPN {
                serve_meet(inner, conn).await;
            } else {
                conn.close(0u32.into(), b"unsupported");
            }
        });
    }
}

async fn next_hi(
    conn: &Connection,
) -> Result<Option<((String, String, Option<[u8; 8]>, u8, u8, u8), iroh::endpoint::SendStream)>> {
    let (send, mut recv) = match conn.accept_bi().await {
        Ok(s) => s,
        Err(_) => return Ok(None),
    };
    let msg = tokio::time::timeout(Duration::from_secs(5), read_msg(&mut recv)).await??;
    match msg {
        Msg::MeetHi {
            name,
            home,
            token,
            event,
            platform,
            form,
            ..
        } => Ok(Some(((name, home, token, event, platform, form), send))),
        _ => Err(anyhow!("unexpected meet message")),
    }
}

async fn serve_meet(inner: Arc<Inner>, conn: Connection) {
    let from = conn.remote_id();
    if from == inner.me {
        conn.close(0u32.into(), b"self");
        return;
    }
    loop {
        match next_hi(&conn).await {
            Ok(Some(((name, home, token, event, platform, form), mut send))) => {
                let forget = event == EVENT_FORGET && token.is_none();
                let wait_lan = !forget && token.is_none() && net_util::lan_addr(&conn).is_none() && {
                    let st = inner.store.lock().unwrap();
                    let peers = inner.peers.lock().unwrap();
                    !st.is_remembered(&from)
                        && !st.is_forgotten(&from)
                        && !peers.get(&from).is_some_and(|p| !p.is_lan_only_temp())
                };
                if wait_lan {
                    let _ = net_util::wait_lan_addr(&conn, Duration::from_millis(1500)).await;
                }
                let reply = on_hi(&inner, from, &conn, name, home, event, platform, form, forget);
                let refused_forgotten =
                    matches!(reply, Msg::MeetRefuse { reason } if reason == REFUSE_FORGOTTEN);
                if send.write_all(&reply.encode()).await.is_err() {
                    break;
                }
                let _ = send.finish();
                if refused_forgotten {
                    let mut st = inner.store.lock().unwrap();
                    if !st.is_forgotten(&from) { break; }
                    st.clear_forgotten(&from);
                    let mut peers = inner.peers.lock().unwrap();
                    if let Some(p) = peers.get_mut(&from) {
                        reset_peer_for_lan(p);
                        if p.lan_addr().is_none() {
                            p.conn = None;
                            p.conn_since = None;
                            peers.remove(&from);
                        }
                    }
                }
                emit_devices(&inner);
                if forget || refused_forgotten {
                    break;
                }
            }
            _ => break,
        }
    }
    let mut changed = false;
    {
        let mut peers = inner.peers.lock().unwrap();
        if let Some(p) = peers.get_mut(&from)
            && p.conn
                .as_ref()
                .is_some_and(|c| c.stable_id() == conn.stable_id())
        {
            p.conn = None;
            p.file_peer_offline();
            p.wake.notify_one();
            changed = true;
        }
    }
    if changed {
        emit_devices(&inner);
    }
}

fn home_str_for(inner: &Inner, ep: Option<&Endpoint>) -> String {
    let own = inner.store.lock().unwrap().own_relay_urls();
    if !own.is_empty() {
        net_util::url_list(&own)
    } else if let Some(ep) = ep {
        ep.addr()
            .relay_urls()
            .next()
            .map(ToString::to_string)
            .unwrap_or_default()
    } else {
        String::new()
    }
}

fn shown_name(inner: &Inner, id: &EndpointId) -> String {
    let id_str = id.to_string();
    if let Some(alias) = inner.store.lock().unwrap().alias_for(&id_str) {
        return alias.to_string();
    }
    if let Some(p) = inner.peers.lock().unwrap().get(id)
        && !p.name.is_empty()
    {
        return p.name.clone();
    }
    id_str.chars().take(8).collect()
}

fn wish_for(st: &Store, id: &EndpointId, p: &PeerState) -> u8 {
    p.ask.wish(st.is_forgotten(id), st.is_remembered(id) || p.remembered, p.tell_remember, p.say_no)
}

fn befriend(st: &mut Store, p: &mut PeerState, id: EndpointId, tell: bool, guests: &Notify) {
    p.remembered = true;
    p.tell_remember = tell;
    p.ask = Ask::None;
    p.say_no = false;
    st.upsert_device(&id, Some(&p.name), p.reached_at, &p.home_relays, Some(true), p.form);
    st.set_tell_remember(&id, tell);
    p.wake.notify_one();
    guests.notify_one();
}

/// Clears stale cached direct addresses for `id` (both in memory and persisted
/// store) after an active QUIC handshake abort from a poisoned IP, while
/// keeping any fresh live LAN discovery address intact.
fn purge_cached_addrs(inner: &Inner, id: &EndpointId, key: &(Arc<Notify>, u64)) -> bool {
    let mut st = inner.store.lock().unwrap();
    let mut peers = inner.peers.lock().unwrap();
    let Some(p) = peers.get_mut(id).filter(|p| p.matches_dial(key)) else { return false };
    let changed = st.clear_addrs(id) || !p.saved_addrs.is_empty() || !p.code_addrs.is_empty() || p.reached_at.is_some();
    p.saved_addrs.clear();
    p.code_addrs.clear();
    p.reached_at = None;
    changed
}

fn reset_peer_for_lan(p: &mut PeerState) {
    if let Some(tx) = p.files.take() { let _ = tx.send(files::Command::Stop); }
    p.remembered = false;
    p.tell_remember = false;
    p.ask = Ask::None;
    p.say_no = false;
    p.code_addrs.clear();
    p.saved_addrs.clear();
    p.home_relays.clear();
    p.invite_relays.clear();
    p.token = None;
    p.reached_at = None;
    p.keeper = None;
    p.met_lan = true;
    p.redial().notify_one();
}

fn forget_peer_local(st: &mut Store, peers: &mut BTreeMap<EndpointId, PeerState>, id: &EndpointId, guests: &Notify) {
    st.remove_device(id);
    if let Some(p) = peers.get_mut(id) {
        reset_peer_for_lan(p);
        if p.lan_addr().is_none() {
            if let Some(c) = p.conn.take() {
                c.close(0u32.into(), b"forgotten");
            }
            peers.remove(id);
        }
    }
    guests.notify_one();
}

// Commit the handshake under the same store → peers locks as its dial check.
// UI callbacks run only after both locks are released.
fn heard(
    st: &mut Store,
    peers: &mut BTreeMap<EndpointId, PeerState>,
    from: EndpointId,
    event: u8,
    guests: &Notify,
) -> Option<String> {
    let p = peers.get_mut(&from)?;
    let listed = st.is_remembered(&from) || p.remembered;
    let ask = p.ask;
    let name = || if p.name.is_empty() { from.to_string().chars().take(8).collect() } else { p.name.clone() };
    match ask.heard(event, listed, p.say_no) {
        Remember::Tell => {
            if !p.tell_remember {
                p.tell_remember = true;
                st.set_tell_remember(&from, true);
                p.wake.notify_one();
            }
        }
        Remember::Accept => {
            let name = name();
            befriend(st, p, from, event == EVENT_ASK, guests);
            return Some(if event == EVENT_ASK {
                format!("已和「{name}」互相记住")
            } else {
                format!("「{name}」同意了，已互相记住")
            });
        }
        Remember::Prompt => {
            p.ask = Ask::In;
            return Some(format!("「{}」想记住这台手机", name()));
        }
        Remember::Declined => {
            p.ask = Ask::None;
            if listed {
                st.remove_device(&from);
                p.remembered = false;
                p.tell_remember = false;
                guests.notify_one();
            }
            if ask == Ask::Out || listed {
                return Some(format!("「{}」没有同意", name()));
            }
        }
        Remember::Forget => {
            let name = name();
            forget_peer_local(st, peers, &from, guests);
            return Some(format!("「{name}」把这台手机删除了"));
        }
        Remember::Ignore => {}
    }
    None
}

fn on_hi(
    inner: &Arc<Inner>,
    from: EndpointId,
    conn: &Connection,
    name: String,
    home: String,
    event: u8,
    platform: u8,
    form: u8,
    forget: bool,
) -> Msg {
    let ep = inner.endpoint.lock().unwrap().clone();
    let home_reply = home_str_for(inner, ep.as_ref());
    let shown = shown_name(inner, &from);
    let my_form = inner.self_form.load(Ordering::Relaxed);

    if forget {
        let notify = {
            let mut st = inner.store.lock().unwrap();
            let mut peers = inner.peers.lock().unwrap();
            let had = st.is_remembered(&from);
            forget_peer_local(&mut st, &mut peers, &from, &inner.guests_wake);
            had
        };
        if notify {
            inner.cb.on_notice(0, &format!("「{shown}」把这台手机删除了"));
        }
        return Msg::MeetWelcome {
            name: inner.device_name.lock().unwrap().clone(),
            home: home_reply,
            event: EVENT_NONE,
            platform: PLATFORM_ANDROID,
            form: my_form,
            version: env!("CARGO_PKG_VERSION").into(),
            direct_wan_candidates: Vec::new(),
        };
    }

    if rc_proto::proto::is_mobile(platform, form) {
        return Msg::MeetRefuse {
            reason: REFUSE_UNKNOWN,
        };
    }

    let mut st = inner.store.lock().unwrap();
    if st.is_forgotten(&from) {
        return Msg::MeetRefuse {
            reason: REFUSE_FORGOTTEN,
        };
    }

    let lan_direct = net_util::lan_addr(conn);
    let mut peers = inner.peers.lock().unwrap();
    let known_or_lan = st.is_remembered(&from)
        || peers
            .get(&from)
            .is_some_and(|p| p.lan_addr().is_some() || !p.is_lan_only_temp())
        || lan_direct.is_some();
    if !known_or_lan {
        return Msg::MeetRefuse {
            reason: REFUSE_UNKNOWN,
        };
    }

    let parsed_home = net_util::parse_relay_urls(&home);
    let direct = net_util::direct_addr(conn);
    let sample = selected_path_sample(conn);
    let peer_form = normalize_form(platform, form);
    let mut spawn_id = None;
    let mut wake_existing = None;
    {
        let p = peers.entry(from).or_insert_with(|| PeerState {
            met_lan: lan_direct.is_some(),
            ..PeerState::new()
        });
        if let Some(a) = lan_direct {
            p.lan = Some((a, Instant::now()));
        }
        if !name.is_empty() {
            p.name = name.clone();
        }
        if peer_form != FORM_UNKNOWN {
            p.form = peer_form;
        }
        rc_relay::tls::learn_all(&parsed_home);
        if !parsed_home.is_empty() {
            p.home_relays = parsed_home.clone();
        }
        if direct.is_some() {
            p.reached_at = direct;
        }
        p.fails = 0;
        if p.conn.as_ref().is_none_or(|c| c.close_reason().is_some()) {
            p.conn = Some(conn.clone());
            p.conn_since = Some(Instant::now());
            p.rtt_filter.reset();
            let (kind, rtt) = p.rtt_filter.sample(sample);
            p.status = PeerStatus::Online {
                rtt_ms: rtt.round() as i32,
                path: kind,
            };
            if p.running {
                wake_existing = Some(p.wake.clone());
            }
        }
        if !p.running {
            p.running = true;
            spawn_id = Some(p.wake.clone());
        }
    }
    if peer_form != FORM_UNKNOWN || !name.is_empty() || direct.is_some() || !parsed_home.is_empty() {
        let id_str = from.to_string();
        if st.data.devices.iter().any(|d| d.id == id_str) {
            st.upsert_device(&from, Some(&name), direct, &parsed_home, None, peer_form);
        }
    }
    let notice = heard(&mut st, &mut peers, from, event, &inner.guests_wake);
    let mine = if let Some(p) = peers.get_mut(&from) {
        p.file_hint(inner, from, event);
        let mine = wish_for(&st, &from, p);
        if mine == EVENT_NO { p.say_no = false; }
        mine
    } else {
        EVENT_NONE
    };
    drop(peers);
    drop(st);
    if let Some(w) = wake_existing {
        w.notify_one();
    }
    if let Some(wake) = spawn_id {
        tokio::spawn(peer_loop(inner.clone(), from, wake));
    }
    if let Some(msg) = notice {
        inner.cb.on_notice(0, &msg);
    }

    Msg::MeetWelcome {
        name: inner.device_name.lock().unwrap().clone(),
        home: home_reply,
        event: mine,
        platform: PLATFORM_ANDROID,
        form: my_form,
        version: env!("CARGO_PKG_VERSION").into(),
        direct_wan_candidates: Vec::new(),
    }
}

fn ensure_peer_loop(rt: &Runtime, inner: Arc<Inner>, id: EndpointId) {
    let wake = {
        let mut peers = inner.peers.lock().unwrap();
        let Some(p) = peers.get_mut(&id).filter(|p| !p.running) else { return };
        p.running = true;
        p.wake.clone()
    };
    rt.spawn(peer_loop(inner, id, wake));
}

async fn peer_loop(inner: Arc<Inner>, id: EndpointId, wake: Arc<Notify>) {
    let mut settled_path: Option<(usize, PathKind)> = None;
    // The connection this loop dialed. A computer answers hellos only on
    // connections it accepted, so one it dialed in (`on_hi`) shows the card
    // but is never used for a hello.
    let mut own: Option<usize> = None;

    loop {
        let Some(ep) = inner.endpoint.lock().unwrap().clone() else {
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        };

        let own_relays = own_map_urls(&inner);
        let (addrs, relays, lan_fallback, token, existing_conn, key, event) = {
            let st = inner.store.lock().unwrap();
            let peers = inner.peers.lock().unwrap();
            // Gone, or deleted and added again (that entry has its own loop).
            let Some(p) = peers.get(&id).filter(|p| Arc::ptr_eq(&p.wake, &wake)) else { return };
            let relays = p.dial_relays(&own_relays);
            let lan_fallback: Vec<SocketAddr> = if relays.is_empty() {
                p.lan_addr().into_iter().collect()
            } else {
                Vec::new()
            };
            (
                p.candidate_addrs(),
                relays,
                lan_fallback,
                p.token,
                p.conn
                    .as_ref()
                    .filter(|c| c.close_reason().is_none() && own == Some(c.stable_id()))
                    .cloned(),
                p.dial_key(),
                wish_for(&st, &id, p),
            )
        };

        let conn = match existing_conn {
            Some(c) => c,
            None => {
                if addrs.is_empty() && relays.is_empty() {
                    // Keep a pending deletion until an authenticated reply, even off-LAN.
                    tokio::select! {
                        _ = wake.notified() => {}
                        _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                    }
                    continue;
                }
                if inner.is_background() {
                    // The network is blocked in the background: no dial (and no
                    // backoff growing) until the app is back (`redial_all`).
                    wake.notified().await;
                    continue;
                }
                // The peer's relays may be pinned self-signed ones (`?rc-cert=`).
                rc_relay::tls::learn_all(&relays);
                tracing::info!("dialing {} ({} addresses, {} relays)", id.fmt_short(), addrs.len(), relays.len());
                let outcome = rc_net::net::connect_with_fallback(
                    &ep,
                    id,
                    &addrs,
                    &relays,
                    &lan_fallback,
                    MEET_ALPN,
                    MEET_TIMEOUT,
                    || None,
                )
                .await;
                if outcome.poisoned_addrs && purge_cached_addrs(&inner, &id, &key) {
                    tracing::info!(
                        "{}: purged stale cached direct addresses after handshake abort",
                        id.fmt_short()
                    );
                }
                match outcome.result {
                    rc_net::net::DialResult::Connected(c) => {
                        if !inner.peers.lock().unwrap().get(&id).is_some_and(|p| p.matches_dial(&key)) {
                            c.close(0u32.into(), b"superseded");
                            continue;
                        }
                        own = Some(c.stable_id());
                        c
                    }
                    other => {
                        match other {
                            rc_net::net::DialResult::Failed(e) => tracing::info!("{} not reached: {e:#}", id.fmt_short()),
                            _ => tracing::info!("{} not reached within {} s", id.fmt_short(), MEET_TIMEOUT.as_secs()),
                        }
                        let wait = {
                            let mut peers = inner.peers.lock().unwrap();
                            let Some(p) = peers.get_mut(&id).filter(|p| p.matches_dial(&key)) else { continue };
                            // An incoming connection established meanwhile still shows the card.
                            if p.conn.as_ref().is_none_or(|c| c.close_reason().is_some()) {
                                p.file_peer_offline();
                                p.rtt_filter.reset();
                                p.conn = None;
                            }
                            p.fails = p.fails.saturating_add(1);
                            rc_node::peer_book::redial_wait(p.fails)
                        };
                        emit_devices(&inner);
                        // LAN discovery, an incoming hello, a tap, the app coming
                        // to the foreground or a network change wake it early.
                        tokio::select! {
                            _ = wake.notified() => {}
                            _ = tokio::time::sleep(wait) => {}
                        }
                        continue;
                    }
                }
            }
        };

        let home_str = home_str_for(&inner, Some(&ep));

        let hi = Msg::MeetHi {
            name: inner.device_name.lock().unwrap().clone(),
            home: home_str,
            token,
            event,
            platform: PLATFORM_ANDROID,
            form: inner.self_form.load(Ordering::Relaxed),
            version: env!("CARGO_PKG_VERSION").into(),
            direct_wan_candidates: Vec::new(),
        };

        match meet_ask(&conn, &hi).await {
            Ok(Msg::MeetWelcome {
                name,
                home,
                event: reply_ev,
                platform,
                form,
                ..
            }) => {
                if event == EVENT_FORGET || rc_proto::proto::is_mobile(platform, form) {
                    {
                        let mut st = inner.store.lock().unwrap();
                        let mut peers = inner.peers.lock().unwrap();
                        let Some(p) = peers.get_mut(&id).filter(|p| p.matches_dial(&key)) else { continue };
                        if event == EVENT_FORGET && !st.is_forgotten(&id) { continue; }
                        p.conn = None;
                        p.conn_since = None;
                        if event == EVENT_FORGET {
                            p.status = PeerStatus::Checking;
                            forget_peer_local(&mut st, &mut peers, &id, &inner.guests_wake);
                        } else if st.is_remembered(&id) {
                            p.file_peer_offline();
                        } else {
                            peers.remove(&id);
                        }
                    }
                    conn.close(0u32.into(), if event == EVENT_FORGET { b"forgotten" } else { b"mobile" });
                    emit_devices(&inner);
                    continue;
                }

                let sample = selected_path_sample(&conn);
                let direct = net_util::direct_addr(&conn);
                let parsed_home = net_util::parse_relay_urls(&home);
                let peer_form = normalize_form(platform, form);
                let (is_remembered, has_lan, path_kind, rtt_ms, notice) = {
                    let mut st = inner.store.lock().unwrap();
                    let mut peers = inner.peers.lock().unwrap();
                    let Some(p) = peers.get_mut(&id).filter(|p| p.matches_dial(&key)) else { continue };
                    if !name.is_empty() {
                        p.name = name.clone();
                    }
                    if peer_form != FORM_UNKNOWN {
                        p.form = peer_form;
                    }
                    rc_relay::tls::learn_all(&parsed_home);
                    if !parsed_home.is_empty() {
                        p.home_relays = parsed_home.clone();
                    }
                    if direct.is_some() {
                        p.reached_at = direct;
                    }
                    p.token = None;
                    p.invite_relays.clear();
                    if event == EVENT_REMEMBER {
                        p.tell_remember = false;
                    }
                    if event == EVENT_NO {
                        p.say_no = false;
                    }
                    if p.conn.as_ref().is_none_or(|c| c.stable_id() != conn.stable_id()) {
                        p.rtt_filter.reset();
                        p.conn_since = Some(Instant::now());
                    }
                    p.fails = 0;
                    p.conn = Some(conn.clone());
                    let has_direct = net_util::has_direct_path(&conn);
                    let (path_kind, shown_rtt) = p.rtt_filter.sample(sample);
                    let stuck = path_kind == PathKind::Public
                        && !has_direct
                        && p.conn_since.is_some_and(|t| t.elapsed() >= UNREACHABLE_AFTER);
                    p.status = if stuck {
                        PeerStatus::Unreachable
                    } else {
                        PeerStatus::Online { rtt_ms: shown_rtt.round() as i32, path: path_kind }
                    };
                    p.file_hint(&inner, id, reply_ev);
                    let flags = (p.remembered, p.lan_addr().is_some());
                    if event == EVENT_REMEMBER {
                        st.set_tell_remember(&id, false);
                    }
                    let notice = heard(&mut st, &mut peers, id, reply_ev, &inner.guests_wake);
                    let in_store = st.data.devices.iter().any(|d| d.id == id.to_string());
                    if in_store
                        && (!name.is_empty()
                            || direct.is_some()
                            || !parsed_home.is_empty()
                            || peer_form != FORM_UNKNOWN)
                    {
                        st.upsert_device(&id, Some(&name), direct, &parsed_home, None, peer_form);
                    }
                    (flags.0, flags.1, path_kind, sample.map_or(0.0, |(_, _, ms)| ms), notice)
                };
                if let Some(msg) = notice {
                    inner.cb.on_notice(0, &msg);
                }
                emit_devices(&inner);
                if reply_ev == EVENT_FORGET { continue; }

                let mut last_settle = Instant::now();
                // Once per connection and path: a path that really is slow
                // stays slow, and settling it again at every hello only adds
                // a burst of datagrams every ~12 s.
                let path = (conn.stable_id(), path_kind);
                if rtt_ms > 240.0 && settled_path != Some(path) {
                    settled_path = Some(path);
                    tokio::spawn(rc_net::net::settle_rtt(conn.clone()));
                }

                // Warmup ticks: poll every 500 ms for the first 4 s (8 rounds), then every 2 s.
                // Total idle period stays ~12 s for normal peers (~6 s for untrusted LAN peers).
                let warmup_rounds = 8u32;
                let steady_rounds = if !is_remembered && has_lan { 1u32 } else { 4u32 };
                let total_rounds = warmup_rounds + steady_rounds;
                let mut rounds = 0u32;
                loop {
                    let interval = if rounds < warmup_rounds {
                        Duration::from_millis(500)
                    } else {
                        Duration::from_secs(2)
                    };
                    tokio::select! {
                        reason = conn.closed() => {
                            tracing::info!("meet connection to {} closed: {reason}", id.fmt_short());
                            {
                                let mut peers = inner.peers.lock().unwrap();
                                if let Some(p) = peers.get_mut(&id).filter(|p| p.matches_dial(&key))
                                    && p.conn.as_ref().is_some_and(|c| c.stable_id() == conn.stable_id())
                                {
                                    p.conn = None;
                                    p.rtt_filter.reset();
                                    p.file_peer_offline();
                                }
                            }
                            emit_devices(&inner);
                            break;
                        }
                        _ = wake.notified() => {
                            let st = inner.store.lock().unwrap();
                            let peers = inner.peers.lock().unwrap();
                            if peers.get(&id).is_none_or(|p| {
                                !p.matches_dial(&key) || p.token.is_some() || p.conn.is_none() || wish_for(&st, &id, p) != EVENT_NONE
                            }) {
                                break;
                            }
                        }
                        _ = tokio::time::sleep(interval) => {
                            let sample = selected_path_sample(&conn);
                            let has_direct = net_util::has_direct_path(&conn);
                            let direct_now = net_util::direct_addr(&conn);
                            if sample.is_some_and(|(_, _, rtt)| rtt > 280.0) && last_settle.elapsed() >= Duration::from_secs(15) {
                                last_settle = Instant::now();
                                tokio::spawn(rc_net::net::settle_rtt(conn.clone()));
                            }
                            let own_now = own_map_urls(&inner);
                            let mut changed = false;
                            let mut upgrade_relay = false;
                            {
                                let mut st = inner.store.lock().unwrap();
                                let mut peers = inner.peers.lock().unwrap();
                                let Some(p) = peers.get_mut(&id).filter(|p| p.matches_dial(&key)) else { break };
                                if p.conn.as_ref().is_none_or(|c| c.stable_id() != conn.stable_id()) { break; }
                                let (kind, rtt) = p.rtt_filter.sample(sample);
                                if let Some(a) = direct_now
                                    && p.reached_at != Some(a)
                                {
                                    p.reached_at = Some(a);
                                    if p.remembered {
                                        st.upsert_device(&id, None, Some(a), &[], None, FORM_UNKNOWN);
                                    }
                                }
                                let elapsed = p.conn_since.map(|t| t.elapsed()).unwrap_or(Duration::ZERO);
                                let stuck = kind == PathKind::Public
                                    && !has_direct
                                    && elapsed >= UNREACHABLE_AFTER;
                                let peer_has_self_hosted =
                                    net_util::has_self_hosted_relay(&[], &p.candidate_relays());
                                let own_has_self_hosted =
                                    net_util::has_self_hosted_relay(&own_now, &[]);
                                let cooldown_ok = p
                                    .last_relay_upgrade
                                    .is_none_or(|t| t.elapsed() >= RELAY_UPGRADE_COOLDOWN);
                                if should_upgrade_public_relay(
                                    kind,
                                    has_direct,
                                    elapsed,
                                    peer_has_self_hosted,
                                    own_has_self_hosted,
                                    cooldown_ok,
                                ) {
                                    p.last_relay_upgrade = Some(Instant::now());
                                    p.conn = None;
                                    p.conn_since = None;
                                    p.fails = 0;
                                    upgrade_relay = true;
                                } else {
                                    let shown_rtt = rtt.round() as i32;
                                    let next = if stuck {
                                        PeerStatus::Unreachable
                                    } else {
                                        PeerStatus::Online { rtt_ms: shown_rtt, path: kind }
                                    };
                                    if p.status != next {
                                        p.status = next;
                                        changed = true;
                                    }
                                }
                            }
                            if upgrade_relay {
                                tracing::info!(
                                    "{} stuck on public relay while self-hosted relay exists: redialing",
                                    id.fmt_short()
                                );
                                conn.close(0u32.into(), b"upgrade_relay");
                                break;
                            }
                            if changed {
                                emit_devices(&inner);
                            }
                            rounds += 1;
                            if rounds >= total_rounds {
                                break;
                            }
                        }
                    }
                }
            }
            Ok(Msg::MeetRefuse { reason }) => {
                tracing::info!(
                    "{} refused the hello: {}",
                    id.fmt_short(),
                    rc_node::peer_book::refusal_text(reason)
                );
                conn.close(0u32.into(), b"refused");
                let mut notice = None;
                let wait = {
                    let mut st = inner.store.lock().unwrap();
                    let mut peers = inner.peers.lock().unwrap();
                    let Some(p) = peers.get_mut(&id).filter(|p| p.matches_dial(&key)) else { continue };
                    if event == EVENT_FORGET && !st.is_forgotten(&id) { continue; }
                    p.conn = None;
                    p.conn_since = None;
                    if event == EVENT_FORGET || reason == REFUSE_FORGOTTEN {
                        if event != EVENT_FORGET && st.is_remembered(&id) {
                            let name = st.alias_for(&id.to_string()).unwrap_or(&p.name);
                            notice = Some(format!("「{name}」把这台手机删除了"));
                        }
                        p.status = PeerStatus::Checking;
                        forget_peer_local(&mut st, &mut peers, &id, &inner.guests_wake);
                        peers.contains_key(&id).then_some(Duration::from_secs(2))
                    } else {
                        p.token = None;
                        p.ask = Ask::None;
                        p.status = PeerStatus::Refused(rc_node::peer_book::refusal_text(reason).into());
                        p.fails = p.fails.saturating_add(1);
                        Some(rc_node::peer_book::redial_wait(p.fails).max(Duration::from_secs(8)))
                    }
                };
                if let Some(msg) = notice {
                    inner.cb.on_notice(0, &msg);
                }
                emit_devices(&inner);
                let Some(wait) = wait else {
                    return;
                };
                tokio::select! {
                    _ = wake.notified() => {}
                    _ = tokio::time::sleep(wait) => {}
                }
            }
            other => {
                match &other {
                    Err(e) => tracing::info!("hello to {} failed: {e:#}", id.fmt_short()),
                    Ok(_) => tracing::info!("hello to {}: unexpected answer", id.fmt_short()),
                }
                let wait = {
                    let mut peers = inner.peers.lock().unwrap();
                    let Some(p) = peers.get_mut(&id).filter(|p| p.matches_dial(&key)) else { continue };
                    if p.conn.as_ref().is_none_or(|c| c.stable_id() == conn.stable_id() || c.close_reason().is_some()) {
                        p.conn = None;
                        p.file_peer_offline();
                    }
                    p.fails = p.fails.saturating_add(1);
                    rc_node::peer_book::redial_wait(p.fails)
                };
                emit_devices(&inner);
                tokio::select! {
                    _ = wake.notified() => {}
                    _ = tokio::time::sleep(wait) => {}
                }
            }
        }
    }
}

async fn meet_ask(conn: &Connection, hi: &Msg) -> Result<Msg> {
    let (mut send, mut recv) = conn.open_bi().await?;
    send.write_all(&hi.encode()).await?;
    let _ = send.finish();
    let msg = tokio::time::timeout(MEET_TIMEOUT, read_msg(&mut recv)).await??;
    Ok(msg)
}

fn emit_devices(inner: &Arc<Inner>) {
    let (own_relay_count, own_relays, relay_list) = {
        let st = inner.store.lock().unwrap();
        let relay_list = st
            .data
            .own_relays
            .iter()
            .filter_map(|g| {
                let u = g.first()?;
                Some(OwnRelayJson {
                    url: u.clone(),
                    host: u
                        .parse::<RelayUrl>()
                        .ok()
                        .and_then(|r| r.host_str().map(|h| h.trim_end_matches('.').to_string()))
                        .unwrap_or_else(|| u.clone()),
                    primary: st.is_primary_group(g),
                })
            })
            .collect::<Vec<_>>();
        (st.data.own_relays.len(), st.own_relay_urls(), relay_list)
    };
    let mut list = Vec::new();
    {
        let st = inner.store.lock().unwrap();
        let peers = inner.peers.lock().unwrap();
        for (id, p) in peers.iter() {
            if st.is_forgotten(id) {
                continue;
            }
            let (status, rtt_ms, path, error) = match &p.status {
                PeerStatus::Checking => ("checking".into(), 0, "none".into(), String::new()),
                PeerStatus::Online { rtt_ms, path } => {
                    ("online".into(), *rtt_ms, path.as_str().into(), String::new())
                }
                PeerStatus::Unreachable => ("unreachable".into(), 0, "none".into(), String::new()),
                PeerStatus::Offline => ("offline".into(), 0, "none".into(), String::new()),
                PeerStatus::Refused(e) => ("refused".into(), 0, "none".into(), e.clone()),
            };
            let id_str = id.to_string();
            let short_id = id_str.chars().take(8).collect::<String>();
            let display_name = if let Some(alias) = st.alias_for(&id_str) {
                alias.to_string()
            } else if p.name.is_empty() {
                format!("电脑 {short_id}")
            } else {
                p.name.clone()
            };
            let has_self_hosted_relay =
                net_util::has_self_hosted_relay(&own_relays, &p.candidate_relays());
            list.push(DeviceItemJson {
                id: id_str,
                short_id,
                name: display_name,
                form: form_word(p.form).to_string(),
                status,
                rtt_ms,
                path,
                on_lan: p.lan_addr().is_some(),
                remembered: p.remembered,
                has_self_hosted_relay,
                ask: p.ask.as_str().into(),
                error,
            });
        }
    }
    // Incoming asks first, then online, then checking, then unreachable/offline.
    list.sort_by(|a, b| {
        let ask_rank = |x: &str| if x == "in" { 0 } else { 1 };
        let rank = |s: &str, p: &str| match (s, p) {
            ("online", "public") => 1,
            ("online", _) => 0,
            ("checking", _) => 1,
            ("unreachable", _) => 2,
            _ => 3,
        };
        ask_rank(&a.ask)
            .cmp(&ask_rank(&b.ask))
            .then_with(|| rank(&a.status, &a.path).cmp(&rank(&b.status, &b.path)))
            .then_with(|| b.on_lan.cmp(&a.on_lan))
            .then_with(|| a.name.cmp(&b.name))
    });
    let payload = DevicesPayloadJson {
        device_id: inner.me.to_string(),
        own_relay_count,
        own_relays: relay_list,
        devices: list,
    };
    if let Ok(json) = serde_json::to_string(&payload) {
        inner.cb.on_devices_updated(&json);
    }
}

/// Tracks virtual display IDs on the session and commits a pending headless auto-display
/// preference only once the host confirms a new `Auto` virtual display in `Msg::Monitors`.
fn apply_vdisplay_monitors(inner: &Inner, session_token: u64, list: &[MonitorDesc]) {
    let current_virtual_ids: HashSet<String> = list
        .iter()
        .filter(|m| m.is_virtual && !m.id.is_empty())
        .map(|m| m.id.clone())
        .collect();
    *inner.known_virtual_ids.lock().unwrap() = current_virtual_ids;

    let confirmed = {
        let mut pending_slot = inner.pending_vdisplay.lock().unwrap();
        match pending_slot.as_ref() {
            Some(pending)
                if pending.session_token == session_token
                    && list.iter().any(|m| {
                        m.is_virtual
                            && m.kind == VDISP_KIND_AUTO
                            && !m.id.is_empty()
                            && !pending.known_virtual_ids.contains(&m.id)
                    }) =>
            {
                pending_slot.take()
            }
            _ => None,
        }
    };
    let Some(pending) = confirmed else {
        return;
    };
    let pref = inner
        .store
        .lock()
        .unwrap()
        .save_vdisplay_pref(&pending.device_id, |p| {
            if pending.mark_has_auto {
                p.has_auto = true;
            }
            p.auto_mode = pending.auto_mode;
            if !pending.auto_mode {
                p.custom_w = pending.custom_w;
                p.custom_h = pending.custom_h;
                p.custom_hz = pending.custom_hz;
            }
        });
    if let Ok(json) = serde_json::to_string(&pref) {
        inner.cb.on_vdisplay_pref(session_token, &json);
    }
}

/// Plan §3.5: Phone's "Auto" virtual display spec is always landscape (`long × short`),
/// clamped to 1280..=3840 × 720..=2160 (even), refresh rate 60..=240 Hz, DPI 100%.
fn normalize_phone_spec(screen_w: u16, screen_h: u16, screen_hz: u16) -> VdisplaySpec {
    let long = screen_w.max(screen_h);
    let short = screen_w.min(screen_h);
    let (w, h) = if long >= 640 && short >= 480 {
        (long.clamp(1280, 3840) & !1, short.clamp(720, 2160) & !1)
    } else {
        (1920, 1080)
    };
    let hz = if screen_hz >= 60 {
        screen_hz.clamp(60, 240)
    } else {
        60
    };
    VdisplaySpec {
        width: w,
        height: h,
        hz,
        dpi_percent: 100,
    }
}

#[cfg(test)]
mod keep_tests {
    use super::*;

    fn url(s: &str) -> RelayUrl {
        s.parse().unwrap()
    }

    #[tokio::test]
    async fn pairing_with_an_unreachable_relay_needs_a_direct_candidate() {
        // 只完成 TCP 建连，不应答 TLS；验证真实 HTTP 超时经过 race 之后仍可分类。
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let relay = url(&format!("https://{}/", socket.local_addr().unwrap()));
        let device = SecretKey::generate();
        let error = rc_relay::client::meet(&[relay], &device, "test", &rc_relay::tls::ca(),
            SecretKey::generate().public(), [0; 8]).await.unwrap_err();
        assert!(error.is::<rc_relay::client::RelayUnreachable>(), "{error:#}");
        assert!(pairing_feedback(Err(error), true).unwrap().contains("尝试直连"));
        assert!(pairing_feedback(Err(rc_relay::client::RelayUnreachable.into()), false).is_err());
    }

    #[test]
    fn pairing_does_not_override_a_relay_answer() {
        assert!(pairing_feedback(Ok(()), false).is_ok());
        for error in [rc_relay::api::Refusal::UnknownInvite.into(), rc_relay::api::Refusal::NotOwner.into(), anyhow!("unexpected response")] {
            assert!(pairing_feedback(Err(error), true).is_err());
        }
    }

    #[test]
    fn their_relay_only_self_hosted() {
        assert_eq!(their_relay(&[]), None);
        assert_eq!(their_relay(&net_util::public_relays()), None);
        let own = url("https://relay.example.com/");
        let mut home = net_util::public_relays();
        home.push(own.clone());
        assert_eq!(their_relay(&home), Some(vec![own]));
    }

    #[test]
    fn guest_roster_distinguishes_corrupt_data_from_last_revocation() {
        let id = SecretKey::generate().public();
        let dir = std::env::temp_dir().join(format!("rc-guest-{id}"));
        let (_, mut st) = Store::load(&dir).unwrap();
        st.upsert_device(&id, None, None, &[], Some(true), FORM_UNKNOWN);
        assert_eq!(guest_roster(&st).unwrap()[0].id, id);
        st.data.devices[0].id.clear();
        assert!(guest_roster(&st).is_none());
        st.data.devices[0].id = id.to_string();
        st.mark_forgotten(&id);
        assert!(guest_roster(&st).unwrap().is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn new_code_rejects_late_results_even_for_the_same_peer() {
        let mut p = PeerState::new();
        p.replace_code([1; 8], Vec::new(), Vec::new(), &[]);
        let stale = p.dial_key();
        let fresh_lan = "192.168.1.23:47820".parse().unwrap();
        p.lan = Some((fresh_lan, Instant::now()));
        p.replace_code([2; 8], vec![fresh_lan], Vec::new(), &[]);
        assert!(!p.matches_dial(&stale));
        assert!(p.matches_dial(&p.dial_key()));
        assert_eq!(p.token, Some([2; 8]));
        assert_eq!(p.lan_addr(), Some(fresh_lan));
        let replaced = PeerState::new();
        assert!(!p.matches_dial(&(replaced.wake, p.redial_gen)));
    }

    #[test]
    fn meet_rtt_does_not_mix_two_direct_paths() {
        let mut p = PeerState::new();
        let sample = |id: u32, ms| Some((rc_net::net::PathId::from(id), PathKind::Direct, ms));
        p.rtt_filter.sample(sample(1, 2.0));
        assert_eq!(p.rtt_filter.sample(sample(2, 120.0)).1, 120.0);
        assert_eq!(p.rtt_filter.sample(None), (PathKind::None, 0.0));
    }

    #[test]
    fn keeper_wanted_after_keep_open_without_relay_path() {
        let s = Duration::from_secs;
        assert!(!keep_wanted(false, None), "no main connection");
        assert!(!keep_wanted(false, Some(s(9))), "main connection still coming up");
        assert!(keep_wanted(false, Some(s(10))));
        assert!(!keep_wanted(true, Some(s(60))), "main connection holds the relay");
    }

    #[test]
    fn keeper_state_by_path_and_age() {
        let s = Duration::from_secs;
        assert_eq!(keeper_state(true, true, s(1)), KeeperState::Holds);
        assert_eq!(keeper_state(true, true, s(100)), KeeperState::Holds);
        assert_eq!(keeper_state(true, false, s(9)), KeeperState::Opening);
        assert_eq!(keeper_state(true, false, s(10)), KeeperState::Failed);
        assert_eq!(keeper_state(false, true, s(1)), KeeperState::Failed);
    }

    #[test]
    fn keep_wait_doubles_to_cap() {
        let mut w = KEEP_WAIT;
        let mut seen = vec![w.as_secs()];
        for _ in 0..6 {
            w = rc_node::peer_book::keep_wait(w);
            seen.push(w.as_secs());
        }
        assert_eq!(seen, [15, 30, 60, 120, 240, 300, 300]);
    }

    #[test]
    fn dial_relays_follow_windows_dial_plan() {
        let own = vec![url("https://sg-relay.example.com:7843/")];
        let pub_u = url("https://use1-1.relay.n0.iroh.link./");
        let mut p = PeerState::new();
        p.remembered = true;
        p.home_relays = vec![pub_u.clone()];

        // Its home and the phone's own relays every round; a public-only home
        // adds every public relay every 2nd round.
        p.fails = 0;
        assert_eq!(p.dial_relays(&own), vec![pub_u.clone(), own[0].clone()]);
        p.fails = 1;
        let r1 = p.dial_relays(&own);
        assert!(r1.starts_with(&[pub_u.clone(), own[0].clone()]));
        assert_eq!(r1.len(), net_util::PUBLIC_RELAYS.len() + 1);

        // A self-hosted home: the public relays every 4th round only.
        p.home_relays = vec![own[0].clone()];
        for fails in 0..3 {
            p.fails = fails;
            assert_eq!(p.dial_relays(&[]), own);
        }
        p.fails = 3;
        assert_eq!(p.dial_relays(&[]).len(), net_util::PUBLIC_RELAYS.len() + 1);

        // Met only on the LAN: never dialed over relays, also once off the LAN.
        let mut lan_temp = PeerState { met_lan: true, ..PeerState::new() };
        lan_temp.home_relays = vec![pub_u];
        assert!(lan_temp.dial_relays(&own).is_empty());
        // A code makes it an ordinary computer.
        lan_temp.token = Some([0; 8]);
        assert!(!lan_temp.dial_relays(&own).is_empty());
    }

    #[test]
    fn audio_state_json_uses_exact_camel_case_keys() {
        let st = AudioEngineState {
            session_token: 0,
            device_id: Some("dev".into()),
            allowed: true,
            enabled: true,
            volume: 75,
            last_nonzero_vol: 75,
            channels: 2,
            lossless: true,
            active_rate_hz: 96_000,
            device_max_rate_hz: 192_000,
            host_volume: 0,
            reported_host_vol: Some(65),
            reported_host_muted: Some(true),
            last_nonzero_host_vol: 65,
            host_vol_dragging: false,
            last_host_vol_sent: None,
            last_host_vol_sent_val: None,
            last_host_vol_cmd_at: None,
        };
        let json = serde_json::to_string(&st.to_json()).unwrap();
        assert_eq!(
            json,
            r#"{"enabled":true,"volume":75,"lastNonzeroVol":75,"channels":2,"lossless":true,"activeRateHz":96000,"hostVolume":0,"hostLastNonzeroVol":65}"#
        );
    }

    #[test]
    fn playback_opt_in_does_not_overwrite_device_audio_preference() {
        let mut st = AudioEngineState { allowed: false, ..Default::default() };
        assert!(!st.to_cfg().enabled);
        assert!(st.to_pref().enabled);
        st.allowed = true;
        assert!(st.to_cfg().enabled);
        st.enabled = false;
        assert!(!st.to_cfg().enabled);
    }

    #[test]
    fn muted_host_report_is_not_a_mute_or_unmute_command() {
        let mut st = AudioEngineState {
            host_volume: 42,
            last_host_vol_sent_val: Some(42),
            ..Default::default()
        };
        assert!(st.on_host_audio_state(73, true));
        assert_eq!(st.to_json().host_volume, 0);
        assert_eq!(st.to_json().host_last_nonzero_vol, 73);
        assert_eq!(st.last_host_vol_sent_val, None);
        assert!(!st.on_host_audio_state(73, true));
        st.lossless = true;
        assert_eq!(st.to_pref().host_volume, 42);
        assert_eq!(st.to_cfg().host_volume, HOST_VOL_UNCHANGED);
        assert!(st.on_host_audio_state(68, false));
        assert_eq!(st.to_json().host_volume, 68);
        assert_eq!(st.to_cfg().host_volume, 68);
        assert!(st.on_host_audio_state(68, true));
        st.set_host_volume_target(42);
        st.host_vol_dragging = true;
        assert!(!st.on_host_audio_state(68, true));
        assert_eq!(st.to_json().host_volume, 42);
        assert_eq!(st.to_cfg().host_volume, 42);

        let mut unset = AudioEngineState::default();
        assert!(unset.on_host_audio_state(51, true));
        assert_eq!(unset.to_json().host_volume, 0);
        assert!(unset.on_host_audio_state(51, false));
        assert_eq!(unset.to_json().host_volume, 51);
        assert_eq!(unset.to_pref().host_volume, HOST_VOL_UNCHANGED);
        assert_eq!(unset.to_cfg().host_volume, HOST_VOL_UNCHANGED);
    }

    #[test]
    fn display_host_volume_handles_unchanged_reported_and_explicit() {
        let mut st = AudioEngineState::default();
        assert_eq!(st.display_host_volume(), 100);
        assert!(!st.is_host_muted());

        st.reported_host_vol = Some(62);
        st.reported_host_muted = Some(false);
        assert_eq!(st.display_host_volume(), 62);
        assert!(!st.is_host_muted());

        st.reported_host_muted = Some(true);
        assert_eq!(st.display_host_volume(), 0);
        assert!(st.is_host_muted());

        st.set_host_volume_target(40);
        assert_eq!(st.display_host_volume(), 40);
        assert!(!st.is_host_muted());
        assert_eq!(st.to_cfg().host_volume, 40);

        st.set_host_volume_target(0);
        assert_eq!(st.display_host_volume(), 0);
        assert!(st.is_host_muted());
        assert_eq!(st.to_cfg().host_volume, 0);
    }

    #[tokio::test]
    async fn wait_foreground_parks_only_while_backgrounded() {
        let (tx, mut rx) = watch::channel(false);
        assert_eq!(wait_foreground(&mut rx).await, Some(false));

        tx.send_replace(true);
        let resumed = tokio::spawn(async move { wait_foreground(&mut rx).await });
        tokio::time::sleep(Duration::from_millis(15)).await;
        assert!(!resumed.is_finished());
        tx.send_replace(false);
        assert_eq!(resumed.await.unwrap(), Some(true));

        let (tx2, mut rx2) = watch::channel(true);
        drop(tx2);
        assert_eq!(wait_foreground(&mut rx2).await, None);
    }

    #[tokio::test]
    async fn sleep_while_foreground_completes_or_interrupts_on_background() {
        let (tx, mut rx) = watch::channel(false);
        assert_eq!(
            sleep_while_foreground(Duration::from_millis(15), &mut rx).await,
            Some(true)
        );

        // Already backgrounded: returns immediately without sleeping.
        tx.send_replace(true);
        assert_eq!(
            sleep_while_foreground(Duration::from_secs(60), &mut rx).await,
            Some(false)
        );

        // Backgrounded mid-sleep: interrupts promptly.
        tx.send_replace(false);
        let tx_bg = tx.clone();
        let bg_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            tx_bg.send_replace(true);
        });
        assert_eq!(
            sleep_while_foreground(Duration::from_secs(60), &mut rx).await,
            Some(false)
        );
        bg_task.await.unwrap();

        // Channel closed while foreground: returns None promptly.
        tx.send_replace(false);
        drop(tx);
        assert_eq!(
            sleep_while_foreground(Duration::from_secs(60), &mut rx).await,
            None
        );
    }

    #[test]
    fn public_relay_upgrade_waits_3s_for_peer_relay_and_10s_for_own_only() {
        let s2 = Duration::from_secs(2);
        let s3 = Duration::from_secs(3);
        let s9 = Duration::from_secs(9);
        let s10 = Duration::from_secs(10);

        // Peer advertises self-hosted relay: upgrades at 3 s (not before).
        assert!(!should_upgrade_public_relay(PathKind::Public, false, s2, true, false, true));
        assert!(should_upgrade_public_relay(PathKind::Public, false, s3, true, false, true));

        // Only this phone has self-hosted relay: waits 10 s for peer's keep_loop.
        assert!(!should_upgrade_public_relay(PathKind::Public, false, s9, false, true, true));
        assert!(should_upgrade_public_relay(PathKind::Public, false, s10, false, true, true));

        // Never upgrades when direct, not on public relay, in cooldown, or no self-hosted relay.
        assert!(!should_upgrade_public_relay(PathKind::Public, true, s10, true, true, true));
        assert!(!should_upgrade_public_relay(PathKind::Relay, false, s10, true, true, true));
        assert!(!should_upgrade_public_relay(PathKind::Public, false, s10, true, true, false));
        assert!(!should_upgrade_public_relay(PathKind::Public, false, s10, false, false, true));
    }

    #[test]
    fn delayed_display_settings_cannot_follow_a_reconnect_or_switch_device() {
        let a = SecretKey::generate().public();
        let b = SecretKey::generate().public();
        let id = a.to_string();
        assert!(display_setting_matches(&id, 7, a, 7));
        assert!(!display_setting_matches(&id, 7, a, 8));
        assert!(!display_setting_matches(&id, 7, b, 7));
        assert!(!display_setting_matches(&id, 0, a, 0));
    }

    #[test]
    fn temporary_virtual_display_does_not_overwrite_headless_auto_pref() {
        use std::sync::atomic::AtomicUsize;

        struct NoopCb(AtomicUsize);
        impl Callback for NoopCb {
            fn on_devices_updated(&self, _: &str) {}
            fn on_session_state(&self, _: u64, _: &str, _: &str) {}
            fn on_stream_info(&self, _: u64, _: i32, _: i32, _: &str, _: i32, _: i32) {}
            fn on_monitors(&self, _: u64, _: &str, _: i32) {}
            fn on_windows(&self, _: u64, _: &str) {}
            fn on_app_icon(&self, _: u64, _: &str, _: &[u8]) {}
            fn on_window_thumb(&self, _: u64, _: u64, _: &[u8]) {}
            fn on_stats(&self, _: u64, _: i32, _: i32, _: i32, _: &str) {}
            fn on_hint(&self, _: u64, _: i32, _: &str) {}
            fn on_notice(&self, _: u64, _: &str) {}
            fn on_cursor_shape(&self, _: u64, _: i32, _: i32, _: i32, _: i32, _: i32, _: i32, _: i32, _: &[u8]) {}
            fn on_cursor_use(&self, _: u64, _: i32) {}
            fn on_cursor_hidden(&self, _: u64) {}
            fn on_cursor_meta(&self, _: u64, _: i32) {}
            fn on_cursor_pos(&self, _: u64, _: bool, _: i32, _: i32) {}
            fn on_vdriver_status(&self, _: u64, _: i32, _: &str) {}
            fn on_vdisplay_error(&self, _: u64, _: &str) {}
            fn on_privacy_screen_state(&self, _: u64, _: bool, _: &str, _: bool) {}
            fn on_vdisplay_pref(&self, _: u64, _: &str) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
            fn on_audio_state(&self, _: u64, _: &str) {}
            fn on_audio_pcm(&self, _: u64, _: i32, _: i32, _: &[u8]) {}
            fn on_route_changed(&self, _: u64, _: bool) {}
            fn on_video_frame(&self, _: u64, _: i32, _: bool, _: i32, _: i32, _: i64, _: &[u8]) {}
        }

        let dir = std::env::temp_dir().join(format!("rc-vdisp-pref-{}", SecretKey::generate().public()));
        let (secret, mut store) = Store::load(&dir).unwrap();
        let dev_id = SecretKey::generate().public().to_string();
        store.save_vdisplay_pref(&dev_id, |p| {
            p.has_auto = true;
            p.auto_mode = true;
        });

        let cb = Arc::new(NoopCb(AtomicUsize::new(0)));
        let inner = Inner {
            secret: secret.clone(),
            me: secret.public(),
            device_name: Mutex::new("iPad".into()),
            self_form: AtomicU8::new(FORM_TABLET),
            last_lan_ifaces: Mutex::new(None),
            store: Mutex::new(store),
            relay_active: Mutex::new(BTreeMap::new()),
            fallback: AtomicBool::new(false),
            endpoint: Mutex::new(None),
            rebuild_lock: tokio::sync::Mutex::new(()),
            peers: Mutex::new(BTreeMap::new()),
            broadcasts: Mutex::new(Vec::new()),
            session: Mutex::new(None),
            session_gen: AtomicU64::new(0),
            display_save_revision: AtomicU64::new(0),
            confirmed_display_writes: Mutex::new(BTreeMap::new()),
            known_virtual_ids: Mutex::new(HashSet::new()),
            pending_vdisplay: Mutex::new(None),
            session_monitor_dpi: Mutex::new(BTreeMap::new()),
            audio: Mutex::new(AudioEngineState::default()),
            audio_runtime: Arc::new(AudioRuntime::new(false, 100)),
            cb: cb.clone(),
            detoured: AtomicBool::new(false),
            bg_tx: watch::channel(false).0,
            background_gen: AtomicU64::new(0),
            guests_wake: Arc::new(Notify::new()),
        };

        // Temporary display creation does not stage or save headless preferences.
        let temp_mon = MonitorDesc {
            name: "TEMP".into(),
            id: "virtual-temp".into(),
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
            primary: false,
            rotation: 0,
            hz: 60,
            is_virtual: true,
            kind: rc_proto::proto::VDISP_KIND_TEMP,
            slot: 1,
            ..Default::default()
        };
        apply_vdisplay_monitors(&inner, 10, &[temp_mon]);
        let saved = inner.store.lock().unwrap().vdisplay_pref(&dev_id);
        assert!(saved.auto_mode && saved.has_auto);
        assert_eq!(cb.0.load(Ordering::Relaxed), 0);

        // Pending custom auto-display stays uncommitted until host confirms a new Auto monitor.
        *inner.pending_vdisplay.lock().unwrap() = Some(PendingAutoVdisplay {
            session_token: 10,
            device_id: dev_id.clone(),
            known_virtual_ids: HashSet::from(["virtual-temp".to_string()]),
            mark_has_auto: true,
            auto_mode: false,
            custom_w: 1080,
            custom_h: 1920,
            custom_hz: 90,
        });
        // Unrelated monitor list or error leaves saved pref untouched.
        apply_vdisplay_monitors(&inner, 10, &[]);
        assert!(inner.store.lock().unwrap().vdisplay_pref(&dev_id).auto_mode);
        // Confirmed new Auto monitor persists the staged custom spec.
        let auto_mon = MonitorDesc {
            name: "AUTO".into(),
            id: "virtual-auto".into(),
            x: 0,
            y: 0,
            width: 1080,
            height: 1920,
            primary: false,
            rotation: 0,
            hz: 90,
            is_virtual: true,
            kind: VDISP_KIND_AUTO,
            slot: 2,
            ..Default::default()
        };
        apply_vdisplay_monitors(&inner, 10, &[auto_mon]);
        let committed = inner.store.lock().unwrap().vdisplay_pref(&dev_id);
        assert!(committed.has_auto && !committed.auto_mode);
        assert_eq!((committed.custom_w, committed.custom_h, committed.custom_hz), (1080, 1920, 90));
        assert_eq!(cb.0.load(Ordering::Relaxed), 1);

        // The next Hello sees a confirmed selection even before the worker runs.
        inner.confirmed_display_writes.lock().unwrap().insert(dev_id.clone(), (1, "B".into()));
        inner.session_gen.store(2, Ordering::SeqCst); // A subsequent disconnect/reconnect.
        {
            let st = inner.store.lock().unwrap();
            assert!(st.vdisplay_pref(&dev_id).last_display_id.is_empty());
            assert_eq!(current_vdisplay_pref(&inner, &st, &dev_id).last_display_id, "B");
        }
        assert!(save_active_display(&inner, &dev_id, 2, "A", || true).is_none());
        // A newer choice for the same host supersedes an older worker, without losing
        // a separate accepted choice for another host.
        let other = SecretKey::generate().public().to_string();
        {
            let mut writes = inner.confirmed_display_writes.lock().unwrap();
            writes.insert(dev_id.clone(), (2, "C".into()));
            writes.insert(other.clone(), (3, "X".into()));
        }
        assert!(save_confirmed_display(&inner, &dev_id, 1).is_none());
        let saved = save_confirmed_display(&inner, &dev_id, 2).unwrap();
        assert_eq!(saved.last_display_id, "C");
        assert!(saved.has_auto && !saved.auto_mode);
        assert_eq!(save_confirmed_display(&inner, &other, 3).unwrap().last_display_id, "X");
        assert!(inner.confirmed_display_writes.lock().unwrap().is_empty());
        let (_, reloaded) = Store::load(&dir).unwrap();
        assert_eq!(reloaded.vdisplay_pref(&dev_id).last_display_id, "C");
        assert_eq!(reloaded.vdisplay_pref(&other).last_display_id, "X");
        let _ = std::fs::remove_dir_all(&dir);
    }

    pub(super) fn offline_inner(dir: &std::path::Path) -> Arc<Inner> {
        offline_inner_with_file_events(dir, None)
    }

    pub(super) fn offline_inner_with_file_events(
        dir: &std::path::Path,
        file_events: Option<tokio::sync::mpsc::UnboundedSender<(&'static str, String)>>,
    ) -> Arc<Inner> {
        struct NoopCb(Option<tokio::sync::mpsc::UnboundedSender<(&'static str, String)>>);
        impl Callback for NoopCb {
            fn on_file_pending(&self, json: &str) {
                if let Some(tx) = &self.0 { let _ = tx.send(("pending", json.to_owned())); }
            }
            fn on_file_transfers_updated(&self, json: &str) {
                if let Some(tx) = &self.0 { let _ = tx.send(("jobs", json.to_owned())); }
            }
            fn on_devices_updated(&self, _: &str) {}
            fn on_session_state(&self, _: u64, _: &str, _: &str) {}
            fn on_stream_info(&self, _: u64, _: i32, _: i32, _: &str, _: i32, _: i32) {}
            fn on_monitors(&self, _: u64, _: &str, _: i32) {}
            fn on_windows(&self, _: u64, _: &str) {}
            fn on_app_icon(&self, _: u64, _: &str, _: &[u8]) {}
            fn on_window_thumb(&self, _: u64, _: u64, _: &[u8]) {}
            fn on_stats(&self, _: u64, _: i32, _: i32, _: i32, _: &str) {}
            fn on_hint(&self, _: u64, _: i32, _: &str) {}
            fn on_notice(&self, _: u64, _: &str) {}
            fn on_cursor_shape(&self, _: u64, _: i32, _: i32, _: i32, _: i32, _: i32, _: i32, _: i32, _: &[u8]) {}
            fn on_cursor_use(&self, _: u64, _: i32) {}
            fn on_cursor_hidden(&self, _: u64) {}
            fn on_cursor_meta(&self, _: u64, _: i32) {}
            fn on_cursor_pos(&self, _: u64, _: bool, _: i32, _: i32) {}
            fn on_vdriver_status(&self, _: u64, _: i32, _: &str) {}
            fn on_vdisplay_error(&self, _: u64, _: &str) {}
            fn on_vdisplay_pref(&self, _: u64, _: &str) {}
            fn on_audio_state(&self, _: u64, _: &str) {}
            fn on_audio_pcm(&self, _: u64, _: i32, _: i32, _: &[u8]) {}
            fn on_route_changed(&self, _: u64, _: bool) {}
            fn on_video_frame(&self, _: u64, _: i32, _: bool, _: i32, _: i32, _: i64, _: &[u8]) {}
        }

        let (secret, store) = Store::load(dir).unwrap();
        Arc::new(Inner {
            secret: secret.clone(),
            me: secret.public(),
            device_name: Mutex::new("Tablet".into()),
            self_form: AtomicU8::new(FORM_TABLET),
            last_lan_ifaces: Mutex::new(None),
            store: Mutex::new(store),
            relay_active: Mutex::new(BTreeMap::new()),
            fallback: AtomicBool::new(false),
            endpoint: Mutex::new(None),
            rebuild_lock: tokio::sync::Mutex::new(()),
            peers: Mutex::new(BTreeMap::new()),
            broadcasts: Mutex::new(Vec::new()),
            session: Mutex::new(None),
            session_gen: AtomicU64::new(0),
            known_virtual_ids: Mutex::new(HashSet::new()),
            pending_vdisplay: Mutex::new(None),
            display_save_revision: AtomicU64::new(0),
            confirmed_display_writes: Mutex::new(BTreeMap::new()),
            session_monitor_dpi: Mutex::new(BTreeMap::new()),
            audio: Mutex::new(AudioEngineState::default()),
            audio_runtime: Arc::new(AudioRuntime::new(false, 100)),
            cb: Arc::new(NoopCb(file_events)),
            detoured: AtomicBool::new(false),
            bg_tx: watch::channel(false).0,
            background_gen: AtomicU64::new(0),
            guests_wake: Arc::new(Notify::new()),
        })
    }

    #[tokio::test]
    async fn mobile_meet_hi_is_refused_and_does_not_trigger_ask_in() {
        let dir = std::env::temp_dir().join(format!("rc-mobile-hi-{}", SecretKey::generate().public()));
        let inner = offline_inner(&dir);
        let server_ep = Endpoint::builder(iroh::endpoint::presets::Minimal)
            .alpns(vec![MEET_ALPN.to_vec()])
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let client_ep = Endpoint::builder(iroh::endpoint::presets::Minimal)
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let client_id = client_ep.id();
        let port = server_ep
            .bound_sockets()
            .into_iter()
            .find(|addr| addr.is_ipv4())
            .unwrap()
            .port();
        let server_addr = iroh::EndpointAddr::new(server_ep.id())
            .with_ip_addr(SocketAddr::from(([127, 0, 0, 1], port)));
        let (server_conn, client_conn) = tokio::join!(
            async { server_ep.accept().await.unwrap().await.unwrap() },
            client_ep.connect(server_addr, MEET_ALPN),
        );
        let _client_conn = client_conn.unwrap();

        let reply = on_hi(
            &inner,
            client_id,
            &server_conn,
            "OtherPhone".into(),
            String::new(),
            EVENT_REMEMBER,
            PLATFORM_ANDROID,
            rc_proto::proto::FORM_PHONE,
            false,
        );
        assert!(matches!(reply, Msg::MeetRefuse { reason: REFUSE_UNKNOWN }));
        assert!(inner.peers.lock().unwrap().get(&client_id).is_none());

        server_ep.close().await;
        client_ep.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
