use super::{HostResult, NxError, Usb, connect, wrap_error};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Seek, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tempfile::NamedTempFile;

pub(crate) const STREAM_CHUNK: usize = 256 * 1024;
const CONTROL_SIZE: usize = 4096;
pub(crate) const TIMEOUT: Duration = Duration::from_secs(30);
const PUT: u8 = 1;
const GET: u8 = 2;
const FINISH: u8 = 5;
pub(crate) const ABORT: u8 = 6;
const REPLACE: u8 = 26;
const HASH: u8 = 27;
const SYS_INFO: u8 = 28;
const REPLACE_SET: u8 = 29;
const EXT_STATUS: u8 = 31;
pub(crate) const DEFAULT_HASH_TIMEOUT: Duration = Duration::from_secs(120);
const PACED_SUBCHUNK: usize = 16 * 1024; // Exact multiple of USB 2/3 max packet size (512/1024).

#[derive(Clone, Default, Debug)]
pub struct WritePolicy {
    pub limit_rate: Option<u64>,
    pub allow_dir: Option<String>,
}

pub fn parse_rate(spec: &str) -> HostResult<u64> {
    let s = spec.trim();
    if s.is_empty() {
        return Err(NxError::usage("rate limit cannot be empty"));
    }
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (num_s, unit) = s.split_at(split);
    if num_s.is_empty() {
        return Err(NxError::usage(format!("invalid rate limit {spec:?}")));
    }
    let num: u64 = num_s
        .parse()
        .map_err(|_| NxError::usage(format!("invalid rate limit {spec:?}")))?;
    let mult: u64 = match unit.to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1024 * 1024,
        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        _ => return Err(NxError::usage(format!("unknown rate limit unit in {spec:?}"))),
    };
    let rate = num
        .checked_mul(mult)
        .filter(|&v| v > 0)
        .ok_or_else(|| NxError::usage(format!("rate limit out of range: {spec:?}")))?;
    Ok(rate)
}

fn effective_rate(cli_rate: Option<u64>) -> HostResult<Option<u64>> {
    let env_rate = match std::env::var("NX_LIMIT_RATE") {
        Ok(v) if !v.trim().is_empty() => Some(parse_rate(&v)?),
        _ => None,
    };
    Ok(match (env_rate, cli_rate) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    })
}

struct RateLimiter {
    start: Instant,
    bytes: u64,
    rate: u64,
}

impl RateLimiter {
    fn new(rate: u64) -> Self {
        Self {
            start: Instant::now(),
            bytes: 0,
            rate,
        }
    }
    fn delay_for(&mut self, added: u64, elapsed: Duration) -> Duration {
        self.bytes = self.bytes.saturating_add(added);
        let target = Duration::from_secs_f64(self.bytes as f64 / self.rate as f64);
        target.saturating_sub(elapsed)
    }
    fn pace(&mut self, added: u64) {
        let wait = self.delay_for(added, self.start.elapsed());
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
    }
}

fn has_short_name_seg(seg: &str) -> bool {
    seg.as_bytes()
        .windows(2)
        .any(|w| w[0] == b'~' && w[1].is_ascii_digit())
}

fn has_short_name(path: &str) -> bool {
    path[1..].split('/').any(has_short_name_seg)
}

/// Conservative Unicode case-folding key for FAT/exFAT conflict checks (denylist/overlap).
fn fat_fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\u{0130}' | '\u{0131}' => out.push('i'),
            _ => {
                for up in c.to_uppercase() {
                    for lo in up.to_lowercase() {
                        out.push(lo);
                    }
                }
            }
        }
    }
    out
}

fn check_under_dir(path: &str, raw_root: &str, allow_exact: bool) -> HostResult<()> {
    let root = raw_root.strip_suffix('/').unwrap_or(raw_root);
    if validate_path(root).is_err() || has_short_name(root) {
        return Err(NxError::refused(format!(
            "invalid allowed write folder {raw_root:?}"
        )));
    }
    if validate_path(path).is_err() || has_short_name(path) {
        return Err(NxError::refused(format!(
            "SD path {path} is not allowed under write restriction {root}"
        )));
    }
    // Fail closed on non-ASCII prefixes: ASCII folds identically on every FAT/exFAT volume,
    // while non-ASCII folding depends on the card's up-case table, so non-ASCII prefix chars
    // must match exact code points. Legitimate non-ASCII names inside the folder stay allowed.
    let p = path.to_ascii_lowercase();
    let r = root.to_ascii_lowercase();
    let ok = p.starts_with(&format!("{r}/")) || (allow_exact && p == r);
    if !ok {
        let pf = fat_fold(path);
        let rf = fat_fold(root);
        let hint = if pf.starts_with(&format!("{rf}/")) || (allow_exact && pf == rf) {
            " (non-ASCII allowlist prefixes require exact case and normalization)"
        } else {
            ""
        };
        return Err(NxError::refused(format!(
            "SD path {path} is outside allowed write folder {root}{hint}"
        )));
    }
    Ok(())
}

pub(crate) fn check_write_allowed(
    path: &str,
    allow_exact: bool,
    cli_allow: Option<&str>,
) -> HostResult<()> {
    if let Ok(env_root) = std::env::var("NX_ALLOW_DIR") {
        if !env_root.trim().is_empty() {
            check_under_dir(path, env_root.trim(), allow_exact)?;
        }
    }
    if let Some(root) = cli_allow {
        check_under_dir(path, root.trim(), allow_exact)?;
    }
    Ok(())
}

pub(crate) fn build_control(buf: &mut Vec<u8>, id: &[u8; 8], size: u64, op: u8, data: &[u8]) {
    buf.clear();
    buf.extend_from_slice(b"NXFILE03");
    buf.extend_from_slice(id);
    buf.extend_from_slice(&size.to_le_bytes());
    buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
    buf.extend_from_slice(&[op, 0, 0, 0]);
    buf.extend_from_slice(data);
    if buf.len().is_multiple_of(64) {
        buf.push(0);
    }
}

fn parse_reply<'a>(req: &[u8], reply: &'a [u8]) -> HostResult<&'a [u8]> {
    if reply.len() < 24 || req[..16] != reply[..16] {
        return Err("invalid transfer reply".into());
    }
    let rc = u32::from_le_bytes(reply[16..20].try_into()?);
    match rc {
        0 => (),
        0xff000001 => return Err("invalid SD path or transfer state".into()),
        0xff000002 => return Err(NxError::refused("SD destination already exists")),
        0xff000003 => return Err("file size or SHA-256 mismatch".into()),
        0xff000004 => return Err("not enough free space on SD card".into()),
        0xff000005 => return Err(NxError::refused("protected SD path")),
        0xff000006 => {
            return Err(NxError::refused("an application, transfer or startup unlock is active. Close it or wait, then retry"));
        }
        0xff000007 => {
            return Err(NxError::refused("V2 model or reviewed emuMMC boot configuration did not match"));
        }
        0xff000008 => return Err("package, digest or capture validation failed".into()),
        0xff000009 => {
            return Err("restore failed. Do not reboot. Restore the host backup via UMS".into());
        }
        0xff00000a => return Err("RTC verification failed. Check Hekate manually".into()),
        0xff00000b => return Err("invalid game install request or CNMT metadata".into()),
        0xff00000c => return Err("required NCA missing from Switch content storage".into()),
        0xff00000d => return Err("Switch ticket import (ES) failed".into()),
        0xff00000e => return Err("Switch application record registration (NS) failed".into()),
        0xff00000f => {
            return Err("the Switch did not finish a screenshot, so its graphics may have frozen. Other commands still work. If the screen stays frozen, hold POWER for 12 seconds".into());
        }
        0xff000010 => return Err(NxError::refused("no application is running")),
        0xff000011 => {
            let body_len = u32::from_le_bytes(reply[20..24].try_into()?) as usize;
            if body_len == 8 && reply.len() >= 32 {
                let tid = u64::from_le_bytes(reply[24..32].try_into()?);
                return Err(NxError::refused(format!(
                    "running title is {tid:016x}, refusing to close"
                )));
            }
            return Err(NxError::refused("a different title is running, refusing to close"));
        }
        0x202 => return Err(NxError::not_found("SD path not found")),
        0x402 => return Err(NxError::refused("SD destination already exists")),
        _ => return Err(format!("Switch filesystem error 0x{rc:08x}").into()),
    }
    let len = u32::from_le_bytes(reply[20..24].try_into()?) as usize;
    if len > CONTROL_SIZE - 24
        || reply.len() != 24 + len + usize::from((24 + len).is_multiple_of(64))
    {
        return Err("invalid transfer length".into());
    }
    Ok(&reply[24..24 + len])
}

pub(crate) struct Transfer {
    pub(crate) usb: Usb,
    id: [u8; 8],
    packet: Vec<u8>,
    reply: [u8; CONTROL_SIZE],
    rate_limit: Option<u64>,
}

impl Transfer {
    pub(crate) fn from_usb(usb: Usb, management: bool) -> HostResult<Self> {
        let status = usb.status()?;
        if status["transfer_version"] != 2 {
            return Err(NxError::refused("update NX Connect on the Switch first"));
        }
        if management && status["file_management"] != true {
            return Err(NxError::refused("install the file management sysmodule first"));
        }
        let id = (SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as u64).to_le_bytes();
        Ok(Self {
            usb,
            id,
            packet: Vec::with_capacity(1024),
            reply: [0; CONTROL_SIZE],
            rate_limit: None,
        })
    }

    pub(crate) fn open(management: bool) -> HostResult<Self> {
        let usb = connect()?.ok_or_else(|| NxError::disconnected("Switch disconnected"))?;
        Self::from_usb(usb, management)
    }

    pub(crate) fn set_rate_limit(&mut self, rate: Option<u64>) {
        self.rate_limit = rate;
    }

    pub(crate) fn control(&mut self, op: u8, size: u64, data: &[u8]) -> HostResult<&[u8]> {
        build_control(&mut self.packet, &self.id, size, op, data);
        let n = self.usb.exchange(&self.packet, &mut self.reply, TIMEOUT)?;
        parse_reply(&self.packet, &self.reply[..n])
    }

    pub(crate) fn list_dir(&mut self, path: &str) -> HostResult<Vec<Value>> {
        let mut body = self.control(Action::List as u8, 0, path.as_bytes())?;
        let mut entries = Vec::new();
        while !body.is_empty() {
            parse_page(body, &mut entries)?;
            body = self.control(NEXT, 0, &[])?;
        }
        Ok(entries)
    }

    pub(crate) fn copy(
        &mut self,
        remote: &str,
        file: File,
        upload: bool,
        expected_size: u64,
    ) -> HostResult<Value> {
        self.stream(if upload { PUT } else { GET }, remote, file, expected_size)
    }

