//! Kee"networks": profile.map_or(&[][..], |p| &p.networks) the board/PCI match, port ownership checks and hardware diagnostics
//! together. A device with the same WWAN node names is not sufficient.
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const DEVICES: &str = "/sys/bus/pci/devices";
pub const PCM: &str = "/proc/device-tree/sound/baseband";
pub const ROM: &str = "/dev/wwan0xmmboot0";
pub const RPC: &str = "/dev/wwan0xmmrpc0";
const FIRMWARE: &str = "/usr/lib/firmware/apple";
const INTEL: u16 = 0x8086;

/// How the modem takes its first firmware image. The others follow through
/// the boot port in both cases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boot {
    /// Through the boot port, which is there from the start.
    Port,
    /// The driver takes it from devlink and opens the boot port afterwards.
    /// The memory has to be trained before the others follow.
    Devlink,
}

/// What a modem wants beyond the requests that all of them get.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Extra {
    /// The time, before it checks the ticket.
    Clock,
    /// The access point for its first connection to an LTE network.
    AttachApn,
    /// Every field of the request for a data session, also the usual ones.
    SessionDefaults,
}

/// What the service has to know about the modem of one board. The files are
/// in devices/, and docs/integration.md explains their fields.
#[derive(Debug, Clone)]
pub struct Profile {
    pub compatible: String,
    pub boot: Boot,
    /// The name of Apple's firmware for this modem, and of its folder.
    firmware: String,
    /// What the modem's boot loader may ask for.
    pub files: Vec<String>,
    /// Those of them that a phone may not have. They go out empty.
    pub optional: Vec<String>,
    pub networks: Vec<String>,
    /// The kernel knows the modem's sound link. Without it no call has sound.
    pub voice: bool,
    /// The board's signed settings, if they are known.
    pub pri: Option<String>,
    pub extras: Vec<Extra>,
    address: String,
    slot: Option<String>,
    vendor: u16,
    device: u16,
}

fn number(text: &str) -> Option<u16> {
    u16::from_str_radix(text.trim().strip_prefix("0x")?, 16).ok()
}

/// A PCI function as sysfs writes it, such as 0000:01:00.0.
fn is_address(text: &str) -> bool {
    text.len() == 12
        && text.bytes().zip(*b"0000:00:00.0").all(|(c, like)| {
            if like == b'0' {
                c.is_ascii_digit() || (b'a'..=b'f').contains(&c)
            } else {
                c == like
            }
        })
}

/// A PCI hotplug slot address as sysfs writes it, such as 0000:00:03.
fn is_slot(text: &str) -> bool {
    text.len() == 10
        && text.bytes().zip(*b"0000:00:00").all(|(c, like)| {
            if like == b'0' {
                c.is_ascii_digit() || (b'a'..=b'f').contains(&c)
            } else {
                c == like
            }
        })
}

fn is_file(name: &str) -> bool {
    name.split_once('.').is_some_and(|(stem, kind)| {
        !stem.is_empty()
            && stem.len() <= 32
            && stem.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && matches!(kind, "elf" | "nvm" | "der" | "bin")
    })
}

