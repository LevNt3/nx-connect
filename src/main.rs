mod dev;
mod files;
mod install;
mod lan;
use files::Action;
use rmcp::{
    ServerHandler, ServiceExt, handler::server::wrapper::Parameters, schemars, tool, tool_handler,
    tool_router,
};
use rusb::{Direction, TransferType};
use serde_json::{Value, json};
use std::{
    error::Error,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

type HostResult<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
const TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum ExitKind {
    General = 1,
    Usage = 2,
    Disconnected = 3,
    NotFound = 4,
    Refused = 5,
}

#[derive(Debug)]
pub(crate) struct NxError {
    pub(crate) kind: ExitKind,
    message: String,
}

impl NxError {
    pub(crate) fn new(kind: ExitKind, message: impl Into<String>) -> Box<dyn Error + Send + Sync> {
        Box::new(Self {
            kind,
            message: message.into(),
        })
    }
    pub(crate) fn disconnected(message: impl Into<String>) -> Box<dyn Error + Send + Sync> {
        Self::new(ExitKind::Disconnected, message)
    }
    pub(crate) fn not_found(message: impl Into<String>) -> Box<dyn Error + Send + Sync> {
        Self::new(ExitKind::NotFound, message)
    }
    pub(crate) fn refused(message: impl Into<String>) -> Box<dyn Error + Send + Sync> {
        Self::new(ExitKind::Refused, message)
    }
    pub(crate) fn usage(message: impl Into<String>) -> Box<dyn Error + Send + Sync> {
        Self::new(ExitKind::Usage, message)
    }
}

impl std::fmt::Display for NxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for NxError {}

pub(crate) fn classify_error(err: &(dyn Error + 'static)) -> ExitKind {
    if let Some(nx) = err.downcast_ref::<NxError>() {
        return nx.kind;
    }
    if let Some(usb) = err.downcast_ref::<rusb::Error>() {
        return match usb {
            rusb::Error::NoDevice
            | rusb::Error::Pipe
            | rusb::Error::Io
            | rusb::Error::Timeout
            | rusb::Error::Interrupted
            | rusb::Error::NotFound => ExitKind::Disconnected,
            rusb::Error::Access | rusb::Error::Busy | rusb::Error::NotSupported => {
                ExitKind::Refused
            }
            _ => ExitKind::General,
        };
    }
    if let Some(io) = err.downcast_ref::<std::io::Error>() {
        use std::io::ErrorKind::*;
        return match io.kind() {
            NotFound => ExitKind::NotFound,
            PermissionDenied | AlreadyExists => ExitKind::Refused,
            ConnectionRefused | ConnectionReset | ConnectionAborted | NotConnected
            | BrokenPipe | TimedOut | WouldBlock | UnexpectedEof | HostUnreachable
            | NetworkUnreachable => {
                ExitKind::Disconnected
            }
            _ => ExitKind::General,
        };
    }
    ExitKind::General
}

pub(crate) fn wrap_error(
    err: Box<dyn Error + Send + Sync>,
    message: String,
) -> Box<dyn Error + Send + Sync> {
    NxError::new(classify_error(&*err), message)
}

const NON_ASCII_0X202_HINT: &str = " (Horizon FAT32 also returns 0x202 for unsupported non-ASCII characters or case variants; prefer ASCII SD paths and verify exact paths with hash)";

fn target_has_non_ascii_sd_path(op: &str, target: &str) -> bool {
    let sd = match op {
        "push" => target.rsplit_once(" -> ").map_or(target, |(_, r)| r),
        "pull" => target.split_once(" -> ").map_or(target, |(r, _)| r),
        "ls" | "hash" | "mkdir" | "mv" | "rm" | "replace" | "replace-set" => target,
        _ => return false,
    };
    !sd.is_ascii()
}

fn with_cmd_context_hint<T>(
    op: &str,
    target: Option<&str>,
    non_ascii_sd: bool,
    res: HostResult<T>,
) -> HostResult<T> {
    res.map_err(|e| {
        let kind = classify_error(&*e);
        let raw = e.to_string();
        let hint = if kind == ExitKind::NotFound && raw.contains("SD path not found") && non_ascii_sd
        {
            NON_ASCII_0X202_HINT
        } else {
            ""
        };
        let msg = match target {
            Some(t) => format!("{op} {t}: {raw}{hint}"),
            None => format!("{op}: {raw}{hint}"),
        };
        NxError::new(kind, msg)
    })
}

fn with_cmd_context<T>(op: &str, target: Option<&str>, res: HostResult<T>) -> HostResult<T> {
    let non_ascii = target.is_some_and(|t| target_has_non_ascii_sd_path(op, t));
    with_cmd_context_hint(op, target, non_ascii, res)
}

fn decode(request: &[u8; 16], reply: &[u8], transport: &str, address: Option<String>) -> HostResult<Value> {
    if reply.len() != 24 || !reply.starts_with(request) {
        return Err("invalid or stale NX Connect response".into());
    }
    let battery = match reply[20] {
        0..=100 => Some(reply[20]),
        255 => None,
        _ => return Err("invalid battery reading".into()),
    };
    let mut obj = json!({
        "connected":true, "transport":transport, "os":"Atmosphère",
        "model":match reply[16] {3=>"Switch V2 (Mariko / Iowa)", _=>"unknown"},
        "product_model_id":reply[16],
        "firmware":format!("{}.{}.{}",reply[17],reply[18],reply[19]),
        "battery_percent":battery, "file_transfer":reply[21]>=1,
        "transfer_version":reply[21], "file_management":reply[22]==1,
        "development":reply[23]>=1, "controller":reply[23]>=2, "install":reply[23]>=3,
        "boot_select":reply[23]>=4, "lan_support":reply[23]>=5,
        "unlock_request":reply[23]>=6, "boot_unlock":reply[23]>=7, "lan_discovery":reply[23]>=8,
        "file_replace":reply[23]>=9, "title_pages":reply[23]>=10,
        "file_hash":reply[23]>=11, "sys_info":reply[23]>=11, "replace_set":reply[23]>=11,
        "app_control":reply[23]>=12, "extended_status":reply[23]>=12
    });
    if let Some(addr) = address {
        obj["address"] = json!(addr);
    }
    Ok(obj)
}

pub(crate) trait BulkIo: Send + Sync {
    fn write_bulk(&self, buf: &[u8], timeout: Duration) -> Result<usize, rusb::Error>;
    fn read_bulk(&self, buf: &mut [u8], timeout: Duration) -> Result<usize, rusb::Error>;
}

struct UsbRaw {
    handle: rusb::DeviceHandle<rusb::GlobalContext>,
    input: u8,
    output: u8,
}

impl BulkIo for UsbRaw {
    fn write_bulk(&self, buf: &[u8], timeout: Duration) -> Result<usize, rusb::Error> {
        self.handle.write_bulk(self.output, buf, timeout)
    }
    fn read_bulk(&self, buf: &mut [u8], timeout: Duration) -> Result<usize, rusb::Error> {
        self.handle.read_bulk(self.input, buf, timeout)
    }
}

pub(crate) enum Usb {
    Direct(Box<dyn BulkIo>),
    Lan(lan::LanLink),
}

pub(crate) fn status_on(usb: &Usb) -> HostResult<Value> {
    let mut st = usb.status()?;
    let extra = if st["extended_status"] == true {
        files::query_ext_status(usb)?
    } else if st["sys_info"] == true {
        files::query_sys_info(usb)?
    } else {
        None
    };
    if let Some(extra) = extra {
        if let (Some(dst), Some(src)) = (st.as_object_mut(), extra.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
    }
    Ok(st)
}

fn status() -> HostResult<Value> {
    match connect()? {
        Some(usb) => status_on(&usb),
        None => Ok(json!({"connected":false,"transport":"none"})),
    }
}

fn connect_usb() -> HostResult<Option<UsbRaw>> {
    // Re-enumerate on each poll so a replug never reuses a stale device handle.
    let mut found = None;
    for device in rusb::devices()?.iter() {
        let Ok(d) = device.device_descriptor() else {
            continue;
        };
        if (d.vendor_id(), d.product_id()) != (0x057e, 0x3000) {
            continue;
        }
        for iface in device.active_config_descriptor()?.interfaces() {
            for desc in iface.descriptors() {
                if (
                    desc.class_code(),
                    desc.sub_class_code(),
                    desc.protocol_code(),
                ) != (0xff, 0x4e, 0x58)
                {
                    continue;
                }
                if found.is_some() {
                    return Err("multiple NX Connect interfaces, connect only one Switch".into());
                }
                let endpoint = |direction| {
                    desc.endpoint_descriptors()
                        .find(|ep| {
                            ep.direction() == direction && ep.transfer_type() == TransferType::Bulk
                        })
                        .map(|ep| ep.address())
                        .ok_or("missing bulk endpoint")
                };
                found = Some((
                    device.clone(),
                    iface.number(),
                    endpoint(Direction::In)?,
                    endpoint(Direction::Out)?,
                ));
            }
        }
    }
    let Some((device, interface, input, output)) = found else {
        return Ok(None);
    };
    let handle = device.open().map_err(|e| -> Box<dyn Error + Send + Sync> {
        match e {
            rusb::Error::Access => NxError::refused("no permission to use the Switch over USB. See Troubleshooting in the README"),
            rusb::Error::NotSupported => NxError::refused("the Switch has no WinUSB driver yet. See Troubleshooting in the README"),
            _ => e.into(),
        }
    })?;
    // Only one command can use the Switch at a time. AI assistants often send several at once.
    let start = Instant::now();
    while let Err(e) = handle.claim_interface(interface) {
        if e != rusb::Error::Busy {
            return Err(e.into());
        }
        if start.elapsed() > Duration::from_secs(10) {
            return Err(NxError::refused("another program is using the Switch. Wait for it to finish or close it"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(Some(UsbRaw {
        handle,
        input,
        output,
    }))
}

fn connect() -> HostResult<Option<Usb>> {
    let pref = std::env::var("NX_TRANSPORT").unwrap_or_default();
    if !pref.eq_ignore_ascii_case("lan") {
        if let Some(raw) = connect_usb()? {
            return Ok(Some(Usb::Direct(Box::new(raw))));
        }
        if pref.eq_ignore_ascii_case("usb") {
            return Ok(None);
        }
    }
    match lan::connect() {
        Ok(link) => Ok(Some(Usb::Lan(link))),
        Err(e) if pref.eq_ignore_ascii_case("lan") => Err(e),
        Err(_) => Ok(None),
    }
}

impl Usb {
    pub(crate) fn transport_name(&self) -> &'static str {
        match self {
            Usb::Direct(_) => "usb",
            Usb::Lan(_) => "lan",
        }
    }
    fn send(&self, bytes: &[u8], timeout: Duration) -> HostResult<()> {
        match self {
            Usb::Direct(u) => {
                let mut rem = bytes;
                while !rem.is_empty() {
                    let n = u.write_bulk(rem, timeout)?;
                    if n == 0 {
                        return Err(NxError::disconnected("short USB write"));
                    }
                    rem = &rem[n..];
                }
                Ok(())
            }
            Usb::Lan(l) => l.send(bytes, timeout),
        }
    }
    fn recv_exact(&self, bytes: &mut [u8], timeout: Duration) -> HostResult<()> {
        match self {
            Usb::Direct(u) => {
                let mut rem = bytes;
                while !rem.is_empty() {
                    let n = u.read_bulk(rem, timeout)?;
                    if n == 0 {
                        return Err(NxError::disconnected("short USB read"));
                    }
                    rem = &mut rem[n..];
                }
                Ok(())
            }
            Usb::Lan(l) => l.recv_exact(bytes, timeout),
        }
    }
    pub(crate) fn exchange(&self, req: &[u8], reply: &mut [u8], timeout: Duration) -> HostResult<usize> {
        match self {
            Usb::Direct(u) => {
                self.send(req, timeout)?;
                let start = Instant::now();
                let mut got = u.read_bulk(reply, timeout)?;
                if got == 0 {
                    return Err(NxError::disconnected("short USB read"));
                }
                // Reassemble split USB bulk replies for matching NXSTAT01 / NXFILE03 headers.
                let min_hdr = if req.len() == 16 && req.starts_with(b"NXSTAT01") {
                    Some(24usize)
                } else if req.len() >= 32 && req.starts_with(b"NXFILE03") {
                    Some(24usize)
                } else {
                    None
                };
                if let Some(hdr_len) = min_hdr {
                    while got < hdr_len && reply[..got.min(16)] == req[..got.min(16)] {
                        let rem = timeout.saturating_sub(start.elapsed());
                        if rem.is_zero() {
                            return Err(rusb::Error::Timeout.into());
                        }
                        let n = u.read_bulk(&mut reply[got..], rem)?;
                        if n == 0 {
                            return Err(NxError::disconnected("short USB read"));
                        }
                        got += n;
                    }
                    if req.starts_with(b"NXFILE03") && got >= 24 && reply[..16] == req[..16] {
                        let body_len = u32::from_le_bytes(reply[20..24].try_into()?) as usize;
                        let total = 24usize.saturating_add(body_len);
                        let expected = total.saturating_add(usize::from(total.is_multiple_of(64)));
                        if expected <= reply.len() {
                            while got < expected {
                                let rem = timeout.saturating_sub(start.elapsed());
                                if rem.is_zero() {
                                    return Err(rusb::Error::Timeout.into());
                                }
                                let n = u.read_bulk(&mut reply[got..], rem)?;
                                if n == 0 {
                                    return Err(NxError::disconnected("short USB read"));
                                }
                                got += n;
                            }
                        }
                    }
                }
                Ok(got)
            }
            Usb::Lan(l) => l.exchange(req, reply, timeout),
        }
    }
    // If an earlier command quit before reading its reply, the Switch still waits to send it
    // and accepts nothing new. Read and drop what it left behind, then ask again.
    fn status(&self) -> HostResult<Value> {
        let Usb::Direct(u) = self else {
            return self.probe();
        };
        for _ in 0..2 {
            match self.probe() {
                Err(e)
                    if !matches!(
                        e.downcast_ref(),
                        Some(rusb::Error::NoDevice | rusb::Error::Io | rusb::Error::Pipe | rusb::Error::NotFound)
                    ) && !e.to_string().contains("short USB write") =>
                {
                    let mut junk = vec![0; files::STREAM_CHUNK];
                    let start = Instant::now();
                    loop {
                        match u.read_bulk(&mut junk, Duration::from_millis(100)) {
                            Ok(0) => break, // ZLP: do not spin on zero-byte reads.
                            Ok(_) => {
                                if start.elapsed() > Duration::from_secs(10) {
                                    return Err(NxError::disconnected(
                                        "the Switch is still sending an interrupted download. Try again, or replug the cable",
                                    ));
                                }
                            }
                            Err(rusb::Error::NoDevice | rusb::Error::Io | rusb::Error::Pipe | rusb::Error::NotFound) => {
                                return Err(e);
                            }
                            Err(_) => break,
                        }
                    }
                    // Drop the interrupted transfer too, or the next command is refused as busy.
                    let mut abort = Vec::new();
                    files::build_control(&mut abort, &[0; 8], 0, files::ABORT, &[]);
                    let _ = self.exchange(&abort, &mut junk, TIMEOUT);
                }
                done => return done,
            }
        }
        self.probe().map_err(|e| match e.downcast_ref() {
            Some(rusb::Error::Timeout) => {
                NxError::disconnected("the Switch is not answering. It may be asleep or busy. Wake it and try again")
            }
            _ => e,
        })
    }
    fn probe(&self) -> HostResult<Value> {
        let mut request = *b"NXSTAT01........";
        let id = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as u64;
        request[8..].copy_from_slice(&id.to_le_bytes());
        let mut reply = [0; 1024];
        let len = self.exchange(&request, &mut reply, TIMEOUT)?;
        let addr = match self {
            Usb::Direct(_) => None,
            Usb::Lan(l) => Some(l.addr.to_string()),
        };
        decode(&request, &reply[..len], self.transport_name(), addr)
    }
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct CopyArgs {
    /// File relative to NX_FILES (defaults to ./nx-files).
    local: String,
    /// Absolute SD path, for example /switch/test.bin.
    remote: String,
    /// Optional transfer speed limit, for example "500K" or "5M".
    limit_rate: Option<String>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ReplaceArgs {
    /// File relative to NX_FILES (defaults to ./nx-files).
    local: String,
    /// Existing SD file to overwrite, for example /switchroot/winx-iowa/bl33.bin.
    remote: String,
    /// Optional expected SHA-256 hex digest of the current SD file. Refuses without changes if it differs.
    expected_sha256: Option<String>,
    /// Optional SD card path to keep the old file as a backup (refuses if already taken).
    sd_backup: Option<String>,
    /// Optional transfer speed limit, for example "500K" or "5M".
    limit_rate: Option<String>,
    /// Must be true to overwrite the SD file.
    confirm: bool,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ReplaceItemArgs {
    /// File relative to NX_FILES (defaults to ./nx-files).
    local: String,
    /// Existing SD file to overwrite.
    remote: String,
    /// Optional expected SHA-256 hex digest of the current SD file.
    expected_sha256: Option<String>,
    /// Optional SD card backup path (refuses if already taken).
    sd_backup: Option<String>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ReplaceSetArgs {
    /// 1..=8 files to stage, verify, and swap together in one Switch commit.
    items: Vec<ReplaceItemArgs>,
    /// Optional transfer speed limit, for example "500K" or "5M".
    limit_rate: Option<String>,
    /// Must be true to overwrite the SD files.
    confirm: bool,
}

/// Resolve a tool's file name and keep it inside NX_FILES.
fn shared_path(local: &str, exists: bool) -> HostResult<PathBuf> {
    let root = std::env::var_os("NX_FILES").unwrap_or_else(|| "nx-files".into());
    inside(Path::new(&root), local, exists)
}

fn inside(root: &Path, local: &str, exists: bool) -> HostResult<PathBuf> {
    let root = root
        .canonicalize()
        .map_err(|e| format!("NX_FILES folder {}: {e}", root.display()))?;
    let path = root.join(local);
    let real = if exists { &path } else { path.parent().ok_or("missing parent")? }
        .canonicalize()
        .map_err(|e| format!("{local}: {e}"))?;
    if !real.starts_with(root) || Path::new(local).is_absolute() {
        return Err("outside NX_FILES".into());
    }
    Ok(if exists { real } else { path })
}

async fn copy_tool(args: CopyArgs, upload: bool) -> Result<String, String> {
    tokio::task::spawn_blocking(move || -> HostResult<Value> {
        let limit_rate = args.limit_rate.as_deref().map(files::parse_rate).transpose()?;
        let policy = files::WritePolicy {
            limit_rate,
            allow_dir: None,
        };
        files::transfer_with(upload, &shared_path(&args.local, upload)?, &args.remote, &policy)
    })
    .await
    .map_err(|e| e.to_string())?
    .map(|v| v.to_string())
    .map_err(|e| e.to_string())
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct HashArgs {
    /// Absolute SD file path, for example /switch/peak/libil2cpp.so.
    path: String,
    /// Optional overall timeout in seconds (default 120).
    timeout_secs: Option<u64>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct SdPath {
    path: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct MoveArgs {
    path: String,
    destination: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct DeleteArgs {
    path: String,
    confirm: bool,
}

async fn manage_tool(action: Action, path: String, dest: Option<String>) -> Result<String, String> {
    tokio::task::spawn_blocking(move || files::manage(action, &path, dest.as_deref()))
        .await
        .map_err(|e| e.to_string())?
        .map(|v| v.to_string())
        .map_err(|e| e.to_string())
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct Confirm {
    confirm: bool,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct RebootArgs {
    /// Must be true to reboot the console.
    confirm: bool,
    /// Optional boot target: Hekate entry name, ID, list:idx (e.g. "0:1", "1:1"), "hekate", or "ums". Defaults to Atmosphere emuMMC.
    target: Option<String>,
    /// Automatically detect the initial lock screen and unlock to HOME after an emuMMC reboot (default true).
    unlock: Option<bool>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct UnlockArgs {
    /// Must be true to unlock the console.
    confirm: bool,
    /// Wait for USB reconnect and the lock screen to appear (default false).
    wait: Option<bool>,
    /// Optional wait timeout in seconds when wait=true (default 60).
    timeout_secs: Option<u64>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct ControllerArgs {
    /// Ordered sequence of 1..=32 virtual Pro Controller input steps (total duration <= 25s).
    steps: Vec<dev::InputStep>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct InstallArgs {
    /// NSP, NSZ, XCI, or XCZ file relative to NX_FILES (defaults to ./nx-files).
    local: String,
    /// Target Switch storage: "sd" (default) or "nand".
    storage: Option<String>,
    /// Must be true to install a title onto the Switch.
    confirm: bool,
}

async fn dev_job(job: fn() -> HostResult<Value>) -> Result<String, String> {
    tokio::task::spawn_blocking(job)
        .await
        .map_err(|e| e.to_string())?
        .map(|v| v.to_string())
        .map_err(|e| e.to_string())
}

fn validate_timeout_secs(secs: Option<u64>) -> HostResult<Option<Duration>> {
    match secs {
        Some(0) => Err(NxError::usage("timeout must be >= 1 second")),
        Some(s) => Ok(Some(Duration::from_secs(s))),
        None => Ok(None),
    }
}

struct Server;
#[tool_router]
impl Server {
    #[tool(description = "Return the running NX Connect executable build ID.")]
    async fn device_build(&self) -> Result<String, String> {
        dev_job(dev::build).await
    }

    #[tool(
        description = "Capture the current Switch screen. Inspect before and after the unlock sequence."
    )]
    async fn screenshot(&self) -> Result<rmcp::model::CallToolResult, String> {
        use base64::prelude::*;
        use rmcp::model::{CallToolResult, ContentBlock};
        let jpg = tokio::task::spawn_blocking(dev::screenshot)
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        Ok(CallToolResult::success(vec![ContentBlock::image(
            BASE64_STANDARD.encode(jpg),
            "image/jpeg",
        )]))
    }

    #[tool(
        description = "Back up then replace NX Connect only, using the configured NX_BUILD package. Does not reboot."
    )]
    async fn device_update(&self, Parameters(args): Parameters<Confirm>) -> Result<String, String> {
        if !args.confirm {
            return Err("update requires confirm=true".into());
        }
        dev_job(|| {
            let path = std::env::var_os("NX_BUILD")
                .ok_or("set NX_BUILD to the trusted NX Connect exefs.nsp")?;
            dev::update(Path::new(&path))
        })
        .await
    }

    #[tool(
        description = "List discovered Hekate boot entries from /bootloader/hekate_ipl.ini and /bootloader/ini/*.ini without modifying bootloader defaults."
    )]
    async fn boot_entries(&self) -> Result<String, String> {
        dev_job(dev::boot_entries).await
    }

    #[tool(
        description = "Request a one-time Mariko RTC boot to Atmosphere emuMMC (default) or a specified Hekate entry, 'hekate' menu, or 'ums'. Automatically detects the lock screen and unlocks to HOME on emuMMC unless unlock=false."
    )]
    async fn device_reboot(
        &self,
        Parameters(args): Parameters<RebootArgs>,
    ) -> Result<String, String> {
        if !args.confirm {
            return Err("restart requires confirm=true".into());
        }
        let auto_unlock = args.unlock.unwrap_or(true);
        tokio::task::spawn_blocking(move || dev::reboot(args.target.as_deref(), auto_unlock, false))
            .await
            .map_err(|e| e.to_string())?
            .map(|v| v.to_string())
            .map_err(|e| e.to_string())
    }

    #[tool(
        description = "Detect the Switch initial lock screen locally, send four A presses only if confirmed, and verify HOME. Set wait=true to wait (default 60s) across wake/boot and transient USB drops."
    )]
    async fn device_unlock(
        &self,
        Parameters(args): Parameters<UnlockArgs>,
    ) -> Result<String, String> {
        if !args.confirm {
            return Err("unlock requires confirm=true".into());
        }
        let wait = args.wait.unwrap_or(false);
        let timeout = validate_timeout_secs(args.timeout_secs).map_err(|e| e.to_string())?;
        tokio::task::spawn_blocking(move || dev::unlock(wait, timeout))
            .await
            .map_err(|e| e.to_string())?
            .map(|v| v.to_string())
            .map_err(|e| e.to_string())
    }

    #[tool(
        description = "Send 1..=32 virtual Pro Controller input steps (buttons, sticks, holds, waits; max 25s total). Keeps the virtual controller attached until controller_detach."
    )]
    async fn controller_input(
        &self,
        Parameters(args): Parameters<ControllerArgs>,
    ) -> Result<String, String> {
        tokio::task::spawn_blocking(move || dev::input(&args.steps))
            .await
            .map_err(|e| e.to_string())?
            .map(|v| v.to_string())
            .map_err(|e| e.to_string())
    }

    #[tool(description = "Detach the virtual Pro Controller if attached.")]
    async fn controller_detach(&self) -> Result<String, String> {
        dev_job(dev::detach).await
    }

    #[tool(
        description = "Stream-install an NSP, NSZ, XCI, or XCZ title from NX_FILES onto Switch SD (default) or NAND with SHA-256 verification and host-side NSZ decompression. Requires confirm=true."
    )]
    async fn game_install(&self, Parameters(args): Parameters<InstallArgs>) -> Result<String, String> {
        if !args.confirm {
            return Err("install requires confirm=true".into());
        }
        tokio::task::spawn_blocking(move || -> HostResult<Value> {
            let path = shared_path(&args.local, true)?;
            let storage = match args.storage.as_deref() {
                Some(s) => install::Storage::parse(s)?,
                None => install::Storage::Sd,
            };
            install::install_title(&path, storage)
        })
        .await
        .map_err(|e| e.to_string())?
        .map(|v| v.to_string())
        .map_err(|e| e.to_string())
    }

    #[tool(description = "List installed application title IDs reported by Switch NS.")]
    async fn title_list(&self) -> Result<String, String> {
        dev_job(install::list_titles).await
    }

    #[tool(description = "Query the Switch LAN listener status, port, and current Wi-Fi IP address.")]
    async fn lan_status(&self) -> Result<String, String> {
        dev_job(lan::lan_status).await
    }

    #[tool(description = "List an SD directory by absolute path. Use / for root.")]
    async fn file_list(&self, Parameters(args): Parameters<SdPath>) -> Result<String, String> {
        manage_tool(Action::List, args.path, None).await
    }
    #[tool(description = "Compute the SHA-256 and size of an existing file directly on the Switch SD card.")]
    async fn file_hash(&self, Parameters(args): Parameters<HashArgs>) -> Result<String, String> {
        let timeout = validate_timeout_secs(args.timeout_secs)
            .map_err(|e| e.to_string())?
            .unwrap_or(files::DEFAULT_HASH_TIMEOUT);
        tokio::task::spawn_blocking(move || files::hash(&args.path, timeout))
            .await
            .map_err(|e| e.to_string())?
            .map(|v| v.to_string())
            .map_err(|e| e.to_string())
    }
    #[tool(description = "Create one SD directory in an existing parent.")]
    async fn file_mkdir(&self, Parameters(args): Parameters<SdPath>) -> Result<String, String> {
        manage_tool(Action::Mkdir, args.path, None).await
    }
    #[tool(
        description = "Move or rename an SD file or directory to a new absolute destination without overwriting."
    )]
    async fn file_move(&self, Parameters(args): Parameters<MoveArgs>) -> Result<String, String> {
        manage_tool(Action::Move, args.path, Some(args.destination)).await
    }
    #[tool(
        description = "Permanently delete one SD file or empty folder. Set confirm to true only for authorized deletions."
    )]
    async fn file_delete(
        &self,
        Parameters(args): Parameters<DeleteArgs>,
    ) -> Result<String, String> {
        if !args.confirm {
            return Err("deletion requires confirm=true".into());
        }
        manage_tool(Action::Remove, args.path, None).await
    }

    #[tool(description = "Upload a file from NX_FILES to a new SD card path. Verify SHA-256.")]
    async fn file_upload(&self, Parameters(args): Parameters<CopyArgs>) -> Result<String, String> {
        copy_tool(args, true).await
    }
    #[tool(
        description = "Overwrite one existing SD file. Optionally verify expected_sha256 first and keep an on-SD backup at sd_backup; otherwise saves a verified host backup and reads back. Atmosphere, Hekate and Nintendo files are rejected."
    )]
    async fn file_replace(
        &self,
        Parameters(args): Parameters<ReplaceArgs>,
    ) -> Result<String, String> {
        if !args.confirm {
            return Err("replacement requires confirm=true".into());
        }
        tokio::task::spawn_blocking(move || -> HostResult<Value> {
            let limit_rate = args.limit_rate.as_deref().map(files::parse_rate).transpose()?;
            let policy = files::WritePolicy {
                limit_rate,
                allow_dir: None,
            };
            files::replace_with_policy(
                &files::ReplaceSpec {
                    local: shared_path(&args.local, true)?,
                    remote: args.remote,
                    expected_sha256: args.expected_sha256,
                    sd_backup: args.sd_backup,
                },
                &policy,
            )
        })
        .await
        .map_err(|e| e.to_string())?
        .map(|v| v.to_string())
        .map_err(|e| e.to_string())
    }

    #[tool(
        description = "Stage, verify, and swap 1..=8 existing SD files together in a single Switch commit, with optional expected_sha256 checks and sd_backup paths. Rolls back the whole set on any rename error."
    )]
    async fn file_replace_set(
        &self,
        Parameters(args): Parameters<ReplaceSetArgs>,
    ) -> Result<String, String> {
        if !args.confirm {
            return Err("replacement requires confirm=true".into());
        }
        tokio::task::spawn_blocking(move || -> HostResult<Value> {
            let limit_rate = args.limit_rate.as_deref().map(files::parse_rate).transpose()?;
            let policy = files::WritePolicy {
                limit_rate,
                allow_dir: None,
            };
            let specs: Vec<_> = args
                .items
                .into_iter()
                .map(|i| {
                    Ok(files::ReplaceSpec {
                        local: shared_path(&i.local, true)?,
                        remote: i.remote,
                        expected_sha256: i.expected_sha256,
                        sd_backup: i.sd_backup,
                    })
                })
                .collect::<HostResult<_>>()?;
            files::replace_set_with_policy(&specs, &policy)
        })
        .await
        .map_err(|e| e.to_string())?
        .map(|v| v.to_string())
        .map_err(|e| e.to_string())
    }

    #[tool(description = "Download an SD file into NX_FILES without overwriting. Verify SHA-256.")]
    async fn file_download(
        &self,
        Parameters(args): Parameters<CopyArgs>,
    ) -> Result<String, String> {
        copy_tool(args, false).await
    }

    #[tool(description = "Query a USB-connected NX Connect Switch. Poll again after reconnecting.")]
    async fn device_status(&self) -> std::result::Result<String, String> {
        tokio::task::spawn_blocking(|| status().map(|v| v.to_string()).map_err(|e| e.to_string()))
            .await
            .map_err(|e| e.to_string())?
    }
}

