//! Transfer only a locally provisioned, signed bundle over the temporary
//! WWAN ROM port. The modem validates it. No flash or ticket creation path.
use crate::ari::word;
use crate::sys::{now, private_dir, private_file, wait};
use anyhow::{bail, ensure, Context, Result};
use cellular::{
    board::{Board, ROM},
    STATE,
};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{Read, Write},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
};

const MIB: usize = 1024 * 1024;
const CHUNK: usize = MIB / 2;

/// The files for one start of the modem, checked and complete.
struct Bundle {
    psi: Vec<u8>,
    ebl: Vec<u8>,
    ticket: Vec<u8>,
    /// What the boot loader may ask for, the way it expects them.
    files: BTreeMap<String, Vec<u8>>,
}

/// The folders of the factory envelopes and of the files from iOS. A set that
/// the owner put in the state folder goes before the installed one.
fn folders(state: &Path, installed: &Path) -> (PathBuf, PathBuf) {
    let own = state.join("firmware");
    let ios = own.join("ios");
    if ios.join("bbticket.der").exists() {
        (own, ios)
    } else {
        (installed.into(), installed.into())
    }
}

fn envelope(data: &[u8], tag: &str) -> Result<()> {
    let mut head = &data[..data.len().min(256)];
    for part in ["comb", "fdrd", "IMG4", "IM4P", tag] {
        let i = head
            .windows(part.len())
            .position(|v| v == part.as_bytes())
            .context("missing factory envelope")?;
        head = &head[i + part.len()..];
    }
    Ok(())
}

/// Read the files for one start. `files` is the profile's list.
fn bundle(folder: &Path, ios: &Path, files: &[String]) -> Result<Bundle> {
    private_dir(folder)?;
    private_dir(ios)?;
    let mut remaining = 160 * MIB;
    let mut read = |path: PathBuf, limit: usize| -> Result<Vec<u8>> {
        let data = private_file(&path, limit.min(remaining))?;
        remaining -= data.len();
        Ok(data)
    };
    let mut served = BTreeMap::new();
    for name in files {
        let tag = match name.as_str() {
            "calib.nvm" => Some("bbcl"),
            "bbpac.der" => Some("bbpc"),
            _ => None,
        };
        let path = tag.map_or_else(|| ios.join(name), |t| folder.join(t));
        let mut data = read(path, 64 * MIB)?;
        if let Some(tag) = tag {
            envelope(&data, tag)?;
        }
        // Only the firmware images go out as they are.
        if !name.ends_with(".elf") {
            let n = data.len() as u32;
            data.splice(0..0, 1u32.to_le_bytes().into_iter().chain(n.to_le_bytes()));
        }
        served.insert(name.clone(), data);
    }
    Ok(Bundle {
        psi: read(ios.join("psi_ram.bin"), MIB)?,
        ebl: read(ios.join("ebl.bin"), 8 * MIB)?,
        ticket: read(ios.join("bbticket.der"), 65535)?,
        files: served,
    })
}

struct Channel {
    file: File,
    buffer: Vec<u8>,
    deadline: f64,
}
impl Channel {
    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        for chunk in bytes.chunks(CHUNK) {
            ensure!(now() < self.deadline, "loader timeout");
            ensure!(
                self.file.write(chunk)? == chunk.len(),
                "short WWAN boot write"
            );
        }
        Ok(())
    }
    fn read(&mut self, count: usize) -> Result<Vec<u8>> {
        while self.buffer.len() < count {
            wait(self.file.as_raw_fd(), self.deadline.min(now() + 12.0))?;
            let mut data = [0u8; 65536];
            let n = self.file.read(&mut data)?;
            ensure!(n > 0, "loader disconnected");
            self.buffer.extend_from_slice(&data[..n]);
        }
        Ok(self.buffer.drain(..count).collect())
    }
    fn next(&mut self) -> Result<u16> {
        let d = self.read(2)?;
        Ok(u16::from_le_bytes([d[0], d[1]]))
    }
    fn command(&mut self, code: u16) -> Result<()> {
        let mut buf = vec![0; 4];
        buf.extend_from_slice(&code.to_le_bytes().repeat(2));
        self.write(&buf)
    }
}

