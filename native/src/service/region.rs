//! Signed PRI/GRI updates use the original request's transaction ID for
//! every filer chunk. The card's report, not a successful write, confirms it.
use super::*;

const REGIONS: &str = "global_setting_B.gri";

/// The owner's copy in the state folder goes before the installed one.
fn settings_folder(storage: &Path, installed: &Path) -> Option<PathBuf> {
    [storage.join("default-bundle"), installed.into()]
        .into_iter()
        .find(|dir| dir.join(REGIONS).is_file())
}

impl Service {
    fn region_settings(&self) -> Option<PathBuf> {
        let profile = self.board.profile().filter(|p| p.pri.is_some())?;
        settings_folder(&self.storage, &profile.settings_folder())
    }
    fn bundle(&mut self, file: &str, signatures: &str) -> Result<u32> {
        let dir = self.region_settings().context("missing modem settings")?;
        // Public files. The modem checks their signatures.
        let data = public_file(&dir.join(file), 8 * 1024 * 1024)?;
        let raw = public_file(&dir.join("signatures").join(signatures), 1024 * 1024)?;
        let plist = plist::Value::from_reader(std::io::Cursor::new(raw))?;
        let sig = plist
            .as_dictionary()
            .and_then(|d| d.get(&format!("{file}2")))
            .and_then(plist::Value::as_data)
            .context("missing bundle signature")?;
        ensure!(
            !sig.is_empty() && sig.len() < 16384,
            "invalid bundle signature"
        );
        let reply = self.request(
            (33, 258),
            vec![
                int(1, 0),
                int(3, data.len() as u32),
                field(4, (sig.len() as u16).to_le_bytes()),
                field(5, sig),
                field(6, b"Default\0".to_vec()),
                int(7, 0),
            ],
            15.,
        )?;
        let result = reply.require(3)?;
        if !matches!(result, 0 | 7) {
            return Ok(result);
        }
        self.radio.pri_status = None;
        let trx = reply.trx;
        let end = now() + 120.;
        for part in data.chunks(3072) {
            let mut bytes = part.to_vec();
            bytes.resize(3072, 0);
            let fields = vec![tv(1, (part.len() as u32).to_le_bytes(), 0), tv(2, bytes, 0)];
            loop {
                match self.port()?.send((62, 261), fields.clone(), Some(trx)) {
                    Err(e)
                        if e.downcast_ref::<std::io::Error>()
                            .is_some_and(|io| io.kind() == std::io::ErrorKind::WouldBlock)
                            && now() < end =>
                    {
                        nap(0.02)
                    }
                    result => {
                        result?;
                        break;
                    }
                }
            }
            if data.len() <= 3072 {
                let deadline = now() + 60.;
                loop {
                    let f = self.receive(deadline)?;
                    if matches_reply(&f, (62, 261), trx)? {
                        ensure!(f.require(1)? == 0, "filer rejected");
                        break;
                    }
                }
            }
            nap(0.02);
        }
        self.until(if data.len() > 3072 { 150. } else { 30. }, |s| {
            s.radio.pri_status.is_some()
        })?;
        self.radio.pri_status.context("region update unconfirmed")
    }

    fn load_region(&mut self) -> Result<()> {
        let profile = self.board.detect().context("missing board profile")?;
        let name = profile.pri.clone().context("no settings for this board")?;
        let pri = self.bundle(&format!("{name}.der.pri"), &format!("{name}.plist"))?;
        ensure!(matches!(pri, 0 | 7 | 14..=16), "PRI unavailable");
        let gri = self.bundle(REGIONS, "common.plist")?;
        ensure!(matches!(gri, 0 | 7 | 14..=16), "GRI unavailable");
        self.request((1, 268), vec![tv(1, 2u32.to_le_bytes(), 0)], 15.)?;
        nap(2.);
        let activated = self.activate();
        settings(self, false);
        // Return to normal even if activation failed in airplane mode.
        self.request((1, 268), vec![tv(1, 1u32.to_le_bytes(), 0)], 15.)?;
        nap(2.);
        self.state["activation"] = json!(activated?);
        self.request((7, 280), ints(&[(1, 0), (3, 0)]), 15.)?;
        self.radio.poll = 0.;
        Ok(())
    }

    pub(super) fn check_region(&mut self) -> Result<()> {
        if self.port.is_none()
            || self.region_tries >= 3
            || now() < self.region_at
            || self.data.starting.is_some()
            || self.data.closing()
            || self.occupied()
            || self.ims.access.is_some()
        {
            return Ok(());
        }
        if self.radio.loaded.is_none() && !self.radio.probed {
            self.radio.probed = true;
            if prepare::known(self.ask((63, 263), vec![tv(1, [1], 0)]))? {
                self.until(3., |s| matches!(s.radio.activation, Some(0 | 1)))?;
            }
        }
        if self.radio.loaded == Some(false) {
            self.region_tries += 1;
            self.region_at = now() + 1800.;
            if self.region_settings().is_some() {
                self.busy("loading_region")?;
                let result = self.load_region();
                self.busy("")?;
                result?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn settings_come_from_the_owner_or_the_installation() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let storage = tmp.path().join("state");
        let installed = tmp.path().join("ice17-default");
        let own = storage.join("default-bundle");
        for dir in [&installed, &own] {
            fs::create_dir_all(dir)?;
        }
        assert_eq!(settings_folder(&storage, &installed), None);
        fs::write(installed.join(REGIONS), [1])?;
        assert_eq!(settings_folder(&storage, &installed), Some(installed));
        fs::write(own.join(REGIONS), [1])?;
        assert_eq!(settings_folder(&storage, &own), Some(own));
        Ok(())
    }

    #[test]
    fn settings_may_be_read_but_not_changed_by_others() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join(REGIONS);
        fs::write(&file, [1])?;
        for (mode, public, private) in [
            (0o600, true, true),
            (0o644, true, false),
            (0o664, false, false),
        ] {
            fs::set_permissions(&file, fs::Permissions::from_mode(mode))?;
            assert_eq!(public_file(&file, 1).is_ok(), public);
            assert_eq!(private_file(&file, 1).is_ok(), private);
        }
        Ok(())
    }
}