#[tool_handler]
impl ServerHandler for Server {}

const USAGE: &str = "\
usage: nx-connect COMMAND

Console
  status                                   show connection, telemetry and foreground
                                           (home_or_system_dialog/home_ready need a screenshot to confirm clean HOME)
  wait [--timeout SEC] [--settle SEC]      wait until connected and settled (exit 3 on timeout)
  watch                                    print the status every second
  screenshot NEW.jpg                       save what is on the screen
  input STEP...                            press buttons, e.g. a, home, lstick:32767,0@500
  detach                                   disconnect the virtual controller
  unlock --yes [--wait [--timeout SEC]]    unlock the lock screen

Files on the SD card (/SD is a path such as /switch/test.bin)
  ls [/SD]                                 list a folder
  hash [--timeout SEC] /SD                 compute SHA-256 of an existing SD file on the Switch
  push [--limit-rate RATE] [--allow-dir /DIR] LOCAL /SD
                                           copy a file to the Switch (verifies transfer stream)
  pull [--limit-rate RATE] /SD LOCAL       copy a file from the Switch
  replace --yes [--expect-sha256 HEX] [--sd-backup /SD] [--limit-rate RATE] [--allow-dir /DIR] LOCAL /SD
                                           overwrite a file, keeping a backup
  replace-set --yes [--limit-rate RATE] [--allow-dir /DIR] --file LOCAL /SD [--expect-sha256 HEX] [--sd-backup /SD] ...
                                           stage and swap 1..=8 files as one set
  mkdir [--allow-dir /DIR] /SD             create a folder
  mv [--allow-dir /DIR] /FROM /TO          move or rename
  rm --yes [--allow-dir /DIR] /SD          delete a file or empty folder

