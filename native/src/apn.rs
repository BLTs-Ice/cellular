//! Resolve only the Internet APN for the current SIM. Never probe a list of
//! bearers, route an IMS or MMS context, or read provider credentials into logs.
use crate::{carrier::Plmn, sys::private_json};
use anyhow::{ensure, Context, Result};
use quick_xml::{events::Event, Reader};
use std::{collections::BTreeMap, fs, path::Path};

const DATABASE: &str = "/usr/share/mobile-broadband-provider-info/apns-conf.xml";
const OVERRIDES: &str = "/etc/cellular/apns.json";

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Apn {
    name: String,
    home: Option<Plmn>,
}

impl Apn {
    pub fn for_home(home: Plmn) -> Result<Self> {
        let path = Path::new(OVERRIDES);
        if path.try_exists()? {
            let overrides = private_json(path)?;
            let names = overrides.as_object().context("invalid APN configuration")?;
            if let Some(value) = names.get(&home.key()) {
                let mut apn = Self::parse(value.as_str().context("invalid APN override")?)?;
                apn.home = Some(home);
                return Ok(apn);
            }
        }
        let db = fs::read(DATABASE)?;
        Self::from_database(home, &db)
    }

    // APN network identifier, without the zero terminating the ARI field.
    pub fn parse(name: &str) -> Result<Self> {
        let name = name.to_ascii_lowercase();
        ensure!(
            name.len() <= 100
                && name.split('.').all(|label| {
                    (1..=63).contains(&label.len())
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
                        && !matches!(label, "ims" | "sos" | "mms" | "emergency")
                }),
            "invalid data APN"
        );
        Ok(Self { name, home: None })
    }

    pub(crate) fn from_database(home: Plmn, data: &[u8]) -> Result<Self> {
        let key = home.key();
        let (mcc, mnc) = key.split_once('-').unwrap();
        let mut reader = Reader::from_reader(data);
        let mut candidates = BTreeMap::new();
        let mut root = false;
        loop {
            match reader.read_event()? {
                Event::Start(node) if !root && node.name().as_ref() == "apns" => root = true,
                Event::Empty(node) if root && node.name().as_ref() == "apn" => {
                    let mut values = BTreeMap::new();
                    for attr in node.attributes() {
                        let attr = attr?;
                        values.insert(attr.key.into_inner(), attr.value);
                    }
                    let get = |name: &str| values.get(name).map_or("", |s| s.as_ref());
                    if get("mcc") != mcc || get("mnc") != mnc {
                        continue;
                    }
                    // MCC/MNC alone cannot identify an MVNO or enable a
                    // disabled or user-restricted profile.
                    if !get("mvno_type").is_empty()
                        || !get("mvno_match_data").is_empty()
                        || !matches!(get("carrier_enabled"), "" | "true" | "1")
                        || !matches!(get("user_visible"), "" | "true" | "1")
                    {
                        continue;
                    }
                    let types = get("type").split(',').map(str::trim);
                    if !types.clone().any(|t| t == "default")
                        || !types
                            .clone()
                            .all(|t| matches!(t, "default" | "supl" | "hipri"))
                    {
                        continue;
                    }
                    let name = Self::parse(get("apn"))?;
                    let needs_auth = !get("user").is_empty() || !get("password").is_empty();
                    let auth = candidates.entry(name.name).or_insert(false);
                    *auth |= needs_auth;
                }
                Event::End(node) if root && node.name().as_ref() == "apns" => break,
                Event::Decl(_) | Event::Text(_) | Event::Comment(_) => {}
                _ => anyhow::bail!("invalid APN database"),
            }
        }
        // Many providers list the general Internet bearer alongside legacy
        // or plan-specific alternatives. Never guess among custom APNs.
        let (name, auth) = if let Some(pair) = candidates.get_key_value("internet") {
            pair
        } else {
            ensure!(
                candidates.len() < 2,
                "{} in the provider list, none of them \"internet\"",
                candidates.len()
            );
            candidates
                .first_key_value()
                .context("none in the provider list")?
        };
        ensure!(!auth, "the one in the provider list needs a password");
        Ok(Self {
            name: name.clone(),
            home: Some(home),
        })
    }

    /// Say in the log why this SIM has no APN. The reasons above name none.
    pub fn missing(home: Plmn, why: &anyhow::Error) {
        eprintln!(
            "cellular: no data APN for {}: {why}. Set it in {OVERRIDES}",
            home.key()
        );
    }

