use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use std::collections::BTreeMap;

macro_rules! pattern {
    ($p:literal) => {{
        static RE: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new($p).expect("static SIP expression"));
        &*RE
    }};
}

type Fields = BTreeMap<String, Vec<String>>;
pub(super) struct Message {
    pub start: String,
    fields: Fields,
}
pub(super) struct Challenge {
    pub nonce: String,
    pub opaque: String,
    pub auth: [u8; 32],
    pub quality: i32,
}

pub(super) fn split(data: &[u8]) -> Option<usize> {
    data.windows(4).position(|b| b == b"\r\n\r\n")
}
fn size(s: &str) -> Result<usize> {
    ensure!(
        (1..=5).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()),
        "sip-invalid"
    );
    Ok(s.parse()?)
}

impl Message {
    pub fn head(data: &[u8]) -> Result<Self> {
        ensure!(data.len() <= 16384 && !data.contains(&0), "sip-invalid");
        let raw = std::str::from_utf8(data).context("sip-invalid")?;
        let unfolded = pattern!(r"\r\n[ \t]+").replace_all(raw, " ");
        let mut lines = unfolded.split("\r\n");
        let start = lines.next().context("sip-invalid")?;
        ensure!(
            !start.is_empty() && !start.contains(['\n', '\r']),
            "sip-invalid"
        );
        let mut fields = Fields::new();
        for line in lines {
            let (k, v) = line.split_once(':').context("sip-invalid")?;
            let k = k.trim_matches([' ', '\t']).to_ascii_lowercase();
            ensure!(
                !k.is_empty()
                    && k.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-.!%*_+~'".contains(&b))
                    && !v.contains(['\r', '\n']),
                "sip-invalid"
            );
            let key = match k.as_str() {
                "i" => "call-id",
                "v" => "via",
                "l" => "content-length",
                "m" => "contact",
                "x" => "session-expires",
                other => other,
            };
            fields
                .entry(key.to_owned())
                .or_default()
                .push(v.trim_matches([' ', '\t']).to_string());
        }
        Ok(Self {
            start: start.to_owned(),
            fields,
        })
    }
    pub fn parse(raw: &[u8]) -> Result<Self> {
        ensure!(raw.len() <= 65507, "sip-invalid");
        let end = split(raw).context("sip-incomplete")?;
        let msg = Self::head(&raw[..end])?;
        if msg.has("content-length") {
            ensure!(msg.length()? == raw.len() - end - 4, "sip-incomplete");
        }
        Ok(msg)
    }
    pub fn length(&self) -> Result<usize> {
        size(self.one("content-length")?)
    }
    pub fn has(&self, k: &str) -> bool {
        self.fields.contains_key(k)
    }
    pub fn one(&self, k: &str) -> Result<&str> {
        match self.fields.get(k).map(Vec::as_slice) {
            Some([s]) => Ok(s),
            _ => bail!("sip-invalid"),
        }
    }
    fn all(&self, k: &str) -> &[String] {
        self.fields.get(k).map_or(&[], Vec::as_slice)
    }
    fn branch(&self) -> Result<&str> {
        Ok(
            pattern!(r"(?i-u)(?:^|;)[ \t]*branch=([a-z0-9._~+-]+)(?:;|[ \t]|$)")
                .captures(self.one("via")?)
                .context("sip-invalid")?
                .get(1)
                .unwrap()
                .as_str(),
        )
    }
    pub fn status(&self) -> Option<u16> {
        pattern!(r"^SIP/2\.0 ([1-6][0-9][0-9])(?: .*)?$").captures(&self.start)?[1]
            .parse()
            .ok()
    }
    pub fn matches(&self, req: &Self) -> Result<Option<u16>> {
        let Some(code) = self.status() else {
            return Ok(None);
        };
        Ok((self.one("call-id")? == req.one("call-id")?
            && self
                .one("cseq")?
                .split_ascii_whitespace()
                .eq(req.one("cseq")?.split_ascii_whitespace())
            && self.branch()? == req.branch()?)
        .then_some(code))
    }
    pub fn challenge(&self, c: &mut Client) -> Result<Challenge> {
        let auth = self.one("www-authenticate")?;
        ensure!(
            auth.get(..7)
                .is_some_and(|s| s.eq_ignore_ascii_case("digest ")),
            "sip-auth-method"
        );
        let mut data = &auth[7..];
        let mut fields = BTreeMap::new();
        while !data.is_empty() {
            let m=pattern!(r#"^[ \t]*([a-zA-Z0-9_-]+)[ \t]*=[ \t]*(?:"([^"\r\n]*)"|([!#$%&'*+.^_a-zA-Z0-9~-]+))[ \t]*(?:,|$)"#)
                .captures(data).context("sip-invalid")?;
            let value = m.get(2).or_else(|| m.get(3)).unwrap().as_str();
            ensure!(
                fields.insert(m[1].to_ascii_lowercase(), value).is_none(),
                "sip-invalid"
            );
            data = &data[m.get(0).unwrap().end()..];
        }
        let get = |key: &str| fields.get(key).copied().unwrap_or("");
        ensure!(get("realm").eq_ignore_ascii_case(&c.realm), "sip-realm");
        ensure!(
            get("algorithm").eq_ignore_ascii_case("akav1-md5"),
            "sip-aka-algorithm"
        );
        let opaque = get("opaque").to_owned();
        ensure!(
            opaque.len() <= 512
                && opaque
                    .bytes()
                    .all(|b| (0x20..0x7f).contains(&b) && b != b'"' && b != b'\\'),
            "sip-opaque"
        );
        let has = |q: &str| {
            get("qop")
                .split(',')
                .any(|s| s.trim().eq_ignore_ascii_case(q))
        };
        let quality = if has("auth") {
            1
        } else if has("auth-int") {
            2
        } else if !fields.contains_key("qop") {
            0
        } else {
            bail!("sip-qop")
        };
        let nonce = get("nonce").to_owned();
        let raw = STANDARD.decode(&nonce).context("sip-invalid")?;
        ensure!((32..=256).contains(&raw.len()), "sip-invalid");
        c.select(&self.all("security-server").join(","))?;
        Ok(Challenge {
            nonce,
            opaque,
            auth: raw[..32].try_into()?,
            quality,
        })
    }
    pub fn lifetime(&self, request: &Self) -> Result<u32> {
        let sent = request.one("contact")?;
        let Some(id) = pattern!(r"sip:[a-f0-9-]+@").find(sent) else {
            return Ok(0);
        };
        for line in self.all("contact") {
            for item in line.split(',') {
                if !item.contains(id.as_str()) {
                    continue;
                }
                let expires = pattern!(r"(?i-u);[ \t]*expires[ \t]*=[ \t]*([0-9]+)(?:[; \t]|$)")
                    .captures(item);
                let n = if let Some(m) = &expires {
                    &m[1]
                } else {
                    self.one("expires").unwrap_or("")
                };
                return Ok(if n.len() <= 9 && n.bytes().all(|b| b.is_ascii_digit()) {
                    n.parse().unwrap_or(0)
                } else {
                    0
                });
            }
        }
        Ok(0)
    }
    /// For how many seconds a call goes on without a refresh, and whether that
    /// is the job of the side that has sent this answer.
    pub fn session(&self) -> Option<(u32, bool)> {
        let value = self.one("session-expires").ok()?;
        let seconds = pattern!(r"(?-u)^[0-9]{1,6}(?:[ \t;]|$)").find(value)?;
        let server = pattern!(r"(?i-u);[ \t]*refresher[ \t]*=[ \t]*uas[ \t]*(?:;|$)");
        let seconds = seconds.as_str().trim_end_matches([' ', '\t', ';']);
        Some((seconds.parse().ok()?, server.is_match(value)))
    }
    pub fn profile(&self, fallback_route: Option<&str>) -> Result<[String; 3]> {
        // Only protected P-Associated-URI may identify a participant. The
        // private registration identity must never be put in an INVITE.
        let ids = self.all("p-associated-uri").join(",");
        let tel = pattern!(r"(?i-u)(?:<|^|,)[ \t]*tel:(\+[1-9][0-9]{6,14})(?:[;>, \t]|$)")
            .captures(&ids)
            .map(|m| format!("tel:{}", &m[1]))
            .unwrap_or_default();
        let aor=pattern!(r"(?i-u)(?:<|^|,)[ \t]*(sip:\+[1-9][0-9]{6,14}@[A-Za-z0-9.-]+(?::[0-9]{1,5})?(?:;user=phone)?)(?:[>, \t]|$)")
            .captures(&ids).map(|m|m[1].to_string()).unwrap_or_else(||tel.clone());
        ensure!(!aor.is_empty(), "ims-no-id");
        let service_route = self.all("service-route").join(", ");
        let route = if !service_route.is_empty() {
            service_route
        } else {
            fallback_route.unwrap_or_default().to_owned()
        };
        ensure!(
            route.len() <= 4096
                && route.bytes().all(|b| (32..127).contains(&b))
                && pattern!(r"(?i-u)^ *<?sips?:").is_match(&route),
            "ims-no-route"
        );
        Ok([aor, tel, route])
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn who_refreshes_a_call() {
        for (line, expected) in [
            ("Session-Expires: 1800;refresher=uac", Some((1800, false))),
            ("x: 90 ; a=b; Refresher = UAS ;c", Some((90, true))),
            ("Session-Expires: 1800", Some((1800, false))),
            ("Expires: 1800", None),
            ("Session-Expires: 1800s", None),
            ("Session-Expires: 12345678;refresher=uas", None),
            ("x: 90;refresher=uac\r\nx: 90;refresher=uac", None),
        ] {
            let msg = Message::parse(format!("SIP/2.0 200 OK\r\n{line}\r\n\r\n").as_bytes());
            assert_eq!(msg.unwrap().session(), expected, "{line}");
        }
    }
    #[test]
    fn match_transaction_compact_and_folded_fields() {
        let req=Message::parse(b"REGISTER sip:example SIP/2.0\r\nv: x;\r\n branch=xyz\r\ni: 12\r\nCSeq: 3 REGISTER\r\nl: 0\r\n\r\n").unwrap();
        let raw=b"SIP/2.0 401 Unauthorized\r\nVia: h;branch=xyz\r\nCall-ID: 12\r\nCSeq: 3  REGISTER\r\nContent-Length: 0\r\n\r\n";
        let text = std::str::from_utf8(raw).unwrap();
        assert_eq!(
            Message::parse(raw).unwrap().matches(&req).unwrap(),
            Some(401)
        );
        for k in ["branch=xyz", "Call-ID: 12", "3  REGISTER"] {
            let msg = Message::parse(text.replace(k, &format!("{k}0")).as_bytes()).unwrap();
            assert!(msg.matches(&req).unwrap().is_none());
        }
        for bad in [
            text.replace("Via:", "v: a\r\nVia:"),
            text.replace("Content-Length", "l: 0\r\nContent-Length"),
            format!("{text}x"),
        ] {
            assert!(Message::parse(bad.as_bytes())
                .and_then(|m| m.matches(&req))
                .is_err());
        }
    }
    #[test]
    fn registration_binds_only_our_contact() {
        let req =
            Message::parse(b"REGISTER s SIP/2.0\r\nContact: <sip:abc-123@here>\r\n\r\n").unwrap();
        let ok=Message::parse(b"SIP/2.0 200 OK\r\nm: <sip:def@here>;expires=220,<sip:abc-123@here>;expires=60\r\nP-Associated-URI: <tel:+15550100000>\r\nService-Route: <sip:proxy.invalid;lr>\r\n\r\n").unwrap();
        assert_eq!(ok.lifetime(&req).unwrap(), 60);
        assert_eq!(ok.profile(None).unwrap()[0], "tel:+15550100000");
        assert_eq!(
            ok.profile(Some("<sip:[2001:db8::41]:15124;lr>")).unwrap()[2],
            "<sip:proxy.invalid;lr>"
        );
        let no_route = Message::parse(
            b"SIP/2.0 200 OK\r\nm: <sip:abc-123@here>;expires=60\r\nP-Associated-URI: <tel:+15550100000>\r\n\r\n",
        )
        .unwrap();
        assert_eq!(
            no_route.profile(None).unwrap_err().to_string(),
            "ims-no-route"
        );
        assert_eq!(
            no_route
                .profile(Some("<sip:[2001:db8::41]:15124;lr>"))
                .unwrap()[2],
            "<sip:[2001:db8::41]:15124;lr>"
        );
    }
}