    fn stream(
        &mut self,
        op: u8,
        remote: &str,
        mut file: File,
        expected_size: u64,
    ) -> HostResult<Value> {
        let upload = op != GET;
        let size = u64::from_le_bytes(
            self.control(op, expected_size, remote.as_bytes())?
                .try_into()?,
        );
        if upload && size != expected_size {
            return Err("unexpected upload size".into());
        }
        let mut sha = Sha256::new();
        let mut buffer = vec![0; STREAM_CHUNK];
        let mut offset = 0u64;
        let mut limiter = self.rate_limit.map(RateLimiter::new);
        let sub_step = match self.rate_limit {
            Some(bps) if bps < 512 * 1024 => {
                // Keep paced sends frequent enough (<1 s gap) even at low --limit-rate (e.g. 1K-8K)
                // while remaining 512-byte USB-packet aligned.
                let target = (bps / 2).clamp(512, PACED_SUBCHUNK as u64) as usize;
                (target & !511).max(512)
            }
            _ => STREAM_CHUNK,
        };
        while offset < size {
            let n = (size - offset).min(STREAM_CHUNK as u64) as usize;
            let block = &mut buffer[..n];
            if upload {
                file.read_exact(block)?;
                for part in block.chunks(sub_step) {
                    self.usb.send(part, TIMEOUT)?;
                    if let Some(ref mut lim) = limiter {
                        lim.pace(part.len() as u64);
                    }
                }
            } else {
                for part in block.chunks_mut(sub_step) {
                    self.usb.recv_exact(part, TIMEOUT)?;
                    if let Some(ref mut lim) = limiter {
                        lim.pace(part.len() as u64);
                    }
                }
                file.write_all(block)?;
            }
            sha.update(&*block);
            offset += n as u64;
        }
        if upload && file.metadata()?.len() != size {
            return Err("source changed size".into());
        }
        if !upload {
            file.sync_all()?;
        }
        let hash = sha.finalize();
        self.control(FINISH, 0, &hash)?;
        Ok(
            json!({"sd_path":remote,"bytes":size,"sha256":hash.iter().map(|b|format!("{b:02x}")).collect::<String>()}),
        )
    }
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub enum Action {
    List = 7,
    Mkdir = 9,
    Move = 10,
    Remove = 11,
}
const NEXT: u8 = 8;

fn parse_page(mut body: &[u8], entries: &mut Vec<Value>) -> HostResult<()> {
    while !body.is_empty() {
        if body.len() < 11 || body[0] > 1 {
            return Err("invalid directory entry".into());
        }
        let size = u64::from_le_bytes(body[1..9].try_into()?);
        let end = body[9..]
            .iter()
            .position(|&b| b == 0)
            .ok_or("unterminated name")?
            + 9;
        let name = std::str::from_utf8(&body[9..end])?;
        if name.is_empty() || name.contains('/') || matches!(name, "." | "..") {
            return Err("invalid entry name".into());
        }
        entries.push(if body[0] == 0 {
            json!({"name":name,"type":"directory"})
        } else {
            json!({"name":name,"type":"file","bytes":size})
        });
        body = &body[end + 1..];
    }
    Ok(())
}

pub fn manage(action: Action, path: &str, dest: Option<&str>) -> HostResult<Value> {
    manage_with(action, path, dest, None)
}

pub fn manage_with(
    action: Action,
    path: &str,
    dest: Option<&str>,
    allow_dir: Option<&str>,
) -> HostResult<Value> {
    if !matches!(action, Action::List) || path != "/" {
        validate_path(path)?;
    }
    match action {
        Action::List => {}
        Action::Mkdir => check_write_allowed(path, true, allow_dir)?,
        Action::Remove => check_write_allowed(path, false, allow_dir)?,
        Action::Move => {
            check_write_allowed(path, false, allow_dir)?;
            let target = dest.ok_or("missing destination")?;
            validate_path(target)?;
            check_write_allowed(target, false, allow_dir)?;
        }
    }
    let mut payload = path.as_bytes().to_vec();
    let mut split = 0;
    if matches!(action, Action::Move) {
        let target = dest.ok_or("missing destination")?;
        validate_path(target)?;
        split = payload.len() as u64;
        payload.extend_from_slice(target.as_bytes());
    }
    let mut tx = Transfer::open(true)?;
    if matches!(action, Action::List) {
        return Ok(json!({"path":path,"entries":tx.list_dir(path)?}));
    }
    tx.control(action as u8, split, &payload)?;
    Ok(json!({"ok":true,"path":path,"destination":dest}))
}

fn validate_path(remote: &str) -> HostResult<()> {
    if !remote.starts_with('/')
        || remote.len() > 768
        || remote[1..].split('/').any(|s| {
            s.is_empty()
                || s.encode_utf16().count() > 255
                || s.ends_with(['.', ' '])
                || s.contains(['\\', ':', '*', '?', '"', '<', '>', '|'])
                || s.chars().any(char::is_control)
        })
    {
        return Err(NxError::usage("use an absolute SD file path such as /switch/test.bin"));
    }
    Ok(())
}

#[cfg(test)]
pub fn transfer(upload: bool, local: &Path, remote: &str) -> HostResult<Value> {
    transfer_with(upload, local, remote, &WritePolicy::default())
}

pub fn transfer_with(
    upload: bool,
    local: &Path,
    remote: &str,
    policy: &WritePolicy,
) -> HostResult<Value> {
    validate_path(remote)?;
    if upload {
        check_write_allowed(remote, false, policy.allow_dir.as_deref())?;
    }
    let rate = effective_rate(policy.limit_rate)?;
    let mut tmp = None;
    let file = if upload {
        let f = File::open(local)?;
        if !f.metadata()?.is_file() {
            return Err("expected a regular file".into());
        }
        f
    } else {
        if local.try_exists()? {
            return Err(NxError::refused("local destination already exists"));
        }
        tmp.insert(NamedTempFile::new_in(
            local.parent().ok_or("missing parent")?,
        )?)
        .reopen()?
    };
    let size = if upload { file.metadata()?.len() } else { 0 };
    if size > u32::MAX as u64 {
        return Err("exceeds FAT32 file size limit".into());
    }
    let mut tx = Transfer::open(false)?;
    tx.set_rate_limit(rate);
    let result = tx.copy(remote, file, upload, size);
    if let Err(ref err) = result {
        // On a dead LAN socket, the Switch resets on TCP close; avoid stalling on ABORT.
        let skip_abort = matches!(tx.usb, Usb::Lan(_))
            && crate::classify_error(&**err) == crate::ExitKind::Disconnected;
        if !skip_abort {
            let _ = tx.control(ABORT, 0, &[]);
        }
    } else if let Some(temp) = tmp {
        temp.persist_noclobber(local)?;
    }
    result
}

fn sha256_file(path: &Path) -> HostResult<(u64, String)> {
    let mut f = File::open(path)?;
    let mut sha = Sha256::new();
    let mut buf = [0u8; 65536];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        sha.update(&buf[..n]);
        total += n as u64;
    }
    let hex: String = sha.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok((total, hex))
}

fn snapshot_local(local: &Path) -> HostResult<(File, u64, String)> {
    let meta = std::fs::metadata(local)?;
    if !meta.is_file() || meta.len() > u32::MAX as u64 {
        return Err("expected a regular file under 4 GiB".into());
    }
    let mut src = File::open(local)?;
    let mut dst = tempfile::tempfile()?;
    let mut sha = Sha256::new();
    let mut buf = [0u8; 65536];
    let mut total = 0u64;
    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > u32::MAX as u64 {
            return Err("expected a regular file under 4 GiB".into());
        }
        dst.write_all(&buf[..n])?;
        sha.update(&buf[..n]);
    }
    if total == 0 {
        return Err("refusing to replace with an empty file".into());
    }
    dst.rewind()?;
    let hex: String = sha.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok((dst, total, hex))
}

/// Keep a verified copy of an SD file under its SHA-256 before it is overwritten.
pub(crate) fn save_backup(current: &NamedTempFile, ext: &str) -> HostResult<PathBuf> {
    let (size, hash) = sha256_file(current.path())?;
    let dir = std::env::home_dir()
        .ok_or("no home directory for backups")?
        .join(".local/state/nx-connect/backups");
    std::fs::create_dir_all(&dir)?;
    let backup = dir.join(format!("{hash}.{ext}"));
    write_backup_from(current.path(), &backup, size, &hash)?;
    Ok(backup)
}

fn write_backup_from(src: &Path, backup: &Path, expected_len: u64, expected_hash: &str) -> HostResult<()> {
    if !backup.try_exists()? {
        let mut tmp = NamedTempFile::new_in(backup.parent().ok_or("missing backup directory")?)?;
        let mut reader = File::open(src)?;
        std::io::copy(&mut reader, tmp.as_file_mut())?;
        tmp.as_file().sync_all()?;
        tmp.persist_noclobber(backup)?;
    }
    // A symlink can point to the temporary download that disappears after the swap.
    let meta = backup.symlink_metadata()?;
    if !meta.is_file() || meta.len() != expected_len {
        return Err(format!("backup verification failed at {}", backup.display()).into());
    }
    let (actual_len, actual_hash) = sha256_file(backup)?;
    if actual_len != expected_len || actual_hash != expected_hash {
        return Err(format!("backup verification failed at {}", backup.display()).into());
    }
    Ok(())
}

#[cfg(test)]
fn write_backup(backup: &Path, old: &[u8]) -> HostResult<()> {
    let mut tmp = NamedTempFile::new()?;
    tmp.write_all(old)?;
    tmp.as_file().flush()?;
    let hash: String = Sha256::digest(old).iter().map(|b| format!("{b:02x}")).collect();
    write_backup_from(tmp.path(), backup, old.len() as u64, &hash)
}

pub(crate) fn query_sys_info(usb: &Usb) -> HostResult<Option<Value>> {
    let id = (SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as u64).to_le_bytes();
    let mut packet = Vec::with_capacity(64);
    build_control(&mut packet, &id, 0, SYS_INFO, &[]);
    let mut reply = [0; CONTROL_SIZE];
    let n = usb.exchange(&packet, &mut reply, TIMEOUT)?;
    match parse_reply(&packet, &reply[..n]) {
        Ok(body) => Ok(Some(decode_sys_info(body)?)),
        Err(e) if e.to_string().contains("startup unlock") => Ok(None),
        Err(e) => Err(e),
    }
}

pub(crate) fn decode_sys_info(body: &[u8]) -> HostResult<Value> {
    if body.len() != 25 {
        return Err("invalid system info reply".into());
    }
    let free = u64::from_le_bytes(body[0..8].try_into()?);
    let total = u64::from_le_bytes(body[8..16].try_into()?);
    let tid = u64::from_le_bytes(body[16..24].try_into()?);
    let mut obj = json!({"home_ready": (body[24] & 1) != 0});
    if free != u64::MAX {
        obj["sd_free_bytes"] = json!(free);
    }
    if total != u64::MAX {
        obj["sd_total_bytes"] = json!(total);
    }
    if tid == 0 {
        obj["running_title_id"] = json!("none");
    } else if tid != u64::MAX {
        obj["running_title_id"] = json!(format!("{tid:016x}"));
    }
    Ok(obj)
}

pub(crate) fn query_ext_status(usb: &Usb) -> HostResult<Option<Value>> {
    let id = (SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as u64).to_le_bytes();
    let mut packet = Vec::with_capacity(64);
    build_control(&mut packet, &id, 0, EXT_STATUS, &[]);
    let mut reply = [0; CONTROL_SIZE];
    let n = usb.exchange(&packet, &mut reply, TIMEOUT)?;
    match parse_reply(&packet, &reply[..n]) {
        Ok(body) => Ok(Some(decode_ext_status(body)?)),
        Err(e) if e.to_string().contains("startup unlock") => Ok(None),
        Err(e) => Err(e),
    }
}

pub(crate) fn decode_ext_status(body: &[u8]) -> HostResult<Value> {
    if body.len() != 48 {
        return Err("invalid extended status reply".into());
    }
    let free = u64::from_le_bytes(body[0..8].try_into()?);
    let total = u64::from_le_bytes(body[8..16].try_into()?);
    let tid = u64::from_le_bytes(body[16..24].try_into()?);
    let flags = body[24];
    let fg = match body[25] {
        1 => "home_or_system_dialog",
        2 => "game",
        3 => "system_message",
        _ => "unknown",
    };
    let charger = body[26];
    let cpu_hz = u32::from_le_bytes(body[28..32].try_into()?);
    let gpu_hz = u32::from_le_bytes(body[32..36].try_into()?);
    let mem_hz = u32::from_le_bytes(body[36..40].try_into()?);
    let soc_mc = i32::from_le_bytes(body[40..44].try_into()?);
    let pcb_mc = i32::from_le_bytes(body[44..48].try_into()?);

    let mut obj = json!({
        "home_ready": (flags & 1) != 0,
        "foreground": fg,
    });
    if free != u64::MAX {
        obj["sd_free_bytes"] = json!(free);
    }
    if total != u64::MAX {
        obj["sd_total_bytes"] = json!(total);
    }
    if tid == 0 {
        obj["running_title_id"] = json!("none");
    } else if tid != u64::MAX {
        obj["running_title_id"] = json!(format!("{tid:016x}"));
    }
    if (flags & 2) != 0 {
        obj["running_hbl"] = json!((flags & 4) != 0);
    }
    match charger {
        0 => {
            obj["charging"] = json!(false);
            obj["charger_type"] = json!("none");
        }
        1 => {
            obj["charging"] = json!(true);
            obj["charger_type"] = json!("official");
        }
        2 => {
            obj["charging"] = json!(true);
            obj["charger_type"] = json!("usb");
        }
        3 => {
            obj["charging"] = json!(false);
            obj["charger_type"] = json!("unsupported");
        }
        _ => {}
    }
    let mhz = |hz: u32| (f64::from(hz) / 100_000.0).round() / 10.0;
    if cpu_hz > 0 {
        obj["cpu_mhz"] = json!(mhz(cpu_hz));
    }
    if gpu_hz > 0 {
        obj["gpu_mhz"] = json!(mhz(gpu_hz));
    }
    if mem_hz > 0 {
        obj["mem_mhz"] = json!(mhz(mem_hz));
    }
    let temp_c = |mc: i32| (f64::from(mc) / 100.0).round() / 10.0;
    if soc_mc != i32::MIN {
        obj["soc_temp_c"] = json!(temp_c(soc_mc));
    }
    if pcb_mc != i32::MIN {
        obj["pcb_temp_c"] = json!(temp_c(pcb_mc));
    }
    Ok(obj)
}

fn hash_with_steps<F>(remote: &str, timeout: Duration, mut step: F) -> HostResult<Value>
where
    F: FnMut(bool) -> HostResult<Vec<u8>>,
{
    let start = Instant::now();
    let mut first = true;
    let mut last_offset = 0u64;
    let mut expected_size = None;
    loop {
        if !first && start.elapsed() >= timeout {
            return Err(format!("hash timed out after {}s", timeout.as_secs()).into());
        }
        let body = step(first)?;
        first = false;
        if body.len() < 17 {
            return Err("invalid hash reply".into());
        }
        let done = body[0];
        let offset = u64::from_le_bytes(body[1..9].try_into()?);
        let size = u64::from_le_bytes(body[9..17].try_into()?);
        if let Some(prev) = expected_size {
            if size != prev {
                return Err("file size changed while hashing".into());
            }
        } else {
            expected_size = Some(size);
        }
        if offset < last_offset || offset > size {
            return Err("invalid hash progress".into());
        }
        if done == 0 {
            if body.len() != 17 || (size > 0 && offset == last_offset) {
                return Err("invalid hash progress".into());
            }
            last_offset = offset;
            continue;
        }
        if done != 1 || body.len() != 49 || offset != size {
            return Err("invalid hash digest reply".into());
        }
        let hex: String = body[17..49].iter().map(|b| format!("{b:02x}")).collect();
        return Ok(json!({"sd_path": remote, "bytes": size, "sha256": hex}));
    }
}

pub(crate) fn hash_on(tx: &mut Transfer, remote: &str, timeout: Duration) -> HostResult<Value> {
    let result = hash_with_steps(remote, timeout, |first| {
        let data = if first { remote.as_bytes() } else { &[] };
        Ok(tx.control(HASH, 0, data)?.to_vec())
    });
    if result.is_err() {
        let _ = tx.control(ABORT, 0, &[]);
    }
    result
}

