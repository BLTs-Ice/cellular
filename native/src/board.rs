//! Keep the board/PCI match, port ownership checks and hardware diagnostics
//! together. A device with the same WWAN node names is not sufficient.
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub const PCI: &str = "/sys/bus/pci/devices/0000:01:00.0";
pub const PCM: &str = "/proc/device-tree/sound/baseband";
pub const ROM: &str = "/dev/wwan0xmmboot0";
pub const RPC: &str = "/dev/wwan0xmmrpc0";

#[derive(Debug, Clone)]
pub struct Profile {
    pub compatible: String,
    pub networks: Vec<String>,
    /// The kernel knows the modem's sound link. Without it no call has sound.
    pub voice: bool,
    pub pri: String,
}

impl Profile {
    fn load(path: &Path, name: &str, pci: &Path, voice: bool) -> Option<Self> {
        let v: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
        let pri = v["pri"].as_str()?;
        let networks = v["networks"].as_array()?;
        if v["compatible"] != name
            || v["provider"] != "xmm7480"
            || v["vendor"] != "0x8086"
            || v["device"] != "0x7480"
            || v["vendor"] != fs::read_to_string(pci.join("vendor")).ok()?.trim()
            || v["device"] != fs::read_to_string(pci.join("device")).ok()?.trim()
            || !(1..=3).contains(&networks.len())
            || networks[..] != ["2g", "3g", "4g"][..networks.len()]
            || !pri
                .strip_prefix("overrides_D")?
                .split("_D")
                .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        {
            return None;
        }
        Some(Self {
            compatible: name.to_owned(),
            networks: networks
                .iter()
                .map(|n| n.as_str().unwrap().to_owned())
                .collect(),
            voice,
            pri: pri.to_owned(),
        })
    }

    pub fn capabilities(&self, available: bool) -> Value {
        let voice = available && self.voice;
        json!({"networks": self.networks, "volte": voice && self.networks.iter().any(|n| n == "4g"),
               "wifi_calling": voice, "sim_pin":true, "sim_contacts":true})
    }
}

pub struct Board {
    root: PathBuf,
    pub package: PathBuf,
}

impl Board {
    pub fn system(package: PathBuf) -> Self {
        Self {
            root: "/".into(),
            package,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name.trim_start_matches('/'))
    }

    pub fn detect(&self) -> Option<Profile> {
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
                let voice = self.path(PCM).is_dir();
                return Profile::load(&file, name, &self.path(PCI), voice);
            }
        }
        None
    }

    /// The modem's wake permission for suspend, where the kernel has one.
    pub fn wake_file(&self) -> PathBuf {
        self.path(PCI).join("power/wakeup")
    }

    pub fn bound(&self) -> bool {
        self.path(PCI)
            .join("driver/module")
            .canonicalize()
            .ok()
            .as_ref()
            == Some(&self.path("/sys/module/iosm"))
    }

    /// Take the driver off the modem and put it back. Both run the same code
    /// as unloading and loading the module, and they still work when an
    /// update has removed the modules of the running kernel. `before` runs
    /// once it is certain to happen.
    pub fn rebind(&self, before: impl FnOnce()) -> Result<()> {
        ensure!(self.detect().is_some() && self.bound(), "unexpected driver");
        // All ones: the link to the modem is down. Only a restart of the
        // phone brings it back, and touching the device could take the
        // phone down with it.
        let mut id = [0; 4];
        File::open(self.path(PCI).join("config"))?.read_exact(&mut id)?;
        ensure!(id == [0x86, 0x80, 0x80, 0x74], "the modem is not reachable");
        before();
        self.driver("unbind")?;
        self.bind()
    }
    pub fn bind(&self) -> Result<()> {
        self.driver("bind")
    }
    fn driver(&self, action: &str) -> Result<()> {
        let device = Path::new(PCI).file_name().context("no address")?;
        let file = self.path("/sys/bus/pci/drivers/iosm").join(action);
        Ok(fs::write(file, device.as_encoded_bytes())?)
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
        if !node.starts_with(self.path(PCI).canonicalize().ok()?) {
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
            "unrecognized XMM7480 endpoint"
        );
        let flags = libc::O_NOFOLLOW | if port == RPC { libc::O_NONBLOCK } else { 0 };
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(flags)
            .open(self.path(port))?;
        ensure!(
            self.matches(port, &f.metadata()?),
            "XMM7480 endpoint changed"
        );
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
            "board": profile.as_ref().map_or("unsupported-or-undetected", |p| &p.compatible),
            "networks": profile.map(|p| p.networks).unwrap_or_default(),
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

    #[test]
    fn require_matching_endpoint_and_filter_status() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let b = Board {
            root: tmp.path().to_owned(),
            package: env!("CARGO_MANIFEST_DIR").into(),
        };
        for dir in [PCI, "/proc/device-tree", crate::RUN, "/sys/module/iosm"] {
            fs::create_dir_all(b.path(dir))?;
        }
        let pci = b.path(PCI);
        fs::write(pci.join("vendor"), "0x8086\n")?;
        fs::write(pci.join("device"), "0x7480\n")?;
        for name in ["d201", "d211", "d221"] {
            fs::write(
                b.path("/proc/device-tree/compatible"),
                format!("apple,{name}\0apple,t8015\0"),
            )?;
            // Every board makes calls once its device tree has the sound link.
            for link in [false, true] {
                if link {
                    fs::create_dir_all(b.path(PCM))?;
                }
                let p = b.detect().unwrap();
                assert_eq!(p.compatible, format!("apple,{name}"));
                for call in ["volte", "wifi_calling"] {
                    assert_eq!(p.capabilities(true)[call], link);
                    assert_eq!(p.capabilities(false)[call], false);
                }
            }
            fs::remove_dir_all(b.path("/proc/device-tree/sound"))?;
        }
        let run = b.path(crate::RUN);
        let _sock = UnixListener::bind(run.join("control.sock"))?;
        fs::write(
            run.join("status.json"),
            r#"{"data":true,"modem":"secret","imei":4,"rat":"3G","ims":"other","modem_state":"IMEI"}"#,
        )?;
        assert_eq!(b.report()["service"], json!({"data":true,"rat":"3G"}));
        fs::create_dir(pci.join("driver"))?;
        symlink(b.path("/sys/module/iosm"), pci.join("driver/module"))?;
        assert!(b.bound());
        assert!(!b.present(ROM));
        // A new binding writes the modem's own address, and nothing at all
        // while the link is down or the device is another one.
        let driver = b.path("/sys/bus/pci/drivers/iosm");
        fs::create_dir_all(&driver)?;
        for (config, allowed) in [
            (&[0xff; 64][..], false),
            (&[0xe4, 0x14, 0x80, 0x74][..], false),
            (&[0x86][..], false),
            (&[0x86, 0x80, 0x80, 0x74, 6, 0][..], true),
        ] {
            fs::write(driver.join("unbind"), "")?;
            fs::write(driver.join("bind"), "")?;
            fs::write(pci.join("config"), config)?;
            assert_eq!(b.rebind(|| ()).is_ok(), allowed);
            let expected = if allowed { "0000:01:00.0" } else { "" };
            assert_eq!(fs::read_to_string(driver.join("unbind"))?, expected);
            assert_eq!(fs::read_to_string(driver.join("bind"))?, expected);
        }
        fs::write(pci.join("vendor"), "0x14e4")?;
        assert!(b.detect().is_none());
        assert!(!b.report()["iosm"].as_bool().unwrap());
        assert!(b.open(RPC).is_err());
        Ok(())
    }
}
