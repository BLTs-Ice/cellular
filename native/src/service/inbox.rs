//! Received messages. Each part is a file until an app has taken it over.
use super::*;

impl Service {
    fn inbox(&self) -> PathBuf {
        self.storage.join("incoming-sms")
    }
    /// The names of the stored records, oldest first.
    pub(super) fn records(&self) -> Result<Vec<String>> {
        let mut names = vec![];
        let Ok(folder) = fs::read_dir(self.inbox()) else {
            return Ok(names);
        };
        for entry in folder {
            names.extend(entry?.file_name().into_string().ok().filter(|s| valid(s)));
        }
        names.sort_unstable_by_key(|name| (name.len(), name.clone()));
        Ok(names)
    }
    pub(super) fn inbox_command(&self, words: &[&str]) -> Result<Option<String>> {
        Ok(Some(match words {
            ["sms-list"] => serde_json::to_string(&self.records()?)?,
            ["sms-read", name] => {
                let data = fs::read(self.record(name)?).context(notice!("bad_record"))?;
                let v: Value = serde_json::from_slice(&data).context(notice!("bad_record"))?;
                v.to_string()
            }
            ["sms-ack", name] => {
                unlink(self.record(name)?)?;
                name.to_string()
            }
            _ => return Ok(None),
        }))
    }
    fn record(&self, name: &str) -> Result<PathBuf> {
        ensure!(valid(name), notice!("bad_record"));
        let folder = self.inbox();
        if let Ok(metadata) = folder.symlink_metadata() {
            ensure!(metadata.is_dir(), notice!("bad_record"));
        }
        Ok(folder.join(name))
    }
}
/// Never a path. The names are times in nanoseconds.
fn valid(name: &str) -> bool {
    name.strip_suffix(".json")
        .is_some_and(|s| (1..=24).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()))
}
