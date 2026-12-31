use crate::{ExitKind, HostResult, NxError, classify_error, files::Transfer};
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
const BOOT_INPUT: u8 = 25;
const APP_CLOSE: u8 = 30;

fn open() -> HostResult<Transfer> {
    let tx = Transfer::open(true)?;
    if tx.usb.status()?["development"] != true {
        return Err("this needs a Switch V2 with an up-to-date NX Connect".into());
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

fn screenshot_on(tx: &mut Transfer) -> HostResult<Vec<u8>> {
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

pub fn screenshot() -> HostResult<Vec<u8>> {
    screenshot_on(&mut open()?)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScreenKind {
    BootOrBlack,
    Lock,
    Home,
    Other,
}

fn box_stats(
    rgb: &[u8],
    w: usize,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
) -> ([f64; 3], [f64; 3], [u8; 3], [u8; 3]) {
    let mut sum = [0.0f64; 3];
    let mut sq = [0.0f64; 3];
    let mut lo = [255u8; 3];
    let mut hi = [0u8; 3];
    let mut count = 0.0f64;
    for y in (y0..y1).step_by(2) {
        let row = y * w * 3;
        for x in (x0..x1).step_by(2) {
            let i = row + x * 3;
            for c in 0..3 {
                let v = rgb[i + c];
                let vf = f64::from(v);
                sum[c] += vf;
                sq[c] += vf * vf;
                lo[c] = lo[c].min(v);
                hi[c] = hi[c].max(v);
            }
            count += 1.0;
        }
    }
    let mut mean = [0.0; 3];
    let mut sd = [0.0; 3];
    for c in 0..3 {
        mean[c] = sum[c] / count;
        sd[c] = (sq[c] / count - mean[c] * mean[c]).max(0.0).sqrt();
    }
    (mean, sd, lo, hi)
}

fn classify_jpeg(jpeg: &[u8]) -> HostResult<ScreenKind> {
    let mut dec = zune_jpeg::JpegDecoder::new(std::io::Cursor::new(jpeg));
    let rgb = dec
        .decode()
        .map_err(|e| format!("JPEG decode failed: {e:?}"))?;
    let info = dec.info().ok_or("missing JPEG dimensions")?;
    let (w, h) = (usize::from(info.width), usize::from(info.height));
    if (w, h) != (1280, 720) || rgb.len() < w * h * 3 {
        return Err(format!("unexpected capture dimensions {w}x{h}").into());
    }

    classify_pixels(&rgb, w)
}

fn classify_pixels(rgb: &[u8], w: usize) -> HostResult<ScreenKind> {
    // Left news/tile area below top-left system/Ultrahand toasts: pure black on boot logo & sleep.
    let (_, sd_news, _, _) = box_stats(rgb, w, 45, 100, 340, 420);
    let news_sd = sd_news[0].max(sd_news[1]).max(sd_news[2]);
    if news_sd < 5.0 {
        return Ok(ScreenKind::BootOrBlack);
    }

    // Four flat background strips flanking the lock-screen Home circle and "A Start/Continue" prompt.
    let strips = [
        box_stats(rgb, w, 420, 140, 640, 560),
        box_stats(rgb, w, 1020, 140, 1240, 560),
        box_stats(rgb, w, 420, 610, 640, 680),
        box_stats(rgb, w, 1020, 610, 1240, 680),
    ];
    let bg_luma: f64 = strips
        .iter()
        .map(|(m, _, _, _)| (m[0] + m[1] + m[2]) / 3.0)
        .sum::<f64>()
        / 4.0;
    let max_bg_sd = strips
        .iter()
        .flat_map(|(_, sd, _, _)| sd.iter().copied())
        .fold(0.0f64, f64::max);
    let max_bg_drift = strips
        .iter()
        .flat_map(|(m, _, _, _)| m.iter().map(|v| (v - bg_luma).abs()))
        .fold(0.0f64, f64::max);

    let (_, _, c_lo, c_hi) = box_stats(rgb, w, 730, 250, 935, 455);
    let (_, _, p_lo, p_hi) = box_stats(rgb, w, 690, 610, 960, 680);
    let contrast = |lo: [u8; 3], hi: [u8; 3]| -> f64 {
        lo.into_iter()
            .chain(hi)
            .map(|v| (f64::from(v) - bg_luma).abs())
            .fold(0.0f64, f64::max)
    };

    if (30.0..=245.0).contains(&bg_luma)
        && max_bg_sd < 4.0
        && max_bg_drift < 8.0
        && contrast(c_lo, c_hi) > 140.0
        && contrast(p_lo, p_hi) > 140.0
        && news_sd > 20.0
    {
        Ok(ScreenKind::Lock)
    } else {
        // Check the red Online and blue Album icons on the V2 HOME bar.
        let red = (540 * w + 265) * 3;
        let blue = (540 * w + 550) * 3;
        if rgb[red].saturating_sub(rgb[red+1]) > 120 &&
            rgb[blue+2].saturating_sub(rgb[blue]) > 100 {
            Ok(ScreenKind::Home)
        } else {
            Ok(ScreenKind::Other)
        }
    }
}

fn is_transient_unlock_err(err: &(dyn std::error::Error + 'static)) -> bool {
    classify_error(err) == ExitKind::Disconnected || err.to_string().contains("startup unlock")
}

trait UnlockIo {
    fn reconnect(&mut self) -> HostResult<()>;
    fn classify_screen(&mut self) -> HostResult<ScreenKind>;
    fn send_unlock(&mut self) -> HostResult<()>;
}

struct LiveUnlockIo(Option<Transfer>);

impl LiveUnlockIo {
    fn conn(&mut self) -> HostResult<&mut Transfer> {
        if self.0.is_none() {
            self.0 = Some(open()?);
        }
        Ok(self.0.as_mut().unwrap())
    }
}

impl UnlockIo for LiveUnlockIo {
    fn reconnect(&mut self) -> HostResult<()> {
        self.0 = None;
        self.0 = Some(open()?);
        Ok(())
    }
    fn classify_screen(&mut self) -> HostResult<ScreenKind> {
        let tx = self.conn()?;
        let jpeg = screenshot_on(tx)?;
        classify_jpeg(&jpeg)
    }
    fn send_unlock(&mut self) -> HostResult<()> {
        let tx = self.conn()?;
        tx.control(UNLOCK, 0, &[])?;
        Ok(())
    }
}

fn unlock_loop<I: UnlockIo, S: FnMut(Duration)>(
    io: &mut I,
    wait: bool,
    timeout: Duration,
    poll: Duration,
    mut sleep: S,
) -> HostResult<Value> {
    let start = Instant::now();
    let mut lock_streak = 0u8;
    let mut home_streak = 0u8;
    loop {
        let screen = match io.classify_screen() {
            Ok(kind) => kind,
            Err(e) if wait && is_transient_unlock_err(&*e) && start.elapsed() < timeout => {
                // Reset streaks on any drop so a reconnect never acts on stale frames.
                lock_streak = 0;
                home_streak = 0;
                if classify_error(&*e) == ExitKind::Disconnected {
                    let _ = io.reconnect();
                }
                sleep(poll);
                continue;
            }
            Err(e) => return Err(e),
        };
        match screen {
            ScreenKind::Lock => {
                lock_streak += 1;
                home_streak = 0;
                if lock_streak >= 2 {
                    // Never retry UNLOCK itself: if it errors, report immediately.
                    io.send_unlock()?;
                    let post_start = Instant::now();
                    while post_start.elapsed() < Duration::from_secs(4) {
                        sleep(poll);
                        match io.classify_screen() {
                            Ok(ScreenKind::Home) => {
                                return Ok(json!({
                                    "unlocked": true,
                                    "presses": 4,
                                    "home_verified": true,
                                    "elapsed_ms": start.elapsed().as_millis() as u64
                                }));
                            }
                            Ok(_) => {}
                            Err(e) if wait && is_transient_unlock_err(&*e) => {
                                if classify_error(&*e) == ExitKind::Disconnected {
                                    let _ = io.reconnect();
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    return Ok(json!({
                        "unlocked": true,
                        "presses": 4,
                        "home_verified": false,
                        "elapsed_ms": start.elapsed().as_millis() as u64
                    }));
                }
            }
            ScreenKind::Home => {
                home_streak += 1;
                lock_streak = 0;
                if home_streak >= 2 {
                    return Ok(json!({
                        "unlocked": false,
                        "already_unlocked": true,
                        "home_verified": true,
                        "elapsed_ms": start.elapsed().as_millis() as u64
                    }));
                }
            }
            // The lock screen is not recognizable until its news pictures have loaded.
            ScreenKind::Other | ScreenKind::BootOrBlack => {
                lock_streak = 0;
                home_streak = 0;
            }
        }
        if start.elapsed() >= timeout {
            break;
        }
        sleep(poll);
    }
    Err("lock screen not detected before timeout. Nothing was pressed. Check a screenshot. If the console is asleep, run `input HOME` and retry".into())
}

fn wait_and_unlock(tx: Transfer, timeout: Duration) -> HostResult<Value> {
    let mut io = LiveUnlockIo(Some(tx));
    unlock_loop(&mut io, true, timeout, Duration::from_millis(250), std::thread::sleep)
}

pub fn unlock(wait: bool, timeout: Option<Duration>) -> HostResult<Value> {
    let deadline = timeout.unwrap_or_else(|| {
        if wait {
            Duration::from_secs(60)
        } else {
            Duration::from_secs(5)
        }
    });
    let mut io = LiveUnlockIo(None);
    unlock_loop(&mut io, wait, deadline, Duration::from_millis(250), std::thread::sleep)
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
    if !(512..=520192).contains(&data.len())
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
    if candidate.len() > 262144 && tx.usb.status()?["unlock_request"] != true {
        return Err("installed updater only accepts 256 KiB. Install the upgrade bridge first".into());
    }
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
    let prev = Sha256::digest(&old);
    let next = Sha256::digest(&candidate);
    let backup = crate::files::save_backup(&current, "nsp")?;
    let tag = u64::from_le_bytes(next[..8].try_into()?);
    let stage = format!("{DIR}/stage-{tag:016x}");
    let mut snapshot = tempfile::tempfile()?;
    snapshot.write_all(&candidate)?;
    snapshot.rewind()?;
    match tx.copy(&stage, snapshot, true, candidate.len() as u64) {
        // Left by an update whose install was refused. INSTALL checks its hash before using it.
        Err(e) if e.to_string() == "SD destination already exists" => (),
        result => drop(result?),
    }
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
    // Comments may use another encoding. Hekate does not care, so neither do we.
    Ok(String::from_utf8_lossy(&fs::read(tmp.path())?).into_owned())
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
        let matched: Vec<&BootEntry> = if let Some((Ok(list), Ok(idx))) =
            q.split_once(':').map(|(l, i)| (l.parse::<u8>(), i.parse::<u16>()))
        {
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

fn can_unlock(cfg: &BootConfig, plan: &RebootPlan) -> bool {
    plan.reason == 1 && cfg.entries.iter().any(|e| {
        e.autoboot_list == plan.list && e.autoboot_idx == u16::from(plan.idx)
            && e.kind == "atmosphere-emummc"
    })
}

trait BootUnlockIo {
    fn boot_input(&mut self) -> HostResult<u8>;
    fn check_home(&mut self) -> HostResult<bool>;
    fn reconnect(&mut self) -> HostResult<()>;
}

struct LiveBootUnlockIo(Option<Transfer>);

impl LiveBootUnlockIo {
    fn conn(&mut self) -> HostResult<&mut Transfer> {
        if self.0.is_none() {
            self.0 = Some(open()?);
        }
        Ok(self.0.as_mut().unwrap())
    }
}

impl BootUnlockIo for LiveBootUnlockIo {
    fn boot_input(&mut self) -> HostResult<u8> {
        let rep = self.conn()?.control(BOOT_INPUT, 0, &[])?;
        let [p] = rep[..] else {
            return Err("invalid boot input report".into());
        };
        Ok(p)
    }
    fn check_home(&mut self) -> HostResult<bool> {
        let jpg = screenshot_on(self.conn()?)?;
        Ok(classify_jpeg(&jpg)? == ScreenKind::Home)
    }
    fn reconnect(&mut self) -> HostResult<()> {
        // Release the claimed USB interface before reopening so connect_usb() does not contend with itself.
        self.0 = None;
        self.0 = Some(open()?);
        Ok(())
    }
}

fn check_boot_unlock_loop<I: BootUnlockIo, S: FnMut(Duration)>(
    io: &mut I,
    boot_timeout: Duration,
    home_timeout: Duration,
    retry_timeout: Duration,
    poll: Duration,
    mut sleep: S,
) -> HostResult<Value> {
    // USB can be back well before the unlock ends and may drop briefly once during boot.
    // BOOT_INPUT and screenshot are read-only; the module owns all input for this reboot.
    let deadline = Instant::now() + boot_timeout;
    let presses = loop {
        match io.boot_input() {
            Ok(p) => break p,
            Err(e) if is_transient_unlock_err(&*e) && Instant::now() < deadline => {
                sleep(poll);
                if classify_error(&*e) == ExitKind::Disconnected {
                    let _ = io.reconnect();
                }
            }
            Err(e) => return Err(e),
        }
    };
    let start = Instant::now();
    loop {
        let home = match io.check_home() {
            Ok(home) => home,
            Err(e) if is_transient_unlock_err(&*e) && start.elapsed() < retry_timeout => {
                sleep(poll);
                if classify_error(&*e) == ExitKind::Disconnected {
                    let _ = io.reconnect();
                }
                continue;
            }
            Err(e) => return Err(e),
        };
        if home || start.elapsed() >= home_timeout {
            return Ok(json!({"source":"sysmodule", "presses":presses,
                "unlocked":home && presses == 4, "home_verified":home}));
        }
        sleep(poll);
    }
}

fn check_boot_unlock(tx: Transfer) -> HostResult<Value> {
    let mut io = LiveBootUnlockIo(Some(tx));
    check_boot_unlock_loop(
        &mut io,
        Duration::from_secs(45),
        Duration::from_secs(5),
        Duration::from_secs(10),
        Duration::from_millis(250),
        std::thread::sleep,
    )
}

pub fn parse_title_id(spec: &str) -> HostResult<u64> {
    let s = spec.trim();
    if s.len() != 16 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(NxError::usage(
            "title ID must be 16 hex characters (for example 0100CD801CE5E000)",
        ));
    }
    let tid = u64::from_str_radix(s, 16)
        .map_err(|_| NxError::usage("invalid 16-hex title ID"))?;
    if tid == 0 {
        return Err(NxError::usage("title ID cannot be zero"));
    }
    Ok(tid)
}

fn close_app_on(mut tx: Transfer, tid: u64) -> HostResult<Value> {
    if tx.usb.status()?["app_control"] != true {
        return Err(NxError::refused(
            "update NX Connect on the Switch to a build with app close support first",
        ));
    }
    let rep = tx.control(APP_CLOSE, 0, &tid.to_le_bytes())?;
    if rep.len() != 9 {
        return Err("invalid close reply".into());
    }
    let pid = u64::from_le_bytes(rep[0..8].try_into()?);
    let exited = rep[8] != 0;
    Ok(json!({
        "closed": true,
        "title_id": format!("{tid:016x}"),
        "pid": pid,
        "exited": exited
    }))
}

pub fn close_app(title_id: &str) -> HostResult<Value> {
    let tid = parse_title_id(title_id)?;
    close_app_on(open()?, tid)
}

pub fn reboot(target: Option<&str>, auto_unlock: bool, force: bool) -> HostResult<Value> {
    let mut tx = open()?;
    let status = tx.usb.status()?;
    if force && status["app_control"] != true {
        return Err(NxError::refused(
            "update NX Connect on the Switch to a build with --force reboot first",
        ));
    }
    let boot_select = status["boot_select"] == true;
    let cfg = discover_boot_config(&mut tx)?;
    let plan = resolve_reboot_target(&cfg, target)?;
    if !boot_select && (plan.reason != 1 || plan.idx != 1 || plan.list != 0) {
        return Err("update NX Connect on the Switch to choose what it starts".into());
    }
    let expected = if plan.expect_nx_connect {
        Some(package_id(&fs::read(installed(&mut tx)?.path())?)?)
    } else {
        None
    };
    let auto_unlock = auto_unlock && can_unlock(&cfg, &plan);
    let local = auto_unlock && status["unlock_request"] == true;
    let rflags = u8::from(local) | (u8::from(force) << 1);
    let payload = if rflags != 0 {
        vec![plan.reason, plan.idx, plan.list, rflags]
    } else if boot_select {
        vec![plan.reason, plan.idx, plan.list]
    } else {
        vec![]
    };
    let result = tx.control(REBOOT, 0, &payload).map(|_| ());
    if let Err(e) = result {
        let expected_drop = matches!(
            e.downcast_ref::<rusb::Error>(),
            Some(rusb::Error::NoDevice | rusb::Error::Io)
        ) || e.downcast_ref::<std::io::Error>().is_some();
        if !expected_drop {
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
            // Forced LAN reports an offline peer as a socket error, auto mode as None.
            disconnected = match crate::connect() {
                Ok(link) => link.is_none(),
                Err(e) => e.downcast_ref::<std::io::Error>().is_some_and(|err| {
                    use std::io::ErrorKind::*;
                    matches!(err.kind(), ConnectionRefused | TimedOut | HostUnreachable | NetworkUnreachable)
                }),
            };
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
            if let Ok(mut t) = open() {
                if let Ok(id) = running(&mut t) {
                    if id != *exp {
                        return Err(format!("expected {exp}, running {id}").into());
                    }
                    let unlock_res = if local {
                        Some(check_boot_unlock(t)?)
                    } else if auto_unlock {
                        Some(wait_and_unlock(t, Duration::from_secs(60))?)
                    } else {
                        None
                    };
                    let home_verified = unlock_res
                        .as_ref()
                        .is_some_and(|v| v["home_verified"] == true);
                    return Ok(json!({
                        "reconnected": true,
                        "running": id,
                        "requested": plan.label,
                        "rtc": {"reason": plan.reason, "autoboot_idx": plan.idx, "autoboot_list": plan.list},
                        "home_verified": home_verified,
                        "unlock": unlock_res
                    }));
                }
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
        assert!(can_unlock(&cfg, &default_plan));
        assert!(!can_unlock(&cfg, &resolve_reboot_target(&cfg, Some("0:2")).unwrap()));
        assert!(!can_unlock(&cfg, &resolve_reboot_target(&cfg, Some("1:1")).unwrap()));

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
        let named = resolve_reboot_target(&cfg, Some("CFW: none")).unwrap_err();
        assert!(named.to_string().contains("no Hekate boot entry"));
    }

    #[test]
    fn classifies_lock_vs_boot_and_home_pixels() {
        let (w, h) = (1280usize, 720usize);
        // Pure black -> BootOrBlack.
        let black = vec![0u8; w * h * 3];
        let (_, sd_news, _, _) = box_stats(&black, w, 45, 100, 340, 420);
        assert!(sd_news[0] < 5.0);
        assert_eq!(classify_pixels(&black, w).unwrap(), ScreenKind::BootOrBlack);

        // Synthetic dark-theme lock screen: flat #2d2d2d right, bright center & prompt, textured news.
        let mut lock = vec![45u8; w * h * 3];
        for y in 100..420 {
            for x in 45..340 {
                let v = if ((x + y) & 16) != 0 { 220 } else { 20 };
                let i = (y * w + x) * 3;
                lock[i..i + 3].fill(v);
            }
        }
        for (x, y) in [(830, 350), (800, 640)] {
            let i = (y * w + x) * 3;
            lock[i..i + 3].fill(255);
        }
        let (m, sd, _, _) = box_stats(&lock, w, 420, 140, 640, 560);
        assert!((m[0] - 45.0).abs() < 0.1 && sd[0] < 0.1);
        let (_, _, _, c_hi) = box_stats(&lock, w, 730, 250, 935, 455);
        assert_eq!(c_hi[0], 255);
        let (_, sd_n, _, _) = box_stats(&lock, w, 45, 100, 340, 420);
        assert!(sd_n[0] > 50.0);
        assert_eq!(classify_pixels(&lock, w).unwrap(), ScreenKind::Lock);
        lock[(350 * w + 830) * 3..][..3].fill(45);
        assert_eq!(classify_pixels(&lock, w).unwrap(), ScreenKind::Other);
        lock[(540 * w + 265) * 3] = 230;
        lock[(540 * w + 550) * 3 + 2] = 255;
        assert_eq!(classify_pixels(&lock, w).unwrap(), ScreenKind::Home);
    }

    #[test]
    fn unlock_wait_survives_usb_drop_and_never_retries_input() {
        struct FakeUnlock {
            screens: Vec<HostResult<ScreenKind>>,
            idx: usize,
            unlock_calls: usize,
            reconnects: usize,
            fail_unlock: bool,
        }
        impl UnlockIo for FakeUnlock {
            fn reconnect(&mut self) -> HostResult<()> {
                self.reconnects += 1;
                Ok(())
            }
            fn classify_screen(&mut self) -> HostResult<ScreenKind> {
                let i = self.idx.min(self.screens.len() - 1);
                self.idx += 1;
                match &self.screens[i] {
                    Ok(k) => Ok(*k),
                    Err(_) => Err(Box::new(rusb::Error::NoDevice)),
                }
            }
            fn send_unlock(&mut self) -> HostResult<()> {
                self.unlock_calls += 1;
                if self.fail_unlock {
                    Err(Box::new(rusb::Error::NoDevice))
                } else {
                    Ok(())
                }
            }
        }

        // 1. USB drop after one lock frame resets streak, reconnects, unlocks once, and survives a drop during HOME check.
        let mut io = FakeUnlock {
            screens: vec![
                Ok(ScreenKind::Lock),
                Err(Box::new(rusb::Error::NoDevice)),
                Ok(ScreenKind::Lock),
                Ok(ScreenKind::Lock),
                Err(Box::new(rusb::Error::NoDevice)),
                Ok(ScreenKind::Home),
            ],
            idx: 0,
            unlock_calls: 0,
            reconnects: 0,
            fail_unlock: false,
        };
        let res = unlock_loop(&mut io, true, Duration::from_secs(2), Duration::from_millis(1), |_| {}).unwrap();
        assert_eq!(res["unlocked"], true);
        assert_eq!(res["home_verified"], true);
        assert_eq!(io.unlock_calls, 1);
        assert_eq!(io.reconnects, 2);

        // 2. USB drop during UNLOCK itself fails immediately and NEVER sends UNLOCK twice.
        let mut io2 = FakeUnlock {
            screens: vec![Ok(ScreenKind::Lock), Ok(ScreenKind::Lock)],
            idx: 0,
            unlock_calls: 0,
            reconnects: 0,
            fail_unlock: true,
        };
        let err = unlock_loop(&mut io2, true, Duration::from_secs(2), Duration::from_millis(1), |_| {}).unwrap_err();
        assert_eq!(classify_error(&*err), ExitKind::Disconnected);
        assert_eq!(io2.unlock_calls, 1);

        // 3. Without --wait, a USB drop fails immediately without reconnecting.
        let mut io3 = FakeUnlock {
            screens: vec![Err(Box::new(rusb::Error::NoDevice))],
            idx: 0,
            unlock_calls: 0,
            reconnects: 0,
            fail_unlock: false,
        };
        let err3 = unlock_loop(&mut io3, false, Duration::from_secs(2), Duration::from_millis(1), |_| {}).unwrap_err();
        assert_eq!(classify_error(&*err3), ExitKind::Disconnected);
        assert_eq!(io3.reconnects, 0);
    }

    #[test]
    fn boot_unlock_retries_busy_without_reconnecting_and_reconnects_on_drop() {
        struct FakeBoot {
            boot_steps: std::collections::VecDeque<HostResult<u8>>,
            home_steps: std::collections::VecDeque<HostResult<bool>>,
            reconnects: usize,
        }
        impl BootUnlockIo for FakeBoot {
            fn boot_input(&mut self) -> HostResult<u8> {
                self.boot_steps.pop_front().unwrap()
            }
            fn check_home(&mut self) -> HostResult<bool> {
                self.home_steps.pop_front().unwrap()
            }
            fn reconnect(&mut self) -> HostResult<()> {
                self.reconnects += 1;
                Ok(())
            }
        }
        let mut io = FakeBoot {
            boot_steps: std::collections::VecDeque::from([
                Err(crate::NxError::refused("an application, transfer or startup unlock is active")),
                Err(Box::new(rusb::Error::NoDevice)),
                Ok(4),
            ]),
            home_steps: std::collections::VecDeque::from([
                Err(crate::NxError::refused("an application, transfer or startup unlock is active")),
                Err(Box::new(rusb::Error::NoDevice)),
                Ok(true),
            ]),
            reconnects: 0,
        };
        let res = check_boot_unlock_loop(
            &mut io,
            Duration::from_secs(2),
            Duration::from_secs(2),
            Duration::from_secs(2),
            Duration::from_millis(1),
            |_| {},
        )
        .unwrap();
        assert_eq!(res["presses"], 4);
        assert_eq!(res["unlocked"], true);
        assert_eq!(res["home_verified"], true);
        assert_eq!(io.reconnects, 2, "must reconnect on NoDevice only, not on startup unlock BUSY");
    }

    #[test]
    fn close_app_refuses_older_modules_and_validates_title_id() {
        assert_eq!(parse_title_id("0100CD801CE5E000").unwrap(), 0x0100cd801ce5e000);
        assert_eq!(classify_error(&*parse_title_id("1234").unwrap_err()), ExitKind::Usage);
        assert_eq!(classify_error(&*parse_title_id("0000000000000000").unwrap_err()), ExitKind::Usage);

        // Against a cap=11 (v0.4.0) Switch, close_app_on refuses with Refused (5) without sending APP_CLOSE.
        struct Cap11Bulk {
            last_req: std::sync::Mutex<Vec<u8>>,
            saw_close: std::sync::Arc<std::sync::atomic::AtomicBool>,
        }
        impl crate::BulkIo for Cap11Bulk {
            fn write_bulk(&self, buf: &[u8], _: Duration) -> Result<usize, rusb::Error> {
                if buf.len() >= 32 && buf.starts_with(b"NXFILE03") && buf[28] == APP_CLOSE {
                    self.saw_close.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                *self.last_req.lock().unwrap() = buf.to_vec();
                Ok(buf.len())
            }
            fn read_bulk(&self, buf: &mut [u8], _: Duration) -> Result<usize, rusb::Error> {
                let req = self.last_req.lock().unwrap().clone();
                if req.len() == 16 && req.starts_with(b"NXSTAT01") {
                    let mut rep = [0u8; 24];
                    rep[..16].copy_from_slice(&req);
                    rep[16..24].copy_from_slice(&[3, 23, 6, 0, 90, 2, 1, 11]);
                    buf[..24].copy_from_slice(&rep);
                    return Ok(24);
                }
                Err(rusb::Error::Timeout)
            }
        }
        let saw = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let usb = crate::Usb::Direct(Box::new(Cap11Bulk {
            last_req: std::sync::Mutex::new(Vec::new()),
            saw_close: std::sync::Arc::clone(&saw),
        }));
        let tx = Transfer::from_usb(usb, true).unwrap();
        let err = close_app_on(tx, 0x0100cd801ce5e000).unwrap_err();
        assert_eq!(classify_error(&*err), ExitKind::Refused);
        assert!(!saw.load(std::sync::atomic::Ordering::SeqCst));
    }
}