Games
  titles                                   list installed titles
  install [--sd|--nand] FILE               install an NSP, NSZ, XCI or XCZ file

Restarting and updating
  boot-entries                             list what the Switch can start
  close --yes --title ID                   force-close a hung app ONLY if its 16-hex title ID matches
                                           (WARNING: unsaved progress is lost; active saves can be damaged)
  reboot --yes [--no-unlock] [--force] [TARGET]
                                           restart; --force bypasses the running-game check
                                           (WARNING: unsaved progress is lost; active saves can be damaged)
  build-id                                 show the running NX Connect build
  update EXEFS.NSP                         update NX Connect on the Switch

Wi-Fi (experimental)
  lan-status                               show the Wi-Fi settings
  lan-diagnose --lan-status FILE [--status FILE] [--tcp STATE] [--discovery STATE]
                                           offline diagnosis from captured JSON (never contacts Switch)
  lan-diagnose --bundle FILE [--tcp STATE] [--discovery STATE]
                                           offline diagnosis from a combined JSON fixture
  lan-setup CIDR[,CIDR...] [PORT] [IP]     set up Wi-Fi over USB
  lan-host IP[:PORT]                       set the Switch address by hand

AI assistants
  mcp                                      run as an MCP server

Guide: https://github.com/LevNt3/nx-connect/blob/main/docs/usage.md
";

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    match run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            let code = classify_error(&*e) as u8;
            eprintln!("Error: {e}");
            std::process::ExitCode::from(code)
        }
    }
}

