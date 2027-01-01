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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TcpProbe {
    Unknown,
    Ok,
    Unreachable,
    Timeout,
    Refused,
}

impl TcpProbe {
    pub fn parse(s: &str) -> HostResult<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "unknown" => Ok(Self::Unknown),
            "ok" => Ok(Self::Ok),
            "unreachable" | "no-route" | "no_route" => Ok(Self::Unreachable),
            "timeout" | "timed-out" | "timed_out" => Ok(Self::Timeout),
            "refused" => Ok(Self::Refused),
            _ => Err(crate::NxError::usage(
                "invalid --tcp value (expected ok, unreachable, timeout, refused, or unknown)",
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Ok => "ok",
            Self::Unreachable => "unreachable",
            Self::Timeout => "timeout",
            Self::Refused => "refused",
        }
    }

    fn failed(self) -> bool {
        matches!(self, Self::Unreachable | Self::Timeout | Self::Refused)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiscoveryProbe {
    Unknown,
    Ok,
    Timeout,
    AuthFailed,
    Forbidden,
}

impl DiscoveryProbe {
    pub fn parse(s: &str) -> HostResult<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "unknown" => Ok(Self::Unknown),
            "ok" => Ok(Self::Ok),
            "timeout" | "timed-out" | "timed_out" => Ok(Self::Timeout),
            "auth-failed" | "auth_failed" | "401" => Ok(Self::AuthFailed),
            "forbidden" | "403" => Ok(Self::Forbidden),
            _ => Err(crate::NxError::usage(
                "invalid --discovery value (expected ok, timeout, auth-failed, forbidden, or unknown)",
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Ok => "ok",
            Self::Timeout => "timeout",
            Self::AuthFailed => "auth_failed",
            Self::Forbidden => "forbidden",
        }
    }

    fn failed(self) -> bool {
        matches!(self, Self::Timeout | Self::AuthFailed | Self::Forbidden)
    }
}

const MAX_DIAG_BYTES: u64 = 64 * 1024;

fn read_limited_json(path: &str, label: &str) -> HostResult<Value> {
    let mut raw = Vec::new();
    if path == "-" {
        std::io::stdin()
            .take(MAX_DIAG_BYTES + 1)
            .read_to_end(&mut raw)?;
    } else {
        let f = fs::File::open(path)?;
        f.take(MAX_DIAG_BYTES + 1).read_to_end(&mut raw)?;
    }
    if raw.len() as u64 > MAX_DIAG_BYTES {
        return Err(crate::NxError::usage(format!(
            "{label} input exceeds 64 KiB limit"
        )));
    }
    serde_json::from_slice(&raw)
        .map_err(|_| crate::NxError::usage(format!("malformed JSON in {label} input")))
}

fn opt_bool(obj: &serde_json::Map<String, Value>, key: &str, label: &str) -> HostResult<Option<bool>> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        _ => Err(crate::NxError::usage(format!("{label}.{key} must be a boolean"))),
    }
}

fn opt_enum<'a>(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    label: &str,
    allowed: &[&'a str],
) -> HostResult<Option<&'a str>> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => allowed
            .iter()
            .copied()
            .find(|&v| v == s.as_str())
            .map(Some)
            .ok_or_else(|| crate::NxError::usage(format!("invalid value for {label}.{key}"))),
        _ => Err(crate::NxError::usage(format!("{label}.{key} must be a string"))),
    }
}