impl Profile {
    /// `name` is the board in the device tree that the file has to be for.
    pub fn load(path: &Path, name: &str, voice: bool) -> Option<Self> {
        let v: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
        let text = |key: &str| v[key].as_str().map(str::to_owned);
        let list = |key: &str| -> Option<Vec<String>> {
            let list = v[key].as_array()?;
            list.iter().map(|n| Some(n.as_str()?.to_owned())).collect()
        };
        let profile = Self {
            compatible: text("compatible")?,
            boot: match v["boot"].as_str()? {
                "port" => Boot::Port,
                "devlink" => Boot::Devlink,
                _ => return None,
            },
            firmware: text("firmware")?,
            files: list("files")?,
            optional: match v["optional"] {
                Value::Null => vec![],
                _ => list("optional")?,
            },
            networks: list("networks")?,
            voice,
            pri: match v["pri"] {
                Value::Null => None,
                _ => Some(text("pri")?),
            },
            extras: match v["extras"] {
                Value::Null => vec![],
                _ => list("extras")?
                    .iter()
                    .map(|name| match name.as_str() {
                        "clock" => Some(Extra::Clock),
                        "attach-apn" => Some(Extra::AttachApn),
                        "session-defaults" => Some(Extra::SessionDefaults),
                        _ => None,
                    })
                    .collect::<Option<_>>()?,
            },
            address: text("address")?,
            slot: match v["slot"] {
                Value::Null => None,
                _ => Some(text("slot")?),
            },
            vendor: number(v["vendor"].as_str()?)?,
            device: number(v["device"].as_str()?)?,
        };
        let p = &profile;
        (p.compatible == name
            && v["provider"] == format!("xmm{:04x}", p.device)
            && p.vendor == INTEL
            && is_address(&p.address)
            && p.slot.as_deref().is_none_or(is_slot)
            && p.firmware
                .strip_prefix("ice")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            && !p.files.is_empty()
            && p.files.iter().all(|f| is_file(f))
            && p.optional
                .iter()
                .all(|f| p.files.contains(f) && !f.ends_with(".elf"))
            && (1..=3).contains(&p.networks.len())
            && p.networks[..] == ["2g", "3g", "4g"][..p.networks.len()]
            && p.pri.as_ref().is_none_or(|name| {
                name.strip_prefix("overrides_D").is_some_and(|ids| {
                    ids.split("_D")
                        .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                })
            }))
        .then_some(profile)
    }

    /// Where an Orchard installation puts the phone's own modem files.
    pub fn folder(&self) -> PathBuf {
        Path::new(FIRMWARE).join(&self.firmware)
    }
    /// Where it puts Apple's settings for the board's modem.
    pub fn settings_folder(&self) -> PathBuf {
        Path::new(FIRMWARE).join(format!("{}-default", self.firmware))
    }

    /// What devlink calls the modem.
    pub fn handle(&self) -> String {
        format!("pci/{}", self.address)
    }

    /// The first bytes of the modem's PCI configuration space.
    fn identity(&self) -> [u8; 4] {
        let ([a, b], [c, d]) = (self.vendor.to_le_bytes(), self.device.to_le_bytes());
        [a, b, c, d]
    }

    pub fn capabilities(&self, available: bool) -> Value {
        json!({"networks": self.networks, "volte": available && self.networks.iter().any(|n| n == "4g"),
               "wifi_calling": available, "sim_pin":true, "sim_contacts":true,
               "national_dialing":true})
    }
}

pub struct Board {
    root: PathBuf,
    pub package: PathBuf,
    /// The device tree and the installed profiles stay as they are.
    profile: OnceLock<Option<Profile>>,
}

impl Board {
    pub fn system(package: PathBuf) -> Self {
        Self::under("/".into(), package)
    }

    /// The tests build a phone in a folder of their own.
    pub fn under(root: PathBuf, package: PathBuf) -> Self {
        Self {
            root,
            package,
            profile: OnceLock::new(),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name.trim_start_matches('/'))
    }

    /// The profile for this phone, whether or not its modem is there.
    pub fn profile(&self) -> Option<&Profile> {
        self.profile.get_or_init(|| self.look_up()).as_ref()
    }

    fn look_up(&self) -> Option<Profile> {
        let compatible = fs::read(self.path("/proc/device-tree/compatible")).ok()?;
        for raw in compatible.split(|&b| b == 0) {
            let name = std::str::from_utf8(raw).ok()?;
            let Some(board) = name.strip_prefix("apple,") else {
                continue;
            };
            if board.is_empty()
                || !board
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            {
                continue;
            }
            let file = self.package.join("devices").join(board).join("modem.json");
            if file.is_file() {
                return Profile::load(&file, name, self.path(PCM).is_dir());
            }
        }
        None
    }

    /// The modem's folder in sysfs. Any device may be in that place.
    fn sysfs(&self) -> Option<PathBuf> {
        Some(self.path(DEVICES).join(&self.profile()?.address))
    }

