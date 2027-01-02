//! Offers the cellular service to ModemManager as an MBIM modem.
//!
//! Adds an MBIM port to the modem's WWAN device through /dev/wwan_userport
//! and answers it from the service's status and control socket. The service
//! keeps configuring the data link itself; this only reports it. Calls and
//! messages are not offered, and neither are identifiers the status leaves
//! out (IMEI, IMSI, ICCID).
mod proto;

use anyhow::{ensure, Context, Result};
use cellular::{board::snapshot, LIMIT, RUN};
use proto::*;
use quick_xml::{
    events::{BytesStart, Event},
    Reader,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    env,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    net::IpAddr,
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::{Path, PathBuf},
    process::{Command as Process, ExitCode},
    thread::sleep,
    time::{Duration, Instant},
};

const USERPORT: &str = "/dev/wwan_userport";
/// _IOW('W', 0x70, struct wwan_userport_create) from <linux/wwan.h>.
const WWAN_USERPORT_CREATE: u32 = 0x4020_5770;

// Basic Connect commands
const DEVICE_CAPS: u32 = 1;
const SUBSCRIBER_READY_STATUS: u32 = 2;
const RADIO_STATE: u32 = 3;
const PIN: u32 = 4;
const HOME_PROVIDER: u32 = 7;
const VISIBLE_PROVIDERS: u32 = 8;
const REGISTER_STATE: u32 = 9;
const PACKET_SERVICE: u32 = 10;
const SIGNAL_STATE: u32 = 11;
const CONNECT: u32 = 12;
const IP_CONFIGURATION: u32 = 15;
const DEVICE_SERVICES: u32 = 16;
const DEVICE_SERVICE_SUBSCRIBE_LIST: u32 = 19;
const ANSWERED: [u32; 13] = [
    DEVICE_CAPS,
    SUBSCRIBER_READY_STATUS,
    RADIO_STATE,
    PIN,
    HOME_PROVIDER,
    VISIBLE_PROVIDERS,
    REGISTER_STATE,
    PACKET_SERVICE,
    SIGNAL_STATE,
    CONNECT,
    IP_CONFIGURATION,
    DEVICE_SERVICES,
    DEVICE_SERVICE_SUBSCRIBE_LIST,
];
/// Sent again whenever the answer to a query changes.
const WATCHED: [u32; 6] = [
    SUBSCRIBER_READY_STATUS,
    RADIO_STATE,
    REGISTER_STATE,
    PACKET_SERVICE,
    SIGNAL_STATE,
    CONNECT,
];

// GPRS, EDGE, UMTS, HSDPA, HSUPA and LTE
const ALL_CLASSES: u32 = 0x3f;
const DATA_TIMEOUT: Duration = Duration::from_secs(45);
const PROVIDERS: &str = "/usr/share/mobile-broadband-provider-info/serviceproviders.xml";
/// How long to wait before asking the service for the home network again.
const HOME_RETRY: Duration = Duration::from_secs(30);
// MBIM_PROVIDER_STATE
const PROVIDER_HOME: u32 = 0x01;
const PROVIDER_VISIBLE: u32 = 0x08;
const PROVIDER_REGISTERED: u32 = 0x10;

fn create(wwan: &str) -> Result<File> {
    ensure!(
        !wwan.is_empty() && wwan.len() < 16,
        "invalid WWAN device name"
    );
    let port = OpenOptions::new()
        .read(true)
        .write(true)
        .open(USERPORT)
        .context(USERPORT)?;
    let mut req = [0u8; 32];
    req[..wwan.len()].copy_from_slice(wwan.as_bytes());
    req[16..20].copy_from_slice(b"MBIM");
    // SAFETY: req outlives the call and is the struct the ioctl reads.
    if unsafe { libc::ioctl(port.as_raw_fd(), WWAN_USERPORT_CREATE as _, req.as_ptr()) } < 0 {
        return Err(io::Error::last_os_error()).context("cannot add the MBIM port");
    }
    Ok(port)
}

fn status() -> Value {
    snapshot(&Path::new(RUN).join("status.json")).unwrap_or_else(|_| json!({}))
}

