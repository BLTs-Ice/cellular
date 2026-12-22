//! Build and check helpers for this repository. Never installed on a phone.
mod ike;
mod kernel;
mod measure;
mod stage;

use anyhow::{bail, Result};
use std::path::Path;

const USAGE: &str = "Usage: cellular-dev COMMAND
  check-kernel [LINUX_REPO]             check the archived kernel patches
  stage PACKAGE_ROOT                    install the build into a staging tree
  adapt-ike STRONGSWAN_SOURCE           patch the pinned strongSwan source
  measure idle|usb SECONDS INTERVAL     sample CPU, memory and battery counters";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    // The helper runs from the checkout that built it, except for `measure`.
    let top = Path::new(env!("CARGO_MANIFEST_DIR"));
    match args[..] {
        ["check-kernel"] => kernel::run(&top.join("kernel"), None),
        ["check-kernel", linux] => kernel::run(&top.join("kernel"), Some(Path::new(linux))),
        ["stage", dest] => stage::run(top, Path::new(dest)),
        ["adapt-ike", source] => ike::adapt(&top.join("native"), Path::new(source)),
        ["measure", mode, seconds, interval] => measure::run(mode, seconds, interval),
        _ => bail!("{USAGE}"),
    }
}
