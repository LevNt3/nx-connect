use crate::{
    HostResult,
    files::{Action, Transfer},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream},
    path::PathBuf,
    time::Duration,
};
use tempfile::NamedTempFile;

const LAN_INFO: u8 = 24;
const DEFAULT_PORT: u16 = 7331;

#[derive(Debug, Clone, Serialize, Deserialize)]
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

pub fn validate_rfc1918_cidr(cidr: &str) -> HostResult<String> {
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
    Ok(format!("{}/{prefix}", Ipv4Addr::from(net)))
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

pub fn load_config() -> Option<(Ipv4Addr, u16, String)> {
    if let (Ok(host), Ok(token)) = (std::env::var("NX_LAN_HOST"), std::env::var("NX_LAN_TOKEN")) {
        if token.len() >= 16 {
            if let Ok((ip, port)) = parse_host_port(&host, DEFAULT_PORT) {
                return Some((ip, port, token));
            }
        }
    }
    let path = config_path().ok()?;
    let cfg: LanConfig = serde_json::from_str(&fs::read_to_string(path).ok()?).ok()?;
    let host = cfg.host?;
    if cfg.token.len() < 16 {
        return None;
    }
    let (ip, port) = parse_host_port(&host, cfg.port).ok()?;
    Some((ip, port, cfg.token))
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
        let head = std::str::from_utf8(&resp)?;
        let status_line = head.lines().next().unwrap_or("");
        if status_line.contains(" 401 ") {
            return Err("LAN authentication failed (invalid shared token)".into());
        }
        if status_line.contains(" 403 ") {
            return Err("LAN access denied (host IP outside configured allow_cidr)".into());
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

    pub(crate) fn exchange(&self, req: &[u8], reply: &mut [u8], timeout: Duration) -> HostResult<usize> {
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
        return Err("update NX Connect to Phase 4 for LAN support".into());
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
    let configured = load_config().map(|(h, p, _)| format!("{h}:{p}"));
    Ok(json!({
        "transport": tx.usb.transport_name(),
        "enabled": enabled,
        "listening": listening,
        "port": port,
        "switch_ip": ip,
        "host_configured": configured,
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
    let clean_cidr = validate_rfc1918_cidr(cidr)?;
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
    let info = query_lan_info(&mut tx)?;
    let switch_ip = host_override.or_else(|| info["switch_ip"].as_str().map(str::to_string));

    let token = random_hex_token()?;
    let ini = format!("enabled=1\nport={port}\ntoken={token}\nallow_cidr={clean_cidr}\n");
    let mut tmp = NamedTempFile::new()?;
    tmp.write_all(ini.as_bytes())?;
    tmp.as_file().sync_all()?;

    // Ensure /config/nx-connect exists and replace any prior lan.ini cleanly.
    let _ = tx.control(Action::Mkdir as u8, 0, b"/config");
    let _ = tx.control(Action::Mkdir as u8, 0, b"/config/nx-connect");
    let _ = tx.control(Action::Remove as u8, 0, b"/config/nx-connect/lan.ini");
    tx.copy("/config/nx-connect/lan.ini", tmp.reopen()?, true, ini.len() as u64)?;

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
        assert_eq!(validate_rfc1918_cidr("192.168.1.42/24").unwrap(), "192.168.1.0/24");
        assert_eq!(validate_rfc1918_cidr("10.0.0.1/8").unwrap(), "10.0.0.0/8");
        assert_eq!(validate_rfc1918_cidr("172.16.5.0/24").unwrap(), "172.16.5.0/24");
        assert!(validate_rfc1918_cidr("8.8.8.0/24").is_err());
        assert!(validate_rfc1918_cidr("172.32.0.0/24").is_err());
        assert!(validate_rfc1918_cidr("192.168.0.0/15").is_err()); // spills outside 192.168/16
        assert!(parse_host_port("1.1.1.1:7331", 7331).is_err());
        assert!(parse_host_port("example.com:7331", 7331).is_err());
        assert!(parse_host_port("192.168.1.50:80", 7331).is_err());
        assert_eq!(
            parse_host_port("192.168.1.50:7331", 7331).unwrap(),
            (Ipv4Addr::new(192, 168, 1, 50), 7331)
        );
    }

    #[test]
    fn lan_session_auth_and_framed_status_roundtrip() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = "0123456789abcdef0123456789abcdef";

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

        let link = LanLink::connect(Ipv4Addr::LOCALHOST, port, token).unwrap();
        let req = *b"NXSTAT01test1234";
        let mut rep = [0u8; 64];
        let n = link.exchange(&req, &mut rep, Duration::from_secs(2)).unwrap();
        assert_eq!(n, 24);
        assert_eq!(&rep[..16], &req);
        assert_eq!(rep[20], 99);
        assert_eq!(rep[23], 5);
        server.join().unwrap();
    }
}