/// One request to the service and its one-line reply.
fn request(line: &str, timeout: Duration) -> Result<String> {
    let mut stream = UnixStream::connect(Path::new(RUN).join("control.sock"))
        .context("cellular service unavailable")?;
    stream.set_read_timeout(Some(timeout))?;
    stream.write_all(format!("{line}\n").as_bytes())?;
    let mut reply = Vec::new();
    BufReader::new(stream)
        .take(LIMIT as u64)
        .read_until(b'\n', &mut reply)?;
    Ok(String::from_utf8_lossy(&reply).trim_end().to_owned())
}

/// One request to the service. True when it answers ok.
fn control(line: &str) -> Result<bool> {
    let reply = request(line, Duration::from_secs(430))?;
    Ok(reply == "ok" || reply.starts_with("ok "))
}

/// The SIM's home network: the MBIM provider ID (MCC and MNC) and its name.
fn home_network() -> Option<(String, String)> {
    let reply = request("sim", Duration::from_secs(5)).ok()?;
    let (mcc, mnc) = reply
        .split_whitespace()
        .find_map(|w| w.strip_prefix("operator="))?
        .split_once('-')?;
    let digits = |v: &str, n| v.len() == n && v.bytes().all(|b| b.is_ascii_digit());
    if !digits(mcc, 3) || !(digits(mnc, 2) || digits(mnc, 3)) {
        return None;
    }
    let name = fs::read(PROVIDERS)
        .ok()
        .and_then(|xml| provider_name(&xml, mcc, mnc))
        .unwrap_or_default();
    Some((format!("{mcc}{mnc}"), name))
}

fn attr(e: &BytesStart, key: &str) -> String {
    e.try_get_attribute(key)
        .ok()
        .flatten()
        .map_or_else(String::new, |a| a.value.into_owned())
}

/// The name of the provider that the database marks primary for a network,
/// else the first one listed for it.
fn provider_name(xml: &[u8], mcc: &str, mnc: &str) -> Option<String> {
    let mut reader = Reader::from_reader(xml);
    let (mut depth, mut top, mut primary, mut hit, mut in_name) = (0, 0, false, false, false);
    let mut name = String::new();
    let mut first = None;
    loop {
        match reader.read_event().ok()? {
            Event::Start(e) => {
                depth += 1;
                if e.name().as_ref() == "provider" {
                    (top, primary, hit) = (depth, attr(&e, "primary") == "true", false);
                    name.clear();
                }
                in_name = depth == top + 1 && e.name().as_ref() == "name";
            }
            Event::Empty(e) if e.name().as_ref() == "network-id" => {
                hit |= attr(&e, "mcc") == mcc && attr(&e, "mnc") == mnc;
            }
            Event::Text(t) if in_name => name.push_str(&t.into_inner()),
            Event::GeneralRef(r) if in_name => name.push_str(match &*r.into_inner() {
                "amp" => "&",
                "apos" => "'",
                "quot" => "\"",
                "lt" => "<",
                "gt" => ">",
                _ => "",
            }),
            Event::End(e) => {
                in_name = false;
                if e.name().as_ref() == "provider" && hit && !name.is_empty() {
                    if primary {
                        return Some(name);
                    }
                    first.get_or_insert_with(|| name.clone());
                }
                depth -= 1;
            }
            Event::Eof => return first,
            _ => {}
        }
    }
}

/// One MBIM_PROVIDER. ModemManager reads `class` as data classes, the
/// access technology of the network.
fn provider(id: &str, state: u32, name: &str, class: u32, rssi: u32) -> Vec<u8> {
    Info::new(32)
        .string(id)
        .u32(state)
        .string(name)
        .u32(class)
        .u32(rssi)
        .u32(99)
        .finish()
}

fn rat_classes(s: &Value) -> u32 {
    match s["rat"].as_str() {
        Some("2G") => 0x03,
        Some("3G") => 0x1c,
        Some("4G") => 0x20,
        _ => 0,
    }
}

fn registered(s: &Value, radio: bool) -> bool {
    radio && s["registered"] == true
}

/// The data link of the modem behind `wwan`: MUX session 0.
fn data_link(wwan: &str) -> Option<String> {
    let modem = fs::canonicalize(Path::new("/sys/class/wwan").join(wwan).join("device")).ok()?;
    let out = Process::new("/usr/sbin/ip")
        .args(["-j", "-d", "link", "show", "type", "wwan"])
        .output()
        .ok()?;
    let links: Vec<Value> = serde_json::from_slice(&out.stdout).ok()?;
    links.iter().find_map(|link| {
        let name = link["ifname"].as_str()?;
        let sys: PathBuf = fs::canonicalize(Path::new("/sys/class/net").join(name)).ok()?;
        (link["linkinfo"]["info_data"]["linkid"] == 0 && sys.starts_with(&modem))
            .then(|| name.to_owned())
    })
}

