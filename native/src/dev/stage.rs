//! Install a prebuilt provider into an image staging tree, without enabling it.
use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, DirBuilder, Permissions},
    io::ErrorKind,
    os::unix::fs::{symlink, DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
};

const LIBRARIES: [&str; 8] = [
    "out/voice/libvo-amrwbenc.so.0",
    "out/voice/libcellular-ims.so",
    "out/voice/cellular-ims-media",
    "out/voice/cellular-voice",
    "out/ike/charon",
    "out/ike/lib/libcharon.so.0",
    "out/ike/lib/libsimaka.so.0",
    "out/ike/lib/libstrongswan.so.0",
];
const LICENSES: [&str; 11] = [
    "LICENSE",
    "LICENSE.ike",
    "LICENSE.numbering",
    "LICENSE.phone",
    "out/voice/COPYING",
    "out/voice/COPYING.amrwb",
    "out/voice/NOTICE.amrwb",
    "out/voice/imsd.commit",
    "out/ike/COPYING",
    "packaging/sources.sha256",
    "packaging/voice.sha256",
];

fn directories(path: &Path) -> Result<()> {
    Ok(DirBuilder::new().mode(0o755).recursive(true).create(path)?)
}

fn copy(source: &Path, target: &Path, mode: u32) -> Result<()> {
    ensure!(
        fs::symlink_metadata(source).is_ok_and(|m| m.is_file()) && !target.is_symlink(),
        "invalid input or destination: {}",
        source.display()
    );
    directories(target.parent().context("invalid destination")?)?;
    fs::copy(source, target)?;
    Ok(fs::set_permissions(target, Permissions::from_mode(mode))?)
}

fn files(folder: &Path, found: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(folder)? {
        let path = entry?.path();
        if path.is_dir() {
            files(&path, found)?;
        } else {
            found.push(path);
        }
    }
    Ok(())
}

/// Resolve a destination that may not exist yet, following any existing links.
fn resolve(path: &Path) -> Result<PathBuf> {
    match path.canonicalize() {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let name = path.file_name().context("invalid destination")?;
            let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
            Ok(resolve(parent.unwrap_or(Path::new(".")))?.join(name))
        }
        other => Ok(other?),
    }
}

pub fn run(top: &Path, dest: &Path) -> Result<()> {
    let dest = resolve(dest)?;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    ensure!(
        dest != Path::new("/usr") && Some(&dest) != home.as_ref() && !top.starts_with(&dest),
        "choose an image staging directory"
    );
    for node in [
        "usr",
        "usr/lib",
        "usr/bin",
        "usr/lib/firmware",
        "usr/lib/firmware/cellular",
        "usr/lib/systemd",
        "usr/lib/systemd/system",
        "usr/lib/systemd/system-sleep",
        "usr/lib/udev",
        "usr/lib/udev/rules.d",
        "usr/share",
        "usr/share/licenses",
        "usr/share/licenses/cellular",
    ] {
        ensure!(
            !dest.join(node).is_symlink(),
            "refusing redirected destination"
        );
    }
    let lib = dest.join("usr/lib/cellular");
    directories(lib.parent().unwrap())?;
    // Refuse to mix with an earlier staging run.
    DirBuilder::new()
        .mode(0o755)
        .create(&lib)
        .with_context(|| format!("cannot create {}", lib.display()))?;
    for entry in fs::read_dir(top.join("devices"))? {
        let name = Path::new("devices")
            .join(entry?.file_name())
            .join("modem.json");
        if top.join(&name).exists() {
            copy(&top.join(&name), &lib.join(&name), 0o644)?;
        }
    }
    let binaries = top.join("out/target/release");
    copy(&binaries.join("cellulard"), &lib.join("cellulard"), 0o755)?;
    for name in LIBRARIES {
        copy(&top.join(name), &lib.join(name), 0o755)?;
    }
    let licenses = dest.join("usr/share/licenses/cellular");
    for name in LICENSES {
        copy(&top.join(name), &licenses.join(name), 0o644)?;
    }
    copy(
        &binaries.join("cellular"),
        &dest.join("usr/bin/cellular"),
        0o755,
    )?;
    copy(
        &binaries.join("cellular-mbim"),
        &dest.join("usr/bin/cellular-mbim"),
        0o755,
    )?;
    for name in ["cellular.service", "cellular-mbim.service"] {
        copy(
            &top.join("packaging").join(name),
            &dest.join("usr/lib/systemd/system").join(name),
            0o644,
        )?;
    }
    copy(
        &top.join("packaging/cellular.rules"),
        &dest.join("usr/lib/udev/rules.d/78-cellular.rules"),
        0o644,
    )?;
    copy(
        &top.join("packaging/sleep"),
        &dest.join("usr/lib/systemd/system-sleep/cellular"),
        0o755,
    )?;
    // The kernel reads some modems' first image here. The service writes the
    // file for that moment only. See firmware/flash.rs.
    let link = dest.join("usr/lib/firmware/cellular/first-image.bin");
    directories(link.parent().unwrap())?;
    symlink("/run/cellular/first-image.bin", link)?;
    let mut staged = Vec::new();
    files(&lib, &mut staged)?;
    staged.sort();
    let mut sums = String::new();
    for path in &staged {
        let digest = hex::encode(Sha256::digest(fs::read(path)?));
        sums += &format!("{digest}  {}\n", path.strip_prefix(&lib)?.display());
    }
    let manifest = lib.join("SHA256SUMS");
    fs::write(&manifest, sums)?;
    fs::set_permissions(&manifest, Permissions::from_mode(0o644))?;
    println!(
        "Staged {} provider files. No service was started.",
        staged.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsafe_destinations_are_refused() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let top = tmp.path().canonicalize()?.join("checkout");
        fs::create_dir(&top)?;
        for dest in [
            Path::new("/"),
            Path::new("/usr"),
            &top,
            top.parent().unwrap(),
        ] {
            let e = run(&top, dest).unwrap_err();
            assert!(e.to_string().contains("staging directory"), "{e}");
        }
        let dest = tmp.path().join("image");
        fs::create_dir(&dest)?;
        std::os::unix::fs::symlink("/nonexistent", dest.join("usr"))?;
        let e = run(&top, &dest).unwrap_err();
        assert!(e.to_string().contains("redirected"), "{e}");
        Ok(())
    }
}