fn wait_for_ready<F, S>(
    timeout: Duration,
    settle: Duration,
    poll: Duration,
    mut probe: F,
    mut sleep: S,
) -> HostResult<Value>
where
    F: FnMut() -> HostResult<Value>,
    S: FnMut(Duration),
{
    let start = Instant::now();
    let mut stable_since: Option<Instant> = None;
    loop {
        match probe() {
            Ok(mut st) if st["connected"] == true => {
                // Keep waiting if home_ready is false, or if proto 11 SYS_INFO was BUSY during startup unlock.
                let waiting_for_home = st.get("home_ready").and_then(Value::as_bool) == Some(false)
                    || (st["sys_info"] == true && st.get("home_ready").is_none());
                if waiting_for_home {
                    stable_since = None;
                } else {
                    let since = *stable_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= settle {
                        st["waited_ms"] = json!(start.elapsed().as_millis() as u64);
                        st["settled_ms"] = json!(since.elapsed().as_millis() as u64);
                        return Ok(st);
                    }
                }
            }
            Ok(_) => {
                stable_since = None;
            }
            Err(e) if classify_error(&*e) == ExitKind::Disconnected => {
                stable_since = None;
            }
            Err(e) => return Err(e),
        }
        if start.elapsed() >= timeout {
            return Err(NxError::disconnected(format!(
                "timed out after {}s waiting for a settled Switch connection",
                timeout.as_secs()
            )));
        }
        let rem = timeout.saturating_sub(start.elapsed());
        sleep(poll.min(rem));
    }
}

fn parse_wait_args(args: &[String]) -> HostResult<(Duration, Duration)> {
    let mut timeout = 60u64;
    let mut settle = 2u64;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--timeout" => {
                i += 1;
                timeout = args
                    .get(i)
                    .ok_or_else(|| NxError::usage("missing seconds for --timeout"))?
                    .parse()
                    .map_err(|_| NxError::usage("invalid seconds for --timeout"))?;
                if timeout == 0 {
                    return Err(NxError::usage("--timeout must be >= 1"));
                }
            }
            "--settle" => {
                i += 1;
                settle = args
                    .get(i)
                    .ok_or_else(|| NxError::usage("missing seconds for --settle"))?
                    .parse()
                    .map_err(|_| NxError::usage("invalid seconds for --settle"))?;
            }
            other => return Err(NxError::usage(format!("unknown option for wait: {other}"))),
        }
        i += 1;
    }
    Ok((Duration::from_secs(timeout), Duration::from_secs(settle)))
}

fn parse_unlock_args(args: &[String]) -> HostResult<(bool, Option<Duration>)> {
    let mut yes = false;
    let mut wait = false;
    let mut timeout = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--yes" => yes = true,
            "--wait" => wait = true,
            "--timeout" => {
                i += 1;
                let secs: u64 = args
                    .get(i)
                    .ok_or_else(|| NxError::usage("missing seconds for --timeout"))?
                    .parse()
                    .map_err(|_| NxError::usage("invalid seconds for --timeout"))?;
                if secs == 0 {
                    return Err(NxError::usage("--timeout must be >= 1"));
                }
                timeout = Some(Duration::from_secs(secs));
            }
            other => return Err(NxError::usage(format!("unknown option for unlock: {other}"))),
        }
        i += 1;
    }
    if !yes {
        return Err(NxError::refused("unlock requires --yes"));
    }
    Ok((wait, timeout))
}

fn parse_lan_diagnose_args(
    args: &[String],
) -> HostResult<(
    Option<String>,
    Option<String>,
    Option<String>,
    Option<lan::TcpProbe>,
    Option<lan::DiscoveryProbe>,
)> {
    let mut lan_status = None;
    let mut status = None;
    let mut bundle = None;
    let mut tcp = None;
    let mut discovery = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--lan-status" => {
                if lan_status.is_some() {
                    return Err(NxError::usage("duplicate --lan-status"));
                }
                i += 1;
                lan_status = Some(
                    args.get(i)
                        .ok_or_else(|| NxError::usage("missing path for --lan-status"))?
                        .clone(),
                );
            }
            "--status" => {
                if status.is_some() {
                    return Err(NxError::usage("duplicate --status"));
                }
                i += 1;
                status = Some(
                    args.get(i)
                        .ok_or_else(|| NxError::usage("missing path for --status"))?
                        .clone(),
                );
            }
            "--bundle" => {
                if bundle.is_some() {
                    return Err(NxError::usage("duplicate --bundle"));
                }
                i += 1;
                bundle = Some(
                    args.get(i)
                        .ok_or_else(|| NxError::usage("missing path for --bundle"))?
                        .clone(),
                );
            }
            "--tcp" => {
                if tcp.is_some() {
                    return Err(NxError::usage("duplicate --tcp"));
                }
                i += 1;
                let v = args
                    .get(i)
                    .ok_or_else(|| NxError::usage("missing state for --tcp"))?;
                tcp = Some(lan::TcpProbe::parse(v)?);
            }
            "--discovery" => {
                if discovery.is_some() {
                    return Err(NxError::usage("duplicate --discovery"));
                }
                i += 1;
                let v = args
                    .get(i)
                    .ok_or_else(|| NxError::usage("missing state for --discovery"))?;
                discovery = Some(lan::DiscoveryProbe::parse(v)?);
            }
            other => {
                return Err(NxError::usage(format!(
                    "unknown option for lan-diagnose: {other}"
                )));
            }
        }
        i += 1;
    }
    if bundle.is_some() && (lan_status.is_some() || status.is_some()) {
        return Err(NxError::usage(
            "use either --bundle or --lan-status/--status, not both",
        ));
    }
    if bundle.is_none() && lan_status.is_none() {
        return Err(NxError::usage(
            "lan-diagnose requires --lan-status FILE or --bundle FILE",
        ));
    }
    if lan_status.as_deref() == Some("-") && status.as_deref() == Some("-") {
        return Err(NxError::usage("cannot read both --lan-status and --status from stdin"));
    }
    Ok((lan_status, status, bundle, tcp, discovery))
}