/// The IPv4 or global IPv6 addresses on `dev`, as a count and the MBIM
/// elements: prefix length, then the address.
fn addresses(dev: &str, v6: bool) -> (u32, Vec<u8>) {
    let (mut count, mut raw) = (0, Vec::new());
    let Ok(out) = Process::new("/usr/sbin/ip")
        .args([
            if v6 { "-6" } else { "-4" },
            "-j",
            "addr",
            "show",
            "dev",
            dev,
        ])
        .output()
    else {
        return (count, raw);
    };
    let links: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap_or_default();
    for item in links
        .iter()
        .flat_map(|l| l["addr_info"].as_array().into_iter().flatten())
    {
        let Some(Ok(ip)) = item["local"].as_str().map(str::parse::<IpAddr>) else {
            continue;
        };
        if v6 && item["scope"] != "global" {
            continue;
        }
        let prefix = item["prefixlen"].as_u64().unwrap_or(0) as u32;
        raw.extend(prefix.to_le_bytes());
        match ip {
            IpAddr::V4(a) => raw.extend(a.octets()),
            IpAddr::V6(a) => raw.extend(a.octets()),
        }
        count += 1;
    }
    (count, raw)
}

struct Responder {
    wwan: String,
    open: bool,
    /// What the host last set. Only reported: the modem stays on.
    radio: bool,
    sent: HashMap<u32, Vec<u8>>,
    /// The SIM's home network, while the SIM is ready.
    home: Option<(String, String)>,
    asked: Option<Instant>,
}

impl Responder {
    /// Asks the service for the home network once per SIM, at most every
    /// HOME_RETRY while it has no answer.
    fn refresh(&mut self, s: &Value) {
        if s["modem_state"] != "ready" || s["sim_lock"] != "ready" {
            (self.home, self.asked) = (None, None);
        } else if self.home.is_none() && self.asked.is_none_or(|t| t.elapsed() >= HOME_RETRY) {
            self.asked = Some(Instant::now());
            self.home = home_network();
        }
    }

    fn rssi(&self, s: &Value) -> u32 {
        match s["signal"].as_u64() {
            Some(p) if self.radio && s["modem_state"] == "ready" => (p.min(100) * 31 / 100) as u32,
            _ => 99,
        }
    }