// Pure offline classifier: consumes parsed JSON values and returns a strictly sanitized
// JSON report (never echoes tokens, SSIDs, IPs, hostnames, title IDs, or raw log lines).
pub fn diagnose_lan_values(
    lan_status: &Value,
    status: Option<&Value>,
    tcp_probe: TcpProbe,
    udp_discovery: DiscoveryProbe,
) -> HostResult<Value> {
    let lan = lan_status
        .as_object()
        .ok_or_else(|| crate::NxError::usage("lan-status input must be a JSON object"))?;
    let enabled = opt_bool(lan, "enabled", "lan_status")?
        .ok_or_else(|| crate::NxError::usage("lan_status.enabled is required"))?;
    let listening = opt_bool(lan, "listening", "lan_status")?
        .ok_or_else(|| crate::NxError::usage("lan_status.listening is required"))?;
    let port = match lan.get("port") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => {
            let p = n
                .as_u64()
                .and_then(|v| u16::try_from(v).ok())
                .ok_or_else(|| crate::NxError::usage("lan_status.port must be 0..=65535"))?;
            Some(p)
        }
        _ => return Err(crate::NxError::usage("lan_status.port must be an integer")),
    };
    let has_switch_ip = match lan.get("switch_ip") {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => {
            let t = s.trim();
            !t.is_empty() && t != "0.0.0.0"
        }
        _ => return Err(crate::NxError::usage("lan_status.switch_ip must be a string or null")),
    };
    let link_state = opt_enum(
        lan,
        "link_state",
        "lan_status",
        &["down", "connecting", "connected", "unknown"],
    )?;
    let conn_type = opt_enum(
        lan,
        "connection_type",
        "lan_status",
        &["wifi", "ethernet", "none"],
    )?;
    if let Some(v) = lan.get("wifi_bars")
        && !v.is_null()
        && !v.as_u64().is_some_and(|b| b <= 3)
    {
        return Err(crate::NxError::usage("lan_status.wifi_bars must be 0..=3"));
    }
    let network_match = opt_enum(
        lan,
        "network_match",
        "lan_status",
        &["same", "different", "unknown"],
    )?;
    let is_v2 = link_state.is_some() || conn_type.is_some() || network_match.is_some();

    let mut lan_support = None;
    let mut home_state = "unknown";
    if let Some(st_val) = status {
        let st = st_val
            .as_object()
            .ok_or_else(|| crate::NxError::usage("status input must be a JSON object"))?;
        let connected = opt_bool(st, "connected", "status")?;
        lan_support = opt_bool(st, "lan_support", "status")?;
        let home_ready = opt_bool(st, "home_ready", "status")?;
        let running_tid = match st.get("running_title_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            _ => return Err(crate::NxError::usage("status.running_title_id must be a string")),
        };
        let fg = opt_enum(
            st,
            "foreground",
            "status",
            &["home_or_system_dialog", "game", "system_message", "unknown"],
        )?;
        home_state = if connected == Some(false) {
            "not_connected"
        } else if fg == Some("system_message") {
            "system_message"
        } else if fg == Some("game") || running_tid.is_some_and(|t| t != "none") {
            "game_running"
        } else if home_ready == Some(true) && running_tid == Some("none") {
            "idle_home_or_dialog"
        } else if home_ready == Some(false) {
            "not_ready"
        } else {
            "unknown"
        };
    }

    let mut evidence: Vec<&'static str> = Vec::new();
    let mut caveats: Vec<&'static str> = Vec::new();
    let mut next_steps: Vec<&'static str> = Vec::new();

    if is_v2 {
        evidence.push("lan-status includes v2 link/network telemetry (nifm).");
    } else {
        evidence.push("lan-status is v1 legacy (v0.3.3-v0.5.0); real nifm link_state and network_match are unavailable.");
    }
    if home_state == "idle_home_or_dialog" {
        caveats.push("home_ready=true / foreground=home_or_system_dialog cannot distinguish qlaunch-internal modals or lock screens; confirm clean HOME via USB screenshot before updates.");
    } else if matches!(home_state, "game_running" | "system_message" | "not_ready") {
        caveats.push("Captured status does not show idle HOME; close active games/dialogs before running unattended updates.");
    }

    let (classification, summary) = if lan_support == Some(false) {
        evidence.push("status reports lan_support=false on the running Switch module.");
        next_steps.push("Update the Switch sysmodule over USB to a LAN-capable build and reboot once.");
        (
            "lan_unsupported",
            "The running Switch module does not support Wi-Fi LAN.",
        )
    } else if !enabled {
        evidence.push("lan-status reports enabled=false.");
        next_steps.push("Run `nx-connect lan-setup <trusted_cidr>` over USB, reboot once, and re-check `nx-connect lan-status`.");
        (
            "lan_disabled",
            "Wi-Fi LAN control is disabled on the Switch (missing or disabled lan.ini).",
        )
    } else if (tcp_probe.failed() && udp_discovery == DiscoveryProbe::Ok)
        || (home_state == "not_connected" && (listening || tcp_probe == TcpProbe::Ok || udp_discovery == DiscoveryProbe::Ok))
    {
        if tcp_probe.failed() && udp_discovery == DiscoveryProbe::Ok {
            evidence.push("Captured probes conflict: direct TCP probe failed while UDP discovery/session succeeded.");
        }
        if home_state == "not_connected" {
            evidence.push("Captured status reports connected=false while LAN status/probes indicate an active listener or session.");
        }
        caveats.push("Mixed or stale captures from different sessions, hosts, or networks cannot establish a single root cause.");
        next_steps.push("Re-capture `NX_TRANSPORT=usb nx-connect status`, `NX_TRANSPORT=usb nx-connect lan-status`, TCP reachability, and `NX_TRANSPORT=lan nx-connect status` from the same host and session, then re-run `lan-diagnose`.");
        (
            "inconsistent_evidence",
            "Captured status, lan-status, and probe results contradict each other (likely from different sessions or hosts).",
        )
    } else if matches!(link_state, Some("down" | "connecting"))
        || !has_switch_ip
        || (!listening && link_state != Some("connected"))
    {
        if link_state == Some("connecting") {
            evidence.push("Switch nifm link_state is connecting (still associating or waiting for DHCP).");
        } else if link_state == Some("down") {
            evidence.push("Switch nifm link_state is down.");
        }
        if !has_switch_ip {
            evidence.push("Switch has no active IPv4 address.");
        }
        if !listening {
            evidence.push("Switch LAN listener is not active.");
        }
        next_steps.push("Wake the Switch onto HOME and confirm Wi-Fi/Ethernet is connected in System Settings -> Internet.");
        next_steps.push("Re-run `NX_TRANSPORT=usb nx-connect lan-status` until listening=true and an IPv4 address is assigned.");
        (
            "disconnected",
            "Switch network link is down, still connecting, or has no active IP address.",
        )
    } else if !listening && link_state == Some("connected") && has_switch_ip {
        evidence.push("Switch link_state is connected with an IPv4 address, but listening=false.");
        next_steps.push("Verify the Switch's current subnet is enrolled in allow_cidr (re-run `nx-connect lan-setup <subnets>` over USB if the subnet changed).");
        next_steps.push("Restart Atmosphère once so the sysmodule reloads /config/nx-connect/lan.ini.");
        (
            "listener_not_running",
            "Switch is connected to the network, but the LAN listener is not bound (often an allow_cidr mismatch or pending reboot).",
        )
    } else if network_match == Some("different") {
        evidence.push("Keyed nonce SSID match reported network_match=different.");
        caveats.push("network_match=different can indicate either different Wi-Fi networks (e.g. guest vs main SSID) or a mismatched shared token between lan.ini and lan.json.");
        next_steps.push("Confirm both the Switch and host are connected to the same non-guest Wi-Fi network.");
        next_steps.push("If both devices are already on the same SSID, re-run `nx-connect lan-setup` over USB and reboot once to re-sync the shared token.");
        (
            "different_network",
            "Switch and host appear to be on different Wi-Fi networks (or have mismatched shared tokens).",
        )
    } else if (tcp_probe == TcpProbe::Ok && udp_discovery.failed())
        || matches!(udp_discovery, DiscoveryProbe::AuthFailed | DiscoveryProbe::Forbidden)
    {
        if tcp_probe == TcpProbe::Ok {
            evidence.push("Direct TCP probe to the Switch LAN port succeeded, proving IP reachability and an active listener.");
        } else {
            evidence.push("HTTP 401/403 response implies TCP reached the Switch LAN listener.");
        }
        match udp_discovery {
            DiscoveryProbe::Timeout => {
                evidence.push("UDP discovery timed out despite TCP reachability.");
                next_steps.push("Set the Switch IP as a unicast discovery hint with `nx-connect lan-host <switch_ip>` (bypasses broadcast filtering).");
                next_steps.push("Check host firewall rules for incoming UDP replies on the NX Connect LAN port.");
                next_steps.push("Confirm the host IP is inside Switch allow_cidr and that lan.json matches lan.ini (re-run `lan-setup` over USB if unsure).");
            }
            DiscoveryProbe::AuthFailed => {
                evidence.push("LAN session handshake returned 401 Unauthorized.");
                next_steps.push("Re-run `nx-connect lan-setup <subnets>` over USB and reboot once to re-sync the shared token.");
            }
            DiscoveryProbe::Forbidden => {
                evidence.push("LAN session handshake returned 403 Forbidden (host IP outside Switch allow_cidr).");
                next_steps.push("Re-run `nx-connect lan-setup <subnets>` over USB including the host's current RFC1918 subnet, then reboot once.");
            }
            DiscoveryProbe::Ok | DiscoveryProbe::Unknown => {}
        }
        (
            "discovery_failed_after_tcp_ok",
            "Switch is reachable over TCP, but LAN discovery or authentication failed.",
        )
    } else if udp_discovery == DiscoveryProbe::Ok && !tcp_probe.failed() {
        evidence.push("LAN discovery/session check succeeded.");
        if tcp_probe == TcpProbe::Ok {
            evidence.push("Direct TCP probe also succeeded.");
        }
        if !is_v2 {
            caveats.push("Running on legacy v1 lan-status: real link_state and network_match are unavailable if Wi-Fi drops later.");
        }
        if matches!(home_state, "game_running" | "system_message" | "not_ready") {
            next_steps.push("LAN transport is reachable, but close active games/dialogs and confirm idle HOME before running updates or write checks.");
        } else {
            next_steps.push("LAN transport is verified reachable; proceed with read-only status or hardware checks as needed.");
        }
        ("healthy", "Captured LAN status and probe results are healthy.")
    } else if !is_v2 && tcp_probe != TcpProbe::Ok {
        if tcp_probe.failed() {
            evidence.push("Direct TCP probe failed against a legacy v1 lan-status report.");
        }
        if udp_discovery == DiscoveryProbe::Timeout {
            evidence.push("UDP discovery/session timed out against a legacy v1 lan-status report.");
        }
        if !tcp_probe.failed() && udp_discovery == DiscoveryProbe::Unknown {
            evidence.push("No TCP or UDP discovery probe result was supplied alongside legacy v1 lan-status.");
        }
        if tcp_probe.failed() || udp_discovery == DiscoveryProbe::Timeout {
            caveats.push("Do not assume router/AP client isolation from reachability alone: v1 lan-status cannot rule out a down/stale Wi-Fi link, a different SSID, or host-local firewall/routing.");
        }
        next_steps.push("Check the Switch's active Wi-Fi connection and SSID in System Settings -> Internet.");
        if tcp_probe == TcpProbe::Unknown {
            next_steps.push("Run a read-only TCP reachability probe from the host to the Switch LAN port to separate IP unreachability from UDP discovery blocking.");
        }
        next_steps.push("Update the Switch module over USB to v2 lan-status for real nifm link_state and keyed SSID matching before changing router settings.");
        (
            "legacy_unknown_link",
            "Legacy v1 lan-status reports listening=true, but real Wi-Fi link state and network match are unknown.",
        )
    } else if tcp_probe.failed() {
        evidence.push("Switch reports v2 link_state=connected and listening=true, yet the direct TCP probe failed.");
        if udp_discovery == DiscoveryProbe::Timeout {
            evidence.push("UDP discovery/session also timed out.");
        }
        if network_match == Some("unknown") {
            caveats.push("network_match is unknown (e.g. wired host, non-Linux host, or no local token), so Switch and host could still be on different SSIDs or VLANs.");
        }
        caveats.push("TCP reachability failure alone does not prove AP/client isolation; host VPN/firewall/routing, VLAN/guest-network separation, or Switch Wi-Fi sleep can produce the same symptom.");
        next_steps.push("Confirm Switch and host are on the same non-guest network/VLAN and check host VPN, firewall, and IPv4 route to the Switch's subnet.");
        next_steps.push("Test TCP reachability from a second device on the same LAN to separate host-local routing/firewall issues from network-level blocking.");
        next_steps.push("Only check router guest-network or wireless client-isolation settings after confirming both devices share the same SSID/subnet and pass host-local checks.");
        (
            "unreachable_despite_listener",
            "Switch reports a live connected link and active LAN listener, but direct TCP from the host failed.",
        )
    } else if udp_discovery == DiscoveryProbe::Timeout {
        evidence.push("Switch reports v2 link_state=connected and listening=true, and UDP discovery timed out while direct TCP reachability was not tested.");
        caveats.push("Without a direct TCP probe, UDP discovery timeout cannot separate IP/routing unreachability from UDP broadcast filtering or token/allow_cidr mismatch.");
        next_steps.push("Test direct TCP reachability to the Switch LAN port from the host (read-only, no update).");
        next_steps.push("If TCP succeeds, set `nx-connect lan-host <switch_ip>` and verify host firewall UDP rules and allow_cidr/token sync.");
        (
            "discovery_failed_tcp_untested",
            "UDP discovery timed out on a connected v2 Switch, and direct TCP reachability has not been checked yet.",
        )
    } else {
        if tcp_probe == TcpProbe::Ok {
            evidence.push("Direct TCP probe succeeded; UDP discovery/session result was not supplied.");
            next_steps.push("Run `NX_TRANSPORT=lan nx-connect status` to verify UDP discovery and Bearer authentication.");
        } else {
            evidence.push("Switch reports v2 link_state=connected and listening=true; no host probe result was supplied.");
            next_steps.push("Verify direct TCP reachability to the Switch LAN port, then run `NX_TRANSPORT=lan nx-connect status` before any module update.");
        }
        (
            "ready_for_probe",
            "Switch-side v2 lan-status looks healthy, but host-to-Switch reachability/discovery has not been checked yet.",
        )
    };

    Ok(json!({
        "classification": classification,
        "summary": summary,
        "observed": {
            "lan_info_version": if is_v2 { "v2" } else { "v1_legacy" },
            "lan_enabled": enabled,
            "listening": listening,
            "link_state": link_state.unwrap_or("unknown"),
            "connection_type": conn_type.unwrap_or("unknown"),
            "network_match": network_match.unwrap_or("unknown"),
            "has_switch_ip": has_switch_ip,
            "port": port,
            "tcp_probe": tcp_probe.as_str(),
            "udp_discovery": udp_discovery.as_str(),
            "home_state": home_state,
        },
        "evidence": evidence,
        "caveats": caveats,
        "next_steps": next_steps,
    }))
}

