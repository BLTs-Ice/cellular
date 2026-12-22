//! Root owner. Only this event loop reads the RPC port. Child processes
//! never inherit it; they request SIM operations over a one-use local socket.
use crate::{
    ari::*,
    network,
    notice::{notice, Notice},
    packet::{self, Session, Stop},
    prepare,
    settings::settings,
    sms,
    sys::*,
    telephony::{self, Calls},
};
use anyhow::{bail, ensure, Context, Result};
use cellular::{
    board::{Board, RPC},
    RUN, STATE,
};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    fs::{self, File},
    io::Write,
    os::{
        fd::{AsRawFd, RawFd},
        unix::net::UnixStream,
    },
    path::{Path, PathBuf},
    process::Child,
    sync::atomic::{AtomicBool, Ordering},
};

mod contacts;
mod data;
mod health;
mod host;
pub(crate) mod ims;
mod outbox;
mod power;
mod radio;
mod region;
mod reporting;
mod sim;
mod socket;
mod start;
mod voice;

static RUNNING: AtomicBool = AtomicBool::new(true);
extern "C" fn shutdown(_: libc::c_int) {
    RUNNING.store(false, Ordering::Relaxed);
}
fn rat_limit(umts: bool, lte: bool) -> &'static str {
    match (umts, lte) {
        (false, false) => "2g",
        (true, false) => "3g",
        (true, true) => "4g",
        _ => "custom",
    }
}
fn update(v: &mut Value, patch: Value) {
    if let Value::Object(fields) = patch {
        v.as_object_mut().expect("status object").extend(fields);
    }
}

#[derive(Default)]
struct RadioState {
    sim: sim::Card,
    contacts: contacts::Session,
    /// The port is set up. Until then attach() goes on where it stopped.
    complete: bool,
    unlocked: bool,
    activation: Option<u8>,
    activate_at: f64,
    opened: f64,
    loaded: Option<bool>,
    probed: bool,
    pri_status: Option<u32>,
    ps_home: bool,
    card_changed: bool,
    serving: Option<radio::Serving>,
    roaming: bool,
    signal_time: f64,
    reports: reporting::Reporting,
    poll: f64,
    dtmf: VecDeque<u16>,
    sms: VecDeque<(u8, [u8; 4])>,
}
struct Subscriber {
    stream: UnixStream,
    sim_only: bool,
}

pub struct Service {
    board: Board,
    host: Box<dyn host::Host>,
    run: PathBuf,
    storage: PathBuf,
    gid: u32,
    port: Option<Port>,
    radio: RadioState,
    subscriber: Option<crate::carrier::CardKey>,
    data: Session,
    state: Value,
    written: Value,
    adopt: bool,
    calls: Calls,
    power: power::Power,
    attention: Option<power::Attention>,
    voice: voice::Voice,
    clients: Vec<socket::Client>,
    subscribers: Vec<Subscriber>,
    /// Where clients connect. It lives as long as the event loop.
    server: Option<RawFd>,
    sms_ref: u8,
    outbox: VecDeque<outbox::Outgoing>,
    retry: f64,
    region_at: f64,
    region_tries: u8,
    start: start::Start,
    /// How much longer the phone has been up than awake, as last seen.
    slept: f64,
    health: health::Health,
    ims: ims::Ims,
}