async fn run() -> HostResult<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [cmd] if matches!(cmd.as_str(), "--help" | "-h" | "help") => print!("{USAGE}"),
        [cmd] if matches!(cmd.as_str(), "--version" | "-V") => {
            println!("nx-connect {}", env!("CARGO_PKG_VERSION"))
        }
        [cmd] if cmd == "build-id" => println!("{}", with_cmd_context("build-id", None, dev::build())?),
        [cmd, path] if cmd == "screenshot" => {
            let data = with_cmd_context("screenshot", Some(path), dev::screenshot())?;
            with_cmd_context("screenshot", Some(path), (|| -> HostResult<()> {
                std::io::Write::write_all(&mut std::fs::File::create_new(path)?, &data)?;
                Ok(())
            })())?;
        }
        [cmd, rest @ ..] if cmd == "unlock" => {
            let (wait, timeout) = parse_unlock_args(rest)?;
            println!("{}", with_cmd_context("unlock", None, dev::unlock(wait, timeout))?)
        }
        [cmd, rest @ ..] if cmd == "wait" => {
            let (timeout, settle) = parse_wait_args(rest)?;
            let v = with_cmd_context(
                "wait",
                None,
                wait_for_ready(timeout, settle, Duration::from_millis(500), status, std::thread::sleep),
            )?;
            println!("{v}");
        }
        [cmd, rest @ ..] if cmd == "input" && !rest.is_empty() => {
            let steps: Vec<_> = rest
                .iter()
                .map(|s| dev::parse_step_spec(s))
                .collect::<HostResult<_>>()?;
            println!("{}", with_cmd_context("input", None, dev::input(&steps))?);
        }
        [cmd] if cmd == "detach" => println!("{}", with_cmd_context("detach", None, dev::detach())?),
        [cmd, path] if cmd == "install" => {
            println!(
                "{}",
                with_cmd_context("install", Some(path), install::install_title(path.as_ref(), install::Storage::Sd))?
            )
        }
        [cmd, flag, path] if cmd == "install" && matches!(flag.as_str(), "--sd" | "--nand") => {
            let storage = if flag == "--nand" {
                install::Storage::Nand
            } else {
                install::Storage::Sd
            };
            println!(
                "{}",
                with_cmd_context("install", Some(path), install::install_title(path.as_ref(), storage))?
            )
        }
        [cmd] if cmd == "titles" => println!("{}", with_cmd_context("titles", None, install::list_titles())?),
        [cmd] if cmd == "lan-status" => println!("{}", with_cmd_context("lan-status", None, lan::lan_status())?),
        [cmd, rest @ ..] if cmd == "lan-diagnose" => {
            let (lan_p, st_p, bun_p, tcp, disc) = parse_lan_diagnose_args(rest)?;
            println!(
                "{}",
                with_cmd_context(
                    "lan-diagnose",
                    None,
                    lan::lan_diagnose(lan_p.as_deref(), st_p.as_deref(), bun_p.as_deref(), tcp, disc),
                )?
            )
        }
        [cmd, cidr] if cmd == "lan-setup" => {
            println!("{}", with_cmd_context("lan-setup", Some(cidr), lan::lan_setup(cidr, 7331, None))?)
        }
        [cmd, cidr, port] if cmd == "lan-setup" => {
            let p: u16 = port.parse().map_err(|_| NxError::usage("invalid port"))?;
            println!("{}", with_cmd_context("lan-setup", Some(cidr), lan::lan_setup(cidr, p, None))?)
        }
        [cmd, cidr, port, ip] if cmd == "lan-setup" => {
            let p: u16 = port.parse().map_err(|_| NxError::usage("invalid port"))?;
            println!("{}", with_cmd_context("lan-setup", Some(cidr), lan::lan_setup(cidr, p, Some(ip)))?)
        }
        [cmd, host] if cmd == "lan-host" => {
            println!("{}", with_cmd_context("lan-host", Some(host), lan::lan_set_host(host))?)
        }
        [cmd] if cmd == "boot-entries" => println!("{}", with_cmd_context("boot-entries", None, dev::boot_entries())?),
        [cmd, rest @ ..] if cmd == "close" => {
            let title_id = parse_close_args(rest)?;
            println!("{}", with_cmd_context("close", Some(&title_id), dev::close_app(&title_id))?)
        }
        [cmd, rest @ ..] if cmd == "reboot" => {
            let (target, auto_unlock, force) = parse_reboot_args(rest)?;
            println!(
                "{}",
                with_cmd_context("reboot", target.as_deref(), dev::reboot(target.as_deref(), auto_unlock, force))?
            )
        }
        [cmd, path] if cmd == "update" => {
            println!("{}", with_cmd_context("update", Some(path), dev::update(path.as_ref()))?)
        }

        [cmd] if cmd == "ls" => println!("{}", with_cmd_context("ls", Some("/"), files::manage(Action::List, "/", None))?),
        [cmd, path] if cmd == "ls" => println!("{}", with_cmd_context("ls", Some(path), files::manage(Action::List, path, None))?),
        [cmd, rest @ ..] if cmd == "hash" => {
            let (path, timeout) = parse_hash_args(rest)?;
            println!("{}", with_cmd_context("hash", Some(&path), files::hash(&path, timeout))?)
        }
        [cmd, rest @ ..] if cmd == "mkdir" => {
            let (policy, pos) = extract_policy_flags(rest, false, true)?;
            reject_unknown_flags(&pos, "mkdir")?;
            let [path] = pos.as_slice() else {
                return Err(NxError::usage("usage: nx-connect mkdir [--allow-dir /DIR] /SD"));
            };
            println!(
                "{}",
                with_cmd_context("mkdir", Some(path), files::manage_with(Action::Mkdir, path, None, policy.allow_dir.as_deref()))?
            )
        }
        [cmd, rest @ ..] if cmd == "mv" => {
            let (policy, pos) = extract_policy_flags(rest, false, true)?;
            reject_unknown_flags(&pos, "mv")?;
            let [path, dest] = pos.as_slice() else {
                return Err(NxError::usage("usage: nx-connect mv [--allow-dir /DIR] /FROM /TO"));
            };
            let label = format!("{path} -> {dest}");
            println!(
                "{}",
                with_cmd_context("mv", Some(&label), files::manage_with(Action::Move, path, Some(dest), policy.allow_dir.as_deref()))?
            )
        }
        [cmd, rest @ ..] if cmd == "rm" => {
            let (policy, rem) = extract_policy_flags(rest, false, true)?;
            let (yes, pos) = extract_yes(&rem);
            reject_unknown_flags(&pos, "rm")?;
            if !yes {
                return Err(NxError::refused("rm requires --yes"));
            }
            let [path] = pos.as_slice() else {
                return Err(NxError::usage("usage: nx-connect rm --yes [--allow-dir /DIR] /SD"));
            };
            println!(
                "{}",
                with_cmd_context("rm", Some(path), files::manage_with(Action::Remove, path, None, policy.allow_dir.as_deref()))?
            )
        }
        [cmd, rest @ ..] if cmd == "push" => {
            let (policy, pos) = extract_policy_flags(rest, true, true)?;
            reject_unknown_flags(&pos, "push")?;
            let [local, remote] = pos.as_slice() else {
                return Err(NxError::usage("usage: nx-connect push [--limit-rate RATE] [--allow-dir /DIR] LOCAL /SD"));
            };
            let label = format!("{local} -> {remote}");
            println!(
                "{}",
                with_cmd_context("push", Some(&label), files::transfer_with(true, local.as_ref(), remote, &policy))?
            )
        }
        [cmd, rest @ ..] if cmd == "replace" => {
            let (spec, policy) = parse_replace_args(rest)?;
            let remote = spec.remote.clone();
            let non_ascii = !spec.remote.is_ascii()
                || spec.sd_backup.as_deref().is_some_and(|b| !b.is_ascii());
            println!(
                "{}",
                with_cmd_context_hint(
                    "replace",
                    Some(&remote),
                    non_ascii,
                    files::replace_with_policy(&spec, &policy)
                )?
            )
        }
        [cmd, rest @ ..] if cmd == "replace-set" => {
            let (specs, policy) = parse_replace_set_args(rest)?;
            let targets: Vec<_> = specs.iter().map(|s| s.remote.as_str()).collect();
            let label = targets.join(",");
            let non_ascii = specs.iter().any(|s| {
                !s.remote.is_ascii() || s.sd_backup.as_deref().is_some_and(|b| !b.is_ascii())
            });
            println!(
                "{}",
                with_cmd_context_hint(
                    "replace-set",
                    Some(&label),
                    non_ascii,
                    files::replace_set_with_policy(&specs, &policy)
                )?
            )
        }
        [cmd, rest @ ..] if cmd == "pull" => {
            let (policy, pos) = extract_policy_flags(rest, true, false)?;
            reject_unknown_flags(&pos, "pull")?;
            let [remote, local] = pos.as_slice() else {
                return Err(NxError::usage("usage: nx-connect pull [--limit-rate RATE] /SD LOCAL"));
            };
            let label = format!("{remote} -> {local}");
            println!(
                "{}",
                with_cmd_context("pull", Some(&label), files::transfer_with(false, local.as_ref(), remote, &policy))?
            )
        }
        [cmd] if cmd == "status" => println!("{}", with_cmd_context("status", None, status())?),
        [cmd] if cmd == "watch" => loop {
            match status() {
                Ok(v) => println!("{v}"),
                Err(e) => eprintln!("Error: watch: {e}"),
            }
            std::thread::sleep(Duration::from_secs(1));
        },
        [cmd] if cmd == "mcp" => {
            Server
                .serve(rmcp::transport::stdio())
                .await?
                .waiting()
                .await?;
        }
        _ => return Err(NxError::usage(format!("unknown command or missing arguments\n\n{USAGE}"))),
    }
    Ok(())
}

fn parse_hash_args(args: &[String]) -> HostResult<(String, Duration)> {
    let mut timeout = files::DEFAULT_HASH_TIMEOUT;
    let mut pos = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--timeout" => {
                i += 1;
                let secs: u64 = args
                    .get(i)
                    .ok_or_else(|| NxError::usage("missing seconds for --timeout"))?
                    .parse()
                    .map_err(|_| NxError::usage("invalid seconds for --timeout"))?;
                timeout = validate_timeout_secs(Some(secs))?.unwrap();
            }
            s if s.starts_with("--") => return Err(NxError::usage(format!("unknown option for hash: {s}"))),
            _ => pos.push(args[i].clone()),
        }
        i += 1;
    }
    let [path] = pos.as_slice() else {
        return Err(NxError::usage("usage: nx-connect hash [--timeout SEC] /SD"));
    };
    Ok((path.clone(), timeout))
}

fn reject_unknown_flags(pos: &[String], cmd: &str) -> HostResult<()> {
    if let Some(bad) = pos.iter().find(|s| s.starts_with("--")) {
        return Err(NxError::usage(format!("unknown option for {cmd}: {bad}")));
    }
    Ok(())
}

fn extract_policy_flags(
    args: &[String],
    allow_rate: bool,
    allow_dir_flag: bool,
) -> HostResult<(files::WritePolicy, Vec<String>)> {
    let mut policy = files::WritePolicy::default();
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--limit-rate" if allow_rate => {
                i += 1;
                let v = args.get(i).ok_or_else(|| NxError::usage("missing value for --limit-rate"))?;
                policy.limit_rate = Some(files::parse_rate(v)?);
            }
            "--allow-dir" if allow_dir_flag => {
                i += 1;
                let v = args.get(i).ok_or_else(|| NxError::usage("missing value for --allow-dir"))?;
                policy.allow_dir = Some(v.clone());
            }
            _ => rest.push(args[i].clone()),
        }
        i += 1;
    }
    Ok((policy, rest))
}

