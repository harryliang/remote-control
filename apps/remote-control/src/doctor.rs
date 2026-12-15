//! Network diagnostics for `remote-control doctor` and Lobby Settings → Network Check.
//!
//! Strictly respects the user's relay settings: never contacts public relays
//! when `public_relays` is disabled.

#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket},
    path::PathBuf,
    time::{Duration, Instant},
};

#[cfg(win_mac_desktop)]
use std::process::Command;
#[cfg(windows)]
use anyhow::Context;
use anyhow::Result;
#[cfg(win_mac_desktop)]
use anyhow::anyhow;
use clap::Args;
#[cfg(win_mac_desktop)]
use clap::Subcommand;
use iroh::{
    RelayUrl,
    unstable_net_report::{NetReport, Probe},
};
use netdev::interface::types::InterfaceType;
use rc_node::doctor::{self as probes, DnsAnomaly, ProbeError, RelayTimings, is_cgnat_v4, is_fake_ip};
#[cfg(windows)]
use crate::reg::{Key, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

#[cfg(windows)]
use crate::install;
use crate::{
    i18n::{is_en, tr},
    net, store,
};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const FIREWALL_ALLOW_RULE: &str = "remote-control-allow";
#[cfg(windows)]
const OS_NAME: &str = "Windows";
#[cfg(target_os = "macos")]
const OS_NAME: &str = "macOS";
#[cfg(target_os = "linux")]
const OS_NAME: &str = "Linux";
const CLASH_DIRECT_RULE: &str = if cfg!(windows) {
    "PROCESS-NAME,remote-control.exe,DIRECT"
} else {
    "PROCESS-NAME,remote-control,DIRECT"
};
const CAPTIVE_PORTAL_URL: &str = "http://captive.apple.com/hotspot-detect.html";

#[derive(Clone, Debug)]
pub struct DoctorInput {
    pub public_relays: bool,
    pub lan_visible: bool,
    /// Configured self-hosted relays; each inner Vec holds one relay's URLs (e.g. v4 + v6).
    pub own_relays: Vec<Vec<RelayUrl>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Err,
    Warn,
    Ok,
    Info,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FixAction {
    /// Toggle app setting without elevation and re-test.
    EnablePublicRelays,
    EnableLanDiscovery,
    /// Elevated system fix (`fix-net`), then auto re-test.
    EnableIpv6 {
        adapter_name: Option<String>,
        fix_registry: bool,
    },
    AllowFirewall,
    SetPrivateNetwork,
    /// External / guided actions.
    CopyText {
        label_zh: &'static str,
        label_en: &'static str,
        text: String,
    },
    OpenUrl {
        label_zh: &'static str,
        label_en: &'static str,
        url: String,
    },
    OpenNetworkAdapters,
    OpenNetworkSettings,
    JumpRelays,
}

#[cfg(win_mac_desktop)]
impl FixAction {
    pub fn label(&self) -> &'static str {
        match self {
            FixAction::EnablePublicRelays => tr("开启公网辅助连接", "Enable Public Assist"),
            FixAction::EnableLanDiscovery => tr("开启局域网发现", "Enable LAN Discovery"),
            FixAction::EnableIpv6 { .. } => tr("一键开启 IPv6", "Enable IPv6"),
            FixAction::AllowFirewall => tr("一键放行防火墙", "Allow in Firewall"),
            FixAction::SetPrivateNetwork => tr("一键切为专用网络", "Switch to Private Network"),
            FixAction::CopyText { label_zh, label_en, .. } => tr(label_zh, label_en),
            FixAction::OpenUrl { label_zh, label_en, .. } => tr(label_zh, label_en),
            FixAction::OpenNetworkAdapters => tr("打开网络连接", "Open Network Adapters"),
            FixAction::OpenNetworkSettings => tr("打开网络设置", "Open Network Settings"),
            FixAction::JumpRelays => tr("去配置自建中转", "Configure Private Relay"),
        }
    }

    pub fn needs_admin(&self) -> bool {
        matches!(
            self,
            FixAction::EnableIpv6 { .. } | FixAction::AllowFirewall | FixAction::SetPrivateNetwork
        )
    }
}

#[derive(Clone, Debug)]
pub struct CheckItem {
    #[cfg_attr(not(test), allow(dead_code))]
    pub id: &'static str,
    pub level: Level,
    pub title: String,
    pub detail: String,
    pub guidance: String,
    pub actions: Vec<FixAction>,
}

#[derive(Clone, Debug)]
pub struct DoctorReport {
    pub level: Level,
    pub headline: String,
    pub summary: String,
    pub items: Vec<CheckItem>,
    pub raw_lines: Vec<String>,
    pub elapsed_ms: u64,
}

impl DoctorReport {
    /// Clean plain-text report suitable for clipboard sharing or CLI output.
    /// Never includes device keys or relay certificate pins / auth tokens.
    pub fn to_plain_text(&self) -> String {
        let mut out = String::new();
        let icon = match self.level {
            Level::Ok => "[OK]",
            Level::Warn => "[WARN]",
            Level::Err => "[ERR]",
            Level::Info => "[INFO]",
        };
        out.push_str(&format!(
            "Remote Control {} — {} ({} ms)\n",
            crate::release::APP_VERSION,
            tr("网络诊断报告", "Network Diagnostics"),
            self.elapsed_ms
        ));
        out.push_str(&format!("{icon} {}\n", self.headline));
        if !self.summary.is_empty() {
            out.push_str(&format!("  {}\n", self.summary));
        }
        out.push('\n');
        for item in &self.items {
            let tag = match item.level {
                Level::Ok => "[OK]  ",
                Level::Warn => "[WARN]",
                Level::Err => "[ERR] ",
                Level::Info => "[INFO]",
            };
            out.push_str(&format!("{tag} {}\n", item.title));
            if !item.detail.is_empty() {
                out.push_str(&format!("       {}\n", item.detail));
            }
            if !item.guidance.is_empty() {
                out.push_str(&format!("       {} {}\n", tr("建议:", "Fix:"), item.guidance));
            }
        }
        if !self.raw_lines.is_empty() {
            out.push_str(&format!(
                "\n--- {} ---\n",
                tr(
                    "AI 诊断上下文（直接复制发给 AI 即可精准定位）",
                    "AI Diagnostic Context (paste directly to any AI for tailored help)"
                )
            ));
            for line in &self.raw_lines {
                out.push_str(line);
                out.push('\n');
            }
        }
        out.push_str(&format!(
            "\n{}\n",
            tr(
                "提示：如看不懂以上结果，直接把整段报告复制发给任意 AI，即可获得针对你当前网络的一步步修复方法。",
                "Tip: Copy this entire report to any AI assistant for step-by-step troubleshooting tailored to your network."
            )
        ));
        out
    }
}

/// CLI `remote-control doctor`.
#[derive(Args)]
pub struct DoctorArgs {
    /// Device key path (used to locate settings.txt; default: this user's).
    #[arg(long)]
    pub key: Option<PathBuf>,
}

/// Hidden elevated helper: `remote-control fix-net ...`.
#[cfg(win_mac_desktop)]
#[derive(Args)]
pub struct FixNetArgs {
    /// File path to write status/error output for the lobby.
    #[arg(long)]
    pub report: Option<PathBuf>,
    #[command(subcommand)]
    pub action: FixNetCmd,
}

#[cfg(win_mac_desktop)]
#[derive(Subcommand)]
pub enum FixNetCmd {
    AllowFirewall,
    EnableIpv6 {
        #[arg(long)]
        adapter: Option<String>,
        #[arg(long)]
        fix_registry: bool,
    },
    SetPrivateNetwork,
}

/// Runs `remote-control doctor` from CLI and prints the bilingual report.
pub fn run_cli(args: DoctorArgs) -> Result<()> {
    let key = args.key.unwrap_or_else(net::default_key_path);
    let settings = store::Settings::load(&store::settings_path(&key));
    crate::i18n::set_pref(settings.language);
    println!(
        "{}",
        tr(
            "正在检测网络环境，请稍候（约 3~5 秒）…",
            "Checking network environment (3–5 s)…"
        )
    );
    let input = DoctorInput {
        public_relays: settings.public_relays,
        lan_visible: settings.lan_visible,
        own_relays: settings.relays,
    };
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let report = rt.block_on(diagnose(input));
    println!("\n{}", report.to_plain_text());
    Ok(())
}

/// Executes a whitelisted elevated system fix (`remote-control fix-net ...`).
#[cfg(win_mac_desktop)]
pub fn run_fix_net(args: FixNetArgs) -> Result<()> {
    let res = match args.action {
        FixNetCmd::AllowFirewall => fix_allow_firewall(),
        FixNetCmd::EnableIpv6 { adapter, fix_registry } => {
            fix_enable_ipv6(adapter.as_deref(), fix_registry)
        }
        FixNetCmd::SetPrivateNetwork => fix_set_private_network(),
    };
    if let Some(path) = args.report {
        let text = match &res {
            Ok(msg) => format!("OK: {msg}\n"),
            Err(e) => format!("Error: {e:#}\n"),
        };
        let _ = std::fs::write(&path, text);
    }
    res.map(|_| ())
}

/// Launches `remote-control fix-net` elevated via UAC and returns the result message.
#[cfg(windows)]
pub fn run_fix_elevated(action: &FixAction) -> Result<String> {
    use windows::{
        Win32::{
            Foundation::CloseHandle,
            System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject},
            UI::{
                Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
                WindowsAndMessaging::SW_HIDE,
            },
        },
        core::{HSTRING, w},
    };
    let exe = install::live_exe().or_else(|_| std::env::current_exe().map_err(anyhow::Error::from))?;
    let report = std::env::temp_dir().join(format!("rc-fix-net-{}.log", std::process::id()));
    let _ = std::fs::remove_file(&report);

    let sub = match action {
        FixAction::AllowFirewall => "allow-firewall".to_string(),
        FixAction::SetPrivateNetwork => "set-private-network".to_string(),
        FixAction::EnableIpv6 { adapter_name, fix_registry } => {
            let mut s = "enable-ipv6".to_string();
            if let Some(name) = adapter_name {
                let escaped = name.replace('"', "\\\"");
                s.push_str(&format!(" --adapter \"{escaped}\""));
            }
            if *fix_registry {
                s.push_str(" --fix-registry");
            }
            s
        }
        _ => return Err(anyhow!("not an elevated fix")),
    };
    let params = format!("fix-net --report \"{}\" {sub}", report.display());
    let (file_h, params_h) = (HSTRING::from(exe.as_os_str()), HSTRING::from(params));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: windows::core::PCWSTR(file_h.as_ptr()),
        lpParameters: windows::core::PCWSTR(params_h.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    let code = unsafe {
        ShellExecuteExW(&mut info).map_err(|e: windows::core::Error| {
            if e.code().0 as u32 == 0x8007_04C7 {
                anyhow!("{}", tr("管理员确认已取消", "Administrator prompt was cancelled"))
            } else {
                anyhow!("{e}")
            }
        })?;
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1u32;
        let _ = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        code
    };
    let out = std::fs::read_to_string(&report).unwrap_or_default();
    let _ = std::fs::remove_file(&report);
    if code != 0 {
        let why = out
            .lines()
            .rev()
            .find_map(|l| l.strip_prefix("Error: "))
            .unwrap_or_else(|| tr("操作失败，请重试", "Operation failed"));
        return Err(anyhow!("{why}"));
    }
    let ok_msg = out
        .lines()
        .find_map(|l| l.strip_prefix("OK: "))
        .unwrap_or_else(|| tr("修复完成", "Fixed"));
    Ok(ok_msg.to_string())
}

/// Safely opens an http/https URL, `ms-settings:...`, or `ncpa.cpl` via ShellExecuteW.
#[cfg(windows)]
pub fn open_shell_target(target: &str) -> Result<()> {
    let allowed = target.starts_with("http://")
        || target.starts_with("https://")
        || target.starts_with("ms-settings:")
        || target == "ncpa.cpl";
    if !allowed {
        return Err(anyhow!("disallowed target"));
    }
    use windows::{
        Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
        core::{HSTRING, w},
    };
    let h = HSTRING::from(target);
    let r = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            windows::core::PCWSTR(h.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        )
    };
    if (r.0 as isize) <= 32 {
        if target == "ncpa.cpl" {
            let status = Command::new("control.exe")
                .creation_flags(CREATE_NO_WINDOW)
                .arg("ncpa.cpl")
                .spawn();
            if status.is_ok() {
                return Ok(());
            }
        } else if target == "ms-settings:network-status" {
            let status = Command::new("control.exe")
                .creation_flags(CREATE_NO_WINDOW)
                .args(["/name", "Microsoft.NetworkAndSharingCenter"])
                .spawn();
            if status.is_ok() {
                return Ok(());
            }
        }
        return Err(anyhow!("ShellExecuteW failed ({})", r.0 as isize));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Local inspection structures
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct AdapterSummary {
    friendly_name: String,
    description: String,
    ipv4s: Vec<Ipv4Addr>,
    has_link_local_v6: bool,
    global_v6s: Vec<Ipv6Addr>,
    gateway_v4: Option<Ipv4Addr>,
    mtu: Option<u32>,
    is_tun: bool,
    is_vlan: bool,
}

// Only the Windows policy probe can determine per-app rules.
#[cfg_attr(target_os = "linux", allow(dead_code, reason = "Linux does not infer per-app firewall rules"))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum FirewallState {
    Disabled,
    Allowed,
    MissingAllow,
    Blocked,
    OutboundBlocked,
    #[default]
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum NetProfileState {
    PrivateOrDomain,
    Public,
    #[default]
    Unknown,
}

#[derive(Clone, Debug, Default)]
struct LocalEnv {
    egress_v4: Option<Ipv4Addr>,
    egress_adapter: Option<AdapterSummary>,
    primary_physical: Option<AdapterSummary>,
    all_local_v4: Vec<Ipv4Addr>,
    all_global_v6: Vec<Ipv6Addr>,
    virtual_lans: Vec<String>,
    tun_adapter_name: Option<String>,
    /// Set when international traffic (1.1.1.1) routes via TUN while domestic traffic (223.5.5.5)
    /// leaves directly through a physical adapter (split-tunnel proxy, e.g. Clash rule mode).
    split_tun_adapter_name: Option<String>,
    ipv6_reg_disabled: bool,
    ipv6_detour: Option<Ipv6Addr>,
    /// Set when `ipv6_detour` originates from a local TUN/VPN adapter (e.g. Clash TUN with IPv6)
    /// rather than an external side router.
    ipv6_detour_tun: Option<String>,
    system_proxy: Option<String>,
    firewall: FirewallState,
    net_profile: NetProfileState,
    router_url: Option<String>,
}

#[derive(Clone, Debug)]
struct OwnRelayProbe {
    display_host: String,
    https_ms: Option<u64>,
    qad_v4_ms: Option<u64>,
    qad_v6_ms: Option<u64>,
    https_err: Option<String>,
    /// Set when `/ping` succeeded over HTTPS, but `/relay` WebSocket Upgrade did not return 101
    /// (typically a reverse proxy missing `Upgrade` / `Connection` headers).
    ws_upgrade_err: Option<String>,
    /// External IPv4 observed by this own relay's dedicated QAD probe (if run).
    observed_v4: Option<Ipv4Addr>,
    /// True when the relay resolves to a LAN/private IP (e.g. home Pi on 192.168.x.x).
    is_lan_relay: bool,
    /// True when the relay only resolves to IPv6 while local IPv6 UDP was disabled due to detour.
    v6_only_skipped_udp: bool,
    /// True when the relay only resolves to IPv6 while this PC has no public IPv6.
    v6_only_no_local_v6: bool,
}

/// Runs the full local + network diagnostic suite.
pub async fn diagnose(input: DoctorInput) -> DoctorReport {
    let started = Instant::now();
    let mut local = tokio::task::spawn_blocking(inspect_local_env).await.unwrap_or_default();

    // Build probe URLs strictly honoring `input.public_relays`.
    rc_relay::tls::learn_all(input.own_relays.iter().flatten());
    let policy = rc_node::policy::DoctorPolicy::desktop(input.public_relays);
    let pub_urls: Vec<RelayUrl> = if policy.include_public_relays {
        net::public_relays()
    } else {
        Vec::new()
    };
    let all_probe_urls = probes::probe_urls(&input.own_relays, &pub_urls);

    let distinct_hosts: HashSet<String> = all_probe_urls
        .iter()
        .filter_map(|u| u.host_str().map(|h| h.trim_end_matches('.').to_ascii_lowercase()))
        .collect();
    let distinct_host_count = distinct_hosts.len();

    let gw_v4 = local.primary_physical.as_ref().and_then(|a| a.gateway_v4);
    let has_v6_detour = local.ipv6_detour.is_some();
    let (dns_anomaly, net_report, router_url) = tokio::join!(
        probes::check_dns_anomaly(&all_probe_urls),
        probes::net_report(&all_probe_urls, rc_relay::tls::ca(), has_v6_detour),
        probe_router_url(gw_v4),
    );
    local.router_url = router_url;

    // Per-own-relay detailed status (concurrent follow-up for HTTPS errors & missed QAD probes).
    // When multiple relays are in `all_probe_urls`, iroh's MAX_RELAYS=5 / early-abort may skip
    // an own relay's QAD probe; probing each missed own relay directly prevents false "7842/UDP" warnings.
    let all_probe_urls_len = all_probe_urls.len();
    let local_has_v6 = !local.all_global_v6.is_empty();
    let main_has_global_v4 = net_report.as_ref().and_then(|r| r.global_v4).is_some();
    let mut own_handles = Vec::new();
    for (group_idx, group) in input.own_relays.iter().enumerate() {
        if group.is_empty() {
            continue;
        }
        let display_host = group.first().map(clean_relay_label).unwrap_or_default();
        let mut timings = RelayTimings::default();
        if let Some(rep) = &net_report {
            timings.observe(rep, group);
        }
        let group_owned = group.clone();
        own_handles.push(tokio::spawn(async move {
            let mut https_ms = timings.https_ms;
            let need_qad_recheck = timings.qad_v4_ms.is_none() && timings.qad_v6_ms.is_none();
            let (is_lan_relay, has_ipv4, has_ipv6) = if https_ms.is_none() || need_qad_recheck {
                probes::inspect_relay_group_addrs(&group_owned).await
            } else {
                (false, true, false)
            };

            let mut https_err = None;
            let mut v6_only_no_local_v6 = false;
            if https_ms.is_none() {
                match probe_own_relay_https(&group_owned).await {
                    Ok(ms) => https_ms = Some(ms),
                    Err(e) => {
                        if !has_ipv4 && has_ipv6 && !local_has_v6 {
                            v6_only_no_local_v6 = true;
                            https_err = Some(
                                tr(
                                    "该中转域名仅解析到 IPv6 地址，但本机无公网 IPv6",
                                    "Relay domain resolves to IPv6 only, while this PC has no public IPv6",
                                )
                                .into(),
                            );
                        } else if !has_ipv4 && has_ipv6 && has_v6_detour {
                            https_err = Some(
                                tr(
                                    "该中转仅支持 IPv6，而本机 IPv6 路由正被接管",
                                    "Relay is IPv6-only, while this PC's IPv6 route is intercepted",
                                )
                                .into(),
                            );
                        } else {
                            https_err = Some(e);
                        }
                    }
                }
            }

            let v6_only_skipped_udp = https_ms.is_some()
                && need_qad_recheck
                && !is_lan_relay
                && has_v6_detour
                && !has_ipv4;

            // Dedicated QAD re-check if:
            // (a) this relay was reachable via HTTPS but got no QAD reply in the shared net_report, OR
            // (b) it's the primary non-LAN own relay and we have another probe server (so we can
            //     independently observe its external IPv4 to detect split-exit / side-router proxies).
            let mut observed_v4: Option<Ipv4Addr> = None;
            let need_split_exit_sample = group_idx == 0 && main_has_global_v4;
            if https_ms.is_some()
                && (need_qad_recheck || need_split_exit_sample)
                && !is_lan_relay
                && !v6_only_skipped_udp
                && all_probe_urls_len > group_owned.len()
                && let Some(sub_rep) =
                    probes::net_report(&group_owned, rc_relay::tls::ca(), has_v6_detour).await
            {
                observed_v4 = sub_rep.global_v4.map(|g| *g.ip());
                timings.observe(&sub_rep, &group_owned);
            }

            let ws_upgrade_err = if https_ms.is_some() {
                probes::probe_ws_upgrade(&group_owned, rc_relay::tls::ca())
                    .await
                    .err()
                    .map(probe_error)
            } else {
                None
            };

            OwnRelayProbe {
                display_host,
                https_ms,
                qad_v4_ms: timings.qad_v4_ms,
                qad_v6_ms: timings.qad_v6_ms,
                https_err,
                ws_upgrade_err,
                observed_v4,
                is_lan_relay,
                v6_only_skipped_udp,
                v6_only_no_local_v6,
            }
        }));
    }
    let mut own_probes: Vec<OwnRelayProbe> = Vec::with_capacity(own_handles.len());
    for h in own_handles {
        if let Ok(p) = h.await {
            own_probes.push(p);
        }
    }

    // Best public relay latency from net_report.
    let mut pub_https_best: Option<(String, u64)> = None;
    let mut pub_qad_best: Option<u64> = None;
    if let Some(rep) = &net_report
        && !pub_urls.is_empty()
    {
        for (probe, url, dur) in rep.relay_latency.iter() {
            if pub_urls.contains(url) {
                let ms = dur.as_millis().max(1) as u64;
                match probe {
                    Probe::Https => {
                        if pub_https_best.as_ref().is_none_or(|(_, b)| ms < *b) {
                            pub_https_best = Some((clean_relay_label(url), ms));
                        }
                    }
                    Probe::QadIpv4 | Probe::QadIpv6 => {
                        pub_qad_best = Some(pub_qad_best.map_or(ms, |b| b.min(ms)));
                    }
                    _ => {}
                }
            }
        }
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    build_report(
        &input,
        &local,
        dns_anomaly,
        net_report.as_ref(),
        distinct_host_count,
        &own_probes,
        pub_https_best,
        pub_qad_best,
        elapsed_ms,
    )
}

fn identify_system_proxy_brand(proxy: &str) -> Option<&'static str> {
    if proxy.contains(":7897") {
        Some("Clash Verge / Mihomo")
    } else if proxy.contains(":7890") || proxy.contains(":7891") {
        Some("Clash")
    } else if proxy.contains(":10808") || proxy.contains(":10809") {
        Some("v2rayN")
    } else if proxy.contains(":2080") || proxy.contains(":2081") {
        Some("Nekoray / sing-box")
    } else {
        None
    }
}

async fn probe_router_url(gateway: Option<Ipv4Addr>) -> Option<String> {
    let ip = gateway.filter(|ip| ip.is_private())?;
    let (http_ok, https_ok) = tokio::join!(
        async {
            tokio::time::timeout(
                Duration::from_millis(450),
                tokio::net::TcpStream::connect((ip, 80)),
            )
            .await
            .is_ok_and(|r| r.is_ok())
        },
        async {
            tokio::time::timeout(
                Duration::from_millis(450),
                tokio::net::TcpStream::connect((ip, 443)),
            )
            .await
            .is_ok_and(|r| r.is_ok())
        },
    );
    if http_ok {
        Some(format!("http://{ip}"))
    } else if https_ok {
        Some(format!("https://{ip}"))
    } else {
        None
    }
}

async fn probe_own_relay_https(urls: &[RelayUrl]) -> Result<u64, String> {
    let err = match probes::probe_https(urls, rc_relay::tls::ca()).await {
        Ok(ms) => return Ok(ms),
        Err(err) => err,
    };
    if matches!(err, ProbeError::Tls)
        && let Some(skew_mins) = probe_system_clock_skew_mins().await
    {
        return Err(if is_en() {
            format!(
                "TLS certificate check failed — local PC clock is off by ~{skew_mins} min (sync the system clock first)"
            )
        } else {
            format!(
                "TLS 证书校验失败：检测到本机系统时间偏差约 {skew_mins} 分钟，请先同步系统时间"
            )
        });
    }
    Err(probe_error(err))
}

/// Parses an HTTP `Date` header (IMF-fixdate, e.g. `Thu, 04 Dec 2026 10:15:00 GMT`)
/// into Unix epoch seconds. Returns `None` if malformed.
fn parse_http_date_unix(raw: &str) -> Option<i64> {
    let parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.len() < 5 {
        return None;
    }
    let day: i64 = parts[1].parse().ok()?;
    let month: i64 = match parts[2] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[3].parse().ok()?;
    let hms: Vec<&str> = parts[4].split(':').collect();
    if hms.len() != 3 {
        return None;
    }
    let hour: i64 = hms[0].parse().ok()?;
    let min: i64 = hms[1].parse().ok()?;
    let sec: i64 = hms[2].parse().ok()?;
    if !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    // Civil date to days since 1970-01-01 (Howard Hinnant's algorithm).
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hour * 3600 + min * 60 + sec)
}

fn clock_skew_mins_from_date_header(date_hdr: &str, now_unix: i64) -> Option<u64> {
    let server_unix = parse_http_date_unix(date_hdr)?;
    let diff_secs = (now_unix - server_unix).unsigned_abs();
    if diff_secs >= 600 {
        Some((diff_secs + 30) / 60)
    } else {
        None
    }
}

async fn probe_system_clock_skew_mins() -> Option<u64> {
    let tls = rc_relay::tls::ca()
        .client_config(iroh_relay::tls::default_provider())
        .ok()?;
    let client = reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .no_proxy()
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(2))
        .build()
        .ok()?;
    let resp = client.head(CAPTIVE_PORTAL_URL).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let date_hdr = resp.headers().get("date")?.to_str().ok()?;
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs() as i64;
    clock_skew_mins_from_date_header(date_hdr, now_unix)
}

