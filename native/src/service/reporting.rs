//! Rest the periodic signal-strength report while the screen is dark.
//! ARI subscriptions, registration, paging, call and SMS handling stay live.
use super::*;

#[derive(Default)]
pub(super) struct Reporting {
    paused: bool,
    next: f64,
}

// IBINetSetRadioSignalReporting is a one-way setting. A successful write
// records the request only. There is no synchronous reply to wait for.
fn request(port: &mut Port, enabled: bool) -> Result<()> {
    port.send((9, 258), ints(&[(1, 0), (2, u32::from(enabled))]), None)?;
    Ok(())
}

impl Reporting {
    pub(super) fn begin(port: &mut Port) -> Result<Self> {
        request(port, true)?;
        Ok(Self::default())
    }

    fn change(&mut self, port: &mut Port, pause: bool) -> Result<()> {
        if pause != self.paused {
            request(port, !pause)?;
            self.paused = pause;
        }
        Ok(())
    }

    pub(super) fn update(&mut self, port: &mut Port, t: f64, dark: impl FnOnce() -> bool) {
        if t < self.next {
            return;
        }
        // Piggyback on the existing event loop. No alarm or wake source.
        let pause = dark();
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
    fn one_message_per_transition_and_restore_on_stop() -> Result<()> {
        let (mut port, mut peer) = pair()?;
        let mut report = Reporting::begin(&mut port)?;
        expect(&mut peer, true)?;
        report.update(&mut port, 2., || false);
        // Looks at the screen once per second only.
        report.update(&mut port, 2.5, || unreachable!());
        empty(&peer)?;
        report.update(&mut port, 3., || true);
        expect(&mut peer, false)?;
        for t in 4..200 {
            report.update(&mut port, t as f64, || true);
        }
        empty(&peer)?;
        report.update(&mut port, 200., || false);
        expect(&mut peer, true)?;
        report.update(&mut port, 201., || true);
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
    fn a_failed_write_does_not_latch() -> Result<()> {
        let (mut port, peer) = pair()?;
        let mut report = Reporting::begin(&mut port)?;
        drop(peer);
        report.update(&mut port, 10., || true);
        assert!(!report.paused);
        // Tries again after 15 seconds, not with every turn of the loop.
        report.update(&mut port, 24.9, || unreachable!());
        report.update(&mut port, 25., || true);
        assert!(!report.paused);
        Ok(())
    }
}
