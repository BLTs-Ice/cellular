//! The only FFI boundary to native/registration.cpp and dialog.inc. No ABI
//! objects or associated bytes can outlive the library or escape this worker.
use super::*;
use libloading::Library;
use std::ffi::{c_char, c_void, CString};

type Session = *mut c_void;
type Text = *const c_char;
type Buffer = *mut c_char;
type Build = unsafe extern "C" fn(Session, Buffer, usize) -> i32;
type Indexed = unsafe extern "C" fn(Session, i32, Buffer, usize) -> i32;
type Toggle = unsafe extern "C" fn(Session, i32) -> i32;

struct Api {
    _library: Library,
    new: unsafe extern "C" fn(Text, Text, Text, u32) -> Session,
    free: unsafe extern "C" fn(Session),
    initial: Build,
    renew: Build,
    protected: Indexed,
    action: Indexed,
    transport: Toggle,
    port: Toggle,
    security: unsafe extern "C" fn(Session, Text) -> i32,
    opaque: unsafe extern "C" fn(Session, Text) -> i32,
    isim: unsafe extern "C" fn(Session, Text, Text, Text) -> i32,
    pani: unsafe extern "C" fn(Session, Text) -> i32,
    profile: unsafe extern "C" fn(Session, Text, Text, Text, i32) -> i32,
    step: unsafe extern "C" fn(Session, i32, Text, usize) -> i32,
    clear: unsafe extern "C" fn(Session) -> i32,
    setup: unsafe extern "C" fn(
        Session,
        Text,
        Text,
        i32,
        *const u8,
        usize,
        *const u8,
        *const u8,
        Buffer,
        usize,
    ) -> i32,
}
impl Api {
    fn load(pkg: &Path) -> Result<Self> {
        // SAFETY: the installed library is verified by integrity::check before
        // entry. These are the exported C signatures, kept with their handle.
        unsafe {
            let lib = Library::new(pkg.join("out/voice/libcellular-ims.so"))?;
            Ok(Self {
                new: *lib.get(b"ims_new_plmn")?,
                free: *lib.get(b"ims_free")?,
                initial: *lib.get(b"ims_initial")?,
                renew: *lib.get(b"ims_renew")?,
                protected: *lib.get(b"ims_protected")?,
                action: *lib.get(b"ims_action")?,
                port: *lib.get(b"ims_port")?,
                transport: *lib.get(b"ims_transport")?,
                security: *lib.get(b"ims_security")?,
                opaque: *lib.get(b"ims_opaque")?,
                isim: *lib.get(b"ims_isim")?,
                pani: *lib.get(b"ims_pani")?,
                profile: *lib.get(b"ims_profile")?,
                step: *lib.get(b"ims_step")?,
                clear: *lib.get(b"ims_clear_call")?,
                setup: *lib.get(b"ims_setup2")?,
                _library: lib,
            })
        }
    }
}
pub(crate) fn check_library(pkg: &Path) -> Result<()> {
    Api::load(pkg).map(drop)
}

