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
    let cfg = discover_boot_config(&mut tx)?;
    if !cfg.entries.iter().any(|e| e.kind == "atmosphere-emummc") {
        return Err("refusing update: no Atmosphere emuMMC entry found in hekate_ipl.ini".into());
    }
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct BootEntry {
    name: String,
    source: String,
    autoboot_list: u8,
    autoboot_idx: u16,
    kind: &'static str,
    emummcforce: bool,
    stock: bool,
    id: Option<String>,
}

#[derive(Debug, Clone)]
struct BootConfig {
    default_autoboot: u16,
    default_list: u8,
    entries: Vec<BootEntry>,
}

fn classify_entry(kvs: &[(String, String)]) -> (&'static str, bool, bool, Option<String>) {
    let mut emummcforce = false;
    let mut emummc_disabled = false;
    let mut stock = false;
    let mut has_pkg3 = false;
    let mut has_l4t = false;
    let mut has_payload = false;
    let mut id = None;
    for (k, v) in kvs {
        match k.as_str() {
            "emummcforce" => emummcforce = v == "1",
            "emummc_force_disable" => emummc_disabled = v == "1",
            "stock" => stock = v == "1",
            "pkg3" | "fss0" => has_pkg3 = true,
            "l4t" => has_l4t = v == "1",
            "payload" => has_payload = true,
            "id" => id = Some(v.clone()),
            _ => {}
        }
    }
    let kind = if has_l4t {
        "l4t"
    } else if has_payload {
        "payload"
    } else if stock {
        "stock"
    } else if has_pkg3 && emummcforce && !emummc_disabled {
        "atmosphere-emummc"
    } else if has_pkg3 {
        "atmosphere-sysmmc"
    } else {
        "other"
    };
    (kind, emummcforce && !emummc_disabled, stock, id)
}