type Layout = [usize; 3];
// The first read has a zero offset. Derive the field order once and pin it.
fn request<'a>(
    packet: &'a [u8],
    layout: &mut Option<Layout>,
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<(&'a str, usize, usize)> {
    ensure!((13..=140).contains(&packet.len()), "invalid image request");
    let fields = [
        word(packet, 0)? as usize,
        word(packet, 4)? as usize,
        word(packet, 8)? as usize,
    ];
    let size = packet.len() - 12;
    if layout.is_none() {
        let index = fields
            .iter()
            .rposition(|&n| n == size)
            .context("bad filename size")?;
        let offset = (0..3)
            .find(|&i| i != index && fields[i] == 0)
            .context("no initial offset")?;
        *layout = Some([offset, 3 - offset - index, index]);
    }
    let [off, count, len] = layout.unwrap().map(|i| fields[i]);
    let name = std::str::from_utf8(&packet[12..])?.trim_end_matches('\0');
    let limit = if name == "SYS_SW.elf" {
        32 * MIB
    } else {
        8 * MIB
    };
    ensure!(
        len == size
            && files.contains_key(name)
            && (1..=limit).contains(&count)
            && off <= 64 * MIB - count,
        "unexpected firmware read"
    );
    Ok((name, off, count))
}

/// The modes in which the first image reports to the host.
const SECURE: u16 = 0x01ce;
const ENHANCED: u16 = 0xdd01;

/// Start the first image from the modem's ROM. It answers with its mode.
fn first_stage(ch: &mut Channel, psi: &[u8]) -> Result<u16> {
    ch.write(psi)?;
    ch.next()
}

/// All that comes after the first image, whichever way that one went in.
fn second_stage(ch: &mut Channel, inputs: &Bundle, mode: u16) -> Result<()> {
    match mode {
        SECURE => personalize(ch, &inputs.ticket)?,
        ENHANCED => {}
        _ => bail!("unknown loader mode"),
    }
    load(ch, &inputs.ebl)?;
    serve(ch, &inputs.files)
}

/// Prove with the phone's ticket that the images are signed for this modem.
fn personalize(ch: &mut Channel, ticket: &[u8]) -> Result<()> {
    ch.command(0xee)?;
    ch.read(0x4c)?; // the personalization challenge never leaves memory
    let mut d = (ticket.len() as u16).to_le_bytes().to_vec();
    d.extend_from_slice(ticket);
    ch.write(&d)?;
    let n = word(&ch.read(8)?, 4)? as usize;
    ensure!(n <= 1024, "invalid ticket response");
    ch.read(n * 0x60)?;
    ch.write(&0xec1u16.to_le_bytes())
}

/// The second image, which then asks for the firmware.
fn load(ch: &mut Channel, loader: &[u8]) -> Result<()> {
    ch.command(2)?;
    ensure!(ch.next()? == 0xaa00, "loader request rejected");
    ch.write(&(loader.len() as u32).to_le_bytes())?;
    ensure!(ch.next()? == 0xcccc, "loader length rejected");
    ch.write(loader)?;
    ch.write(&[loader.iter().fold(0, |a, b| a ^ b)])?;
    ensure!(ch.read(2)?[1] == 0xa5, "loader rejected");
    Ok(())
}

/// Answer the second image until it has all the files it wants.
fn serve(ch: &mut Channel, files: &BTreeMap<String, Vec<u8>>) -> Result<()> {
    let mut started = false;
    let mut layout = None;
    let mut remaining = 256 * MIB;
    for _ in 0..32768 {
        let head = ch.read(8)?;
        let (kind, n) = (word(&head, 0)?, word(&head, 4)? as usize);
        ensure!(n <= 4096, "invalid loader packet");
        let data = ch.read(n)?;
        match kind {
            1 if !started => {
                let mut reply = [0u8; 24];
                reply[0] = 2;
                reply[4] = 16;
                ch.write(&reply)?;
                started = true;
            }
            3 if started => {
                let (name, off, count) = request(&data, &mut layout, files)?;
                ensure!(count <= remaining, "image transfer limit");
                remaining -= count;
                let image = &files[name];
                for pos in (off..off + count).step_by(CHUNK) {
                    let end = (pos + CHUNK).min(off + count);
                    if end <= image.len() {
                        ch.write(&image[pos..end])?;
                    } else {
                        let mut out = image[pos.min(image.len())..].to_vec();
                        out.resize(end - pos, 0xff);
                        ch.write(&out)?;
                    }
                }
            }
            4 if layout.is_some() && n >= 4 => {
                ch.write(&5u64.to_le_bytes())?;
                ensure!(word(&data, 0)? == 0x100, "signed firmware rejected");
                return Ok(());
            }
            _ => bail!("invalid loader sequence"),
        }
    }
    bail!("too many firmware requests")
}

