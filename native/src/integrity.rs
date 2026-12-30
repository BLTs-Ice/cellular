//! Verify the complete installed provider before starting the owner or
//! loading a plugin. A non-root --check can verify an uninstalled staging tree.
use anyhow::{ensure, Result};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, fs, os::unix::fs::MetadataExt, path::Path};

const REQUIRED: &[&str] = &[
    "cellulard",
    "devices/d101/modem.json",
    "devices/d111/modem.json",
    "devices/d201/modem.json",
    "devices/d211/modem.json",
    "devices/d221/modem.json",
    "devices/d321/modem.json",
    "devices/d331/modem.json",
    "devices/d331p/modem.json",
    "devices/n841/modem.json",
    "out/voice/cellular-ims-media",
    "out/voice/cellular-voice",
    "out/voice/libcellular-ims.so",
    "out/voice/libvo-amrwbenc.so.0",
    "out/ike/charon",
    "out/ike/lib/libcharon.so.0",
    "out/ike/lib/libstrongswan.so.0",
    "out/ike/lib/libsimaka.so.0",
];

fn collect(root: &Path, path: &Path, uid: u32, files: &mut BTreeSet<String>) -> Result<()> {
    let st = path.symlink_metadata()?;
    ensure!(
        st.uid() == uid && st.mode() & 0o022 == 0,
        "unsafe provider file"
    );
    if st.is_dir() {
        ensure!(
            path.strip_prefix(root)?.components().count() < 6,
            "unexpected directory"
        );
        for entry in fs::read_dir(path)? {
            collect(root, &entry?.path(), uid, files)?;
        }
    } else {
        ensure!(
            st.is_file() && st.len() <= 64 * 1024 * 1024,
            "unexpected provider file"
        );
        let relative = path
            .strip_prefix(root)?
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("invalid path"))?;
        ensure!(
            relative
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"./-_".contains(&b)),
            "invalid path"
        );
        files.insert(relative.into());
    }
    Ok(())
}
pub fn check(root: &Path, uid: u32) -> Result<()> {
    let mut files = BTreeSet::new();
    collect(root, root, uid, &mut files)?;
    ensure!(
        files.remove("SHA256SUMS") && REQUIRED.iter().all(|&k| files.contains(k)),
        "missing provider file"
    );
    for line in fs::read_to_string(root.join("SHA256SUMS"))?.lines() {
        let (digest, file) = line
            .split_once("  ")
            .ok_or_else(|| anyhow::anyhow!("invalid manifest"))?;
        // Membership also excludes traversal, duplicate names, absolute paths,
        // special files and symlinks before joining the untrusted string.
        ensure!(
            files.remove(file) && digest.len() == 64,
            "invalid provider entry"
        );
        ensure!(
            hex::encode(Sha256::digest(fs::read(root.join(file))?)) == digest,
            "provider hash mismatch"
        );
    }
    ensure!(files.is_empty(), "unlisted provider file");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    #[test]
    fn hashes_ownership_and_closed_set() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let uid = root.metadata().unwrap().uid();
        let mut manifest = String::new();
        for path in REQUIRED {
            let p = root.join(path);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, path.as_bytes()).unwrap();
            manifest.push_str(&format!(
                "{}  {path}\n",
                hex::encode(Sha256::digest(path.as_bytes()))
            ));
        }
        fs::write(root.join("SHA256SUMS"), &manifest).unwrap();
        check(root, uid).unwrap();
        assert!(check(root, uid.wrapping_add(1)).is_err());
        let extra = root.join("extra");
        symlink("cellulard", &extra).unwrap();
        assert!(check(root, uid).is_err());
        fs::remove_file(&extra).unwrap();
        fs::write(&extra, "").unwrap();
        assert!(check(root, uid).is_err());
        fs::remove_file(extra).unwrap();
        fs::write(root.join("SHA256SUMS"), format!("{manifest}{manifest}")).unwrap();
        assert!(check(root, uid).is_err());
        fs::write(root.join("SHA256SUMS"), manifest).unwrap();
        fs::set_permissions(root.join("devices"), fs::Permissions::from_mode(0o777)).unwrap();
        assert!(check(root, uid).is_err());
        fs::set_permissions(root.join("devices"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(root.join("cellulard"), b"x").unwrap();
        assert!(check(root, uid).is_err());
    }
}