pub fn lan_diagnose(
    lan_status_path: Option<&str>,
    status_path: Option<&str>,
    bundle_path: Option<&str>,
    tcp_override: Option<TcpProbe>,
    discovery_override: Option<DiscoveryProbe>,
) -> HostResult<Value> {
    if let Some(bpath) = bundle_path {
        let bundle = read_limited_json(bpath, "bundle")?;
        let obj = bundle
            .as_object()
            .ok_or_else(|| crate::NxError::usage("bundle input must be a JSON object"))?;
        let lan_val = obj
            .get("lan_status")
            .ok_or_else(|| crate::NxError::usage("bundle.lan_status is required"))?;
        let st_val = obj.get("status").filter(|v| !v.is_null());
        let tcp = match tcp_override {
            Some(v) => v,
            None => match obj.get("tcp_probe") {
                None | Some(Value::Null) => TcpProbe::Unknown,
                Some(Value::String(s)) => TcpProbe::parse(s)?,
                _ => return Err(crate::NxError::usage("bundle.tcp_probe must be a string")),
            },
        };
        let disc = match discovery_override {
            Some(v) => v,
            None => match obj.get("udp_discovery") {
                None | Some(Value::Null) => DiscoveryProbe::Unknown,
                Some(Value::String(s)) => DiscoveryProbe::parse(s)?,
                _ => return Err(crate::NxError::usage("bundle.udp_discovery must be a string")),
            },
        };
        return diagnose_lan_values(lan_val, st_val, tcp, disc);
    }
    let lpath = lan_status_path
        .ok_or_else(|| crate::NxError::usage("lan-diagnose requires --lan-status FILE or --bundle FILE"))?;
    let lan_val = read_limited_json(lpath, "lan-status")?;
    let st_val = match status_path {
        Some(p) => Some(read_limited_json(p, "status")?),
        None => None,
    };
    diagnose_lan_values(
        &lan_val,
        st_val.as_ref(),
        tcp_override.unwrap_or(TcpProbe::Unknown),
        discovery_override.unwrap_or(DiscoveryProbe::Unknown),
    )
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

    #[test]
    fn lan_diagnose_classifies_v050_and_v2_fixtures_without_leaking_secrets() {
        let v050_status = json!({
            "connected": true, "transport": "usb", "lan_support": true,
            "home_ready": true, "running_title_id": "none",
            "foreground": "home_or_system_dialog"
        });
        let v050_lan = json!({
            "transport": "usb", "enabled": true, "listening": true, "port": 7331,
            "switch_ip": "192.168.77.88", "host_configured": "192.168.77.88:7331",
            "trusted_subnets": ["192.168.77.0/24"],
            "token": "SUPER-SECRET-TOKEN-9999",
            "ssid": "SecretHomeSSID",
            "raw_log": "Authorization: Bearer LEAKME"
        });

        // 1. v0.5.0 legacy + unreachable TCP -> legacy_unknown_link (never leaks secrets/IP/SSID).
        let r_leg = diagnose_lan_values(&v050_lan, Some(&v050_status), TcpProbe::Unreachable, DiscoveryProbe::Unknown).unwrap();
        assert_eq!(r_leg["classification"], "legacy_unknown_link");
        assert_eq!(r_leg["observed"]["lan_info_version"], "v1_legacy");
        assert_eq!(r_leg["observed"]["home_state"], "idle_home_or_dialog");
        let dump = r_leg.to_string();
        for secret in ["SUPER-SECRET-TOKEN-9999", "SecretHomeSSID", "192.168.77.88", "LEAKME"] {
            assert!(!dump.contains(secret), "leaked {secret} in diagnose output: {dump}");
        }

        // 2. v2 disconnected (down & connecting) + listener_not_running + lan_disabled + lan_unsupported.
        let v2_down = json!({
            "enabled": true, "listening": false, "port": 7331, "switch_ip": null,
            "link_state": "down", "connection_type": "none", "network_match": "unknown"
        });
        assert_eq!(diagnose_lan_values(&v2_down, None, TcpProbe::Unknown, DiscoveryProbe::Unknown).unwrap()["classification"], "disconnected");

        let v2_conn = json!({
            "enabled": true, "listening": false, "port": 7331, "switch_ip": null,
            "link_state": "connecting", "connection_type": "wifi", "network_match": "unknown"
        });
        assert_eq!(diagnose_lan_values(&v2_conn, None, TcpProbe::Unknown, DiscoveryProbe::Unknown).unwrap()["classification"], "disconnected");

        let v2_nobind = json!({
            "enabled": true, "listening": false, "port": 7331, "switch_ip": "192.168.1.50",
            "link_state": "connected", "connection_type": "wifi", "network_match": "same"
        });
        assert_eq!(diagnose_lan_values(&v2_nobind, None, TcpProbe::Unknown, DiscoveryProbe::Unknown).unwrap()["classification"], "listener_not_running");

        let v2_off = json!({"enabled": false, "listening": false, "port": 7331, "switch_ip": null});
        assert_eq!(diagnose_lan_values(&v2_off, None, TcpProbe::Unknown, DiscoveryProbe::Unknown).unwrap()["classification"], "lan_disabled");

        let st_old = json!({"connected": true, "lan_support": false});
        assert_eq!(diagnose_lan_values(&v2_off, Some(&st_old), TcpProbe::Unknown, DiscoveryProbe::Unknown).unwrap()["classification"], "lan_unsupported");

        // 3. v2 different_network.
        let v2_diff = json!({
            "enabled": true, "listening": true, "port": 7331, "switch_ip": "192.168.1.50",
            "link_state": "connected", "connection_type": "wifi", "wifi_bars": 3, "network_match": "different"
        });
        assert_eq!(diagnose_lan_values(&v2_diff, Some(&v050_status), TcpProbe::Unreachable, DiscoveryProbe::Unknown).unwrap()["classification"], "different_network");

        // 4. v2 unreachable_despite_listener: must NOT claim AP isolation is proven from reachability alone.
        let v2_ok = json!({
            "enabled": true, "listening": true, "port": 7331, "switch_ip": "192.168.1.50",
            "link_state": "connected", "connection_type": "wifi", "wifi_bars": 3, "network_match": "same"
        });
        let r_unreach = diagnose_lan_values(&v2_ok, Some(&v050_status), TcpProbe::Unreachable, DiscoveryProbe::Unknown).unwrap();
        assert_eq!(r_unreach["classification"], "unreachable_despite_listener");
        let caveats_txt = r_unreach["caveats"].to_string().to_lowercase();
        assert!(caveats_txt.contains("does not prove ap/client isolation"));

        // 5. discovery_failed_after_tcp_ok (timeout, 401, 403) + mixed/partial evidence + healthy + ready_for_probe.
        for d in [DiscoveryProbe::Timeout, DiscoveryProbe::AuthFailed, DiscoveryProbe::Forbidden] {
            let r_disc = diagnose_lan_values(&v2_ok, Some(&v050_status), TcpProbe::Ok, d).unwrap();
            assert_eq!(r_disc["classification"], "discovery_failed_after_tcp_ok");
        }
        // 401/403 without explicit --tcp still classifies as discovery_failed_after_tcp_ok (HTTP implies TCP ok).
        assert_eq!(
            diagnose_lan_values(&v2_ok, Some(&v050_status), TcpProbe::Unknown, DiscoveryProbe::AuthFailed).unwrap()["classification"],
            "discovery_failed_after_tcp_ok"
        );
        // UDP timeout without TCP probe on v2 -> discovery_failed_tcp_untested (never ready_for_probe!).
        assert_eq!(
            diagnose_lan_values(&v2_ok, Some(&v050_status), TcpProbe::Unknown, DiscoveryProbe::Timeout).unwrap()["classification"],
            "discovery_failed_tcp_untested"
        );
        // Contradictory probes (TCP failed + discovery ok) or connected=false + active listener -> inconsistent_evidence.
        assert_eq!(
            diagnose_lan_values(&v2_ok, Some(&v050_status), TcpProbe::Unreachable, DiscoveryProbe::Ok).unwrap()["classification"],
            "inconsistent_evidence"
        );
        let st_disc = json!({"connected": false, "lan_support": true});
        assert_eq!(
            diagnose_lan_values(&v2_ok, Some(&st_disc), TcpProbe::Ok, DiscoveryProbe::Ok).unwrap()["classification"],
            "inconsistent_evidence"
        );
        // Jan 1 failure reconstruction: v0.5.0 listener + TCP unreachable + discovery timeout -> legacy_unknown_link mentioning both probes.
        let r_jan1 = diagnose_lan_values(&v050_lan, Some(&v050_status), TcpProbe::Unreachable, DiscoveryProbe::Timeout).unwrap();
        assert_eq!(r_jan1["classification"], "legacy_unknown_link");
        let ev_jan1 = r_jan1["evidence"].to_string();
        assert!(ev_jan1.contains("Direct TCP probe failed") && ev_jan1.contains("UDP discovery/session timed out"));
        // Successful legacy Wi-Fi case: healthy + v1 caveat, and non-idle HOME avoids contradictory next_steps.
        let r_leg_ok = diagnose_lan_values(&v050_lan, Some(&v050_status), TcpProbe::Ok, DiscoveryProbe::Ok).unwrap();
        assert_eq!(r_leg_ok["classification"], "healthy");
        assert!(r_leg_ok["caveats"].to_string().contains("legacy v1"));
        let st_game = json!({"connected": true, "lan_support": true, "home_ready": true, "running_title_id": "0100cd801ce5e000", "foreground": "game"});
        let r_game_ok = diagnose_lan_values(&v2_ok, Some(&st_game), TcpProbe::Ok, DiscoveryProbe::Ok).unwrap();
        assert_eq!(r_game_ok["classification"], "healthy");
        assert!(r_game_ok["next_steps"].to_string().contains("close active games/dialogs"));

        assert_eq!(diagnose_lan_values(&v2_ok, Some(&v050_status), TcpProbe::Ok, DiscoveryProbe::Ok).unwrap()["classification"], "healthy");
        assert_eq!(diagnose_lan_values(&v2_ok, Some(&v050_status), TcpProbe::Unknown, DiscoveryProbe::Unknown).unwrap()["classification"], "ready_for_probe");

        // 6. Malformed inputs return ExitKind::Usage (exit 2) without echoing raw data.
        for bad in [
            json!("not-an-object"),
            json!({"enabled": true}),
            json!({"enabled": "yes", "listening": true}),
            json!({"enabled": true, "listening": true, "port": "7331"}),
            json!({"enabled": true, "listening": true, "switch_ip": 12345}),
            json!({"enabled": true, "listening": true, "link_state": "bogus"}),
            json!({"enabled": true, "listening": true, "wifi_bars": 9}),
            json!({"enabled": true, "listening": true, "network_match": "maybe"}),
        ] {
            let err = diagnose_lan_values(&bad, None, TcpProbe::Unknown, DiscoveryProbe::Unknown).unwrap_err();
            assert_eq!(crate::classify_error(&*err), crate::ExitKind::Usage);
        }
        let bad_st = json!({"connected": "yes"});
        let err = diagnose_lan_values(&v2_ok, Some(&bad_st), TcpProbe::Unknown, DiscoveryProbe::Unknown).unwrap_err();
        assert_eq!(crate::classify_error(&*err), crate::ExitKind::Usage);

        // 7. Oversized / malformed JSON files rejected with ExitKind::Usage (no raw content echoed).
        let mut f_bad = NamedTempFile::new().unwrap();
        f_bad.write_all(b"{SECRET_RAW_LINE_DO_NOT_ECHO").unwrap();
        let err = lan_diagnose(Some(f_bad.path().to_str().unwrap()), None, None, None, None).unwrap_err();
        assert_eq!(crate::classify_error(&*err), crate::ExitKind::Usage);
        assert!(!err.to_string().contains("SECRET_RAW_LINE_DO_NOT_ECHO"));

        let mut f_big = NamedTempFile::new().unwrap();
        f_big.write_all(&vec![b' '; 70_000]).unwrap();
        let err = lan_diagnose(Some(f_big.path().to_str().unwrap()), None, None, None, None).unwrap_err();
        assert_eq!(crate::classify_error(&*err), crate::ExitKind::Usage);
    }
}
