//! A scripted modem on the far end of the RPC port, and a phone around it.
//! It keeps what a real one keeps while the service or the driver restarts:
//! its data sessions and its calls. All identities are synthetic.
use super::*;
use crate::{apn::Apn, carrier::Plmn, service::host::Host};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::Ipv4Addr,
    os::fd::{BorrowedFd, OwnedFd},
    sync::{Arc, Mutex, MutexGuard},
    thread::JoinHandle,
};

pub(super) const INTERNET: &str = "data.example";
/// The modem answers at once, so that time can pass faster while waiting.
pub(super) const PACE: f64 = 8.;
/// How long the modem takes to close a session after it has agreed to. The
/// access point stays occupied until then.
const CLOSING: f64 = 0.2;

/// What the modem knows and how it behaves.
pub(super) struct Cell {
    /// Powered, but it answers nothing, like after a lost sleep.
    pub silent: bool,
    /// Hold back the answers to this request. Others are answered.
    pub late: Option<(Key, f64)>,
    /// Requests to end or begin a session get lost on the way.
    pub silent_stop: bool,
    pub silent_start: bool,
    /// Reject these requests outright.
    pub reject: BTreeSet<Key>,
    /// Never report these sessions as active.
    pub unreachable: bool,
    /// Accept the request for a session, and then report that it has failed
    /// for this cause.
    pub fails: Option<u32>,
    /// The modem refuses IMS sessions.
    pub no_ims: bool,
    /// P-CSCF addresses returned in the IMS activation PCO.
    pub ims_proxies: Vec<&'static str>,
    /// Optional scripted replies for cell info queries `(9, 263)` / `(9, 265)`.
    pub cell_info: BTreeMap<Key, Vec<Field>>,
    /// Deliver one unsolicited registration update before the specified reply.
    pub registration_before: BTreeMap<Key, Vec<Field>>,
    /// The home network accepts IPv4 sessions only.
    pub ipv4_only: bool,
    /// An occupied APN already refuses the request for an IPv4 session.
    pub strict: bool,
    pub registered: bool,
    /// The network it is registered on. That is not roaming for the card.
    pub serving: Plmn,
    /// The network carries data only.
    pub packet_only: bool,
    /// The network types in use: 2G, 3G and LTE.
    pub modes: [u32; 3],
    /// Requests to change them get lost.
    pub silent_modes: bool,
    /// What it reports about its activation. Zero is active.
    pub activation: u8,
    pub rat: u32,
    pub sessions: BTreeMap<u32, String>,
    closing: BTreeSet<u32>,
    /// After a call on 2G it takes this much longer to close them.
    pub slow_end: f64,
    pub next: u32,
    /// Numbers of closed sessions are used again.
    pub reuse: bool,
    pub calls: BTreeSet<u8>,
    pub asked: Vec<Key>,
    /// The identity on the card, as in EF_IMSI.
    pub identity: [u8; 9],
    /// Equivalent home PLMNs on the card, as in EF_EHPLMN (0x6fd9).
    pub ehplmn: Vec<u8>,
    /// Another modem, which refuses what it does not know.
    pub other: Option<other::Known>,
}