fn extract_yes(args: &[String]) -> (bool, Vec<String>) {
    let mut yes = false;
    let mut pos = Vec::new();
    for a in args {
        if a == "--yes" {
            yes = true;
        } else {
            pos.push(a.clone());
        }
    }
    (yes, pos)
}

fn parse_close_args(args: &[String]) -> HostResult<String> {
    let mut yes = false;
    let mut title_id: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--yes" => yes = true,
            "--title" => {
                i += 1;
                if title_id.is_some() {
                    return Err(NxError::usage("duplicate --title"));
                }
                let val = args
                    .get(i)
                    .ok_or_else(|| NxError::usage("missing 16-hex title ID for --title"))?;
                title_id = Some(val.clone());
            }
            other => return Err(NxError::usage(format!("unknown argument for close: {other}"))),
        }
        i += 1;
    }
    if !yes {
        return Err(NxError::refused("close requires --yes"));
    }
    let tid = title_id.ok_or_else(|| NxError::usage("usage: nx-connect close --yes --title ID"))?;
    let parsed = dev::parse_title_id(&tid)?;
    Ok(format!("{parsed:016x}"))
}

fn parse_reboot_args(args: &[String]) -> HostResult<(Option<String>, bool, bool)> {
    let mut yes = false;
    let mut auto_unlock = true;
    let mut force = false;
    let mut pos = Vec::new();
    for a in args {
        match a.as_str() {
            "--yes" => yes = true,
            "--no-unlock" => auto_unlock = false,
            "--force" => force = true,
            s if s.starts_with('-') => return Err(NxError::usage(format!("unknown option for reboot: {s}"))),
            _ => pos.push(a.clone()),
        }
    }
    if !yes {
        return Err(NxError::refused("reboot requires --yes"));
    }
    if pos.len() > 1 {
        return Err(NxError::usage("usage: nx-connect reboot --yes [--no-unlock] [--force] [TARGET]"));
    }
    Ok((pos.into_iter().next(), auto_unlock, force))
}

fn parse_replace_args(args: &[String]) -> HostResult<(files::ReplaceSpec, files::WritePolicy)> {
    let (policy, args) = extract_policy_flags(args, true, true)?;
    let mut yes = false;
    let mut expected_sha256 = None;
    let mut sd_backup = None;
    let mut pos = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--yes" => yes = true,
            "--expect-sha256" => {
                i += 1;
                if expected_sha256.is_some() {
                    return Err(NxError::usage("duplicate --expect-sha256"));
                }
                expected_sha256 = Some(args.get(i).ok_or_else(|| NxError::usage("missing value for --expect-sha256"))?.clone());
            }
            "--sd-backup" => {
                i += 1;
                if sd_backup.is_some() {
                    return Err(NxError::usage("duplicate --sd-backup"));
                }
                sd_backup = Some(args.get(i).ok_or_else(|| NxError::usage("missing value for --sd-backup"))?.clone());
            }
            s if s.starts_with('-') => return Err(NxError::usage(format!("unknown option for replace: {s}"))),
            _ => pos.push(args[i].clone()),
        }
        i += 1;
    }
    if !yes {
        return Err(NxError::refused("replace requires --yes"));
    }
    if pos.len() != 2 {
        return Err(NxError::usage("usage: nx-connect replace --yes [--expect-sha256 HEX] [--sd-backup /SD] [--limit-rate RATE] [--allow-dir /DIR] LOCAL /SD"));
    }
    Ok((
        files::ReplaceSpec {
            local: PathBuf::from(&pos[0]),
            remote: pos[1].clone(),
            expected_sha256,
            sd_backup,
        },
        policy,
    ))
}

