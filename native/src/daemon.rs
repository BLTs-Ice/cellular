//! Single owner of the Intel modem and its IMS sessions.
mod alphabet;
mod apn;
mod ari;
mod carrier;
mod firmware;
mod integrity;
mod network;
mod notice;
mod packet;
mod prepare;
mod service;
mod settings;
mod sim_pin;
mod sms;
mod sys;
mod telephony;

use anyhow::{bail, ensure, Context, Result};
use cellular::{board::Board, PACKAGE};
use std::{env, path::Path, process::ExitCode};

fn run() -> Result<u8> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    ensure!(args.len() <= 1, "usage: cellulard [--check]");
    let mode = match args.first() {
        None => "",
        Some(v) => v.to_str().context("invalid option")?,
    };
    // SAFETY: called once at process entry before creating any threads.
    let uid = unsafe {
        libc::umask(0o077);
        ensure!(
            libc::setrlimit(
                libc::RLIMIT_CORE,
                &libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0
                }
            ) == 0,
            "core limit"
        );
        libc::geteuid()
    };
    let exe = env::current_exe()?;
    let pkg = exe.parent().context("invalid provider directory")?;
    ensure!(
        mode == "--check" || (uid == 0 && pkg == Path::new(PACKAGE)),
        "privileged installed command required"
    );
    integrity::check(pkg, uid)?;
    let board = Board::system(pkg.to_owned());
    if mode.is_empty() && board.detect().is_none() && board.power_slot(true).unwrap_or(false) {
        let end = sys::now() + 5.0;
        while board.detect().is_none() && sys::now() < end {
            sys::nap(0.1);
        }
    }
    if mode.is_empty() && board.detect().is_none() {
        // Not a failure. systemd would start the service again and again.
        eprintln!("cellular: no supported modem on this device");
        return Ok(0);
    }
    match mode {
        "--probe-link" => return network::probe(),
        "--prepare" | "--restart" => prepare::prepare(&board, mode == "--restart")?,
        "--ims" => service::ims::run_worker()?,
        "" | "--check" => {
            let library = service::ims::check_library(pkg);
            let supported = library.is_ok()
                && board.detect().is_some_and(|b| b.voice)
                && Path::new("/proc/net/xfrm_stat").is_file();
            if mode == "--check" {
                library?;
                println!("Provider verified. IMS available: {supported}");
            } else {
                service::serve(board, supported)?;
            }
        }
        _ => bail!("usage: cellulard [--check]"),
    }
    Ok(0)
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            match std::env::args_os()
                .nth(1)
                .as_deref()
                .and_then(|s| s.to_str())
            {
                Some("--check") => eprintln!("Provider verification failed: {e}"),
                // Only fixed texts and system errors. No modem data.
                Some("--prepare" | "--restart") => {
                    eprintln!("cellular: modem not prepared: {e:#}");
                }
                _ => eprintln!("Cellular service unavailable"),
            }
            ExitCode::FAILURE
        }
    }
}