    /// The profile, once the modem it describes is in its place.
    pub fn detect(&self) -> Option<&Profile> {
        let (profile, sysfs) = (self.profile()?, self.sysfs()?);
        let id = |name| number(&fs::read_to_string(sysfs.join(name)).ok()?);
        (id("vendor") == Some(profile.vendor) && id("device") == Some(profile.device))
            .then_some(profile)
    }

    /// The modem's folder in sysfs, if the modem is there.
    pub fn modem(&self) -> Result<PathBuf> {
        self.detect().context("no supported modem")?;
        self.sysfs().context("no supported modem")
    }

    /// The modem's wake permission for suspend, where the kernel has one.
    pub fn wake_file(&self) -> Option<PathBuf> {
        Some(self.sysfs()?.join("power/wakeup"))
    }

    /// The PCI hotplug slot power file for a modem powered on demand.
    pub fn slot_power(&self) -> Option<PathBuf> {
        let slot = self.profile()?.slot.as_deref()?;
        for entry in fs::read_dir(self.path("/sys/bus/pci/slots"))
            .ok()?
            .flatten()
        {
            let dir = entry.path();
            if fs::read_to_string(dir.join("address"))
                .ok()
                .is_some_and(|a| a.trim() == slot)
            {
                let power = dir.join("power");
                if power.is_file() {
                    return Some(power);
                }
            }
        }
        None
    }

    /// Switch the modem's PCI hotplug slot on or off. Returns Ok(true) if it
    /// changed the state, Ok(false) if already there or no slot is configured.
    pub fn power_slot(&self, on: bool) -> Result<bool> {
        let Some(power) = self.slot_power() else {
            return Ok(false);
        };
        let want = if on { "1" } else { "0" };
        if fs::read_to_string(&power)?.trim() == want {
            return Ok(false);
        }
        fs::write(&power, want)?;
        Ok(true)
    }

    pub fn driven(&self) -> bool {
        self.sysfs().is_some_and(|dir| dir.join("driver").exists())
    }

    pub fn bound(&self) -> bool {
        self.sysfs()
            .and_then(|dir| dir.join("driver/module").canonicalize().ok())
            == Some(self.path("/sys/module/iosm"))
    }

    /// Take the driver off the modem and put it back. Both run the same code
    /// as unloading and loading the module, and they still work when an
    /// update has removed the modules of the running kernel. `before` runs
    /// once it is certain to happen.
    pub fn rebind(&self, before: impl FnOnce()) -> Result<()> {
        let profile = self.detect().filter(|_| self.bound());
        let profile = profile.context("unexpected driver")?;
        // All ones: the link to the modem is down. Only a restart of the
        // phone brings it back, and touching the device could take the
        // phone down with it.
        let mut id = [0; 4];
        File::open(self.modem()?.join("config"))?.read_exact(&mut id)?;
        ensure!(id == profile.identity(), "the modem is not reachable");
        before();
        self.driver("unbind")?;
        self.bind()
    }
    pub fn bind(&self) -> Result<()> {
        self.driver("bind")
    }
    fn driver(&self, action: &str) -> Result<()> {
        let address = &self.profile().context("no address")?.address;
        let file = self.path("/sys/bus/pci/drivers/iosm").join(action);
        Ok(fs::write(file, address)?)
    }

    fn port_number(&self, port: &str) -> Option<u64> {
        if !matches!(port, ROM | RPC) || !self.bound() {
            return None;
        }
        let name = Path::new(port).file_name()?;
        let node = self
            .path("/sys/class/wwan")
            .join(name)
            .canonicalize()
            .ok()?;
        if !node.starts_with(self.sysfs()?.canonicalize().ok()?) {
            return None;
        }
        let dev = fs::read_to_string(node.join("dev")).ok()?;
        let (major, minor) = dev.trim().split_once(':')?;
        Some(libc::makedev(major.parse().ok()?, minor.parse().ok()?))
    }