fn probe_error(error: ProbeError) -> String {
    match error {
        ProbeError::Timeout => tr("连接超时（检查服务器 7843/TCP 防火墙或网络）", "Timed out (check server 7843/TCP firewall or network)").into(),
        ProbeError::Dns => tr("域名无法解析（检查 DNS 或域名记录）", "DNS lookup failed (check DNS or domain record)").into(),
        ProbeError::Tls => tr("TLS 证书校验失败（中转码可能已过期，建议重新复制粘贴）", "TLS certificate mismatch (relay code may be outdated)").into(),
        ProbeError::Refused => tr("端口拒绝连接（检查 rc-relay 容器是否在运行及 7843/TCP 端口）", "Connection refused (check rc-relay container & port 7843/TCP)").into(),
        ProbeError::Unreachable => tr("网络不可达（检查本机网络连接或路由）", "Network unreachable (check local connection or route)").into(),
        ProbeError::Http(status) => format!("HTTP {status}"),
        ProbeError::Upgrade(status) if is_en() => {
            format!("HTTP {status} on /relay (expected 101 Switching Protocols)")
        }
        ProbeError::Upgrade(status) => format!("/relay 返回 HTTP {status}（期望 101 WebSocket 升级）"),
        ProbeError::Other(message) => message,
    }
}

// ---------------------------------------------------------------------------
// Local network inspection
// ---------------------------------------------------------------------------

fn probe_egress_v4(target: &str) -> Option<Ipv4Addr> {
    UdpSocket::bind("0.0.0.0:0")
        .ok()
        .and_then(|s| s.connect(target).ok().and_then(|()| s.local_addr().ok()))
        .and_then(|a| match a.ip() {
            IpAddr::V4(v4) if !v4.is_unspecified() => Some(v4),
            _ => None,
        })
}

fn format_adapter_label(friendly: &str, desc: &str) -> String {
    if !desc.is_empty() && desc.to_ascii_lowercase() != friendly.to_ascii_lowercase() {
        format!("{friendly} ({desc})")
    } else {
        friendly.to_string()
    }
}

fn inspect_local_env() -> LocalEnv {
    let egress_v4_domestic = probe_egress_v4("223.5.5.5:53");
    let egress_v4_intl = probe_egress_v4("1.1.1.1:53");
    let egress_v4 = egress_v4_domestic.or(egress_v4_intl);
    let ipv6_detour = net::ipv6_detour();

    let mut domestic_adapter: Option<AdapterSummary> = None;
    let mut intl_adapter: Option<AdapterSummary> = None;
    let mut physical_candidates: Vec<AdapterSummary> = Vec::new();
    let mut all_local_v4: Vec<Ipv4Addr> = Vec::new();
    let mut all_global_v6: Vec<Ipv6Addr> = Vec::new();
    let mut virtual_lans: Vec<String> = Vec::new();
    let mut ipv6_detour_tun: Option<String> = None;

    for iface in netdev::get_interfaces() {
        if !iface.is_up() || iface.is_loopback() {
            continue;
        }
        let friendly = iface
            .friendly_name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| iface.name.clone());
        let desc = iface.description.clone().unwrap_or_default();
        let combined = format!("{} {} {}", iface.name, friendly, desc).to_ascii_lowercase();

        let is_vm = is_vm_adapter(&combined);
        let is_vlan = is_virtual_lan_adapter(&combined);
        let ipv4s: Vec<Ipv4Addr> = iface
            .ipv4
            .iter()
            .map(|n| n.addr())
            .filter(|ip| !ip.is_loopback() && !ip.is_link_local())
            .collect();
        let has_link_local_v6 = iface.ipv6.iter().any(|n| is_link_local_v6(n.addr()));
        let global_v6s: Vec<Ipv6Addr> = iface
            .ipv6
            .iter()
            .zip(
                iface
                    .ipv6_addr_flags
                    .iter()
                    .map(Some)
                    .chain(std::iter::repeat(None)),
            )
            .filter(|(n, f)| {
                rc_net::net::is_public_v6(&n.addr()) && f.is_none_or(|fl| !fl.deprecated && !fl.tentative)
            })
            .map(|(n, _)| n.addr())
            .collect();
        let gateway_v4 = iface.gateway.as_ref().and_then(|g| g.ipv4.first().copied());
        let is_tun = !is_vlan
            && (is_tun_adapter(&combined, iface.if_type)
                || ipv4s.iter().any(|ip| is_fake_ip(*ip)));

        if let Some(det) = ipv6_detour
            && is_tun
            && iface.ipv6.iter().any(|n| n.addr() == det)
        {
            ipv6_detour_tun = Some(format_adapter_label(&friendly, &desc));
        }

        if is_vlan && !ipv4s.is_empty() {
            let tag = virtual_lan_brand(&combined).unwrap_or_else(|| friendly.clone());
            if !virtual_lans.contains(&tag) {
                virtual_lans.push(tag);
            }
        }
        if !is_vm {
            all_local_v4.extend(ipv4s.iter().copied());
            all_global_v6.extend(global_v6s.iter().copied());
        }

        let summary = AdapterSummary {
            friendly_name: friendly,
            description: desc,
            ipv4s,
            has_link_local_v6,
            global_v6s,
            gateway_v4,
            mtu: iface.mtu,
            is_tun,
            is_vlan,
        };

        if let Some(ev4) = egress_v4_domestic
            && summary.ipv4s.contains(&ev4)
        {
            domestic_adapter = Some(summary.clone());
        }
        if let Some(ev4) = egress_v4_intl
            && summary.ipv4s.contains(&ev4)
        {
            intl_adapter = Some(summary.clone());
        }

        if !is_vm
            && !is_vlan
            && !summary.is_tun
            && (!summary.ipv4s.is_empty() || !summary.global_v6s.is_empty())
        {
            let is_phys_type = matches!(
                iface.if_type,
                InterfaceType::Ethernet
                    | InterfaceType::Wireless80211
                    | InterfaceType::GigabitEthernet
                    | InterfaceType::Ppp
            );
            if is_phys_type || summary.gateway_v4.is_some() {
                physical_candidates.push(summary);
            }
        }
    }

    let egress_adapter = domestic_adapter.clone().or_else(|| intl_adapter.clone());

    // Prefer the physical adapter that matches egress, else one with an IPv4 gateway,
    // else one with IPv4, else any IPv6-only physical adapter.
    let primary_physical = egress_adapter
        .as_ref()
        .filter(|a| !a.is_tun && !a.is_vlan)
        .cloned()
        .or_else(|| {
            physical_candidates
                .iter()
                .find(|a| a.gateway_v4.is_some())
                .cloned()
        })
        .or_else(|| {
            physical_candidates
                .iter()
                .find(|a| !a.ipv4s.is_empty())
                .cloned()
        })
        .or_else(|| physical_candidates.into_iter().next());

    let domestic_is_tun = domestic_adapter.as_ref().is_some_and(|a| a.is_tun);
    let intl_is_tun = intl_adapter.as_ref().is_some_and(|a| a.is_tun);
    let (tun_adapter_name, split_tun_adapter_name) = if domestic_is_tun {
        (
            domestic_adapter
                .as_ref()
                .map(|a| format_adapter_label(&a.friendly_name, &a.description)),
            None,
        )
    } else if intl_is_tun && domestic_adapter.is_some() {
        (
            None,
            intl_adapter
                .as_ref()
                .map(|a| format_adapter_label(&a.friendly_name, &a.description)),
        )
    } else if intl_is_tun {
        (
            intl_adapter
                .as_ref()
                .map(|a| format_adapter_label(&a.friendly_name, &a.description)),
            None,
        )
    } else {
        (None, None)
    };

    LocalEnv {
        egress_v4,
        egress_adapter,
        primary_physical,
        all_local_v4,
        all_global_v6,
        virtual_lans,
        tun_adapter_name,
        split_tun_adapter_name,
        ipv6_reg_disabled: check_ipv6_registry_disabled(),
        ipv6_detour,
        ipv6_detour_tun,
        system_proxy: read_system_proxy(),
        firewall: check_firewall_state(),
        net_profile: check_network_profile_state(),
        router_url: None,
    }
}

fn is_link_local_v6(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xffc0) == 0xfe80
}

fn is_vm_adapter(label_lower: &str) -> bool {
    [
        "vethernet",
        "wsl",
        "hyper-v",
        "vmware",
        "virtualbox",
        "vbox",
        "docker",
        "loopback",
        "bluetooth",
        "npcap",
        "teredo",
        "isatap",
        "wi-fi direct",
    ]
    .iter()
    .any(|k| label_lower.contains(k))
}

fn is_virtual_lan_adapter(label_lower: &str) -> bool {
    virtual_lan_brand(label_lower).is_some()
}

fn virtual_lan_brand(label_lower: &str) -> Option<String> {
    const BRANDS: [(&str, &str); 7] = [
        ("tailscale", "Tailscale"),
        ("easytier", "EasyTier"),
        ("zerotier", "ZeroTier"),
        ("radmin", "Radmin VPN"),
        ("hamachi", "Hamachi"),
        ("nebula", "Nebula"),
        ("headscale", "Headscale"),
    ];
    BRANDS
        .iter()
        .find(|(k, _)| label_lower.contains(k))
        .map(|(_, name)| (*name).to_string())
}

fn is_tun_adapter(label_lower: &str, if_type: InterfaceType) -> bool {
    const SUBSTRS: [&str; 36] = [
        "wintun",
        "clash",
        "mihomo",
        "sing-box",
        "singbox",
        "v2ray",
        "xray",
        "nekoray",
        "flclash",
        "clash verge",
        "clash-verge",
        "shadowsocks",
        "wireguard",
        "openvpn",
        "tap-windows",
        "nordlynx",
        "mullvad",
        "cloudflare warp",
        "letsvpn",
        "sangfor",
        "easyconnect",
        "atrust",
        "anyconnect",
        "globalprotect",
        "fortinet",
        "fortissl",
        "softether",
        "hillstone",
        "sslvpn",
        "pulse secure",
        "ivanti",
        "netextender",
        "sonicwall",
        "uu accelerator",
        "netease uu",
        "leigod",
    ];
    if SUBSTRS.iter().any(|k| label_lower.contains(k))
        || label_lower.contains("uu加速器")
        || label_lower.contains("biubiu")
    {
        return true;
    }
    let has_token = label_lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| matches!(tok, "tun" | "utun" | "meta" | "warp" | "mihomo" | "clash"));
    if has_token {
        return true;
    }
    matches!(if_type, InterfaceType::Tunnel | InterfaceType::ProprietaryVirtual)
}

#[cfg(windows)]
fn check_ipv6_registry_disabled() -> bool {
    let Ok(key) = Key::open(HKEY_LOCAL_MACHINE, r"SYSTEM\CurrentControlSet\Services\Tcpip6\Parameters")
    else {
        return false;
    };
    let Ok(val): Result<u32, _> = key.dword("DisabledComponents") else {
        return false;
    };
    // Bit 4 (0x10) disables IPv6 on all non-tunnel interfaces; 0xff disables all IPv6.
    (val & 0x10) != 0 || (val & 0xff) == 0xff
}

#[cfg(windows)]
fn read_system_proxy() -> Option<String> {
    let key = Key::open(HKEY_CURRENT_USER, r"Software\Microsoft\Windows\CurrentVersion\Internet Settings")
        .ok()?;
    let enabled: u32 = key.dword("ProxyEnable").unwrap_or(0);
    if enabled == 0 {
        return None;
    }
    let server: String = key.text("ProxyServer").unwrap_or_default();
    let trimmed = server.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(windows)]