    fn answer(&self, cid: u32, s: &Value) -> Vec<u8> {
        let reg = registered(s, self.radio);
        let (id, name) = self
            .home
            .as_ref()
            .map_or(("", ""), |(i, n)| (i.as_str(), n.as_str()));
        // The service reports no roaming, so a registered phone is at home.
        let serving = if reg { (id, name) } else { ("", "") };
        match cid {
            DEVICE_CAPS => Info::new(64)
                .u32(1) // embedded
                .u32(1) // GSM family
                .u32(1) // no voice over MBIM
                .u32(2) // removable SIM
                .u32(ALL_CLASSES)
                .u32(0) // no SMS over MBIM
                .u32(0) // no manual registration
                .u32(1) // one data session
                .string("")
                .string("")
                .string("cellular")
                .string("")
                .finish(),
            SUBSCRIBER_READY_STATUS => {
                let ready = match s["sim_lock"].as_str() {
                    _ if s["modem_state"] != "ready" => 0,
                    Some("ready") => 1,
                    Some("absent") => 2,
                    Some("blocked") => 3,
                    Some("pin" | "puk") => 6,
                    _ => 0,
                };
                Info::new(28)
                    .u32(ready)
                    .string("")
                    .string("")
                    .u32(0)
                    .u32(0)
                    .finish()
            }
            RADIO_STATE => Info::new(8).u32(1).u32(u32::from(self.radio)).finish(),
            PIN => {
                let (kind, locked) = match s["sim_lock"].as_str() {
                    Some("pin") => (2, 1),
                    Some("puk") => (11, 1),
                    _ => (0, 0),
                };
                Info::new(12).u32(kind).u32(locked).u32(u32::MAX).finish()
            }
            REGISTER_STATE => {
                let state = if reg {
                    3 // home
                } else if self.radio && s["sim_lock"] == "ready" {
                    2 // searching
                } else {
                    1 // deregistered
                };
                Info::new(48)
                    .u32(0)
                    .u32(state)
                    .u32(1) // automatic
                    .u32(if reg { rat_classes(s) } else { 0 })
                    .u32(1)
                    .string(serving.0)
                    .string(serving.1)
                    .string("")
                    .u32(0)
                    .finish()
            }
            PACKET_SERVICE => Info::new(28)
                .u32(0)
                .u32(if reg { 2 } else { 4 }) // attached or detached
                .u32(if reg { rat_classes(s) } else { 0 })
                .u64(0)
                .u64(0)
                .finish(),
            HOME_PROVIDER => provider(id, PROVIDER_HOME, name, 1, 99),
            // shortcut: the service cannot scan, so only the network in use is
            // listed; add the others once the socket offers a scan.
            VISIBLE_PROVIDERS if reg && !id.is_empty() => {
                let state = PROVIDER_HOME | PROVIDER_VISIBLE | PROVIDER_REGISTERED;
                Info::new(12)
                    .u32(1)
                    .pair(&provider(id, state, name, rat_classes(s), self.rssi(s)))
                    .finish()
            }
            VISIBLE_PROVIDERS => Info::new(4).u32(0).finish(),
            SIGNAL_STATE => Info::new(20)
                .u32(self.rssi(s))
                .u32(99)
                .u32(0)
                .u32(0)
                .u32(0)
                .finish(),
            CONNECT => Info::new(36)
                .u32(0)
                .u32(if s["data"] == true { 1 } else { 3 }) // activated or deactivated
                .u32(0)
                .u32(3) // IPv4v6, the service decides
                .uuid(&CONTEXT_INTERNET)
                .u32(0)
                .finish(),
            IP_CONFIGURATION => self.ip_configuration(s),
            DEVICE_SERVICES => {
                let mut element = BASIC_CONNECT.to_vec();
                for v in [0, 0, ANSWERED.len() as u32].into_iter().chain(ANSWERED) {
                    element.extend(v.to_le_bytes());
                }
                Info::new(16).u32(1).u32(0).pair(&element).finish()
            }
            _ => Info::new(4).u32(0).finish(),
        }
    }

    fn ip_configuration(&self, s: &Value) -> Vec<u8> {
        let dev = data_link(&self.wwan).filter(|_| s["data"] == true);
        let (v4, v4_raw) = dev
            .as_deref()
            .map_or((0, Vec::new()), |d| addresses(d, false));
        let (v6, v6_raw) = dev
            .as_deref()
            .map_or((0, Vec::new()), |d| addresses(d, true));
        Info::new(60)
            .u32(0)
            .u32(u32::from(v4 > 0)) // address only, DNS stays with the service
            .u32(u32::from(v6 > 0))
            .u32(v4)
            .offset(&v4_raw)
            .u32(v6)
            .offset(&v6_raw)
            .u32(0)
            .u32(0)
            .u32(0)
            .u32(0)
            .u32(0)
            .u32(0)
            .u32(0)
            .u32(0)
            .finish()
    }

    /// Waits for the service to report data as `on`, bounded.
    fn set_data(&self, on: bool) -> bool {
        if !control(if on { "data on" } else { "data off" }).unwrap_or(false) {
            return false;
        }
        let start = Instant::now();
        while start.elapsed() < DATA_TIMEOUT {
            if (status()["data"] == true) == on {
                return true;
            }
            sleep(Duration::from_millis(500));
        }
        false
    }