fn parse_hekate_ini(
    text: &str,
    source: &str,
    list: u8,
    next_idx: &mut u16,
    default_cfg: Option<&mut (u16, u8)>,
    out: &mut Vec<BootEntry>,
) {
    let mut section: Option<String> = None;
    let mut kvs: Vec<(String, String)> = Vec::new();
    let mut cfg_seen = false;
    let mut default_cfg = default_cfg;

    let mut flush = |sec: Option<String>, kvs: &mut Vec<(String, String)>| {
        let Some(name) = sec else {
            kvs.clear();
            return;
        };
        if name == "config" {
            if !cfg_seen {
                cfg_seen = true;
                if let Some(def) = default_cfg.as_deref_mut() {
                    for (k, v) in kvs.iter() {
                        if k == "autoboot" {
                            def.0 = v.parse().unwrap_or(0);
                        } else if k == "autoboot_list" {
                            def.1 = v.parse().unwrap_or(0);
                        }
                    }
                }
            }
            kvs.clear();
            return;
        }
        let idx = *next_idx;
        *next_idx += 1;
        let (kind, emummcforce, stock, id) = classify_entry(kvs);
        out.push(BootEntry {
            name,
            source: source.to_string(),
            autoboot_list: list,
            autoboot_idx: idx,
            kind,
            emummcforce,
            stock,
            id,
        });
        kvs.clear();
    };

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') || line.starts_with('{')
        {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            flush(section.take(), &mut kvs);
            section = Some(name.trim().to_string());
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            kvs.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    flush(section.take(), &mut kvs);
}

fn read_sd_text(tx: &mut Transfer, path: &str) -> HostResult<String> {
    let tmp = NamedTempFile::new()?;
    tx.copy(path, tmp.reopen()?, false, 0)?;
    Ok(fs::read_to_string(tmp.path())?)
}

fn discover_boot_config(tx: &mut Transfer) -> HostResult<BootConfig> {
    let main_text = read_sd_text(tx, "/bootloader/hekate_ipl.ini")?;
    let mut entries = Vec::new();
    let mut default_pair = (0u16, 0u8);
    let mut idx = 1u16;
    parse_hekate_ini(
        &main_text,
        "hekate_ipl.ini",
        0,
        &mut idx,
        Some(&mut default_pair),
        &mut entries,
    );

    // Hekate parses /bootloader/ini/*.ini sorted in ASCII order (DIR_ASCII_ORDER), skipping dotfiles.
    if let Ok(arr) = tx.list_dir("/bootloader/ini") {
        let mut ini_names: Vec<String> = arr
            .iter()
            .filter(|e| e["type"] == "file")
            .filter_map(|e| e["name"].as_str())
            .filter(|n| !n.starts_with('.') && n.to_ascii_lowercase().ends_with(".ini"))
            .map(str::to_string)
            .collect();
        ini_names.sort();
        let mut list_idx = 1u16;
        for name in ini_names {
            let text = read_sd_text(tx, &format!("/bootloader/ini/{name}"))?;
            parse_hekate_ini(
                &text,
                &format!("ini/{name}"),
                1,
                &mut list_idx,
                None,
                &mut entries,
            );
        }
    }

    Ok(BootConfig {
        default_autoboot: default_pair.0,
        default_list: default_pair.1,
        entries,
    })
}

pub fn boot_entries() -> HostResult<Value> {
    let mut tx = open()?;
    let cfg = discover_boot_config(&mut tx)?;
    let list: Vec<Value> = cfg
        .entries
        .iter()
        .map(|e| {
            json!({
                "name": e.name,
                "source": e.source,
                "autoboot_list": e.autoboot_list,
                "autoboot_idx": e.autoboot_idx,
                "rtc_selectable": e.autoboot_idx <= 15,
                "kind": e.kind,
                "emummcforce": e.emummcforce,
                "stock": e.stock,
                "id": e.id,
            })
        })
        .collect();
    Ok(json!({
        "default_autoboot": cfg.default_autoboot,
        "default_autoboot_list": cfg.default_list,
        "special_targets": ["hekate", "ums"],
        "entries": list
    }))
}

#[derive(Debug, PartialEq, Eq)]
struct RebootPlan {
    reason: u8,
    idx: u8,
    list: u8,
    label: String,
    expect_nx_connect: bool,
}

fn resolve_reboot_target(cfg: &BootConfig, target: Option<&str>) -> HostResult<RebootPlan> {
    if let Some(raw) = target {
        let q = raw.trim();
        let lower = q.to_ascii_lowercase();
        if matches!(lower.as_str(), "hekate" | "menu" | "nyx") {
            return Ok(RebootPlan {
                reason: 2,
                idx: 0,
                list: 0,
                label: "Hekate menu".into(),
                expect_nx_connect: false,
            });
        }
        if matches!(lower.as_str(), "ums" | "ums-sd" | "sd-ums") {
            return Ok(RebootPlan {
                reason: 3,
                idx: 0,
                list: 0,
                label: "Hekate SD UMS".into(),
                expect_nx_connect: false,
            });
        }
        let matched: Vec<&BootEntry> = if let Some((l, i)) = q.split_once(':') {
            let list: u8 = l.parse()?;
            let idx: u16 = i.parse()?;
            cfg.entries
                .iter()
                .filter(|e| e.autoboot_list == list && e.autoboot_idx == idx)
                .collect()
        } else {
            let exact: Vec<&BootEntry> = cfg
                .entries
                .iter()
                .filter(|e| {
                    e.name.eq_ignore_ascii_case(q)
                        || e.id.as_deref().is_some_and(|id| id.eq_ignore_ascii_case(q))
                })
                .collect();
            if !exact.is_empty() {
                exact
            } else {
                cfg.entries
                    .iter()
                    .filter(|e| e.name.to_ascii_lowercase().contains(&lower))
                    .collect()
            }
        };
        if matched.is_empty() {
            return Err(format!("no Hekate boot entry matching {q:?}").into());
        }
        if matched.len() > 1 {
            let names: Vec<_> = matched.iter().map(|e| e.name.as_str()).collect();
            return Err(format!("ambiguous boot target {q:?}; matches: {names:?}").into());
        }
        let e = matched[0];
        if e.autoboot_idx == 0 || e.autoboot_idx > 15 {
            return Err(format!(
                "entry {:?} index {} exceeds Mariko RTC 1..=15 limit",
                e.name, e.autoboot_idx
            )
            .into());
        }
        return Ok(RebootPlan {
            reason: 1,
            idx: e.autoboot_idx as u8,
            list: e.autoboot_list,
            label: e.name.clone(),
            expect_nx_connect: matches!(e.kind, "atmosphere-emummc" | "atmosphere-sysmmc"),
        });
    }

    let emummc: Vec<&BootEntry> = cfg
        .entries
        .iter()
        .filter(|e| e.kind == "atmosphere-emummc" && e.autoboot_idx <= 15)
        .collect();
    if emummc.len() != 1 {
        return Err("could not uniquely identify an Atmosphere emuMMC entry; specify target explicitly".into());
    }
    let e = emummc[0];
    Ok(RebootPlan {
        reason: 1,
        idx: e.autoboot_idx as u8,
        list: e.autoboot_list,
        label: e.name.clone(),
        expect_nx_connect: true,
    })
}

pub fn reboot(target: Option<&str>) -> HostResult<Value> {
    let mut tx = open()?;
    let boot_select = tx.usb.status()?["boot_select"] == true;
    let cfg = discover_boot_config(&mut tx)?;
    let plan = resolve_reboot_target(&cfg, target)?;
    if !boot_select && (plan.reason != 1 || plan.idx != 1 || plan.list != 0) {
        return Err("update NX Connect to Phase 3 before selecting non-default boot targets".into());
    }
    let expected = if plan.expect_nx_connect {
        Some(package_id(&fs::read(installed(&mut tx)?.path())?)?)
    } else {
        None
    };
    let payload = if boot_select {
        vec![plan.reason, plan.idx, plan.list]
    } else {
        vec![]
    };
    let result = tx.control(REBOOT, 0, &payload).map(|_| ());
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
    let wait_limit = if expected.is_some() {
        Duration::from_secs(120)
    } else {
        Duration::from_secs(30)
    };
    while start.elapsed() < wait_limit {
        std::thread::sleep(Duration::from_millis(500));
        if !disconnected {
            disconnected = matches!(crate::connect(), Ok(None));
            if disconnected && expected.is_none() {
                return Ok(json!({
                    "reboot_accepted": true,
                    "disconnected": true,
                    "requested": plan.label,
                    "rtc": {"reason": plan.reason, "autoboot_idx": plan.idx, "autoboot_list": plan.list},
                    "outcome": "external_os_unverified"
                }));
            }
            continue;
        }
        if let Some(ref exp) = expected {
            if let Ok(id) = open().and_then(|mut t| running(&mut t)) {
                if id != *exp {
                    return Err(format!("expected {exp}, running {id}").into());
                }
                return Ok(json!({
                    "reconnected": true,
                    "running": id,
                    "requested": plan.label,
                    "rtc": {"reason": plan.reason, "autoboot_idx": plan.idx, "autoboot_list": plan.list},
                    "home_verified": false
                }));
            }
        }
    }
    Err(format!(
        "boot outcome unknown after {} seconds. Check console before retrying",
        wait_limit.as_secs()
    )
    .into())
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

    #[test]
    fn parses_hekate_entries_and_resolves_targets() {
        let main_ini = "\
[config]
autoboot=0
updater2p=1

{-- CFW --}
[Atmosphere PKG3 emuMMC]
pkg3=atmosphere/package3
emummcforce=1

[Atmosphere PKG3 sysMMC]
pkg3=atmosphere/package3
emummc_force_disable=1

[Stock sysMMC]
pkg3=atmosphere/package3
emummc_force_disable=1
stock=1
";
        let extra_ini = "\
[Switchroot Android]
l4t=1
id=SWANDR

[Windows UEFI]
payload=bootloader/payloads/uefi.bin
";
        let mut entries = Vec::new();
        let mut def = (0, 0);
        let mut idx = 1;
        parse_hekate_ini(main_ini, "hekate_ipl.ini", 0, &mut idx, Some(&mut def), &mut entries);
        let mut list_idx = 1;
        parse_hekate_ini(extra_ini, "ini/01-android.ini", 1, &mut list_idx, None, &mut entries);
        let cfg = BootConfig {
            default_autoboot: def.0,
            default_list: def.1,
            entries,
        };
        assert_eq!(cfg.entries.len(), 5);
        assert_eq!(cfg.entries[0].kind, "atmosphere-emummc");
        assert_eq!(cfg.entries[2].kind, "stock");
        assert_eq!(cfg.entries[3].kind, "l4t");
        assert_eq!(cfg.entries[4].kind, "payload");

        let default_plan = resolve_reboot_target(&cfg, None).unwrap();
        assert_eq!((default_plan.reason, default_plan.idx, default_plan.list), (1, 1, 0));
        assert!(default_plan.expect_nx_connect);

        let android = resolve_reboot_target(&cfg, Some("android")).unwrap();
        assert_eq!((android.reason, android.idx, android.list), (1, 1, 1));
        assert!(!android.expect_nx_connect);

        let by_id = resolve_reboot_target(&cfg, Some("SWANDR")).unwrap();
        assert_eq!(by_id.label, "Switchroot Android");

        let hekate = resolve_reboot_target(&cfg, Some("hekate")).unwrap();
        assert_eq!((hekate.reason, hekate.idx, hekate.list), (2, 0, 0));

        let ums = resolve_reboot_target(&cfg, Some("ums")).unwrap();
        assert_eq!((ums.reason, ums.idx, ums.list), (3, 0, 0));

        assert!(resolve_reboot_target(&cfg, Some("atmosphere")).is_err()); // ambiguous
        assert!(resolve_reboot_target(&cfg, Some("missing")).is_err());
    }
}