fn expand_env_vars(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('%') {
            let name = &after[..end];
            if !name.is_empty()
                && let Ok(val) = std::env::var(name)
            {
                out.push_str(&val);
                rest = &after[end + 1..];
                continue;
            }
            out.push('%');
            out.push_str(name);
            out.push('%');
            rest = &after[end + 1..];
        } else {
            out.push('%');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(windows)]
fn normalize_exe_path(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('"');
    let expanded = if trimmed.contains('%') {
        expand_env_vars(trimmed)
    } else {
        trimmed.to_string()
    };
    let stripped = expanded.strip_prefix(r"\\?\").unwrap_or(&expanded);
    stripped.to_ascii_lowercase()
}

#[cfg(windows)]
fn current_exe_normalized() -> Option<String> {
    let p = install::live_exe()
        .ok()
        .or_else(|| std::env::current_exe().ok())?;
    Some(normalize_exe_path(&p.to_string_lossy()))
}

#[cfg(windows)]
struct ComGuard(bool);
#[cfg(windows)]
impl ComGuard {
    fn init() -> Self {
        use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self(hr.is_ok())
    }
}
#[cfg(windows)]
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}

#[cfg(windows)]
unsafe fn variant_to_fw_rule(
    item: &windows::Win32::System::Variant::VARIANT,
) -> Option<windows::Win32::NetworkManagement::WindowsFirewall::INetFwRule> {
    use windows::{
        Win32::System::Variant::{VT_DISPATCH, VT_UNKNOWN},
        core::Interface,
    };
    let inner = unsafe { &item.Anonymous.Anonymous };
    if inner.vt == VT_DISPATCH {
        unsafe { inner.Anonymous.pdispVal.as_ref()?.cast().ok() }
    } else if inner.vt == VT_UNKNOWN {
        unsafe { inner.Anonymous.punkVal.as_ref()?.cast().ok() }
    } else {
        None
    }
}

#[cfg(windows)]
fn check_firewall_state() -> FirewallState {
    use windows::{
        Win32::{
            NetworkManagement::WindowsFirewall::{
                INetFwPolicy2, NET_FW_ACTION_ALLOW, NET_FW_ACTION_BLOCK,
                NET_FW_IP_PROTOCOL_ANY, NET_FW_IP_PROTOCOL_TCP, NET_FW_IP_PROTOCOL_UDP,
                NET_FW_PROFILE_TYPE2, NET_FW_PROFILE2_DOMAIN, NET_FW_PROFILE2_PRIVATE,
                NET_FW_PROFILE2_PUBLIC, NET_FW_RULE_DIR_IN, NET_FW_RULE_DIR_OUT, NetFwPolicy2,
            },
            System::{
                Com::{CLSCTX_ALL, CoCreateInstance},
                Ole::IEnumVARIANT,
                Variant::VARIANT,
            },
        },
        core::Interface,
    };

    let Some(my_exe) = current_exe_normalized() else {
        return FirewallState::Unknown;
    };
    let _com = ComGuard::init();
    unsafe {
        let Ok(policy): Result<INetFwPolicy2, _> =
            CoCreateInstance(&NetFwPolicy2, None, CLSCTX_ALL)
        else {
            return FirewallState::Unknown;
        };
        let Ok(active_profiles) = policy.CurrentProfileTypes() else {
            return FirewallState::Unknown;
        };
        let mut enabled_profiles = 0i32;
        let mut outbound_block_profiles = 0i32;
        for prof in [
            NET_FW_PROFILE2_DOMAIN,
            NET_FW_PROFILE2_PRIVATE,
            NET_FW_PROFILE2_PUBLIC,
        ] {
            if (active_profiles & prof.0) != 0
                && policy
                    .get_FirewallEnabled(NET_FW_PROFILE_TYPE2(prof.0))
                    .is_ok_and(|v| v.as_bool())
            {
                enabled_profiles |= prof.0;
                if policy
                    .get_DefaultOutboundAction(NET_FW_PROFILE_TYPE2(prof.0))
                    .is_ok_and(|a| a == NET_FW_ACTION_BLOCK)
                {
                    outbound_block_profiles |= prof.0;
                }
            }
        }
        if enabled_profiles == 0 {
            return FirewallState::Disabled;
        }

        let Ok(rules) = policy.Rules() else {
            return FirewallState::Unknown;
        };
        let Ok(enum_unk) = rules._NewEnum() else {
            return FirewallState::Unknown;
        };
        let Ok(enum_var): Result<IEnumVARIANT, _> = enum_unk.cast() else {
            return FirewallState::Unknown;
        };

        let mut allowed_profiles = 0i32;
        let mut outbound_allowed_profiles = 0i32;
        let mut outbound_tcp_allowed_profiles = 0i32;
        let mut outbound_udp_allowed_profiles = 0i32;
        let mut blocked = false;
        let mut batch: [VARIANT; 32] = std::array::from_fn(|_| VARIANT::default());
        loop {
            let mut fetched = 0u32;
            let hr = enum_var.Next(&mut batch, &mut fetched);
            if fetched == 0 {
                break;
            }
            for item in batch.iter_mut().take(fetched as usize) {
                if let Some(rule) = variant_to_fw_rule(&*item)
                    && rule.Enabled().is_ok_and(|v| v.as_bool())
                    && let Ok(dir) = rule.Direction()
                    && (dir == NET_FW_RULE_DIR_IN || dir == NET_FW_RULE_DIR_OUT)
                    && let Ok(rule_profs) = rule.Profiles()
                    && (rule_profs & enabled_profiles) != 0
                    && let Ok(app) = rule.ApplicationName()
                {
                    let app_str = app.to_string();
                    if !app_str.is_empty() && normalize_exe_path(&app_str) == my_exe {
                        let proto = rule.Protocol().unwrap_or(NET_FW_IP_PROTOCOL_ANY.0);
                        let affects_udp = proto == NET_FW_IP_PROTOCOL_ANY.0
                            || proto == NET_FW_IP_PROTOCOL_UDP.0;
                        let affects_out = affects_udp || proto == NET_FW_IP_PROTOCOL_TCP.0;
                        match rule.Action() {
                            Ok(a)
                                if a == NET_FW_ACTION_BLOCK
                                    && ((dir == NET_FW_RULE_DIR_IN && affects_udp)
                                        || (dir == NET_FW_RULE_DIR_OUT && affects_out)) =>
                            {
                                blocked = true;
                            }
                            Ok(a)
                                if a == NET_FW_ACTION_ALLOW
                                    && dir == NET_FW_RULE_DIR_IN
                                    && affects_udp =>
                            {
                                let ports_any = rule
                                    .LocalPorts()
                                    .ok()
                                    .map(|b| b.to_string())
                                    .is_none_or(|p| p.is_empty() || p == "*");
                                let remote_any = rule
                                    .RemoteAddresses()
                                    .ok()
                                    .map(|b| b.to_string())
                                    .is_none_or(|r| r.is_empty() || r == "*");
                                if ports_any && remote_any {
                                    allowed_profiles |= rule_profs & enabled_profiles;
                                }
                            }
                            Ok(a)
                                if a == NET_FW_ACTION_ALLOW
                                    && dir == NET_FW_RULE_DIR_OUT
                                    && (proto == NET_FW_IP_PROTOCOL_ANY.0
                                        || proto == NET_FW_IP_PROTOCOL_TCP.0
                                        || proto == NET_FW_IP_PROTOCOL_UDP.0) =>
                            {
                                let remote_any = rule
                                    .RemoteAddresses()
                                    .ok()
                                    .map(|b| b.to_string())
                                    .is_none_or(|r| r.is_empty() || r == "*");
                                if remote_any {
                                    let masked = rule_profs & enabled_profiles;
                                    if proto == NET_FW_IP_PROTOCOL_ANY.0 {
                                        outbound_allowed_profiles |= masked;
                                    } else if proto == NET_FW_IP_PROTOCOL_TCP.0 {
                                        outbound_tcp_allowed_profiles |= masked;
                                    } else if proto == NET_FW_IP_PROTOCOL_UDP.0 {
                                        outbound_udp_allowed_profiles |= masked;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                *item = VARIANT::default();
            }
            if hr.is_err() || fetched < batch.len() as u32 {
                break;
            }
        }

        outbound_allowed_profiles |= outbound_tcp_allowed_profiles & outbound_udp_allowed_profiles;
        if blocked {
            FirewallState::Blocked
        } else if outbound_block_profiles != 0
            && (outbound_allowed_profiles & outbound_block_profiles) != outbound_block_profiles
        {
            FirewallState::OutboundBlocked
        } else if (allowed_profiles & enabled_profiles) == enabled_profiles {
            FirewallState::Allowed
        } else {
            FirewallState::MissingAllow
        }
    }
}

#[cfg(windows)]
fn check_network_profile_state() -> NetProfileState {
    use windows::Win32::{
        Networking::NetworkListManager::{
            INetworkListManager, NLM_ENUM_NETWORK_CONNECTED, NLM_NETWORK_CATEGORY_PUBLIC,
            NetworkListManager,
        },
        System::Com::{CLSCTX_ALL, CoCreateInstance},
    };
    let _com = ComGuard::init();
    unsafe {
        let Ok(mgr): Result<INetworkListManager, _> =
            CoCreateInstance(&NetworkListManager, None, CLSCTX_ALL)
        else {
            return NetProfileState::Unknown;
        };
        let Ok(nets) = mgr.GetNetworks(NLM_ENUM_NETWORK_CONNECTED) else {
            return NetProfileState::Unknown;
        };
        let mut saw_private_or_domain = false;
        let mut saw_public = false;
        let mut saw_public_internet = false;
        loop {
            let mut arr = [None];
            let mut fetched = 0u32;
            let hr = nets.Next(&mut arr, Some(&mut fetched));
            if fetched == 0 {
                break;
            }
            if let Some(net) = arr[0].take()
                && let Ok(cat) = net.GetCategory()
            {
                let name = net
                    .GetName()
                    .map(|b| b.to_string().to_ascii_lowercase())
                    .unwrap_or_default();
                let is_unidentified_virtual = name.contains("unidentified")
                    || name.contains("未识别")
                    || is_vm_adapter(&name)
                    || is_virtual_lan_adapter(&name);
                let internet = net.IsConnectedToInternet().is_ok_and(|v| v.as_bool());
                if cat == NLM_NETWORK_CATEGORY_PUBLIC {
                    if !is_unidentified_virtual {
                        saw_public = true;
                        if internet {
                            saw_public_internet = true;
                        }
                    }
                } else {
                    saw_private_or_domain = true;
                }
            }
            if hr.is_err() {
                break;
            }
        }
        if saw_public_internet || (saw_public && !saw_private_or_domain) {
            NetProfileState::Public
        } else if saw_private_or_domain {
            NetProfileState::PrivateOrDomain
        } else {
            NetProfileState::Unknown
        }
    }
}

// ---------------------------------------------------------------------------
// Elevated system fixes (invoked via `remote-control fix-net ...`)
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn fix_allow_firewall() -> Result<String> {
    let exe = install::live_exe().or_else(|_| std::env::current_exe().map_err(anyhow::Error::from))?;
    let my_exe = normalize_exe_path(&exe.to_string_lossy());

    // First remove any inbound BLOCK rule for this exe (Block always overrides Allow).
    let _ = remove_blocking_firewall_rules(&my_exe);

    let _ = Command::new("netsh")
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "advfirewall",
            "firewall",
            "delete",
            "rule",
            &format!("name={FIREWALL_ALLOW_RULE}"),
        ])
        .output();

    let out = Command::new("netsh")
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "advfirewall",
            "firewall",
            "add",
            "rule",
            &format!("name={FIREWALL_ALLOW_RULE}"),
            "dir=in",
            "action=allow",
            &format!("program={}", exe.display()),
            "enable=yes",
            "profile=any",
        ])
        .output()
        .context("run netsh")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        return Err(anyhow!(
            "netsh failed ({}): {} {}",
            out.status,
            stdout.trim(),
            stderr.trim()
        ));
    }
    // Also add outbound allow rule for enterprise networks with default-block outbound policy.
    let out_rule = format!("{FIREWALL_ALLOW_RULE}-out");
    let _ = Command::new("netsh")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["advfirewall", "firewall", "delete", "rule", &format!("name={out_rule}")])
        .output();
    let out_res = Command::new("netsh")
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "advfirewall",
            "firewall",
            "add",
            "rule",
            &format!("name={out_rule}"),
            "dir=out",
            "action=allow",
            &format!("program={}", exe.display()),
            "enable=yes",
            "profile=any",
        ])
        .output()
        .context("run netsh advfirewall add outbound rule")?;
    if !out_res.status.success() {
        let stdout = String::from_utf8_lossy(&out_res.stdout);
        let stderr = String::from_utf8_lossy(&out_res.stderr);
        return Err(anyhow!(
            "netsh outbound rule failed ({}): {} {}",
            out_res.status,
            stdout.trim(),
            stderr.trim()
        ));
    }
    Ok(tr("已添加 Windows 防火墙放行规则", "Added Windows Firewall allow rule").into())
}

#[cfg(windows)]
pub(crate) fn remove_blocking_firewall_rules_for(exe: &std::path::Path) -> Result<usize> {
    let my_exe = normalize_exe_path(&exe.to_string_lossy());
    remove_blocking_firewall_rules(&my_exe)
}

#[cfg(windows)]
fn remove_blocking_firewall_rules(my_exe_norm: &str) -> Result<usize> {
    use windows::{
        Win32::{
            NetworkManagement::WindowsFirewall::{
                INetFwPolicy2, NET_FW_ACTION_BLOCK, NET_FW_RULE_DIR_IN, NET_FW_RULE_DIR_OUT,
                NetFwPolicy2,
            },
            System::{
                Com::{CLSCTX_ALL, CoCreateInstance},
                Ole::IEnumVARIANT,
                Variant::VARIANT,
            },
        },
        core::Interface,
    };
    let _com = ComGuard::init();
    let mut removed = 0usize;
    unsafe {
        let policy: INetFwPolicy2 = CoCreateInstance(&NetFwPolicy2, None, CLSCTX_ALL)?;
        let rules = policy.Rules()?;
        let enum_var: IEnumVARIANT = rules._NewEnum()?.cast()?;
        let mut to_remove = Vec::new();
        let mut batch: [VARIANT; 32] = std::array::from_fn(|_| VARIANT::default());
        loop {
            let mut fetched = 0u32;
            let hr = enum_var.Next(&mut batch, &mut fetched);
            if fetched == 0 {
                break;
            }
            for item in batch.iter_mut().take(fetched as usize) {
                if let Some(rule) = variant_to_fw_rule(&*item)
                    && rule.Enabled().is_ok_and(|v| v.as_bool())
                    && rule
                        .Direction()
                        .is_ok_and(|d| d == NET_FW_RULE_DIR_IN || d == NET_FW_RULE_DIR_OUT)
                    && rule.Action().is_ok_and(|a| a == NET_FW_ACTION_BLOCK)
                    && let Ok(app) = rule.ApplicationName()
                    && normalize_exe_path(&app.to_string()) == my_exe_norm
                    && let Ok(name) = rule.Name()
                {
                    to_remove.push(name);
                }
                *item = VARIANT::default();
            }
            if hr.is_err() || fetched < batch.len() as u32 {
                break;
            }
        }
        for name in to_remove {
            if rules.Remove(&name).is_ok() {
                removed += 1;
            }
        }
    }
    Ok(removed)
}

#[cfg(windows)]
fn fix_enable_ipv6(adapter: Option<&str>, fix_registry: bool) -> Result<String> {
    if fix_registry {
        let key = Key::create(HKEY_LOCAL_MACHINE, r"SYSTEM\CurrentControlSet\Services\Tcpip6\Parameters")
            .context("open Tcpip6 registry key")?;
        key.set_dword("DisabledComponents", 0)
            .context("clear DisabledComponents")?;
    }
    if let Some(name) = adapter.filter(|s| !s.trim().is_empty()) {
        let escaped = name.replace('\'', "''");
        let ps_cmd = format!(
            "$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[Text.Encoding]::UTF8; $b = Get-NetAdapterBinding -ComponentID ms_tcpip6 -IncludeHidden | Where-Object {{ $_.Name -eq '{escaped}' }} | Select-Object -First 1; if (-not $b) {{ throw 'Adapter not found' }}; $b | Enable-NetAdapterBinding"
        );
        let ps_exe = std::env::var_os("SystemRoot")
            .map(|r| PathBuf::from(r).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
            .filter(|p| p.exists())
            .unwrap_or_else(|| PathBuf::from("powershell.exe"));
        let out = Command::new(&ps_exe)
            .creation_flags(CREATE_NO_WINDOW)
            .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", &ps_cmd])
            .output()
            .context("run powershell Enable-NetAdapterBinding")?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let err = if !stderr.is_empty() { stderr } else { stdout };
            return Err(anyhow!(
                "{}",
                if err.is_empty() {
                    tr("开启网卡 IPv6 失败", "Failed to enable IPv6 on adapter").to_string()
                } else {
                    err
                }
            ));
        }
        // Give Windows a moment to assign fe80:: / SLAAC IPv6 before re-testing.
        std::thread::sleep(Duration::from_millis(1500));
    }
    if fix_registry {
        Ok(tr(
            "已恢复系统 IPv6 设置（若仍未生效，重启电脑即可）",
            "Re-enabled IPv6 (a reboot may be required if registry was disabled)",
        )
        .into())
    } else {
        Ok(tr("已开启网卡 IPv6 协议", "Enabled IPv6 on network adapter").into())
    }
}

#[cfg(windows)]
fn fix_set_private_network() -> Result<String> {
    use windows::Win32::{
        Networking::NetworkListManager::{
            INetworkListManager, NLM_ENUM_NETWORK_CONNECTED, NLM_NETWORK_CATEGORY_PRIVATE,
            NLM_NETWORK_CATEGORY_PUBLIC, NetworkListManager,
        },
        System::Com::{CLSCTX_ALL, CoCreateInstance},
    };
    let _com = ComGuard::init();
    let mut changed = 0usize;
    let mut last_err: Option<anyhow::Error> = None;
    unsafe {
        let mgr: INetworkListManager = CoCreateInstance(&NetworkListManager, None, CLSCTX_ALL)
            .context("open NetworkListManager")?;
        let nets = mgr
            .GetNetworks(NLM_ENUM_NETWORK_CONNECTED)
            .context("enumerate connected networks")?;
        loop {
            let mut arr = [None];
            let mut fetched = 0u32;
            let hr = nets.Next(&mut arr, Some(&mut fetched));
            if fetched == 0 {
                break;
            }
            if let Some(net) = arr[0].take()
                && net.GetCategory().is_ok_and(|c| c == NLM_NETWORK_CATEGORY_PUBLIC)
            {
                let name = net
                    .GetName()
                    .map(|b| b.to_string().to_ascii_lowercase())
                    .unwrap_or_default();
                let is_unidentified_virtual = name.contains("unidentified")
                    || name.contains("未识别")
                    || is_vm_adapter(&name)
                    || is_virtual_lan_adapter(&name);
                if !is_unidentified_virtual {
                    match net.SetCategory(NLM_NETWORK_CATEGORY_PRIVATE) {
                        Ok(()) => changed += 1,
                        Err(e) => last_err = Some(anyhow::Error::from(e).context("set network category to Private")),
                    }
                }
            }
            if hr.is_err() {
                break;
            }
        }
    }
    if changed == 0 {
        if let Some(e) = last_err {
            return Err(e);
        }
        return Err(anyhow!(
            "{}",
            tr("未找到需要切换的公用网络", "No Public network found to switch")
        ));
    }
    Ok(tr("已切换为专用网络", "Switched network profile to Private").into())
}

