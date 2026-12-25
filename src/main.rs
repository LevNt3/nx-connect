mod dev;
mod files;
mod install;
use files::Action;
use rmcp::{
    ServerHandler, ServiceExt, handler::server::wrapper::Parameters, schemars, tool, tool_handler,
    tool_router,
};
use rusb::{Direction, TransferType};
use serde_json::{Value, json};
use std::{
    error::Error,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

type HostResult<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
const TIMEOUT: Duration = Duration::from_secs(2);

fn decode(request: &[u8; 16], reply: &[u8]) -> HostResult<Value> {
    if reply.len() != 24 || !reply.starts_with(request) {
        return Err("invalid or stale NX Connect response".into());
    }
    let battery = match reply[20] {
        0..=100 => Some(reply[20]),
        255 => None,
        _ => return Err("invalid battery reading".into()),
    };
    Ok(json!({
        "connected":true, "transport":"usb", "os":"Atmosphère",
        "model":match reply[16] {3=>"Switch V2 (Mariko / Iowa)", _=>"unknown"},
        "product_model_id":reply[16],
        "firmware":format!("{}.{}.{}",reply[17],reply[18],reply[19]),
        "battery_percent":battery, "file_transfer":reply[21]>=1,
        "transfer_version":reply[21], "file_management":reply[22]==1,
        "development":reply[23]>=1, "controller":reply[23]>=2, "install":reply[23]>=3,
        "boot_select":reply[23]>=4
    }))
}

struct Usb {
    handle: rusb::DeviceHandle<rusb::GlobalContext>,
    input: u8,
    output: u8,
}

fn status() -> HostResult<Value> {
    match connect()? {
        Some(usb) => usb.status(),
        None => Ok(json!({"connected":false,"transport":"usb"})),
    }
}

fn connect() -> HostResult<Option<Usb>> {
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
    let handle = device.open()?;
    handle.claim_interface(interface)?;
    Ok(Some(Usb {
        handle,
        input,
        output,
    }))
}

impl Usb {
    fn send(&self, mut bytes: &[u8], timeout: Duration) -> HostResult<()> {
        while !bytes.is_empty() {
            let n = self.handle.write_bulk(self.output, bytes, timeout)?;
            if n == 0 {
                return Err("short USB write".into());
            }
            bytes = &bytes[n..];
        }
        Ok(())
    }
    fn recv_exact(&self, mut bytes: &mut [u8], timeout: Duration) -> HostResult<()> {
        while !bytes.is_empty() {
            let n = self.handle.read_bulk(self.input, bytes, timeout)?;
            if n == 0 {
                return Err("short USB read".into());
            }
            bytes = &mut bytes[n..];
        }
        Ok(())
    }
    fn status(&self) -> HostResult<Value> {
        let mut request = *b"NXSTAT01........";
        let id = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as u64;
        request[8..].copy_from_slice(&id.to_le_bytes());
        self.send(&request, TIMEOUT)?;
        let mut reply = [0; 1024];
        let len = self.handle.read_bulk(self.input, &mut reply, TIMEOUT)?;
        decode(&request, &reply[..len])
    }
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct CopyArgs {
    /// File relative to NX_FILES (defaults to ./nx-files).
    local: String,
    /// Absolute SD path, for example /switch/test.bin.
    remote: String,
}

async fn copy_tool(args: CopyArgs, upload: bool) -> Result<String, String> {
    tokio::task::spawn_blocking(move || -> HostResult<Value> {
        let root = std::env::var_os("NX_FILES").unwrap_or_else(|| "nx-files".into());
        let root = std::fs::canonicalize(root)?;
        let path = root.join(&args.local);
        let checked = if upload {
            path.canonicalize()?
        } else {
            path.parent().ok_or("missing parent")?.canonicalize()?
        };
        if !checked.starts_with(root) || std::path::Path::new(&args.local).is_absolute() {
            return Err("outside NX_FILES".into());
        }
        files::transfer(upload, &path, &args.remote)
    })
    .await
    .map_err(|e| e.to_string())?
    .map(|v| v.to_string())
    .map_err(|e| e.to_string())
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
    /// Automatically detect the initial lock screen and unlock to HOME after an Atmosphere reboot (default true).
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
            dev::update(std::path::Path::new(&path))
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
        description = "Request a one-time Mariko RTC boot to Atmosphere emuMMC (default) or a specified Hekate entry, 'hekate' menu, or 'ums'. Automatically detects the lock screen and unlocks to HOME on Atmosphere unless unlock=false."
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
            let root = std::env::var_os("NX_FILES").unwrap_or_else(|| "nx-files".into());
            let root = std::fs::canonicalize(root)?;
            let path = root.join(&args.local);
            let checked = path.canonicalize()?;
            if !checked.starts_with(root) || std::path::Path::new(&args.local).is_absolute() {
                return Err("outside NX_FILES".into());
            }
            let storage = match args.storage.as_deref() {
                Some(s) => install::Storage::parse(s)?,
                None => install::Storage::Sd,
            };
            install::install_title(&checked, storage)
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

    #[tool(description = "List an SD directory by absolute path. Use / for root.")]
    async fn file_list(&self, Parameters(args): Parameters<SdPath>) -> Result<String, String> {
        manage_tool(Action::List, args.path, None).await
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

#[tokio::main(flavor = "current_thread")]
async fn main() -> HostResult<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.as_slice() {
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
        _ => {
            return Err(
                "usage: nx-connect status | watch | mcp | push LOCAL /SD | pull /SD LOCAL | ls [/SD] | mkdir /SD | mv /FROM /TO | rm --yes /SD | build-id | update EXEFS.NSP | boot-entries | reboot --yes [--no-unlock] [TARGET] | screenshot NEW.jpg | unlock --yes [--wait] | input STEP... | detach | install [--sd|--nand] FILE | titles".into(),
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn checks_status_and_request_identity() {
        let req = b"NXSTAT01abcdefgh";
        let mut reply = [0; 24];
        reply[..16].copy_from_slice(req);
        reply[16..21].copy_from_slice(&[3, 20, 1, 2, 87]);
        let s = decode(req, &reply).unwrap();
        assert_eq!(s["firmware"], "20.1.2");
        assert_eq!(s["battery_percent"], 87);
        assert_eq!(s["file_transfer"], false);
        assert_eq!(s["transfer_version"], 0);
        reply[21] = 2;
        reply[23] = 4;
        let s2 = decode(req, &reply).unwrap();
        assert_eq!(s2["file_transfer"], true);
        assert_eq!(s2["transfer_version"], 2);
        assert_eq!(s2["development"], true);
        assert_eq!(s2["controller"], true);
        assert_eq!(s2["install"], true);
        assert_eq!(s2["boot_select"], true);
        reply[21] = 0;
        reply[23] = 0;
        assert!(decode(req, &reply[..23]).is_err());
        reply[20] = 101;
        assert!(decode(req, &reply).is_err());
        reply[20] = 255;
        assert!(decode(req, &reply).unwrap()["battery_percent"].is_null());
        reply[8] ^= 1;
        assert!(decode(req, &reply).is_err());
    }
}
