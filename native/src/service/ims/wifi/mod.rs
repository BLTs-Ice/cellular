//! A single subscriber-controlled IKEv2 tunnel. The on-device system
//! strongSwan service, DNS, routing and network policy are never modified.
use super::*;
use std::{
    io::{self, Seek},
    os::{
        fd::FromRawFd,
        unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt},
    },
};
mod diagnostics;
mod dns;
mod handover;
mod relay;
mod vici;
pub(super) use diagnostics::diagnostic;
pub(super) use handover::Connector;
use vici::Api;

const PRIVATE: &str = "/run/cellular/ims/ike";
const VICI: &str = "/run/cellular/ims/ike/client.vici";
const PROFILE: &str = "cellular-wifi";
const CHILD: &str = "ims-tunnel";
const LOCAL: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 2);
const CONF: &str = include_str!("charon.conf");

fn profile(id: &Subscription, peer: Ipv4Addr, previous: Option<Ipv6Addr>) -> Result<Value> {
    let remote_id = format!("@{}", id.home.gateway());
    profile_with(id, peer, previous, &remote_id)
}
fn profile_with(
    id: &Subscription,
    peer: Ipv4Addr,
    previous: Option<Ipv6Addr>,
    remote_id: &str,
) -> Result<Value> {
    ensure!(dns::global(peer), "wifi-profile");
    // 3GPP TS 24.302, handover attach. Ask for this call's address in
    // IKE_AUTH. A new registration still requests any IPv6 address.
    ensure!(previous.is_none_or(unicast), "handover-address");
    let requested = previous.unwrap_or(Ipv6Addr::UNSPECIFIED);
    let nai = id.nai();
    Ok(json!({(PROFILE):{
        "version":2,"local_addrs":[LOCAL.to_string()],"remote_addrs":[peer.to_string()],
        "send_certreq":"yes","encap":"yes","mobike":"no","fragmentation":"yes","keyingtries":1,
        "unique":"never","reauth_time":0,"rekey_time":0,"dpd_delay":25,
        "proposals":["aes256gcm16-aes128gcm16-prfsha384-prfsha256-ecp256-modp2048",
            "aes256-aes128-sha256-sha384-sha1-prfsha256-prfsha384-prfsha1-ecp256-modp2048"],
        "vips":[requested.to_string()],"local":{"auth":"eap-aka","id":nai,"eap_id":nai},
        "remote":{"auth":"eap-aka","id":remote_id},
        "children":{(CHILD):{"mode":"tunnel","local_ts":["dynamic"],"remote_ts":["::/0"],"reqid":211,
            "esp_proposals":["aes256gcm16-aes128gcm16","aes256-aes128-sha256-sha1"],
            "start_action":"none","close_action":"none","dpd_action":"clear","rekey_time":0,"life_time":0}}
    }}))
}
fn ensure_private() -> Result<()> {
    for name in ["/run/cellular/ims", PRIVATE] {
        let dir = Path::new(name);
        if !dir.try_exists()? {
            fs::DirBuilder::new().mode(0o700).create(dir)?;
        }
        private_dir(dir)?;
    }
    vacant(Path::new(PRIVATE), "charon")
}
/// No other tunnel uses this directory. One that was killed, as when Wi-Fi is
/// suddenly gone, has left its files behind. Nobody else would remove them.
fn vacant(dir: &Path, program: &str) -> Result<()> {
    let pid = dir.join("charon.pid");
    if pid.try_exists()? {
        let id: u32 = fs::read_to_string(&pid)?.trim().parse().unwrap_or(0);
        // The number may belong to another program by now.
        let owner = fs::read_to_string(format!("/proc/{id}/comm"));
        ensure!(
            owner.map_or(true, |name| name.trim() != program),
            "wifi-busy"
        );
        fs::remove_file(&pid)?;
    }
    let socket = dir.join("client.vici");
    if socket.try_exists()? {
        let st = fs::symlink_metadata(&socket)?;
        ensure!(st.uid() == 0 && st.file_type().is_socket(), "wifi-busy");
        let sock = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
        sock.set_nonblocking(true)?;
        ensure!(
            sock.connect(&socket2::SockAddr::unix(&socket)?)
                .is_err_and(|e| e.kind() == io::ErrorKind::ConnectionRefused)
                && fs::symlink_metadata(&socket)?.ino() == st.ino()
                && !pid.try_exists()?,
            "wifi-busy"
        );
        fs::remove_file(&socket)?;
    }
    Ok(())
}
struct Charon {
    process: Child,
    inode: Option<u64>,
}
impl Charon {
    fn start(ike: &Channel, proxies: &Channel) -> Result<(Self, Api)> {
        ensure!(
            fs::metadata("/proc/thread-self/ns/net")?.ino()
                != fs::metadata("/proc/1/ns/net")?.ino(),
            "namespace-required"
        );
        link::private_link("ims-air")?;
        ensure_private()?;
        // SAFETY: the kernel returns a new anonymous file for this config.
        let fd = unsafe { libc::memfd_create(c"ike-settings".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error().into());
        }
        let mut conf = unsafe { File::from_raw_fd(fd) };
        conf.write_all(CONF.as_bytes())?;
        conf.rewind()?;
        let mut cmd = ipc::child_process("/usr/lib/cellular/out/ike/charon");
        cmd.current_dir(PRIVATE)
            .env("LD_LIBRARY_PATH", "/usr/lib/cellular/out/ike/lib")
            .env("STRONGSWAN_CONF", "/proc/self/fd/3")
            .env("CELLULAR_USIM_FD", "4")
            .env("CELLULAR_PROXY_FD", "5");
        let process = ipc::spawn(
            &mut cmd,
            &[conf.as_raw_fd(), ike.as_raw_fd(), proxies.as_raw_fd()],
        )?;
        let mut daemon = Self {
            process,
            inode: None,
        };
        for _ in 0..60 {
            ensure!(daemon.process.try_wait()?.is_none(), "wifi-start-failed");
            let conn = match UnixStream::connect(VICI) {
                Ok(s) => s,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    nap(0.05);
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            let mut cred = libc::ucred {
                pid: 0,
                uid: u32::MAX,
                gid: 0,
            };
            let mut len = size_of_val(&cred) as libc::socklen_t;
            // SAFETY: live socket and correctly sized credential output.
            ensure!(
                unsafe {
                    libc::getsockopt(
                        conn.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_PEERCRED,
                        (&mut cred as *mut libc::ucred).cast(),
                        &mut len,
                    )
                } == 0
                    && cred.uid == 0
                    && cred.pid as u32 == daemon.process.id(),
                "wifi-wrong-owner"
            );
            daemon.inode = Some(fs::symlink_metadata(VICI)?.ino());
            let mut api = Api(conn);
            ensure!(
                api.request("version", &json!({}))?["version"] == "6.2.0",
                "wifi-version"
            );
            return Ok((daemon, api));
        }
        bail!("wifi-start-timeout")
    }
}
impl Drop for Charon {
    fn drop(&mut self) {
        ipc::terminate(&mut self.process, 4.);
        if self.inode.is_some_and(|ino| {
            fs::symlink_metadata(VICI)
                .is_ok_and(|st| st.uid() == 0 && st.file_type().is_socket() && st.ino() == ino)
        }) {
            let _ = unlink(VICI);
        }
    }
}
fn trust(api: &mut Api) -> Result<()> {
    let roots = fs::read_to_string("/etc/ssl/certs/ca-certificates.crt")?;
    let mut count = 0;
    for pem in roots.split("-----BEGIN CERTIFICATE-----").skip(1) {
        let Some((body, _)) = pem.split_once("-----END CERTIFICATE-----") else {
            continue;
        };
        let cert = format!("-----BEGIN CERTIFICATE-----{body}-----END CERTIFICATE-----\n");
        if api.request("load-cert", &json!({"type":"x509","flag":"ca","data":cert}))?["success"]
            == "yes"
        {
            count += 1;
        }
    }
    ensure!(count > 0, "wifi-no-trust");
    Ok(())
}
fn active(sas: &[Value], gateway: &str) -> Result<Ipv6Addr> {
    for entry in sas {
        let ike = &entry[PROFILE];
        if ike["state"] != "ESTABLISHED" {
            continue;
        }
        ensure!(
            ike["remote-id"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(gateway)),
            "wifi-wrong-gateway"
        );
        if !ike["child-sas"].as_object().is_some_and(|m| {
            m.values()
                .any(|c| c["state"] == "INSTALLED" && c["name"] == CHILD && c["mode"] == "TUNNEL")
        }) {
            continue;
        }
        return ike["local-vips"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str()?.parse::<Ipv6Addr>().ok())
            .find(|&ip| unicast(ip))
            .context("wifi-no-address");
    }
    bail!("wifi-no-tunnel")
}
fn collect(channel: &Channel) -> Result<Vec<Ipv6Addr>> {
    let mut peers = Vec::new();
    for _ in 0..8 {
        let Some(msg) = channel.read(17)? else { break };
        if msg.is_empty() {
            break;
        }
        if let Ok(raw) = <[u8; 16]>::try_from(msg) {
            let ip = Ipv6Addr::from(raw);
            if unicast(ip) && !peers.contains(&ip) {
                peers.push(ip);
            }
            if peers.len() == 2 {
                break;
            }
        }
    }
    ensure!(!peers.is_empty(), "wifi-no-proxy");
    Ok(peers)
}

struct Gateway {
    api: Api,
    _charon: Charon,
    air: relay::Relay,
}
#[derive(Debug, PartialEq, Eq)]
enum Initiation {
    Established,
    ZeroIpv4,
}
impl Initiation {
    fn classify(
        result: Result<()>,
        air: Option<&'static str>,
        diagnosis: &diagnostics::Diagnosis,
    ) -> Result<Self> {
        if let Err(e) = result {
            if let Some(issue) = air {
                bail!(issue);
            }
            // A VICI timeout or disconnect leaves the stream unusable.
            if e.to_string() == "wifi-sa-failed" && diagnosis.zero_ipv4_only() {
                return Ok(Self::ZeroIpv4);
            }
            bail!(diagnosis.reason());
        }
        Ok(Self::Established)
    }
}
impl Gateway {
    fn initiate(&mut self, config: Value) -> Result<Initiation> {
        ensure!(
            self.api.request("load-conn", &config)?["success"] == "yes",
            "wifi-config"
        );
        let mut diagnosis = diagnostics::Diagnosis::default();
        let result = self.api.stream(
            "initiate",
            "control-log",
            &json!({"child":CHILD,"timeout":27500,"loglevel":1}),
            31.,
            |event| {
                if let Some(msg) = event["msg"].as_str() {
                    diagnosis.observe(msg);
                }
            },
        );
        Initiation::classify(result, self.air.issue(), &diagnosis)
    }
}

// Try the home gateway first. Only the adapter's exact zero IPv4 response
// permits a second attempt, with the same EAP method, peer and requested VIP.
fn establish(
    id: &Subscription,
    address: Ipv4Addr,
    previous: Option<Ipv6Addr>,
    mut initiate: impl FnMut(Value) -> Result<Initiation>,
) -> Result<String> {
    if initiate(profile(id, address, previous)?)? == Initiation::Established {
        return Ok(id.home.gateway());
    }
    ensure!(
        initiate(profile_with(id, address, previous, "ipv4:#00000000")?)?
            == Initiation::Established,
        "wifi-identity"
    );
    Ok("0.0.0.0".to_owned())
}

impl Drop for Gateway {
    fn drop(&mut self) {
        if self.api.sas().is_ok_and(|rows| !rows.is_empty()) {
            let _ = self.api.stream(
                "terminate",
                "control-log",
                &json!({"ike":PROFILE,"timeout":4500,"loglevel":-1}),
                6.,
                |_| {},
            );
        }
        // Stop charon before the Wi-Fi sockets disappear. The other
        // namespace (and any LTE call already using it) remains independent.
    }
}
pub(in crate::service::ims) struct Tunnel {
    pub local: Ipv6Addr,
    pub peers: Vec<Ipv6Addr>,
    pub pani: Option<String>,
    relay: relay::Relay,
    uplink: Uplink,
    next: f64,
    paused: Option<f64>,
    failed: Option<f64>,
}
struct Uplink {
    gateway: String,
    gw: Option<Gateway>,
    retire: Option<std::sync::mpsc::Sender<Gateway>>,
}
impl Uplink {
    fn healthy(&mut self, local: Ipv6Addr) -> bool {
        self.gw.as_mut().is_some_and(|g| {
            !g.air.failed()
                && g.api.sas().and_then(|v| active(&v, &self.gateway)).ok() == Some(local)
        })
    }
}
impl Drop for Uplink {
    fn drop(&mut self) {
        // A background IKE process must be torn down by its spawning
        // thread. In particular, don't wait for IKE DELETE in the SIP loop.
        if let (Some(retire), Some(gw)) = (&self.retire, self.gw.take()) {
            let _ = retire.send(gw);
        }
    }
}

pub(super) struct Prepared {
    local: Ipv6Addr,
    peers: Vec<Ipv6Addr>,
    pani: Option<String>,
    outer: File,
    uplink: Uplink,
}
impl Prepared {
    fn negotiate(
        dev: &str,
        id: &Subscription,
        ike: &Channel,
        previous: Option<(Ipv6Addr, Ipv6Addr)>,
    ) -> Result<Self> {
        let gateway = id.home.gateway();
        let address = dns::gateway(dev, &gateway)?;
        // Both initial registration and handover still have access to
        // the physical interface here, before the private IKE namespace.
        let pani = link::wifi_pani(dev);
        let air = relay::air(dev, address)?;
        let (read, send) = Channel::pair()?;
        let (charon, mut api) = Charon::start(ike, &send)?;
        drop(send);
        trust(&mut api)?;
        let mut gw = Gateway {
            api,
            _charon: charon,
            air,
        };
        let expected_id = establish(id, address, previous.map(|p| p.0), |cfg| gw.initiate(cfg))?;
        let local = active(&gw.api.sas()?, &expected_id)?;
        let peers = collect(&read)?;
        if let Some((orig, proxy)) = previous {
            Self::validate(orig, proxy, local, &peers)?;
        }
        Ok(Self {
            local,
            peers,
            pani,
            outer: relay::outer(local)?,
            uplink: Uplink {
                gateway: expected_id,
                gw: Some(gw),
                retire: None,
            },
        })
    }
    fn validate(
        orig: Ipv6Addr,
        proxy: Ipv6Addr,
        local: Ipv6Addr,
        peers: &[Ipv6Addr],
    ) -> Result<()> {
        ensure!(unicast(orig) && orig == local, "handover-address");
        ensure!(
            unicast(proxy) && orig != proxy && peers.contains(&proxy),
            "handover-proxy"
        );
        Ok(())
    }
    fn attach(self, moving: bool) -> Result<Tunnel> {
        let Self {
            local,
            peers,
            pani,
            outer,
            uplink,
        } = self;
        let relay = relay::attach(local, outer, moving)?;
        Ok(Tunnel {
            local,
            peers,
            pani,
            relay,
            uplink,
            next: now() + 6.,
            paused: None,
            failed: None,
        })
    }
    pub fn commit(
        mut self,
        mux: &mut link::Mux,
        local: Ipv6Addr,
        proxy: Ipv6Addr,
        expires: f64,
    ) -> Result<Tunnel> {
        Self::validate(local, proxy, self.local, &self.peers)?;
        mux.check(local)?;
        ensure!(self.uplink.healthy(local), "wifi-no-tunnel");
        let tunnel = self.attach(true)?;
        ensure!(!tunnel.relay.failed(), "wifi-transport");
        ensure!(boot_time() < expires, "wifi-timeout");
        // Last fallible step. On error the candidate goes away with
        // ims-inner and LTE's more specific routes are still in place.
        mux.detach()?;
        Ok(tunnel)
    }
}
impl Tunnel {
    pub fn connect(dev: &str, id: &Subscription, ike: &Channel) -> Result<Self> {
        let pending = Prepared::negotiate(dev, id, ike, None)?;
        link::isolate()?;
        pending.attach(false)
    }
    pub fn pause(&mut self) {
        self.paused.get_or_insert_with(|| now() + 25.);
    }
    pub fn monitor(&mut self) -> Result<()> {
        if let Some(end) = self.paused {
            ensure!(now() < end, "wifi-timeout");
            return Ok(());
        }
        if let Some(end) = self.failed {
            ensure!(now() < end, "wifi-no-tunnel");
            return Ok(());
        }
        if now() >= self.next {
            self.next = now() + 6.;
            if self.relay.failed() || !self.uplink.healthy(self.local) {
                // Link-down notification can race the owner's handover request.
                self.failed = Some(now() + 2.5);
            }
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn handover_requests_the_existing_address_and_rejects_a_new_anchor() -> Result<()> {
        let id = Subscription::new(b"001070000000000", 2)?;
        let ip = "2001:db8:123::42".parse()?;
        let other = "2001:db8:123::43".parse()?;
        let proxy = "2001:db8::1".parse()?;
        let peer = "1.2.3.4".parse()?;
        let value = profile(&id, peer, Some(ip))?;
        assert_eq!(value[PROFILE]["vips"], json!([ip.to_string()]));
        assert_eq!(
            value[PROFILE]["remote"],
            profile(&id, peer, None)?[PROFILE]["remote"]
        );
        assert!(profile(&id, peer, Some(Ipv6Addr::LOCALHOST)).is_err());
        Prepared::validate(ip, proxy, ip, &[other, proxy])?;
        for (offered, peers) in [(other, vec![proxy]), (ip, vec![other]), (ip, vec![])] {
            assert!(Prepared::validate(ip, proxy, offered, &peers).is_err());
        }
        Ok(())
    }
    #[test]
    fn a_tunnel_that_was_killed_is_not_in_the_way() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pid = dir.path().join("charon.pid");
        let mut tunnel = std::process::Command::new("/usr/bin/sleep")
            .arg("60")
            .spawn()?;
        let name = format!("/proc/{}/comm", tunnel.id());
        while fs::read_to_string(&name)? != "sleep\n" {
            nap(0.001);
        }
        fs::write(&pid, format!("{}\n", tunnel.id()))?;
        let busy = vacant(dir.path(), "sleep").map_err(|e| e.to_string());
        assert_eq!(busy, Err("wifi-busy".into()));
        // Somebody else has got its number.
        vacant(dir.path(), "charon")?;
        assert!(!pid.exists());
        fs::write(&pid, format!("{}\n", tunnel.id()))?;
        tunnel.kill()?;
        tunnel.wait()?;
        vacant(dir.path(), "sleep")?;
        assert!(!pid.exists());
        vacant(dir.path(), "charon")
    }
    #[test]
    fn an_air_link_failure_or_incomplete_exchange_cannot_request_a_retry() -> Result<()> {
        let mut d = diagnostics::Diagnosis::default();
        d.observe("IMS peer returned zero IPv4 identity");
        let fail = || Err(anyhow::anyhow!("wifi-sa-failed"));
        assert_eq!(
            Initiation::classify(fail(), None, &d)?,
            Initiation::ZeroIpv4
        );
        assert_eq!(
            Initiation::classify(Ok(()), None, &d)?,
            Initiation::Established
        );
        for failure in ["wifi-transport", "wifi-no-packets", "wifi-no-response"] {
            let err = Initiation::classify(fail(), Some(failure), &d).unwrap_err();
            assert_eq!(err.to_string(), failure);
        }
        assert!(Initiation::classify(Err(anyhow::anyhow!("wifi-service")), None, &d).is_err());
        Ok(())
    }
    #[test]
    fn only_one_exact_retry_preserves_the_handover_request() -> Result<()> {
        let id = Subscription::new(b"001070000000000", 2)?;
        let address = "1.2.3.4".parse()?;
        let vip = Some("2001:db8::77".parse()?);
        let mut attempts = Vec::new();
        let selected = establish(&id, address, vip, |cfg| {
            attempts.push(cfg);
            Ok(if attempts.len() == 2 {
                Initiation::Established
            } else {
                Initiation::ZeroIpv4
            })
        })?;
        assert_eq!(selected, "0.0.0.0");
        assert_eq!(attempts.len(), 2);
        assert_eq!(
            attempts[0][PROFILE]["remote"]["id"],
            format!("@{}", id.home.gateway())
        );
        assert_eq!(attempts[1][PROFILE]["remote"]["id"], "ipv4:#00000000");
        attempts[0][PROFILE]["remote"]["id"] = json!("ipv4:#00000000");
        assert_eq!(attempts[0], attempts[1]);
        assert_eq!(attempts[1][PROFILE]["vips"], json!(["2001:db8::77"]));
        assert_eq!(attempts[1][PROFILE]["remote"]["auth"], "eap-aka");
        let mut count = 0;
        let first = establish(&id, address, None, |_| {
            count += 1;
            Ok(Initiation::Established)
        })?;
        assert_eq!(first, id.home.gateway());
        assert_eq!(count, 1);
        count = 0;
        let error = establish(&id, address, None, |_| {
            count += 1;
            Ok(Initiation::ZeroIpv4)
        })
        .unwrap_err();
        assert_eq!(count, 2);
        assert_eq!(error.to_string(), "wifi-identity");
        for reason in [
            "wifi-identity",
            "wifi-no-response",
            "wifi-certificate",
            "wifi-peer-bad-msk",
        ] {
            count = 0;
            let error = establish(&id, address, None, |_| {
                count += 1;
                bail!(reason)
            })
            .unwrap_err();
            assert_eq!(count, 1);
            assert_eq!(error.to_string(), reason);
        }
        Ok(())
    }
    #[test]
    fn trusted_gateway_and_installed_child_required() {
        assert!(CONF.contains(&format!("unix://{VICI}")));
        let id = Subscription::new(b"001070000000000", 2).unwrap();
        let gateway = id.home.gateway();
        let mut sas = json!({(PROFILE):{"state":"ESTABLISHED","remote-id":gateway,
            "child-sas":{"1":{"name":CHILD,"mode":"TUNNEL","state":"INSTALLED"}},
            "local-vips":["fe80::1","2001:db8::2"]}});
        assert_eq!(
            active(std::slice::from_ref(&sas), &gateway)
                .unwrap()
                .to_string(),
            "2001:db8::2"
        );
        let other = Subscription::new(b"999432000000000", 3).unwrap();
        assert!(active(std::slice::from_ref(&sas), &other.home.gateway()).is_err());
        let p = profile(&other, "1.2.3.4".parse().unwrap(), None).unwrap();
        assert_eq!(
            p[PROFILE]["remote"]["id"],
            format!("@{}", other.home.gateway())
        );
        assert_eq!(p[PROFILE]["local"]["eap_id"], other.nai());
        assert_ne!(p[PROFILE]["local"]["id"], id.nai());
        sas[PROFILE]["child-sas"]["1"]["state"] = json!("INSTALLING");
        assert!(active(std::slice::from_ref(&sas), &gateway).is_err());
        sas[PROFILE]["remote-id"] = json!("example.invalid");
        assert_eq!(
            active(&[sas], &gateway).unwrap_err().to_string(),
            "wifi-wrong-gateway"
        );
        for ip in ["127.0.0.1", "192.168.0.1", "224.0.0.1", "100.64.0.1"] {
            assert!(profile(&id, ip.parse().unwrap(), None).is_err());
        }
        let p = profile(&id, "1.2.3.4".parse().unwrap(), None).unwrap();
        assert_eq!(p[PROFILE]["vips"], json!(["::"]));
        assert_eq!(p[PROFILE]["remote"]["auth"], "eap-aka");
        let fallback =
            profile_with(&id, "1.2.3.4".parse().unwrap(), None, "ipv4:#00000000").unwrap();
        assert_eq!(fallback[PROFILE]["remote"]["id"], "ipv4:#00000000");
        assert_eq!(fallback[PROFILE]["remote"]["auth"], "eap-aka");
        let zero_sas = json!({(PROFILE):{"state":"ESTABLISHED","remote-id":"0.0.0.0",
            "child-sas":{"1":{"name":CHILD,"mode":"TUNNEL","state":"INSTALLED"}},
            "local-vips":["2001:db8::9"]}});
        assert_eq!(
            active(&[zero_sas], "0.0.0.0").unwrap().to_string(),
            "2001:db8::9"
        );
    }
}
