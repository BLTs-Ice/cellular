//! Offers the cellular service to ModemManager as an MBIM modem.
//!
//! Adds an MBIM port to the modem's WWAN device through /dev/wwan_userport
//! and answers it from the service's status and control socket. The service
//! keeps configuring the data link itself; this only reports it. Calls and
//! messages are not offered, and neither are identifiers the status leaves
//! out (IMEI, IMSI, ICCID, operator).
mod proto;

use anyhow::{ensure, Context, Result};
use cellular::{board::snapshot, LIMIT, RUN};
use proto::*;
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
const REGISTER_STATE: u32 = 9;
const PACKET_SERVICE: u32 = 10;
const SIGNAL_STATE: u32 = 11;
const CONNECT: u32 = 12;
const IP_CONFIGURATION: u32 = 15;
const DEVICE_SERVICES: u32 = 16;
const DEVICE_SERVICE_SUBSCRIBE_LIST: u32 = 19;
const ANSWERED: [u32; 11] = [
    DEVICE_CAPS,
    SUBSCRIBER_READY_STATUS,
    RADIO_STATE,
    PIN,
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

/// One request to the service. True when it answers ok.
fn control(line: &str) -> Result<bool> {
    let mut stream = UnixStream::connect(Path::new(RUN).join("control.sock"))
        .context("cellular service unavailable")?;
    stream.set_read_timeout(Some(Duration::from_secs(430)))?;
    stream.write_all(format!("{line}\n").as_bytes())?;
    let mut reply = Vec::new();
    BufReader::new(stream)
        .take(LIMIT as u64)
        .read_until(b'\n', &mut reply)?;
    let reply = String::from_utf8_lossy(&reply);
    Ok(reply.trim_end() == "ok" || reply.starts_with("ok "))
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
}

impl Responder {
    fn answer(&self, cid: u32, s: &Value) -> Vec<u8> {
        let reg = registered(s, self.radio);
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
                    .string("")
                    .string("")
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
            SIGNAL_STATE => {
                let rssi = match s["signal"].as_u64() {
                    Some(p) if self.radio && s["modem_state"] == "ready" => {
                        (p.min(100) * 31 / 100) as u32
                    }
                    _ => 99,
                };
                Info::new(20)
                    .u32(rssi)
                    .u32(99)
                    .u32(0)
                    .u32(0)
                    .u32(0)
                    .finish()
            }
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
                // Signal reporting and the subscribe list are accepted as is,
                // attach follows registration.
                SIGNAL_STATE | PACKET_SERVICE | DEVICE_SERVICE_SUBSCRIBE_LIST => STATUS_SUCCESS,
                _ => STATUS_NO_DEVICE_SUPPORT,
            }
        };
        let s = status();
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
}
