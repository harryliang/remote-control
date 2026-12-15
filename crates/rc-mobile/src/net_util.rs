//! iroh endpoint configuration and path selection matching the Windows host.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use anyhow::{Result, anyhow};
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayConfig, RelayMap, RelayMode, RelayUrl, SecretKey,
    TransportAddr,
    endpoint::{
        Connection, presets,
    },
};
use rc_proto::proto::{ALPN, MEET_ALPN};

// The public relays, the transport settings and the path checks the Windows app uses too.
pub use rc_net::net::*;
pub use rc_net::select::same_relay;

/// The path selector shared with the Windows host (`rc_net::select`).
fn selector() -> Arc<rc_net::select::Prefer> {
    Arc::new(rc_net::select::Prefer::new(|u| public_index(u).is_some()))
}

pub fn build_relay_map(own: &[RelayUrl], extra: &[RelayUrl], keep_own: bool) -> RelayMap {
    rc_relay::tls::learn_all(own.iter().chain(extra));
    let mut configs: Vec<RelayConfig> = Vec::new();
    if !own.is_empty() {
        configs.extend(own.iter().cloned().map(|u| {
            let c = RelayConfig::from(u);
            if keep_own { c.keep_connected() } else { c }
        }));
    } else {
        configs.extend(public_relays().into_iter().map(RelayConfig::from));
    }
    for u in extra {
        if public_index(u).is_none() && !own.iter().any(|o| same_relay(o, u)) {
            configs.push(RelayConfig::from(u.clone()));
        }
    }
    if configs.is_empty() {
        RelayMap::empty()
    } else {
        RelayMap::from_iter(configs)
    }
}

pub fn build_session_relay_map(
    own: &[RelayUrl],
    extra: &[RelayUrl],
    relay_only: bool,
    token: &str,
) -> RelayMap {
    rc_relay::tls::learn_all(own.iter().chain(extra));
    let cfg = |u: &RelayUrl| RelayConfig::from(u.clone()).with_auth_token(token.to_string());
    let mut configs: Vec<RelayConfig> = Vec::new();
    if relay_only {
        for u in self_hosted_relays(own, extra) {
            configs.push(cfg(&u));
        }
    }
    if configs.is_empty() {
        if !own.is_empty() {
            configs.extend(own.iter().map(cfg));
        } else {
            configs.extend(public_relays().into_iter().map(RelayConfig::from));
        }
        for u in extra {
            if public_index(u).is_none() && !own.contains(u) {
                configs.push(cfg(u));
            }
        }
    }
    if configs.is_empty() {
        RelayMap::empty()
    } else {
        RelayMap::from_iter(configs)
    }
}

/// The address this phone's traffic toward `probe` leaves from (no packet is sent).
fn source_toward(probe: &str, bind: &str) -> Option<IpAddr> {
    let s = std::net::UdpSocket::bind(bind).ok()?;
    s.connect(probe).ok()?;
    Some(s.local_addr().ok()?.ip())
}

fn is_private_v4(ip: &Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_private() || ip.is_link_local() || (o[0] == 100 && (o[1] & 0xc0) == 64)
}

/// Whether `ip` is a local LAN address (RFC1918, IPv4 link-local, or IPv6 ULA / link-local).
pub fn is_lan_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_unicast_link_local() || v6.is_unique_local(),
    }
}

/// A live direct LAN address on `conn`, preferring the selected path (matching Windows `net::lan_addr`).
pub fn lan_addr(conn: &Connection) -> Option<SocketAddr> {
    let paths = conn.paths();
    let lan = |a: &TransportAddr| match a {
        TransportAddr::Ip(sa) if is_lan_ip(sa.ip()) => Some(*sa),
        _ => None,
    };
    paths
        .iter()
        .filter(|p| p.is_selected())
        .find_map(|p| lan(p.remote_addr()))
        .or_else(|| {
            paths
                .iter()
                .filter(|p| p.stats().cwnd > 0)
                .find_map(|p| lan(p.remote_addr()))
        })
}

