//! Bring the modem up, and up again when it no longer answers. A helper
//! process does the work, so that the service stays responsive.
//!
//! A dead modem looks different from driver to driver. One keeps the port
//! open and accepts every write, so that only the missing answers tell.
//! Another refuses to open the port again and then removes it.
use super::*;
use std::process::ExitStatus;

/// It takes this many requests and seconds without any message from the
/// modem to call it dead. A message of any kind starts the count again.
const MISSES: u8 = 3;
const SILENCE: f64 = 10.;
/// Ask again after this long.
const PING: f64 = 3.;
/// A port that is gone may come back by itself within this time.
const RETURN: f64 = 3.;
/// The longest that one start keeps the phone awake.
const AWAKE: f64 = 120.;
/// Pause between two starts. It doubles up to the second value, and
/// begins anew after some time without trouble.
const PAUSE: (f64, f64) = (60., 1800.);
const QUIET: f64 = 600.;
/// After this many restarts in vain only a restart of the phone may help.
const GIVE_UP: u8 = 3;
/// A silent modem reports the end of no call. One that is not connected yet
/// ends by itself. The voice of a connected one may still be fine, so that
/// is mostly left to the user.
const UNANSWERED: f64 = 30.;
const CONNECTED: f64 = 300.;

pub(super) struct Start {
    helper: Option<Child>,
    restarting: bool,
    began: f64,
    /// The service had a port, and when it was gone. It does not go away
    /// by itself.
    seen: bool,
    pub(super) gone: f64,
    heard: u64,
    misses: u8,
    since: f64,
    /// The last question that is not answered yet, or zero.
    asked: f64,
    silent: bool,
    /// Restarts since the modem was last heard. The earliest time of the
    /// next one, on the clock that includes sleep, and the pause after it.
    tries: u8,
    pub(super) next: f64,
    pause: f64,
}

impl Start {
    /// The pause outlives a crash of the service, not a regular stop.
    pub(super) fn load(run: &Path) -> Self {
        let saved = private_json(&run.join("modem-start.json")).unwrap_or_default();
        let latest = boot_time() + PAUSE.1;
        let next = saved["next"].as_f64().filter(|&t| t <= latest);
        Self {
            helper: None,
            restarting: false,
            began: 0.,
            seen: false,
            gone: 0.,
            heard: 0,
            misses: 0,
            since: 0.,
            asked: 0.,
            silent: false,
            tries: saved["tries"].as_u64().unwrap_or(0).min(9) as u8,
            next: next.unwrap_or(0.),
            pause: saved["pause"]
                .as_f64()
                .unwrap_or(0.)
                .clamp(PAUSE.0, PAUSE.1),
        }
    }
    /// Another instance of the service keeps to the pause, too. That is worth
    /// a try, but no reason to leave the modem as it is.
    fn save(&self, run: &Path) {
        let v = json!({"next":self.next,"pause":self.pause,"tries":self.tries});
        if write_json(&run.join("modem-start.json"), &v, 0o600).is_err() {
            eprintln!("cellular: the time of the modem start was not written");
        }
    }
    pub(super) fn running(&self) -> bool {
        self.helper.is_some()
    }
    pub(super) fn busy(&self) -> &'static str {
        match (&self.helper, self.restarting) {
            (None, _) => "",
            (_, false) => "preparing",
            (_, true) => "restarting_modem",
        }
    }
    pub(super) fn heard(&mut self) {
        self.heard = self.heard.wrapping_add(1);
        self.misses = 0;
        self.asked = 0.;
        self.silent = false;
        self.tries = 0;
    }
    pub(super) fn count(&self) -> u64 {
        self.heard
    }
    /// A request from `began` got no answer, and nothing else came either.
    pub(super) fn missed(&mut self, began: f64) {
        if self.misses == 0 {
            self.since = began;
        }
        self.misses = self.misses.saturating_add(1);
        self.silent |= self.misses >= MISSES && now() - self.since >= SILENCE;
    }
    /// The driver itself found the modem without an answer.
    fn refused(&mut self) {
        let again = self.misses > 0;
        self.missed(now());
        self.silent |= again;
    }
    /// Beyond doubt, until it is heard again.
    pub(super) fn silent(&self) -> bool {
        self.silent
    }
    /// The slot was switched off intentionally (for example, no SIM).
    pub(super) fn powered_off(&mut self) {
        self.seen = false;
        self.misses = 0;
        self.asked = 0.;
        self.silent = false;
    }
    pub(super) fn doubtful(&self) -> bool {
        self.misses > 0
    }
    /// The next step is due before anything happens on a socket.
    pub(super) fn urgent(&self) -> bool {
        self.running() || self.doubtful() || (self.seen && now() - self.gone < 10.)
    }
    /// Asleep, the phone could neither find out nor bring the modem back.
    pub(super) fn awake(&self) -> bool {
        (self.doubtful() && !self.silent && now() - self.since < AWAKE)
            || (self.running() && now() - self.began < AWAKE)
    }
    fn failure(&self) -> Notice {
        if self.tries >= GIVE_UP {
            notice!("modem_dead")
        } else {
            notice!("modem_silent")
        }
    }
}

impl Service {
    pub(super) fn open_port(&mut self) -> Result<Port> {
        let file = self.host.open(&self.board).map_err(|e| {
            let io = e.downcast_ref::<std::io::Error>();
            if io.is_some_and(|e| e.raw_os_error() == Some(libc::EIO)) {
                self.start.refused();
                return self.start.failure().into();
            }
            e
        })?;
        self.start.seen = true;
        Port::new(file)
    }

