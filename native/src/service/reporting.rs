//! Gate only the periodic signal-strength report on a blank D211 panel.
//! ARI subscriptions, registration, paging, call and SMS handling stay live.
use super::*;

#[derive(Default)]
pub(super) struct Reporting {
    panel: Option<PathBuf>,
    paused: bool,
    next: f64,
}

// Ambiguous, missing or unreadable panel state keeps the normal behavior.
fn panel(root: &Path) -> Option<PathBuf> {
    let mut devices = fs::read_dir(root).ok()?;
    let panel = devices.next()?.ok()?.path();
    devices.next().is_none().then_some(panel)
}
fn dark(p: &Path) -> bool {
    fs::read_to_string(p.join("bl_power")).is_ok_and(|v| v.trim() == "4")
        && fs::read_to_string(p.join("brightness")).is_ok_and(|v| v.trim() == "0")
}

// IBINetSetRadioSignalReporting is a one-way setting. A successful write
// records the request only. There is no synchronous reply to wait for.
fn request(port: &mut Port, enabled: bool) -> Result<()> {
    port.send((9, 258), ints(&[(1, 0), (2, u32::from(enabled))]), None)?;
    Ok(())
}

impl Reporting {
    pub(super) fn begin(port: &mut Port, board: &Board) -> Result<Self> {
        request(port, true)?;
        let panel = board
            .detect()
            .filter(|p| p.compatible == "apple,d211")
            .and_then(|_| panel(Path::new("/sys/class/backlight")));
        Ok(Self {
            panel,
            ..Self::default()
        })
    }

    fn change(&mut self, port: &mut Port, pause: bool) -> Result<()> {
        if pause != self.paused {
            request(port, !pause)?;
            self.paused = pause;
        }
        Ok(())
    }

    pub(super) fn update(&mut self, port: &mut Port, t: f64) {
        let Some(p) = self.panel.as_deref() else {
            return;
        };
        if t < self.next {
            return;
        }
        // Piggyback on the existing event loop. No alarm or wake source.
        let pause = dark(p);
        self.next = t + 1.;
        if self.change(port, pause).is_err() && pause {
            // Reporting is optional. A failed write must never detach a
            // working service or cause a tight retry loop on a busy port.
            self.next = t + 15.;
        }
    }
}

impl Service {
    pub(super) fn resume_reports(&mut self) {
        if let Some(port) = self.port.as_mut() {
            let _ = self.radio.reports.change(port, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::OwnedFd;
    fn pair() -> Result<(Port, Port)> {
        let (a, b) = UnixStream::pair()?;
        Ok((
            Port::new(File::from(OwnedFd::from(a)))?,
            Port::new(File::from(OwnedFd::from(b)))?,
        ))
    }
    fn expect(peer: &mut Port, enabled: bool) -> Result<()> {
        let f = peer.read(now() + 0.5)?;
        assert_eq!(f.key, (9, 258));
        assert_eq!(f.fields, ints(&[(1, 0), (2, u32::from(enabled))]));
        Ok(())
    }
    fn empty(peer: &Port) -> Result<()> {
        assert!(!peer.buffered() && poll(&[peer.file.as_raw_fd()], 0.01)?.is_empty());
        Ok(())
    }
    #[test]
    fn only_blank_and_zero_brightness_quiet_the_reports() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let p = tmp.path().join("panel");
        assert!(panel(tmp.path()).is_none());
        fs::create_dir(&p)?;
        assert_eq!(panel(tmp.path()), Some(p.clone()));
        fs::create_dir(tmp.path().join("second"))?;
        assert!(panel(tmp.path()).is_none());
        for (power, brightness, expected) in [
            ("4\n", "0\n", true),
            ("0", "0", false),
            ("4", "1", false),
            ("3", "0", false),
            ("-1", "0", false),
            ("4", "", false),
            ("?", "0", false),
        ] {
            fs::write(p.join("bl_power"), power)?;
            fs::write(p.join("brightness"), brightness)?;
            assert_eq!(dark(&p), expected);
        }
        Ok(())
    }
    #[test]
    fn one_message_per_transition_restore_on_error_and_stop() -> Result<()> {
        let (mut port, mut peer) = pair()?;
        let tmp = tempfile::tempdir()?;
        let p = tmp.path();
        let mut report = Reporting {
            panel: Some(p.to_path_buf()),
            ..Reporting::default()
        };
        request(&mut port, true)?;
        expect(&mut peer, true)?;
        report.update(&mut port, 2.);
        fs::write(p.join("bl_power"), "4\n")?;
        fs::write(p.join("brightness"), "0\n")?;
        report.update(&mut port, 2.5);
        empty(&peer)?;
        report.update(&mut port, 3.);
        expect(&mut peer, false)?;
        for t in 4..200 {
            report.update(&mut port, t as f64);
        }
        empty(&peer)?;
        fs::write(p.join("bl_power"), "0\n")?;
        report.update(&mut port, 200.);
        expect(&mut peer, true)?;
        fs::write(p.join("bl_power"), "4\n")?;
        report.update(&mut port, 201.);
        expect(&mut peer, false)?;
        fs::remove_file(p.join("bl_power"))?;
        report.update(&mut port, 202.);
        expect(&mut peer, true)?;
        fs::write(p.join("bl_power"), "4\n")?;
        report.update(&mut port, 203.);
        expect(&mut peer, false)?;
        report.change(&mut port, false)?;
        report.change(&mut port, false)?;
        expect(&mut peer, true)?;
        empty(&peer)?;
        for key in [
            (9, 772),
            (2, 772),
            (2, 774),
            (2, 775),
            (2, 783),
            (4, 769),
            (7, 769),
        ] {
            assert!(INDICATIONS.contains(&key));
        }
        Ok(())
    }
    #[test]
    fn no_other_board_changes_and_failed_write_does_not_latch() -> Result<()> {
        let (mut port, mut peer) = pair()?;
        let tmp = tempfile::tempdir()?;
        let b = Board::system(tmp.path().to_path_buf());
        let mut report = Reporting::begin(&mut port, &b)?;
        expect(&mut peer, true)?;
        assert!(report.panel.is_none());
        report.update(&mut port, 10.);
        empty(&peer)?;
        drop(peer);
        assert!(report.change(&mut port, true).is_err());
        assert!(!report.paused);
        Ok(())
    }
}