impl Service {
    fn new(
        board: Board,
        run: PathBuf,
        storage: PathBuf,
        gid: u32,
        supported: bool,
    ) -> Result<Self> {
        let prefs =
            cellular::board::snapshot(&storage.join("settings.json")).unwrap_or_else(|_| json!({}));
        let (umts, lte) = (prefs["umts"] != false, prefs["lte"] != false);
        let mut state = json!({
            "hardware":false,"modem":false,"modem_state":"off","registered":false,"data":false,
            "data_wanted":prefs["data"]==true,"reachable":null,
            "busy":"","error":"","rat":"","bars":0,"signal":0,
            "lte":lte,"umts":umts,"max":rat_limit(umts,lte),
            "lte_active":null,"umts_active":null,"gsm_active":null,"max_active":null,
            "radio_error":"","activation":"","busy_code":"","busy_arg":[],
            "error_code":"","error_arg":[],"radio_error_code":"","radio_error_arg":[],
            "call":"idle","call_id":null
        });
        let stop = run.join("pdp-stop.json");
        let book = if stop.try_exists()? {
            private_json(&stop)?
        } else {
            json!({})
        };
        let ims = ims::Ims::new(supported, &run, &storage, &mut state);
        let start = start::Start::load(&run);
        Ok(Self {
            board,
            host: Box::new(host::Phone),
            run,
            storage,
            gid,
            port: None,
            radio: RadioState::default(),
            subscriber: None,
            data: Session {
                book,
                retry_delay: 5,
                ..Session::default()
            },
            state,
            written: Value::Null,
            adopt: prefs.get("data").is_none(),
            calls: Calls::new(),
            power: power::Power::default(),
            attention: None,
            voice: voice::Voice::default(),
            clients: Vec::new(),
            subscribers: Vec::new(),
            server: None,
            sms_ref: 0,
            outbox: VecDeque::new(),
            retry: 0.0,
            region_at: 0.,
            region_tries: 0,
            start,
            slept: boot_time() - now(),
            health: health::Health::default(),
            ims,
        })
    }