impl Cell {
    pub fn count(&self, key: Key) -> usize {
        self.asked.iter().filter(|&&k| k == key).count()
    }
    /// On 2G a call takes the place of the data.
    fn suspended(&self) -> bool {
        self.rat == 1 && !self.calls.is_empty()
    }
    fn reply(&mut self, f: &Frame) -> Vec<(Key, Vec<Field>)> {
        let answer = (f.key.0, f.key.1 + 256);
        let ok = || int(1, 0);
        match f.key {
            // One-way requests.
            (9, 258) | (4, 260) => vec![],
            (9, 263) | (9, 265) => {
                if let Some(fields) = self.cell_info.get(&f.key) {
                    let mut reply = vec![ok()];
                    reply.extend(fields.iter().cloned());
                    vec![(answer, reply)]
                } else if f.key == (9, 263) {
                    let mut cell = vec![0u8; 20];
                    cell[2..4].copy_from_slice(&self.serving.mcc.to_le_bytes());
                    cell[4..6].copy_from_slice(&self.serving.mnc.to_le_bytes());
                    cell[6..8].copy_from_slice(&2u16.to_le_bytes());
                    cell[8..12].copy_from_slice(&0x1234u32.to_le_bytes());
                    cell[12..16].copy_from_slice(&0x00ab_cdefu32.to_le_bytes());
                    vec![(answer, vec![ok(), field(16, cell)])]
                } else {
                    vec![(answer, vec![ok()])]
                }
            }
            (1, 269) => vec![(answer, vec![int(1, 4)])],
            (1, 18) => {
                let mut ack = [0; 8];
                ack[..4].copy_from_slice(&((1u32 << 26) | (18 << 15)).to_le_bytes());
                vec![((1, 10), vec![field(1, ack)])]
            }
            (1, 271) => {
                let mut mode = [0; 24];
                mode[8] = 1;
                vec![(answer, vec![field(1, mode)])]
            }
            (11, 258) => {
                let mut card = vec![
                    ok(),
                    int(3, 5),
                    int(4, 2),
                    int(17, 3),
                    int(19, 2),
                    field(21, [3, 3, 10, 10]),
                ];
                // The XMM7560 does not say who the subscriber is.
                if self.other.is_none() {
                    card.push(field(15, self.identity));
                }
                vec![(answer, card)]
            }
            (11, 274) => {
                let file = match u16::from_le_bytes(f.get(5).try_into().unwrap()) {
                    0x6f07 => self.identity.to_vec(),
                    0x6fd9 if !self.ehplmn.is_empty() => self.ehplmn.clone(),
                    0x6fd9 => return vec![(answer, vec![int(3, 1)])],
                    _ => vec![0, 0, 0, 2],
                };
                let head = [file.len() as u8, 0, 0, 0];
                vec![(
                    answer,
                    vec![int(3, 0), field(4, [&head[..], &file].concat())],
                )]
            }
            (63, 263) => {
                let mut table = vec![0; 8];
                table[4] = 1;
                vec![
                    (answer, vec![int(1, 0)]),
                    (
                        (63, 775),
                        vec![field(1, [self.activation]), field(8, table)],
                    ),
                ]
            }
            (63, 264) => {
                // The second ticket convinces a modem that was restricted.
                if self.count(f.key) > 1 && self.activation == 1 {
                    self.activation = 0;
                }
                vec![
                    (answer, vec![int(1, 0)]),
                    ((63, 775), vec![field(1, [self.activation])]),
                ]
            }
            (7, 283) => vec![(answer, self.registration())],
            (7, 280) => vec![(answer, vec![ok(), int(3, 0)])],
            (8, 259) => {
                let modes = self.modes.map(u32::to_le_bytes).concat();
                vec![(answer, vec![ok(), field(3, modes)])]
            }
            (8, 258) => {
                self.modes = [1, 2, 3].map(|i| word(f.get(3), i * 4).unwrap());
                // The modem moves to the best network that is left.
                self.rat = (1..=3).rfind(|&n| self.modes[n - 1] == 1).unwrap() as u32;
                vec![(answer, vec![ok(), int(3, 1)])]
            }
            (4, 266) => vec![(
                answer,
                vec![ok(), int(3, 0), field(5, b"+15550100000\0".to_vec())],
            )],
            (4, 262) => {
                let sent = self.count(f.key) as u8;
                vec![(answer, vec![ok(), int(3, 541), field(4, [sent])])]
            }
            (3, 258) => self.start(answer, f),
            (3, 259) => {
                let id = f.num(3).unwrap();
                let open = self.sessions.contains_key(&id) && self.closing.insert(id);
                let mut answers = vec![(answer, ints(&[(1, 0), (3, u32::from(!open)), (5, id)]))];
                if open {
                    answers.push(((3, 770), ints(&[(1, 0), (2, id)])));
                }
                answers
            }
            (3, 264) => {
                let known = self.sessions.contains_key(&f.num(3).unwrap());
                vec![(answer, ints(&[(1, 0), (3, u32::from(!known))]))]
            }
            (2, 257) => {
                self.calls.insert(1);
                vec![
                    (answer, vec![ok(), int(4, 0), field(3, [1])]),
                    ((2, 783), vec![field(2, [1]), int(3, 0)]),
                ]
            }
            (2, 259) => vec![
                (answer, vec![ok(), int(4, 0)]),
                ((2, 772), vec![field(2, f.get(3).to_vec())]),
            ],
            (2, 258) => {
                let id = f.get(4)[0];
                if !self.calls.remove(&id) {
                    return vec![(answer, ints(&[(1, 0), (5, 1), (6, 39)]))];
                }
                vec![
                    (answer, vec![ok(), int(5, 0)]),
                    ((2, 774), vec![field(2, [id]), int(3, 16)]),
                ]
            }
            _ => vec![(answer, vec![ok()])],
        }
    }
    fn registration(&self) -> Vec<Field> {
        let mut network = self.serving.mcc.to_le_bytes().to_vec();
        network.extend(self.serving.mnc.to_le_bytes());
        network.extend(u32::from(self.serving.width == 3).to_le_bytes());
        network.extend(self.rat.to_le_bytes());
        let state = |there| if there { 0 } else { 10 };
        vec![
            int(1, 0),
            int(3, state(self.registered && !self.packet_only)),
            int(6, state(self.registered)),
            field(11, network),
            int(13, 0),
        ]
    }
    fn start(&mut self, answer: Key, f: &Frame) -> Vec<(Key, Vec<Field>)> {
        let name = f.get(4).split(|&b| b == 0).next().unwrap();
        let apn = String::from_utf8(name.to_vec()).unwrap();
        let free = (0..).find(|n| !self.sessions.contains_key(n));
        let id = free.filter(|_| self.reuse).unwrap_or(self.next);
        let dual = f.num(5) == Some(3);
        let taken = self.sessions.values().any(|v| *v == apn);
        if (taken && self.strict && !dual) || (self.no_ims && apn == "ims") {
            return vec![(answer, ints(&[(1, 0), (3, 1)]))];
        }
        self.next = self.next.max(id + 1);
        let mut out = vec![(answer, ints(&[(1, 0), (3, 0), (5, id)]))];
        let cause = if taken || (dual && self.ipv4_only && apn != "ims") {
            // An earlier session still holds this APN: the modem accepts
            // the request and then reports an empty activation.
            Some(50)
        } else {
            self.fails
        };
        if let Some(cause) = cause {
            let mut refused = ints(&[(1, 0), (2, id), (4, 1), (17, u32::MAX)]);
            let mut reason = [0, 0, 0, 0, 1, 0, 0, 0];
            reason[..4].copy_from_slice(&cause.to_le_bytes());
            refused.extend([field(5, [0; 24]), field(6, [0; 101]), field(16, reason)]);
            self.sessions.insert(id, String::new());
            out.push(((3, 769), refused));
            return out;
        }
        self.sessions.insert(id, apn.clone());
        if !self.unreachable {
            out.push(((3, 769), active_with(id, &apn, &self.ims_proxies)));
        }
        out
    }
}