// ---------------------------------------------------------------------------
// macOS: the system checks and fixes the report uses
// ---------------------------------------------------------------------------

/// The Windows fixes (firewall rule, IPv6, network category) have no Mac
/// counterpart here.
#[cfg(target_os = "macos")]
pub fn run_fix_elevated(_action: &FixAction) -> Result<String> {
    Err(anyhow!("{}", tr("此修复仅适用于 Windows", "This fix is only available on Windows")))
}

/// Opens an http/https URL in the browser.
#[cfg(target_os = "macos")]
pub fn open_shell_target(target: &str) -> Result<()> {
    if !(target.starts_with("http://") || target.starts_with("https://")) {
        return Err(anyhow!("disallowed target"));
    }
    let mut child = Command::new("/usr/bin/open").arg(target).spawn().map_err(|e| anyhow!("open: {e}"))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(not(windows))]
fn check_ipv6_registry_disabled() -> bool {
    false
}

/// The HTTP proxy set in System Settings (`scutil --proxy`), as `host:port`.
#[cfg(target_os = "macos")]
fn read_system_proxy() -> Option<String> {
    let out = Command::new("/usr/sbin/scutil").arg("--proxy").output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let value = |key: &str| {
        text.lines()
            .find_map(|l| l.trim().strip_prefix(key).and_then(|r| r.trim().strip_prefix(':')).map(|v| v.trim().to_string()))
    };
    for (enable, host, port) in [("HTTPSEnable", "HTTPSProxy", "HTTPSPort"), ("HTTPEnable", "HTTPProxy", "HTTPPort"), ("SOCKSEnable", "SOCKSProxy", "SOCKSPort")] {
        if value(enable).as_deref() == Some("1")
            && let Some(h) = value(host)
        {
            return Some(match value(port) {
                Some(p) => format!("{h}:{p}"),
                None => h,
            });
        }
    }
    None
}

/// The application firewall (`socketfilterfw`): off, or on (it asks the
/// user per app, so nothing to check further).
#[cfg(target_os = "macos")]
fn check_firewall_state() -> FirewallState {
    let out = Command::new("/usr/libexec/ApplicationFirewall/socketfilterfw").arg("--getglobalstate").output();
    match out {
        Ok(o) if o.status.success() && String::from_utf8_lossy(&o.stdout).contains("disabled") => {
            FirewallState::Disabled
        }
        _ => FirewallState::Unknown,
    }
}

// Desktop proxy and firewall configuration vary by Linux distribution.
#[cfg(target_os = "linux")]
fn read_system_proxy() -> Option<String> {
    None
}

#[cfg(target_os = "linux")]
fn check_firewall_state() -> FirewallState {
    FirewallState::Unknown
}

#[cfg(not(windows))]
fn check_network_profile_state() -> NetProfileState {
    NetProfileState::Unknown
}

#[cfg(target_os = "macos")]
fn fix_allow_firewall() -> Result<String> {
    Err(anyhow!("not available on this system"))
}

#[cfg(target_os = "macos")]
fn fix_enable_ipv6(_adapter: Option<&str>, _fix_registry: bool) -> Result<String> {
    Err(anyhow!("not available on this system"))
}

#[cfg(target_os = "macos")]
fn fix_set_private_network() -> Result<String> {
    Err(anyhow!("not available on this system"))
}