    pub fn field(&self) -> Vec<u8> {
        let mut bytes = self.name.as_bytes().to_vec();
        bytes.push(0);
        bytes
    }

    pub fn matches(&self, raw: &[u8]) -> bool {
        if raw.len() > 101 {
            return false;
        }
        let nul = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        if !raw[nul..].iter().all(|&b| b == 0) {
            return false;
        }
        let Ok(s) = std::str::from_utf8(&raw[..nul]) else {
            return false;
        };
        if s.eq_ignore_ascii_case(&self.name) {
            return true;
        }
        self.home.is_some_and(|home| {
            s.eq_ignore_ascii_case(&format!("{}.{}.gprs", self.name, home.suffix()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::carrier::Subscription;
    #[test]
    fn match_exact_network_width_and_skip_special_bearers() -> Result<()> {
        let db = br#"<apns version="8">
        <apn mcc="001" mnc="01" apn="mms" type="default,mms"/>
        <apn mcc="001" mnc="01" apn="ims" type="ims"/>
        <apn mcc="001" mnc="01" apn="internet" type="default" mvno_type="spn" mvno_match_data="test"/>
        <apn mcc="001" mnc="01" apn="internet" type="default" carrier_enabled="false"/>
        <apn mcc="001" mnc="01" apn="data.example" type="default,supl"/>
        <apn mcc="001" mnc="010" apn="other.example" type="default"/>
        <apn mcc="999" mnc="01" apn="unrelated" type="default"/>
        </apns>"#;
        let id = b"001010000000000";
        let first = Apn::from_database(Subscription::new(id, 2)?.home, db)?;
        let second = Apn::from_database(Subscription::new(id, 3)?.home, db)?;
        assert_eq!(first.field(), b"data.example\0");
        assert!(first.matches(b"DATA.example\0\0"));
        assert!(!first.matches(b"data.example\0extra"));
        assert!(!first.matches(&second.field()));
        assert!(second.matches(b"other.example"));
        assert!(first.matches(b"data.example.mnc001.mcc001.gprs\0\0"));
        assert!(first.matches(b"DATA.EXAMPLE.MNC001.MCC001.GPRS"));
        assert!(!first.matches(b"data.example.mnc002.mcc001.gprs"));
        assert!(!first.matches(b"data.example.mnc001.mcc999.gprs"));
        assert!(!first.matches(b"data.example.mnc001.mcc001.gprs\0x"));
        assert!(!first.matches(b"data.example.evil.com"));
        let parsed = Apn::parse("orange")?;
        assert!(parsed.matches(b"orange\0"));
        assert!(!parsed.matches(b"orange.mnc001.mcc208.gprs"));
        Ok(())
    }

    #[test]
    fn no_trial_activation_or_credential_guessing() -> Result<()> {
        let home = Subscription::new(b"001010000000000", 2)?.home;
        let db = |extra: &str| {
            format!(
                r#"<apns><apn mcc="001" mnc="01" apn="legacy" type="default"/><apn mcc="001" mnc="01" {extra} type="default"/></apns>"#
            )
        };
        let why = |db: &str| {
            let e = Apn::from_database(home, db.as_bytes()).err().unwrap();
            e.to_string()
        };
        assert_eq!(
            why(&db(r#"apn="alternative""#)),
            r#"2 in the provider list, none of them "internet""#
        );
        assert_eq!(why("<apns></apns>"), "none in the provider list");
        for attrs in [
            r#"apn="alternative""#,
            r#"apn="internet" user="test""#,
            r#"apn="internet" password="test""#,
            r#"apn="ims""#,
        ] {
            assert!(Apn::from_database(home, db(attrs).as_bytes()).is_err());
        }
        assert!(Apn::from_database(home, db(r#"apn="internet""#).as_bytes())?.matches(b"internet"));
        for raw in [
            "",
            "sos",
            "IMS",
            "ims.example",
            "x.mms",
            "foo..bar",
            "-host",
            "a b",
            "apn\0bad",
            "a/b",
            "é",
            &"x".repeat(64),
        ] {
            assert!(Apn::parse(raw).is_err());
        }
        for malformed in [b"<apns>".as_slice(), b"<apns/>", b""] {
            assert!(Apn::from_database(home, malformed).is_err());
        }
        Ok(())
    }
}