/// The report of a session that carries traffic.
pub(super) fn active(id: u32, apn: &str) -> Vec<Field> {
    active_with(id, apn, &["2001:db8::4"])
}

fn active_with(id: u32, apn: &str, ims_proxies: &[&str]) -> Vec<Field> {
    if apn == "ims" {
        let record = |ip: &str| {
            let mut data = 2u32.to_le_bytes().to_vec();
            data.extend(ip.parse::<std::net::Ipv6Addr>().unwrap().octets());
            data.extend([0; 4]);
            data
        };
        let mut name = vec![0; 101];
        name[..3].copy_from_slice(b"ims");
        let mut pco = vec![0; 1152];
        pco[232..236].copy_from_slice(&(ims_proxies.len() as u32).to_le_bytes());
        for (i, ip) in ims_proxies.iter().enumerate() {
            let start = 236 + 24 * i;
            pco[start..start + 24].copy_from_slice(&record(ip));
        }
        let mut fields = ints(&[(1, 0), (2, id), (3, u32::MAX), (4, 0), (15, 1), (21, 1)]);
        fields.extend([field(5, record("fe80::7")), field(6, name), field(22, pco)]);
        return fields;
    }
    let mut address = [0; 24];
    address[0] = 1;
    address[4..8].copy_from_slice(&[10, 0, 0, 1]);
    vec![
        int(1, 0),
        int(2, id),
        int(4, 0),
        field(5, address),
        field(6, format!("{apn}\0").into_bytes()),
    ]
}