// ---------------------------------------------------------------------------
// Report synthesis
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn build_report(
    input: &DoctorInput,
    local: &LocalEnv,
    dns_anomaly: Option<DnsAnomaly>,
    net_report: Option<&NetReport>,
    distinct_host_count: usize,
    own_probes: &[OwnRelayProbe],
    pub_https_best: Option<(String, u64)>,
    pub_qad_best: Option<u64>,
    elapsed_ms: u64,
) -> DoctorReport {
    let fake_ip = match &dns_anomaly {
        Some(DnsAnomaly::FakeIp { host, ip }) => Some((host.clone(), *ip)),
        _ => None,
    };
    let dns_sinkhole = match &dns_anomaly {
        Some(DnsAnomaly::Sinkhole { host, ip }) => Some((host.clone(), *ip)),
        _ => None,
    };
    let mut items: Vec<CheckItem> = Vec::new();
    let router_url = local.router_url.clone();
    let remote_configured = input.public_relays || !own_probes.is_empty();
    let has_working_own_relay = own_probes.iter().any(|p| p.https_ms.is_some());
    let has_working_pub_relay = pub_https_best.is_some() || pub_qad_best.is_some();
    let udp_v4 = net_report.is_some_and(|r| r.udp_v4);
    let udp_v6 = net_report.is_some_and(|r| r.udp_v6);
    let global_v4 = net_report.and_then(|r| r.global_v4);
    let global_v6 = net_report.and_then(|r| r.global_v6);
    let mapping_varies_v4 = net_report.and_then(|r| r.mapping_varies_by_dest_ipv4);
    let mapping_varies_v6 = net_report.and_then(|r| r.mapping_varies_by_dest_ipv6);
    let has_public_v4 = global_v4.is_some_and(|g| local.all_local_v4.contains(g.ip()));
    let has_direct_local_v6 = global_v6.is_some_and(|g| local.all_global_v6.contains(g.ip()));
    let ipv6_direct_ready = udp_v6 && mapping_varies_v6 != Some(true);

    // 1. Captive portal (only shown if detected AND probes actually failed — avoids false
    //    positives when a self-hosted relay has no port-80 /generate_204 responder)
    if net_report.and_then(|r| r.captive_portal) == Some(true)
        && !udp_v4
        && !udp_v6
        && !has_working_own_relay
        && !has_working_pub_relay
    {
        items.push(CheckItem {
            id: "portal",
            level: Level::Err,
            title: tr(
                "网络需要网页登录认证（校园网 / 酒店 Wi-Fi）",
                "Captive portal detected (campus / hotel Wi-Fi)",
            )
            .into(),
            detail: tr("外网 HTTP 探测被重定向至认证页面", "Outbound HTTP probe was intercepted by a login portal").into(),
            guidance: tr(
                "请先在浏览器完成网络登录认证，再点击重新检测。",
                "Complete the Wi-Fi web login in your browser, then re-test.",
            )
            .into(),
            actions: vec![FixAction::OpenUrl {
                label_zh: "打开认证页面",
                label_en: "Open Login Page",
                url: CAPTIVE_PORTAL_URL.into(),
            }],
        });
    }

    // 1b. DNS sinkhole / hijacking (0.0.0.0 / :: always; 127.x / ::1 only when probes fail so local FRP/SSH tunnels don't false-alarm)
    if let Some((host, ip)) = &dns_sinkhole
        && (!ip.is_loopback() || (!has_working_own_relay && !has_working_pub_relay))
    {
        items.push(CheckItem {
            id: "dns-sinkhole",
            level: Level::Err,
            title: tr(
                "检测到 DNS 劫持或广告拦截（域名被解析到无效地址）",
                "DNS sinkhole or hijacking detected",
            )
            .into(),
            detail: if is_en() {
                format!("Relay domain {host} resolved to sinkhole/loopback address {ip}")
            } else {
                format!("中转域名 {host} 被解析为黑洞/回环地址 {ip}")
            },
            guidance: tr(
                "常见于 AdGuard Home、Pi-hole、SmartDNS、路由器去广告插件或本机 hosts 误拦截。请在去广告/DNS 规则中放行该域名，或更换 DNS（如 223.5.5.5 / 119.29.29.29）。",
                "Common with AdGuard Home, Pi-hole, router ad-blockers, or hosts rules. Allowlist this domain in your DNS filter or switch DNS (e.g. 223.5.5.5 / 1.1.1.1).",
            )
            .into(),
            actions: vec![FixAction::OpenNetworkSettings],
        });
    }

    // 2. Proxy / TUN / Virtual LAN
    if local.tun_adapter_name.is_some() || fake_ip.is_some() {
        let mut detail_parts = Vec::new();
        if let Some(name) = &local.tun_adapter_name {
            detail_parts.push(if is_en() {
                format!("Default route goes through virtual adapter: {name}")
            } else {
                format!("默认路由正经过虚拟网卡：{name}")
            });
        }
        if let Some((host, ip)) = &fake_ip {
            detail_parts.push(if is_en() {
                format!("Relay host {host} resolved to Fake-IP {ip}")
            } else {
                format!("中转域名 {host} 被解析为 Fake-IP {ip}")
            });
        }
        let title = if fake_ip.is_some() {
            tr(
                "检测到代理 TUN / Fake-IP 接管流量",
                "Proxy TUN / Fake-IP is intercepting traffic",
            )
        } else {
            tr(
                "检测到代理 TUN / VPN 虚拟网卡",
                "Proxy TUN / VPN virtual adapter detected",
            )
        };
        let both_sys_and_tun = local.tun_adapter_name.is_some() && local.system_proxy.is_some();
        let sys_brand_label = local.system_proxy.as_deref().map(|sp| {
            identify_system_proxy_brand(sp)
                .map(|b| format!("{b} ({sp})"))
                .unwrap_or_else(|| sp.to_string())
        });
        let guidance = if both_sys_and_tun {
            let label = sys_brand_label.as_deref().unwrap_or("");
            if is_en() {
                format!(
                    "Both System Proxy ({label}) and TUN mode are ON at the same time — simply turn OFF TUN mode and keep System Proxy only. Remote Control bypasses system proxies automatically, so your browser proxy and remote control won't interfere."
                )
            } else {
                format!(
                    "检测到你同时开启了系统代理（{label}）和 TUN 模式：最简单做法是直接关掉代理软件里的「TUN 模式 / 虚拟网卡」开关，只保留系统代理——浏览器翻墙不受影响，本软件会自动绕过系统代理。"
                )
            }
        } else if fake_ip.is_some() {
            tr(
                "最简单通用解法（无需写任何规则）：在 Clash / v2rayN 等代理软件中关闭「TUN 模式 / 虚拟网卡」，只保留「系统代理」——本软件会自动绕过系统代理，上网与远程控制互不干扰。若必须开 TUN，请为 Remote Control 添加进程直连，并将 *.relay.n0.iroh.link 及自建中转域名加入 fake-ip-filter。",
                "Simplest zero-rule fix: turn OFF TUN / Virtual NIC mode in Clash/v2rayN and keep only System Proxy — Remote Control bypasses system proxies automatically. If you must keep TUN on, exclude Remote Control and add *.relay.n0.iroh.link (and your private relay domain) to fake-ip-filter.",
            )
            .into()
        } else {
            tr(
                "最简单通用解法（无需写任何规则）：在代理软件中关闭「TUN 模式 / 虚拟网卡」，只保留「系统代理」——本软件会自动绕过系统代理，上网与远程控制互不干扰。若必须开 TUN，请将 Remote Control 设为进程直连；若已配好直连且下方检测正常可忽略。",
                "Simplest zero-rule fix: turn OFF TUN / Virtual NIC mode in your proxy app and keep System Proxy only — Remote Control bypasses system proxies automatically. If you must keep TUN on, exclude Remote Control (ignore this if process bypass is already set and checks below pass).",
            )
            .into()
        };
        items.push(CheckItem {
            id: "proxy",
            level: Level::Warn,
            title: title.into(),
            detail: detail_parts.join(if is_en() { "; " } else { "；" }),
            guidance,
            actions: vec![FixAction::CopyText {
                label_zh: "复制 Clash 直连规则",
                label_en: "Copy Clash Direct Rule",
                text: CLASH_DIRECT_RULE.into(),
            }],
        });
    } else if let Some(split_name) = &local.split_tun_adapter_name {
        let extra = if !local.virtual_lans.is_empty() {
            let names = local.virtual_lans.join(" / ");
            if is_en() {
                format!("; virtual LAN: {names}")
            } else {
                format!("；虚拟局域网：{names}")
            }
        } else {
            String::new()
        };
        items.push(CheckItem {
            id: "proxy",
            level: Level::Ok,
            title: tr(
                "检测到分流代理 TUN（国内直连，不受影响）",
                "Split-tunnel proxy TUN detected (domestic traffic direct)",
            )
            .into(),
            detail: if is_en() {
                format!("Domestic routes bypass TUN; international traffic uses {split_name}{extra}")
            } else {
                format!("国内路由直走物理网卡，仅海外路由经过 {split_name}{extra}")
            },
            guidance: String::new(),
            actions: Vec::new(),
        });
    } else if !local.virtual_lans.is_empty() {
        let names = local.virtual_lans.join(" / ");
        let extra = if local.system_proxy.is_some() {
            tr("；系统代理已自动忽略，不受影响", "; system proxy is automatically ignored")
        } else {
            ""
        };
        items.push(CheckItem {
            id: "proxy",
            level: Level::Ok,
            title: if is_en() {
                format!("No TUN proxy interference (virtual LAN: {names})")
            } else {
                format!("无代理干扰（检测到虚拟局域网：{names}）")
            },
            detail: if is_en() {
                format!("Devices on the same virtual LAN can connect directly{extra}")
            } else {
                format!("同组虚拟局域网设备可直接直连{extra}")
            },
            guidance: String::new(),
            actions: Vec::new(),
        });
    } else if local.system_proxy.is_some() {
        items.push(CheckItem {
            id: "proxy",
            level: Level::Ok,
            title: tr(
                "代理环境正常（已自动忽略系统代理）",
                "Proxy OK (system proxy is ignored)",
            )
            .into(),
            detail: tr(
                "检测到系统代理已开启，本软件默认直连不走系统代理，无需关闭",
                "The system proxy is active; Remote Control bypasses it automatically",
            )
            .into(),
            guidance: String::new(),
            actions: Vec::new(),
        });
    } else {
        items.push(CheckItem {
            id: "proxy",
            level: Level::Ok,
            title: tr("未检测到 TUN 干扰", "No TUN interference detected").into(),
            detail: String::new(),
            guidance: String::new(),
            actions: Vec::new(),
        });
    }

    // 2b. Side-router IPv4 transparent proxy / multi-WAN split-exit detection
    if let Some(g4) = global_v4 {
        let g4_ip = *g4.ip();
        let g4_public = !g4_ip.is_private()
            && !g4_ip.is_loopback()
            && !is_cgnat_v4(g4_ip)
            && !is_fake_ip(g4_ip);
        if g4_public
            && let Some(diff_probe) = own_probes.iter().find(|p| {
                p.observed_v4.is_some_and(|obs| {
                    obs != g4_ip
                        && !obs.is_private()
                        && !obs.is_loopback()
                        && !is_cgnat_v4(obs)
                        && !is_fake_ip(obs)
                })
            })
            && let Some(obs_ip) = diff_probe.observed_v4
        {
            items.push(CheckItem {
                id: "split-exit",
                level: Level::Warn,
                title: tr(
                    "检测到多出口 / 旁路由 IPv4 透明代理分流",
                    "Split-exit IPv4 or side-router transparent proxy detected",
                )
                .into(),
                detail: if is_en() {
                    format!(
                        "Different probes saw different public IPv4 exits ({g4_ip} vs {obs_ip} via {})",
                        diff_probe.display_host
                    )
                } else {
                    format!(
                        "不同节点看到的外网 IPv4 出口不一致（{g4_ip} vs {} 看到的 {obs_ip}）",
                        diff_probe.display_host
                    )
                },
                guidance: tr(
                    "不同目标走了不同的公网出口，常见于旁路由（OpenWrt/软路由）透明代理接管了部分 UDP 或宽带多拨分流，会导致 P2P 穿透地址错乱。建议在旁路由将本机 IP 或中转域名设为直连绕过透明代理。",
                    "Outbound UDP hits different public exits depending on destination (typical of side-router transparent UDP proxies or multi-WAN load balancing), which breaks P2P hole-punching. Bypass this PC or your relay domains on the side router.",
                )
                .into(),
                actions: Vec::new(),
            });
        }
    }

    // 2c. Low MTU warning (< 1280 violates RFC IPv6/QUIC minimum; 1280 itself is valid for WireGuard/tunnels)
    if let Some(adapter) = local.egress_adapter.as_ref().or(local.primary_physical.as_ref())
        && let Some(mtu) = adapter.mtu.filter(|&m| m > 0 && m < 1280)
    {
        items.push(CheckItem {
            id: "mtu",
            level: Level::Warn,
            title: if is_en() {
                format!("Low network adapter MTU ({mtu})")
            } else {
                format!("当前出口网卡 MTU 偏小（{mtu}）")
            },
            detail: if is_en() {
                format!(
                    "Adapter \"{}\" has MTU {mtu} (< 1280), which may fragment or stall QUIC video packets",
                    adapter.friendly_name
                )
            } else {
                format!(
                    "网卡「{}」MTU 为 {mtu}（低于 1280 最小标准），可能导致 QUIC 画面分片或卡死",
                    adapter.friendly_name
                )
            },
            guidance: tr(
                "通常由隧道 VPN、PPPoE 嵌套或手动改小 MTU 导致。如非必要请保持默认 MTU（1500/1492），或关闭多余的虚拟网卡隧道。",
                "Usually caused by nested VPN/PPPoE tunnels or manual MTU overrides. Restore default MTU (1500/1492) or disable extra tunnel adapters if video stalls.",
            )
            .into(),
            actions: vec![FixAction::OpenNetworkAdapters],
        });
    }

    // 3. UDP & NAT hole-punching qualification
    let egress_is_vlan = local.egress_adapter.as_ref().is_some_and(|a| a.is_vlan);
    let cgnat_detected = !egress_is_vlan
        && (local.egress_v4.is_some_and(is_cgnat_v4)
            || global_v4.is_some_and(|g| is_cgnat_v4(*g.ip())));
    let side_router_present = local.ipv6_detour.is_some() && local.ipv6_detour_tun.is_none();
    if !remote_configured {
        items.push(CheckItem {
            id: "nat",
            level: Level::Err,
            title: tr(
                "无法跨网连接（未启用公网辅助且无自建中转）",
                "Cross-network unavailable (public assist off & no private relay)",
            )
            .into(),
            detail: tr(
                "当前设置下仅能连接同一局域网内的设备",
                "With current settings, only devices on the same LAN can connect",
            )
            .into(),
            guidance: tr(
                "跨网使用请开启「公网辅助连接」（仅交换地址不传画面），或配置自建中转。",
                "Enable Public Relay Assist (address exchange only) or add a Private Relay.",
            )
            .into(),
            actions: vec![FixAction::EnablePublicRelays, FixAction::JumpRelays],
        });
    } else if has_public_v4 {
        items.push(CheckItem {
            id: "nat",
            level: Level::Ok,
            title: tr(
                "拥有公网 IPv4（最佳直连条件）",
                "Public IPv4 detected (best P2P condition)",
            )
            .into(),
            detail: global_v4
                .map(|g| if is_en() { format!("Public address: {g}") } else { format!("公网地址：{g}") })
                .unwrap_or_default(),
            guidance: String::new(),
            actions: Vec::new(),
        });
    } else if !udp_v4 && udp_v6 {
        let mut actions = Vec::new();
        if !has_working_own_relay {
            actions.push(FixAction::JumpRelays);
        }
        let title = if ipv6_direct_ready {
            tr(
                "IPv4 出站 UDP 无响应，但 IPv6 可直连",
                "IPv4 outbound UDP unreachable, but IPv6 direct works",
            )
        } else {
            tr(
                "IPv4 出站 UDP 无响应，IPv6 处于对称 NAT66",
                "IPv4 outbound UDP unreachable; IPv6 is behind Symmetric NAT66",
            )
        };
        let guidance = if has_working_own_relay {
            tr(
                "只要对端也具备可用 IPv6，即可尝试 IPv6 直连；若对端仅支持 IPv4 或直连失败，当前已配置可用的自建中转，程序会自动通过该中转（含 TCP 7843）连接。",
                "Peers with reachable IPv6 can try direct IPv6. For IPv4-only peers or when direct fails, your private relay is ready (including TCP 7843 fallback).",
            )
        } else if !ipv6_direct_ready {
            tr(
                "IPv4 UDP 超时且 IPv6 处于对称 NAT66，跨网直连成功率较低。建议在路由器关闭 NAT66 改用原生 IPv6，或配置自建中转（自动走 TCP 7843）。",
                "IPv4 UDP timed out and IPv6 is behind Symmetric NAT66. Disable NAT66 for native IPv6 on your router, or deploy a private relay (TCP 7843).",
            )
        } else {
            tr(
                "常见于运营商或校园网限制了跨境/部分 IPv4 UDP，并不影响国内 IPv6 直连。只要对端（如手机流量、带 IPv6 的宽带）也具备 IPv6，通常可直接建立 P2P 直连；若对端只有纯 IPv4，建议配置自建中转（自动走 TCP 7843）。",
                "Common when cross-border or IPv4 UDP is filtered while IPv6 remains open. Peers with IPv6 (e.g., mobile data or IPv6 broadband) can still connect directly; deploy a private relay (TCP 7843) for IPv4-only peers.",
            )
        };
        items.push(CheckItem {
            id: "nat",
            level: Level::Warn,
            title: title.into(),
            detail: tr(
                "HTTPS 节点与 IPv6 UDP 均已连通，仅 IPv4 UDP 探测超时",
                "HTTPS and IPv6 UDP probes succeeded, while IPv4 UDP timed out",
            )
            .into(),
            guidance: guidance.into(),
            actions,
        });
    } else if !udp_v4 {
        let any_tcp = has_working_own_relay || has_working_pub_relay;
        if any_tcp {
            let mut actions = Vec::new();
            if !has_working_own_relay {
                actions.push(FixAction::JumpRelays);
            }
            let slow_pub_only = !has_working_own_relay
                && pub_https_best.as_ref().is_some_and(|(_, ms)| *ms >= 400);
            let title = if slow_pub_only {
                tr(
                    "UDP 探测全部超时（可能被拦截或跨境丢包）",
                    "All UDP probes timed out (blocked or high cross-border loss)",
                )
            } else {
                tr(
                    "出站 UDP 被拦截，无法建立 P2P 直连",
                    "Outbound UDP is blocked — P2P hole-punching unavailable",
                )
            };
            let detail = if let Some((_, ms)) = &pub_https_best
                && slow_pub_only
            {
                if is_en() {
                    format!("Public assist HTTPS responded slowly ({ms} ms), and all UDP probes timed out within 3s")
                } else {
                    format!("海外公网辅助节点延迟较高（{ms} ms），3 秒内未收到任何 UDP 回包")
                }
            } else {
                tr(
                    "HTTPS 节点可连通，但所有 UDP 探测均无响应",
                    "HTTPS reachable, but all UDP probes timed out",
                )
                .into()
            };
            let guidance = if has_working_own_relay {
                tr(
                    "此为运营商或企业防火墙对 UDP 的硬性限制，调整本机设置通常无效。当前已配置可用的自建中转，程序将自动通过 TCP 7843 端口进行中转连接。",
                    "Your network firewall blocks UDP — local PC tweaks cannot bypass it. Your private relay is reachable and will automatically relay over TCP 7843.",
                )
            } else if slow_pub_only {
                tr(
                    "可能是企业/校园网防火墙拦截了 UDP，也可能是当前到海外公共节点的跨境 UDP 丢包限速（若属后者，国内两端 P2P 仍可能直连）。建议部署国内或近地自建中转：既可准确探测本地网络，又可在 UDP 受阻时自动走 TCP 7843 中转。",
                    "Either your firewall blocks UDP, or cross-border UDP to the overseas public relays suffered heavy packet loss (domestic P2P may still work). Deploying a nearby private relay gives accurate diagnostics and automatic TCP 7843 fallback.",
                )
            } else {
                tr(
                    "此为运营商或企业防火墙对 UDP 的硬性限制，P2P 直连在此网络下无法生效。建议部署自建中转（程序将自动通过 TCP 7843 端口连接）。",
                    "Your network firewall blocks all UDP, so P2P cannot work here. Deploy a private relay (automatically uses TCP 7843).",
                )
            };
            items.push(CheckItem {
                id: "nat",
                level: if has_working_own_relay { Level::Warn } else { Level::Err },
                title: title.into(),
                detail,
                guidance: guidance.into(),
                actions,
            });
        } else {
            items.push(CheckItem {
                id: "nat",
                level: Level::Err,
                title: tr(
                    "无法连通任何外网探测节点",
                    "Cannot reach any remote probe server",
                )
                .into(),
                detail: tr(
                    "所有节点的 TCP 和 UDP 探测均超时或失败",
                    "Both TCP and UDP probes failed for all configured relays",
                )
                .into(),
                guidance: tr(
                    "请检查本机网络连接是否正常、是否被代理规则拦截，或自建中转服务器是否在线。",
                    "Check internet access, proxy rules, or whether your private relay is online.",
                )
                .into(),
                actions: vec![FixAction::JumpRelays],
            });
        }
    } else {
        match mapping_varies_v4 {
            Some(false) => {
                items.push(CheckItem {
                    id: "nat",
                    level: Level::Ok,
                    title: tr(
                        "圆锥型 NAT（具备 P2P 穿透条件）",
                        "Cone NAT (eligible for P2P hole-punching)",
                    )
                    .into(),
                    detail: global_v4
                        .map(|g| if is_en() { format!("Mapped external address: {g}") } else { format!("外网映射：{g}") })
                        .unwrap_or_default(),
                    guidance: String::new(),
                    actions: Vec::new(),
                });
            }
            Some(true) => {
                let mut actions = Vec::new();
                if let Some(url) = &router_url {
                    actions.push(FixAction::OpenUrl {
                        label_zh: "打开路由器后台",
                        label_en: "Open Router Admin",
                        url: url.clone(),
                    });
                }
                if !has_working_own_relay {
                    actions.push(FixAction::JumpRelays);
                }
                let guidance = if ipv6_direct_ready {
                    tr(
                        "IPv4 为对称 NAT，对端同为严格网络时无法通过 IPv4 建立 P2P 直连。本机 IPv6 当前可用，若对端同样具备 IPv6 即可直接连接；否则需借助自建中转。",
                        "IPv4 is Symmetric NAT, which fails against another strict NAT. Your IPv6 works, so you can connect directly if the peer also has IPv6; otherwise use a private relay.",
                    )
                } else if cgnat_detected {
                    tr(
                        "检测到运营商级大内网 CGNAT（100.64.0.0/10）叠加对称 NAT，仅把光猫改桥接通常无法消除。建议开启 IPv6 直连、使用虚拟局域网（Tailscale/EasyTier）或配置自建中转。",
                        "Carrier-grade NAT (CGNAT 100.64.0.0/10) with Symmetric NAT detected — router bridge mode alone cannot bypass ISP CGNAT. Enable IPv6, use Tailscale/EasyTier, or deploy a private relay.",
                    )
                } else if side_router_present {
                    tr(
                        "检测到局域网存在旁路由，IPv4 对称 NAT 可能是旁路由的 UDP 透明代理或上游宽带策略所致。可先在旁路由为本机放行 UDP 直连，或在主路由开启原生 IPv6 / 配置自建中转。",
                        "A LAN side router is active; IPv4 Symmetric NAT may be caused by side-router UDP transparent proxying or ISP NAT. Try bypassing UDP transparent proxy for this PC, enabling native IPv6, or using a private relay.",
                    )
                } else {
                    tr(
                        "此为路由器或运营商 NAT 策略限制，本地软件无法修改。家庭宽带可在路由器开启 IPv6 或将光猫改为桥接模式；企业或校园网通常无法调整策略，建议在对端启用 IPv6、使用虚拟局域网（Tailscale/EasyTier）或配置自建中转。",
                        "Controlled by your router/ISP NAT — local tweaks cannot change it. On home broadband, enable IPv6 or router bridge mode; on corporate/campus networks, use IPv6 on both ends, Tailscale/EasyTier, or a private relay.",
                    )
                };
                let cgnat_tag = if cgnat_detected {
                    tr(" · 处于运营商 CGNAT 大内网", " · ISP CGNAT 100.64.0.0/10")
                } else {
                    ""
                };
                items.push(CheckItem {
                    id: "nat",
                    level: Level::Warn,
                    title: tr(
                        "对称型 NAT（IPv4 穿透受限）",
                        "Symmetric NAT (IPv4 P2P limited)",
                    )
                    .into(),
                    detail: global_v4
                        .map(|g| {
                            if is_en() {
                                format!("External port changes per destination (sample: {g}{cgnat_tag})")
                            } else {
                                format!("访问不同服务器时外网端口会变化（示例：{g}{cgnat_tag}）")
                            }
                        })
                        .unwrap_or_default(),
                    guidance: guidance.into(),
                    actions,
                });
            }
            None => {
                if distinct_host_count < 2 {
                    items.push(CheckItem {
                        id: "nat",
                        level: Level::Info,
                        title: tr(
                            "IPv4 UDP 正常，已跳过 NAT 类型检测",
                            "IPv4 UDP works (NAT type skipped)",
                        )
                        .into(),
                        detail: global_v4
                            .map(|g| if is_en() { format!("Mapped external address: {g}") } else { format!("外网映射：{g}") })
                            .unwrap_or_default(),
                        guidance: tr(
                            "判断圆锥/对称 NAT 需要对比至少 2 个不同服务器；当前仅配置了 1 个自建中转且已关闭「公网辅助连接」，程序不会未经允许访问公网节点。如需检测 NAT 类型，可临时开启公网辅助或添加第 2 个中转后重试。",
                            "Detecting Cone vs Symmetric NAT requires comparing at least 2 distinct servers. With only 1 private relay and Public Assist turned off, no public server is contacted. Enable Public Assist temporarily or add a 2nd relay to test NAT type.",
                        )
                        .into(),
                        actions: vec![FixAction::EnablePublicRelays],
                    });
                } else {
                    items.push(CheckItem {
                        id: "nat",
                        level: Level::Warn,
                        title: tr(
                            "仅 1 个节点收到 UDP 响应，未能判断 NAT 类型",
                            "Only 1 server replied over UDP — NAT type undetermined",
                        )
                        .into(),
                        detail: global_v4
                            .map(|g| if is_en() { format!("Mapped external address: {g}") } else { format!("外网映射：{g}") })
                            .unwrap_or_default(),
                        guidance: tr(
                            "其余节点 UDP 超时或不可达，可能是跨境链路丢包、服务器未放行 7842/UDP，或代理分流干扰。",
                            "Other servers timed out over UDP (possible packet loss, port 7842/UDP blocked, or proxy interference).",
                        )
                        .into(),
                        actions: Vec::new(),
                    });
                }
            }
        }
    }

    // 4. IPv6 Direct Connectivity (4 distinct root causes)
    let phys_name = local
        .primary_physical
        .as_ref()
        .map(|a| a.friendly_name.clone());
    let phys_missing_v6_binding = local
        .primary_physical
        .as_ref()
        .is_some_and(|a| !a.has_link_local_v6);

    if cfg!(windows) && (local.ipv6_reg_disabled || phys_missing_v6_binding) {
        let detail = match (local.ipv6_reg_disabled, &phys_name) {
            (true, Some(n)) if phys_missing_v6_binding => {
                if is_en() {
                    format!("Windows registry disables IPv6 and adapter \"{n}\" has TCP/IPv6 unchecked")
                } else {
                    format!("系统注册表禁用了 IPv6，且网卡「{n}」未勾选 Internet 协议版本 6 (TCP/IPv6)")
                }
            }
            (true, _) => tr(
                "Windows 注册表 Tcpip6\\Parameters\\DisabledComponents 禁用了 IPv6",
                "Windows registry Tcpip6\\Parameters\\DisabledComponents disables IPv6",
            )
            .into(),
            (false, Some(n)) => {
                if is_en() {
                    format!("Adapter \"{n}\" has no fe80:: link-local IPv6 — \"Internet Protocol Version 6 (TCP/IPv6)\" is unchecked")
                } else {
                    format!("网卡「{n}」未启用 Internet 协议版本 6 (TCP/IPv6)（未分配 fe80:: 本地地址）")
                }
            }
            (false, None) => String::new(),
        };
        items.push(CheckItem {
            id: "ipv6",
            level: Level::Warn,
            title: tr(
                "本机网卡未开启 IPv6 协议",
                "IPv6 protocol is disabled on this PC",
            )
            .into(),
            detail,
            guidance: tr(
                "多数家庭宽带、校园网及手机热点均提供公网 IPv6；开启后两端具备 IPv6 即可绕过 IPv4 NAT 直接连接。点击下方一键开启（也可在「网络连接 → 网卡属性」中手动勾选）。",
                "Most home broadband, campus Wi-Fi, and mobile hotspots provide public IPv6. Enabling it lets peers bypass IPv4 NAT directly.",
            )
            .into(),
            actions: vec![
                FixAction::EnableIpv6 {
                    adapter_name: if phys_missing_v6_binding { phys_name.clone() } else { None },
                    fix_registry: local.ipv6_reg_disabled,
                },
                FixAction::OpenNetworkAdapters,
            ],
        });
    } else if let Some(src) = local.ipv6_detour {
        if let Some(tun_name) = &local.ipv6_detour_tun {
            items.push(CheckItem {
                id: "ipv6",
                level: Level::Warn,
                title: tr(
                    "代理 TUN 接管了 IPv6，已自动停用 IPv6 直连",
                    "Proxy TUN is intercepting IPv6 — IPv6 direct disabled",
                )
                .into(),
                detail: if is_en() {
                    format!("Outbound IPv6 leaves via virtual adapter {tun_name} ({src})")
                } else {
                    format!("出网 IPv6 经过虚拟网卡 {tun_name}（{src}），非本机公网地址")
                },
                guidance: tr(
                    "最简单通用解法：在代理软件中关闭「TUN 模式」只留「系统代理」（本程序自动绕过系统代理）。若需保留 TUN，请在 TUN 设置中关闭 IPv6，或为 Remote Control 添加直连规则。",
                    "Simplest fix: turn OFF TUN mode and keep System Proxy only (Remote Control bypasses system proxies). To keep TUN on, disable IPv6 in TUN settings or exclude Remote Control.",
                )
                .into(),
                actions: vec![FixAction::CopyText {
                    label_zh: "复制 Clash 直连规则",
                    label_en: "Copy Clash Direct Rule",
                    text: CLASH_DIRECT_RULE.into(),
                }],
            });
        } else {
            items.push(CheckItem {
                id: "ipv6",
                level: Level::Warn,
                title: tr(
                    "IPv6 经旁路由绕行，已自动停用 IPv6 直连",
                    "IPv6 routed through a side router — IPv6 direct disabled",
                )
                .into(),
                detail: if is_en() {
                    format!("Outbound IPv6 leaves from non-public address {src}")
                } else {
                    format!("出网 IPv6 源地址为 {src}（非本机公网地址）")
                },
                guidance: tr(
                    "旁路由接管 IPv6 会导致入站和回包路径不一致、握手卡死，程序已自动回退到 IPv4。如需恢复 IPv6 直连，请在旁路由关闭 IPv6 代理/劫持，或将本机 IPv6 网关指回主路由。",
                    "Side-router IPv6 interception breaks direct handshakes, so IPv6 was automatically disabled. Turn off IPv6 proxying on the side router or point the IPv6 gateway back to your main router.",
                )
                .into(),
                actions: Vec::new(),
            });
        }
    } else if udp_v6 && mapping_varies_v6 == Some(true) {
        let mut actions = Vec::new();
        if let Some(url) = &router_url {
            actions.push(FixAction::OpenUrl {
                label_zh: "打开路由器后台",
                label_en: "Open Router Admin",
                url: url.clone(),
            });
        }
        if !has_working_own_relay {
            actions.push(FixAction::JumpRelays);
        }
        items.push(CheckItem {
            id: "ipv6",
            level: Level::Warn,
            title: tr(
                "IPv6 处于对称 NAT66（直连穿透受限）",
                "IPv6 behind Symmetric NAT66 (direct P2P limited)",
            )
            .into(),
            detail: global_v6
                .map(|g| {
                    if is_en() {
                        format!("External IPv6 port varies per destination (sample: {g})")
                    } else {
                        format!("访问不同服务器时外网 IPv6 端口会变化（示例：{g}）")
                    }
                })
                .unwrap_or_default(),
            guidance: tr(
                "路由器或上游网络对 IPv6 启用了对称 NAT66，对端同为严格网络时 IPv6 同样无法直连。建议在路由器关闭 NAT66 改用原生 IPv6（中继/透传），或配置自建中转。",
                "Your router or ISP applies Symmetric NAT66 to IPv6, which fails against another strict NAT. Switch your router to native IPv6 (passthrough/relay) or use a private relay.",
            )
            .into(),
            actions,
        });
    } else if udp_v6 && !has_direct_local_v6 && global_v6.is_some() {
        items.push(CheckItem {
            id: "ipv6",
            level: Level::Ok,
            title: tr("IPv6 可穿透（NAT66）", "IPv6 reachable (NAT66)").into(),
            detail: global_v6
                .map(|g| {
                    if is_en() {
                        format!("Mapped IPv6: {g} (differs from local address — router uses NAT66)")
                    } else {
                        format!("外网 IPv6：{g}（与本机地址不同，路由器开启了 NAT66）")
                    }
                })
                .unwrap_or_default(),
            guidance: String::new(),
            actions: Vec::new(),
        });
    } else if udp_v6 {
        items.push(CheckItem {
            id: "ipv6",
            level: Level::Ok,
            title: tr("IPv6 可直连", "IPv6 direct connectivity ready").into(),
            detail: global_v6
                .map(|g| if is_en() { format!("Public IPv6: {g}") } else { format!("公网 IPv6：{g}") })
                .unwrap_or_default(),
            guidance: String::new(),
            actions: Vec::new(),
        });
    } else if let Some(local_v6) = local.all_global_v6.first().copied() {
        if remote_configured {
            let mut actions = Vec::new();
            if matches!(local.firewall, FirewallState::MissingAllow | FirewallState::Blocked) {
                actions.push(FixAction::AllowFirewall);
            }
            actions.push(FixAction::OpenNetworkAdapters);
            if let Some(url) = &router_url {
                actions.push(FixAction::OpenUrl {
                    label_zh: "打开路由器后台",
                    label_en: "Open Router Admin",
                    url: url.clone(),
                });
            }
            items.push(CheckItem {
                id: "ipv6",
                level: Level::Warn,
                title: tr(
                    "本机有公网 IPv6，但 IPv6 UDP 不通",
                    "Public IPv6 present, but IPv6 UDP failed",
                )
                .into(),
                detail: if is_en() {
                    format!("Local global IPv6: {local_v6} — no UDP reply received over IPv6")
                } else {
                    format!("本机公网地址：{local_v6}，但外网 IPv6 UDP 探测未收到回包")
                },
                guidance: if cfg!(windows) {
                    tr(
                        "请检查 Windows 防火墙、光猫或路由器的 IPv6 防火墙，以及网卡的 IPv6 校验和卸载设置。",
                        "Check Windows Firewall, the router/ONT IPv6 firewall, and NIC IPv6 checksum offload.",
                    )
                } else {
                    tr(
                        "请检查本机、光猫或路由器的防火墙是否限制 IPv6 UDP。IPv4 直连不受此检测结果影响。",
                        "Check whether the local or router firewall restricts IPv6 UDP. IPv4 direct connections can still work.",
                    )
                }
                .into(),
                actions,
            });
        } else {
            items.push(CheckItem {
                id: "ipv6",
                level: Level::Info,
                title: tr("本机已获取公网 IPv6（未做外网探测）", "Public IPv6 assigned (not probed externally)").into(),
                detail: format!("{local_v6}"),
                guidance: String::new(),
                actions: Vec::new(),
            });
        }
    } else if cfg!(unix) && phys_missing_v6_binding {
        items.push(CheckItem {
            id: "ipv6",
            level: Level::Info,
            title: tr("主网卡未检测到 IPv6 地址", "No IPv6 address detected on the primary interface").into(),
            detail: phys_name.unwrap_or_default(),
            guidance: tr(
                "如需使用 IPv6，请检查网卡和路由器的 IPv6 配置。",
                "If you need IPv6, check the network interface and router settings.",
            )
            .into(),
            actions: Vec::new(),
        });
    } else {
        let mut actions = Vec::new();
        if let Some(url) = &router_url {
            actions.push(FixAction::OpenUrl {
                label_zh: "打开路由器后台",
                label_en: "Open Router Admin",
                url: url.clone(),
            });
        }
        items.push(CheckItem {
            id: "ipv6",
            level: Level::Info,
            title: tr(
                "上游网络未分配公网 IPv6",
                "No public IPv6 assigned by router/ISP",
            )
            .into(),
            detail: tr(
                "本机网卡 IPv6 协议已正常开启，但路由器或宽带未下发公网 IPv6 地址",
                "IPv6 is enabled on this PC, but the router/ISP did not assign a public IPv6 address",
            )
            .into(),
            guidance: tr(
                "本机网络配置无需修改。家庭宽带可在路由器后台开启 IPv6（原生/DHCPv6）或将光猫改为桥接模式；企业内网通常未启用 IPv6，属正常现象，仍可通过 IPv4 P2P 直连或自建中转正常使用。",
                "Your PC is fine. On home Wi-Fi, enable IPv6 in your router; corporate networks rarely offer IPv6 — IPv4 P2P or a private relay works just fine.",
            )
            .into(),
            actions,
        });
    }

    // 5. Only Windows can report per-application rules.
    match local.firewall {
        FirewallState::Blocked => {
            items.push(CheckItem {
                id: "firewall",
                level: Level::Err,
                title: tr(
                    "Windows 防火墙正在阻止本程序",
                    "Windows Firewall is blocking this app",
                )
                .into(),
                detail: tr(
                    "存在针对当前 exe 的入站或出站阻止规则（通常因首次防火墙授权提示时点击了取消所致）",
                    "An inbound or outbound Block rule exists for this executable",
                )
                .into(),
                guidance: tr(
                    "点击下方一键修复，自动清理阻止规则并添加放行规则。",
                    "Click below to remove the block rules and allow inbound connections.",
                )
                .into(),
                actions: vec![FixAction::AllowFirewall],
            });
        }
        FirewallState::OutboundBlocked => {
            items.push(CheckItem {
                id: "firewall",
                level: Level::Err,
                title: tr(
                    "Windows 防火墙默认阻止出站连接",
                    "Windows Firewall blocks outbound traffic by default",
                )
                .into(),
                detail: tr(
                    "当前网络配置文件开启了「默认阻止出站」（常见于企业组策略），且尚未为本程序添加出站放行规则",
                    "Active profile has Default Outbound Action = Block (common in enterprise GPO) with no outbound allow rule for this app",
                )
                .into(),
                guidance: tr(
                    "点击下方一键修复，自动为本程序添加入站与出站放行规则。",
                    "Click below to add both inbound and outbound allow rules for this executable.",
                )
                .into(),
                actions: vec![FixAction::AllowFirewall],
            });
        }
        FirewallState::MissingAllow => {
            items.push(CheckItem {
                id: "firewall",
                level: Level::Warn,
                title: tr(
                    "Windows 防火墙尚未放行当前程序",
                    "No Windows Firewall allow rule for this executable",
                )
                .into(),
                detail: tr(
                    "未装后台服务或移动 exe 路径后，防火墙可能静默拦截入站直连与局域网发现",
                    "Without an allow rule, Windows Firewall may silently drop inbound P2P and LAN discovery",
                )
                .into(),
                guidance: tr(
                    "点击下方一键添加防火墙放行规则（支持专用与公用网络）。",
                    "Click below to add a Windows Firewall inbound allow rule for this executable.",
                )
                .into(),
                actions: vec![FixAction::AllowFirewall],
            });
        }
        FirewallState::Allowed => {
            items.push(CheckItem {
                id: "firewall",
                level: Level::Ok,
                title: tr("Windows 防火墙已放行", "Windows Firewall allows this app").into(),
                detail: String::new(),
                guidance: String::new(),
                actions: Vec::new(),
            });
        }
        FirewallState::Disabled if cfg!(unix) => {
            items.push(CheckItem {
                id: "firewall",
                level: Level::Info,
                title: format!("{OS_NAME} {}", tr("应用防火墙已关闭", "application firewall is off")),
                detail: String::new(),
                guidance: String::new(),
                actions: Vec::new(),
            });
        }
        FirewallState::Disabled => {
            items.push(CheckItem {
                id: "firewall",
                level: Level::Ok,
                title: tr("Windows 防火墙未开启", "Windows Firewall is off").into(),
                detail: tr(
                    "系统自带防火墙已关闭；若安装了火绒、360、电脑管家等第三方安全软件，请确认已放行本程序",
                    "System firewall is disabled; if you use third-party antivirus/firewall software, ensure this app is allowed",
                )
                .into(),
                guidance: String::new(),
                actions: Vec::new(),
            });
        }
        FirewallState::Unknown if cfg!(target_os = "linux") => {
            items.push(CheckItem {
                id: "firewall",
                level: Level::Info,
                title: tr("未检测 Linux 防火墙规则", "Linux firewall rules not checked").into(),
                detail: tr(
                    "如直连异常，请核对本机防火墙的 UDP 规则。",
                    "If direct connections fail, check local UDP firewall rules.",
                )
                .into(),
                guidance: String::new(),
                actions: Vec::new(),
            });
        }
        FirewallState::Unknown => {}
    }

    // 6. Private relays & public assist status
    for p in own_probes {
        let qad_ms = match (p.qad_v4_ms, p.qad_v6_ms) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        if let Some(ws_err) = &p.ws_upgrade_err
            && p.https_ms.is_some()
        {
            items.push(CheckItem {
                id: "relay-own",
                level: Level::Err,
                title: if is_en() {
                    format!("Private relay reverse proxy blocks WebSocket upgrade: {}", p.display_host)
                } else {
                    format!("自建中转反代未放行 WebSocket 升级：{}", p.display_host)
                },
                detail: if is_en() {
                    format!("HTTPS /ping OK ({} ms), but {ws_err}", p.https_ms.unwrap_or(0))
                } else {
                    format!("HTTPS /ping 正常（{} ms），但 {ws_err}", p.https_ms.unwrap_or(0))
                },
                guidance: tr(
                    "中转服务 /ping 可通但 /relay 协议升级被拒绝，常见于 Nginx / Caddy / 宝塔 / Cloudflare 反向代理未转发 Upgrade 和 Connection 头。请在反代配置中为 /relay 开启 WebSocket 升级（proxy_set_header Upgrade $http_upgrade; proxy_set_header Connection \"upgrade\";），或直连 rc-relay 端口。",
                    "The relay /ping endpoint responded, but WebSocket upgrade on /relay failed — typical when Nginx/Caddy/Cloudflare does not forward Upgrade/Connection headers. Enable WebSocket proxying for /relay or connect directly to rc-relay.",
                )
                .into(),
                actions: vec![FixAction::JumpRelays],
            });
            continue;
        }
        match (p.https_ms, qad_ms) {
            (Some(h), Some(q)) if !p.is_lan_relay && q >= 200 && q >= h.saturating_mul(3) => {
                items.push(CheckItem {
                    id: "relay-own",
                    level: Level::Warn,
                    title: if is_en() {
                        format!("Private relay UDP much slower than TCP (QoS / proxy detour): {}", p.display_host)
                    } else {
                        format!("自建中转 UDP 延迟异常偏高（疑似 QoS 限速或代理绕路）：{}", p.display_host)
                    },
                    detail: if is_en() {
                        format!("TCP(HTTPS) {h} ms · UDP(7842) {q} ms (UDP is {}x slower)", q / h.max(1))
                    } else {
                        format!("TCP(HTTPS) {h} ms · UDP(7842) {q} ms（UDP 显著慢于 TCP）")
                    },
                    guidance: tr(
                        "TCP 延迟正常但 UDP 延迟高出数倍，常见于运营商 UDP QoS 限速、旁路由透明代理仅转发了 UDP，或代理软件未放行 UDP 直连。如画面卡顿可检查旁路由/代理的 UDP 分流设置。",
                        "TCP is fast while UDP is several times slower — typical of ISP UDP QoS throttling or a side-router/proxy detouring UDP only. Check UDP bypass rules if video stutters.",
                    )
                    .into(),
                    actions: Vec::new(),
                });
            }
            (Some(h), Some(q)) => {
                items.push(CheckItem {
                    id: "relay-own",
                    level: Level::Ok,
                    title: if is_en() {
                        format!("Private relay reachable: {}", p.display_host)
                    } else {
                        format!("自建中转正常：{}", p.display_host)
                    },
                    detail: format!("TCP(HTTPS) {h} ms · UDP(7842) {q} ms"),
                    guidance: String::new(),
                    actions: Vec::new(),
                });
            }
            (Some(h), None) if p.is_lan_relay => {
                items.push(CheckItem {
                    id: "relay-own",
                    level: Level::Ok,
                    title: if is_en() {
                        format!("Private relay reachable (LAN): {}", p.display_host)
                    } else {
                        format!("自建中转正常（局域网）：{}", p.display_host)
                    },
                    detail: format!("TCP(HTTPS) {h} ms"),
                    guidance: String::new(),
                    actions: Vec::new(),
                });
            }
            (Some(h), None) if p.v6_only_skipped_udp => {
                items.push(CheckItem {
                    id: "relay-own",
                    level: Level::Ok,
                    title: if is_en() {
                        format!("Private relay reachable (IPv6 TCP): {}", p.display_host)
                    } else {
                        format!("自建中转 TCP 可通（纯 IPv6）：{}", p.display_host)
                    },
                    detail: if is_en() {
                        format!("HTTPS {h} ms · IPv6 UDP skipped due to side-router IPv6 detour")
                    } else {
                        format!("HTTPS {h} ms · 因本机 IPv6 经旁路由绕行，未测 IPv6 UDP")
                    },
                    guidance: String::new(),
                    actions: Vec::new(),
                });
            }
            (Some(h), None) => {
                items.push(CheckItem {
                    id: "relay-own",
                    level: Level::Warn,
                    title: if is_en() {
                        format!("Private relay TCP OK, but 7842/UDP failed: {}", p.display_host)
                    } else {
                        format!("自建中转 TCP 可通，但 7842/UDP 不通：{}", p.display_host)
                    },
                    detail: if is_en() {
                        format!("HTTPS {h} ms, UDP(7842) timed out")
                    } else {
                        format!("HTTPS 延迟 {h} ms，UDP 7842 无响应")
                    },
                    guidance: tr(
                        "当前仅支持通过 TCP 中转，且无法借助该节点协助 UDP 穿透。请在云服务器安全组和系统防火墙放行 7842/UDP（若服务端主动设置了 enable_quic_addr_discovery = false 则属正常，可忽略）。",
                        "TCP relay works, but UDP hole-punching assist via this relay does not. Open 7842/UDP in your server firewall & cloud security group (ignore if enable_quic_addr_discovery = false on purpose).",
                    )
                    .into(),
                    actions: Vec::new(),
                });
            }
            (None, _) => {
                let err = p
                    .https_err
                    .clone()
                    .unwrap_or_else(|| tr("连接超时或不可达", "Timed out or unreachable").into());
                let guidance = if p.v6_only_no_local_v6 {
                    tr(
                        "当前网络只有 IPv4，无法访问纯 IPv6 自建中转（如家宽 IPv6 中转）。如需在纯 IPv4 环境下使用，请为中转配置公网 IPv4（如云服务器），或切换到带 IPv6 的网络（如手机热点）。",
                        "This network is IPv4-only and cannot reach an IPv6-only private relay. Add a public IPv4 relay (e.g. a VPS) or switch to an IPv6-capable network.",
                    )
                } else {
                    tr(
                        "请核对服务器防火墙 7843/TCP 与 7842/UDP、容器运行状态，或重新复制最新中转码粘贴到「设置 → 自建中转」。",
                        "Verify ports 7843/TCP & 7842/UDP, container status, or re-paste a fresh relay code in Settings → Private Relays.",
                    )
                };
                items.push(CheckItem {
                    id: "relay-own",
                    level: Level::Err,
                    title: if is_en() {
                        format!("Private relay unreachable: {}", p.display_host)
                    } else {
                        format!("自建中转连接失败：{}", p.display_host)
                    },
                    detail: err,
                    guidance: guidance.into(),
                    actions: vec![FixAction::JumpRelays],
                });
            }
        }
    }

    if input.public_relays {
        if let Some((host, ms)) = &pub_https_best {
            let udp_note = match pub_qad_best {
                Some(q) => format!(" · UDP {q} ms"),
                None => String::new(),
            };
            let slow_note = if *ms >= 500 {
                tr("，延迟较高，跨境链路可能丢包", ", high latency — cross-border UDP may drop")
            } else {
                ""
            };
            items.push(CheckItem {
                id: "relay-pub",
                level: Level::Ok,
                title: tr("公网辅助节点已连通", "Public assist relay reachable").into(),
                detail: if is_en() {
                    format!("Fastest: {host} ({ms} ms{udp_note}{slow_note})")
                } else {
                    format!("最快节点：{host}（{ms} ms{udp_note}{slow_note}）")
                },
                guidance: String::new(),
                actions: Vec::new(),
            });
        } else if pub_qad_best.is_some() {
            items.push(CheckItem {
                id: "relay-pub",
                level: Level::Ok,
                title: tr("公网辅助节点 UDP 可达", "Public assist relay reachable over UDP").into(),
                detail: format!("UDP {} ms", pub_qad_best.unwrap_or(0)),
                guidance: String::new(),
                actions: Vec::new(),
            });
        } else {
            items.push(CheckItem {
                id: "relay-pub",
                level: if has_working_own_relay { Level::Info } else { Level::Err },
                title: tr("公共辅助节点均不可达", "Public assist relays unreachable").into(),
                detail: tr(
                    "4 个海外公共辅助节点（n0）全部超时或连接失败",
                    "All 4 public n0 assist relays timed out or failed",
                )
                .into(),
                guidance: if has_working_own_relay {
                    tr(
                        "当前已有可用的自建中转，不影响正常连接；可在设置中关闭「公网辅助连接」。",
                        "Your private relay works fine — you can safely turn off Public Relay Assist.",
                    )
                    .into()
                } else {
                    tr(
                        "当前网络访问海外辅助节点受阻，建议部署国内或近地自建中转（不依赖公共节点）。",
                        "Outbound access to public relays is blocked or unstable. Deploying a private relay is recommended.",
                    )
                    .into()
                },
                actions: if has_working_own_relay {
                    Vec::new()
                } else {
                    vec![FixAction::JumpRelays]
                },
            });
        }
    }

    // 7. LAN discovery & Windows network profile
    if !input.lan_visible {
        items.push(CheckItem {
            id: "lan",
            level: Level::Info,
            title: tr("局域网发现已关闭", "LAN Discovery is turned off").into(),
            detail: tr("和同一局域网的陌生设备不会自动互相发现；已保存设备和连接码仍可用", "New devices on the same LAN will not discover each other automatically. Saved devices and connection codes still work.").into(),
            guidance: tr(
                "如需自动发现同一局域网的设备，请开启局域网发现。",
                "Enable it if you want automatic same-LAN discovery without codes.",
            )
            .into(),
            actions: vec![FixAction::EnableLanDiscovery],
        });
    } else if local.net_profile == NetProfileState::Public {
        items.push(CheckItem {
            id: "lan",
            level: Level::Warn,
            title: tr(
                "Windows 当前网络类型为「公用网络」",
                "Windows network profile is set to Public",
            )
            .into(),
            detail: tr(
                "公用网络模式下 Windows 会限制局域网发现和部分入站连接",
                "Public profile restricts LAN discovery and some inbound connections",
            )
            .into(),
            guidance: tr(
                "若当前处于家庭或可信办公网络，建议切换为「专用网络」；若连接的是咖啡厅、酒店等公共 Wi-Fi，请保持「公用网络」切勿切换。",
                "Switch to Private on trusted home/office networks; keep Public on cafe/hotel Wi-Fi.",
            )
            .into(),
            actions: vec![FixAction::SetPrivateNetwork, FixAction::OpenNetworkSettings],
        });
    } else if local.net_profile == NetProfileState::PrivateOrDomain {
        items.push(CheckItem {
            id: "lan",
            level: Level::Ok,
            title: tr("局域网环境正常", "LAN environment OK").into(),
            detail: tr(
                "局域网发现已开启，网络配置文件为专用/域网络",
                "LAN discovery enabled; network profile is Private/Domain",
            )
            .into(),
            guidance: String::new(),
            actions: Vec::new(),
        });
    } else {
        items.push(CheckItem {
            id: "lan",
            level: Level::Info,
            title: tr("局域网发现已开启", "LAN discovery enabled").into(),
            detail: String::new(),
            guidance: String::new(),
            actions: Vec::new(),
        });
    }

    // Do not offer Windows Control Panel shortcuts in the macOS lobby.
    #[cfg(unix)]
    for item in &mut items {
        item.actions.retain(|a| !matches!(a, FixAction::OpenNetworkAdapters | FixAction::OpenNetworkSettings));
    }

    // Sort: Err → Warn → Ok → Info (problems always on top!).
    items.sort_by_key(|it| it.level);

    let err_count = items.iter().filter(|i| i.level == Level::Err).count();
    let warn_count = items.iter().filter(|i| i.level == Level::Warn).count();
    let is_direct_fix = |a: &FixAction| {
        cfg!(win_mac_desktop)
            && matches!(
                a,
                FixAction::EnablePublicRelays
                    | FixAction::EnableLanDiscovery
                    | FixAction::EnableIpv6 { .. }
                    | FixAction::AllowFirewall
                    | FixAction::SetPrivateNetwork
            )
        };
    let fixable_err_count = items
        .iter()
        .filter(|i| i.level == Level::Err && i.actions.iter().any(is_direct_fix))
        .count();
    let fixable_warn_count = items
        .iter()
        .filter(|i| i.level == Level::Warn && i.actions.iter().any(is_direct_fix))
        .count();

    let (level, headline) = if err_count > 0 {
        let h = if fixable_err_count > 0 {
            if is_en() {
                format!("Found {err_count} blocking issue(s) ({fixable_err_count} can be fixed in 1 click)")
            } else {
                format!("发现 {err_count} 项阻断性问题（其中 {fixable_err_count} 项可一键修复）")
            }
        } else if is_en() {
            format!("Found {err_count} blocking issue(s) — cross-network connection may fail")
        } else {
            format!("发现 {err_count} 项阻断性问题，跨网连接可能失败")
        };
        (Level::Err, h)
    } else if warn_count > 0 {
        let h = if fixable_warn_count > 0 {
            if is_en() {
                format!("Usable, with {warn_count} limit/warning(s) ({fixable_warn_count} can be fixed in 1 click)")
            } else {
                format!("发现 {warn_count} 项限制或可优化项（其中 {fixable_warn_count} 项可一键修复）")
            }
        } else if mapping_varies_v4 == Some(true) && !ipv6_direct_ready && !has_working_own_relay {
            tr(
                "P2P 穿透条件受限（对称 NAT 且无原生 IPv6），建议配置自建中转",
                "P2P limited (Symmetric NAT without native IPv6) — private relay recommended",
            )
            .into()
        } else if is_en() {
            format!("Mostly good, with {warn_count} item(s) to note")
        } else {
            format!("网络基本可用，有 {warn_count} 项限制或优化建议")
        };
        (Level::Warn, h)
    } else {
        (
            Level::Ok,
            tr(
                "网络状态良好，支持 P2P 直连",
                "Network looks great — ready for direct P2P",
            )
            .into(),
        )
    };

    let mut summary_parts = Vec::new();
    if has_public_v4 {
        summary_parts.push(tr("公网 IPv4", "Public IPv4").to_string());
    } else if mapping_varies_v4 == Some(false) {
        summary_parts.push(tr("圆锥 NAT", "Cone NAT").to_string());
    } else if mapping_varies_v4 == Some(true) {
        summary_parts.push(tr("对称 NAT", "Symmetric NAT").to_string());
    } else if udp_v4 {
        summary_parts.push(tr("IPv4 UDP 通", "IPv4 UDP OK").to_string());
    }
    if udp_v6 {
        if mapping_varies_v6 == Some(true) {
            summary_parts.push(tr("对称 NAT66", "Symmetric NAT66").to_string());
        } else {
            summary_parts.push(tr("IPv6 可直连", "IPv6 Direct").to_string());
        }
    }
    if let Some(best_own_ms) = own_probes.iter().filter_map(|p| p.https_ms).min() {
        summary_parts.push(format!("{} {best_own_ms} ms", tr("自建中转", "Relay")));
    } else if let Some((_, ms)) = pub_https_best {
        summary_parts.push(format!("{} {ms} ms", tr("公网辅助", "Public assist")));
    }
    let summary = summary_parts.join(" · ");

    let mut raw_lines = Vec::new();
    raw_lines.push(format!(
        "app=Remote Control v{} ({OS_NAME}; iroh QUIC P2P + optional rc-relay TCP/7843 WebSocket & UDP/7842 QAD)",
        crate::release::APP_VERSION
    ));
    raw_lines.push(format!(
        "config=public_relays:{} lan_visible:{} own_relays:{}",
        input.public_relays,
        input.lan_visible,
        own_probes.len()
    ));
    let egress_adapter_name = local
        .egress_adapter
        .as_ref()
        .map(|a| a.friendly_name.as_str())
        .unwrap_or("none");
    let phys_mtu = local
        .egress_adapter
        .as_ref()
        .or(local.primary_physical.as_ref())
        .and_then(|a| a.mtu);
    let phys_gw = local.primary_physical.as_ref().and_then(|a| a.gateway_v4);
    raw_lines.push(format!(
        "egress=v4:{:?} adapter:{} gw:{:?} mtu:{:?} cgnat:{} side_router:{} local_v6_count:{}",
        local.egress_v4,
        egress_adapter_name,
        phys_gw,
        phys_mtu,
        cgnat_detected,
        side_router_present,
        local.all_global_v6.len()
    ));
    raw_lines.push(format!(
        "proxy=sys_proxy:{:?} sys_brand:{:?} tun:{:?} split_tun:{:?} fake_ip:{:?} dns_sinkhole:{:?} vlans:[{}]",
        local.system_proxy,
        local.system_proxy.as_deref().and_then(identify_system_proxy_brand),
        local.tun_adapter_name,
        local.split_tun_adapter_name,
        fake_ip.as_ref().map(|(h, ip)| format!("{h}->{ip}")),
        dns_sinkhole.as_ref().map(|(h, ip)| format!("{h}->{ip}")),
        local.virtual_lans.join(",")
    ));
    if let Some(rep) = net_report {
        raw_lines.push(format!(
            "nat_and_udp=udp_v4:{} udp_v6:{} sym_v4:{:?} sym_v6:{:?} global_v4:{:?} global_v6:{:?} captive:{:?}",
            rep.udp_v4,
            rep.udp_v6,
            rep.mapping_varies_by_dest_ipv4,
            rep.mapping_varies_by_dest_ipv6,
            rep.global_v4,
            rep.global_v6,
            rep.captive_portal
        ));
    }
    #[cfg(windows)]
    raw_lines.push(format!(
        "security=firewall:{:?} profile:{:?} ipv6_reg_disabled:{} ipv6_detour:{:?} ipv6_detour_tun:{:?}",
        local.firewall,
        local.net_profile,
        local.ipv6_reg_disabled,
        local.ipv6_detour,
        local.ipv6_detour_tun
    ));
    #[cfg(unix)]
    raw_lines.push(format!(
        "security=firewall:{:?} ipv6_detour:{:?} ipv6_detour_tun:{:?}",
        local.firewall, local.ipv6_detour, local.ipv6_detour_tun
    ));
    for (i, p) in own_probes.iter().enumerate() {
        let ws = match &p.ws_upgrade_err {
            None if p.https_ms.is_some() => "ok".to_string(),
            None => "skipped".to_string(),
            Some(e) => format!("err({e})"),
        };
        raw_lines.push(format!(
            "relay[{i}]={} https_ms={:?} qad_v4_ms={:?} qad_v6_ms={:?} ws_upgrade={} observed_v4={:?} lan={}",
            p.display_host,
            p.https_ms,
            p.qad_v4_ms,
            p.qad_v6_ms,
            ws,
            p.observed_v4,
            p.is_lan_relay
        ));
    }
    if input.public_relays {
        raw_lines.push(format!(
            "public_relay=best_https:{:?} best_qad_ms:{:?}",
            pub_https_best, pub_qad_best
        ));
    }

    DoctorReport {
        level,
        headline,
        summary,
        items,
        raw_lines,
        elapsed_ms,
    }
}

