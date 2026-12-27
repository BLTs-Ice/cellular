//! Transfer only a locally provisioned, signed bundle over the temporary
//! WWAN ROM port. The modem validates it. No flash or ticket creation path.
use crate::ari::word;
use crate::prepare::until;
use crate::sys::{atomic, now, private_dir, private_file, unlink, wait};
use anyhow::{bail, ensure, Context, Result};
use cellular::{
    board::{Board, Boot, Profile, ROM},
    STATE,
};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{Read, Write},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
};

mod flash;

const MIB: usize = 1024 * 1024;
const CHUNK: usize = MIB / 2;
/// The largest result of a memory training.
const TRAINING: usize = 0x800;

/// The files for one start of the modem, checked and complete.
struct Bundle {
    psi: Vec<u8>,
    ebl: Vec<u8>,
    ticket: Vec<u8>,
    /// The phone's own result of a memory training. Not every modem has one.
    training: Vec<u8>,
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

/// Read one ASN.1 DER element with a definite length.
fn der_elem(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = input.split_first()?;
    let (&first, mut rest) = rest.split_first()?;
    let len = if first < 0x80 {
        first as usize
    } else {
        let count = (first & 0x7f) as usize;
        if count == 0 || count > std::mem::size_of::<usize>() || rest.len() < count {
            return None;
        }
        let mut val = 0usize;
        for &b in &rest[..count] {
            val = val.checked_shl(8)?.checked_add(b as usize)?;
        }
        // Reject non-minimal definite long-form encodings.
        if val < 0x80 || rest[0] == 0 {
            return None;
        }
        rest = &rest[count..];
        val
    };
    if rest.len() < len {
        return None;
    }
    Some((tag, &rest[..len], &rest[len..]))
}

/// ICE16's stored prov_buf is not unwrapped during (63, 264) activation.
/// If prov.der is wrapped in IMG4/IM4P ("bbpv"), extract its inner OCTET STRING;
/// otherwise return the raw DER unchanged.
fn unwrap_prov(data: Vec<u8>) -> Result<Vec<u8>> {
    if data.first() != Some(&0x30) {
        return Ok(data);
    }
    let (_, body, trail) = der_elem(&data).context("invalid prov.der sequence")?;
    ensure!(trail.is_empty(), "trailing data in prov.der");
    let Some((0x16, magic, rest)) = der_elem(body) else {
        return Ok(data);
    };
    let im4p = match magic {
        b"IMG4" => {
            let (tag, inner, _) = der_elem(rest).context("invalid prov.der IMG4 payload")?;
            ensure!(tag == 0x30, "invalid prov.der IMG4 payload");
            let (mtag, mmagic, mrest) = der_elem(inner).context("invalid prov.der IM4P")?;
            ensure!(mtag == 0x16 && mmagic == b"IM4P", "invalid prov.der IM4P");
            mrest
        }
        b"IM4P" => rest,
        _ => return Ok(data),
    };
    let (ttag, kind, rest) = der_elem(im4p).context("invalid prov.der IM4P type")?;
    ensure!(
        ttag == 0x16 && kind == b"bbpv",
        "unexpected prov.der IM4P type"
    );
    let (dtag, _desc, rest) = der_elem(rest).context("invalid prov.der IM4P description")?;
    ensure!(dtag == 0x16, "invalid prov.der IM4P description");
    let (ptag, payload, _) = der_elem(rest).context("invalid prov.der IM4P payload")?;
    ensure!(
        ptag == 0x04 && !payload.is_empty(),
        "invalid prov.der IM4P payload"
    );
    Ok(payload.to_vec())
}

fn empty(path: &Path) -> bool {
    path.metadata().map_or(true, |m| m.len() == 0)
}

/// Read the files for one start.
fn bundle(folder: &Path, ios: &Path, profile: &Profile) -> Result<Bundle> {
    private_dir(folder)?;
    private_dir(ios)?;
    let mut remaining = 160 * MIB;
    let mut read = |path: PathBuf, limit: usize| -> Result<Vec<u8>> {
        let data = private_file(&path, limit.min(remaining))?;
        remaining -= data.len();
        Ok(data)
    };
    let mut served = BTreeMap::new();
    for name in &profile.files {
        let tag = match name.as_str() {
            "calib.nvm" => Some("bbcl"),
            "bbpac.der" => Some("bbpc"),
            _ => None,
        };
        let path = tag.map_or_else(|| ios.join(name), |t| folder.join(t));
        // Some phones have no such record. The modem gets an empty one.
        let none = profile.optional.contains(name) && empty(&path);
        let mut data = if none { vec![] } else { read(path, 64 * MIB)? };
        if let Some(tag) = tag.filter(|_| !none) {
            envelope(&data, tag)?;
        }
        if name == "prov.der" && !none {
            data = unwrap_prov(data)?;
        }
        // Only the firmware images go out as they are.
        if !name.ends_with(".elf") {
            let n = data.len() as u32;
            data.splice(0..0, 1u32.to_le_bytes().into_iter().chain(n.to_le_bytes()));
        }
        served.insert(name.clone(), data);
    }
    let training = ios.join("mrc.dat");
    let trained = profile.boot == Boot::Devlink && !empty(&training);
    Ok(Bundle {
        psi: read(ios.join("psi_ram.bin"), MIB)?,
        ebl: read(ios.join("ebl.bin"), 8 * MIB)?,
        ticket: read(ios.join("bbticket.der"), 65535)?,
        training: if trained {
            read(training, TRAINING)?
        } else {
            vec![]
        },
        files: served,
    })
}

struct Channel {
    file: File,
    buffer: Vec<u8>,
    deadline: f64,
    /// How long one answer may take, in seconds.
    patience: f64,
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
    fn fill(&mut self) -> Result<()> {
        wait(
            self.file.as_raw_fd(),
            self.deadline.min(now() + self.patience),
        )?;
        let mut data = [0u8; 65536];
        let n = self.file.read(&mut data)?;
        ensure!(n > 0, "loader disconnected");
        self.buffer.extend_from_slice(&data[..n]);
        Ok(())
    }
    fn read(&mut self, count: usize) -> Result<Vec<u8>> {
        while self.buffer.len() < count {
            self.fill()?;
        }
        Ok(self.buffer.drain(..count).collect())
    }
    /// One transfer of the modem, however long it is.
    fn message(&mut self) -> Result<Vec<u8>> {
        if self.buffer.is_empty() {
            self.fill()?;
        }
        Ok(std::mem::take(&mut self.buffer))
    }
    fn next(&mut self) -> Result<u16> {
        let d = self.read(2)?;
        Ok(u16::from_le_bytes([d[0], d[1]]))
    }
    /// An order with the length of what comes along, and a checksum.
    fn command(&mut self, code: u16, data: &[u8]) -> Result<()> {
        let size = data.len() as u32;
        let check = size as u16 ^ (size >> 16) as u16 ^ code;
        let mut buf = size.to_le_bytes().to_vec();
        buf.extend_from_slice(&code.to_le_bytes());
        buf.extend_from_slice(&check.to_le_bytes());
        buf.extend_from_slice(data);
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
    let image = files.get(name).context("unexpected firmware read")?;
    let usual = if name == "SYS_SW.elf" { 32 } else { 8 };
    let limit = image.len().clamp(usual * MIB, 64 * MIB);
    ensure!(
        len == size && (1..=limit).contains(&count) && off <= 64 * MIB - count,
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
fn second_stage(ch: &mut Channel, inputs: &Bundle, boot: Boot, mode: u16) -> Result<()> {
    match mode {
        SECURE => personalize(ch, &inputs.ticket, boot)?,
        ENHANCED => {}
        _ => bail!("unknown loader mode"),
    }
    load(ch, &inputs.ebl, boot)?;
    serve(ch, &inputs.files)
}

/// The modem tunes its memory, best from an earlier result. A new result comes
/// back if that one no longer fits, or if there was none.
fn train(ch: &mut Channel, known: &[u8]) -> Result<Option<Vec<u8>>> {
    ch.command(0x20, known)?;
    let mut reply = ch.message()?;
    let (size, code) = (word(&reply, 0)? as usize, word(&reply, 4)? as u16);
    ensure!(code == 5, "memory training refused");
    match word(&reply, 8)? {
        1 if !known.is_empty() => Ok(None),
        0 => {
            ensure!(
                (0x400..=TRAINING).contains(&size),
                "invalid memory training"
            );
            while reply.len() < 12 + size {
                reply.extend(ch.message()?);
            }
            Ok(Some(reply[12..12 + size].to_vec()))
        }
        _ => bail!("memory training failed"),
    }
}

/// Prove with the phone's ticket that the images are signed for this modem.
fn personalize(ch: &mut Channel, ticket: &[u8], boot: Boot) -> Result<()> {
    ch.command(0xee, &[])?;
    ch.read(0x4c)?; // the personalization challenge never leaves memory
    let mut d = (ticket.len() as u16).to_le_bytes().to_vec();
    d.extend_from_slice(ticket);
    ch.write(&d)?;
    // The hashes of the images. The modem compares them by itself.
    match boot {
        Boot::Port => {
            let n = word(&ch.read(8)?, 4)? as usize;
            ensure!(n <= 1024, "invalid ticket response");
            ch.read(n * 0x60)?;
        }
        Boot::Devlink => {
            let list = ch.message()?;
            ensure!(list.starts_with(b"\xc1\x0e"), "invalid ticket response");
        }
    }
    ch.write(&0xec1u16.to_le_bytes())
}

/// The second image, which then asks for the firmware.
fn load(ch: &mut Channel, loader: &[u8], boot: Boot) -> Result<()> {
    ch.command(2, &[])?;
    ensure!(ch.next()? == 0xaa00, "loader request rejected");
    ch.write(&(loader.len() as u32).to_le_bytes())?;
    ensure!(ch.next()? == 0xcccc, "loader length rejected");
    ch.write(loader)?;
    if boot == Boot::Port {
        ch.write(&[loader.iter().fold(0, |a, b| a ^ b)])?;
    }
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

/// The modem is in its ROM and waits for the first image.
pub fn waits(board: &Board) -> bool {
    match board.detect() {
        Some(p) if p.boot == Boot::Port => board.present(ROM),
        // The boot port comes with the first image. A modem that has it
        // already must start from its ROM again.
        Some(p) => !board.present(ROM) && flash::offered(p),
        None => false,
    }
}

/// Train the memory and keep a new result. The phone's own file stays as it
/// is: iOS may still use it.
fn tune(ch: &mut Channel, own: &[u8], kept: &Path) -> Result<()> {
    let last = private_file(kept, TRAINING).unwrap_or_default();
    let known = if last.is_empty() { own } else { &last };
    match train(ch, known) {
        Ok(Some(new)) => atomic(kept, &new, 0o600, None, true),
        Ok(None) => Ok(()),
        Err(e) => {
            // The next start goes back to the phone's own file.
            unlink(kept)?;
            Err(e)
        }
    }
}

pub fn boot(board: &Board) -> Result<()> {
    let profile = board.detect().context("unknown device")?;
    let (folder, ios) = folders(Path::new(STATE), &profile.folder());
    let inputs = bundle(&folder, &ios, profile)?;
    let deadline = now() + 100.0;
    let open = |patience| -> Result<Channel> {
        let file = board.open(ROM)?;
        file.try_lock()?;
        Ok(Channel {
            file,
            buffer: vec![],
            deadline,
            patience,
        })
    };
    match profile.boot {
        Boot::Port => {
            let mut ch = open(12.0)?;
            let mode = first_stage(&mut ch, &inputs.psi)?;
            second_stage(&mut ch, &inputs, profile.boot, mode)
        }
        Boot::Devlink => {
            ensure!(waits(board), "the modem does not wait for its first image");
            flash::send(profile, &inputs.psi)?;
            until(now() + 10.0, || Ok(board.present(ROM)))?;
            let mut ch = open(30.0)?;
            let kept = Path::new(STATE).join("memory-training.dat");
            tune(&mut ch, &inputs.training, &kept)?;
            // The driver has read the mode and keeps it to itself. The modem
            // of a phone that is sold wants a ticket.
            second_stage(&mut ch, &inputs, profile.boot, SECURE)
        }
    }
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
        // A large file may be read at once.
        let files = [("SYS_SW.elf".to_owned(), vec![0; 50 << 20])].into();
        assert!(request(&payload("SYS_SW.elf", 0, 50 << 20), &mut layout, &files).is_ok());
        assert!(request(&payload("SYS_SW.elf", 0, 51 << 20), &mut layout, &files).is_err());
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
        // A D211 bundle can contain an already extracted record.
        const RAW_PROV: &str = "\x30\x07\x04\x05plain";
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        mode(dir, 0o700)?;
        for name in NAMES.split_whitespace() {
            let data = match name {
                "bbcl" | "bbpc" => format!("combfdrdIMG4IM4P{name}"),
                "prov.der" => RAW_PROV.to_owned(),
                _ => name.to_owned(),
            };
            std::fs::write(dir.join(name), data)?;
            mode(&dir.join(name), 0o600)?;
        }
        let set = bundle(dir, dir, &profile)?;
        assert_eq!(set.files.len() + 3, NAMES.split_whitespace().count());
        assert_eq!(
            (&*set.psi, &*set.ebl),
            (&b"psi_ram.bin"[..], &b"ebl.bin"[..])
        );
        assert_eq!(set.ticket, b"bbticket.der");
        assert_eq!(&set.files["calib.nvm"][8..], b"combfdrdIMG4IM4Pbbcl");
        assert_eq!(&set.files["prov.der"][8..], RAW_PROV.as_bytes());
        assert_eq!(set.files["bbcfg.bin"], b"\x01\0\0\0\x09\0\0\0bbcfg.bin");
        assert_eq!(set.files["SYS_SW.elf"], b"SYS_SW.elf");
        // A file may be missing only if the profile says so.
        std::fs::remove_file(dir.join("bbpc"))?;
        std::fs::write(dir.join("mrc.dat"), [8; 0x400])?;
        mode(&dir.join("mrc.dat"), 0o600)?;
        assert!(bundle(dir, dir, &profile).is_err());
        let mut other = profile.clone();
        other.boot = Boot::Devlink;
        other.optional = vec!["bbpac.der".to_owned()];
        let set = bundle(dir, dir, &other)?;
        assert_eq!(set.files["bbpac.der"], b"\x01\0\0\0\0\0\0\0");
        assert_eq!((set.training.len(), set.files.len()), (0x400, 14));
        // The phone's own files stay private.
        mode(&dir.join("static.nvm"), 0o644)?;
        assert!(bundle(dir, dir, &other).is_err());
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
            patience: 2.0,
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
            training: vec![],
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
            second_stage(ch, &inputs(), Boot::Port, mode)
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

    /// A synthetic XMM7560 after its first image, from the notes in
    /// OrchardLinux/packages#97. Every transfer has to be exactly right.
    struct Loader {
        /// How the memory training ends, and the new result.
        training: (u32, usize),
        known: Vec<u8>,
    }
    impl Loader {
        fn run(self, start: impl FnOnce(&mut Channel) -> Result<()>) -> Result<()> {
            use std::os::{fd::OwnedFd, unix::net::UnixDatagram};
            let (host, modem) = UnixDatagram::pair()?;
            modem.set_read_timeout(Some(std::time::Duration::from_secs(2)))?;
            let mut ch = Channel {
                file: File::from(OwnedFd::from(host)),
                buffer: vec![],
                deadline: now() + 2.0,
                patience: 2.0,
            };
            let modem = std::thread::spawn(move || self.talk(&modem));
            let result = start(&mut ch);
            drop(ch);
            let modem = modem.join().unwrap();
            result.and(modem)
        }
        fn talk(&self, modem: &std::os::unix::net::UnixDatagram) -> Result<()> {
            let expect = |what: &str, wanted: &[u8]| -> Result<()> {
                let mut data = vec![0; 8192];
                let n = modem.recv(&mut data)?;
                ensure!(data[..n] == *wanted, "unexpected {what}: {:?}", &data[..n]);
                Ok(())
            };
            let head = [self.known.len() as u32, 0x20]
                .map(u32::to_le_bytes)
                .concat();
            let mut order = [&head[..], &self.known].concat();
            order[6] = order[0] ^ 0x20;
            order[7] = order[1];
            expect("training", &order)?;
            let (result, size) = self.training;
            let mut reply = [size as u32, 5, result].map(u32::to_le_bytes).concat();
            if result == 0 {
                reply.resize(12 + size, 0x77);
            }
            modem.send(&reply)?;
            if result > 1 || (result == 0 && !(0x400..=0x800).contains(&size)) {
                return Ok(());
            }
            expect("ticket request", b"\0\0\0\0\xee\0\xee\0")?;
            modem.send(&[9; 0x4c])?;
            expect("ticket", b"\x03\0\x04\x04\x04")?;
            // Longer entries than on the XMM7480.
            modem.send(&[&b"\xc1\x0e\0\0\x02\0\0\0"[..], &[7; 2 * 0x70]].concat())?;
            expect("end of the ticket", b"\xc1\x0e")?;
            expect("second image", b"\0\0\0\0\x02\0\x02\0")?;
            modem.send(b"\0\xaa")?;
            expect("length", b"\x02\0\0\0")?;
            modem.send(b"\xcc\xcc")?;
            expect("second image without a checksum", b"\x02\x03")?;
            modem.send(b"\0\xa5")?;
            modem.send(&wants_files())?;
            expect("start", &GETS_FILES[..24])?;
            expect("file", &GETS_FILES[24..28])?;
            expect("end", &GETS_FILES[28..])
        }
    }

    #[test]
    fn a_modem_that_trains_its_memory_first() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let kept = tmp.path().join("memory-training.dat");
        let own = vec![6; 0x400];
        let start = |ch: &mut Channel| {
            tune(ch, &own, &kept)?;
            second_stage(ch, &inputs(), Boot::Devlink, SECURE)
        };
        let try_it = |training, known: &[u8]| {
            let known = known.to_vec();
            Loader { training, known }.run(start)
        };
        // The phone's own result fits.
        try_it((1, 0), &own)?;
        assert!(!kept.exists());
        // It does not, and the modem sends a new one, to be used from then on.
        try_it((0, 0x800), &own)?;
        assert_eq!(private_file(&kept, TRAINING)?, [0x77; 0x800]);
        try_it((1, 0), &[0x77; 0x800])?;
        // A failure takes the service back to the phone's own.
        assert!(try_it((3, 0), &[0x77; 0x800]).is_err());
        assert!(!kept.exists());
        for wrong in [(0, 0x3ff), (0, 0x801), (2, 0), (9, 0)] {
            assert!(try_it(wrong, &own).is_err());
            assert!(!kept.exists());
        }
        Ok(())
    }

    #[test]
    fn prov_der_unwraps_img4_and_im4p_bbpv_only() -> Result<()> {
        let der = |tag: u8, val: &[u8]| -> Vec<u8> {
            let mut out = vec![tag];
            if val.len() < 0x80 {
                out.push(val.len() as u8);
            } else {
                let len = val.len();
                let mut len_bytes = Vec::new();
                let mut v = len;
                while v > 0 {
                    len_bytes.push((v & 0xff) as u8);
                    v >>= 8;
                }
                len_bytes.reverse();
                out.push(0x80 | len_bytes.len() as u8);
                out.extend_from_slice(&len_bytes);
            }
            out.extend_from_slice(val);
            out
        };
        // Raw DER (already unwrapped) passes straight through.
        let raw = der(0x30, &der(0x04, b"plain-prov"));
        assert_eq!(unwrap_prov(raw.clone())?, raw);

        // Bare IM4P ("bbpv") unwraps to its inner OCTET STRING.
        let payload = vec![0xab; 140];
        let mut im4p_body = Vec::new();
        im4p_body.extend_from_slice(&der(0x16, b"IM4P"));
        im4p_body.extend_from_slice(&der(0x16, b"bbpv"));
        im4p_body.extend_from_slice(&der(0x16, b""));
        im4p_body.extend_from_slice(&der(0x04, &payload));
        let im4p = der(0x30, &im4p_body);
        assert_eq!(unwrap_prov(im4p.clone())?, payload);

        // Full IMG4 container wrapping IM4P ("bbpv") unwraps cleanly too.
        let mut img4_body = Vec::new();
        img4_body.extend_from_slice(&der(0x16, b"IMG4"));
        img4_body.extend_from_slice(&im4p);
        let img4 = der(0x30, &img4_body);
        assert_eq!(unwrap_prov(img4.clone())?, payload);

        // A bad outer length must not turn a wrapper into a raw record.
        for wrapper in [&im4p, &img4] {
            let mut short = wrapper.clone();
            short.pop();
            assert!(unwrap_prov(short).is_err());
            let mut long = wrapper.clone();
            long.push(0);
            assert!(unwrap_prov(long).is_err());
        }

        // Wrong IM4P type fails.
        let mut wrong_body = Vec::new();
        wrong_body.extend_from_slice(&der(0x16, b"IM4P"));
        wrong_body.extend_from_slice(&der(0x16, b"bbcl"));
        wrong_body.extend_from_slice(&der(0x16, b""));
        wrong_body.extend_from_slice(&der(0x04, &payload));
        assert!(unwrap_prov(der(0x30, &wrong_body)).is_err());

        // Truncated IMG4 fails.
        let bad_img4 = der(0x30, &der(0x16, b"IMG4"));
        assert!(unwrap_prov(bad_img4).is_err());

        // Verify bundle() unwraps before prepending the 8-byte header.
        use std::os::unix::fs::PermissionsExt;
        let mode =
            |path: &Path, m| std::fs::set_permissions(path, std::fs::Permissions::from_mode(m));
        let profile = Path::new(env!("CARGO_MANIFEST_DIR")).join("devices/d101/modem.json");
        let profile = Profile::load(&profile, "apple,d101", false).unwrap();
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        mode(dir, 0o700)?;
        for name in [
            "bbticket.der",
            "psi_ram.bin",
            "ebl.bin",
            "SYS_SW.elf",
            "TDSFW.elf",
            "LTEFW.elf",
            "dynamic.nvm",
            "static.nvm",
            "bbcfg.bin",
            "bbcl",
            "bbpc",
            "prov.der",
        ] {
            let data = match name {
                "bbcl" | "bbpc" => format!("combfdrdIMG4IM4P{name}").into_bytes(),
                "prov.der" => {
                    let mut b = der(0x16, b"IMG4");
                    b.extend_from_slice(&im4p);
                    der(0x30, &b)
                }
                _ => name.as_bytes().to_vec(),
            };
            std::fs::write(dir.join(name), data)?;
            mode(&dir.join(name), 0o600)?;
        }
        let set = bundle(dir, dir, &profile)?;
        let expected_len = (payload.len() as u32).to_le_bytes();
        assert_eq!(&set.files["prov.der"][..4], &1u32.to_le_bytes());
        assert_eq!(&set.files["prov.der"][4..8], &expected_len);
        assert_eq!(&set.files["prov.der"][8..], &payload[..]);
        Ok(())
    }

    #[test]
    fn a_first_training_starts_from_nothing() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let kept = tmp.path().join("memory-training.dat");
        let start = |ch: &mut Channel| {
            tune(ch, &[], &kept)?;
            second_stage(ch, &inputs(), Boot::Devlink, SECURE)
        };
        let training = (0, 0x400);
        let known = vec![];
        Loader { training, known }.run(start)?;
        assert_eq!(private_file(&kept, TRAINING)?.len(), 0x400);
        Ok(())
    }
}