/// The phone around the modem, as far as the service can see it.
#[derive(Default)]
pub(super) struct Phone {
    port: Option<&'static str>,
    line: Option<UnixStream>,
    far: Option<UnixStream>,
    since: u64,
    pub linked: Option<Value>,
    pub helpers: Vec<String>,
    pub busy: bool,
    /// A new binding of the driver gets a silent modem to answer again.
    pub revive: bool,
    /// The driver does not open the port of a silent modem and removes it.
    pub tells: bool,
    /// Every opened port is lost at the first use.
    pub hangs_up: bool,
    pub opened: u32,
    /// The packet counters of the data link.
    pub statistics: PathBuf,
    /// The Wi-Fi interface has an address.
    pub wifi: bool,
    /// The screen is off.
    pub dark: bool,
    /// The phone has no activation ticket.
    pub no_ticket: bool,
    /// The far ends of the channels to the IMS workers, one after another.
    pub workers: Vec<Arc<Worker>>,
}

/// An IMS worker, played by the test: the channel for its commands, and
/// those for the SIM, which it only keeps open.
pub(super) struct Worker(socket2::Socket, Vec<OwnedFd>);
impl Worker {
    pub fn say(&self, v: Value) -> Result<()> {
        self.0.send(&serde_json::to_vec(&v)?)?;
        Ok(())
    }
    /// The channels that this worker would use for the SIM are still open.
    pub fn cards(&self) -> usize {
        self.1.len()
    }
    pub fn call(&self, state: &str) -> Result<()> {
        self.say(json!({"kind":"call","state":state,"direction":"incoming",
            "number":"+15550100000"}))
    }
    /// The commands since the last time.
    pub fn told(&self) -> Vec<String> {
        let mut out = vec![];
        let mut buf = [std::mem::MaybeUninit::uninit(); 4096];
        while let Ok(n) = self.0.recv_with_flags(&mut buf, libc::MSG_DONTWAIT) {
            if n == 0 {
                break;
            }
            // SAFETY: recv has initialized the first n bytes.
            let bytes: Vec<_> = buf[..n]
                .iter()
                .map(|b| unsafe { b.assume_init() })
                .collect();
            out.push(String::from_utf8_lossy(&bytes).into_owned());
        }
        out
    }
}

#[derive(Clone)]
pub(super) struct Modem {
    cell: Arc<Mutex<Cell>>,
    phone: Arc<Mutex<Phone>>,
}