    fn publish(&mut self) -> Result<()> {
        let p = self.board.detect();
        self.state["hardware"] = json!(p.is_some());
        self.state["modem_state"] = json!(self.modem_state());
        self.state["sim_lock"] = json!(self.radio.sim.status.lock.label());
        self.state["sim_pin_enabled"] = json!(self.radio.sim.status.enabled);
        self.state["capabilities"] = p
            .map(|v| v.capabilities(self.ims.supported && !self.radio.roaming))
            .unwrap_or_else(|| json!({"networks":[],"volte":false,"wifi_calling":false}));
        if self.written != self.state {
            write_json(&self.run.join("status.json"), &self.state, 0o644)?;
            self.written = self.state.clone();
        }
        Ok(())
    }
    fn message(&mut self, key: &str, msg: Notice) {
        self.state[key] = json!(msg.to_string());
        self.state[format!("{key}_code")] = json!(msg.code);
        self.state[format!("{key}_arg")] = json!(msg.args);
    }
    fn error(&mut self, err: &anyhow::Error) {
        // Never echo arbitrary modem input, credentials or network addresses.
        self.message("error", describe(err));
    }
    fn busy(&mut self, code: &'static str) -> Result<()> {
        self.message("busy", notice!(code));
        self.publish()
    }
    fn emit(&mut self, v: &Value) {
        let line = format!("{v}\n");
        self.subscribers.retain_mut(|c| {
            (c.sim_only && v["event"] != "sim") || c.stream.write_all(line.as_bytes()).is_ok()
        });
        if v["event"] == "call" {
            // Whatever the service is waiting for right now, the phone must
            // not go back to sleep in the meantime.
            self.stay_awake();
        }
    }
    fn stay_awake(&mut self) {
        self.power
            .hold(self.state["call"] != "idle" || self.start.awake());
    }
    /// The modem's messages up to now need nothing more from the phone.
    fn settled(&self) {
        if let Some(attention) = &self.attention {
            attention.done();
        }
    }
    fn call_state(&mut self) {
        let current = telephony::current(&self.calls);
        self.state["call"] = current.map_or_else(|| json!("idle"), |v| v["state"].clone());
        self.state["call_id"] = current.map_or(Value::Null, |v| v["id"].clone());
    }
    /// Circuit-switched speech needs the board's modem PCM link. An IMS
    /// call has its own media worker and never comes this way.
    fn bridge(&mut self) {
        let call = self.state["call_id"]
            .as_u64()
            // The modem numbers its own calls in one byte.
            .filter(|id| *id <= u64::from(u8::MAX) && self.state["call"] == "active")
            .filter(|_| self.board.detect().is_some_and(|b| b.voice_pcm));
        self.voice.call(call);
    }
    fn save_prefs(&self) -> Result<()> {
        let mut prefs = json!({"umts":self.state["umts"],"lte":self.state["lte"]});
        if !self.adopt {
            prefs["data"] = self.state["data_wanted"].clone();
        }
        write_json(&self.storage.join("settings.json"), &prefs, 0o644)
    }
    fn wanted(&mut self, on: bool) -> Result<()> {
        self.adopt = false;
        if !on {
            self.end_recovery()?;
        }
        self.state["data_wanted"] = json!(on);
        self.save_prefs()?;
        self.publish()
    }
    /// Calls that the modem itself controls. It numbers them in one byte.
    fn modem_calls(&self) -> usize {
        self.calls.range(..=u16::from(u8::MAX)).count()
    }
    /// The modem can no longer report how its calls end. An IMS call has
    /// its own worker, which decides about it.
    fn drop_calls(&mut self) {
        let modem = |id: &u16| *id <= u16::from(u8::MAX);
        while let Some(id) = self.calls.keys().copied().find(modem) {
            let call = self.calls.remove(&id).expect("listed");
            self.call_state();
            self.emit(
                &json!({"event":"call","id":call["id"],"direction":call["direction"],
                "state":"ended","number":call["number"],"cause":null}),
            );
        }
        self.call_state();
    }
    /// Work on the port failed. Only a lost port needs a new one. Anything
    /// else is repeated with the next poll and must not end a call.
    fn fault(&mut self, err: &anyhow::Error) {
        if err.is::<Lost>() {
            self.detach();
            self.message("error", notice!("modem_lost"));
        } else {
            eprintln!("cellular: {}", describe(err));
        }
    }
    fn detach(&mut self) {
        self.resume_reports();
        // Nobody would handle the event the modem wakes the phone for.
        self.power.wake(&self.board.wake_file(), false);
        // A reloaded driver has the next port ready within a moment. One
        // that never worked gets more time.
        self.retry = now() + if self.radio.complete { 0.3 } else { 3. };
        self.start.gone = now();
        self.port = None;
        self.attention = None;
        self.data.stop_owner = false;
        self.radio = RadioState::default();
        self.health.reset();
        update(
            &mut self.state,
            json!({"modem":false,"registered":false,"data":false,"reachable":null,
            "bars":0,"signal":0,"rat":"",
            "gsm_active":null,"lte_active":null,"umts_active":null,"max_active":null}),
        );
        self.drop_calls();
    }
    /// Open the port and set it up. A step that fails is repeated on the
    /// same port, because an indication may already have arrived on it.
    fn attach(&mut self) -> Result<()> {
        if self.radio.complete
            || self.radio.sim.waiting
            || self.start.running()
            || self.start.silent()
            || now() < self.retry
        {
            return Ok(());
        }
        if self.port.is_none() && (!self.host.present(&self.board, RPC) || self.host.busy()) {
            return Ok(());
        }
        self.retry = now() + 3.;
        if self.port.is_none() {
            let port = self.open_port()?;
            let generation = self.host.generation(&port)?;
            if self.data.generation != generation {
                self.data = Session::new(generation, self.data.book.clone())?;
            }
            self.attention = power::Attention::new(port.file.as_raw_fd());
            self.port = Some(port);
            self.radio = RadioState {
                opened: now(),
                ..RadioState::default()
            };
        }
        if self.state["modem"] != true {
            ensure!(
                self.request((1, 269), vec![], 3.)?.require(1)? == 4,
                notice!("modem_not_ready")
            );
            self.ask((1, 18), subscription(INDICATIONS))?;
            self.state["modem"] = json!(true);
            self.radio.sim.dirty = true;
            if !self
                .probe_sim()
                .is_ok_and(|s| s.lock == crate::sim_pin::Lock::Ready)
            {
                self.radio.sim.waiting = true;
                self.radio.poll = now() + 2.;
                return Ok(());
            }
        }
        self.finish_attach()
    }

