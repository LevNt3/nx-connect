use crate::{HostResult, files::Transfer};
use rmcp::schemars;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Seek, Write},
    path::Path,
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;

const DIR: &str = "/atmosphere/contents/420000004e584301";
const BUILD_ID: u8 = 12;
const SCREEN: u8 = 13;
const UNLOCK: u8 = 14;
const REBOOT: u8 = 15;
const INSTALL: u8 = 16;
const INPUT: u8 = 17;

fn open() -> HostResult<Transfer> {
    let tx = Transfer::open(true)?;
    if tx.usb.status()?["development"] != true {
        return Err("install Phase 2.5 on the V2 first".into());
    }
    Ok(tx)
}

fn open_controller() -> HostResult<Transfer> {
    let tx = Transfer::open(true)?;
    if tx.usb.status()?["controller"] != true {
        return Err("update NX Connect to a build with controller emulation first".into());
    }
    Ok(tx)
}
fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

fn running(tx: &mut Transfer) -> HostResult<String> {
    let body = tx.control(BUILD_ID, 0, &[])?;
    if body.len() != 20 {
        return Err("bad build ID".into());
    }
    Ok(hex(body))
}
pub fn build() -> HostResult<Value> {
    Ok(json!({"build":running(&mut open()?)?}))
}

pub fn screenshot() -> HostResult<Vec<u8>> {
    let mut tx = open()?;
    let size = u64::from_le_bytes(tx.control(SCREEN, 0, &[])?.try_into()?);
    if !(4..=524288).contains(&size) {
        return Err("invalid capture length".into());
    }
    let mut jpeg = vec![0; size as usize];
    tx.usb.recv_exact(&mut jpeg, Duration::from_secs(5))?;
    if !jpeg.starts_with(&[255, 216]) || !jpeg.ends_with(&[255, 217]) {
        return Err("invalid JPEG".into());
    }
    Ok(jpeg)
}
pub fn unlock() -> HostResult<Value> {
    open()?.control(UNLOCK, 0, &[])?;
    Ok(json!({"presses":4,"home_verified":false}))
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub struct InputStep {
    /// Button names to hold during this step (A, B, X, Y, L, R, ZL, ZR, LS/LSTICK, RS/RSTICK, PLUS, MINUS, UP, DOWN, LEFT, RIGHT, HOME, CAPTURE).
    #[serde(default)]
    pub buttons: Vec<String>,
    /// Left analog stick [x, y] in [-32767, 32767].
    #[serde(default)]
    pub left_stick: [i16; 2],
    /// Right analog stick [x, y] in [-32767, 32767].
    #[serde(default)]
    pub right_stick: [i16; 2],
    /// Hold duration in ms (0..=10000). Defaults to 100, or 0 for pure waits.
    pub hold_ms: Option<u16>,
    /// Neutral release wait after this step in ms (0..=10000). Defaults to 150. Set 0 on non-final steps for continuous motion.
    pub wait_ms: Option<u16>,
}

fn button_bit(name: &str) -> HostResult<u32> {
    let bit = match name.trim().to_ascii_uppercase().as_str() {
        "A" => 0,
        "B" => 1,
        "X" => 2,
        "Y" => 3,
        "LS" | "LSTICK" | "STICKL" | "L3" => 4,
        "RS" | "RSTICK" | "STICKR" | "R3" => 5,
        "L" => 6,
        "R" => 7,
        "ZL" => 8,
        "ZR" => 9,
        "PLUS" | "+" => 10,
        "MINUS" | "-" => 11,
        "LEFT" | "DLEFT" => 12,
        "UP" | "DUP" => 13,
        "RIGHT" | "DRIGHT" => 14,
        "DOWN" | "DDOWN" => 15,
        "HOME" => 18,
        "CAPTURE" | "CAP" => 19,
        other => return Err(format!("unknown button {other:?}").into()),
    };
    Ok(1u32 << bit)
}

fn parse_stick(spec: &str) -> HostResult<[i16; 2]> {
    let (x, y) = spec
        .split_once(',')
        .ok_or_else(|| format!("expected x,y stick coords, got {spec:?}"))?;
    let x: i16 = x.parse()?;
    let y: i16 = y.parse()?;
    if x == i16::MIN || y == i16::MIN {
        return Err("stick coordinates must be in [-32767, 32767]".into());
    }
    Ok([x, y])
}

pub fn parse_step_spec(spec: &str) -> HostResult<InputStep> {
    let (body, timing) = match spec.split_once('@') {
        Some((b, t)) => (b, Some(t)),
        None => (spec, None),
    };
    let (mut hold_ms, mut wait_ms) = (None, None);
    if let Some(t) = timing {
        if let Some((h, w)) = t.split_once(',') {
            hold_ms = Some(h.parse()?);
            wait_ms = Some(w.parse()?);
        } else {
            hold_ms = Some(t.parse()?);
        }
    }
    let lower = body.to_ascii_lowercase();
    if lower == "wait" || lower == "sleep" {
        let ms = hold_ms.ok_or("wait step requires @<ms>, e.g. wait@500")?;
        return Ok(InputStep {
            buttons: vec![],
            left_stick: [0, 0],
            right_stick: [0, 0],
            hold_ms: Some(0),
            wait_ms: Some(ms),
        });
    }
    let (mut buttons, mut left_stick, mut right_stick) = (Vec::new(), [0, 0], [0, 0]);
    for part in body.split('+') {
        if let Some(coords) = part
            .strip_prefix("lstick:")
            .or_else(|| part.strip_prefix("ls:"))
            .or_else(|| part.strip_prefix("LSTICK:"))
        {
            left_stick = parse_stick(coords)?;
        } else if let Some(coords) = part
            .strip_prefix("rstick:")
            .or_else(|| part.strip_prefix("rs:"))
            .or_else(|| part.strip_prefix("RSTICK:"))
        {
            right_stick = parse_stick(coords)?;
        } else {
            let _ = button_bit(part)?;
            buttons.push(part.to_string());
        }
    }
    Ok(InputStep {
        buttons,
        left_stick,
        right_stick,
        hold_ms,
        wait_ms,
    })
}

fn encode_steps(steps: &[InputStep]) -> HostResult<(Vec<u8>, u32)> {
    if steps.is_empty() || steps.len() > 32 {
        return Err("provide between 1 and 32 input steps".into());
    }
    let mut buf = Vec::with_capacity(steps.len() * 16);
    let mut total_ms = 0u32;
    for step in steps {
        let mut mask = 0u32;
        for b in &step.buttons {
            mask |= button_bit(b)?;
        }
        for v in step.left_stick.into_iter().chain(step.right_stick) {
            if v == i16::MIN {
                return Err("stick coordinates must be in [-32767, 32767]".into());
            }
        }
        let pure_wait = mask == 0
            && step.left_stick == [0, 0]
            && step.right_stick == [0, 0]
            && step.hold_ms.is_none()
            && step.wait_ms.is_some();
        let hold_ms = step.hold_ms.unwrap_or(if pure_wait { 0 } else { 100 });
        let wait_ms = step.wait_ms.unwrap_or(150);
        if hold_ms > 10_000 || wait_ms > 10_000 {
            return Err("hold_ms and wait_ms must be <= 10000".into());
        }
        total_ms = total_ms.saturating_add(u32::from(hold_ms) + u32::from(wait_ms));
        if total_ms > 25_000 {
            return Err("total sequence duration must be <= 25000 ms".into());
        }
        buf.extend_from_slice(&mask.to_le_bytes());
        buf.extend_from_slice(&step.left_stick[0].to_le_bytes());
        buf.extend_from_slice(&step.left_stick[1].to_le_bytes());
        buf.extend_from_slice(&step.right_stick[0].to_le_bytes());
        buf.extend_from_slice(&step.right_stick[1].to_le_bytes());
        buf.extend_from_slice(&hold_ms.to_le_bytes());
        buf.extend_from_slice(&wait_ms.to_le_bytes());
    }
    Ok((buf, total_ms))
}

pub fn input(steps: &[InputStep]) -> HostResult<Value> {
    let (payload, total_ms) = encode_steps(steps)?;
    open_controller()?.control(INPUT, 0, &payload)?;
    Ok(json!({"ok":true,"steps":steps.len(),"duration_ms":total_ms}))
}

pub fn detach() -> HostResult<Value> {
    open_controller()?.control(INPUT, 0, &[])?;
    Ok(json!({"ok":true,"detached":true}))
}

// Only accept the two-file layout generated by switch/Makefile.
fn package_id(data: &[u8]) -> HostResult<String> {
    if !(512..=262144).contains(&data.len())
        || &data[..4] != b"PFS0"
        || &data[64..79] != b"main\0main.npdm\0"
        || &data[96..100] != b"NSO0"
    {
        return Err("invalid NX Connect package layout".into());
    }
    let npdm_offset = usize::try_from(u64::from_le_bytes(data[40..48].try_into()?))?;
    let meta = data[96..].get(npdm_offset..).ok_or("bad NPDM offset")?;
    if meta.len() < 128 || &meta[..4] != b"META" {
        return Err("invalid NPDM".into());
    }
    let aci = u32::from_le_bytes(meta[112..116].try_into()?) as usize;
    if meta.get(aci..aci + 4) != Some(b"ACI0")
        || meta.get(aci + 16..aci + 24) != Some(&0x420000004e584301u64.to_le_bytes())
    {
        return Err("wrong sysmodule ID".into());
    }
    Ok(hex(&data[160..180]))
}

fn installed(tx: &mut Transfer) -> HostResult<NamedTempFile> {
    let temp = NamedTempFile::new()?;
    tx.copy(&format!("{DIR}/exefs.nsp"), temp.reopen()?, false, 0)?;
    Ok(temp)
}

pub fn update(path: &Path) -> HostResult<Value> {
    let mut tx = open()?;
    let candidate = fs::read(path)?;
    let new_id = package_id(&candidate)?;
    let current = installed(&mut tx)?;
    let old = fs::read(current.path())?;
    let old_id = package_id(&old)?;
    if old_id != running(&mut tx)? {
        return Err("installed build differs from running build. Reconcile before updating".into());
    }
    if old == candidate {
        return Ok(json!({"unchanged":true,"build":new_id}));
    }
    if old_id == new_id {
        return Err(
            "identical executable ID but different package. Refusing ambiguous update".into(),
        );
    }
    let backup_dir = std::env::home_dir()
        .ok_or("no home directory for backups")?
        .join(".local/state/nx-connect/backups");
    fs::create_dir_all(&backup_dir)?;
    let prev = Sha256::digest(&old);
    let next = Sha256::digest(&candidate);
    let backup = backup_dir.join(format!("{}.nsp", hex(&prev)));
    if !backup.try_exists()? {
        let mut tmp = NamedTempFile::new_in(&backup_dir)?;
        std::io::copy(&mut current.reopen()?, &mut tmp)?;
        tmp.as_file().sync_all()?;
        tmp.persist_noclobber(&backup)?;
    }
    if fs::read(&backup)? != old {
        return Err("backup verification failed".into());
    }
    let tag = u64::from_le_bytes(next[..8].try_into()?);
    let stage = format!("{DIR}/stage-{tag:016x}");
    let mut snapshot = tempfile::tempfile()?;
    snapshot.write_all(&candidate)?;
    snapshot.rewind()?;
    tx.copy(&stage, snapshot, true, candidate.len() as u64)?;
    let mut hashes = [0; 64];
    hashes[..32].copy_from_slice(&prev);
    hashes[32..].copy_from_slice(&next);
    tx.control(INSTALL, 0, &hashes)?;
    if fs::read(installed(&mut tx)?.path())? != candidate {
        return Err("installed package mismatch. Do not reboot".into());
    }
    Ok(json!({"backup":backup,"installed":new_id,"running":old_id,"reboot_required":true}))
}

pub fn reboot() -> HostResult<Value> {
    let mut tx = open()?;
    let expected = package_id(&fs::read(installed(&mut tx)?.path())?)?;
    let result = tx.control(REBOOT, 0, &[]).map(|_| ());
    if let Err(e) = result {
        if !matches!(
            e.downcast_ref::<rusb::Error>(),
            Some(rusb::Error::NoDevice | rusb::Error::Io)
        ) {
            return Err(e);
        }
    }
    drop(tx);
    let start = Instant::now();
    let mut disconnected = false;
    while start.elapsed() < Duration::from_secs(120) {
        std::thread::sleep(Duration::from_millis(500));
        if !disconnected {
            disconnected = matches!(crate::connect(), Ok(None));
            continue;
        }
        if let Ok(id) = open().and_then(|mut t| running(&mut t)) {
            if id != expected {
                return Err(format!("expected {expected}, running {id}").into());
            }
            return Ok(
                json!({"reconnected":true,"running":id,"requested":"Atmosphere PKG3 emuMMC","home_verified":false}),
            );
        }
    }
    Err("boot outcome unknown after 120 seconds. Check console before retrying".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn package_identity() {
        let mut p = vec![0; 640];
        p[..4].copy_from_slice(b"PFS0");
        p[64..79].copy_from_slice(b"main\0main.npdm\0");
        p[96..100].copy_from_slice(b"NSO0");
        p[40..48].copy_from_slice(&256u64.to_le_bytes());
        p[352..356].copy_from_slice(b"META");
        p[464..468].copy_from_slice(&128u32.to_le_bytes());
        p[480..484].copy_from_slice(b"ACI0");
        p[496..504].copy_from_slice(&0x420000004e584301u64.to_le_bytes());
        assert_eq!(package_id(&p).unwrap(), "00".repeat(20));
        p[496] ^= 1;
        assert!(package_id(&p).is_err());
        assert!(package_id(&p[..48]).is_err());
    }

    #[test]
    fn encodes_controller_steps_and_limits() {
        let s1 = parse_step_spec("l+a+lstick:32767,-100@250,50").unwrap();
        let s2 = parse_step_spec("wait@400").unwrap();
        let (bytes, total) = encode_steps(&[s1, s2]).unwrap();
        assert_eq!(bytes.len(), 32);
        assert_eq!(total, 700);
        assert_eq!(u32::from_le_bytes(bytes[0..4].try_into().unwrap()), (1 << 6) | 1);
        assert_eq!(i16::from_le_bytes(bytes[4..6].try_into().unwrap()), 32767);
        assert_eq!(i16::from_le_bytes(bytes[6..8].try_into().unwrap()), -100);
        assert_eq!(u16::from_le_bytes(bytes[12..14].try_into().unwrap()), 250);
        assert_eq!(u16::from_le_bytes(bytes[14..16].try_into().unwrap()), 50);
        assert_eq!(u16::from_le_bytes(bytes[28..30].try_into().unwrap()), 0);
        assert_eq!(u16::from_le_bytes(bytes[30..32].try_into().unwrap()), 400);

        assert!(parse_step_spec("bogus").is_err());
        assert!(parse_step_spec("lstick:-32768,0").is_err());
        assert!(encode_steps(&[]).is_err());
        let long = vec![
            parse_step_spec("a@10000,10000").unwrap(),
            parse_step_spec("a@10000,0").unwrap(),
        ];
        assert!(encode_steps(&long).is_err());
    }
}