    fn command(&mut self, c: &Command) -> Vec<u8> {
        if c.service != BASIC_CONNECT || !ANSWERED.contains(&c.cid) {
            return done(c, STATUS_NO_DEVICE_SUPPORT, &[]);
        }
        let s = status();
        self.refresh(&s);
        let result = if !c.set {
            STATUS_SUCCESS
        } else {
            match c.cid {
                RADIO_STATE => match u32_at(c.data, 0) {
                    Some(v @ (0 | 1)) => {
                        self.radio = v == 1;
                        STATUS_SUCCESS
                    }
                    _ => STATUS_INVALID_PARAMETERS,
                },
                CONNECT => match u32_at(c.data, 4) {
                    Some(v @ (0 | 1)) if u32_at(c.data, 0) == Some(0) => {
                        // shortcut: the service's APN is used, not the
                        // host's; pass it on once the socket takes one.
                        if self.set_data(v == 1) {
                            STATUS_SUCCESS
                        } else {
                            STATUS_FAILURE
                        }
                    }
                    _ => STATUS_INVALID_PARAMETERS,
                },
                // Automatic registration, or staying on the network in use.
                REGISTER_STATE => match u32_at(c.data, 8) {
                    Some(1) => STATUS_SUCCESS,
                    Some(0)
                        if registered(&s, self.radio)
                            && self.home.as_ref().map(|h| h.0.as_str())
                                == string_at(c.data, 0).as_deref() =>
                    {
                        STATUS_SUCCESS
                    }
                    Some(0) => STATUS_NO_DEVICE_SUPPORT,
                    _ => STATUS_INVALID_PARAMETERS,
                },
                // Signal reporting and the subscribe list are accepted as is,
                // attach follows registration.
                SIGNAL_STATE | PACKET_SERVICE | DEVICE_SERVICE_SUBSCRIBE_LIST => STATUS_SUCCESS,
                _ => STATUS_NO_DEVICE_SUPPORT,
            }
        };
        let s = if c.set { status() } else { s };
        let info = if result == STATUS_SUCCESS {
            self.answer(c.cid, &s)
        } else {
            Vec::new()
        };
        if WATCHED.contains(&c.cid) && result == STATUS_SUCCESS {
            self.sent.insert(c.cid, info.clone());
        }
        done(c, result, &info)
    }

    fn handle(&mut self, msg: &[u8]) -> Option<Vec<u8>> {
        Some(match parse(msg)? {
            Message::Open { txn } => {
                self.open = true;
                self.sent.clear();
                open_done(txn)
            }
            Message::Close { txn } => {
                self.open = false;
                close_done(txn)
            }
            Message::Command(_) | Message::Unsupported { .. } if !self.open => {
                not_opened(u32_at(msg, 8)?)
            }
            Message::Command(c) => self.command(&c),
            Message::Unsupported { txn } => unsupported(txn),
        })
    }

    /// Indications for every watched answer that changed since it was sent.
    fn changes(&mut self) -> Vec<Vec<u8>> {
        let s = status();
        self.refresh(&s);
        let mut out = Vec::new();
        for cid in WATCHED {
            let info = self.answer(cid, &s);
            if self.sent.get(&cid) != Some(&info) {
                out.push(indicate(cid, &info));
                self.sent.insert(cid, info);
            }
        }
        out
    }
}