    fn finish_attach(&mut self) -> Result<()> {
        let began = now();
        let activation = self.activate().unwrap_or("error");
        let checked = now();
        self.radio.activate_at = checked + 60.;
        self.state["activation"] = json!(activation);
        if !matches!(activation, "no-ticket" | "invalid-ticket") {
            settings(self, false);
        }
        self.radio.reports = reporting::Reporting::begin(
            self.port.as_mut().context(notice!("modem_not_connected"))?,
            &self.board,
        )?;
        let id = self.saved_cid().filter(|_| !self.data.closing());
        if id.is_none() && !self.data.closing() {
            self.close_leftover()?;
        }
        if let Some(id) = id {
            self.data.v4_only |= self.saved().is_some_and(|v| v["ipv4_only"] == true);
            if self.data.connected == 0. {
                self.data.connected = now();
            }
            self.data.seen.insert(id);
            if self.adopt {
                self.wanted(true)?;
            }
        }
        self.state["data"] = json!(id.is_some());
        self.message("error", notice!(""));
        // Calls, messages and data must reach a sleeping phone.
        self.power.wake(&self.board.wake_file(), true);
        if self.data.closing() {
            if let Some(n) = packet::cid(&self.data.book["pending"]["cid"]) {
                self.data.seen.insert(n);
            }
            self.finish_stop()?;
        } else if id.is_some() && self.state["data_wanted"] != true && !self.adopt {
            self.data_off(Stop::User)?;
        }
        if self.radio.unlocked && activation == "active" {
            // Cold preparation yielded the port before network attachment.
            // Register using the existing preferences. Do not enable data.
            let reg = self.ask((7, 283), vec![int(1, 0)])?;
            if reg.num(6) == Some(3) {
                ensure!(
                    self.ask((7, 280), ints(&[(1, 0), (3, 0)]))?.num(3) == Some(0),
                    notice!("sim_not_ready")
                );
            }
        }
        // The polls repeat what is left to do.
        self.radio.complete = true;
        self.refresh()?;
        // Where the time went, should it ever take long.
        eprintln!(
            "cellular: ready {:.1} s after opening the port ({activation}, checked in {:.1} s)",
            now() - self.radio.opened,
            checked - began
        );
        if let Err(e) = self.apply_rat() {
            if e.is::<Rejected>() || e.is::<Notice>() {
                self.message("radio_error", describe(&e));
            } else {
                return Err(e);
            }
        }
        Ok(())
    }
}

fn describe(err: &anyhow::Error) -> Notice {
    err.downcast_ref::<Notice>().cloned().unwrap_or_else(|| {
        let text = if timed_out(err) {
            "Modem request timed out"
        } else if err.is::<Rejected>() {
            "Modem request rejected"
        } else {
            "Mobile service unavailable"
        };
        notice!("unexpected", text)
    })
}

pub fn serve(board: Board, supported: bool) -> Result<()> {
    let (_, gid) = socket::tablet_ids()?;
    let mut svc = Service::new(
        board,
        PathBuf::from(RUN),
        PathBuf::from(STATE),
        gid,
        supported,
    )?;
    // SAFETY: this handler only changes the lock-free shutdown flag.
    unsafe {
        libc::signal(libc::SIGTERM, shutdown as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, shutdown as *const () as libc::sighandler_t);
    }
    let lock = File::options()
        .create(true)
        .append(true)
        .open(svc.run.join("owner.lock"))?;
    lock.try_lock()?;
    let path = svc.run.join("control.sock");
    unlink(&path)?;
    let server = socket::listen(&path, gid)?;
    let result = svc.event_loop(&server);
    if result.is_ok() {
        let _ = unlink(svc.run.join("modem-start.json"));
    }
    svc.resume_reports();
    svc.close_ims();
    let _ = unlink(path);
    // The directory outlives the service. A reader must not take the last
    // report for a live one.
    let _ = unlink(svc.run.join("status.json"));
    result
}