pub(super) struct Client {
    api: Api,
    session: Session,
    pub realm: String,
    pub local: Ipv6Addr,
    pub peer: Ipv6Addr,
    /// Country calling code of the subscriber's own number, once registered.
    pub country: String,
}
impl Drop for Client {
    fn drop(&mut self) {
        // SAFETY: unique successful ims_new_plmn, freed exactly once before dlclose.
        unsafe {
            (self.api.free)(self.session);
        }
    }
}
fn build(size: usize, f: impl FnOnce(Buffer, usize) -> i32) -> Result<Vec<u8>> {
    let mut data = vec![0u8; size];
    let n = f(data.as_mut_ptr().cast(), size);
    ensure!(n > 0 && (n as usize) < size, "sip-client");
    data.truncate(n as usize);
    Ok(data)
}
impl Client {
    pub fn new(
        pkg: &Path,
        local: Ipv6Addr,
        peer: Ipv6Addr,
        id: &Subscription,
        pani: Option<&str>,
    ) -> Result<Self> {
        ensure!(
            local != peer && unicast(local) && unicast(peer),
            "sip-identity"
        );
        let api = Api::load(pkg)?;
        let args = [
            CString::new(peer.to_string())?,
            CString::new(local.to_string())?,
            CString::new(id.digits())?,
        ];
        // SAFETY: arguments are NUL-terminated and copied by ims_new_plmn. All
        // subsequent calls use this owned non-null session and checked buffers.
        let session = unsafe {
            (api.new)(
                args[0].as_ptr(),
                args[1].as_ptr(),
                args[2].as_ptr(),
                u32::from(id.home.width),
            )
        };
        ensure!(!session.is_null(), "sip-identity");
        let mut client = Self {
            api,
            realm: id.home.realm(),
            session,
            local,
            peer,
            country: String::new(),
        };
        if let Some(isim) = &id.isim {
            let d = CString::new(isim.domain.as_str())?;
            let pi = CString::new(isim.impi.as_str())?;
            let pu = CString::new(isim.impu.as_str())?;
            ensure!(
                unsafe { (client.api.isim)(client.session, d.as_ptr(), pi.as_ptr(), pu.as_ptr()) }
                    == 0,
                "sip-identity"
            );
            client.realm = isim.domain.clone();
        }
        client.set_pani(pani)?;
        Ok(client)
    }
    pub fn set_pani(&mut self, pani: Option<&str>) -> Result<()> {
        let value = CString::new(pani.unwrap_or_default())?;
        // SAFETY: ims_pani copies the bytes before returning.
        ensure!(
            unsafe { (self.api.pani)(self.session, value.as_ptr()) } == 0,
            "sip-identity"
        );
        Ok(())
    }
    pub fn initial(&mut self) -> Result<Vec<u8>> {
        build(16384, |b, n| unsafe {
            (self.api.initial)(self.session, b, n)
        })
    }
    pub fn renew(&mut self) -> Result<Vec<u8>> {
        build(16384, |b, n| unsafe {
            (self.api.renew)(self.session, b, n)
        })
    }
    pub fn register(&mut self, end: bool) -> Result<Vec<u8>> {
        build(16384, |b, n| unsafe {
            (self.api.protected)(self.session, end.into(), b, n)
        })
    }
    pub fn action(&mut self, i: i32) -> Result<Vec<u8>> {
        build(65536, |b, n| unsafe {
            (self.api.action)(self.session, i, b, n)
        })
    }
    pub fn select(&mut self, h: &str) -> Result<()> {
        ensure!(!h.is_empty(), "sip-no-ipsec");
        ensure!(h.len() <= 4096 && h.is_ascii(), "sip-security");
        let h = CString::new(h)?;
        ensure!(
            matches!(
                unsafe { (self.api.security)(self.session, h.as_ptr()) },
                1 | 2
            ),
            "sip-unsupported"
        );
        Ok(())
    }
    pub fn port(&self, index: i32) -> Result<u16> {
        let p = unsafe { (self.api.port)(self.session, index) };
        ensure!((1024..=65535).contains(&p), "sip-security");
        Ok(p as u16)
    }
    pub fn transport(&mut self, tcp: bool) -> Result<()> {
        ensure!(
            unsafe { (self.api.transport)(self.session, tcp.into()) } == 0,
            "sip-client"
        );
        Ok(())
    }
    pub fn setup(&mut self, c: &Challenge, answer: &[u8]) -> Result<String> {
        ensure!((36..=48).contains(&answer.len()), "usim-bad-response");
        let res = answer.len() - 32;
        if !c.opaque.is_empty() {
            let opaque = CString::new(c.opaque.as_str())?;
            ensure!(
                unsafe { (self.api.opaque)(self.session, opaque.as_ptr()) } == 0,
                "sip-opaque"
            );
        }
        let nonce = CString::new(c.nonce.as_str())?;
        let cnonce = CString::new(hex::encode(random::<16>()?))?;
        // SAFETY: RES is 4..=16 bytes followed by two fixed 16-byte keys.
        let commands = build(16384, |b, n| unsafe {
            (self.api.setup)(
                self.session,
                nonce.as_ptr(),
                cnonce.as_ptr(),
                c.quality,
                answer.as_ptr(),
                res,
                answer[res..].as_ptr(),
                answer[res + 16..].as_ptr(),
                b,
                n,
            )
        })?;
        let s = String::from_utf8(commands).map_err(|_| anyhow::anyhow!("sip-ipsec-failed"))?;
        ensure!(
            s.lines()
                .filter(|l| l.starts_with("xfrm state add "))
                .count()
                == 4
                && s.lines()
                    .filter(|l| l.starts_with("xfrm policy add "))
                    .count()
                    == 4
                && s.lines().count() == 8,
            "sip-ipsec-failed"
        );
        Ok(s)
    }
    pub fn profile(&mut self, identities: [String; 3]) -> Result<()> {
        let own = identities[0].strip_prefix("sip:+").unwrap_or("");
        self.country = super::super::control::country_code(own)
            .unwrap_or("")
            .to_owned();
        let [aor, ppi, route] = identities.map(CString::new);
        let (aor, ppi, route) = (aor?, ppi?, route?);
        ensure!(
            unsafe {
                (self.api.profile)(
                    self.session,
                    aor.as_ptr(),
                    ppi.as_ptr(),
                    route.as_ptr(),
                    RTP_PORT.into(),
                )
            } == 0,
            "ims-no-profile"
        );
        Ok(())
    }
    pub fn step(&mut self, op: i32, data: &[u8]) -> Result<i32> {
        ensure!(data.len() <= 65507 && !data.contains(&0), "ims-invalid");
        // SAFETY: ims_step uses the explicit length and does not retain data.
        let n = unsafe { (self.api.step)(self.session, op, data.as_ptr().cast(), data.len()) };
        ensure!((0..=32).contains(&n), "ims-step");
        Ok(n)
    }
    pub fn reset(&mut self) -> Result<()> {
        ensure!(unsafe { (self.api.clear)(self.session) } == 0, "ims-state");
        Ok(())
    }
}