pub fn boot(board: &Board) -> Result<()> {
    let profile = board.detect().context("unknown device")?;
    let (folder, ios) = folders(Path::new(STATE), &profile.folder());
    let inputs = bundle(&folder, &ios, &profile.files)?;
    let file = board.open(ROM)?;
    file.try_lock()?;
    let mut ch = Channel {
        file,
        buffer: vec![],
        deadline: now() + 100.0,
    };
    let mode = first_stage(&mut ch, &inputs.psi)?;
    second_stage(&mut ch, &inputs, mode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cellular::board::Profile;
    fn payload(name: &str, off: u32, n: u32) -> Vec<u8> {
        let mut data = [off, n, name.len() as u32]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>();
        data.extend_from_slice(name.as_bytes());
        data
    }
    #[test]
    fn bound_firmware_reads() -> Result<()> {
        let files = ["SYS_SW.elf", "3GFW.elf", "AudioFW.elf", "calib.nvm"];
        let files = files.map(|name| (name.to_owned(), vec![])).into();
        let mut layout = None;
        assert!(request(&payload("SYS_SW.elf", 4, 500), &mut layout, &files).is_err());
        assert_eq!(
            request(&payload("SYS_SW.elf", 0, 31 << 20), &mut layout, &files)?.2,
            31 << 20
        );
        for name in [
            "../priv",
            "ebl.bin",
            "bbticket.der",
            "calib.nvm",
            "3GFW.elf",
        ] {
            assert!(request(&payload(name, 0, 31 << 20), &mut layout, &files).is_err());
        }
        // Only what the profile lists, however small the read is.
        assert!(request(&payload("AudioFW.elf", 0, 3), &mut layout, &files).is_ok());
        assert!(request(&payload("RFFW.elf", 0, 3), &mut layout, &files).is_err());
        assert!(request(&payload("AudioFW.elf", u32::MAX, 3), &mut layout, &files).is_err());
        assert!(envelope(b"combfdrdIMG4IM4Pbbpc", "bbcl").is_err());
        Ok(())
    }
    #[test]
    fn owner_files_go_before_the_installed_ones() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("state");
        let installed = tmp.path().join("ice17");
        let ios = state.join("firmware/ios");
        std::fs::create_dir_all(&ios)?;
        // An empty folder is not a set of files.
        assert_eq!(
            folders(&state, &installed),
            (installed.clone(), installed.clone())
        );
        std::fs::write(ios.join("bbticket.der"), [0])?;
        assert_eq!(folders(&state, &installed), (state.join("firmware"), ios));
        Ok(())
    }
    #[test]
    fn installed_files_make_a_whole_set() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        // The names in Orchard's recipes, devices/d211/firmware.json.
        const NAMES: &str = "bbticket.der psi_ram.bin ebl.bin SYS_SW.elf 2GFW.elf 3GFW.elf \
            TDSFW.elf LTEFW.elf RFFW.elf AudioFW.elf Debug_info.elf bbcfg.bin static.nvm \
            dynamic.nvm bbcl bbpc prov.der";
        let mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        };
        let profile = Path::new(env!("CARGO_MANIFEST_DIR")).join("devices/d211/modem.json");
        let profile = Profile::load(&profile, "apple,d211", true).unwrap();
        assert_eq!(profile.folder(), Path::new("/usr/lib/firmware/apple/ice17"));
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        mode(dir, 0o700)?;
        for name in NAMES.split_whitespace() {
            let data = match name {
                "bbcl" | "bbpc" => format!("combfdrdIMG4IM4P{name}"),
                _ => name.to_owned(),
            };
            std::fs::write(dir.join(name), data)?;
            mode(&dir.join(name), 0o600)?;
        }
        let set = bundle(dir, dir, &profile.files)?;
        assert_eq!(set.files.len() + 3, NAMES.split_whitespace().count());
        assert_eq!(
            (&*set.psi, &*set.ebl),
            (&b"psi_ram.bin"[..], &b"ebl.bin"[..])
        );
        assert_eq!(set.ticket, b"bbticket.der");
        assert_eq!(&set.files["calib.nvm"][8..], b"combfdrdIMG4IM4Pbbcl");
        assert_eq!(set.files["bbcfg.bin"], b"\x01\0\0\0\x09\0\0\0bbcfg.bin");
        assert_eq!(set.files["SYS_SW.elf"], b"SYS_SW.elf");
        // The phone's own files stay private.
        mode(&dir.join("static.nvm"), 0o644)?;
        assert!(bundle(dir, dir, &profile.files).is_err());
        Ok(())
    }
    /// The modem's side of a loader: what it says, and what it was told.
    fn session(says: &[u8], run: impl FnOnce(&mut Channel) -> Result<()>) -> Result<Vec<u8>> {
        use std::os::{fd::OwnedFd, unix::net::UnixStream};
        let (a, mut modem) = UnixStream::pair()?;
        let mut ch = Channel {
            file: File::from(OwnedFd::from(a)),
            buffer: vec![],
            deadline: now() + 2.0,
        };
        modem.write_all(says)?;
        run(&mut ch)?;
        ensure!(ch.buffer.is_empty(), "not everything was read");
        drop(ch);
        let mut told = Vec::new();
        modem.read_to_end(&mut told)?;
        Ok(told)
    }
    fn inputs() -> Bundle {
        Bundle {
            psi: vec![1],
            ebl: vec![2, 3],
            ticket: vec![4, 4, 4],
            files: [("SYS_SW.elf".to_owned(), vec![5, 6])].into(),
        }
    }
    /// Start, one read past the end of a file, and the end.
    fn wants_files() -> Vec<u8> {
        [
            (1u32, vec![0; 12]),
            (3, payload("SYS_SW.elf", 0, 4)),
            (4, 256u32.to_le_bytes().to_vec()),
        ]
        .into_iter()
        .flat_map(|(kind, d)| {
            let head = [kind, d.len() as u32].map(u32::to_le_bytes).concat();
            [head, d].concat()
        })
        .collect()
    }
    const GETS_FILES: &[u8] = b"\x02\0\0\0\x10\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\
        \x05\x06\xff\xff\x05\0\0\0\0\0\0\0";

    #[test]
    fn a_whole_start_through_the_boot_port() -> Result<()> {
        let start = |ch: &mut Channel| {
            let mode = first_stage(ch, &inputs().psi)?;
            second_stage(ch, &inputs(), mode)
        };
        // The second image goes with its checksum.
        let load = b"\0\0\0\0\x02\0\x02\0\x02\0\0\0\x02\x03\x01";
        let accepted = b"\0\xaa\xcc\xcc\0\xa5";
        let says = [&b"\x01\xdd"[..], accepted, &wants_files()].concat();
        let told = [&b"\x01"[..], load, GETS_FILES].concat();
        assert_eq!(session(&says, start)?, told);

        // A modem that wants the ticket first answers with a list of hashes.
        let list = [&b"\xc1\x0e\0\0\x02\0\0\0"[..], &[7; 2 * 0x60]].concat();
        let says = [b"\xce\x01", &[9; 0x4c][..], &list, accepted, &wants_files()].concat();
        let ticket = b"\0\0\0\0\xee\0\xee\0\x03\0\x04\x04\x04\xc1\x0e";
        let told = [&b"\x01"[..], ticket, load, GETS_FILES].concat();
        assert_eq!(session(&says, start)?, told);

        for wrong in [
            &b"\x00\xcd"[..],
            b"\x01\xdd\0\0",
            b"\x01\xdd\0\xaa\xcc\xcc\0\x5a",
        ] {
            assert!(session(wrong, start).is_err());
        }
        Ok(())
    }
}
