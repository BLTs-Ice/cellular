//! The first image of a modem whose driver takes it through devlink. The
//! kernel reads such an image from a firmware file. The package has a link
//! there, to a file that exists only for that moment.
use crate::sys::{atomic, run, unlink};
use anyhow::{Context, Result};
use cellular::board::Profile;
use std::path::Path;

const DEVLINK: &str = "/usr/sbin/devlink";
/// The link in /usr/lib/firmware, and the file it leads to. See dev/stage.rs.
const LINK: &str = "cellular/first-image.bin";
const FILE: &str = "/run/cellular/first-image.bin";

/// The image behind the header that iosm wants, `struct iosm_devlink_image`.
fn wrap(psi: &[u8]) -> Vec<u8> {
    let mut data = b"IOSM_DEVLINK_HEADER\0PSI\0".to_vec();
    data.resize(64, 0);
    data.extend_from_slice(psi);
    data
}

/// The driver offers devlink from the modem's ROM until its firmware runs.
pub fn offered(profile: &Profile) -> bool {
    run(&[DEVLINK, "dev", "show", &profile.handle()], 5).is_ok()
}

pub fn send(profile: &Profile, psi: &[u8]) -> Result<()> {
    let file = Path::new(FILE);
    atomic(file, &wrap(psi), 0o600, None, false)?;
    let result = run(
        &[DEVLINK, "dev", "flash", &profile.handle(), "file", LINK],
        60,
    );
    unlink(file)?;
    result.context("the driver did not take the first image")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_driver_finds_its_header_and_the_whole_image() {
        let data = wrap(b"image");
        assert_eq!(data.len(), 64 + 5);
        assert_eq!(&data[..24], b"IOSM_DEVLINK_HEADER\0PSI\0");
        assert!(data[24..64].iter().all(|&b| b == 0));
        assert_eq!(&data[64..], b"image");
    }
}