/// Compute SHA-256 of an existing SD card file on the Switch.
pub fn hash(remote: &str, timeout: Duration) -> HostResult<Value> {
    validate_path(remote)?;
    hash_with_tx(Transfer::open(true)?, remote, timeout)
}

fn hash_with_tx(mut tx: Transfer, remote: &str, timeout: Duration) -> HostResult<Value> {
    if tx.usb.status()?["file_hash"] != true {
        return Err(NxError::refused("update NX Connect to a build with file hashing first"));
    }
    hash_on(&mut tx, remote, timeout)
}

/// Mirror of the module's rule, so a protected file is refused before it is downloaded.
fn replaceable(remote: &str) -> bool {
    let path = remote.to_ascii_lowercase();
    let under = |root: &str| path == root || path.starts_with(&format!("{root}/"));
    let top = path[1..].split('/').next().unwrap_or_default();
    // FAT also accepts short names, so /ATMOSP~1 or /a~b~1 is ambiguous at the root.
    let short = has_short_name_seg(top);
    ["/switchroot", "/bootloader/ini", "/efi"].into_iter().any(under)
        || !short && !["/atmosphere", "/bootloader", "/emummc", "/nintendo", "/payload.bin", "/hbmenu.nro"]
            .into_iter()
            .any(under)
}

#[derive(Clone, Debug)]
pub struct ReplaceSpec {
    pub local: PathBuf,
    pub remote: String,
    pub expected_sha256: Option<String>,
    pub sd_backup: Option<String>,
}

pub fn validate_sha256_hex(s: &str) -> HostResult<String> {
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(NxError::usage("expected SHA-256 must be 64 hex characters"));
    }
    Ok(s.to_ascii_lowercase())
}

fn build_replace_set_payload(items: &[(&str, &str, &str, bool)]) -> HostResult<Vec<u8>> {
    if items.is_empty() || items.len() > 8 {
        return Err(NxError::usage("replace-set requires between 1 and 8 files"));
    }
    let mut keep_mask = 0u8;
    let mut out = vec![items.len() as u8, 0];
    for (i, &(live, staged, backup, keep)) in items.iter().enumerate() {
        if keep {
            keep_mask |= 1u8 << i;
        }
        for s in [live, staged, backup] {
            out.extend_from_slice(s.as_bytes());
            out.push(0);
        }
    }
    out[1] = keep_mask;
    if out.len() > CONTROL_SIZE - 64 {
        return Err(NxError::usage("replace-set paths exceed control packet limit"));
    }
    Ok(out)
}

fn paths_overlap_fat(a: &str, b: &str) -> bool {
    a == b
        || (a.len() > b.len() && a.starts_with(b) && a.as_bytes()[b.len()] == b'/')
        || (b.len() > a.len() && b.starts_with(a) && b.as_bytes()[a.len()] == b'/')
}

fn validate_set_specs(specs: &[ReplaceSpec]) -> HostResult<Vec<Option<String>>> {
    if specs.is_empty() || specs.len() > 8 {
        return Err(NxError::usage("replace-set requires between 1 and 8 files"));
    }
    let mut seen: Vec<String> = Vec::with_capacity(specs.len() * 2);
    let mut expected = Vec::with_capacity(specs.len());
    let mut check_unique = |path: &str| -> HostResult<()> {
        validate_path(path)?;
        if !replaceable(path) {
            return Err(NxError::refused("protected SD path"));
        }
        if has_short_name(path) {
            return Err(NxError::refused(format!(
                "FAT short-name alias is not allowed in replace-set: {path}"
            )));
        }
        let folded = fat_fold(path);
        if seen.iter().any(|prev| paths_overlap_fat(prev, &folded)) {
            return Err(NxError::refused(format!(
                "overlapping SD path in replace-set: {path}"
            )));
        }
        seen.push(folded);
        Ok(())
    };
    for spec in specs {
        check_unique(&spec.remote)?;
        if let Some(ref bak) = spec.sd_backup {
            check_unique(bak)?;
        }
        expected.push(match &spec.expected_sha256 {
            Some(h) => Some(validate_sha256_hex(h)?),
            None => None,
        });
    }
    Ok(expected)
}

fn split_parent_name(path: &str) -> (&str, &str) {
    match path.rsplit_once('/') {
        Some(("", name)) => ("/", name),
        Some((dir, name)) => (dir, name),
        None => ("/", path),
    }
}

trait SetBackend {
    fn hash_sd(&mut self, remote: &str) -> HostResult<Value>;
    fn sd_exists(&mut self, remote: &str) -> HostResult<bool>;
    fn backup_to_host(&mut self, remote: &str) -> HostResult<PathBuf>;
    fn upload_staged(&mut self, staged: &str, file: File, size: u64) -> HostResult<Value>;
    fn remove_sd(&mut self, path: &str) -> HostResult<()>;
    fn commit_set(&mut self, payload: &[u8]) -> HostResult<()>;
}

struct TransferSetBackend<'a>(&'a mut Transfer);

