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
    board::{Board, Extra, RPC},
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

mod calls;
mod contacts;
mod data;
mod events;
mod health;
mod host;
pub(crate) mod ims;
mod inbox;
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
    /// The modem can take calls without IMS.
    cs_home: bool,
    card_changed: bool,
    serving: Option<radio::Serving>,
    roaming: bool,
    signal_time: f64,
    reports: reporting::Reporting,
    poll: f64,
    /// When to repeat a change of the network type, and the pause so far.
    rat_again: Option<(f64, f64)>,
    dtmf: VecDeque<u16>,
    sms: VecDeque<(u8, [u8; 4])>,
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
    kept: calls::Kept,
    power: power::Power,
    attention: Option<power::Attention>,
    voice: voice::Voice,
    clients: Vec<socket::Client>,
    subscribers: Vec<events::Subscriber>,
    /// The status that the last event has told them.
    told: Value,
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
            kept: calls::Kept::default(),
            power: power::Power::default(),
            attention: None,
            voice: voice::Voice::default(),
            clients: Vec::new(),
            subscribers: Vec::new(),
            told: Value::Null,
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
            match write_json(&self.run.join("status.json"), &self.state, 0o644) {
                Ok(()) => self.written = self.state.clone(),
                // Old news for the clients is no reason to drop a call. The
                // next turn tries again.
                Err(_) if self.written == false => {}
                Err(_) => {
                    eprintln!("cellular: status not written");
                    self.written = json!(false);
                }
            }
        }
        self.emit_status();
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
    fn stay_awake(&mut self) {
        let busy = self.state["call"] != "idle" || self.start.awake() || self.changing_over();
        self.power.hold(busy);
    }
    fn may_wake(&mut self, on: bool) {
        let link = self.run.join("wakeup");
        let file = self.board.wake_file().unwrap_or_default();
        self.power.wake(&link, &file, on);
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
    /// Circuit-switched call audio needs the modem's sound link; ringing plays locally.
    fn bridge(&mut self) {
        let task = voice::Task::of(&self.state, self.ims.rings()).filter(|t| {
            matches!(t, voice::Task::Ring) || self.board.detect().is_some_and(|b| b.voice)
        });
        self.voice.run(task);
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
        self.may_wake(false);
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
            self.attention = power::Attention::new();
            if let Some(attention) = &self.attention {
                attention.watch(port.file.as_raw_fd());
            }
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
            self.follow_reports()?;
            self.state["modem"] = json!(true);
            self.radio.sim.dirty = true;
            self.take_over_calls();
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

    fn wants(&self, extra: Extra) -> bool {
        self.board
            .profile()
            .is_some_and(|p| p.extras.contains(&extra))
    }

    /// Ask for the reports that the service follows.
    fn follow_reports(&mut self) -> Result<()> {
        let all = self.ask((1, 18), subscription(INDICATIONS));
        if !prepare::known(all)? {
            eprintln!("cellular: the modem refused the full list of reports");
            self.ask((1, 18), subscription(&basic_indications()))?;
        }
        Ok(())
    }

    /// Let the modem look for a network, with what this one has to be told.
    fn look_for_network(&mut self, state: Option<u32>) -> Result<bool> {
        let told = self.wants(Extra::AttachApn);
        let home = if told && state != Some(0) {
            prepare::home(self)?
        } else {
            None
        };
        let apn = home.and_then(|home| self.host.apn(home).ok());
        prepare::attach(self, state, told, apn)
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
        self.may_wake(true);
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
            ensure!(self.look_for_network(reg.num(6))?, notice!("sim_not_ready"));
        }
        // The polls repeat what is left to do.
        self.radio.complete = true;
        if let Err(e) = self.refresh() {
            if e.is::<Lost>() {
                return Err(e);
            }
            self.radio.poll = now() + 3.;
        }
        // Where the time went, should it ever take long.
        eprintln!(
            "cellular: ready {:.1} s after opening the port ({activation}, checked in {:.1} s)",
            now() - self.radio.opened,
            checked - began
        );
        match self.change_rat() {
            Err(e) if e.is::<Lost>() => Err(e),
            _ => Ok(()),
        }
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
        svc.leave_calls();
    }
    svc.resume_reports();
    svc.close_ims();
    let _ = unlink(path);
    // The directory outlives the service. A reader must not take the last
    // report for a live one.
    let _ = unlink(svc.run.join("status.json"));
    result
}