    fn matches(&self, path: &str, meta: &fs::Metadata) -> bool {
        meta.file_type().is_char_device() && Some(meta.rdev()) == self.port_number(path)
    }

    pub fn present(&self, port: &str) -> bool {
        self.path(port)
            .symlink_metadata()
            .is_ok_and(|m| self.matches(port, &m))
    }

    pub fn open(&self, port: &str) -> Result<File> {
        ensure!(
            self.detect().is_some() && self.present(port),
            "unrecognized modem port"
        );
        let flags = libc::O_NOFOLLOW | if port == RPC { libc::O_NONBLOCK } else { 0 };
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(flags)
            .open(self.path(port))?;
        ensure!(self.matches(port, &f.metadata()?), "modem port changed");
        Ok(f)
    }

    pub fn report(&self) -> Value {
        let profile = self.detect();
        let bound = profile.is_some() && self.bound();
        let phase = if bound && self.present(RPC) {
            "runtime"
        } else if bound && self.present(ROM) {
            "rom"
        } else {
            "unavailable"
        };
        let run = self.path(crate::RUN);
        let control = run
            .join("control.sock")
            .metadata()
            .is_ok_and(|m| m.file_type().is_socket());
        let pcm = fs::read_to_string(self.path("/proc/asound/pcm")).unwrap_or_default();
        let duplex = pcm.lines().any(|line| {
            ["Baseband", "playback", "capture"]
                .iter()
                .all(|w| line.contains(w))
        });
        json!({
            "board": profile.map_or("unsupported-or-undetected", |p| &p.compatible),
            "networks": profile.map_or(&[][..], |p| &p.networks),
            "iosm": bound, "port": phase, "duplex_baseband_pcm": duplex,
            "xfrm": self.path("/proc/net/xfrm_stat").is_file(),
            "tun": self.path("/dev/net/tun").metadata().is_ok_and(|m| m.file_type().is_char_device()),
            "enabled_marker": self.path("/etc/cellular/enabled").is_file(),
            "control_socket": control,
            "service": if control {safe_status(&run.join("status.json"))} else {json!({})}
        })
    }
}

pub fn snapshot(path: &Path) -> Result<Value> {
    let input = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    ensure!(input.metadata()?.is_file(), "invalid status file");
    let mut data = Vec::new();
    input
        .take((crate::LIMIT + 1) as u64)
        .read_to_end(&mut data)?;
    ensure!(data.len() <= crate::LIMIT, "oversize status");
    let v: Value = serde_json::from_slice(&data).context("invalid snapshot")?;
    ensure!(v.is_object(), "invalid status");
    Ok(v)
}