fn parse_replace_set_args(args: &[String]) -> HostResult<(Vec<files::ReplaceSpec>, files::WritePolicy)> {
    let (policy, args) = extract_policy_flags(args, true, true)?;
    let mut yes = false;
    let mut specs: Vec<files::ReplaceSpec> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--yes" => yes = true,
            "--file" => {
                let local = args.get(i + 1).ok_or_else(|| NxError::usage("missing LOCAL for --file"))?;
                let remote = args.get(i + 2).ok_or_else(|| NxError::usage("missing /SD for --file"))?;
                specs.push(files::ReplaceSpec {
                    local: PathBuf::from(local),
                    remote: remote.clone(),
                    expected_sha256: None,
                    sd_backup: None,
                });
                i += 2;
            }
            "--expect-sha256" => {
                i += 1;
                let val = args.get(i).ok_or_else(|| NxError::usage("missing value for --expect-sha256"))?.clone();
                let cur = specs.last_mut().ok_or_else(|| NxError::usage("--expect-sha256 must follow --file LOCAL /SD"))?;
                if cur.expected_sha256.is_some() {
                    return Err(NxError::usage("duplicate --expect-sha256 for the same --file entry"));
                }
                cur.expected_sha256 = Some(val);
            }
            "--sd-backup" => {
                i += 1;
                let val = args.get(i).ok_or_else(|| NxError::usage("missing value for --sd-backup"))?.clone();
                let cur = specs.last_mut().ok_or_else(|| NxError::usage("--sd-backup must follow --file LOCAL /SD"))?;
                if cur.sd_backup.is_some() {
                    return Err(NxError::usage("duplicate --sd-backup for the same --file entry"));
                }
                cur.sd_backup = Some(val);
            }
            other => return Err(NxError::usage(format!("unexpected argument for replace-set: {other}"))),
        }
        i += 1;
    }
    if !yes {
        return Err(NxError::refused("replace-set requires --yes"));
    }
    if specs.is_empty() {
        return Err(NxError::usage("replace-set requires at least one --file LOCAL /SD"));
    }
    Ok((specs, policy))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shared_files_stay_inside_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("in")).unwrap();
        std::fs::write(dir.path().join("in/a"), b"").unwrap();
        std::fs::write(dir.path().join("out"), b"").unwrap();
        let root = dir.path().join("in");
        assert!(inside(&root, "a", true).is_ok());
        assert!(inside(&root, "new", false).is_ok());
        assert!(inside(&root, "missing", true).unwrap_err().to_string().starts_with("missing: "));
        for bad in ["../out", dir.path().join("in/a").to_str().unwrap()] {
            assert_eq!(inside(&root, bad, true).unwrap_err().to_string(), "outside NX_FILES");
        }
        assert!(inside(&root, "../new", false).is_err());
        assert!(inside(&dir.path().join("gone"), "a", true).unwrap_err().to_string().contains("NX_FILES folder"));
    }

    #[test]
    fn checks_status_and_request_identity() {
        let req = b"NXSTAT01abcdefgh";
        let mut reply = [0; 24];
        reply[..16].copy_from_slice(req);
        reply[16..21].copy_from_slice(&[3, 20, 1, 2, 87]);
        let s = decode(req, &reply, "usb", None).unwrap();
        assert_eq!(s["firmware"], "20.1.2");
        assert_eq!(s["battery_percent"], 87);
        assert_eq!(s["file_transfer"], false);
        assert_eq!(s["transfer_version"], 0);
        reply[21] = 2;
        reply[23] = 5;
        let s2 = decode(req, &reply, "lan", Some("192.168.1.42:7331".into())).unwrap();
        assert_eq!(s2["transport"], "lan");
        assert_eq!(s2["address"], "192.168.1.42:7331");
        assert_eq!(s2["file_transfer"], true);
        assert_eq!(s2["transfer_version"], 2);
        assert_eq!(s2["development"], true);
        assert_eq!(s2["controller"], true);
        assert_eq!(s2["install"], true);
        assert_eq!(s2["boot_select"], true);
        assert_eq!(s2["lan_support"], true);
        assert_eq!(s2["boot_unlock"], false);
        reply[23] = 7;
        assert_eq!(decode(req, &reply, "usb", None).unwrap()["boot_unlock"], true);
        reply[23] = 8;
        assert_eq!(decode(req, &reply, "usb", None).unwrap()["file_replace"], false);
        reply[23] = 9;
        assert_eq!(decode(req, &reply, "usb", None).unwrap()["file_replace"], true);
        assert_eq!(decode(req, &reply, "usb", None).unwrap()["title_pages"], false);
        reply[23] = 10;
        assert_eq!(decode(req, &reply, "usb", None).unwrap()["title_pages"], true);
        assert_eq!(decode(req, &reply, "usb", None).unwrap()["file_hash"], false);
        assert_eq!(decode(req, &reply, "usb", None).unwrap()["sys_info"], false);
        reply[23] = 11;
        assert_eq!(decode(req, &reply, "usb", None).unwrap()["file_hash"], true);
        assert_eq!(decode(req, &reply, "usb", None).unwrap()["sys_info"], true);
        assert_eq!(decode(req, &reply, "usb", None).unwrap()["replace_set"], true);
        assert_eq!(decode(req, &reply, "usb", None).unwrap()["app_control"], false);
        assert_eq!(decode(req, &reply, "usb", None).unwrap()["extended_status"], false);
        reply[23] = 12;
        assert_eq!(decode(req, &reply, "usb", None).unwrap()["app_control"], true);
        assert_eq!(decode(req, &reply, "usb", None).unwrap()["extended_status"], true);
        reply[21] = 0;
        reply[23] = 0;
        assert!(decode(req, &reply[..23], "usb", None).is_err());
        reply[20] = 101;
        assert!(decode(req, &reply, "usb", None).is_err());
        reply[20] = 255;
        assert!(decode(req, &reply, "usb", None).unwrap()["battery_percent"].is_null());
        reply[8] ^= 1;
        assert!(decode(req, &reply, "usb", None).is_err());
    }

    #[test]
    fn parses_replace_and_replace_set_cli_args() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let (one, pol) = parse_replace_args(&s(&[
            "--yes",
            "--limit-rate",
            "500K",
            "--allow-dir",
            "/switch",
            "--expect-sha256",
            &"a".repeat(64),
            "--sd-backup",
            "/switch/a.bak",
            "local.bin",
            "/switch/a.bin",
        ]))
        .unwrap();
        assert_eq!(one.local, PathBuf::from("local.bin"));
        assert_eq!(one.remote, "/switch/a.bin");
        assert_eq!(one.sd_backup.as_deref(), Some("/switch/a.bak"));
        assert_eq!(pol.limit_rate, Some(500 * 1024));
        assert_eq!(pol.allow_dir.as_deref(), Some("/switch"));
        assert!(parse_replace_args(&s(&["local.bin", "/switch/a.bin"])).is_err());

        let (set, set_pol) = parse_replace_set_args(&s(&[
            "--yes",
            "--limit-rate",
            "2M",
            "--file",
            "lib.so",
            "/switch/peak/libil2cpp.so",
            "--expect-sha256",
            &"b".repeat(64),
            "--sd-backup",
            "/switch/peak/libil2cpp.so.bak",
            "--file",
            "code.apk",
            "/switch/peak/code.apk",
        ]))
        .unwrap();
        assert_eq!(set.len(), 2);
        assert_eq!(set[0].sd_backup.as_deref(), Some("/switch/peak/libil2cpp.so.bak"));
        assert_eq!(set[1].sd_backup, None);
        assert_eq!(set_pol.limit_rate, Some(2 * 1024 * 1024));
        assert!(parse_replace_set_args(&s(&["--yes"])).is_err());

        // Duplicate --expect-sha256 / --sd-backup on the same entry are rejected as usage errors.
        let dup_rep = parse_replace_args(&s(&[
            "--yes",
            "--expect-sha256",
            &"a".repeat(64),
            "--expect-sha256",
            &"b".repeat(64),
            "local.bin",
            "/switch/a.bin",
        ]))
        .unwrap_err();
        assert_eq!(classify_error(&*dup_rep), ExitKind::Usage);
        let dup_set = parse_replace_set_args(&s(&[
            "--yes",
            "--file",
            "a.bin",
            "/switch/a.bin",
            "--sd-backup",
            "/switch/a.bak",
            "--sd-backup",
            "/switch/b.bak",
        ]))
        .unwrap_err();
        assert_eq!(classify_error(&*dup_set), ExitKind::Usage);

        // Reboot requires --yes (Refused = 5) and accepts --no-unlock and --force in any order.
        let no_yes = parse_reboot_args(&s(&["Atmosphere"])).unwrap_err();
        assert_eq!(classify_error(&*no_yes), ExitKind::Refused);
        assert_eq!(
            parse_reboot_args(&s(&["--no-unlock", "--yes", "hekate"])).unwrap(),
            (Some("hekate".into()), false, false)
        );
        assert_eq!(
            parse_reboot_args(&s(&["--yes", "--force"])).unwrap(),
            (None, true, true)
        );
        assert_eq!(
            parse_reboot_args(&s(&["--force", "--no-unlock", "--yes", "0:1"])).unwrap(),
            (Some("0:1".into()), false, true)
        );
        assert_eq!(
            parse_reboot_args(&s(&["--yes"])).unwrap(),
            (None, true, false)
        );

        // close requires --yes (Refused = 5) and a valid 16-hex --title ID (Usage = 2).
        assert_eq!(
            classify_error(&*parse_close_args(&s(&["--title", "0100CD801CE5E000"])).unwrap_err()),
            ExitKind::Refused
        );
        assert_eq!(
            classify_error(&*parse_close_args(&s(&["--yes"])).unwrap_err()),
            ExitKind::Usage
        );
        assert_eq!(
            classify_error(&*parse_close_args(&s(&["--yes", "--title", "not-a-tid"])).unwrap_err()),
            ExitKind::Usage
        );
        assert_eq!(
            classify_error(&*parse_close_args(&s(&["--yes", "--title", "0000000000000000"])).unwrap_err()),
            ExitKind::Usage
        );
        assert_eq!(
            parse_close_args(&s(&["--title", "0100CD801CE5E000", "--yes"])).unwrap(),
            "0100cd801ce5e000"
        );
    }

    #[test]
    fn classifies_exit_codes_and_adds_command_context() {
        let disc: Box<dyn Error + Send + Sync> = Box::new(rusb::Error::NoDevice);
        let wrapped = with_cmd_context("pull", Some("/switch/a.bin -> a.bin"), Err::<(), _>(disc)).unwrap_err();
        assert_eq!(classify_error(&*wrapped), ExitKind::Disconnected);
        assert!(wrapped.to_string().starts_with("pull /switch/a.bin -> a.bin: "));

        let missing = with_cmd_context("ls", Some("/nope"), Err::<(), _>(NxError::not_found("SD path not found"))).unwrap_err();
        assert_eq!(classify_error(&*missing), ExitKind::NotFound);
        assert_eq!(missing.to_string(), "ls /nope: SD path not found");

        // Non-ASCII SD 0x202 includes the Horizon FAT32 hint; local-only non-ASCII or local IO error does not.
        let non_ascii_sd = with_cmd_context(
            "push",
            Some("/tmp/local.bin -> /switch/日本語.bin"),
            Err::<(), _>(NxError::not_found("SD path not found")),
        )
        .unwrap_err();
        assert_eq!(classify_error(&*non_ascii_sd), ExitKind::NotFound);
        assert!(non_ascii_sd.to_string().contains("Horizon FAT32 also returns 0x202"));

        let non_ascii_local_only = with_cmd_context(
            "push",
            Some("/tmp/café/local.bin -> /switch/ascii.bin"),
            Err::<(), _>(NxError::not_found("SD path not found")),
        )
        .unwrap_err();
        assert_eq!(
            non_ascii_local_only.to_string(),
            "push /tmp/café/local.bin -> /switch/ascii.bin: SD path not found"
        );

        let local_io_missing = with_cmd_context(
            "push",
            Some("/tmp/gone -> /switch/日本語.bin"),
            Err::<(), _>(Box::new(std::io::Error::new(std::io::ErrorKind::NotFound, "no such file"))),
        )
        .unwrap_err();
        assert_eq!(classify_error(&*local_io_missing), ExitKind::NotFound);
        assert!(!local_io_missing.to_string().contains("Horizon FAT32"));

        let refused = with_cmd_context("replace", Some("/atmosphere/package3"), Err::<(), _>(NxError::refused("protected SD path"))).unwrap_err();
        assert_eq!(classify_error(&*refused), ExitKind::Refused);

        let local_missing: Box<dyn Error + Send + Sync> = Box::new(std::io::Error::new(std::io::ErrorKind::NotFound, "gone"));
        assert_eq!(classify_error(&*local_missing), ExitKind::NotFound);

        let broken_pipe: Box<dyn Error + Send + Sync> = Box::new(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "eof"));
        assert_eq!(classify_error(&*broken_pipe), ExitKind::Disconnected);

        let usage = parse_wait_args(&["--nope".into()]).unwrap_err();
        assert_eq!(classify_error(&*usage), ExitKind::Usage);
    }

    #[test]
    fn wait_survives_drops_and_home_startup_and_times_out_with_disconnect_code() {
        // Unplugged times out with Disconnected exit code.
        let err = wait_for_ready(
            Duration::from_millis(20),
            Duration::ZERO,
            Duration::from_millis(5),
            || Ok(json!({"connected": false})),
            std::thread::sleep,
        )
        .unwrap_err();
        assert_eq!(classify_error(&*err), ExitKind::Disconnected);

        // Transient drop + home_ready=false resets settle timer, then succeeds once settled.
        let mut step = 0usize;
        let res = wait_for_ready(
            Duration::from_secs(2),
            Duration::from_millis(15),
            Duration::from_millis(5),
            || {
                step += 1;
                match step {
                    1 => Ok(json!({"connected": false})),
                    2 => Ok(json!({"connected": true, "home_ready": false})),
                    3 => Ok(json!({"connected": true, "home_ready": true})),
                    4 => Err(Box::new(rusb::Error::NoDevice)), // mid-settle drop!
                    _ => Ok(json!({"connected": true, "home_ready": true})),
                }
            },
            std::thread::sleep,
        )
        .unwrap();
        assert_eq!(res["connected"], true);
        assert_eq!(res["home_ready"], true);
        assert!(step >= 6);

        // v0.3.3 status omits home_ready entirely: wait still settles cleanly.
        let v033 = wait_for_ready(
            Duration::from_secs(1),
            Duration::from_millis(10),
            Duration::from_millis(5),
            || Ok(json!({"connected": true, "file_replace": true, "sys_info": false})),
            std::thread::sleep,
        )
        .unwrap();
        assert_eq!(v033["connected"], true);
        assert!(v033.get("home_ready").is_none());

        // Proto 11 while SYS_INFO returns BUSY (sys_info=true, home_ready omitted) keeps waiting.
        let mut busy_step = 0usize;
        let proto11 = wait_for_ready(
            Duration::from_secs(1),
            Duration::from_millis(10),
            Duration::from_millis(5),
            || {
                busy_step += 1;
                if busy_step <= 2 {
                    Ok(json!({"connected": true, "sys_info": true}))
                } else {
                    Ok(json!({"connected": true, "sys_info": true, "home_ready": true}))
                }
            },
            std::thread::sleep,
        )
        .unwrap();
        assert_eq!(proto11["home_ready"], true);
        assert!(busy_step >= 3);
    }

    #[test]
    fn cli_and_mcp_share_option_validation() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // hash accepts --timeout before or after /SD and rejects 0 in both CLI and MCP.
        assert_eq!(
            parse_hash_args(&s(&["--timeout", "30", "/switch/a.bin"])).unwrap(),
            ("/switch/a.bin".into(), Duration::from_secs(30))
        );
        assert_eq!(
            parse_hash_args(&s(&["/switch/a.bin", "--timeout", "45"])).unwrap(),
            ("/switch/a.bin".into(), Duration::from_secs(45))
        );
        assert_eq!(
            classify_error(&*parse_hash_args(&s(&["--timeout", "0", "/switch/a.bin"])).unwrap_err()),
            ExitKind::Usage
        );
        assert_eq!(
            classify_error(&*validate_timeout_secs(Some(0)).unwrap_err()),
            ExitKind::Usage
        );
        assert_eq!(
            validate_timeout_secs(Some(15)).unwrap(),
            Some(Duration::from_secs(15))
        );
        assert_eq!(validate_timeout_secs(None).unwrap(), None);
    }

    #[test]
    fn usb_partial_reads_writes_zlp_and_64b_512b_padding() {
        use std::collections::VecDeque;
        use std::sync::{Arc, Mutex};

        struct ScriptedBulk {
            max_write: usize,
            reads: Mutex<VecDeque<Result<Vec<u8>, rusb::Error>>>,
            writes: Arc<Mutex<Vec<Vec<u8>>>>,
            fail_write: Mutex<Option<Result<usize, rusb::Error>>>,
        }
        impl BulkIo for ScriptedBulk {
            fn write_bulk(&self, buf: &[u8], _timeout: Duration) -> Result<usize, rusb::Error> {
                if let Some(res) = self.fail_write.lock().unwrap().take() {
                    return res;
                }
                let n = buf.len().min(self.max_write);
                self.writes.lock().unwrap().push(buf[..n].to_vec());
                Ok(n)
            }
            fn read_bulk(&self, buf: &mut [u8], _timeout: Duration) -> Result<usize, rusb::Error> {
                let item = self
                    .reads
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(Err(rusb::Error::Timeout))?;
                let n = item.len().min(buf.len());
                buf[..n].copy_from_slice(&item[..n]);
                Ok(n)
            }
        }

        // Verify build_control never lands on 64-byte or 512-byte USB packet boundaries.
        let mut pkt = Vec::new();
        files::build_control(&mut pkt, &[1; 8], 0, 5, &[0xaa; 32]);
        assert_eq!(pkt.len(), 65);
        files::build_control(&mut pkt, &[1; 8], 0, 1, &[b'x'; 480]);
        assert_eq!(pkt.len(), 513);

        // 1. Split 65-byte padded NXFILE03 reply (10 + 54 + 1) and split writes (17 B max).
        let req_id = *b"usbframe";
        let mut req = Vec::new();
        files::build_control(&mut req, &req_id, 0, 7, b"/");
        let mut rep65 = Vec::with_capacity(65);
        rep65.extend_from_slice(&req[..16]);
        rep65.extend_from_slice(&0u32.to_le_bytes());
        rep65.extend_from_slice(&40u32.to_le_bytes());
        rep65.extend_from_slice(&[0x5a; 40]);
        rep65.push(0); // 64 -> 65 byte pad
        assert_eq!(rep65.len(), 65);

        let writes = Arc::new(Mutex::new(Vec::new()));
        let usb = Usb::Direct(Box::new(ScriptedBulk {
            max_write: 17,
            reads: Mutex::new(VecDeque::from([
                Ok(rep65[..10].to_vec()),
                Ok(rep65[10..64].to_vec()),
                Ok(rep65[64..65].to_vec()),
            ])),
            writes: Arc::clone(&writes),
            fail_write: Mutex::new(None),
        }));
        let mut out = [0u8; 4096];
        let got = usb.exchange(&req, &mut out, Duration::from_secs(2)).unwrap();
        assert_eq!(got, 65);
        assert_eq!(&out[..got], rep65.as_slice());
        assert_eq!(writes.lock().unwrap().concat(), req);

        // 2. Split 513-byte padded NXFILE03 reply (512 + 1) across USB 2.0 HS packet boundary.
        let mut rep513 = Vec::with_capacity(513);
        rep513.extend_from_slice(&req[..16]);
        rep513.extend_from_slice(&0u32.to_le_bytes());
        rep513.extend_from_slice(&488u32.to_le_bytes());
        rep513.extend_from_slice(&[0x33; 488]);
        rep513.push(0);
        let usb513 = Usb::Direct(Box::new(ScriptedBulk {
            max_write: 64,
            reads: Mutex::new(VecDeque::from([
                Ok(rep513[..512].to_vec()),
                Ok(rep513[512..513].to_vec()),
            ])),
            writes: Arc::new(Mutex::new(Vec::new())),
            fail_write: Mutex::new(None),
        }));
        let got513 = usb513.exchange(&req, &mut out, Duration::from_secs(2)).unwrap();
        assert_eq!(got513, 513);
        assert_eq!(&out[..got513], rep513.as_slice());

        // 3. ZLP Ok(0) on exchange (initial read or mid-reassembly), recv_exact, and write -> Disconnected (3).
        let usb_zlp = Usb::Direct(Box::new(ScriptedBulk {
            max_write: 64,
            reads: Mutex::new(VecDeque::from([Ok(vec![])])),
            writes: Arc::new(Mutex::new(Vec::new())),
            fail_write: Mutex::new(None),
        }));
        assert_eq!(
            classify_error(&*usb_zlp.exchange(&req, &mut out, Duration::from_secs(1)).unwrap_err()),
            ExitKind::Disconnected
        );
        let usb_mid_zlp = Usb::Direct(Box::new(ScriptedBulk {
            max_write: 64,
            reads: Mutex::new(VecDeque::from([Ok(rep65[..10].to_vec()), Ok(vec![])])),
            writes: Arc::new(Mutex::new(Vec::new())),
            fail_write: Mutex::new(None),
        }));
        assert_eq!(
            classify_error(&*usb_mid_zlp.exchange(&req, &mut out, Duration::from_secs(1)).unwrap_err()),
            ExitKind::Disconnected
        );
        let usb_w0 = Usb::Direct(Box::new(ScriptedBulk {
            max_write: 64,
            reads: Mutex::new(VecDeque::new()),
            writes: Arc::new(Mutex::new(Vec::new())),
            fail_write: Mutex::new(Some(Ok(0))),
        }));
        assert_eq!(
            classify_error(&*usb_w0.send(b"abc", Duration::from_secs(1)).unwrap_err()),
            ExitKind::Disconnected
        );
        let mut exact = [0u8; 8];
        assert_eq!(
            classify_error(&*usb_zlp.recv_exact(&mut exact, Duration::from_secs(1)).unwrap_err()),
            ExitKind::Disconnected
        );

        // 4. Malformed NXFILE03 body_len=4072 (24+4072+pad=4097 > 4096) does not loop on a 0-byte slice.
        let mut bad4096 = vec![0u8; 4096];
        bad4096[..16].copy_from_slice(&req[..16]);
        bad4096[20..24].copy_from_slice(&4072u32.to_le_bytes());
        let usb_bad = Usb::Direct(Box::new(ScriptedBulk {
            max_write: 64,
            reads: Mutex::new(VecDeque::from([Ok(bad4096)])),
            writes: Arc::new(Mutex::new(Vec::new())),
            fail_write: Mutex::new(None),
        }));
        let got_bad = usb_bad.exchange(&req, &mut out, Duration::from_secs(1)).unwrap();
        assert_eq!(got_bad, 4096);
    }

    #[test]
    fn usb_status_drains_stale_pipe_and_handles_zlp_disconnect_timeout() {
        use std::collections::VecDeque;
        use std::sync::{Arc, Mutex};

        // Dynamic USB responder that echoes NXSTAT01 IDs after scripted stale junk/errors.
        struct StatusBulk {
            script: Mutex<VecDeque<Result<Vec<u8>, rusb::Error>>>,
            last_req: Mutex<Vec<u8>>,
            write_ops: Arc<Mutex<Vec<Vec<u8>>>>,
            split_status: bool,
        }
        impl BulkIo for StatusBulk {
            fn write_bulk(&self, buf: &[u8], _timeout: Duration) -> Result<usize, rusb::Error> {
                self.write_ops.lock().unwrap().push(buf.to_vec());
                *self.last_req.lock().unwrap() = buf.to_vec();
                Ok(buf.len())
            }
            fn read_bulk(&self, buf: &mut [u8], _timeout: Duration) -> Result<usize, rusb::Error> {
                if let Some(item) = self.script.lock().unwrap().pop_front() {
                    let data = item?;
                    let n = data.len().min(buf.len());
                    buf[..n].copy_from_slice(&data[..n]);
                    return Ok(n);
                }
                let req = self.last_req.lock().unwrap().clone();
                if req.len() == 16 && req.starts_with(b"NXSTAT01") {
                    let mut rep = [0u8; 24];
                    rep[..16].copy_from_slice(&req);
                    rep[16..24].copy_from_slice(&[3, 23, 6, 0, 91, 2, 1, 11]);
                    if self.split_status {
                        self.script.lock().unwrap().push_front(Ok(rep[12..24].to_vec()));
                        buf[..12].copy_from_slice(&rep[..12]);
                        return Ok(12);
                    }
                    buf[..24].copy_from_slice(&rep);
                    return Ok(24);
                }
                Err(rusb::Error::Timeout)
            }
        }

        // 1. Stale leftover download chunk + ZLP during drain -> drains, sends ABORT, reassembles split NXSTAT01!
        let ops = Arc::new(Mutex::new(Vec::new()));
        let usb = Usb::Direct(Box::new(StatusBulk {
            script: Mutex::new(VecDeque::from([
                Ok(vec![0xee; 64]), // probe 1 gets stale junk -> invalid response
                Ok(vec![0xee; 64]), // drain read 1
                Ok(vec![]),         // drain read 2 gets ZLP -> must break immediately (not spin 10s!)
                Err(rusb::Error::Timeout), // ABORT reply timeout (ignored)
            ])),
            last_req: Mutex::new(Vec::new()),
            write_ops: Arc::clone(&ops),
            split_status: true,
        }));
        let t0 = Instant::now();
        let st = usb.status().unwrap();
        assert!(t0.elapsed() < Duration::from_secs(2), "ZLP drain must not spin");
        assert_eq!(st["connected"], true);
        assert_eq!(st["battery_percent"], 91);
        assert_eq!(st["file_hash"], true);
        assert!(
            ops.lock()
                .unwrap()
                .iter()
                .any(|w| w.len() >= 32 && w.starts_with(b"NXFILE03") && w[28] == files::ABORT),
            "expected ABORT during stale pipe recovery"
        );

        // 2. NoDevice fails immediately with Disconnected (3) and zero ABORTs.
        let ops2 = Arc::new(Mutex::new(Vec::new()));
        let usb_gone = Usb::Direct(Box::new(StatusBulk {
            script: Mutex::new(VecDeque::from([Err(rusb::Error::NoDevice)])),
            last_req: Mutex::new(Vec::new()),
            write_ops: Arc::clone(&ops2),
            split_status: false,
        }));
        let err = usb_gone.status().unwrap_err();
        assert_eq!(classify_error(&*err), ExitKind::Disconnected);
        assert_eq!(ops2.lock().unwrap().len(), 1, "must not retry or send ABORT on NoDevice");

        // 3. Persistent Timeout fails cleanly with Disconnected (3) and helpful wake message.
        let usb_to = Usb::Direct(Box::new(StatusBulk {
            script: Mutex::new(VecDeque::from([
                Err(rusb::Error::Timeout),
                Err(rusb::Error::Timeout),
                Err(rusb::Error::Timeout),
                Err(rusb::Error::Timeout),
                Err(rusb::Error::Timeout),
                Err(rusb::Error::Timeout),
                Err(rusb::Error::Timeout),
            ])),
            last_req: Mutex::new(Vec::new()),
            write_ops: Arc::new(Mutex::new(Vec::new())),
            split_status: false,
        }));
        let err_to = usb_to.status().unwrap_err();
        assert_eq!(classify_error(&*err_to), ExitKind::Disconnected);
        assert!(err_to.to_string().contains("not answering"));
    }
}
