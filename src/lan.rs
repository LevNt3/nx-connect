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

fn discover(cfg: &LanConfig) -> HostResult<Ipv4Addr> {
    let mut probe = *b"NXFIND01................";
    getrandom::fill(&mut probe[8..]).map_err(|e| format!("OS random generator failed: {e}"))?;
    let hint = cfg.host.as_ref().and_then(|s| s.parse::<Ipv4Addr>().ok());
    for subnet in profiles(&cfg.allow_cidr)? {
        // UDP connect selects a local route without transmitting the token or a packet.
        let route = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        route.set_broadcast(true)?;
        if route.connect((subnet.broadcast(), cfg.port)).is_err() {
            continue;
        }
        let SocketAddr::V4(local) = route.local_addr()? else {
            continue;
        };
        if !subnet.contains(*local.ip()) {
            continue;
        }
        let sock = UdpSocket::bind((*local.ip(), 0))?;
        sock.set_broadcast(true)?;
        sock.set_ttl(1)?;
        for _ in 0..2 {
            if let Some(ip) = hint.filter(|ip| subnet.contains(*ip)) {
                let _ = sock.send_to(&probe, (ip, cfg.port));
            }
            if sock
                .send_to(&probe, (subnet.broadcast(), cfg.port))
                .is_err()
                && !hint.is_some_and(|ip| subnet.contains(ip))
            {
                break;
            }
            let deadline = Instant::now() + Duration::from_millis(650);
            let mut reply = [0; 33];
            while let Some(left) = deadline.checked_duration_since(Instant::now()) {
                sock.set_read_timeout(Some(left.max(Duration::from_millis(1))))?;
                match sock.recv_from(&mut reply) {
                    Ok((32, SocketAddr::V4(peer)))
                        if peer.port() == cfg.port && subnet.contains(*peer.ip()) =>
                    {
                        if valid_reply(&cfg.token, &probe, *peer.ip(), &reply[..32]) {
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
                    Err(e) => return Err(e.into()),
                }
            }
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
    if cfg.port < 1024 || cfg.token.len() < 16 || cfg.token.contains(['\r', '\n']) {
        return Err("invalid LAN configuration".into());
    }
    Ok(cfg)
}

pub(crate) fn connect() -> HostResult<LanLink> {
    if let (Ok(host), Ok(token)) = (std::env::var("NX_LAN_HOST"), std::env::var("NX_LAN_TOKEN")) {
        let (ip, port) = parse_host_port(&host, DEFAULT_PORT)?;
        if token.len() < 16 || token.contains(['\r', '\n']) {
            return Err("invalid LAN token".into());
        }
        return LanLink::connect(ip, port, &token);
    }
    let cfg = config()?;
    LanLink::connect(discover(&cfg)?, cfg.port, &cfg.token)
}

fn save_config(cfg: &LanConfig) -> HostResult<PathBuf> {
    let path = config_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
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

impl LanLink {
    pub(crate) fn connect(ip: Ipv4Addr, port: u16, token: &str) -> HostResult<Self> {
        if !is_allowed_host_ip(ip) {
            return Err(format!("refusing LAN connection to non-private IP {ip}").into());
        }
        let addr = SocketAddr::V4(SocketAddrV4::new(ip, port));
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(1500))?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;

        let req = format!(
            "POST /session HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes())?;

        let mut resp = Vec::with_capacity(256);
        let mut byte = [0u8; 1];
        while resp.len() < 1024 {
            stream.read_exact(&mut byte)?;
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
        if !status_line.starts_with("HTTP/1.1 200") {
            return Err(format!("unexpected LAN handshake response: {status_line:?}").into());
        }
        Ok(Self { stream, addr })
    }

    pub(crate) fn send(&self, bytes: &[u8], timeout: Duration) -> HostResult<()> {
        let mut s = &self.stream;
        self.stream.set_write_timeout(Some(timeout))?;
        s.write_all(bytes)?;
        Ok(())
    }

    pub(crate) fn recv_exact(&self, bytes: &mut [u8], timeout: Duration) -> HostResult<()> {
        let mut s = &self.stream;
        self.stream.set_read_timeout(Some(timeout))?;
        s.read_exact(bytes)?;
        Ok(())
    }

    pub(crate) fn exchange(
        &self,
        req: &[u8],
        reply: &mut [u8],
        timeout: Duration,
    ) -> HostResult<usize> {
        let len = u32::try_from(req.len())?;
        self.send(&len.to_le_bytes(), timeout)?;
        self.send(req, timeout)?;
        let mut rlen_buf = [0u8; 4];
        self.recv_exact(&mut rlen_buf, timeout)?;
        let rlen = u32::from_le_bytes(rlen_buf) as usize;
        if rlen == 0 || rlen > reply.len() {
            return Err("invalid LAN reply frame size".into());
        }
        self.recv_exact(&mut reply[..rlen], timeout)?;
        Ok(rlen)
    }
}

fn query_lan_info(tx: &mut Transfer) -> HostResult<Value> {
    if tx.usb.status()?["lan_support"] != true {
        return Err("update NX Connect on the Switch for Wi-Fi support".into());
    }
    let body = tx.control(LAN_INFO, 0, &[])?;
    if body.len() != 8 {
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
    let cfg = config().ok();
    let configured = cfg
        .as_ref()
        .and_then(|c| c.host.as_ref().map(|h| format!("{h}:{}", c.port)));
    Ok(json!({
        "transport": tx.usb.transport_name(),
        "enabled": enabled,
        "listening": listening,
        "port": port,
        "switch_ip": ip,
        "host_configured": configured,
        "trusted_subnets": cfg.map(|c| c.allow_cidr.split(',').map(str::to_string).collect::<Vec<_>>()),
    }))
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
        return Err("run lan-setup while connected over USB".into());
    }
    if tx.usb.status()?["lan_discovery"] != true {
        return Err("update the Switch module over USB before configuring discovery".into());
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

pub fn lan_set_host(spec: &str) -> HostResult<Value> {
    let path = config_path()?;
    let mut cfg: LanConfig = serde_json::from_str(&fs::read_to_string(&path)?)?;
    let (ip, port) = parse_host_port(spec, cfg.port)?;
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
}