impl Modem {
    pub fn new() -> Result<Self> {
        let modem = Self {
            cell: Arc::new(Mutex::new(Cell {
                silent: false,
                late: None,
                silent_stop: false,
                silent_start: false,
                reject: BTreeSet::new(),
                unreachable: false,
                fails: None,
                no_ims: false,
                ims_proxies: vec!["2001:db8::4"],
                cell_info: BTreeMap::new(),
                registration_before: BTreeMap::new(),
                ipv4_only: false,
                strict: false,
                registered: true,
                serving: Plmn {
                    mcc: 1,
                    mnc: 7,
                    width: 2,
                },
                packet_only: false,
                modes: [1; 3],
                silent_modes: false,
                activation: 0,
                rat: 3,
                sessions: BTreeMap::new(),
                closing: BTreeSet::new(),
                slow_end: 0.,
                next: 0,
                reuse: false,
                calls: BTreeSet::new(),
                asked: Vec::new(),
                identity: [8, 0x09, 0x10, 0x70, 0, 0, 0, 0, 0],
                ehplmn: Vec::new(),
                other: None,
            })),
            phone: Arc::default(),
        };
        modem.plug()?;
        Ok(modem)
    }
    pub fn cell(&self) -> MutexGuard<'_, Cell> {
        self.cell.lock().unwrap()
    }
    pub fn phone(&self) -> MutexGuard<'_, Phone> {
        self.phone.lock().unwrap()
    }
    /// The driver creates a new port. The modem itself is the same.
    pub fn plug(&self) -> Result<()> {
        let (line, far) = UnixStream::pair()?;
        let mut phone = self.phone();
        phone.port = Some(RPC);
        phone.line = Some(line);
        phone.far = Some(far.try_clone()?);
        phone.since = (wall_time() * 1e9) as u64;
        drop(phone);
        let cell = self.cell.clone();
        std::thread::spawn(move || serve(&cell, far));
        Ok(())
    }
    /// The port goes away, as if the driver had been removed.
    pub fn unplug(&self) {
        let mut phone = self.phone();
        phone.port = None;
        if let Some(line) = phone.line.take() {
            let _ = line.shutdown(Shutdown::Both);
        }
        phone.far = None;
    }
    /// The modem lost its power: only the boot ROM is left of it.
    pub fn reset(&self) {
        self.unplug();
        self.phone().port = Some(cellular::board::ROM);
        let mut cell = self.cell();
        cell.sessions.clear();
        cell.closing.clear();
        cell.calls.clear();
        cell.next = 0;
    }
    pub fn tell(&self, key: Key, fields: Vec<Field>) -> Result<()> {
        let far = self
            .phone()
            .far
            .as_ref()
            .context("unplugged")?
            .try_clone()?;
        Port::new(File::from(OwnedFd::from(far)))?.send(key, fields, Some(0))?;
        Ok(())
    }
    /// The network ends a session.
    pub fn hang_session(&self, apn: &str) -> Result<()> {
        let mut cell = self.cell();
        let id = *cell.sessions.iter().find(|(_, v)| *v == apn).unwrap().0;
        cell.sessions.remove(&id);
        drop(cell);
        self.tell((3, 770), ints(&[(1, 0), (2, id)]))
    }
    pub fn ring(&self, id: u8) -> Result<()> {
        self.cell().calls.insert(id);
        self.tell(
            (2, 775),
            vec![field(2, [id]), field(4, b"+15550100000\0".to_vec())],
        )
    }
}

fn serve(cell: &Arc<Mutex<Cell>>, far: UnixStream) {
    pace::set(PACE);
    let Ok(mut port) = Port::new(File::from(OwnedFd::from(far))) else {
        return;
    };
    while let Ok(f) = port.read(now() + 600.) {
        let mut state = cell.lock().unwrap();
        state.asked.push(f.key);
        if state.silent {
            continue;
        }
        if state.reject.contains(&f.key) || !state.knows(&f) {
            let _ = port.send((1, 15), vec![], Some(f.trx));
            continue;
        }
        if (state.silent_stop && f.key == (3, 259))
            || (state.silent_start && f.key == (3, 258))
            || (state.silent_modes && f.key == (8, 258))
        {
            continue;
        }
        let mut answers = state.reply(&f);
        if let Some(update) = state.registration_before.remove(&f.key) {
            if port.send((7, 769), update, Some(0)).is_err() {
                return;
            }
        }
        let late = state.late.filter(|(key, _)| *key == f.key);
        drop(state);
        if f.key == (3, 259) && answers.len() == 2 {
            let (cell, file) = (cell.clone(), port.file.try_clone().unwrap());
            let (id, report) = (f.num(3).unwrap(), answers.split_off(1));
            std::thread::spawn(move || {
                pace::set(PACE);
                nap(CLOSING);
                // The network learns of the end only after the call.
                if cell.lock().unwrap().suspended() {
                    while cell.lock().unwrap().suspended() {
                        nap(0.1);
                    }
                    let more = cell.lock().unwrap().slow_end;
                    nap(more);
                }
                let mut state = cell.lock().unwrap();
                state.sessions.remove(&id);
                state.closing.remove(&id);
                drop(state);
                reply(&mut Port::new(file).unwrap(), 0, report)
            });
        }
        if let Some((_, delay)) = late {
            let file = port.file.try_clone().unwrap();
            std::thread::spawn(move || {
                pace::set(PACE);
                nap(delay);
                reply(&mut Port::new(file).unwrap(), f.trx, answers)
            });
        } else if reply(&mut port, f.trx, answers).is_err() {
            return;
        }
    }
}
/// The first one is the answer. The others report what has happened.
fn reply(port: &mut Port, trx: u16, answers: Vec<(Key, Vec<Field>)>) -> Result<()> {
    for (i, (key, fields)) in answers.into_iter().enumerate() {
        port.send(key, fields, Some(if i == 0 { trx } else { 0 }))?;
    }
    Ok(())
}

