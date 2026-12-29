use super::{HostResult, Usb, connect};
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
pub(crate) const DEFAULT_HASH_TIMEOUT: Duration = Duration::from_secs(120);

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
        0xff000002 => return Err("SD destination already exists".into()),
        0xff000003 => return Err("file size or SHA-256 mismatch".into()),
        0xff000004 => return Err("not enough free space on SD card".into()),
        0xff000005 => return Err("protected SD path".into()),
        0xff000006 => {
            return Err("an application, transfer or startup unlock is active. Close it or wait, then retry".into());
        }
        0xff000007 => {
            return Err("V2 model or reviewed emuMMC boot configuration did not match".into());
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
        0x202 => return Err("SD path not found".into()),
        0x402 => return Err("SD destination already exists".into()),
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
}

impl Transfer {
    pub(crate) fn open(management: bool) -> HostResult<Self> {
        let usb = connect()?.ok_or("Switch disconnected")?;
        let status = usb.status()?;
        if status["transfer_version"] != 2 {
            return Err("update NX Connect on the Switch first".into());
        }
        if management && status["file_management"] != true {
            return Err("install the file management sysmodule first".into());
        }
        let id = (SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as u64).to_le_bytes();
        Ok(Self {
            usb,
            id,
            packet: Vec::with_capacity(1024),
            reply: [0; CONTROL_SIZE],
        })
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
        while offset < size {
            let n = (size - offset).min(STREAM_CHUNK as u64) as usize;
            let block = &mut buffer[..n];
            if upload {
                file.read_exact(block)?;
                self.usb.send(block, TIMEOUT)?;
            } else {
                self.usb.recv_exact(block, TIMEOUT)?;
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
    if !matches!(action, Action::List) || path != "/" {
        validate_path(path)?;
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
                || s.ends_with(['.', ' '])
                || s.contains(['\\', ':', '*', '?', '"', '<', '>', '|'])
                || s.chars().any(char::is_control)
        })
    {
        return Err("use an absolute SD file path such as /switch/test.bin".into());
    }
    Ok(())
}

pub fn transfer(upload: bool, local: &Path, remote: &str) -> HostResult<Value> {
    validate_path(remote)?;
    let mut tmp = None;
    let file = if upload {
        let f = File::open(local)?;
        if !f.metadata()?.is_file() {
            return Err("expected a regular file".into());
        }
        f
    } else {
        if local.try_exists()? {
            return Err("local destination already exists".into());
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
    let result = tx.copy(remote, file, upload, size);
    if result.is_err() {
        let _ = tx.control(ABORT, 0, &[]);
    } else if let Some(temp) = tmp {
        temp.persist_noclobber(local)?;
    }
    result
}

/// Keep a verified copy of an SD file under its SHA-256 before it is overwritten.
// shortcut: reads the whole file into memory, switch to streaming if large files need replacing.
pub(crate) fn save_backup(current: &NamedTempFile, ext: &str) -> HostResult<PathBuf> {
    let old = std::fs::read(current.path())?;
    let dir = std::env::home_dir()
        .ok_or("no home directory for backups")?
        .join(".local/state/nx-connect/backups");
    std::fs::create_dir_all(&dir)?;
    let hash: String = Sha256::digest(&old).iter().map(|b| format!("{b:02x}")).collect();
    let backup = dir.join(format!("{hash}.{ext}"));
    write_backup(&backup, &old)?;
    Ok(backup)
}

fn write_backup(backup: &Path, old: &[u8]) -> HostResult<()> {
    if !backup.try_exists()? {
        let mut tmp = NamedTempFile::new_in(backup.parent().ok_or("missing backup directory")?)?;
        tmp.write_all(old)?;
        tmp.as_file().sync_all()?;
        tmp.persist_noclobber(backup)?;
    }
    // A symlink can point to the temporary download that disappears after the swap.
    let meta = backup.symlink_metadata()?;
    if !meta.is_file() || meta.len() != old.len() as u64 || std::fs::read(backup)? != old {
        return Err(format!("backup verification failed at {}", backup.display()).into());
    }
    Ok(())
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
    let mut tx = Transfer::open(true)?;
    if tx.usb.status()?["file_hash"] != true {
        return Err("update NX Connect to a build with file hashing first".into());
    }
    hash_on(&mut tx, remote, timeout)
}

/// Mirror of the module's rule, so a protected file is refused before it is downloaded.
fn replaceable(remote: &str) -> bool {
    let path = remote.to_ascii_lowercase();
    let under = |root: &str| path == root || path.starts_with(&format!("{root}/"));
    let top = path[1..].split('/').next().unwrap_or_default();
    // FAT also accepts short names, so /ATMOSP~1 is /atmosphere.
    let short = top.split_once('~').is_some_and(|(_, n)| n.starts_with(|c: char| c.is_ascii_digit()));
    ["/switchroot", "/bootloader/ini", "/efi"].into_iter().any(under)
        || !short && !["/atmosphere", "/bootloader", "/emummc", "/nintendo", "/payload.bin", "/hbmenu.nro"]
            .into_iter()
            .any(under)
}

/// Overwrite one existing SD file after backing it up, then read it back.
pub fn replace(local: &Path, remote: &str) -> HostResult<Value> {
    validate_path(remote)?;
    if !replaceable(remote) {
        return Err("protected SD path".into());
    }
    let meta = std::fs::metadata(local)?;
    if !meta.is_file() || meta.len() > u32::MAX as u64 {
        return Err("expected a regular file under 4 GiB".into());
    }
    // Snapshot the source so a rebuild cannot change it mid-transfer.
    let new = std::fs::read(local)?;
    if new.is_empty() {
        return Err("refusing to replace with an empty file".into());
    }
    let mut tx = Transfer::open(true)?;
    if tx.usb.status()?["file_replace"] != true {
        return Err("update NX Connect to a build with file replacement first".into());
    }
    let current = NamedTempFile::new()?;
    let old = tx.copy(remote, current.reopen()?, false, 0)?;
    let backup = save_backup(&current, "bin")?;
    let mut snapshot = tempfile::tempfile()?;
    snapshot.write_all(&new)?;
    snapshot.rewind()?;
    let swap = || -> HostResult<Value> {
        let sent = match tx.stream(REPLACE, remote, snapshot, new.len() as u64) {
            Ok(v) => v,
            Err(e) => {
                let _ = tx.control(ABORT, 0, &[]);
                return Err(e);
            }
        };
        let check = NamedTempFile::new()?;
        if tx.copy(remote, check.reopen()?, false, 0)?["sha256"] != sent["sha256"] {
            return Err("read-back mismatch".into());
        }
        Ok(sent)
    };
    // From here a failure can leave either version on the SD card.
    let sent = swap().map_err(|e| {
        format!(
            "{e}. {remote} is unverified, check it before booting. Original saved at {}",
            backup.display()
        )
    })?;
    Ok(json!({"sd_path":remote,"bytes":new.len(),"sha256":sent["sha256"],
        "previous_sha256":old["sha256"],"backup":backup}))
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
}