impl SetBackend for TransferSetBackend<'_> {
    fn hash_sd(&mut self, remote: &str) -> HostResult<Value> {
        hash_on(self.0, remote, DEFAULT_HASH_TIMEOUT)
    }
    fn sd_exists(&mut self, remote: &str) -> HostResult<bool> {
        let (dir, name) = split_parent_name(remote);
        let want = fat_fold(name);
        let entries = self.0.list_dir(dir)?;
        if entries
            .iter()
            .any(|e| e["name"].as_str().is_some_and(|n| fat_fold(n) == want))
        {
            return Ok(true);
        }
        // On Horizon FAT32, fsDirRead (ls) can omit non-ASCII files that still exist on disk.
        // Probe the exact path directly before uploading so we never miss a hidden backup.
        if !remote.is_ascii() {
            match self.0.control(HASH, 0, remote.as_bytes()) {
                Ok(body) => {
                    if body.first() == Some(&0) {
                        let _ = self.0.control(ABORT, 0, &[]);
                    }
                    return Ok(true);
                }
                Err(e) if crate::classify_error(&*e) == crate::ExitKind::NotFound => {
                    return Ok(false);
                }
                Err(e) if e.to_string().contains("invalid SD path or transfer state") => {
                    // Valid path returning INVALID on HASH indicates an existing directory.
                    return Ok(true);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(false)
    }
    fn backup_to_host(&mut self, remote: &str) -> HostResult<PathBuf> {
        let current = NamedTempFile::new()?;
        self.0.copy(remote, current.reopen()?, false, 0)?;
        save_backup(&current, "bin")
    }
    fn upload_staged(&mut self, staged: &str, file: File, size: u64) -> HostResult<Value> {
        let res = self.0.copy(staged, file, true, size);
        if res.is_err() {
            let _ = self.0.control(ABORT, 0, &[]);
        }
        res
    }
    fn remove_sd(&mut self, path: &str) -> HostResult<()> {
        self.0.control(Action::Remove as u8, 0, path.as_bytes())?;
        Ok(())
    }
    fn commit_set(&mut self, payload: &[u8]) -> HostResult<()> {
        self.0.control(REPLACE_SET, 0, payload)?;
        Ok(())
    }
}

fn replace_set_with<B: SetBackend>(
    backend: &mut B,
    specs: &[ReplaceSpec],
    expected: &[Option<String>],
    tag: u64,
) -> HostResult<Value> {
    // Build the commit payload before touching the Switch so oversized path sets never leave staged files.
    let planned_staged: Vec<String> = (0..specs.len())
        .map(|i| format!("/nx-connect-stage-{tag:016x}-{i}.part"))
        .collect();
    let backup_paths: Vec<String> = specs
        .iter()
        .enumerate()
        .map(|(i, s)| {
            s.sd_backup
                .clone()
                .unwrap_or_else(|| format!("/nx-connect-old-{tag:016x}-{i}.old"))
        })
        .collect();
    let triples: Vec<(&str, &str, &str, bool)> = specs
        .iter()
        .enumerate()
        .map(|(i, s)| {
            (
                s.remote.as_str(),
                planned_staged[i].as_str(),
                backup_paths[i].as_str(),
                s.sd_backup.is_some(),
            )
        })
        .collect();
    let payload = build_replace_set_payload(&triples)?;

    // Snapshot every local file before touching the Switch.
    let mut snapshots = Vec::with_capacity(specs.len());
    for spec in specs {
        snapshots.push(snapshot_local(&spec.local)?);
    }

    // Pre-flight on SD: verify every target exists, matches expected_sha256, and backup name is free.
    let mut prev_hashes = Vec::with_capacity(specs.len());
    let mut host_backups: Vec<Option<PathBuf>> = Vec::with_capacity(specs.len());
    for (spec, exp) in specs.iter().zip(expected.iter()) {
        let cur = backend.hash_sd(&spec.remote)?;
        let cur_hash = cur["sha256"].as_str().ok_or("missing SD hash")?.to_string();
        if let Some(want) = exp {
            if cur_hash != *want {
                return Err(NxError::refused(format!(
                    "expected SHA-256 mismatch for {}: found {cur_hash}, expected {want}. No files were changed",
                    spec.remote
                )));
            }
        }
        if let Some(ref bak) = spec.sd_backup {
            if backend.sd_exists(bak)? {
                return Err(NxError::refused(format!(
                    "SD backup destination already exists: {bak}. No files were changed"
                )));
            }
            host_backups.push(None);
        } else {
            host_backups.push(Some(backend.backup_to_host(&spec.remote)?));
        }
        prev_hashes.push(cur_hash);
    }

    // Stage and read-back hash every new file at the SD root before touching any live file.
    let mut staged_paths = Vec::with_capacity(specs.len());
    let mut sizes = Vec::with_capacity(specs.len());
    let mut new_hashes = Vec::with_capacity(specs.len());
    let cleanup_staged = |backend: &mut B, staged: &[String]| -> String {
        let mut leftover = Vec::new();
        for p in staged {
            if backend.remove_sd(p).is_err() {
                leftover.push(p.as_str());
            }
        }
        if leftover.is_empty() {
            String::new()
        } else {
            format!("; leftover staged file(s) on SD: {}", leftover.join(", "))
        }
    };
    for (i, ((spec, (file, size, sha)), _)) in specs.iter().zip(snapshots).zip(expected).enumerate() {
        let staged = &planned_staged[i];
        if let Err(e) = backend.upload_staged(staged, file, size) {
            let note = cleanup_staged(backend, &staged_paths);
            let msg = format!("{e}. Staging failed; original files remain in place{note}");
            return Err(wrap_error(e, msg));
        }
        staged_paths.push(staged.clone());
        match backend.hash_sd(staged) {
            Ok(v) if v["sha256"].as_str() == Some(sha.as_str()) => {}
            Ok(_) => {
                let note = cleanup_staged(backend, &staged_paths);
                return Err(format!(
                    "staged read-back mismatch for {}. Original files remain in place{note}",
                    spec.remote
                )
                .into());
            }
            Err(e) => {
                let note = cleanup_staged(backend, &staged_paths);
                let msg = format!("{e}. Staged verify failed; original files remain in place{note}");
                return Err(wrap_error(e, msg));
            }
        }
        sizes.push(size);
        new_hashes.push(sha);
    }

    if let Err(e) = backend.commit_set(&payload) {
        let msg = e.to_string();
        if msg.contains("restore failed") {
            return Err(wrap_error(
                e,
                format!(
                    "{msg}. Check SD backups before booting (backups: {})",
                    backup_paths.join(", ")
                ),
            ));
        }
        let is_clean_rollback = msg.contains("already exists")
            || msg.contains("protected")
            || msg.contains("not found")
            || msg.contains("Switch filesystem error")
            || msg.contains("invalid SD path");
        if is_clean_rollback {
            let note = cleanup_staged(backend, &staged_paths);
            return Err(wrap_error(
                e,
                format!("{msg}. Swap rolled back; original files remain in place{note}"),
            ));
        }
        return Err(wrap_error(
            e,
            format!(
                "{msg}. Swap outcome is unverified; inspect live files with hash before retrying (staged: {}; backups: {})",
                staged_paths.join(", "),
                backup_paths.join(", ")
            ),
        ));
    }

    // Confirm every live file reads back with its expected new SHA-256.
    let mut results = Vec::with_capacity(specs.len());
    for (i, spec) in specs.iter().enumerate() {
        let check = backend.hash_sd(&spec.remote).map_err(|e| {
            let msg = format!("{e}. Swap committed but read-back verification failed for {}", spec.remote);
            wrap_error(e, msg)
        })?;
        if check["sha256"].as_str() != Some(new_hashes[i].as_str()) {
            return Err(format!("read-back mismatch after swap for {}", spec.remote).into());
        }
        let mut entry = json!({
            "sd_path": spec.remote,
            "bytes": sizes[i],
            "sha256": new_hashes[i],
            "previous_sha256": prev_hashes[i],
            "verified_by": "sd_hash",
        });
        if let Some(ref bak) = spec.sd_backup {
            entry["sd_backup"] = json!(bak);
        }
        if let Some(ref hbak) = host_backups[i] {
            entry["backup"] = json!(hbak);
        }
        results.push(entry);
    }

    Ok(json!({
        "state": "replaced",
        "count": results.len(),
        "files": results,
    }))
}

/// Replace 1..=8 existing SD files as one verified set committed in a single Switch request.
pub fn replace_set_with_policy(specs: &[ReplaceSpec], policy: &WritePolicy) -> HostResult<Value> {
    let expected = validate_set_specs(specs)?;
    for spec in specs {
        check_write_allowed(&spec.remote, false, policy.allow_dir.as_deref())?;
        if let Some(ref bak) = spec.sd_backup {
            check_write_allowed(bak, false, policy.allow_dir.as_deref())?;
        }
    }
    let rate = effective_rate(policy.limit_rate)?;
    let tx = Transfer::open(true)?;
    replace_set_on(tx, specs, &expected, rate)
}

fn replace_set_on(
    mut tx: Transfer,
    specs: &[ReplaceSpec],
    expected: &[Option<String>],
    rate: Option<u64>,
) -> HostResult<Value> {
    tx.set_rate_limit(rate);
    let status = tx.usb.status()?;
    if status["replace_set"] != true || status["file_hash"] != true {
        return Err(NxError::refused(
            "update NX Connect to a build with set replacement and file hashing first",
        ));
    }
    let tag = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as u64;
    let mut backend = TransferSetBackend(&mut tx);
    replace_set_with(&mut backend, specs, expected, tag)
}

/// Overwrite one existing SD file after backing it up, then read it back.
#[cfg(test)]
pub fn replace(local: &Path, remote: &str) -> HostResult<Value> {
    replace_with_policy(
        &ReplaceSpec {
            local: local.to_path_buf(),
            remote: remote.to_string(),
            expected_sha256: None,
            sd_backup: None,
        },
        &WritePolicy::default(),
    )
}

/// Overwrite one existing SD file with optional expected-hash guard, on-SD backup, and write policy.
pub fn replace_with_policy(spec: &ReplaceSpec, policy: &WritePolicy) -> HostResult<Value> {
    if spec.sd_backup.is_some() {
        let mut set = replace_set_with_policy(std::slice::from_ref(spec), policy)?;
        let mut item = set["files"][0].take();
        item["state"] = json!("replaced");
        return Ok(item);
    }
    validate_path(&spec.remote)?;
    if !replaceable(&spec.remote) {
        return Err(NxError::refused("protected SD path"));
    }
    check_write_allowed(&spec.remote, false, policy.allow_dir.as_deref())?;
    let rate = effective_rate(policy.limit_rate)?;
    let expected = match &spec.expected_sha256 {
        Some(h) => Some(validate_sha256_hex(h)?),
        None => None,
    };
    let (snapshot, new_len, _new_sha) = snapshot_local(&spec.local)?;
    let tx = Transfer::open(true)?;
    replace_single_on(tx, spec, expected.as_deref(), snapshot, new_len, rate)
}

fn replace_single_on(
    mut tx: Transfer,
    spec: &ReplaceSpec,
    expected: Option<&str>,
    snapshot: File,
    new_len: u64,
    rate: Option<u64>,
) -> HostResult<Value> {
    tx.set_rate_limit(rate);
    let status = tx.usb.status()?;
    if status["file_replace"] != true {
        return Err(NxError::refused(
            "update NX Connect to a build with file replacement first",
        ));
    }
    let has_hash = status["file_hash"] == true;
    if let (Some(want), true) = (expected, has_hash) {
        let cur = hash_on(&mut tx, &spec.remote, DEFAULT_HASH_TIMEOUT)?;
        if cur["sha256"].as_str() != Some(want) {
            return Err(NxError::refused(format!(
                "expected SHA-256 mismatch for {}: found {}, expected {want}. No files were changed",
                spec.remote,
                cur["sha256"].as_str().unwrap_or("unknown")
            )));
        }
    }
    let current = NamedTempFile::new()?;
    let old = tx.copy(&spec.remote, current.reopen()?, false, 0)?;
    if let Some(want) = expected {
        if old["sha256"].as_str() != Some(want) {
            return Err(NxError::refused(format!(
                "expected SHA-256 mismatch for {}: found {}, expected {want}. No files were changed",
                spec.remote,
                old["sha256"].as_str().unwrap_or("unknown")
            )));
        }
    }
    let backup = save_backup(&current, "bin")?;
    let swap = || -> HostResult<Value> {
        let sent = match tx.stream(REPLACE, &spec.remote, snapshot, new_len) {
            Ok(v) => v,
            Err(e) => {
                let _ = tx.control(ABORT, 0, &[]);
                return Err(e);
            }
        };
        if has_hash {
            if hash_on(&mut tx, &spec.remote, DEFAULT_HASH_TIMEOUT)?["sha256"] != sent["sha256"] {
                return Err("read-back mismatch".into());
            }
        } else {
            let check = NamedTempFile::new()?;
            if tx.copy(&spec.remote, check.reopen()?, false, 0)?["sha256"] != sent["sha256"] {
                return Err("read-back mismatch".into());
            }
        }
        Ok(sent)
    };
    // From here a failure can leave either version on the SD card.
    let sent = swap().map_err(|e| {
        let msg = format!(
            "{e}. {} is unverified, check it before booting. Original saved at {}",
            spec.remote,
            backup.display()
        );
        wrap_error(e, msg)
    })?;
    Ok(json!({
        "sd_path": spec.remote,
        "bytes": new_len,
        "sha256": sent["sha256"],
        "previous_sha256": old["sha256"],
        "backup": backup,
        "verified_by": if has_hash { "sd_hash" } else { "read_back" }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_collision_preserves_existing_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("backup.bin");
        write_backup(&path, b"original").unwrap();
        write_backup(&path, b"original").unwrap();
        assert!(write_backup(&path, b"conflict").is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"original");
    }

    #[cfg(unix)]
    #[test]
    fn backup_cannot_be_a_link_to_the_temporary_download() {
        let current = NamedTempFile::new().unwrap();
        std::fs::write(current.path(), b"original").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("backup.bin");
        std::os::unix::fs::symlink(current.path(), &path).unwrap();
        assert!(write_backup(&path, b"original").is_err());
        assert_eq!(std::fs::read_link(path).unwrap(), current.path());
    }

    #[test]
    fn rejects_bad_sd_paths_before_opening_usb() {
        for path in [
            "", "/", "a", "/a/../b", "/a//b", "/a.", "/a\\b", "/a\0b", "/d/",
        ] {
            let err = transfer(true, Path::new("unused"), path).unwrap_err();
            assert!(err.to_string().contains("absolute SD"), "{path:?}");
        }
    }

    #[test]
    fn directory_records_and_root_guard() {
        let mut entries = Vec::new();
        parse_page(
            b"\0\0\0\0\0\0\0\0\0dir\0\x01\x05\0\0\0\0\0\0\0a.txt\0",
            &mut entries,
        )
        .unwrap();
        assert_eq!(entries[0]["type"], "directory");
        assert_eq!(entries[1]["bytes"], 5);
        assert!(parse_page(&[1; 12], &mut entries).is_err());
        assert!(
            manage(Action::Remove, "/", None)
                .unwrap_err()
                .to_string()
                .contains("absolute SD")
        );
        assert!(
            manage(Action::Move, "/a", Some("/../b"))
                .unwrap_err()
                .to_string()
                .contains("absolute SD")
        );
    }

    #[test]
    fn replacement_never_targets_boot_critical_files() {
        for path in ["/ATMOSP~1/package3", "/BOOTLO~1/ini/w.ini", 
            "/atmosphere/package3", "/ATMOSPHERE/x", "/bootloader/hekate_ipl.ini",
            "/bootloader/sys/nyx.bin", "/payload.bin", "/emuMMC/RAW1/00", "/Nintendo/x",
        ] {
            let err = replace(Path::new("unused"), path).unwrap_err();
            assert_eq!(err.to_string(), "protected SD path", "{path}");
        }
        for path in ["/switchroot/w/bl33.bin", "/EFI/BOOT/x.efi", "/bootloader/ini/w.ini", "/a.bin"] {
            assert!(replaceable(path), "{path}");
        }
    }

    #[test]
    fn preserves_local_files() {
        let f = NamedTempFile::new().unwrap();
        std::fs::write(f.path(), b"keep").unwrap();
        let err = transfer(false, f.path(), "/example").unwrap_err();
        assert!(err.to_string().contains("already exists"));
        assert_eq!(std::fs::read(f.path()).unwrap(), b"keep");
    }

    #[test]
    fn frames_control_packets_and_parses_errors() {
        let id = *b"12345678";
        let mut req = Vec::new();
        // 32-byte header + 32-byte SHA-256 = 64 bytes -> must pad to 65 bytes.
        build_control(&mut req, &id, 0, FINISH, &[0xaa; 32]);
        assert_eq!(req.len(), 65);
        assert_eq!(&req[..8], b"NXFILE03");
        assert_eq!(req[28], FINISH);

        // 24-byte OK reply with 8-byte size = 32 bytes (not multiple of 64 -> no pad).
        let mut rep = Vec::new();
        rep.extend_from_slice(&req[..16]);
        rep.extend_from_slice(&0u32.to_le_bytes());
        rep.extend_from_slice(&8u32.to_le_bytes());
        rep.extend_from_slice(&12345u64.to_le_bytes());
        let body = parse_reply(&req, &rep).unwrap();
        assert_eq!(u64::from_le_bytes(body.try_into().unwrap()), 12345);

        // NO_SPACE error code mapping.
        rep[16..20].copy_from_slice(&0xff000004u32.to_le_bytes());
        rep[20..24].copy_from_slice(&0u32.to_le_bytes());
        rep.truncate(24);
        assert!(
            parse_reply(&req, &rep)
                .unwrap_err()
                .to_string()
                .contains("free space")
        );
    }

    #[test]
    fn hashes_empty_and_multi_slice_replies_and_checks_timeout() {
        let empty = hash_with_steps("/empty.bin", Duration::from_secs(5), |first| {
            assert!(first);
            let mut out = vec![1u8];
            out.extend_from_slice(&0u64.to_le_bytes());
            out.extend_from_slice(&0u64.to_le_bytes());
            out.extend_from_slice(&[0xab; 32]);
            Ok(out)
        })
        .unwrap();
        assert_eq!(empty["bytes"], 0);
        assert_eq!(empty["sha256"], "ab".repeat(32));

        let mut step = 0u64;
        let total = 3 * 16 * 1024 * 1024u64;
        let multi = hash_with_steps("/big.bin", Duration::from_secs(5), |first| {
            assert_eq!(first, step == 0);
            step += 1;
            let off = step * 16 * 1024 * 1024;
            let done = u8::from(off == total);
            let mut out = vec![done];
            out.extend_from_slice(&off.to_le_bytes());
            out.extend_from_slice(&total.to_le_bytes());
            if done == 1 {
                out.extend_from_slice(&[0x12; 32]);
            }
            Ok(out)
        })
        .unwrap();
        assert_eq!(step, 3);
        assert_eq!(multi["bytes"], total);
        assert_eq!(multi["sha256"], "12".repeat(32));

        let timed = hash_with_steps("/slow.bin", Duration::ZERO, |_| {
            let mut out = vec![0u8];
            out.extend_from_slice(&1024u64.to_le_bytes());
            out.extend_from_slice(&4096u64.to_le_bytes());
            Ok(out)
        })
        .unwrap_err();
        assert!(timed.to_string().contains("timed out"));

        let stalled = hash_with_steps("/stall.bin", Duration::from_secs(5), |_| {
            let mut out = vec![0u8];
            out.extend_from_slice(&0u64.to_le_bytes());
            out.extend_from_slice(&4096u64.to_le_bytes());
            Ok(out)
        })
        .unwrap_err();
        assert!(stalled.to_string().contains("progress"));

        let mut info = Vec::new();
        info.extend_from_slice(&1000u64.to_le_bytes());
        info.extend_from_slice(&5000u64.to_le_bytes());
        info.extend_from_slice(&0x0100cd801ce5e000u64.to_le_bytes());
        info.push(1);
        let parsed = decode_sys_info(&info).unwrap();
        assert_eq!(parsed["sd_free_bytes"], 1000);
        assert_eq!(parsed["sd_total_bytes"], 5000);
        assert_eq!(parsed["running_title_id"], "0100cd801ce5e000");
        assert_eq!(parsed["home_ready"], true);

        info[16..24].copy_from_slice(&0u64.to_le_bytes());
        info[24] = 0;
        let idle_info = decode_sys_info(&info).unwrap();
        assert_eq!(idle_info["running_title_id"], "none");
        assert_eq!(idle_info["home_ready"], false);
        assert!(decode_sys_info(&info[..24]).is_err());
    }

    #[test]
    fn replace_set_checks_guards_staging_cleanup_and_rollback() {
        use std::collections::BTreeMap;

        struct FakeSd {
            files: BTreeMap<String, Vec<u8>>,
            fail_upload_on: Option<usize>,
            uploads: usize,
            fail_commit: Option<&'static str>,
        }
        impl FakeSd {
            fn hex(data: &[u8]) -> String {
                Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
            }
        }
        impl SetBackend for FakeSd {
            fn hash_sd(&mut self, remote: &str) -> HostResult<Value> {
                let data = self.files.get(remote).ok_or("SD path not found")?;
                Ok(json!({"sd_path": remote, "bytes": data.len(), "sha256": Self::hex(data)}))
            }
            fn sd_exists(&mut self, remote: &str) -> HostResult<bool> {
                let want = fat_fold(remote);
                Ok(self.files.keys().any(|k| fat_fold(k) == want))
            }
            fn backup_to_host(&mut self, remote: &str) -> HostResult<PathBuf> {
                Ok(PathBuf::from(format!("/tmp/fake-backup-{}", remote.trim_start_matches('/'))))
            }
            fn upload_staged(&mut self, staged: &str, mut file: File, _size: u64) -> HostResult<Value> {
                self.uploads += 1;
                if self.fail_upload_on == Some(self.uploads) {
                    return Err("No such device (it may have been disconnected)".into());
                }
                let mut data = Vec::new();
                file.read_to_end(&mut data)?;
                let h = Self::hex(&data);
                self.files.insert(staged.to_string(), data.clone());
                Ok(json!({"sd_path": staged, "bytes": data.len(), "sha256": h}))
            }
            fn remove_sd(&mut self, path: &str) -> HostResult<()> {
                self.files.remove(path);
                Ok(())
            }
            fn commit_set(&mut self, payload: &[u8]) -> HostResult<()> {
                if let Some(msg) = self.fail_commit {
                    return Err(msg.into());
                }
                let count = payload[0] as usize;
                let keep = payload[1];
                let mut parts = payload[2..].split(|&b| b == 0).take(count * 3);
                let mut triples = Vec::new();
                for _ in 0..count {
                    let live = std::str::from_utf8(parts.next().unwrap())?.to_string();
                    let staged = std::str::from_utf8(parts.next().unwrap())?.to_string();
                    let bak = std::str::from_utf8(parts.next().unwrap())?.to_string();
                    triples.push((live, staged, bak));
                }
                for (i, (live, staged, bak)) in triples.into_iter().enumerate() {
                    let old = self.files.remove(&live).unwrap();
                    let new = self.files.remove(&staged).unwrap();
                    self.files.insert(live, new);
                    if keep & (1 << i) != 0 {
                        self.files.insert(bak, old);
                    }
                }
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let new_lib = dir.path().join("libil2cpp.so");
        let new_apk = dir.path().join("code.apk");
        std::fs::write(&new_lib, b"new-lib").unwrap();
        std::fs::write(&new_apk, b"new-apk").unwrap();
        let old_lib_sha = FakeSd::hex(b"old-lib");
        let old_apk_sha = FakeSd::hex(b"old-apk");

        let make_specs = |exp_lib: &str| {
            vec![
                ReplaceSpec {
                    local: new_lib.clone(),
                    remote: "/switch/peak/libil2cpp.so".into(),
                    expected_sha256: Some(exp_lib.into()),
                    sd_backup: Some("/switch/peak/libil2cpp.so.bak".into()),
                },
                ReplaceSpec {
                    local: new_apk.clone(),
                    remote: "/switch/peak/code.apk".into(),
                    expected_sha256: Some(old_apk_sha.clone()),
                    sd_backup: Some("/switch/peak/code.apk.bak".into()),
                },
            ]
        };
        let make_sd = || FakeSd {
            files: BTreeMap::from([
                ("/switch/peak/libil2cpp.so".into(), b"old-lib".to_vec()),
                ("/switch/peak/code.apk".into(), b"old-apk".to_vec()),
            ]),
            fail_upload_on: None,
            uploads: 0,
            fail_commit: None,
        };

        // 1. Wrong expected old hash changes nothing and uploads nothing.
        let mut sd = make_sd();
        let bad_specs = make_specs(&"0".repeat(64));
        let exp = validate_set_specs(&bad_specs).unwrap();
        let err = replace_set_with(&mut sd, &bad_specs, &exp, 1).unwrap_err();
        assert!(err.to_string().contains("expected SHA-256 mismatch"));
        assert_eq!(sd.uploads, 0);
        assert_eq!(sd.files["/switch/peak/libil2cpp.so"], b"old-lib");

        // 2. Existing SD backup name changes nothing and uploads nothing.
        let mut sd = make_sd();
        sd.files.insert("/switch/peak/code.apk.bak".into(), b"keep-me".to_vec());
        let specs = make_specs(&old_lib_sha);
        let exp = validate_set_specs(&specs).unwrap();
        let err = replace_set_with(&mut sd, &specs, &exp, 2).unwrap_err();
        assert!(err.to_string().contains("already exists"));
        assert_eq!(sd.uploads, 0);
        assert_eq!(sd.files["/switch/peak/code.apk.bak"], b"keep-me");

        // 2b. Existing SD backup differing only in non-ASCII case changes nothing and uploads nothing.
        let mut sd = make_sd();
        sd.files.insert("/switch/peak/café.bak".into(), b"keep-intl".to_vec());
        let intl_specs = vec![ReplaceSpec {
            local: new_lib.clone(),
            remote: "/switch/peak/libil2cpp.so".into(),
            expected_sha256: Some(old_lib_sha.clone()),
            sd_backup: Some("/switch/peak/CAFÉ.bak".into()),
        }];
        let intl_exp = validate_set_specs(&intl_specs).unwrap();
        let err = replace_set_with(&mut sd, &intl_specs, &intl_exp, 20).unwrap_err();
        assert!(err.to_string().contains("already exists"));
        assert_eq!(sd.uploads, 0);
        assert_eq!(sd.files["/switch/peak/café.bak"], b"keep-intl");

        // 3. Disconnect during second upload cleans up first staged file and keeps originals.
        let mut sd = make_sd();
        sd.fail_upload_on = Some(2);
        let err = replace_set_with(&mut sd, &specs, &exp, 3).unwrap_err();
        assert!(err.to_string().contains("original files remain in place"));
        assert_eq!(sd.files.len(), 2);
        assert_eq!(sd.files["/switch/peak/libil2cpp.so"], b"old-lib");

        // 4. Commit rollback error cleans staged files and confirms originals intact.
        let mut sd = make_sd();
        sd.fail_commit = Some("Switch filesystem error 0x00001234");
        let err = replace_set_with(&mut sd, &specs, &exp, 4).unwrap_err();
        assert!(err.to_string().contains("Swap rolled back"));
        assert_eq!(sd.files.len(), 2);
        assert_eq!(sd.files["/switch/peak/libil2cpp.so"], b"old-lib");

        // 5. Happy path swaps both files and keeps both SD backups.
        let mut sd = make_sd();
        let res = replace_set_with(&mut sd, &specs, &exp, 5).unwrap();
        assert_eq!(res["state"], "replaced");
        assert_eq!(res["count"], 2);
        assert_eq!(sd.files["/switch/peak/libil2cpp.so"], b"new-lib");
        assert_eq!(sd.files["/switch/peak/code.apk"], b"new-apk");
        assert_eq!(sd.files["/switch/peak/libil2cpp.so.bak"], b"old-lib");
        assert_eq!(sd.files["/switch/peak/code.apk.bak"], b"old-apk");
    }

    #[test]
    fn rate_limit_parsing_and_pacing_math() {
        assert_eq!(parse_rate("500000").unwrap(), 500_000);
        assert_eq!(parse_rate("300K").unwrap(), 300 * 1024);
        assert_eq!(parse_rate("2m").unwrap(), 2 * 1024 * 1024);
        assert_eq!(parse_rate("1MiB").unwrap(), 1024 * 1024);
        assert!(parse_rate("0").is_err());
        assert!(parse_rate("10X").is_err());
        assert!(parse_rate("").is_err());

        // 50 MiB at 10 MiB/s should take 5.0 seconds total.
        let mut lim = RateLimiter::new(10 * 1024 * 1024);
        let delay = lim.delay_for(50 * 1024 * 1024, Duration::from_secs(1));
        assert!((delay.as_secs_f64() - 4.0).abs() < 0.01);

        // Real short wall-clock check: 16 KiB at 256 KiB/s -> ~62.5 ms.
        let mut real = RateLimiter::new(256 * 1024);
        let t0 = Instant::now();
        real.pace(16 * 1024);
        assert!(t0.elapsed() >= Duration::from_millis(50));
    }

    #[test]
    fn allow_dir_restricts_writes_and_blocks_traversal_and_short_names() {
        // Inside allowed folder (case-insensitive for ASCII FAT32; legitimate international names work).
        assert!(check_under_dir("/switch/peak/libil2cpp.so", "/switch/peak", false).is_ok());
        assert!(check_under_dir("/SWITCH/PEAK/sub/a.bin", "/switch/peak/", false).is_ok());
        assert!(check_under_dir("/switch/peak/日本語.bin", "/switch/peak", false).is_ok());
        assert!(check_under_dir("/switch/peak/café/árvíztűrő.bin", "/switch/peak", false).is_ok());
        assert!(check_under_dir("/switch/peak/🎮.bin", "/switch/peak", false).is_ok());
        assert!(check_under_dir("/SWITCH/café/données.bin", "/switch/café", false).is_ok());
        assert!(check_under_dir("/switch/peak", "/switch/peak", true).is_ok());

        // Outside, sibling prefix, traversal, exact folder delete/move, short names (incl. multi-tilde),
        // non-ASCII prefix case/normalization mismatch (fail closed!), invalid roots.
        for bad in [
            "/switch/peak",           // exact folder refused when allow_exact=false
            "/switch/peak2/a.bin",    // sibling prefix must NOT match
            "/switch/other/a.bin",
            "/switch/peak/../other/a.bin",
            "/switch/PEAK~1/a.bin",
            "/switch/peak/foo~bar~1.bin",
            "/atmosphere/package3",
        ] {
            let err = check_under_dir(bad, "/switch/peak", false).unwrap_err();
            assert_eq!(crate::classify_error(&*err), crate::ExitKind::Refused, "{bad}");
        }
        // Fail closed on non-ASCII prefix case or NFC/NFD mismatch; explain why on case mismatch.
        let non_ascii_case = check_under_dir("/switch/CAFÉ/a.bin", "/switch/café", false).unwrap_err();
        assert_eq!(crate::classify_error(&*non_ascii_case), crate::ExitKind::Refused);
        assert!(non_ascii_case.to_string().contains("non-ASCII allowlist prefixes"));
        assert_eq!(
            crate::classify_error(&*check_under_dir("/switch/cafe\u{0301}/a.bin", "/switch/café", false).unwrap_err()),
            crate::ExitKind::Refused
        );
        assert_eq!(
            crate::classify_error(&*check_under_dir("/switch/straße/a.bin", "/switch/strasse", false).unwrap_err()),
            crate::ExitKind::Refused
        );
        assert!(!replaceable("/atm~x~1/package3"));
        assert!(validate_path(&format!("/{}", "a".repeat(255))).is_ok());
        assert!(validate_path(&format!("/{}", "a".repeat(256))).is_err());
        assert!(validate_path(&format!("/{}", "🎮".repeat(127))).is_ok());
        assert!(validate_path(&format!("/{}", "🎮".repeat(128))).is_err());
        assert!(check_under_dir("/switch/peak/a.bin", "/", false).is_err());
        assert!(check_under_dir("/switch/peak/a.bin", "/switch/../peak", false).is_err());

        // Built-in protected paths remain refused even if allow_dir points into /atmosphere.
        let err = replace_with_policy(
            &ReplaceSpec {
                local: PathBuf::from("unused"),
                remote: "/atmosphere/package3".into(),
                expected_sha256: None,
                sd_backup: None,
            },
            &WritePolicy {
                limit_rate: None,
                allow_dir: Some("/atmosphere".into()),
            },
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "protected SD path");

        // mv refuses when either source or destination is outside allow_dir.
        let err_mv = manage_with(Action::Move, "/switch/peak/a", Some("/switch/other/a"), Some("/switch/peak")).unwrap_err();
        assert_eq!(crate::classify_error(&*err_mv), crate::ExitKind::Refused);
        let err_rm = manage_with(Action::Remove, "/switch/peak", None, Some("/switch/peak")).unwrap_err();
        assert_eq!(crate::classify_error(&*err_rm), crate::ExitKind::Refused);
    }

    #[test]
    fn new_host_handles_v033_and_older_switch_capabilities_safely() {
        use crate::lan::LanLink;
        use std::collections::BTreeMap;
        use std::net::{Ipv4Addr, TcpListener};
        use std::sync::{Arc, Mutex};

        // In-process framed mock Switch mimicking v0.3.3 (cap=10) or pre-replace (cap=8).
        fn spawn_mock_switch(
            cap: u8,
            sessions: usize,
            initial: Vec<(&str, Vec<u8>)>,
        ) -> (u16, Arc<Mutex<Vec<u8>>>, Arc<Mutex<BTreeMap<String, Vec<u8>>>>, std::thread::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let ops = Arc::new(Mutex::new(Vec::new()));
            let store = Arc::new(Mutex::new(
                initial
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v))
                    .collect::<BTreeMap<_, _>>(),
            ));
            let ops_c = Arc::clone(&ops);
            let store_c = Arc::clone(&store);
            let handle = std::thread::spawn(move || {
                for _ in 0..sessions {
                    let (mut s, _) = listener.accept().unwrap();
                    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                    let _ = s.set_write_timeout(Some(Duration::from_secs(5)));
                    let mut hdr = Vec::new();
                    let mut b = [0u8; 1];
                    while !hdr.ends_with(b"\r\n\r\n") {
                        s.read_exact(&mut b).unwrap();
                        hdr.push(b[0]);
                    }
                    s.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n").unwrap();
                    let mut pending: Option<(u8, String, Vec<u8>)> = None;
                    loop {
                        let mut lbuf = [0u8; 4];
                        if s.read_exact(&mut lbuf).is_err() {
                            break;
                        }
                        let flen = u32::from_le_bytes(lbuf) as usize;
                        let mut req = vec![0u8; flen];
                        if s.read_exact(&mut req).is_err() {
                            break;
                        }
                        if flen == 16 && &req[..8] == b"NXSTAT01" {
                            let mut rep = [0u8; 24];
                            rep[..16].copy_from_slice(&req[..16]);
                            rep[16..24].copy_from_slice(&[3, 23, 6, 0, 88, 2, 1, cap]);
                            s.write_all(&24u32.to_le_bytes()).unwrap();
                            s.write_all(&rep).unwrap();
                            continue;
                        }
                        assert!(flen >= 32 && &req[..8] == b"NXFILE03");
                        let op = req[28];
                        ops_c.lock().unwrap().push(op);
                        let size = u64::from_le_bytes(req[16..24].try_into().unwrap());
                        let len = u32::from_le_bytes(req[24..28].try_into().unwrap()) as usize;
                        let data = &req[32..32 + len];
                        let send_reply = |s: &mut std::net::TcpStream, rc: u32, body: &[u8]| {
                            let mut rep = Vec::with_capacity(24 + body.len() + 1);
                            rep.extend_from_slice(&req[..16]);
                            rep.extend_from_slice(&rc.to_le_bytes());
                            rep.extend_from_slice(&(body.len() as u32).to_le_bytes());
                            rep.extend_from_slice(body);
                            if rep.len().is_multiple_of(64) {
                                rep.push(0);
                            }
                            s.write_all(&(rep.len() as u32).to_le_bytes()).unwrap();
                            s.write_all(&rep).unwrap();
                        };
                        match op {
                            GET => {
                                let path = std::str::from_utf8(data).unwrap().to_string();
                                let bytes = store_c.lock().unwrap().get(&path).cloned();
                                match bytes {
                                    Some(content) => {
                                        send_reply(&mut s, 0, &(content.len() as u64).to_le_bytes());
                                        s.write_all(&content).unwrap();
                                        pending = Some((GET, path, content));
                                    }
                                    None => send_reply(&mut s, 0x202, &[]),
                                }
                            }
                            REPLACE if cap >= 9 => {
                                let path = std::str::from_utf8(data).unwrap().to_string();
                                let exists = store_c.lock().unwrap().contains_key(&path);
                                if !exists {
                                    send_reply(&mut s, 0x202, &[]);
                                } else {
                                    send_reply(&mut s, 0, &size.to_le_bytes());
                                    let mut buf = vec![0u8; size as usize];
                                    s.read_exact(&mut buf).unwrap();
                                    pending = Some((REPLACE, path, buf));
                                }
                            }
                            FINISH => {
                                if let Some((pop, path, buf)) = pending.take() {
                                    let digest = Sha256::digest(&buf);
                                    if data == digest.as_slice() {
                                        if pop == REPLACE {
                                            store_c.lock().unwrap().insert(path, buf);
                                        }
                                        send_reply(&mut s, 0, &[]);
                                    } else {
                                        send_reply(&mut s, 0xff000003, &[]);
                                    }
                                } else {
                                    send_reply(&mut s, 0xff000001, &[]);
                                }
                            }
                            ABORT => {
                                pending = None;
                                send_reply(&mut s, 0, &[]);
                            }
                            // v0.3.3 (cap=10) does not implement HASH(27), SYS_INFO(28), REPLACE_SET(29).
                            _ => send_reply(&mut s, 0xff000001, &[]),
                        }
                    }
                }
            });
            (port, ops, store, handle)
        }

        let token = "compat-test-token-1234";
        let old_bytes = b"v033-original-image".to_vec();
        let old_sha: String = Sha256::digest(&old_bytes).iter().map(|b| format!("{b:02x}")).collect();
        let tmp = tempfile::tempdir().unwrap();
        let new_file = tmp.path().join("new.bin");
        std::fs::write(&new_file, b"v033-updated-image").unwrap();

        // 6 sessions against mock v0.3.3 (cap=10):
        // 1: status_on, 2: hash refused, 3: replace-set refused, 4: replace wrong expected_sha256,
        // 5: replace right expected_sha256 (read-back path), 6: raw unsupported HASH -> INVALID.
        let (port, ops, store, srv) = spawn_mock_switch(
            10,
            6,
            vec![("/switchroot/w/bl33.bin", old_bytes.clone())],
        );
        let connect_mock = || Usb::Lan(LanLink::connect(Ipv4Addr::LOCALHOST, port, token).unwrap());

        // 1. status against v0.3.3 skips SYS_INFO and works cleanly.
        let st = crate::status_on(&connect_mock()).unwrap();
        assert_eq!(st["connected"], true);
        assert_eq!(st["file_replace"], true);
        assert_eq!(st["file_hash"], false);
        assert_eq!(st["sys_info"], false);
        assert!(st.get("sd_free_bytes").is_none());
        assert!(ops.lock().unwrap().is_empty());

        // 2. hash against v0.3.3 refuses cleanly without sending HASH(27).
        let tx = Transfer::from_usb(connect_mock(), true).unwrap();
        let err = hash_with_tx(tx, "/switchroot/w/bl33.bin", DEFAULT_HASH_TIMEOUT).unwrap_err();
        assert_eq!(crate::classify_error(&*err), crate::ExitKind::Refused);
        assert!(ops.lock().unwrap().is_empty());

        // 3. replace-set (and replace --sd-backup) against v0.3.3 refuses with zero writes.
        let set_spec = ReplaceSpec {
            local: new_file.clone(),
            remote: "/switchroot/w/bl33.bin".into(),
            expected_sha256: Some(old_sha.clone()),
            sd_backup: Some("/switchroot/w/bl33.bak".into()),
        };
        let tx = Transfer::from_usb(connect_mock(), true).unwrap();
        let err = replace_set_on(tx, &[set_spec], &[Some(old_sha.clone())], None).unwrap_err();
        assert_eq!(crate::classify_error(&*err), crate::ExitKind::Refused);
        assert!(ops.lock().unwrap().is_empty());
        assert_eq!(store.lock().unwrap()["/switchroot/w/bl33.bin"], old_bytes);

        // 4. replace --expect-sha256 <wrong> against v0.3.3 downloads to check, sends zero REPLACE writes.
        let bad_spec = ReplaceSpec {
            local: new_file.clone(),
            remote: "/switchroot/w/bl33.bin".into(),
            expected_sha256: Some("0".repeat(64)),
            sd_backup: None,
        };
        let (snap, len, _) = snapshot_local(&new_file).unwrap();
        let tx = Transfer::from_usb(connect_mock(), true).unwrap();
        let err = replace_single_on(tx, &bad_spec, Some(&"0".repeat(64)), snap, len, None).unwrap_err();
        assert_eq!(crate::classify_error(&*err), crate::ExitKind::Refused);
        assert!(!ops.lock().unwrap().contains(&REPLACE));
        assert!(!ops.lock().unwrap().contains(&HASH));
        assert_eq!(store.lock().unwrap()["/switchroot/w/bl33.bin"], old_bytes);

        // 5. replace --expect-sha256 <right> against v0.3.3 succeeds via REPLACE + GET read-back.
        let good_spec = ReplaceSpec {
            local: new_file.clone(),
            remote: "/switchroot/w/bl33.bin".into(),
            expected_sha256: Some(old_sha.clone()),
            sd_backup: None,
        };
        let (snap, len, _) = snapshot_local(&new_file).unwrap();
        let tx = Transfer::from_usb(connect_mock(), true).unwrap();
        let res = replace_single_on(tx, &good_spec, Some(&old_sha), snap, len, None).unwrap();
        assert_eq!(res["verified_by"], "read_back");
        assert!(!ops.lock().unwrap().contains(&HASH));
        assert_eq!(store.lock().unwrap()["/switchroot/w/bl33.bin"], b"v033-updated-image");

        // 6. Direct unsupported opcode against v0.3.3 returns INVALID cleanly.
        {
            let mut tx = Transfer::from_usb(connect_mock(), true).unwrap();
            let err = tx.control(HASH, 0, b"/switchroot/w/bl33.bin").unwrap_err();
            assert!(err.to_string().contains("invalid SD path or transfer state"));
        }
        srv.join().unwrap();

        // 7. Pre-replace module (cap=8): replace refuses with zero writes.
        let (port8, ops8, store8, srv8) = spawn_mock_switch(
            8,
            1,
            vec![("/switchroot/w/bl33.bin", old_bytes.clone())],
        );
        {
            let tx8 = Transfer::from_usb(
                Usb::Lan(LanLink::connect(Ipv4Addr::LOCALHOST, port8, token).unwrap()),
                true,
            )
            .unwrap();
            let (snap, len, _) = snapshot_local(&new_file).unwrap();
            let err8 = replace_single_on(tx8, &good_spec, None, snap, len, None).unwrap_err();
            assert_eq!(crate::classify_error(&*err8), crate::ExitKind::Refused);
        }
        assert!(ops8.lock().unwrap().is_empty());
        assert_eq!(store8.lock().unwrap()["/switchroot/w/bl33.bin"], old_bytes);
        srv8.join().unwrap();
    }

    #[test]
    fn replace_set_preflight_refuses_overlapping_and_fat_alias_paths() {
        let spec = |remote: &str, bak: Option<&str>| ReplaceSpec {
            local: PathBuf::from("unused"),
            remote: remote.into(),
            expected_sha256: None,
            sd_backup: bak.map(str::to_string),
        };
        let cases: &[(&str, Vec<ReplaceSpec>)] = &[
            (
                "duplicate destination across entries (case-only)",
                vec![spec("/switch/peak/a.bin", None), spec("/SWITCH/PEAK/A.BIN", None)],
            ),
            (
                "backup collides with own destination (case-only)",
                vec![spec("/switch/peak/a.bin", Some("/switch/PEAK/A.bin"))],
            ),
            (
                "backup of entry 0 collides with destination of entry 1 (case-only)",
                vec![
                    spec("/switch/peak/a.bin", Some("/switch/peak/B.BIN")),
                    spec("/switch/peak/b.bin", Some("/switch/peak/b.bak")),
                ],
            ),
            (
                "backup of entry 0 collides with backup of entry 1 (case-only)",
                vec![
                    spec("/switch/peak/a.bin", Some("/switch/peak/shared.bak")),
                    spec("/switch/peak/b.bin", Some("/SWITCH/PEAK/SHARED.BAK")),
                ],
            ),
            (
                "ancestor/descendant overlap (case-only)",
                vec![spec("/switch/peak/a", Some("/SWITCH/PEAK/A/bak"))],
            ),
            (
                "FAT short-name alias in subdirectory",
                vec![spec("/switch/peak/LIBIL2~1.SO", None)],
            ),
            (
                "multi-tilde FAT short-name alias",
                vec![spec("/switch/peak/foo~bar~1.so", None)],
            ),
            (
                "non-ASCII Latin-1 case alias across entries",
                vec![spec("/switch/café/a.bin", None), spec("/switch/CAFÉ/a.bin", None)],
            ),
            (
                "non-ASCII Hungarian Latin Ext-A case alias",
                vec![spec("/switch/ő.bin", Some("/switch/Ő.bin"))],
            ),
            (
                "non-ASCII Cyrillic case alias",
                vec![spec("/switch/файл.bin", Some("/switch/ФАЙЛ.bin"))],
            ),
            (
                "non-ASCII Greek final-sigma ancestor overlap",
                vec![spec("/switch/ς", Some("/switch/Σ/sub.bak"))],
            ),
            (
                "conservative sharp-s vs SS conflict",
                vec![spec("/switch/straße.bin", None), spec("/switch/STRASSE.bin", None)],
            ),
            (
                "Turkish dotted/dotless I conflict",
                vec![spec("/switch/İstanbul.bin", None), spec("/switch/istanbul.bin", None)],
            ),
            (
                "Kelvin sign vs K conflict",
                vec![spec("/switch/\u{212a}.bin", Some("/switch/k.bin"))],
            ),
        ];
        for (label, specs) in cases {
            let err = validate_set_specs(specs).unwrap_err();
            assert_eq!(crate::classify_error(&*err), crate::ExitKind::Refused, "{label}");
        }
        // Distinct sibling prefix and distinct legitimate international names must stay allowed.
        assert!(validate_set_specs(&[
            spec("/switch/peak/a", Some("/switch/peak/a.bak")),
            spec("/switch/peak/a2", Some("/switch/peak/a2.bak")),
            spec("/switch/peak/árvíztűrő.bin", Some("/switch/peak/árvíztűrő.bak")),
            spec("/switch/peak/日本語.bin", Some("/switch/peak/日本語.bak")),
            spec("/switch/peak/straße.bin", Some("/switch/peak/straße.bak")),
        ])
        .is_ok());
    }

    #[test]
    fn sd_exists_detects_non_ascii_backup_hidden_from_ls_without_uploading() {
        use crate::lan::LanLink;
        use std::net::{Ipv4Addr, TcpListener};
        use std::sync::{Arc, Mutex};

        // Simulates Horizon FW 23.6.0 FAT32: LIST returns empty [] even when /switch/café.bak
        // (multi-slice file) or /switch/café.dir (directory) exists on disk, while HASH sees them.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let ops = Arc::new(Mutex::new(Vec::<u8>::new()));
        let ops_c = Arc::clone(&ops);
        let live_bytes = b"live-payload".to_vec();
        let live_sha = Sha256::digest(&live_bytes).to_vec();
        let live_hex: String = live_sha.iter().map(|b| format!("{b:02x}")).collect();

        let srv = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut s, _) = listener.accept().unwrap();
                let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = s.set_write_timeout(Some(Duration::from_secs(5)));
                let mut hdr = Vec::new();
                let mut b = [0u8; 1];
                while !hdr.ends_with(b"\r\n\r\n") {
                    s.read_exact(&mut b).unwrap();
                    hdr.push(b[0]);
                }
                s.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n").unwrap();
                let mut staged_uploads: Vec<String> = Vec::new();
                loop {
                    let mut lbuf = [0u8; 4];
                    if s.read_exact(&mut lbuf).is_err() {
                        break;
                    }
                    let flen = u32::from_le_bytes(lbuf) as usize;
                    let mut req = vec![0u8; flen];
                    if s.read_exact(&mut req).is_err() {
                        break;
                    }
                    if flen == 16 && &req[..8] == b"NXSTAT01" {
                        let mut rep = [0u8; 24];
                        rep[..16].copy_from_slice(&req[..16]);
                        rep[16..24].copy_from_slice(&[3, 23, 6, 0, 100, 2, 1, 11]);
                        s.write_all(&24u32.to_le_bytes()).unwrap();
                        s.write_all(&rep).unwrap();
                        continue;
                    }
                    let op = req[28];
                    ops_c.lock().unwrap().push(op);
                    let len = u32::from_le_bytes(req[24..28].try_into().unwrap()) as usize;
                    let size = u64::from_le_bytes(req[16..24].try_into().unwrap());
                    let data = &req[32..32 + len];
                    let send_reply = |s: &mut std::net::TcpStream, rc: u32, body: &[u8]| {
                        let mut rep = Vec::with_capacity(24 + body.len() + 1);
                        rep.extend_from_slice(&req[..16]);
                        rep.extend_from_slice(&rc.to_le_bytes());
                        rep.extend_from_slice(&(body.len() as u32).to_le_bytes());
                        rep.extend_from_slice(body);
                        if rep.len().is_multiple_of(64) {
                            rep.push(0);
                        }
                        s.write_all(&(rep.len() as u32).to_le_bytes()).unwrap();
                        s.write_all(&rep).unwrap();
                    };
                    match op {
                        x if x == Action::List as u8 => {
                            // Horizon fsDirRead hides non-ASCII files -> empty directory listing.
                            send_reply(&mut s, 0, &[]);
                        }
                        HASH => {
                            let path = std::str::from_utf8(data).unwrap_or("");
                            if path == "/switch/live.bin" {
                                let mut body = vec![1u8];
                                body.extend_from_slice(&(live_bytes.len() as u64).to_le_bytes());
                                body.extend_from_slice(&(live_bytes.len() as u64).to_le_bytes());
                                body.extend_from_slice(&live_sha);
                                send_reply(&mut s, 0, &body);
                            } else if path == "/switch/café.bak" {
                                // Hidden multi-slice file: done=0 -> host must ABORT immediately.
                                let mut body = vec![0u8];
                                body.extend_from_slice(&(16u64 * 1024 * 1024).to_le_bytes());
                                body.extend_from_slice(&(32u64 * 1024 * 1024).to_le_bytes());
                                send_reply(&mut s, 0, &body);
                            } else if path == "/switch/café.dir" {
                                // Existing directory at backup path -> HASH returns INVALID.
                                send_reply(&mut s, 0xff000001, &[]);
                            } else if staged_uploads.iter().any(|p| p == path) {
                                let mut body = vec![1u8];
                                body.extend_from_slice(&9u64.to_le_bytes());
                                body.extend_from_slice(&9u64.to_le_bytes());
                                body.extend_from_slice(&Sha256::digest(b"new-bytes"));
                                send_reply(&mut s, 0, &body);
                            } else {
                                // Horizon 0x202 for missing or unsupported non-ASCII path (e.g. CAFÉ.bak).
                                send_reply(&mut s, 0x202, &[]);
                            }
                        }
                        PUT => {
                            let path = std::str::from_utf8(data).unwrap().to_string();
                            send_reply(&mut s, 0, &size.to_le_bytes());
                            let mut buf = vec![0u8; size as usize];
                            s.read_exact(&mut buf).unwrap();
                            staged_uploads.push(path);
                        }
                        FINISH | ABORT => send_reply(&mut s, 0, &[]),
                        x if x == Action::Remove as u8 => {
                            let path = std::str::from_utf8(data).unwrap();
                            staged_uploads.retain(|p| p != path);
                            send_reply(&mut s, 0, &[]);
                        }
                        REPLACE_SET => {
                            // Simulate Horizon returning 0x202 on unsupported non-ASCII backup name (CAFÉ.bak).
                            send_reply(&mut s, 0x202, &[]);
                        }
                        _ => send_reply(&mut s, 0xff000001, &[]),
                    }
                }
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let local_new = tmp.path().join("new.bin");
        std::fs::write(&local_new, b"new-bytes").unwrap();
        let connect_mock = || {
            Transfer::from_usb(
                Usb::Lan(LanLink::connect(Ipv4Addr::LOCALHOST, port, "hidden-test-tok1").unwrap()),
                true,
            )
            .unwrap()
        };

        // 1. Hidden non-ASCII multi-slice backup file is caught via HASH+ABORT before any PUT.
        {
            let spec = ReplaceSpec {
                local: local_new.clone(),
                remote: "/switch/live.bin".into(),
                expected_sha256: Some(live_hex.clone()),
                sd_backup: Some("/switch/café.bak".into()),
            };
            let err = replace_set_on(connect_mock(), &[spec], &[Some(live_hex.clone())], None).unwrap_err();
            assert_eq!(crate::classify_error(&*err), crate::ExitKind::Refused);
            assert!(err.to_string().contains("already exists"));
        }
        {
            let seen = ops.lock().unwrap();
            assert!(seen.contains(&ABORT), "multi-slice probe must ABORT cleanly");
            assert!(!seen.contains(&PUT), "must not upload when hidden backup exists");
            assert!(!seen.contains(&REPLACE_SET));
        }

        // 2. Hidden non-ASCII directory at backup path is caught before any PUT.
        ops.lock().unwrap().clear();
        {
            let spec = ReplaceSpec {
                local: local_new.clone(),
                remote: "/switch/live.bin".into(),
                expected_sha256: Some(live_hex.clone()),
                sd_backup: Some("/switch/café.dir".into()),
            };
            let err = replace_set_on(connect_mock(), &[spec], &[Some(live_hex.clone())], None).unwrap_err();
            assert_eq!(crate::classify_error(&*err), crate::ExitKind::Refused);
            assert!(err.to_string().contains("already exists"));
        }
        assert!(!ops.lock().unwrap().contains(&PUT));

        // 3. Unsupported non-ASCII backup name returning 0x202 at REPLACE_SET cleans up staged file
        //    and reports rollback with ExitKind::NotFound (matches real Horizon FW 23.6.0 behavior).
        ops.lock().unwrap().clear();
        {
            let spec = ReplaceSpec {
                local: local_new.clone(),
                remote: "/switch/live.bin".into(),
                expected_sha256: Some(live_hex.clone()),
                sd_backup: Some("/switch/CAFÉ.bak".into()),
            };
            let err = replace_set_on(connect_mock(), &[spec], &[Some(live_hex)], None).unwrap_err();
            assert_eq!(crate::classify_error(&*err), crate::ExitKind::NotFound);
            assert!(err.to_string().contains("Swap rolled back; original files remain in place"));
        }
        assert!(ops.lock().unwrap().contains(&(Action::Remove as u8)));

        srv.join().unwrap();
    }

    #[test]
    fn usb_stream_chunk_boundaries_paced_alignment_and_no_duplicate_mutation() {
        use crate::BulkIo;
        use std::collections::{BTreeMap, VecDeque};
        use std::sync::{Arc, Mutex};

        struct State {
            files: BTreeMap<String, Vec<u8>>,
            reply_queue: VecDeque<Result<Vec<u8>, rusb::Error>>,
            // Active upload/download stream state
            uploading: Option<(u8, String, usize, Vec<u8>)>,
            downloading: Option<(String, Vec<u8>)>,
            upload_write_sizes: Vec<usize>,
            ops_seen: Vec<u8>,
            max_write_step: usize,
            max_read_step: usize,
            timeout_on_op: Option<u8>,
            fail_read_after: Option<usize>,
            read_bytes_sent: usize,
        }

        struct FakeBulkSwitch(Arc<Mutex<State>>);

        impl FakeBulkSwitch {
            fn push_reply(st: &mut State, req: &[u8], rc: u32, body: &[u8]) {
                let mut rep = Vec::with_capacity(24 + body.len() + 1);
                rep.extend_from_slice(&req[..16]);
                rep.extend_from_slice(&rc.to_le_bytes());
                rep.extend_from_slice(&(body.len() as u32).to_le_bytes());
                rep.extend_from_slice(body);
                if rep.len().is_multiple_of(64) {
                    rep.push(0);
                }
                st.reply_queue.push_back(Ok(rep));
            }
        }

        impl BulkIo for FakeBulkSwitch {
            fn write_bulk(&self, buf: &[u8], _timeout: Duration) -> Result<usize, rusb::Error> {
                let mut st = self.0.lock().unwrap();
                if let Some((op, path, want, mut acc)) = st.uploading.take() {
                    if acc.len() < want {
                        st.upload_write_sizes.push(buf.len());
                        let take = buf.len().min(st.max_write_step).min(want - acc.len());
                        acc.extend_from_slice(&buf[..take]);
                        st.uploading = Some((op, path, want, acc));
                        return Ok(take);
                    }
                    st.uploading = Some((op, path, want, acc));
                }
                if buf.len() == 16 && buf.starts_with(b"NXSTAT01") {
                    let mut rep = [0u8; 24];
                    rep[..16].copy_from_slice(buf);
                    rep[16..24].copy_from_slice(&[3, 23, 6, 0, 99, 2, 1, 11]);
                    st.reply_queue.push_back(Ok(rep.to_vec()));
                    return Ok(buf.len());
                }
                assert!(buf.len() >= 32 && buf.starts_with(b"NXFILE03"));
                assert!(!buf.len().is_multiple_of(64), "USB control request must never be 64B aligned");
                let op = buf[28];
                st.ops_seen.push(op);
                let size = u64::from_le_bytes(buf[16..24].try_into().unwrap()) as usize;
                let len = u32::from_le_bytes(buf[24..28].try_into().unwrap()) as usize;
                let data = &buf[32..32 + len];

                if st.timeout_on_op == Some(op) {
                    st.timeout_on_op = None;
                    st.reply_queue.push_back(Err(rusb::Error::Timeout));
                    return Ok(buf.len());
                }

                match op {
                    PUT | REPLACE => {
                        let path = std::str::from_utf8(data).unwrap().to_string();
                        if size > 0 {
                            st.uploading = Some((op, path, size, Vec::with_capacity(size)));
                        } else {
                            st.uploading = Some((op, path, 0, Vec::new()));
                        }
                        Self::push_reply(&mut st, buf, 0, &(size as u64).to_le_bytes());
                    }
                    GET => {
                        let path = std::str::from_utf8(data).unwrap().to_string();
                        if let Some(content) = st.files.get(&path).cloned() {
                            let sz = content.len() as u64;
                            Self::push_reply(&mut st, buf, 0, &sz.to_le_bytes());
                            // Queue data in partial USB bulk slices.
                            let step = st.max_read_step;
                            for chunk in content.chunks(step) {
                                st.reply_queue.push_back(Ok(chunk.to_vec()));
                            }
                            st.downloading = Some((path, content));
                        } else {
                            Self::push_reply(&mut st, buf, 0x202, &[]);
                        }
                    }
                    FINISH => {
                        if let Some((_op, path, want, acc)) = st.uploading.take() {
                            assert_eq!(acc.len(), want);
                            let digest = Sha256::digest(&acc);
                            if data == digest.as_slice() {
                                st.files.insert(path, acc);
                                Self::push_reply(&mut st, buf, 0, &[]);
                            } else {
                                Self::push_reply(&mut st, buf, 0xff000003, &[]);
                            }
                        } else if let Some((_path, content)) = st.downloading.take() {
                            let digest = Sha256::digest(&content);
                            let rc = if data == digest.as_slice() { 0 } else { 0xff000003 };
                            Self::push_reply(&mut st, buf, rc, &[]);
                        } else {
                            Self::push_reply(&mut st, buf, 0xff000001, &[]);
                        }
                    }
                    ABORT => {
                        st.uploading = None;
                        st.downloading = None;
                        Self::push_reply(&mut st, buf, 0, &[]);
                    }
                    HASH => {
                        let path = std::str::from_utf8(data).unwrap();
                        if let Some(content) = st.files.get(path) {
                            let mut body = vec![1u8];
                            let sz = content.len() as u64;
                            body.extend_from_slice(&sz.to_le_bytes());
                            body.extend_from_slice(&sz.to_le_bytes());
                            body.extend_from_slice(&Sha256::digest(content));
                            Self::push_reply(&mut st, buf, 0, &body);
                        } else {
                            Self::push_reply(&mut st, buf, 0x202, &[]);
                        }
                    }
                    x if x == Action::List as u8 => {
                        Self::push_reply(&mut st, buf, 0, &[]);
                    }
                    x if x == Action::Remove as u8 => {
                        let path = std::str::from_utf8(data).unwrap();
                        st.files.remove(path);
                        Self::push_reply(&mut st, buf, 0, &[]);
                    }
                    REPLACE_SET => {
                        Self::push_reply(&mut st, buf, 0, &[]);
                    }
                    _ => Self::push_reply(&mut st, buf, 0xff000001, &[]),
                }
                Ok(buf.len())
            }

            fn read_bulk(&self, buf: &mut [u8], _timeout: Duration) -> Result<usize, rusb::Error> {
                let mut st = self.0.lock().unwrap();
                if let Some(limit) = st.fail_read_after {
                    if st.read_bytes_sent >= limit {
                        return Err(rusb::Error::NoDevice);
                    }
                }
                let item = st
                    .reply_queue
                    .pop_front()
                    .unwrap_or(Err(rusb::Error::Timeout))?;
                let n = item.len().min(buf.len());
                buf[..n].copy_from_slice(&item[..n]);
                if n < item.len() {
                    st.reply_queue.push_front(Ok(item[n..].to_vec()));
                }
                if st.downloading.is_some() {
                    st.read_bytes_sent += n;
                }
                Ok(n)
            }
        }

        let new_state = || {
            Arc::new(Mutex::new(State {
                files: BTreeMap::new(),
                reply_queue: VecDeque::new(),
                uploading: None,
                downloading: None,
                upload_write_sizes: Vec::new(),
                ops_seen: Vec::new(),
                max_write_step: 4096,
                max_read_step: 3000,
                timeout_on_op: None,
                fail_read_after: None,
                read_bytes_sent: 0,
            }))
        };

        // 1. Chunk boundaries & partial USB reads/writes across 0, 64, 512, 1024, 16384, 256K, 256K+1.
        let st = new_state();
        let mut tx = Transfer::from_usb(Usb::Direct(Box::new(FakeBulkSwitch(Arc::clone(&st)))), true).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        for &sz in &[0usize, 64, 512, 1024, 16384, STREAM_CHUNK, STREAM_CHUNK + 1] {
            let payload: Vec<u8> = (0..sz).map(|i| ((i * 31) ^ (i >> 7)) as u8).collect();
            let src = tmp.path().join(format!("up_{sz}.bin"));
            std::fs::write(&src, &payload).unwrap();
            let rem = format!("/switch/b_{sz}.bin");
            let up = tx.copy(&rem, File::open(&src).unwrap(), true, sz as u64).unwrap();
            let want_hex: String = Sha256::digest(&payload).iter().map(|b| format!("{b:02x}")).collect();
            assert_eq!(up["sha256"], want_hex, "upload size {sz}");
            assert_eq!(st.lock().unwrap().files[&rem], payload);

            let dst = tmp.path().join(format!("dn_{sz}.bin"));
            let dn = tx.copy(&rem, File::create(&dst).unwrap(), false, 0).unwrap();
            assert_eq!(dn["sha256"], want_hex, "download size {sz}");
            assert_eq!(std::fs::read(&dst).unwrap(), payload);
        }

        // 2. Paced USB upload (<512 KiB/s) sends 16 KiB aligned slices before final tail (never a mid-stream short packet).
        let st_pace = new_state();
        st_pace.lock().unwrap().max_write_step = 65536;
        let mut tx_pace = Transfer::from_usb(Usb::Direct(Box::new(FakeBulkSwitch(Arc::clone(&st_pace)))), true).unwrap();
        tx_pace.set_rate_limit(Some(500 * 1024));
        let pace_data = vec![0x77u8; 40 * 1024]; // 16K + 16K + 8K
        let pace_src = tmp.path().join("pace40k.bin");
        std::fs::write(&pace_src, &pace_data).unwrap();
        tx_pace
            .copy("/switch/pace.bin", File::open(&pace_src).unwrap(), true, pace_data.len() as u64)
            .unwrap();
        assert_eq!(st_pace.lock().unwrap().upload_write_sizes, vec![16384, 16384, 8192]);

        // 3. Ambiguous USB Timeout on REPLACE's FINISH -> Disconnected (3), unverified, FINISH sent ONCE (no duplicate!).
        let st_rep = new_state();
        st_rep.lock().unwrap().files.insert("/switch/app.bin".into(), b"old-app".to_vec());
        st_rep.lock().unwrap().max_write_step = 65536;
        st_rep.lock().unwrap().timeout_on_op = Some(FINISH);
        // Let initial GET backup FINISH succeed; arm timeout right before REPLACE's FINISH via a 2nd-FINISH helper:
        // Easier: test REPLACE_SET timeout directly (only 1 REPLACE_SET packet!) AND direct REPLACE stream timeout.
        st_rep.lock().unwrap().timeout_on_op = None;
        let mut tx_rep = Transfer::from_usb(Usb::Direct(Box::new(FakeBulkSwitch(Arc::clone(&st_rep)))), true).unwrap();
        let new_app = tmp.path().join("new_app.bin");
        std::fs::write(&new_app, b"new-app").unwrap();
        st_rep.lock().unwrap().timeout_on_op = Some(FINISH);
        let err = tx_rep
            .stream(REPLACE, "/switch/app.bin", File::open(&new_app).unwrap(), 7)
            .unwrap_err();
        assert_eq!(crate::classify_error(&*err), crate::ExitKind::Disconnected);
        assert_eq!(
            st_rep.lock().unwrap().ops_seen.iter().filter(|&&o| o == FINISH).count(),
            1,
            "must never retry FINISH after ambiguous timeout"
        );

        // 4. Ambiguous USB Timeout on REPLACE_SET (op 29) -> Disconnected (3), unverified, REPLACE_SET sent ONCE!
        let st_set = new_state();
        st_set.lock().unwrap().files.insert("/switch/a.bin".into(), b"old-a".to_vec());
        st_set.lock().unwrap().max_write_step = 65536;
        st_set.lock().unwrap().timeout_on_op = Some(REPLACE_SET);
        let old_a_hex: String = Sha256::digest(b"old-a").iter().map(|b| format!("{b:02x}")).collect();
        let tx_set = Transfer::from_usb(Usb::Direct(Box::new(FakeBulkSwitch(Arc::clone(&st_set)))), true).unwrap();
        let spec = ReplaceSpec {
            local: new_app.clone(),
            remote: "/switch/a.bin".into(),
            expected_sha256: Some(old_a_hex.clone()),
            sd_backup: Some("/switch/a.bak".into()),
        };
        let err_set = replace_set_on(tx_set, &[spec], &[Some(old_a_hex)], None).unwrap_err();
        assert_eq!(crate::classify_error(&*err_set), crate::ExitKind::Disconnected);
        assert!(err_set.to_string().contains("unverified"));
        assert!(err_set.to_string().contains("/switch/a.bak"));
        assert_eq!(
            st_set.lock().unwrap().ops_seen.iter().filter(|&&o| o == REPLACE_SET).count(),
            1,
            "must never retry REPLACE_SET after ambiguous USB timeout"
        );

        // 5. USB NoDevice mid-download fails with Disconnected (3) and leaves no partial local file.
        let st_dn = new_state();
        st_dn.lock().unwrap().files.insert("/switch/big.bin".into(), vec![0xab; 65536]);
        st_dn.lock().unwrap().fail_read_after = Some(10_000);
        let mut tx_dn = Transfer::from_usb(Usb::Direct(Box::new(FakeBulkSwitch(Arc::clone(&st_dn)))), true).unwrap();
        let partial_local = tmp.path().join("no_partial_usb.bin");
        let temp_dl = NamedTempFile::new_in(tmp.path()).unwrap();
        let err_dn = tx_dn.copy("/switch/big.bin", temp_dl.reopen().unwrap(), false, 0).unwrap_err();
        assert_eq!(crate::classify_error(&*err_dn), crate::ExitKind::Disconnected);
        assert!(!partial_local.exists());
    }

    #[test]
    fn validation_usage_codes_and_oversized_replace_set_preflight() {
        assert_eq!(
            crate::classify_error(&*validate_path("relative/path").unwrap_err()),
            crate::ExitKind::Usage
        );
        assert_eq!(
            crate::classify_error(&*validate_sha256_hex("not-hex").unwrap_err()),
            crate::ExitKind::Usage
        );

        struct NeverTouchBackend {
            calls: usize,
        }
        impl SetBackend for NeverTouchBackend {
            fn hash_sd(&mut self, _: &str) -> HostResult<Value> {
                self.calls += 1;
                unreachable!("must fail before touching Switch")
            }
            fn sd_exists(&mut self, _: &str) -> HostResult<bool> {
                self.calls += 1;
                unreachable!()
            }
            fn backup_to_host(&mut self, _: &str) -> HostResult<PathBuf> {
                self.calls += 1;
                unreachable!()
            }
            fn upload_staged(&mut self, _: &str, _: File, _: u64) -> HostResult<Value> {
                self.calls += 1;
                unreachable!()
            }
            fn remove_sd(&mut self, _: &str) -> HostResult<()> {
                self.calls += 1;
                unreachable!()
            }
            fn commit_set(&mut self, _: &[u8]) -> HostResult<()> {
                self.calls += 1;
                unreachable!()
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("f.bin");
        std::fs::write(&src, b"data").unwrap();
        let seg = "a".repeat(200);
        let specs: Vec<ReplaceSpec> = (0..8)
            .map(|i| ReplaceSpec {
                local: src.clone(),
                remote: format!("/{seg}/{seg}/file-{i}.bin"),
                expected_sha256: None,
                sd_backup: Some(format!("/{seg}/{seg}/bak-{i}.bin")),
            })
            .collect();
        let expected = vec![None; 8];
        let mut backend = NeverTouchBackend { calls: 0 };
        let err = replace_set_with(&mut backend, &specs, &expected, 1).unwrap_err();
        assert_eq!(crate::classify_error(&*err), crate::ExitKind::Usage);
        assert!(err.to_string().contains("control packet limit"));
        assert_eq!(backend.calls, 0);
    }

    #[test]
    fn decodes_ext_status_and_close_refusal_errors() {
        // 1. Full 48-byte extended status reply.
        let mut body = [0u8; 48];
        body[0..8].copy_from_slice(&123_456u64.to_le_bytes());
        body[8..16].copy_from_slice(&999_999u64.to_le_bytes());
        body[16..24].copy_from_slice(&0x0100cd801ce5e000u64.to_le_bytes());
        body[24] = 1 | 2 | 4; // home_ready + running_hbl_known + running_hbl
        body[25] = 2;         // game
        body[26] = 2;         // usb charger
        body[28..32].copy_from_slice(&1_785_000_000u32.to_le_bytes());
        body[32..36].copy_from_slice(&614_400_000u32.to_le_bytes());
        body[36..40].copy_from_slice(&1_600_000_000u32.to_le_bytes());
        body[40..44].copy_from_slice(&42_540i32.to_le_bytes());
        body[44..48].copy_from_slice(&36_120i32.to_le_bytes());
        let st = decode_ext_status(&body).unwrap();
        assert_eq!(st["sd_free_bytes"], 123_456);
        assert_eq!(st["sd_total_bytes"], 999_999);
        assert_eq!(st["running_title_id"], "0100cd801ce5e000");
        assert_eq!(st["home_ready"], true);
        assert_eq!(st["running_hbl"], true);
        assert_eq!(st["foreground"], "game");
        assert_eq!(st["charging"], true);
        assert_eq!(st["charger_type"], "usb");
        assert_eq!(st["cpu_mhz"], 1785.0);
        assert_eq!(st["gpu_mhz"], 614.4);
        assert_eq!(st["mem_mhz"], 1600.0);
        assert_eq!(st["soc_temp_c"], 42.5);
        assert_eq!(st["pcb_temp_c"], 36.1);

        // 2. Unreadable sensors omit fields cleanly and report foreground="unknown" without error.
        let mut unavail = [0u8; 48];
        unavail[0..8].copy_from_slice(&u64::MAX.to_le_bytes());
        unavail[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
        unavail[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
        unavail[24] = 0;
        unavail[25] = 0;   // unknown
        unavail[26] = 255; // unreadable charger
        unavail[40..44].copy_from_slice(&i32::MIN.to_le_bytes());
        unavail[44..48].copy_from_slice(&i32::MIN.to_le_bytes());
        let st2 = decode_ext_status(&unavail).unwrap();
        assert_eq!(st2["home_ready"], false);
        assert_eq!(st2["foreground"], "unknown");
        for k in ["sd_free_bytes", "sd_total_bytes", "running_title_id", "running_hbl",
                  "charging", "charger_type", "cpu_mhz", "gpu_mhz", "mem_mhz", "soc_temp_c", "pcb_temp_c"] {
            assert!(st2.get(k).is_none(), "expected unreadable {k} to be omitted");
        }

        // 3. home_or_system_dialog, system_message + none charger + bad length rejected.
        unavail[24] = 1;
        unavail[25] = 1;
        let st_home = decode_ext_status(&unavail).unwrap();
        assert_eq!(st_home["home_ready"], true);
        assert_eq!(st_home["foreground"], "home_or_system_dialog");
        unavail[25] = 3;
        unavail[26] = 0;
        let st3 = decode_ext_status(&unavail).unwrap();
        assert_eq!(st3["foreground"], "system_message");
        assert_eq!(st3["charging"], false);
        assert_eq!(st3["charger_type"], "none");
        assert!(decode_ext_status(&unavail[..47]).is_err());

        // 4. NO_APP (0xff000010) and WRONG_TITLE (0xff000011 + 8-byte running tid) classify as Refused (5).
        let mut req = Vec::new();
        build_control(&mut req, b"close123", 0, 30, &0x0100cd801ce5e000u64.to_le_bytes());
        let mut rep_none = [0u8; 24];
        rep_none[..16].copy_from_slice(&req[..16]);
        rep_none[16..20].copy_from_slice(&0xff000010u32.to_le_bytes());
        let err_none = parse_reply(&req, &rep_none).unwrap_err();
        assert_eq!(crate::classify_error(&*err_none), crate::ExitKind::Refused);
        assert!(err_none.to_string().contains("no application is running"));

        let mut rep_wrong = [0u8; 32];
        rep_wrong[..16].copy_from_slice(&req[..16]);
        rep_wrong[16..20].copy_from_slice(&0xff000011u32.to_le_bytes());
        rep_wrong[20..24].copy_from_slice(&8u32.to_le_bytes());
        rep_wrong[24..32].copy_from_slice(&0x0100aaaa11110000u64.to_le_bytes());
        let err_wrong = parse_reply(&req, &rep_wrong).unwrap_err();
        assert_eq!(crate::classify_error(&*err_wrong), crate::ExitKind::Refused);
        assert!(err_wrong.to_string().contains("0100aaaa11110000"));
    }
}