/// Waits up to `limit` for `conn` to open a direct LAN path (matching Windows `net::wait_lan_addr`).
pub async fn wait_lan_addr(conn: &Connection, limit: Duration) -> Option<SocketAddr> {
    let until = tokio::time::Instant::now() + limit;
    loop {
        if let Some(a) = lan_addr(conn) {
            return Some(a);
        }
        if tokio::time::Instant::now() >= until || conn.close_reason().is_some() {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Whether a Linux/Android interface name can carry local LAN / hotspot / USB-tether traffic
/// (excludes cellular modems, VPN/TUN tunnels, loopback, and dummy interfaces).
pub fn is_lan_iface_name(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    if low.is_empty() || low == "lo" {
        return false;
    }
    const EXCLUDE_PREFIXES: &[&str] = &[
        "rmnet", "r_rmnet", "ccmni", "pdp", "wwan", "seth_lte", "clat", "v4-",
        "tun", "tap", "ppp", "wg", "tailscale", "dummy", "epdg", "ims",
    ];
    !EXCLUDE_PREFIXES.iter().any(|p| low.starts_with(p))
}

/// Subnet directed broadcast address for an IPv4 address + prefix length (`1..=31`).
pub fn v4_broadcast(ip: Ipv4Addr, prefix: u8) -> Option<Ipv4Addr> {
    if !(1..=31).contains(&prefix) {
        return None;
    }
    let mask = u32::MAX << (32 - prefix);
    Some(Ipv4Addr::from(u32::from(ip) | !mask))
}

/// Live local LAN / hotspot / USB-tethering IPv4 interfaces: `(local_ip, prefix_len, broadcast)`.
/// Enumerated directly via Bionic `getifaddrs()` on Android so tethered AP interfaces (`ap0`,
/// `swlan0`, `wlan1`, `rndis0`) and Wi-Fi beneath a VPN are always visible even though
/// `ConnectivityManager.activeNetwork` omits them and fires no callback when hotspot toggles.
#[cfg(target_os = "android")]
pub fn local_lan_v4_ifaces() -> Vec<(Ipv4Addr, u8, Ipv4Addr)> {
    use std::ffi::CStr;
    let mut out = Vec::new();
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `getifaddrs` writes a valid linked list pointer on success (return 0),
    // which we always release with `freeifaddrs` before returning.
    if unsafe { libc::getifaddrs(&mut head) } != 0 || head.is_null() {
        return out;
    }
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: `cur` walks the linked list allocated by `getifaddrs` until null.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        if ifa.ifa_name.is_null() || ifa.ifa_addr.is_null() || ifa.ifa_netmask.is_null() {
            continue;
        }
        let flags = ifa.ifa_flags as i32;
        if flags != 0
            && ((flags & libc::IFF_UP) == 0
                || (flags & libc::IFF_LOOPBACK) != 0
                || (flags & libc::IFF_POINTOPOINT) != 0)
        {
            continue;
        }
        // SAFETY: non-null `ifa_name` is a NUL-terminated C string from `getifaddrs`.
        let name = unsafe { CStr::from_ptr(ifa.ifa_name) }.to_string_lossy();
        if !is_lan_iface_name(&name) {
            continue;
        }
        // SAFETY: `ifa_addr` and `ifa_netmask` are checked non-null and verified `AF_INET`.
        let family = unsafe { (*ifa.ifa_addr).sa_family as i32 };
        let mask_family = unsafe { (*ifa.ifa_netmask).sa_family as i32 };
        if family != libc::AF_INET || mask_family != libc::AF_INET {
            continue;
        }
        let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
        let msin = unsafe { &*(ifa.ifa_netmask as *const libc::sockaddr_in) };
        let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
        let mask = u32::from_be(msin.sin_addr.s_addr);
        let prefix = mask.leading_ones() as u8;
        if !ip.is_private() || !(16..=30).contains(&prefix) {
            continue;
        }
        if let Some(bcast) = v4_broadcast(ip, prefix) {
            let item = (ip, prefix, bcast);
            if !out.contains(&item) {
                out.push(item);
            }
        }
    }
    // SAFETY: `head` came from a successful `getifaddrs` call.
    unsafe { libc::freeifaddrs(head) };
    out
}

#[cfg(not(target_os = "android"))]
pub fn local_lan_v4_ifaces() -> Vec<(Ipv4Addr, u8, Ipv4Addr)> {
    Vec::new()
}

/// The current network's IPv4 subnets (address, prefix length 16..=30) as
/// Android reports them, set on every network change.
static LOCAL_V4_SUBNETS: std::sync::Mutex<Vec<(Ipv4Addr, u8)>> = std::sync::Mutex::new(Vec::new());

pub fn set_local_v4_subnets(subnets: Vec<(Ipv4Addr, u8)>) {
    *LOCAL_V4_SUBNETS.lock().unwrap() = subnets;
}

/// Whether a private address can be on this phone's current network: inside
/// one of its IPv4 `subnets` (a /22 office or /16 campus network too), else in
/// the same IPv4 /24 or IPv6 ULA /48 as the phone's own source address. On
/// mobile data (carrier-grade NAT 10.x, public IPv6) a computer's home LAN
/// address never answers, and dialing it only burns radio time and battery.
fn same_net(
    a: &IpAddr,
    here_v4: Option<IpAddr>,
    here_v6: Option<IpAddr>,
    subnets: &[(Ipv4Addr, u8)],
) -> bool {
    match (a, here_v4, here_v6) {
        (IpAddr::V4(a), _, _) if !subnets.is_empty() => subnets.iter().any(|&(sub, prefix)| {
            let mask = u32::MAX << (32 - prefix);
            (u32::from(*a) & mask) == (u32::from(sub) & mask)
        }),
        (IpAddr::V4(a), Some(IpAddr::V4(h)), _) => {
            is_private_v4(&h) && a.octets()[..3] == h.octets()[..3]
        }
        (IpAddr::V6(a), _, Some(IpAddr::V6(h))) => {
            (h.segments()[0] & 0xfe00) == 0xfc00 && a.segments()[..3] == h.segments()[..3]
        }
        _ => false,
    }
}

/// Drops private and link-local candidates that can't be on the network this
/// phone is on right now. Public addresses are kept.
pub fn usable_here(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let private = |a: &SocketAddr| match a.ip() {
        IpAddr::V4(ip) => is_private_v4(&ip),
        IpAddr::V6(ip) => !is_public_v6(&ip),
    };
    if !addrs.iter().any(private) {
        return addrs;
    }
    let v4 = source_toward("1.1.1.1:53", "0.0.0.0:0");
    let v6 = source_toward("[2001:4860:4860::8888]:53", "[::]:0");
    let mut subnets = LOCAL_V4_SUBNETS.lock().unwrap().clone();
    for (ip, prefix, _) in local_lan_v4_ifaces() {
        if !subnets.contains(&(ip, prefix)) {
            subnets.push((ip, prefix));
        }
    }
    addrs
        .into_iter()
        .filter(|a| !private(a) || same_net(&a.ip(), v4, v6, &subnets))
        .collect()
}

/// IPv4 only for direct paths when IPv6 takes a detour.
fn without_v6(b: iroh::endpoint::Builder) -> iroh::endpoint::Builder {
    b.clear_ip_transports()
        .bind_addr("0.0.0.0:0")
        .expect("valid bind address")
}

/// Lobby endpoint. `detoured` from [`ipv6_detour`]: no IPv6 for direct paths.
/// Own relays stay connected (`keep_connected`), and peers' relays are never
/// placed in the lobby `RelayMap` (matching Windows `node::relays_of`).
pub async fn create_endpoint(
    secret: SecretKey,
    own_relays: &[RelayUrl],
    detoured: bool,
) -> Result<Endpoint> {
    let map = build_relay_map(own_relays, &[], true);
    let mut builder = Endpoint::builder(presets::Minimal)
        .secret_key(secret)
        .alpns(vec![ALPN.to_vec(), MEET_ALPN.to_vec()])
        .transport_config(meet_transport_config())
        .ca_tls_config(rc_relay::tls::ca())
        .path_selector(selector())
        .relay_mode(RelayMode::Custom(map));
    if detoured {
        builder = without_v6(builder);
    }
    builder
        .bind()
        .await
        .map_err(|e| anyhow!("endpoint bind: {e:#}"))
}

pub async fn create_session_endpoint(
    secret: SecretKey,
    own_relays: &[RelayUrl],
    extra_relays: &[RelayUrl],
    relay_only: bool,
    token: &str,
) -> Result<Endpoint> {
    let map = build_session_relay_map(own_relays, extra_relays, relay_only, token);
    let mut builder = Endpoint::builder(presets::Minimal)
        .secret_key(secret)
        .alpns(vec![ALPN.to_vec()])
        .transport_config(transport_config())
        .ca_tls_config(rc_relay::tls::ca())
        .path_selector(selector())
        .relay_mode(RelayMode::Custom(map));
    if relay_only {
        builder = builder.clear_ip_transports();
    } else if ipv6_detour().is_some() {
        builder = without_v6(builder);
    }
    builder
        .bind()
        .await
        .map_err(|e| anyhow!("session endpoint bind: {e:#}"))
}

pub fn endpoint_addr(
    id: EndpointId,
    addrs: &[SocketAddr],
    relays: &[RelayUrl],
) -> EndpointAddr {
    rc_relay::tls::learn_all(relays);
    let mut ea = EndpointAddr::new(id);
    for &a in addrs {
        ea = ea.with_ip_addr(a);
    }
    for r in relays {
        ea = ea.with_relay_url(r.clone());
    }
    ea
}

pub fn url_list(urls: &[RelayUrl]) -> String {
    urls.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

pub fn parse_relay_urls(s: &str) -> Vec<RelayUrl> {
    s.split([',', ' '])
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .filter_map(|x| x.parse::<RelayUrl>().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{is_lan_iface_name, same_net, v4_broadcast};
    use rc_node::peer_book::redial_wait;
    use std::net::Ipv4Addr;
    use std::time::Duration;

    #[test]
    fn lan_iface_name_accepts_hotspot_and_rejects_cellular_vpn() {
        for ok in ["wlan0", "wlan1", "ap0", "swlan0", "softap0", "rndis0", "ncm0", "eth0", "bt-pan"] {
            assert!(is_lan_iface_name(ok), "{ok} should be treated as LAN/hotspot");
        }
        for bad in ["", "lo", "rmnet_data0", "r_rmnet_data1", "ccmni0", "tun0", "wg0", "tailscale0", "clat4", "v4-rmnet_data0", "dummy0", "ims0"] {
            assert!(!is_lan_iface_name(bad), "{bad} must not be treated as LAN/hotspot");
        }
    }

    #[test]
    fn v4_broadcast_computes_subnet_broadcast() {
        assert_eq!(
            v4_broadcast("192.168.43.1".parse().unwrap(), 24),
            Some("192.168.43.255".parse::<Ipv4Addr>().unwrap())
        );
        assert_eq!(
            v4_broadcast("10.10.1.9".parse().unwrap(), 22),
            Some("10.10.3.255".parse::<Ipv4Addr>().unwrap())
        );
        assert_eq!(v4_broadcast("192.168.43.1".parse().unwrap(), 0), None);
        assert_eq!(v4_broadcast("192.168.43.1".parse().unwrap(), 32), None);
    }

    #[test]
    fn lan_addresses_only_on_the_same_network() {
        let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
        // Home Wi-Fi: the computer's address on the same /24 is kept.
        let wifi = Some(ip("192.168.1.74"));
        assert!(same_net(&ip("192.168.1.87"), wifi, None, &[]));
        assert!(!same_net(&ip("192.168.100.4"), wifi, None, &[]));
        // Mobile data behind carrier NAT: home LAN addresses go.
        let cell = Some(ip("10.79.151.205"));
        assert!(!same_net(&ip("192.168.1.87"), cell, None, &[]));
        assert!(!same_net(&ip("192.168.1.87"), None, None, &[]));
        // Phone hotspot active while default route is cellular: hotspot subnet is kept.
        let hotspot: [(Ipv4Addr, u8); 1] = [("192.168.43.1".parse().unwrap(), 24)];
        assert!(same_net(&ip("192.168.43.123"), cell, None, &hotspot));
        assert!(!same_net(&ip("192.168.1.87"), cell, None, &hotspot));
        // ULA only next to a ULA source on the same /48; link-local never.
        let ula = Some(ip("fd3c:1:2:3::5"));
        assert!(same_net(&ip("fd3c:1:2:9::7"), None, ula, &[]));
        assert!(!same_net(&ip("fd3c:1:2:9::7"), None, Some(ip("2409:895a::1")), &[]));
        assert!(!same_net(&ip("fe80::1"), None, ula, &[]));
        // The network's own prefix when Android reports it: a /22 office.
        let office: [(Ipv4Addr, u8); 1] = [("10.10.1.9".parse().unwrap(), 22)];
        assert!(same_net(&ip("10.10.2.5"), wifi, None, &office));
        assert!(!same_net(&ip("10.10.5.9"), wifi, None, &office));
    }

    #[test]
    fn redial_wait_doubles_up_to_cap() {
        let secs: Vec<u64> = (0..=9).map(|n| redial_wait(n).as_secs()).collect();
        assert_eq!(secs, [4, 4, 8, 16, 32, 64, 120, 120, 120, 120]);
        assert_eq!(redial_wait(u32::MAX), Duration::from_secs(120));
    }
}