// The diagnostic is safe to attach to a bug report. Never copy arbitrary
// snapshot fields or open the service socket, microphone, SIM or ticket.
fn safe_status(path: &Path) -> Value {
    let mut safe = json!({});
    if let Ok(status) = snapshot(path) {
        for key in [
            "modem",
            "registered",
            "data",
            "reachable",
            "ims_volte",
            "ims_wifi",
            "sim_pin_enabled",
        ] {
            if status[key].is_boolean() {
                safe[key] = status[key].clone();
            }
        }
        if matches!(
            status["sim_lock"].as_str(),
            Some(
                "ready"
                    | "unknown"
                    | "absent"
                    | "initializing"
                    | "pin"
                    | "puk"
                    | "blocked"
                    | "other"
            )
        ) {
            safe["sim_lock"] = status["sim_lock"].clone();
        }
        if matches!(
            status["modem_state"].as_str(),
            Some("off" | "starting" | "ready" | "silent" | "restarting" | "dead")
        ) {
            safe["modem_state"] = status["modem_state"].clone();
        }
        if matches!(status["rat"].as_str(), Some("2G" | "3G" | "4G")) {
            safe["rat"] = status["rat"].clone();
        }
        if matches!(status["ims"].as_str(), Some("volte" | "wificalling")) {
            safe["ims"] = status["ims"].clone();
        }
    }
    safe
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener;
    use tempfile::TempDir;

    /// A phone in a folder, with its modem in the given place.
    struct Phone {
        dir: TempDir,
        package: PathBuf,
        pci: PathBuf,
    }
    impl Phone {
        fn new(package: &Path, name: &str, address: &str, device: &str) -> Result<Self> {
            let dir = tempfile::tempdir()?;
            let phone = Self {
                pci: dir.path().join("sys/bus/pci/devices").join(address),
                package: package.into(),
                dir,
            };
            let b = phone.board();
            for dir in ["/proc/device-tree", crate::RUN, "/sys/module/iosm"] {
                fs::create_dir_all(b.path(dir))?;
            }
            fs::create_dir_all(&phone.pci)?;
            fs::write(phone.pci.join("vendor"), "0x8086\n")?;
            fs::write(phone.pci.join("device"), format!("{device}\n"))?;
            fs::write(
                b.path("/proc/device-tree/compatible"),
                format!("apple,{name}\0apple,t0000\0"),
            )?;
            Ok(phone)
        }
        fn a11(name: &str) -> Result<Self> {
            let package = Path::new(env!("CARGO_MANIFEST_DIR"));
            Self::new(package, name, "0000:01:00.0", "0x7480")
        }
        /// As the service finds it when it starts.
        fn board(&self) -> Board {
            Board::under(self.dir.path().into(), self.package.clone())
        }
        fn bind(&self) -> Result<()> {
            fs::create_dir(self.pci.join("driver"))?;
            let module = self.board().path("/sys/module/iosm");
            Ok(symlink(module, self.pci.join("driver/module"))?)
        }
    }

    #[test]
    fn every_installed_profile_is_valid() -> Result<()> {
        for name in ["d201", "d211", "d221"] {
            let phone = Phone::a11(name)?;
            // IMS carries speech in userspace; the device-tree sound link gates CS audio only.
            for link in [false, true] {
                if link {
                    fs::create_dir_all(phone.board().path(PCM))?;
                }
                let b = phone.board();
                let p = b.detect().unwrap();
                assert_eq!(p.compatible, format!("apple,{name}"));
                assert_eq!(p.boot, Boot::Port);
                assert_eq!(p.files.len(), 14);
                assert_eq!(p.voice, link);
                // The service also owns the dial string on a modem-only call.
                assert_eq!(p.capabilities(true)["national_dialing"], true);
                assert_eq!(p.capabilities(false)["national_dialing"], true);
                for call in ["volte", "wifi_calling"] {
                    assert_eq!(p.capabilities(true)[call], true);
                    assert_eq!(p.capabilities(false)[call], false);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn the_modem_of_the_iphone_xr_is_described() -> Result<()> {
        let package = Path::new(env!("CARGO_MANIFEST_DIR"));
        let phone = Phone::new(package, "n841", "0000:02:00.0", "0x7560")?;
        let b = phone.board();
        let p = b.detect().unwrap();
        assert_eq!((p.boot, p.files.len()), (Boot::Devlink, 18));
        assert_eq!(p.optional, ["bbpac.der"]);
        assert_eq!(p.extras.len(), 3);
        assert!(p.pri.is_none() && !p.voice);
        assert_eq!(p.capabilities(true)["volte"], true);
        assert_eq!(p.capabilities(true)["wifi_calling"], true);
        assert_eq!(p.capabilities(false)["volte"], false);
        assert_eq!(p.capabilities(false)["wifi_calling"], false);
        // Another modem in that place does not count.
        fs::write(phone.pci.join("device"), "0x7480\n")?;
        assert!(phone.board().detect().is_none());
        Ok(())
    }

    #[test]
    fn the_xr_detects_the_voice_link_and_duplex_pcm_separately() -> Result<()> {
        let package = Path::new(env!("CARGO_MANIFEST_DIR"));
        let phone = Phone::new(package, "n841", "0000:02:00.0", "0x7560")?;
        fs::create_dir_all(phone.board().path(PCM))?;
        let b = phone.board();
        let p = b.detect().unwrap();
        assert!(p.voice);
        assert_eq!(p.capabilities(true)["volte"], true);
        assert_eq!(p.capabilities(true)["wifi_calling"], true);

        // The device tree can describe the link before ALSA exposes both streams.
        let pcm = b.path("/proc/asound/pcm");
        fs::create_dir_all(pcm.parent().unwrap())?;
        fs::write(&pcm, "00-02: Baseband : playback 1\n")?;
        assert_eq!(b.report()["duplex_baseband_pcm"], false);
        fs::write(&pcm, "00-02: Baseband : playback 1 : capture 1\n")?;
        assert_eq!(b.report()["duplex_baseband_pcm"], true);
        Ok(())
    }

    #[test]
    fn require_matching_endpoint_and_filter_status() -> Result<()> {
        let phone = Phone::a11("d211")?;
        let (b, pci) = (phone.board(), &phone.pci);
        let run = b.path(crate::RUN);
        let _sock = UnixListener::bind(run.join("control.sock"))?;
        fs::write(
            run.join("status.json"),
            r#"{"data":true,"modem":"secret","imei":4,"rat":"3G","ims":"other","modem_state":"IMEI"}"#,
        )?;
        assert_eq!(b.report()["service"], json!({"data":true,"rat":"3G"}));
        assert!(!b.driven());
        phone.bind()?;
        assert!(b.driven() && b.bound());
        assert!(!b.present(ROM));
        // Another device in the modem's place, or none at all.
        fs::write(pci.join("vendor"), "0x14e4")?;
        assert!(b.detect().is_none() && b.modem().is_err());
        assert!(!b.report()["iosm"].as_bool().unwrap());
        assert!(b.open(RPC).is_err());
        fs::remove_dir_all(pci)?;
        assert!(b.detect().is_none() && !b.driven() && !b.bound());
        // The phone is still known.
        assert!(b.profile().is_some());
        Ok(())
    }

    #[test]
    fn the_modems_of_the_iphone_7_and_7_plus_are_described() -> Result<()> {
        let package = Path::new(env!("CARGO_MANIFEST_DIR"));
        for name in ["d101", "d111"] {
            let phone = Phone::new(package, name, "0000:03:00.0", "0x7360")?;
            let b = phone.board();
            let p = b.detect().unwrap();
            assert_eq!(p.compatible, format!("apple,{name}"));
            assert_eq!(p.boot, Boot::Port);
            assert_eq!(p.files.len(), 9);
            assert_eq!(p.slot.as_deref(), Some("0000:00:03"));
            assert_eq!(p.pri.as_deref(), Some("overrides_D101_D111"));
            assert!(!p.voice);
            assert_eq!(p.capabilities(true)["volte"], true);
            assert_eq!(p.capabilities(true)["wifi_calling"], true);
            assert_eq!(p.capabilities(false)["volte"], false);
            assert_eq!(p.capabilities(false)["wifi_calling"], false);
            assert_eq!(p.folder(), Path::new("/usr/lib/firmware/apple/ice16"));
        }
        Ok(())
    }

    #[test]
    fn hotplug_slot_power_matches_address_and_is_idempotent() -> Result<()> {
        let package = Path::new(env!("CARGO_MANIFEST_DIR"));
        let phone = Phone::new(package, "d101", "0000:03:00.0", "0x7360")?;
        let b = phone.board();
        let other = b.path("/sys/bus/pci/slots/2");
        let slot = b.path("/sys/bus/pci/slots/3");
        fs::create_dir_all(&other)?;
        fs::create_dir_all(&slot)?;
        fs::write(other.join("address"), "0000:00:02\n")?;
        fs::write(other.join("power"), "1\n")?;
        fs::write(slot.join("address"), "0000:00:03\n")?;
        fs::write(slot.join("power"), "0\n")?;
        assert_eq!(b.slot_power(), Some(slot.join("power")));
        assert!(!b.power_slot(false)?);
        assert!(b.power_slot(true)?);
        assert_eq!(fs::read_to_string(slot.join("power"))?, "1");
        assert!(!b.power_slot(true)?);
        assert!(b.power_slot(false)?);
        assert_eq!(fs::read_to_string(slot.join("power"))?, "0");
        assert_eq!(fs::read_to_string(other.join("power"))?, "1\n");
        Ok(())
    }

    #[test]
    fn the_profile_tells_which_modem_and_where() -> Result<()> {
        let package = tempfile::tempdir()?;
        let folder = package.path().join("devices/x9");
        fs::create_dir_all(&folder)?;
        let good = json!({"provider":"xmm7abc", "compatible":"apple,x9", "vendor":"0x8086",
            "device":"0x7abc", "address":"0000:0a:00.1", "boot":"port", "firmware":"ice99",
            "files":["A_1.elf","b.nvm"], "networks":["2g"], "pri":"overrides_D1"});
        fs::write(folder.join("modem.json"), good.to_string())?;
        let phone = Phone::new(package.path(), "x9", "0000:0a:00.1", "0x7abc")?;
        phone.bind()?;
        let b = phone.board();
        assert_eq!(b.modem()?, phone.pci);
        assert_eq!(b.wake_file(), Some(phone.pci.join("power/wakeup")));
        let settings = b.profile().unwrap().settings_folder();
        assert_eq!(settings, Path::new("/usr/lib/firmware/apple/ice99-default"));
        // A new binding writes the modem's own address, and nothing at all
        // while the link is down or the device is another one.
        let driver = b.path("/sys/bus/pci/drivers/iosm");
        fs::create_dir_all(&driver)?;
        for (config, allowed) in [
            (&[0xff; 64][..], false),
            (&[0xe4, 0x14, 0xbc, 0x7a][..], false),
            (&[0x86, 0x80, 0x80, 0x74][..], false),
            (&[0x86][..], false),
            (&[0x86, 0x80, 0xbc, 0x7a, 6, 0][..], true),
        ] {
            fs::write(driver.join("unbind"), "")?;
            fs::write(driver.join("bind"), "")?;
            fs::write(phone.pci.join("config"), config)?;
            assert_eq!(b.rebind(|| ()).is_ok(), allowed);
            let expected = if allowed { "0000:0a:00.1" } else { "" };
            assert_eq!(fs::read_to_string(driver.join("unbind"))?, expected);
            assert_eq!(fs::read_to_string(driver.join("bind"))?, expected);
        }
        let mut other = good.clone();
        other["boot"] = json!("devlink");
        other["optional"] = json!(["b.nvm"]);
        fs::write(folder.join("modem.json"), other.to_string())?;
        let b = phone.board();
        let p = b.detect().unwrap();
        assert_eq!((p.boot, &p.optional[..]), (Boot::Devlink, &p.files[1..]));
        assert_eq!(p.handle(), "pci/0000:0a:00.1");
        for (key, wrong) in [
            ("provider", json!("xmm7480")),
            ("compatible", json!("apple,d211")),
            ("vendor", json!("0x14e4")),
            ("device", json!("7abc")),
            ("address", json!("0a:00.1")),
            ("address", json!("0000:0a:00.1/../x")),
            ("address", Value::Null),
            ("slot", json!("0000:00:03.0")),
            ("slot", json!("../3")),
            ("slot", json!(1)),
            ("boot", json!("flash")),
            ("firmware", json!("../ice99")),
            ("files", json!([])),
            ("files", json!(["A_1.elf", "../b.nvm"])),
            ("files", json!(["A_1.elf", 7])),
            ("files", json!(["A_1.elf.der"])),
            ("optional", json!(["c.nvm"])),
            ("optional", json!(["A_1.elf"])),
            ("optional", json!("b.nvm")),
            ("networks", json!(["3g"])),
            ("pri", json!("overrides_D1/")),
            ("pri", json!(1)),
            ("extras", json!(["clock", "tea"])),
            ("extras", json!("clock")),
        ] {
            let mut bad = good.clone();
            bad[key] = wrong;
            fs::write(folder.join("modem.json"), bad.to_string())?;
            assert!(phone.board().profile().is_none(), "{key}");
        }
        Ok(())
    }
}
