use crate::{
    HostResult,
    files::{Action, Transfer},
};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use std::{
    fs,
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream, UdpSocket},
    path::PathBuf,
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;

const LAN_INFO: u8 = 24;
const DEFAULT_PORT: u16 = 7331;

#[derive(Clone, Serialize, Deserialize)]
pub struct LanConfig {
    pub host: Option<String>,
    pub port: u16,
    pub token: String,
    pub allow_cidr: String,
}

fn config_path() -> HostResult<PathBuf> {
    let home = std::env::home_dir().ok_or("no home directory for LAN config")?;
    Ok(home.join(".config/nx-connect/lan.json"))
}

pub fn is_rfc1918(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 10 || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 168)
}

pub fn is_allowed_host_ip(ip: Ipv4Addr) -> bool {
    is_rfc1918(ip) || ip.is_loopback()
}

fn parse_subnet(cidr: &str) -> HostResult<Subnet> {
    let (ip_s, pfx_s) = cidr
        .trim()
        .split_once('/')
        .ok_or("allow_cidr must be IPv4/prefix, e.g. 192.168.1.0/24")?;
    let ip: Ipv4Addr = ip_s.parse()?;
    let prefix: u32 = pfx_s.parse()?;
    if !(8..=32).contains(&prefix) {
        return Err("CIDR prefix must be in 8..=32".into());
    }
    let mask = if prefix == 32 {
        u32::MAX
    } else {
        !0u32 << (32 - prefix)
    };
    let net = u32::from(ip) & mask;
    let bcast = net | !mask;
    if !is_rfc1918(Ipv4Addr::from(net)) || !is_rfc1918(Ipv4Addr::from(bcast)) {
        return Err("allow_cidr must stay strictly inside RFC1918 private LAN space".into());
    }
    Ok(Subnet { net, mask })
}

fn parse_host_port(spec: &str, default_port: u16) -> HostResult<(Ipv4Addr, u16)> {
    let (h, p) = match spec.trim().rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>()?),
        None => (spec.trim(), default_port),
    };
    let ip: Ipv4Addr = h
        .parse()
        .map_err(|_| format!("LAN host must be a private IPv4 address, got {h:?}"))?;
    if !is_allowed_host_ip(ip) {
        return Err(format!("refusing to send LAN token to non-private IP {ip}").into());
    }
    if p < 1024 {
        return Err("LAN port must be >= 1024".into());
    }
    Ok((ip, p))
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Subnet {
    net: u32,
    mask: u32,
}

impl std::fmt::Display for Subnet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", Ipv4Addr::from(self.net), self.mask.count_ones())
    }
}

impl Subnet {
    fn contains(self, ip: Ipv4Addr) -> bool {
        u32::from(ip) & self.mask == self.net
    }

    fn broadcast(self) -> Ipv4Addr {
        (self.net | !self.mask).into()
    }
}

fn profiles(value: &str) -> HostResult<Vec<Subnet>> {
    let mut list = Vec::new();
    for cidr in value.split(',') {
        let subnet = parse_subnet(cidr)?;
        if !list.contains(&subnet) {
            list.push(subnet);
        }
        if list.len() > 8 {
            return Err("at most eight trusted subnets".into());
        }
    }
    Ok(list)
}

fn valid_reply(token: &str, probe: &[u8; 24], ip: Ipv4Addr, reply: &[u8]) -> bool {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(token.as_bytes()).expect("HMAC accepts any key length");
    mac.update(probe);
    mac.update(&ip.octets());
    mac.verify_slice(reply).is_ok()
}