    pub(super) fn modem_state(&self) -> &'static str {
        let s = &self.start;
        if !self.host.known(&self.board) {
            "off"
        } else if s.running() {
            if s.restarting {
                "restarting"
            } else {
                "starting"
            }
        } else if s.tries >= GIVE_UP {
            "dead"
        } else if s.silent {
            "silent"
        } else if self.state["modem"] == true {
            "ready"
        } else {
            "starting"
        }
    }

    /// Ask a modem that left a request unanswered, without waiting here.
    pub(super) fn check_modem(&mut self) -> Result<()> {
        if self.port.is_none() || self.state["modem"] != true || !self.start.doubtful() {
            return Ok(());
        }
        let connected = |c: &Value| matches!(c["state"].as_str(), Some("active" | "held"));
        let limit = if self.calls.values().any(connected) {
            CONNECTED
        } else {
            UNANSWERED
        };
        if self.start.silent && now() - self.start.since >= limit {
            self.drop_calls();
        }
        if self.start.asked > 0. {
            if now() - self.start.asked < PING {
                return Ok(());
            }
            self.start.missed(self.start.asked);
            if self.start.misses == 2 && self.modem_calls() == 0 {
                // Opening the port once more has helped before. A driver
                // that knows better refuses it.
                self.detach();
                self.retry = 0.;
                return Ok(());
            }
        }
        self.start.asked = now();
        match self.port()?.send((1, 269), vec![], None) {
            Err(e) if !timed_out(&e) => Err(e),
            _ => Ok(()),
        }
    }

    /// Start the modem if it is not running, and again if it is dead. This
    /// never happens during a call. After each start there is a pause, which
    /// doubles from one minute to half an hour while there is trouble.
    pub(super) fn start_modem(&mut self) -> Result<()> {
        if let Some(child) = &mut self.start.helper {
            return match child.try_wait()? {
                Some(status) => self.started(status),
                None => Ok(()),
            };
        }
        if self.state["modem"] == true
            && !self.start.silent
            && matches!(
                self.state["error_code"].as_str(),
                Some("modem_silent" | "modem_dead")
            )
        {
            self.message("error", notice!(""));
        }
        let gone = self.port.is_none() && !self.host.present(&self.board, RPC);
        if !(gone || self.start.silent) || !self.host.known(&self.board) {
            return Ok(());
        }
        if self.start.silent {
            self.message("error", self.start.failure());
        }
        if self.occupied() || self.host.busy() || boot_time() < self.start.next {
            return Ok(());
        }
        let rom = self.host.present(&self.board, cellular::board::ROM);
        if gone && !rom && self.start.seen && !self.start.silent && now() - self.start.gone < RETURN
        {
            // Someone may just be loading another driver.
            return Ok(());
        }
        let again = !rom && (self.start.silent || self.start.seen);
        if self.start.silent {
            self.detach();
            self.clear_link(false)?;
        }
        // Its link runs through the driver, too.
        self.drop_ims();
        let s = &mut self.start;
        if boot_time() > s.next + QUIET {
            s.pause = PAUSE.0;
        }
        s.restarting = again;
        s.began = now();
        s.next = boot_time() + s.pause;
        if again {
            s.tries = s.tries.saturating_add(1);
        }
        s.save(&self.run);
        let mode = if again { "--restart" } else { "--prepare" };
        match self.host.helper(mode, 420) {
            Ok(child) => {
                self.start.helper = Some(child);
                // Announced a while ago, and happening now. Any other
                // reason stays visible until the modem is back.
                if self.state["error_code"]
                    .as_str()
                    .is_some_and(|code| code.starts_with("prepare_"))
                {
                    self.message("error", notice!(""));
                }
                self.busy(self.start.busy())
            }
            Err(_) => {
                let pause = self.pause_start();
                self.message("error", notice!("prepare_error_retry", pause));
                Ok(())
            }
        }
    }
    /// The next start waits from now on. Returns for how many seconds.
    fn pause_start(&mut self) -> u32 {
        let s = &mut self.start;
        let pause = s.pause;
        s.next = boot_time() + pause;
        s.pause = (pause * 2.).min(PAUSE.1);
        s.save(&self.run);
        pause as u32
    }
    fn started(&mut self, status: ExitStatus) -> Result<()> {
        self.start.helper = None;
        self.start.misses = 0;
        self.start.silent = false;
        self.retry = 0.;
        let pause = self.pause_start();
        if status.success() && self.host.present(&self.board, RPC) {
            self.message("error", notice!(""));
        } else if self.start.restarting && self.start.tries >= GIVE_UP {
            self.message("error", notice!("modem_dead"));
        } else {
            let code = status.code().unwrap_or(-1);
            self.message("error", notice!("prepare_failed_retry", code, pause));
        }
        self.busy("")
    }

    /// The user asks for it. Only a call or other work can refuse it.
    pub(super) fn restart_modem(&mut self) -> Result<()> {
        ensure!(
            self.host.known(&self.board) || self.board.slot_power().is_some(),
            notice!("no_modem")
        );
        ensure!(
            !self.occupied() && !self.start.running() && !self.host.busy(),
            notice!("sim_busy")
        );
        if !self.host.known(&self.board) {
            let _ = self.host.power_slot(&self.board, true);
            self.radio.sim.waiting = false;
            self.start.silent = false;
            self.start.next = 0.;
            return Ok(());
        }
        self.start.silent = true;
        self.start.next = 0.;
        self.start_modem()
    }
}