fn clean_relay_label(url: &RelayUrl) -> String {
    let host = url.host_str().unwrap_or(url.as_str()).trim_end_matches('.');
    match url.port() {
        Some(p) if p != 443 => format!("{host}:{p}"),
        _ => host.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fake_ip_detection() {
        assert!(is_fake_ip(Ipv4Addr::new(198, 18, 0, 1)));
        assert!(is_fake_ip(Ipv4Addr::new(198, 19, 255, 254)));
        assert!(!is_fake_ip(Ipv4Addr::new(198, 20, 0, 1)));
        assert!(!is_fake_ip(Ipv4Addr::new(192, 168, 1, 1)));
    }

    #[test]
    fn tun_vs_vlan_classification() {
        assert!(is_tun_adapter("meta wintun userspace tunnel", InterfaceType::ProprietaryVirtual));
        assert!(is_tun_adapter("clash-verge tun", InterfaceType::Unknown));
        assert!(is_tun_adapter("sangfor ssl vpn csclient vnic", InterfaceType::Ethernet));
        assert!(is_tun_adapter("cisco anyconnect secure mobility client", InterfaceType::Ethernet));
        assert!(is_tun_adapter("palo alto globalprotect virtual ethernet", InterfaceType::Ethernet));
        assert!(!is_tun_adapter("intel(r) ethernet connection", InterfaceType::Ethernet));
        assert!(is_vm_adapter("virtualbox host-only ethernet adapter"));
        assert!(is_vm_adapter("vboxnet0"));
        assert!(is_vm_adapter("npcap loopback adapter"));
        assert!(is_virtual_lan_adapter("tailscale tunnel"));
        assert!(is_virtual_lan_adapter("easytier-tun"));
        assert!(!is_virtual_lan_adapter("wintun userspace tunnel"));
    }

    #[cfg(windows)]
    #[test]
    fn normalize_exe_path_expands_env_vars() {
        let sysroot = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let expected = format!(r"{}\system32\remote-control.exe", sysroot.to_ascii_lowercase());
        assert_eq!(normalize_exe_path(r"%SystemRoot%\System32\remote-control.exe"), expected);
        assert_eq!(normalize_exe_path(r"\\?\D:\Apps\Remote-Control.exe"), r"d:\apps\remote-control.exe");
    }

    #[test]
    fn plain_text_omits_query_secrets() {
        let u: RelayUrl = "https://relay.example.com:7843/?rc-cert=secretpin123".parse().unwrap();
        assert_eq!(clean_relay_label(&u), "relay.example.com:7843");
    }

    #[test]
    fn report_uses_native_platform_and_only_observed_network_settings() {
        let input = DoctorInput { public_relays: true, lan_visible: true, own_relays: vec![] };
        let local = LocalEnv {
            firewall: if cfg!(target_os = "linux") { FirewallState::Unknown } else { FirewallState::Disabled },
            system_proxy: Some("127.0.0.1:7890".into()),
            all_global_v6: vec!["2001:db8::1".parse().unwrap()],
            ..LocalEnv::default()
        };
        let rep = build_report(&input, &local, None, None, 0, &[], None, None, 0);
        let text = rep.to_plain_text();
        let expected = match std::env::consts::OS {
            "windows" => "Windows",
            "macos" => "macOS",
            "linux" => "Linux",
            other => panic!("unexpected OS: {other}"),
        };
        assert!(text.contains(&format!("({expected};")));
        let firewall = rep.items.iter().find(|i| i.id == "firewall").unwrap();
        assert!(firewall.title.contains(expected));
        assert!(!text.contains("Private/Domain") && !text.contains("专用/域网络"));
        if cfg!(unix) {
            assert_eq!(firewall.level, Level::Info);
            for wrong in ["Windows", "火绒", "360", "电脑管家", "ipv6_reg_disabled", "Adapter Properties"] {
                assert!(!text.contains(wrong), "{wrong}: {text}");
            }
        }
    }

    #[test]
    fn single_private_relay_without_public_explains_skipped_nat() {
        let local = LocalEnv {
            egress_v4: Some(Ipv4Addr::new(192, 168, 1, 10)),
            egress_adapter: None,
            primary_physical: Some(AdapterSummary {
                friendly_name: "Ethernet".into(),
                description: "Intel".into(),
                ipv4s: vec![Ipv4Addr::new(192, 168, 1, 10)],
                has_link_local_v6: true,
                global_v6s: vec![],
                gateway_v4: Some(Ipv4Addr::new(192, 168, 1, 1)),
                mtu: Some(1500),
                is_tun: false,
                is_vlan: false,
            }),
            all_local_v4: vec![Ipv4Addr::new(192, 168, 1, 10)],
            all_global_v6: vec![],
            virtual_lans: vec![],
            tun_adapter_name: None,
            split_tun_adapter_name: None,
            ipv6_reg_disabled: false,
            ipv6_detour: None,
            ipv6_detour_tun: None,
            system_proxy: None,
            firewall: FirewallState::Allowed,
            net_profile: NetProfileState::PrivateOrDomain,
            router_url: None,
        };
        let mut nr = NetReport::default();
        nr.udp_v4 = true;
        nr.global_v4 = Some("203.0.113.5:51234".parse().unwrap());
        let input = DoctorInput {
            public_relays: false,
            lan_visible: true,
            own_relays: vec![vec!["https://relay.example.com:7843/".parse().unwrap()]],
        };
        let own = vec![OwnRelayProbe {
            display_host: "relay.example.com:7843".into(),
            https_ms: Some(25),
            qad_v4_ms: Some(26),
            qad_v6_ms: None,
            https_err: None,
            ws_upgrade_err: None,
            observed_v4: None,
            is_lan_relay: false,
            v6_only_skipped_udp: false,
            v6_only_no_local_v6: false,
        }];
        let rep = build_report(&input, &local, None, Some(&nr), 1, &own, None, None, 100);
        let nat = rep.items.iter().find(|i| i.id == "nat").expect("nat item");
        assert_eq!(nat.level, Level::Info);
        assert!(nat.guidance.contains("2"));

        // LAN relay with TCP only (QAD disabled on purpose) should report Ok, not Warn.
        let lan_own = vec![OwnRelayProbe {
            display_host: "home-relay.example.com:7843".into(),
            https_ms: Some(12),
            qad_v4_ms: None,
            qad_v6_ms: None,
            https_err: None,
            ws_upgrade_err: None,
            observed_v4: None,
            is_lan_relay: true,
            v6_only_skipped_udp: false,
            v6_only_no_local_v6: false,
        }];
        let rep2 = build_report(&input, &local, None, Some(&nr), 1, &lan_own, None, None, 80);
        let ritem = rep2.items.iter().find(|i| i.id == "relay-own").expect("relay item");
        assert_eq!(ritem.level, Level::Ok);
    }

    #[test]
    fn disabled_ipv6_and_tun_and_blocked_firewall_produce_actionable_fixes() {
        let local = LocalEnv {
            egress_v4: Some(Ipv4Addr::new(198, 18, 0, 1)),
            egress_adapter: None,
            primary_physical: Some(AdapterSummary {
                friendly_name: "Ethernet".into(),
                description: "Intel".into(),
                ipv4s: vec![Ipv4Addr::new(192, 168, 1, 10)],
                has_link_local_v6: false,
                global_v6s: vec![],
                gateway_v4: Some(Ipv4Addr::new(192, 168, 1, 1)),
                mtu: Some(1500),
                is_tun: false,
                is_vlan: false,
            }),
            all_local_v4: vec![Ipv4Addr::new(192, 168, 1, 10)],
            all_global_v6: vec![],
            virtual_lans: vec![],
            tun_adapter_name: Some("Meta (Wintun Userspace Tunnel)".into()),
            split_tun_adapter_name: None,
            ipv6_reg_disabled: false,
            ipv6_detour: None,
            ipv6_detour_tun: None,
            system_proxy: None,
            firewall: FirewallState::Blocked,
            net_profile: NetProfileState::Public,
            router_url: None,
        };
        let input = DoctorInput {
            public_relays: true,
            lan_visible: true,
            own_relays: vec![],
        };
        let mut nr = NetReport::default();
        nr.udp_v4 = true;
        nr.mapping_varies_by_dest_ipv4 = Some(true);
        nr.global_v4 = Some("203.0.113.5:51234".parse().unwrap());
        let rep = build_report(
            &input,
            &local,
            Some(DnsAnomaly::FakeIp {
                host: "aps1-1.relay.n0.iroh.link".into(),
                ip: Ipv4Addr::new(198, 18, 0, 12),
            }),
            Some(&nr),
            4,
            &[],
            Some(("aps1-1.relay.n0.iroh.link".into(), 65)),
            Some(70),
            200,
        );
        assert_eq!(rep.level, Level::Err);
        let proxy = rep.items.iter().find(|i| i.id == "proxy").unwrap();
        assert_eq!(proxy.level, Level::Warn);
        assert!(proxy.guidance.contains("fake-ip-filter"));
        assert!(proxy.actions.iter().any(|a| matches!(a, FixAction::CopyText { text, .. } if text == CLASH_DIRECT_RULE)));

        let ipv6 = rep.items.iter().find(|i| i.id == "ipv6").unwrap();
        if cfg!(windows) {
            assert_eq!(ipv6.level, Level::Warn);
            assert!(ipv6.actions.iter().any(|a| matches!(a, FixAction::EnableIpv6 { adapter_name: Some(n), fix_registry: false } if n == "Ethernet")));
        } else {
            assert_eq!(ipv6.level, Level::Info);
            assert!(ipv6.actions.is_empty());
        }

        let fw = rep.items.iter().find(|i| i.id == "firewall").unwrap();
        assert_eq!(fw.level, Level::Err);
        assert!(fw.actions.contains(&FixAction::AllowFirewall));

        let lan = rep.items.iter().find(|i| i.id == "lan").unwrap();
        assert_eq!(lan.level, Level::Warn);
        assert!(lan.actions.contains(&FixAction::SetPrivateNetwork));
    }

    #[test]
    fn probe_own_relay_https_reports_real_error_never_builder_error() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let url: RelayUrl = format!("https://127.0.0.1:{port}/?rc-cert=11111111111111111111111111111111").parse().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let err = rt.block_on(probe_own_relay_https(&[url])).expect_err("closed port must fail");
        assert!(!err.contains("builder error"), "unexpected builder error: {err}");
        assert!(
            err.contains("端口拒绝连接") || err.contains("Connection refused"),
            "closed port should classify via source chain, got: {err}"
        );
    }

    #[test]
    fn ipv4_udp_blocked_with_working_ipv6_is_warn_not_err() {
        let v6: Ipv6Addr = "240e:608:702:8000::1".parse().unwrap();
        let local = LocalEnv {
            egress_v4: Some(Ipv4Addr::new(192, 168, 1, 10)),
            egress_adapter: None,
            primary_physical: Some(AdapterSummary {
                friendly_name: "WLAN".into(),
                description: "Wi-Fi".into(),
                ipv4s: vec![Ipv4Addr::new(192, 168, 1, 10)],
                has_link_local_v6: true,
                global_v6s: vec![v6],
                gateway_v4: Some(Ipv4Addr::new(192, 168, 1, 1)),
                mtu: Some(1500),
                is_tun: false,
                is_vlan: false,
            }),
            all_local_v4: vec![Ipv4Addr::new(192, 168, 1, 10)],
            all_global_v6: vec![v6],
            virtual_lans: vec![],
            tun_adapter_name: None,
            split_tun_adapter_name: None,
            ipv6_reg_disabled: false,
            ipv6_detour: None,
            ipv6_detour_tun: None,
            system_proxy: None,
            firewall: FirewallState::Allowed,
            net_profile: NetProfileState::PrivateOrDomain,
            router_url: None,
        };
        let input = DoctorInput {
            public_relays: true,
            lan_visible: true,
            own_relays: vec![],
        };
        let mut nr = NetReport::default();
        nr.udp_v4 = false;
        nr.udp_v6 = true;
        nr.global_v6 = Some(std::net::SocketAddrV6::new(v6, 49223, 0, 0));

        let rep = build_report(
            &input,
            &local,
            None,
            Some(&nr),
            3,
            &[],
            Some(("aps1-1.relay.n0.iroh.link".into(), 1139)),
            None,
            1200,
        );
        assert_eq!(rep.level, Level::Warn);
        let nat = rep.items.iter().find(|i| i.id == "nat").unwrap();
        assert_eq!(nat.level, Level::Warn);
        assert!(nat.actions.contains(&FixAction::JumpRelays));
        let ipv6 = rep.items.iter().find(|i| i.id == "ipv6").unwrap();
        assert_eq!(ipv6.level, Level::Ok);
    }

    #[test]
    fn symmetric_nat66_tun_ipv6_detour_and_v6_only_relay_diagnosed_accurately() {
        let local_v6: Ipv6Addr = "240e:608:702:8000::1".parse().unwrap();
        let nat66_v6: Ipv6Addr = "240e:608:702:9999::2".parse().unwrap();
        let base_local = LocalEnv {
            egress_v4: Some(Ipv4Addr::new(192, 168, 1, 10)),
            egress_adapter: None,
            primary_physical: Some(AdapterSummary {
                friendly_name: "WLAN".into(),
                description: "Wi-Fi".into(),
                ipv4s: vec![Ipv4Addr::new(192, 168, 1, 10)],
                has_link_local_v6: true,
                global_v6s: vec![local_v6],
                gateway_v4: Some(Ipv4Addr::new(192, 168, 1, 1)),
                mtu: Some(1500),
                is_tun: false,
                is_vlan: false,
            }),
            all_local_v4: vec![Ipv4Addr::new(192, 168, 1, 10)],
            all_global_v6: vec![local_v6],
            virtual_lans: vec![],
            tun_adapter_name: None,
            split_tun_adapter_name: None,
            ipv6_reg_disabled: false,
            ipv6_detour: None,
            ipv6_detour_tun: None,
            system_proxy: None,
            firewall: FirewallState::Allowed,
            net_profile: NetProfileState::PrivateOrDomain,
            router_url: None,
        };
        let input = DoctorInput {
            public_relays: true,
            lan_visible: true,
            own_relays: vec![],
        };

        // 1) Symmetric NAT66 should produce Warn on ipv6 item and mention NAT66.
        let mut nr_nat66 = NetReport::default();
        nr_nat66.udp_v4 = true;
        nr_nat66.mapping_varies_by_dest_ipv4 = Some(false);
        nr_nat66.udp_v6 = true;
        nr_nat66.mapping_varies_by_dest_ipv6 = Some(true);
        nr_nat66.global_v6 = Some(std::net::SocketAddrV6::new(nat66_v6, 54321, 0, 0));
        let rep1 = build_report(&input, &base_local, None, Some(&nr_nat66), 4, &[], None, None, 200);
        let ipv6_1 = rep1.items.iter().find(|i| i.id == "ipv6").unwrap();
        assert_eq!(ipv6_1.level, Level::Warn);
        assert!(ipv6_1.title.contains("NAT66"));
        assert!(rep1.summary.contains("NAT66"));

        // 2) Local TUN IPv6 detour should blame TUN, not side router.
        let mut tun_local = base_local.clone();
        tun_local.ipv6_detour = Some("fdfe:dcba:9876::1".parse().unwrap());
        tun_local.ipv6_detour_tun = Some("singbox_tun".into());
        let rep2 = build_report(&input, &tun_local, None, Some(&nr_nat66), 4, &[], None, None, 200);
        let ipv6_2 = rep2.items.iter().find(|i| i.id == "ipv6").unwrap();
        assert_eq!(ipv6_2.level, Level::Warn);
        assert!(ipv6_2.title.contains("TUN"));
        assert!(ipv6_2.detail.contains("singbox_tun"));

        // 3) High-latency overseas public relay with all UDP timed out mentions cross-border loss,
        //    and an IPv6-only own relay on an IPv4-only PC explains the IPv6 mismatch.
        let mut v4_only_local = base_local.clone();
        v4_only_local.all_global_v6.clear();
        let mut nr_no_udp = NetReport::default();
        nr_no_udp.udp_v4 = false;
        nr_no_udp.udp_v6 = false;
        let own = vec![OwnRelayProbe {
            display_host: "home-v6.example.com:7843".into(),
            https_ms: None,
            qad_v4_ms: None,
            qad_v6_ms: None,
            https_err: Some("IPv6 only".into()),
            ws_upgrade_err: None,
            observed_v4: None,
            is_lan_relay: false,
            v6_only_skipped_udp: false,
            v6_only_no_local_v6: true,
        }];
        let rep3 = build_report(
            &input,
            &v4_only_local,
            None,
            Some(&nr_no_udp),
            4,
            &own,
            Some(("aps1-1.relay.n0.iroh.link".into(), 950)),
            None,
            3500,
        );
        let nat3 = rep3.items.iter().find(|i| i.id == "nat").unwrap();
        assert_eq!(nat3.level, Level::Err);
        assert!(nat3.detail.contains("950"));
        let r3 = rep3.items.iter().find(|i| i.id == "relay-own").unwrap();
        assert_eq!(r3.level, Level::Err);
        assert!(r3.guidance.contains("IPv6"));
    }

    #[test]
    fn ws_upgrade_probe_distinguishes_101_from_broken_reverse_proxy() {
        use std::io::{Read, Write};
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();

        // Case 1: reverse proxy returns 400 Bad Request on /relay instead of 101 Switching Protocols.
        let l_bad = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port_bad = l_bad.local_addr().unwrap().port();
        let h_bad = std::thread::spawn(move || {
            if let Ok((mut s, _)) = l_bad.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let _ = s.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        });
        let bad = format!("http://127.0.0.1:{port_bad}/?rc-cert=test").parse().unwrap();
        let err = rt
            .block_on(probes::probe_ws_upgrade(&[bad], rc_relay::tls::ca()))
            .map_err(probe_error)
            .expect_err("400 must fail ws upgrade probe");
        assert!(err.contains("400"), "expected 400 in error, got: {err}");
        let _ = h_bad.join();

        // Case 2: real relay / properly configured proxy returns 101 Switching Protocols.
        let l_ok = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port_ok = l_ok.local_addr().unwrap().port();
        let h_ok = std::thread::spawn(move || {
            if let Ok((mut s, _)) = l_ok.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let _ = s.write_all(
                    b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n",
                );
            }
        });
        let ok = format!("http://127.0.0.1:{port_ok}/").parse().unwrap();
        rt.block_on(probes::probe_ws_upgrade(&[ok], rc_relay::tls::ca()))
            .expect("101 must pass ws upgrade probe");
        let _ = h_ok.join();
    }

    #[test]
    fn clock_skew_parser_detects_drift_and_ignores_normal_time() {
        let base = parse_http_date_unix("Thu, 04 Dec 2026 10:00:00 GMT").expect("valid IMF-fixdate");
        assert_eq!(clock_skew_mins_from_date_header("Thu, 04 Dec 2026 10:00:00 GMT", base + 120), None);
        assert_eq!(clock_skew_mins_from_date_header("Thu, 04 Dec 2026 10:00:00 GMT", base + 900), Some(15));
        assert_eq!(clock_skew_mins_from_date_header("Thu, 04 Dec 2026 10:00:00 GMT", base - 660), Some(11));
        assert_eq!(parse_http_date_unix("not-a-date"), None);
    }

    #[test]
    fn split_tunnel_outbound_firewall_and_ws_upgrade_report_accurately() {
        let local = LocalEnv {
            egress_v4: Some(Ipv4Addr::new(192, 168, 1, 10)),
            egress_adapter: None,
            primary_physical: Some(AdapterSummary {
                friendly_name: "Ethernet".into(),
                description: "Intel".into(),
                ipv4s: vec![Ipv4Addr::new(192, 168, 1, 10)],
                has_link_local_v6: true,
                global_v6s: vec![],
                gateway_v4: Some(Ipv4Addr::new(192, 168, 1, 1)),
                mtu: Some(1500),
                is_tun: false,
                is_vlan: false,
            }),
            all_local_v4: vec![Ipv4Addr::new(192, 168, 1, 10)],
            all_global_v6: vec![],
            virtual_lans: vec!["EasyTier".into()],
            tun_adapter_name: None,
            split_tun_adapter_name: Some("Meta (Wintun)".into()),
            ipv6_reg_disabled: false,
            ipv6_detour: None,
            ipv6_detour_tun: None,
            system_proxy: None,
            firewall: FirewallState::OutboundBlocked,
            net_profile: NetProfileState::PrivateOrDomain,
            router_url: None,
        };
        let input = DoctorInput {
            public_relays: false,
            lan_visible: true,
            own_relays: vec![vec!["https://relay.example.com:7843/".parse().unwrap()]],
        };
        let mut nr = NetReport::default();
        nr.udp_v4 = true;
        nr.mapping_varies_by_dest_ipv4 = Some(false);
        let own = vec![OwnRelayProbe {
            display_host: "relay.example.com:7843".into(),
            https_ms: Some(18),
            qad_v4_ms: Some(19),
            qad_v6_ms: None,
            https_err: None,
            ws_upgrade_err: Some("/relay 返回 HTTP 400（期望 101 WebSocket 升级）".into()),
            observed_v4: None,
            is_lan_relay: false,
            v6_only_skipped_udp: false,
            v6_only_no_local_v6: false,
        }];
        let rep = build_report(&input, &local, None, Some(&nr), 1, &own, None, None, 120);

        let proxy = rep.items.iter().find(|i| i.id == "proxy").unwrap();
        assert_eq!(proxy.level, Level::Ok, "split-tunnel TUN should not false-alarm");
        assert!(proxy.detail.contains("EasyTier"));

        let fw = rep.items.iter().find(|i| i.id == "firewall").unwrap();
        assert_eq!(fw.level, Level::Err);
        assert!(fw.actions.contains(&FixAction::AllowFirewall));

        let relay = rep.items.iter().find(|i| i.id == "relay-own").unwrap();
        assert_eq!(relay.level, Level::Err);
        assert!(relay.detail.contains("400"));
    }

    #[test]
    fn split_exit_cgnat_low_mtu_and_zero_rule_tun_guidance() {
        assert!(is_cgnat_v4(Ipv4Addr::new(100, 64, 0, 1)));
        assert!(is_cgnat_v4(Ipv4Addr::new(100, 127, 255, 254)));
        assert!(!is_cgnat_v4(Ipv4Addr::new(100, 128, 0, 1)));

        let low_mtu_adapter = AdapterSummary {
            friendly_name: "PPPoE".into(),
            description: "WAN Miniport".into(),
            ipv4s: vec![Ipv4Addr::new(100, 64, 12, 34)],
            has_link_local_v6: true,
            global_v6s: vec![],
            gateway_v4: Some(Ipv4Addr::new(100, 64, 0, 1)),
            mtu: Some(1200),
            is_tun: false,
            is_vlan: false,
        };
        let local = LocalEnv {
            egress_v4: Some(Ipv4Addr::new(100, 64, 12, 34)),
            egress_adapter: Some(low_mtu_adapter.clone()),
            primary_physical: Some(low_mtu_adapter),
            all_local_v4: vec![Ipv4Addr::new(100, 64, 12, 34)],
            all_global_v6: vec![],
            virtual_lans: vec![],
            tun_adapter_name: Some("Clash Meta (Wintun)".into()),
            split_tun_adapter_name: None,
            ipv6_reg_disabled: false,
            ipv6_detour: None,
            ipv6_detour_tun: None,
            system_proxy: None,
            firewall: FirewallState::Allowed,
            net_profile: NetProfileState::PrivateOrDomain,
            router_url: None,
        };
        let input = DoctorInput {
            public_relays: true,
            lan_visible: true,
            own_relays: vec![vec!["https://sg-relay.example.com:7843/".parse().unwrap()]],
        };
        let mut nr = NetReport::default();
        nr.udp_v4 = true;
        nr.mapping_varies_by_dest_ipv4 = Some(true);
        nr.global_v4 = Some("198.51.100.10:40001".parse().unwrap());
        let own = vec![OwnRelayProbe {
            display_host: "sg-relay.example.com:7843".into(),
            https_ms: Some(35),
            qad_v4_ms: Some(36),
            qad_v6_ms: None,
            https_err: None,
            ws_upgrade_err: None,
            observed_v4: Some(Ipv4Addr::new(203, 0, 113, 99)),
            is_lan_relay: false,
            v6_only_skipped_udp: false,
            v6_only_no_local_v6: false,
        }];
        let rep = build_report(&input, &local, None, Some(&nr), 4, &own, None, None, 150);

        let proxy = rep.items.iter().find(|i| i.id == "proxy").unwrap();
        assert!(
            proxy.guidance.contains("系统代理") || proxy.guidance.contains("System Proxy"),
            "TUN guidance should lead with zero-rule System Proxy switch"
        );

        let split = rep.items.iter().find(|i| i.id == "split-exit").expect("split-exit item");
        assert_eq!(split.level, Level::Warn);
        assert!(split.detail.contains("198.51.100.10") && split.detail.contains("203.0.113.99"));

        let mtu = rep.items.iter().find(|i| i.id == "mtu").expect("mtu item");
        assert_eq!(mtu.level, Level::Warn);
        assert!(mtu.title.contains("1200"));

        let nat = rep.items.iter().find(|i| i.id == "nat").unwrap();
        assert!(nat.detail.contains("CGNAT") || nat.guidance.contains("CGNAT"));
    }

    #[test]
    fn dns_sinkhole_dual_proxy_tun_and_udp_qos_asymmetry_detected() {
        assert_eq!(identify_system_proxy_brand("127.0.0.1:7897"), Some("Clash Verge / Mihomo"));
        assert_eq!(identify_system_proxy_brand("127.0.0.1:10808"), Some("v2rayN"));

        let local = LocalEnv {
            egress_v4: Some(Ipv4Addr::new(192, 168, 1, 10)),
            egress_adapter: None,
            primary_physical: Some(AdapterSummary {
                friendly_name: "Ethernet".into(),
                description: "Intel".into(),
                ipv4s: vec![Ipv4Addr::new(192, 168, 1, 10)],
                has_link_local_v6: true,
                global_v6s: vec![],
                gateway_v4: Some(Ipv4Addr::new(192, 168, 1, 1)),
                mtu: Some(1500),
                is_tun: false,
                is_vlan: false,
            }),
            all_local_v4: vec![Ipv4Addr::new(192, 168, 1, 10)],
            all_global_v6: vec![],
            virtual_lans: vec![],
            tun_adapter_name: Some("Meta (Wintun)".into()),
            split_tun_adapter_name: None,
            ipv6_reg_disabled: false,
            ipv6_detour: None,
            ipv6_detour_tun: None,
            system_proxy: Some("127.0.0.1:7897".into()),
            firewall: FirewallState::Allowed,
            net_profile: NetProfileState::PrivateOrDomain,
            router_url: None,
        };
        let input = DoctorInput {
            public_relays: false,
            lan_visible: true,
            own_relays: vec![vec!["https://sg.example.com:7843/".parse().unwrap()]],
        };
        let mut nr = NetReport::default();
        nr.udp_v4 = true;
        nr.mapping_varies_by_dest_ipv4 = Some(false);
        let own = vec![OwnRelayProbe {
            display_host: "sg.example.com:7843".into(),
            https_ms: Some(32),
            qad_v4_ms: Some(290),
            qad_v6_ms: None,
            https_err: None,
            ws_upgrade_err: None,
            observed_v4: None,
            is_lan_relay: false,
            v6_only_skipped_udp: false,
            v6_only_no_local_v6: false,
        }];
        let rep = build_report(
            &input,
            &local,
            Some(DnsAnomaly::Sinkhole {
                host: "sg.example.com".into(),
                ip: IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)),
            }),
            Some(&nr),
            1,
            &own,
            None,
            None,
            180,
        );
        let sink = rep.items.iter().find(|i| i.id == "dns-sinkhole").expect("sinkhole item");
        assert_eq!(sink.level, Level::Err);
        assert!(sink.detail.contains("0.0.0.0"));

        let proxy = rep.items.iter().find(|i| i.id == "proxy").unwrap();
        assert!(proxy.guidance.contains("Clash Verge / Mihomo"));

        let relay = rep.items.iter().find(|i| i.id == "relay-own").unwrap();
        assert_eq!(relay.level, Level::Warn);
        assert!(relay.detail.contains("290"));
    }
}
