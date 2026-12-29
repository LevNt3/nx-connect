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
        "file_hash":reply[23]>=11, "sys_info":reply[23]>=11, "replace_set":reply[23]>=11
    });
    if let Some(addr) = address {
        obj["address"] = json!(addr);
    }
    Ok(obj)
}

struct UsbRaw {
    handle: rusb::DeviceHandle<rusb::GlobalContext>,
    input: u8,
    output: u8,
}

enum Usb {
    Direct(UsbRaw),
    Lan(lan::LanLink),
}

fn status() -> HostResult<Value> {
    match connect()? {
        Some(usb) => {
            let mut st = usb.status()?;
            if st["sys_info"] == true {
                if let Some(extra) = files::query_sys_info(&usb)? {
                    if let (Some(dst), Some(src)) = (st.as_object_mut(), extra.as_object()) {
                        for (k, v) in src {
                            dst.insert(k.clone(), v.clone());
                        }
                    }
                }
            }
            Ok(st)
        }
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
            rusb::Error::Access => "no permission to use the Switch over USB. See Troubleshooting in the README".into(),
            rusb::Error::NotSupported => "the Switch has no WinUSB driver yet. See Troubleshooting in the README".into(),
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
            return Err("another program is using the Switch. Wait for it to finish or close it".into());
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
            return Ok(Some(Usb::Direct(raw)));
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
                    let n = u.handle.write_bulk(u.output, rem, timeout)?;
                    if n == 0 {
                        return Err("short USB write".into());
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
                    let n = u.handle.read_bulk(u.input, rem, timeout)?;
                    if n == 0 {
                        return Err("short USB read".into());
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
                Ok(u.handle.read_bulk(u.input, reply, timeout)?)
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
                Err(e) if !matches!(e.downcast_ref(), Some(rusb::Error::NoDevice | rusb::Error::Io)) => {
                    let mut junk = vec![0; files::STREAM_CHUNK];
                    let start = Instant::now();
                    while u.handle.read_bulk(u.input, &mut junk, Duration::from_millis(100)).is_ok() {
                        if start.elapsed() > Duration::from_secs(10) {
                            return Err("the Switch is still sending an interrupted download. Try again, or replug the cable".into());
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
                "the Switch is not answering. It may be asleep or busy. Wake it and try again".into()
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
        files::transfer(upload, &shared_path(&args.local, upload)?, &args.remote)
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
    /// Wait up to 25s for USB reconnect and the lock screen to appear (default false).
    wait: Option<bool>,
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
        tokio::task::spawn_blocking(move || dev::reboot(args.target.as_deref(), auto_unlock))
            .await
            .map_err(|e| e.to_string())?
            .map(|v| v.to_string())
            .map_err(|e| e.to_string())
    }

    #[tool(
        description = "Detect the Switch initial lock screen locally, send four A presses only if confirmed, and verify HOME. Set wait=true to wait up to 25s for wake/boot."
    )]
    async fn device_unlock(
        &self,
        Parameters(args): Parameters<UnlockArgs>,
    ) -> Result<String, String> {
        if !args.confirm {
            return Err("unlock requires confirm=true".into());
        }
        let wait = args.wait.unwrap_or(false);
        tokio::task::spawn_blocking(move || dev::unlock(wait))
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
        let timeout = Duration::from_secs(args.timeout_secs.unwrap_or(120).max(1));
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
            files::replace_with(&files::ReplaceSpec {
                local: shared_path(&args.local, true)?,
                remote: args.remote,
                expected_sha256: args.expected_sha256,
                sd_backup: args.sd_backup,
            })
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
            files::replace_set(&specs)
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
  status                                   show whether the Switch is connected
  watch                                    print the status every second
  screenshot NEW.jpg                       save what is on the screen
  input STEP...                            press buttons, e.g. a, home, lstick:32767,0@500
  detach                                   disconnect the virtual controller
  unlock --yes [--wait]                    unlock the lock screen

Files on the SD card (/SD is a path such as /switch/test.bin)
  ls [/SD]                                 list a folder
  hash [--timeout SEC] /SD                 compute SHA-256 of an existing SD file on the Switch
  push LOCAL /SD                           copy a file to the Switch (verifies transfer stream)
  pull /SD LOCAL                           copy a file from the Switch
  replace --yes [--expect-sha256 HEX] [--sd-backup /SD] LOCAL /SD
                                           overwrite a file, keeping a backup
  replace-set --yes --file LOCAL /SD [--expect-sha256 HEX] [--sd-backup /SD] ...
                                           stage and swap 1..=8 files as one set
  mkdir /SD                                create a folder
  mv /FROM /TO                             move or rename
  rm --yes /SD                             delete a file or empty folder

Games
  titles                                   list installed titles
  install [--sd|--nand] FILE               install an NSP, NSZ, XCI or XCZ file

Restarting and updating
  boot-entries                             list what the Switch can start
  reboot --yes [--no-unlock] [TARGET]      restart, optionally into another entry
  build-id                                 show the running NX Connect build
  update EXEFS.NSP                         update NX Connect on the Switch

Wi-Fi (experimental)
  lan-status                               show the Wi-Fi settings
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
            eprintln!("Error: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run() -> HostResult<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [cmd] if matches!(cmd.as_str(), "--help" | "-h" | "help") => print!("{USAGE}"),
        [cmd] if matches!(cmd.as_str(), "--version" | "-V") => {
            println!("nx-connect {}", env!("CARGO_PKG_VERSION"))
        }
        [cmd] if cmd == "build-id" => println!("{}", dev::build()?),
        [cmd, path] if cmd == "screenshot" => {
            let data = dev::screenshot()?;
            std::io::Write::write_all(&mut std::fs::File::create_new(path)?, &data)?;
        }
        [cmd, yes] if cmd == "unlock" && yes == "--yes" => println!("{}", dev::unlock(false)?),
        [cmd, yes, flag] if cmd == "unlock" && yes == "--yes" && flag == "--wait" => {
            println!("{}", dev::unlock(true)?)
        }
        [cmd, rest @ ..] if cmd == "input" && !rest.is_empty() => {
            let steps: Vec<_> = rest
                .iter()
                .map(|s| dev::parse_step_spec(s))
                .collect::<HostResult<_>>()?;
            println!("{}", dev::input(&steps)?);
        }
        [cmd] if cmd == "detach" => println!("{}", dev::detach()?),
        [cmd, path] if cmd == "install" => {
            println!("{}", install::install_title(path.as_ref(), install::Storage::Sd)?)
        }
        [cmd, flag, path] if cmd == "install" && matches!(flag.as_str(), "--sd" | "--nand") => {
            let storage = if flag == "--nand" {
                install::Storage::Nand
            } else {
                install::Storage::Sd
            };
            println!("{}", install::install_title(path.as_ref(), storage)?)
        }
        [cmd] if cmd == "titles" => println!("{}", install::list_titles()?),
        [cmd] if cmd == "lan-status" => println!("{}", lan::lan_status()?),
        [cmd, cidr] if cmd == "lan-setup" => println!("{}", lan::lan_setup(cidr, 7331, None)?),
        [cmd, cidr, port] if cmd == "lan-setup" => {
            println!("{}", lan::lan_setup(cidr, port.parse()?, None)?)
        }
        [cmd, cidr, port, ip] if cmd == "lan-setup" => {
            println!("{}", lan::lan_setup(cidr, port.parse()?, Some(ip))?)
        }
        [cmd, host] if cmd == "lan-host" => println!("{}", lan::lan_set_host(host)?),
        [cmd] if cmd == "boot-entries" => println!("{}", dev::boot_entries()?),
        [cmd, yes] if cmd == "reboot" && yes == "--yes" => println!("{}", dev::reboot(None, true)?),
        [cmd, yes, flag] if cmd == "reboot" && yes == "--yes" && flag == "--no-unlock" => {
            println!("{}", dev::reboot(None, false)?)
        }
        [cmd, yes, target] if cmd == "reboot" && yes == "--yes" => {
            println!("{}", dev::reboot(Some(target), true)?)
        }
        [cmd, yes, flag, target] if cmd == "reboot" && yes == "--yes" && flag == "--no-unlock" => {
            println!("{}", dev::reboot(Some(target), false)?)
        }
        [cmd, yes, target, flag] if cmd == "reboot" && yes == "--yes" && flag == "--no-unlock" => {
            println!("{}", dev::reboot(Some(target), false)?)
        }
        [cmd, path] if cmd == "update" => println!("{}", dev::update(path.as_ref())?),

        [cmd] if cmd == "ls" => println!("{}", files::manage(Action::List, "/", None)?),
        [cmd, path] if cmd == "ls" => println!("{}", files::manage(Action::List, path, None)?),
        [cmd, path] if cmd == "hash" => {
            println!("{}", files::hash(path, files::DEFAULT_HASH_TIMEOUT)?)
        }
        [cmd, flag, secs, path] if cmd == "hash" && flag == "--timeout" => {
            let secs: u64 = secs.parse()?;
            if secs == 0 {
                return Err("timeout must be >= 1 second".into());
            }
            println!("{}", files::hash(path, Duration::from_secs(secs))?)
        }
        [cmd, path] if cmd == "mkdir" => println!("{}", files::manage(Action::Mkdir, path, None)?),
        [cmd, path, dest] if cmd == "mv" => {
            println!("{}", files::manage(Action::Move, path, Some(dest))?)
        }
        [cmd, flag, path] if cmd == "rm" && flag == "--yes" => {
            println!("{}", files::manage(Action::Remove, path, None)?)
        }
        [cmd, local, remote] if cmd == "push" => {
            println!("{}", files::transfer(true, local.as_ref(), remote)?)
        }
        [cmd, rest @ ..] if cmd == "replace" => {
            let spec = parse_replace_args(rest)?;
            println!("{}", files::replace_with(&spec)?)
        }
        [cmd, rest @ ..] if cmd == "replace-set" => {
            let specs = parse_replace_set_args(rest)?;
            println!("{}", files::replace_set(&specs)?)
        }
        [cmd, remote, local] if cmd == "pull" => {
            println!("{}", files::transfer(false, local.as_ref(), remote)?)
        }
        [cmd] if cmd == "status" => println!("{}", status()?),
        [cmd] if cmd == "watch" => loop {
            match status() {
                Ok(v) => println!("{v}"),
                Err(e) => eprintln!("{e}"),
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
        _ => return Err(format!("unknown command or missing arguments

{USAGE}").into()),
    }
    Ok(())
}

fn parse_replace_args(args: &[String]) -> HostResult<files::ReplaceSpec> {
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
                expected_sha256 = Some(args.get(i).ok_or("missing value for --expect-sha256")?.clone());
            }
            "--sd-backup" => {
                i += 1;
                sd_backup = Some(args.get(i).ok_or("missing value for --sd-backup")?.clone());
            }
            s if s.starts_with('-') => return Err(format!("unknown option for replace: {s}").into()),
            _ => pos.push(args[i].clone()),
        }
        i += 1;
    }
    if !yes {
        return Err("replace requires --yes".into());
    }
    if pos.len() != 2 {
        return Err("usage: nx-connect replace --yes [--expect-sha256 HEX] [--sd-backup /SD] LOCAL /SD".into());
    }
    Ok(files::ReplaceSpec {
        local: PathBuf::from(&pos[0]),
        remote: pos[1].clone(),
        expected_sha256,
        sd_backup,
    })
}

fn parse_replace_set_args(args: &[String]) -> HostResult<Vec<files::ReplaceSpec>> {
    let mut yes = false;
    let mut specs: Vec<files::ReplaceSpec> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--yes" => yes = true,
            "--file" => {
                let local = args.get(i + 1).ok_or("missing LOCAL for --file")?;
                let remote = args.get(i + 2).ok_or("missing /SD for --file")?;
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
                let val = args.get(i).ok_or("missing value for --expect-sha256")?.clone();
                let cur = specs.last_mut().ok_or("--expect-sha256 must follow --file LOCAL /SD")?;
                cur.expected_sha256 = Some(val);
            }
            "--sd-backup" => {
                i += 1;
                let val = args.get(i).ok_or("missing value for --sd-backup")?.clone();
                let cur = specs.last_mut().ok_or("--sd-backup must follow --file LOCAL /SD")?;
                cur.sd_backup = Some(val);
            }
            other => return Err(format!("unexpected argument for replace-set: {other}").into()),
        }
        i += 1;
    }
    if !yes {
        return Err("replace-set requires --yes".into());
    }
    if specs.is_empty() {
        return Err("replace-set requires at least one --file LOCAL /SD".into());
    }
    Ok(specs)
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
        let one = parse_replace_args(&s(&[
            "--yes",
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
        assert!(parse_replace_args(&s(&["local.bin", "/switch/a.bin"])).is_err());

        let set = parse_replace_set_args(&s(&[
            "--yes",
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
        assert!(parse_replace_set_args(&s(&["--yes"])).is_err());
    }
}