impl Host for Modem {
    fn present(&self, _: &Board, port: &str) -> bool {
        self.phone().port == Some(port)
    }
    fn open(&self, _: &Board) -> Result<File> {
        if self.phone().tells && self.cell().silent {
            self.unplug();
            return Err(std::io::Error::from_raw_os_error(libc::EIO).into());
        }
        let mut phone = self.phone();
        phone.opened += 1;
        if phone.hangs_up {
            let (line, _) = UnixStream::pair()?;
            return Ok(File::from(OwnedFd::from(line)));
        }
        let line = phone.line.as_ref().context("no port")?.try_clone()?;
        Ok(File::from(OwnedFd::from(line)))
    }
    // A socket has no change time. The device node of a port has one.
    fn generation(&self, _: &Port) -> Result<Value> {
        Ok(json!([1, 2, self.phone().since]))
    }
    fn known(&self, _: &Board) -> bool {
        true
    }
    fn busy(&self) -> bool {
        self.phone().busy
    }
    fn ticket(&self) -> Result<Vec<u8>> {
        if self.phone().no_ticket {
            return Err(std::io::Error::from_raw_os_error(libc::ENOENT).into());
        }
        Ok(vec![0; 2050])
    }
    fn apn(&self, _: Plmn) -> Result<Apn> {
        Apn::parse(INTERNET)
    }
    fn configure(&self, record: &Value) -> Result<()> {
        self.phone().linked = Some(record.clone());
        Ok(())
    }
    fn clear(&self, _: &Board) {
        self.phone().linked = None;
    }
    fn statistics(&self) -> Result<PathBuf> {
        Ok(self.phone().statistics.clone())
    }
    fn wifi(&self) -> Option<(String, Ipv4Addr)> {
        let up = self.phone().wifi;
        up.then(|| ("wlan0".to_owned(), Ipv4Addr::new(192, 0, 2, 42)))
    }
    fn dark(&self) -> bool {
        self.phone().dark
    }
    fn room_for_ims(&self) -> Result<()> {
        ensure!(self.phone().linked.is_some(), "missing-main-link");
        Ok(())
    }
    fn worker(&self, channels: &[RawFd]) -> Result<Child> {
        // SAFETY: the caller keeps the descriptors open during this call.
        let own = |fd: &RawFd| unsafe { BorrowedFd::borrow_raw(*fd) }.try_clone_to_owned();
        let cards = channels[1..].iter().map(own).collect::<Result<_, _>>()?;
        let worker = Arc::new(Worker(own(&channels[0])?.into(), cards));
        // The identity and the link come first.
        assert_eq!(worker.told().len(), 1);
        self.phone().workers.push(worker);
        Ok(std::process::Command::new("/usr/bin/sleep")
            .arg("600")
            .spawn()?)
    }
    fn helper(&self, mode: &str, _: u32) -> std::io::Result<Child> {
        let mut phone = self.phone();
        phone.helpers.push(mode.to_owned());
        let (revive, tells) = (phone.revive, phone.tells);
        drop(phone);
        if mode == "--restart" {
            self.unplug();
            if revive {
                self.cell().silent = false;
            }
            if revive || !tells {
                self.plug().expect("socket pair");
            }
        }
        if mode == "--probe-link" {
            // Two servers get four seconds each to answer.
            let cell = self.cell();
            let there = !cell.suspended() && cell.sessions.values().any(|v| v == INTERNET);
            drop(cell);
            let script = if there { "exit 0" } else { "sleep 1; exit 75" };
            return std::process::Command::new("/usr/bin/sh")
                .args(["-c", script])
                .spawn();
        }
        std::process::Command::new("/usr/bin/true").spawn()
    }
}