fn valid_token(token: &str) -> bool {
    (16..=67).contains(&token.len()) && token.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

fn discover_on_socket(
    sock: &UdpSocket,
    token: &str,
    port: u16,
    targets: &[Ipv4Addr],
    accept_ip: impl Fn(Ipv4Addr) -> bool,
    round_waits_ms: &[u64],
) -> HostResult<Ipv4Addr> {
    let mut probe = *b"NXFIND01................";
    getrandom::fill(&mut probe[8..]).map_err(|e| format!("OS random generator failed: {e}"))?;
    for &wait_ms in round_waits_ms {
        let mut sent_any = false;
        for &target in targets {
            if sock.send_to(&probe, (target, port)).is_ok() {
                sent_any = true;
            }
        }
        if !sent_any {
            break;
        }
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        let mut reply = [0; 33];
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            sock.set_read_timeout(Some(left.max(Duration::from_millis(1))))?;
            match sock.recv_from(&mut reply) {
                Ok((32, SocketAddr::V4(peer))) if peer.port() == port && accept_ip(*peer.ip()) => {
                    if valid_reply(token, &probe, *peer.ip(), &reply[..32]) {
                        return Ok(*peer.ip());
                    }
                }
                Ok(_) => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::Interrupted | std::io::ErrorKind::ConnectionReset
                    ) =>
                {
                    // Windows Winsock delivers ICMP Port Unreachable from a stale unicast hint
                    // as WSAECONNRESET (ConnectionReset) on the next recv_from; keep listening
                    // for the broadcast/other target's reply.
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "no verified Switch on a trusted subnet",
    )
    .into())
}

fn pick_local_ip(subnet: Subnet, hint: Option<Ipv4Addr>, port: u16) -> Option<Ipv4Addr> {
    let mut candidates = Vec::with_capacity(2);
    if let Some(ip) = hint.filter(|ip| subnet.contains(*ip)) {
        candidates.push(ip);
    }
    candidates.push(subnet.broadcast());
    for target in candidates {
        let Ok(route) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else {
            continue;
        };
        let _ = route.set_broadcast(true);
        if route.connect((target, port)).is_err() {
            continue;
        }
        if let Ok(SocketAddr::V4(local)) = route.local_addr()
            && subnet.contains(*local.ip())
        {
            return Some(*local.ip());
        }
    }
    None
}

fn discover(cfg: &LanConfig) -> HostResult<Ipv4Addr> {
    let hint = cfg.host.as_ref().and_then(|s| s.parse::<Ipv4Addr>().ok());
    const ROUND_WAITS_MS: [u64; 4] = [350, 500, 700, 900];
    for subnet in profiles(&cfg.allow_cidr)? {
        let Some(local_ip) = pick_local_ip(subnet, hint, cfg.port) else {
            continue;
        };
        let sock = UdpSocket::bind((local_ip, 0))?;
        let _ = sock.set_broadcast(true);
        sock.set_ttl(1)?;
        let mut targets = Vec::with_capacity(2);
        if let Some(ip) = hint.filter(|ip| subnet.contains(*ip)) {
            targets.push(ip);
        }
        let bcast = subnet.broadcast();
        if !targets.contains(&bcast) {
            targets.push(bcast);
        }
        if let Ok(found) = discover_on_socket(
            &sock,
            &cfg.token,
            cfg.port,
            &targets,
            |ip| subnet.contains(ip),
            &ROUND_WAITS_MS,
        ) {
            return Ok(found);
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "no verified Switch on a trusted subnet",
    )
    .into())
}

fn config() -> HostResult<LanConfig> {
    let cfg: LanConfig = serde_json::from_slice(&fs::read(config_path()?)?)?;
    if cfg.port < 1024 || !valid_token(&cfg.token) {
        return Err("invalid LAN configuration".into());
    }
    Ok(cfg)
}

pub(crate) fn connect() -> HostResult<LanLink> {
    if let (Ok(host), Ok(token)) = (std::env::var("NX_LAN_HOST"), std::env::var("NX_LAN_TOKEN")) {
        let (ip, port) = parse_host_port(&host, DEFAULT_PORT)?;
        if !valid_token(&token) {
            return Err("invalid LAN token".into());
        }
        return LanLink::connect(ip, port, &token);
    }
    let cfg = config()?;
    let mut last_err = None;
    for attempt in 0..2 {
        match discover(&cfg).and_then(|ip| LanLink::connect(ip, cfg.port, &cfg.token)) {
            Ok(link) => return Ok(link),
            Err(e) if crate::classify_error(&*e) == crate::ExitKind::Refused => return Err(e),
            Err(e) => {
                last_err = Some(e);
                if attempt == 0 {
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        }
    }
    Err(last_err.unwrap())
}

fn save_config(cfg: &LanConfig) -> HostResult<PathBuf> {
    let path = config_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let mut tmp = NamedTempFile::new_in(path.parent().ok_or("missing config dir")?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o600))?;
    }
    tmp.write_all(serde_json::to_string_pretty(cfg)?.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(&path)?;
    Ok(path)
}

pub(crate) struct LanLink {
    stream: TcpStream,
    pub(crate) addr: SocketAddr,
}

fn write_all_deadline(stream: &TcpStream, mut bytes: &[u8], deadline: Instant) -> HostResult<()> {
    let mut s = stream;
    while !bytes.is_empty() {
        let rem = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::TimedOut, "LAN write timed out"))?;
        stream.set_write_timeout(Some(rem))?;
        match s.write(bytes) {
            Ok(0) => return Err(crate::NxError::disconnected("LAN connection closed during write")),
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn read_exact_deadline(
    stream: &TcpStream,
    mut bytes: &mut [u8],
    deadline: Instant,
) -> HostResult<()> {
    let mut s = stream;
    while !bytes.is_empty() {
        let rem = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::TimedOut, "LAN read timed out"))?;
        stream.set_read_timeout(Some(rem))?;
        match s.read(bytes) {
            Ok(0) => return Err(crate::NxError::disconnected("LAN connection closed unexpectedly")),
            Ok(n) => bytes = &mut bytes[n..],
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

impl LanLink {
    fn connect_once(ip: Ipv4Addr, port: u16, token: &str, deadline: Instant) -> HostResult<Self> {
        if !is_allowed_host_ip(ip) {
            return Err(format!("refusing LAN connection to non-private IP {ip}").into());
        }
        if !valid_token(token) {
            return Err("invalid LAN token".into());
        }
        let rem = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::TimedOut, "LAN connect timed out"))?;
        let addr = SocketAddr::V4(SocketAddrV4::new(ip, port));
        let stream = TcpStream::connect_timeout(&addr, rem.min(Duration::from_millis(2500)))?;
        stream.set_nodelay(true)?;
        // Enforce one hard wall-clock deadline for the entire HTTP handshake (blocks trickle stalls).
        let hs_deadline = (Instant::now() + Duration::from_secs(3)).min(deadline);

        let req = format!(
            "POST /session HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        );
        write_all_deadline(&stream, req.as_bytes(), hs_deadline)?;

        let mut resp = Vec::with_capacity(256);
        let mut byte = [0u8; 1];
        while resp.len() < 1024 {
            read_exact_deadline(&stream, &mut byte, hs_deadline)?;
            resp.push(byte[0]);
            if resp.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        if !resp.ends_with(b"\r\n\r\n") {
            return Err("malformed LAN handshake response (unterminated headers)".into());
        }
        let head = std::str::from_utf8(&resp)?;
        let status_line = head.lines().next().unwrap_or("");
        if status_line.contains(" 401 ") {
            return Err(crate::NxError::refused(
                "LAN authentication failed (invalid shared token)",
            ));
        }
        if status_line.contains(" 403 ") {
            return Err(crate::NxError::refused(
                "LAN access denied (host IP outside configured allow_cidr)",
            ));
        }
        if !status_line.starts_with("HTTP/1.1 200 ") {
            return Err(format!("unexpected LAN handshake response: {status_line:?}").into());
        }
        Ok(Self { stream, addr })
    }

    pub(crate) fn connect(ip: Ipv4Addr, port: u16, token: &str) -> HostResult<Self> {
        let total_deadline = Instant::now() + Duration::from_secs(8);
        let mut last_err = None;
        for attempt in 0..3 {
            match Self::connect_once(ip, port, token, total_deadline) {
                Ok(link) => return Ok(link),
                // Retry only transient disconnect/reset/timeout during session establishment
                // (before any command frame is sent); never retry 401/403 or protocol errors.
                Err(e) if crate::classify_error(&*e) == crate::ExitKind::Disconnected => {
                    last_err = Some(e);
                    if attempt < 2 && Instant::now() + Duration::from_millis(250) < total_deadline {
                        std::thread::sleep(Duration::from_millis(200 * (attempt + 1)));
                    } else {
                        break;
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Err(last_err.unwrap())
    }

    pub(crate) fn send(&self, bytes: &[u8], timeout: Duration) -> HostResult<()> {
        write_all_deadline(&self.stream, bytes, Instant::now() + timeout)
    }

    pub(crate) fn recv_exact(&self, bytes: &mut [u8], timeout: Duration) -> HostResult<()> {
        read_exact_deadline(&self.stream, bytes, Instant::now() + timeout)
    }

    pub(crate) fn exchange(
        &self,
        req: &[u8],
        reply: &mut [u8],
        timeout: Duration,
    ) -> HostResult<usize> {
        let deadline = Instant::now() + timeout;
        let len = u32::try_from(req.len())?;
        write_all_deadline(&self.stream, &len.to_le_bytes(), deadline)?;
        write_all_deadline(&self.stream, req, deadline)?;
        let mut rlen_buf = [0u8; 4];
        read_exact_deadline(&self.stream, &mut rlen_buf, deadline)?;
        let rlen = u32::from_le_bytes(rlen_buf) as usize;
        if rlen == 0 || rlen > reply.len() {
            return Err("invalid LAN reply frame size".into());
        }
        read_exact_deadline(&self.stream, &mut reply[..rlen], deadline)?;
        Ok(rlen)
    }
}

#[cfg(any(target_os = "linux", test))]
fn unescape_nmcli_ssid(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            } else {
                out.push('\\');
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn local_wifi_ssid() -> Option<String> {
    // Query the active local Wi-Fi SSID strictly in memory; never log or persist it.
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("nmcli")
            .args(["-t", "-f", "active,ssid", "dev", "wifi"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .find_map(|l| l.strip_prefix("yes:"))
                    .filter(|s| !s.is_empty())
                    .map(unescape_nmcli_ssid)
            })
            .or_else(|| {
                std::process::Command::new("iwgetid")
                    .arg("-r")
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                    .filter(|s| !s.is_empty())
            })
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn ssid_tag(token: &str, nonce: &[u8; 8], ssid: &str) -> [u8; 8] {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(token.as_bytes()).expect("HMAC accepts any key length");
    mac.update(b"NXSSID01");
    mac.update(nonce);
    mac.update(ssid.as_bytes());
    let full = mac.finalize().into_bytes();
    let mut out = [0u8; 8];
    out.copy_from_slice(&full[..8]);
    out
}

fn decode_lan_info(
    body: &[u8],
    transport: &str,
    cfg: Option<LanConfig>,
    token_override: Option<&str>,
    nonce: &[u8; 8],
    host_ssid: Option<&str>,
) -> HostResult<Value> {
    if body.len() != 8 && body.len() != 20 {
        return Err("invalid LAN_INFO reply".into());
    }
    let enabled = body[0] != 0;
    let listening = body[1] != 0;
    let port = u16::from_le_bytes(body[2..4].try_into()?);
    let ip_bytes: [u8; 4] = body[4..8].try_into()?;
    let ip = if ip_bytes == [0, 0, 0, 0] {
        None
    } else {
        Some(Ipv4Addr::from(ip_bytes).to_string())
    };
    let configured = cfg
        .as_ref()
        .and_then(|c| c.host.as_ref().map(|h| format!("{h}:{}", c.port)));
    let auth_token = cfg
        .as_ref()
        .map(|c| c.token.as_str())
        .or(token_override.filter(|t| valid_token(t)));
    let expected_tag = auth_token
        .zip(host_ssid)
        .map(|(tok, s)| ssid_tag(tok, nonce, s));
    let mut obj = json!({
        "transport": transport,
        "enabled": enabled,
        "listening": listening,
        "port": port,
        "switch_ip": ip,
        "host_configured": configured,
        "trusted_subnets": cfg.map(|c| c.allow_cidr.split(',').map(str::to_string).collect::<Vec<_>>()),
    });
    if body.len() == 20 {
        let link_state = match body[8] {
            0 => "down",
            1 => "connecting",
            2 => "connected",
            _ => "unknown",
        };
        let conn_type = match body[9] {
            1 => "wifi",
            2 => "ethernet",
            _ => "none",
        };
        obj["link_state"] = json!(link_state);
        obj["connection_type"] = json!(conn_type);
        if body[10] <= 3 {
            obj["wifi_bars"] = json!(body[10]);
        }
        let network_match = if (body[11] & 1) != 0 {
            match expected_tag {
                Some(h) => {
                    let diff = h
                        .iter()
                        .zip(&body[12..20])
                        .fold(0u8, |acc, (a, b)| acc | (a ^ b));
                    if diff == 0 { "same" } else { "different" }
                }
                None => "unknown",
            }
        } else {
            "unknown"
        };
        obj["network_match"] = json!(network_match);
    }
    Ok(obj)
}

fn query_lan_info_with(
    tx: &mut Transfer,
    cfg: Option<LanConfig>,
    token_override: Option<&str>,
    host_ssid: Option<&str>,
) -> HostResult<Value> {
    if tx.usb.status()?["lan_support"] != true {
        return Err(crate::NxError::refused(
            "update NX Connect on the Switch for Wi-Fi support",
        ));
    }
    let mut req = [0u8; 9];
    req[0] = 1;
    getrandom::fill(&mut req[1..]).map_err(|e| format!("OS random generator failed: {e}"))?;
    let nonce: [u8; 8] = req[1..].try_into()?;
    let body = match tx.control(LAN_INFO, 0, &req) {
        Ok(b) if b.len() == 20 => b.to_vec(),
        // Never retry a dropped/timed-out link with v1; only degrade on older-module rejections.
        Err(e) if crate::classify_error(&*e) == crate::ExitKind::Disconnected => return Err(e),
        _ => tx.control(LAN_INFO, 0, &[])?.to_vec(),
    };
    decode_lan_info(
        &body,
        tx.usb.transport_name(),
        cfg,
        token_override,
        &nonce,
        host_ssid,
    )
}

fn query_lan_info(tx: &mut Transfer) -> HostResult<Value> {
    let env_token = std::env::var("NX_LAN_TOKEN").ok();
    let host_ssid = local_wifi_ssid();
    query_lan_info_with(
        tx,
        config().ok(),
        env_token.as_deref(),
        host_ssid.as_deref(),
    )
}

pub fn lan_status() -> HostResult<Value> {
    let mut tx = Transfer::open(true)?;
    query_lan_info(&mut tx)
}

fn random_hex_token() -> HostResult<String> {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(|e| format!("OS random generator failed: {e}"))?;
    Ok(raw.iter().map(|b| format!("{b:02x}")).collect())
}

pub fn lan_setup(cidr: &str, port: u16, host_ip: Option<&str>) -> HostResult<Value> {
    let subnets = profiles(cidr)?;
    if subnets.iter().any(|net| net.mask.count_ones() > 30) {
        return Err("use a LAN subnet with room for both devices (prefix /30 or shorter)".into());
    }
    let names: Vec<_> = subnets.iter().map(ToString::to_string).collect();
    let clean_cidr = names.join(",");
    if port < 1024 {
        return Err("LAN port must be in 1024..=65535".into());
    }
    let host_override = match host_ip {
        Some(h) => {
            let (ip, _) = parse_host_port(h, port)?;
            Some(ip.to_string())
        }
        None => None,
    };

    let mut tx = Transfer::open(true)?;
    if tx.usb.transport_name() != "usb" {
        return Err(crate::NxError::refused(
            "run lan-setup while connected over USB",
        ));
    }
    if tx.usb.status()?["lan_discovery"] != true {
        return Err(crate::NxError::refused(
            "update the Switch module over USB before configuring discovery",
        ));
    }
    let info = query_lan_info(&mut tx)?;
    let switch_ip = host_override.or_else(|| info["switch_ip"].as_str().map(str::to_string));

    let token = random_hex_token()?;
    let mut ini = format!("enabled=1\nport={port}\ntoken={token}\n");
    for name in names {
        ini.push_str(&format!("allow_cidr={name}\n"));
    }
    let mut tmp = NamedTempFile::new()?;
    tmp.write_all(ini.as_bytes())?;
    tmp.as_file().sync_all()?;

    // Ensure /config/nx-connect exists and replace any prior lan.ini cleanly.
    let _ = tx.control(Action::Mkdir as u8, 0, b"/config");
    let _ = tx.control(Action::Mkdir as u8, 0, b"/config/nx-connect");
    let _ = tx.control(Action::Remove as u8, 0, b"/config/nx-connect/lan.ini");
    tx.copy(
        "/config/nx-connect/lan.ini",
        tmp.reopen()?,
        true,
        ini.len() as u64,
    )?;

    let cfg_path = save_config(&LanConfig {
        host: switch_ip.clone(),
        port,
        token,
        allow_cidr: clean_cidr.clone(),
    })?;

    Ok(json!({
        "ok": true,
        "sd_config": "/config/nx-connect/lan.ini",
        "host_config": cfg_path,
        "allow_cidr": clean_cidr,
        "port": port,
        "switch_ip": switch_ip,
        "reboot_required": true
    }))
}

fn validate_host_in_allow_cidr(ip: Ipv4Addr, allow_cidr: &str) -> HostResult<()> {
    let subnets = profiles(allow_cidr)?;
    if !subnets.iter().any(|s| s.contains(ip)) {
        return Err(crate::NxError::refused(format!(
            "LAN host {ip} is outside configured allow_cidr ({allow_cidr})"
        )));
    }
    Ok(())
}

pub fn lan_set_host(spec: &str) -> HostResult<Value> {
    let path = config_path()?;
    let mut cfg: LanConfig = serde_json::from_str(&fs::read_to_string(&path)?)?;
    let (ip, port) = parse_host_port(spec, cfg.port)?;
    validate_host_in_allow_cidr(ip, &cfg.allow_cidr)?;
    cfg.host = Some(ip.to_string());
    cfg.port = port;
    save_config(&cfg)?;
    Ok(json!({"ok": true, "host": cfg.host, "port": cfg.port, "host_config": path}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn enforces_private_rfc1918_only() {
        assert_eq!(
            parse_subnet("192.168.1.42/24").unwrap().to_string(),
            "192.168.1.0/24"
        );
        assert_eq!(
            parse_subnet("10.0.0.1/8").unwrap().to_string(),
            "10.0.0.0/8"
        );
        assert_eq!(
            parse_subnet("172.16.5.0/24").unwrap().to_string(),
            "172.16.5.0/24"
        );
        assert!(parse_subnet("8.8.8.0/24").is_err());
        assert!(parse_subnet("172.32.0.0/24").is_err());
        assert!(parse_subnet("192.168.0.0/15").is_err()); // spills outside 192.168/16
        assert!(parse_host_port("1.1.1.1:7331", 7331).is_err());
        assert!(parse_host_port("example.com:7331", 7331).is_err());
        assert!(parse_host_port("192.168.1.50:80", 7331).is_err());
        assert_eq!(
            parse_host_port("192.168.1.50:7331", 7331).unwrap(),
            (Ipv4Addr::new(192, 168, 1, 50), 7331)
        );
    }

    #[test]
    fn trusted_profiles_are_bounded_and_normalized() {
        let nets = profiles("10.1.2.3/24,192.168.5.0/24,10.1.2.0/24").unwrap();
        assert_eq!(nets.len(), 2);
        assert!(nets[0].contains(Ipv4Addr::new(10, 1, 2, 9)));
        assert!(!nets[0].contains(Ipv4Addr::new(192, 168, 5, 9)));
        assert_eq!(nets[1].broadcast(), Ipv4Addr::new(192, 168, 5, 255));
        assert!(profiles("10.1.2.0/24,8.8.8.0/24").is_err());
        assert!(profiles("10.1.2.0/24,").is_err());
        let many = (1..=9)
            .map(|i| format!("10.0.{i}.0/24"))
            .collect::<Vec<_>>();
        assert!(profiles(&many.join(",")).is_err());
    }

    #[test]
    fn discovery_requires_the_expected_token_nonce_and_address() {
        let token = "test-key-not-a-credential";
        let ip = Ipv4Addr::new(192, 168, 1, 7);
        let mut probe = *b"NXFIND010123456789abcdef";
        let mut mac = Hmac::<Sha256>::new_from_slice(token.as_bytes()).unwrap();
        mac.update(&probe);
        mac.update(&ip.octets());
        let reply = mac.finalize().into_bytes();
        assert!(valid_reply(token, &probe, ip, &reply));
        assert!(!valid_reply("wrong", &probe, ip, &reply));
        assert!(!valid_reply(token, &probe, Ipv4Addr::LOCALHOST, &reply));
        probe[9] ^= 1;
        assert!(!valid_reply(token, &probe, ip, &reply));
    }

    #[test]
    fn lan_session_auth_and_framed_status_roundtrip() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "test-key-not-a-credential";

        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut s, _) = listener.accept().unwrap();
                let mut hdr = Vec::new();
                let mut b = [0u8; 1];
                while !hdr.ends_with(b"\r\n\r\n") {
                    s.read_exact(&mut b).unwrap();
                    hdr.push(b[0]);
                }
                let text = std::str::from_utf8(&hdr).unwrap();
                if !text.contains(&format!("Authorization: Bearer {token}\r\n")) {
                    s.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
                        .unwrap();
                    continue;
                }
                s.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
                    .unwrap();
                let mut lbuf = [0u8; 4];
                s.read_exact(&mut lbuf).unwrap();
                let flen = u32::from_le_bytes(lbuf) as usize;
                let mut req = vec![0u8; flen];
                s.read_exact(&mut req).unwrap();
                assert_eq!(&req[..8], b"NXSTAT01");
                let mut rep = [0u8; 24];
                rep[..16].copy_from_slice(&req[..16]);
                rep[16..24].copy_from_slice(&[3, 23, 6, 0, 99, 2, 1, 5]);
                s.write_all(&24u32.to_le_bytes()).unwrap();
                s.write_all(&rep).unwrap();
            }
        });

        let err = LanLink::connect(Ipv4Addr::LOCALHOST, port, "wrong-token-12345678")
            .err()
            .unwrap();
        assert!(err.to_string().contains("authentication failed"));
        assert_eq!(crate::classify_error(&*err), crate::ExitKind::Refused);

        let link = LanLink::connect(Ipv4Addr::LOCALHOST, port, token).unwrap();
        let req = *b"NXSTAT01test1234";
        let mut rep = [0u8; 64];
        let n = link
            .exchange(&req, &mut rep, Duration::from_secs(2))
            .unwrap();
        assert_eq!(n, 24);
        assert_eq!(&rep[..16], &req);
        assert_eq!(rep[20], 99);
        assert_eq!(rep[23], 5);
        server.join().unwrap();
    }

    #[test]
    fn discovery_recovers_from_packet_loss_and_ip_change() {
        let token = "discover-fault-test-token-012345";
        // 1. Packet loss: responder drops the first 2 UDP probes and replies on probe #3.
        let srv1 = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port1 = srv1.local_addr().unwrap().port();
        srv1.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let t1 = std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            for attempt in 0..3 {
                let (n, peer) = srv1.recv_from(&mut buf).unwrap();
                assert_eq!(n, 24);
                if attempt < 2 {
                    continue; // Simulate dropped UDP discovery packets.
                }
                let mut mac = Hmac::<Sha256>::new_from_slice(token.as_bytes()).unwrap();
                mac.update(&buf[..24]);
                mac.update(&Ipv4Addr::new(127, 0, 0, 1).octets());
                srv1.send_to(&mac.finalize().into_bytes(), peer).unwrap();
            }
        });
        let cli1 = UdpSocket::bind("127.0.0.1:0").unwrap();
        let found1 = discover_on_socket(
            &cli1,
            token,
            port1,
            &[Ipv4Addr::new(127, 0, 0, 1)],
            |ip| ip.is_loopback(),
            &[120, 120, 300, 300],
        )
        .unwrap();
        assert_eq!(found1, Ipv4Addr::new(127, 0, 0, 1));
        t1.join().unwrap();

        // 2. Stale hint fallback: targets[0] (127.0.0.2, unbound) is unreachable/refused
        // (triggers WSAECONNRESET on Windows), while targets[1] (127.0.0.1) answers.
        let srv2 = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port2 = srv2.local_addr().unwrap().port();
        srv2.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let t2 = std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            let (n, peer) = srv2.recv_from(&mut buf).unwrap();
            assert_eq!(n, 24);
            let mut mac = Hmac::<Sha256>::new_from_slice(token.as_bytes()).unwrap();
            mac.update(&buf[..24]);
            mac.update(&Ipv4Addr::new(127, 0, 0, 1).octets());
            srv2.send_to(&mac.finalize().into_bytes(), peer).unwrap();
        });
        let cli2 = UdpSocket::bind("127.0.0.1:0").unwrap();
        let found2 = discover_on_socket(
            &cli2,
            token,
            port2,
            &[Ipv4Addr::new(127, 0, 0, 2), Ipv4Addr::new(127, 0, 0, 1)],
            |ip| ip.is_loopback(),
            &[200, 200],
        )
        .unwrap();
        assert_eq!(found2, Ipv4Addr::new(127, 0, 0, 1));
        t2.join().unwrap();
    }

    #[test]
    fn token_and_host_subnet_validation_and_trickle_deadline() {
        assert!(valid_token("0123456789abcdef0123456789abcdef"));
        assert!(!valid_token("short"));
        assert!(!valid_token("has space inside token 1234"));
        assert!(!valid_token("has\nnewline-token-1234"));
        assert!(validate_host_in_allow_cidr(Ipv4Addr::new(192, 168, 1, 50), "192.168.1.0/24").is_ok());
        assert!(validate_host_in_allow_cidr(Ipv4Addr::new(10, 0, 0, 5), "192.168.1.0/24").is_err());

        // Total deadline stops a trickle peer that sends 1 byte every 80ms (> 250ms total).
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let trickle = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            for _ in 0..20 {
                if s.write_all(b"x").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(80));
            }
        });
        let cli = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut buf = [0u8; 20];
        let t0 = Instant::now();
        let err = read_exact_deadline(&cli, &mut buf, t0 + Duration::from_millis(250)).unwrap_err();
        assert_eq!(crate::classify_error(&*err), crate::ExitKind::Disconnected);
        assert!(t0.elapsed() < Duration::from_secs(1));
        drop(cli);
        trickle.join().unwrap();
    }

    #[test]
    fn lan_info_v2_reports_link_state_and_keyed_nonce_ssid_match() {
        use sha2::Digest;
        let secret_ssid = "MyPrivateHomeSSID:5G";
        let token = "0123456789abcdef0123456789abcdef";
        let nonce_a = *b"\x01\x02\x03\x04\x05\x06\x07\x08";
        let nonce_b = *b"\x08\x07\x06\x05\x04\x03\x02\x01";
        let tag_a = ssid_tag(token, &nonce_a, secret_ssid);
        let tag_b = ssid_tag(token, &nonce_b, secret_ssid);
        assert_ne!(tag_a, tag_b); // Per-request nonce prevents static fingerprinting.
        assert_ne!(tag_a, Sha256::digest(secret_ssid.as_bytes())[..8]); // Never unsalted SHA-256.
        assert_eq!(unescape_nmcli_ssid(r"MyPrivateHomeSSID\:5G"), secret_ssid);

        let mk_cfg = |tok: &str| LanConfig {
            host: Some("192.168.1.117".into()),
            port: 7331,
            token: tok.into(),
            allow_cidr: "192.168.1.0/24".into(),
        };

        let mut ext = [0u8; 20];
        ext[0] = 1;
        ext[1] = 1;
        ext[2..4].copy_from_slice(&7331u16.to_le_bytes());
        ext[4..8].copy_from_slice(&[192, 168, 1, 117]);
        ext[8] = 2; // connected
        ext[9] = 1; // wifi
        ext[10] = 3; // 3 bars
        ext[11] = 1; // keyed ssid tag valid
        ext[12..20].copy_from_slice(&tag_a);

        let same = decode_lan_info(&ext, "usb", Some(mk_cfg(token)), None, &nonce_a, Some(secret_ssid)).unwrap();
        assert_eq!(same["link_state"], "connected");
        assert_eq!(same["connection_type"], "wifi");
        assert_eq!(same["wifi_bars"], 3);
        assert_eq!(same["network_match"], "same");
        assert!(!same.to_string().contains(secret_ssid));

        // NX_LAN_TOKEN override matches even without lan.json on disk.
        let env_same = decode_lan_info(&ext, "lan", None, Some(token), &nonce_a, Some(secret_ssid)).unwrap();
        assert_eq!(env_same["network_match"], "same");
        assert!(env_same["host_configured"].is_null());

        // Different SSID, wrong token, or mismatched nonce all report "different".
        assert_eq!(
            decode_lan_info(&ext, "usb", Some(mk_cfg(token)), None, &nonce_a, Some("GuestNetwork")).unwrap()["network_match"],
            "different"
        );
        assert_eq!(
            decode_lan_info(&ext, "usb", Some(mk_cfg("fedcba9876543210fedcba9876543210")), None, &nonce_a, Some(secret_ssid)).unwrap()["network_match"],
            "different"
        );
        assert_eq!(
            decode_lan_info(&ext, "usb", Some(mk_cfg(token)), None, &nonce_b, Some(secret_ssid)).unwrap()["network_match"],
            "different"
        );

        // Without local config/token or without local SSID, report "unknown".
        assert_eq!(
            decode_lan_info(&ext, "usb", None, None, &nonce_a, Some(secret_ssid)).unwrap()["network_match"],
            "unknown"
        );
        assert_eq!(
            decode_lan_info(&ext, "usb", Some(mk_cfg(token)), None, &nonce_a, None).unwrap()["network_match"],
            "unknown"
        );

        // v1 (8-byte) reply from 0.3.3..0.5.0 modules still decodes cleanly without v2 fields.
        let v1 = decode_lan_info(&ext[..8], "usb", Some(mk_cfg(token)), None, &nonce_a, Some(secret_ssid)).unwrap();
        assert_eq!(v1["listening"], true);
        assert!(v1.get("link_state").is_none());
        assert!(v1.get("network_match").is_none());

        // v1 disabled + zero IP fixture.
        let v1_off = [0u8, 0, 0xa3, 0x1c, 0, 0, 0, 0];
        let off = decode_lan_info(&v1_off, "usb", None, None, &nonce_a, None).unwrap();
        assert_eq!(off["enabled"], false);
        assert_eq!(off["listening"], false);
        assert_eq!(off["port"], 7331);
        assert!(off["switch_ip"].is_null());

        // v2 Ethernet (bars=255 omitted, ssid_flags=0 -> unknown), connecting, down, and future enum bytes.
        let mut eth = ext;
        eth[9] = 2;
        eth[10] = 255;
        eth[11] = 0;
        let eth_j = decode_lan_info(&eth, "usb", Some(mk_cfg(token)), None, &nonce_a, Some(secret_ssid)).unwrap();
        assert_eq!(eth_j["connection_type"], "ethernet");
        assert!(eth_j.get("wifi_bars").is_none());
        assert_eq!(eth_j["network_match"], "unknown");

        let mut down = [0u8; 20];
        down[0] = 1;
        down[2..4].copy_from_slice(&7331u16.to_le_bytes());
        down[10] = 255;
        let down_j = decode_lan_info(&down, "usb", None, None, &nonce_a, None).unwrap();
        assert_eq!(down_j["listening"], false);
        assert!(down_j["switch_ip"].is_null());
        assert_eq!(down_j["link_state"], "down");
        assert_eq!(down_j["connection_type"], "none");

        let mut future = down;
        future[8] = 99;
        future[9] = 99;
        let future_j = decode_lan_info(&future, "usb", None, None, &nonce_a, None).unwrap();
        assert_eq!(future_j["link_state"], "unknown");
        assert_eq!(future_j["connection_type"], "none");

        // Malformed lengths are rejected cleanly.
        for bad_len in [0usize, 7, 9, 19, 21] {
            let bad = vec![0u8; bad_len];
            assert!(decode_lan_info(&bad, "usb", None, None, &nonce_a, None).is_err());
        }
    }

    #[test]
    fn query_lan_info_handles_v1_fallback_cap_refusal_and_disconnect_without_retry() {
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

        let run_mock = |cap: u8, mode: &'static str| -> (HostResult<Value>, usize) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let token = "query-lan-info-test-token-012345";
            let lan_info_calls = Arc::new(AtomicUsize::new(0));
            let calls_srv = lan_info_calls.clone();

            let srv = std::thread::spawn(move || {
                let (mut s, _) = listener.accept().unwrap();
                let mut hdr = Vec::new();
                let mut b = [0u8; 1];
                while !hdr.ends_with(b"\r\n\r\n") {
                    if s.read_exact(&mut b).is_err() { return; }
                    hdr.push(b[0]);
                }
                s.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n").unwrap();
                loop {
                    let mut lbuf = [0u8; 4];
                    if s.read_exact(&mut lbuf).is_err() { break; }
                    let flen = u32::from_le_bytes(lbuf) as usize;
                    let mut req = vec![0u8; flen];
                    if s.read_exact(&mut req).is_err() { break; }
                    if flen == 16 && &req[..8] == b"NXSTAT01" {
                        let mut rep = [0u8; 24];
                        rep[..16].copy_from_slice(&req[..16]);
                        rep[16..24].copy_from_slice(&[3, 23, 6, 0, 90, 2, 1, cap]);
                        s.write_all(&24u32.to_le_bytes()).unwrap();
                        s.write_all(&rep).unwrap();
                    } else if flen >= 32 && &req[..8] == b"NXFILE03" && req[28] == LAN_INFO {
                        calls_srv.fetch_add(1, Ordering::SeqCst);
                        let req_len = u32::from_le_bytes(req[24..28].try_into().unwrap());
                        if mode == "drop_v2" {
                            drop(s);
                            return;
                        }
                        if mode == "v1_only" && req_len != 0 {
                            let mut rep = [0u8; 24];
                            rep[..16].copy_from_slice(&req[..16]);
                            rep[16..20].copy_from_slice(&0xff000001u32.to_le_bytes());
                            s.write_all(&24u32.to_le_bytes()).unwrap();
                            s.write_all(&rep).unwrap();
                        } else {
                            let mut rep = [0u8; 32];
                            rep[..16].copy_from_slice(&req[..16]);
                            rep[20..24].copy_from_slice(&8u32.to_le_bytes());
                            rep[24] = 1;
                            rep[25] = 1;
                            rep[26..28].copy_from_slice(&7331u16.to_le_bytes());
                            rep[28..32].copy_from_slice(&[192, 168, 1, 117]);
                            s.write_all(&32u32.to_le_bytes()).unwrap();
                            s.write_all(&rep).unwrap();
                        }
                    }
                }
            });

            let link = LanLink::connect(Ipv4Addr::LOCALHOST, port, token).unwrap();
            let mut tx = Transfer::from_usb(crate::Usb::Lan(link), false).unwrap();
            let res = query_lan_info_with(&mut tx, None, Some(token), Some("HomeNet"));
            drop(tx);
            srv.join().unwrap();
            (res, lan_info_calls.load(Ordering::SeqCst))
        };

        // 1. Older v0.3.3..v0.5.0 module (v1_only): rejects len=9 with INVALID, host falls back to len=0 -> 8 B.
        let (v1_res, v1_calls) = run_mock(10, "v1_only");
        let v1_json = v1_res.unwrap();
        assert_eq!(v1_calls, 2);
        assert_eq!(v1_json["listening"], true);
        assert_eq!(v1_json["switch_ip"], "192.168.1.117");
        assert!(v1_json.get("link_state").is_none());

        // 2. Module without lan_support (cap=4): refuses cleanly with ExitKind::Refused (exit 5) and 0 LAN_INFO calls.
        let (cap4_res, cap4_calls) = run_mock(4, "v1_only");
        let cap4_err = cap4_res.unwrap_err();
        assert_eq!(cap4_calls, 0);
        assert_eq!(crate::classify_error(&*cap4_err), crate::ExitKind::Refused);

        // 3. Disconnect on v2 request: fails immediately with ExitKind::Disconnected (exit 3), no v1 retry!
        let (drop_res, drop_calls) = run_mock(12, "drop_v2");
        let drop_err = drop_res.unwrap_err();
        assert_eq!(drop_calls, 1);
        assert_eq!(crate::classify_error(&*drop_err), crate::ExitKind::Disconnected);
    }
}