fn run(wwan: String) -> Result<()> {
    // The WWAN device appears once the service has prepared the modem.
    let mut port = loop {
        match create(&wwan) {
            Err(e)
                if e.root_cause()
                    .downcast_ref::<io::Error>()
                    .and_then(io::Error::raw_os_error)
                    == Some(libc::ENODEV) =>
            {
                sleep(Duration::from_secs(1))
            }
            other => break other?,
        }
    };
    let mut r = Responder {
        wwan,
        open: false,
        radio: true,
        sent: HashMap::new(),
        home: None,
        asked: None,
    };
    let mut buf = vec![0u8; LIMIT];
    loop {
        let mut pfd = libc::pollfd {
            fd: port.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // shortcut: the status file is polled each second; follow the
        // socket's event stream if that ever lags.
        // SAFETY: one valid pollfd.
        if unsafe { libc::poll(&mut pfd, 1, 1000) } > 0 {
            let len = port.read(&mut buf)?;
            if let Some(reply) = r.handle(&buf[..len]) {
                port.write_all(&reply)?;
            }
        }
        if r.open {
            for msg in r.changes() {
                port.write_all(&msg)?;
            }
        }
    }
}

fn main() -> ExitCode {
    let wwan = env::args().nth(1).unwrap_or_else(|| "wwan0".into());
    match run(wwan) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("cellular-mbim: {e:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn responder() -> Responder {
        Responder {
            wwan: "wwan0".into(),
            open: false,
            radio: true,
            sent: HashMap::new(),
            home: None,
            asked: None,
        }
    }

    #[test]
    fn answers_registration_from_status() {
        let r = responder();
        let s = json!({"modem_state":"ready","sim_lock":"ready","registered":true,"rat":"4G","signal":50});
        let reg = r.answer(REGISTER_STATE, &s);
        assert_eq!(reg.len(), 48);
        assert_eq!(u32_at(&reg, 4), Some(3));
        assert_eq!(u32_at(&reg, 12), Some(0x20));
        assert_eq!(u32_at(&r.answer(SIGNAL_STATE, &s), 0), Some(15));
        assert_eq!(u32_at(&r.answer(SUBSCRIBER_READY_STATUS, &s), 0), Some(1));
        let absent = json!({"modem_state":"ready","sim_lock":"absent"});
        assert_eq!(
            u32_at(&r.answer(SUBSCRIBER_READY_STATUS, &absent), 0),
            Some(2)
        );
        assert_eq!(u32_at(&r.answer(REGISTER_STATE, &absent), 4), Some(1));
    }

    #[test]
    fn needs_open_first() {
        let mut r = responder();
        let cmd = |cid: u32| {
            let mut m = Vec::new();
            for v in [COMMAND, 48, 9, 1, 0] {
                m.extend(v.to_le_bytes());
            }
            m.extend(BASIC_CONNECT);
            for v in [cid, 0, 0] {
                m.extend(v.to_le_bytes());
            }
            m
        };
        let reply = r.handle(&cmd(RADIO_STATE)).unwrap();
        assert_eq!(u32_at(&reply, 0), Some(0x8000_0004));
        let mut open = Vec::new();
        for v in [OPEN, 16, 1, 4096] {
            open.extend(v.to_le_bytes());
        }
        assert_eq!(u32_at(&r.handle(&open).unwrap(), 0), Some(0x8000_0001));
        let reply = r.handle(&cmd(RADIO_STATE)).unwrap();
        assert_eq!(u32_at(&reply, 0), Some(0x8000_0003));
        assert_eq!(u32_at(&reply, 40), Some(STATUS_SUCCESS));
        let reply = r.handle(&cmd(99)).unwrap();
        assert_eq!(u32_at(&reply, 40), Some(STATUS_NO_DEVICE_SUPPORT));
    }

    #[test]
    fn names_the_primary_provider() {
        let xml = br#"<serviceproviders><country code="us">
            <provider><name>Other</name><gsm><network-id mcc="310" mnc="240"/>
              <apn value="x"><name>Data</name></apn></gsm></provider>
            <provider primary="true"><name>A&amp;B</name><gsm>
              <network-id mcc="310" mnc="260"/><network-id mcc="310" mnc="240"/></gsm></provider>
            </country></serviceproviders>"#;
        assert_eq!(provider_name(xml, "310", "240").as_deref(), Some("A&B"));
        assert_eq!(provider_name(xml, "310", "999"), None);
        let only = br#"<c><provider><gsm><apn value="x"><name>Data</name></apn>
            <network-id mcc="001" mnc="01"/></gsm><name>Only</name></provider></c>"#;
        assert_eq!(provider_name(only, "001", "01").as_deref(), Some("Only"));
    }

    #[test]
    fn lists_the_network_in_use() {
        let mut r = responder();
        let s = json!({"modem_state":"ready","sim_lock":"ready","registered":true,"rat":"4G","signal":50});
        assert_eq!(r.answer(VISIBLE_PROVIDERS, &s), 0u32.to_le_bytes());
        r.home = Some(("310240".into(), "T-Mobile".into()));
        let list = r.answer(VISIBLE_PROVIDERS, &s);
        assert_eq!(u32_at(&list, 0), Some(1));
        let at = u32_at(&list, 4).unwrap() as usize;
        let one = &list[at..at + u32_at(&list, 8).unwrap() as usize];
        assert_eq!(string_at(one, 0).as_deref(), Some("310240"));
        assert_eq!(u32_at(one, 8), Some(0x19));
        assert_eq!(string_at(one, 12).as_deref(), Some("T-Mobile"));
        assert_eq!(u32_at(one, 20), Some(0x20));
        let reg = r.answer(REGISTER_STATE, &s);
        assert_eq!(string_at(&reg, 20).as_deref(), Some("310240"));
        assert_eq!(string_at(&reg, 28).as_deref(), Some("T-Mobile"));
        let off = json!({"modem_state":"ready","sim_lock":"ready","registered":false});
        assert_eq!(
            string_at(&r.answer(REGISTER_STATE, &off), 20).as_deref(),
            Some("")
        );
    }
}