/// A running service with its socket, its files and the modem.
pub(super) struct Rig {
    pub s: Service,
    pub modem: Modem,
    pub server: UnixListener,
    pub dir: TempDir,
    /// This phone can use VoLTE and Wi-Fi Calling.
    ims: bool,
}

impl Rig {
    pub fn new() -> Result<Self> {
        Self::paced(PACE)
    }
    pub fn paced(times: f64) -> Result<Self> {
        Self::phone(times, false)
    }
    pub fn with_ims(times: f64) -> Result<Self> {
        Self::phone(times, true)
    }
    fn phone(times: f64, ims: bool) -> Result<Self> {
        pace::set(times);
        let modem = Modem::new()?;
        let dir = tempdir()?;
        for name in ["run", "state", "link"] {
            fs::create_dir(dir.path().join(name))?;
        }
        for name in ["rx_packets", "tx_packets"] {
            fs::write(dir.path().join("link").join(name), "1\n")?;
        }
        modem.phone().statistics = dir.path().join("link");
        let server = UnixListener::bind(dir.path().join("control.sock"))?;
        server.set_nonblocking(true)?;
        Ok(Self {
            s: service(dir.path(), &modem, ims)?,
            modem,
            server,
            dir,
            ims,
        })
    }
    /// A new instance of the service finds the files of the previous one.
    pub fn restart(&mut self) -> Result<()> {
        self.s = service(self.dir.path(), &self.modem, self.ims)?;
        Ok(())
    }
    /// Wait for the next IMS worker and let it register.
    pub fn registered(&mut self, access: &str) -> Result<Arc<Worker>> {
        let workers = self.modem.phone().workers.len();
        let modem = self.modem.clone();
        self.until(60., |_| modem.phone().workers.len() > workers)?;
        let worker = self.modem.phone().workers.last().unwrap().clone();
        worker.say(json!({"kind":"ready"}))?;
        self.until(5., |s| s.state["ims"] == access)?;
        Ok(worker)
    }
    pub fn connect(&self) -> Result<UnixStream> {
        let stream = UnixStream::connect(self.dir.path().join("control.sock"))?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        Ok(stream)
    }
    /// Another program, which talks to the service while it is busy. It
    /// returns the reply and how long that took.
    pub fn client(&self, after: f64, line: &[u8]) -> JoinHandle<(String, f64)> {
        let path = self.dir.path().join("control.sock");
        let line = line.to_vec();
        std::thread::spawn(move || {
            pace::set(PACE);
            nap(after);
            let mut stream = UnixStream::connect(path).unwrap();
            let start = now();
            stream.write_all(&line).unwrap();
            let mut reply = String::new();
            BufReader::new(stream).read_line(&mut reply).unwrap();
            (reply, now() - start)
        })
    }
    pub fn turn(&mut self) -> Result<()> {
        self.s.turn(&self.server, 0.05)
    }
    /// Run the event loop until `done`. Returns the time it took.
    pub fn until(&mut self, seconds: f64, done: impl Fn(&Service) -> bool) -> Result<f64> {
        let start = now();
        while !done(&self.s) {
            ensure!(
                now() - start < seconds,
                "not reached within {seconds} s: {}",
                self.s.state
            );
            self.turn()?;
        }
        Ok(now() - start)
    }
    /// Run the event loop for a while.
    pub fn run(&mut self, seconds: f64) -> Result<()> {
        let end = now() + seconds;
        while now() < end {
            self.turn()?;
        }
        Ok(())
    }
    pub fn attached(&mut self) -> Result<()> {
        self.until(10., |s| s.state["registered"] == true).map(drop)
    }
}

fn service(dir: &Path, modem: &Modem, ims: bool) -> Result<Service> {
    let state = dir.join("state");
    let gid = state.metadata()?.gid();
    // The folder of a phone whose modem has a profile. See other.rs.
    let root = dir.join("root");
    let board = if root.exists() {
        Board::under(root, env!("CARGO_MANIFEST_DIR").into())
    } else {
        Board::system(dir.into())
    };
    let mut s = Service::new(board, dir.join("run"), state, gid, ims)?;
    s.host = Box::new(modem.clone());
    s.power.helper = &["/usr/bin/cat"];
    Ok(s)
}
