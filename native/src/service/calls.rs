//! Calls that the modem itself controls. They go on in there when the
//! service crashes, and possibly when the driver is loaded again. A record
//! of them lets the next instance take them over, or end what is over.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

const JOURNAL: &str = "calls.json";
/// Nobody lets a phone ring for longer.
const RINGING: f64 = 60.;
/// How long to wait for the end of a call when the service stops.
const FAREWELL: f64 = 2.;

#[derive(Default)]
pub(super) struct Kept {
    /// Begun under an earlier instance, and when we took them over.
    adopted: BTreeMap<u16, f64>,
    /// Over for the user. The modem may not know that yet.
    over: BTreeSet<u8>,
}

pub(super) fn event(call: &Value) -> Value {
    json!({"event":"call","id":call["id"],"direction":call["direction"],
        "state":call["state"],"number":call["number"],"cause":call["cause"]})
}

impl Service {
    /// The modem numbers its calls in one byte.
    fn own_calls(&self) -> impl Iterator<Item = (u8, &Value)> {
        self.calls
            .iter()
            .filter_map(|(&id, call)| Some((u8::try_from(id).ok()?, call)))
    }
    pub(super) fn modem_calls(&self) -> usize {
        self.own_calls().count()
    }
    /// On 2G a call takes the place of the data. The session stays, and goes
    /// on after the call. Until then the modem can neither end nor begin one.
    pub(super) fn data_suspended(&self) -> bool {
        self.state["rat"] == "2G" && self.modem_calls() > 0
    }

    pub(super) fn journal_calls(&self) {
        let path = self.run.join(JOURNAL);
        let calls: Vec<_> = self.own_calls().map(|(_, call)| call).collect();
        let saved = if calls.is_empty() && self.kept.over.is_empty() {
            unlink(path)
        } else {
            let adopted: Vec<_> = self.kept.adopted.keys().collect();
            let record = json!({"generation":self.data.generation,"at":boot_time(),
                "calls":calls,"adopted":adopted,"over":self.kept.over});
            write_json(&path, &record, 0o600)
        };
        if saved.is_err() {
            // Only a crash would need it.
            eprintln!("cellular: calls not recorded");
        }
    }

    /// The port is new. Look for calls that began before.
    pub(super) fn take_over_calls(&mut self) {
        let path = self.run.join(JOURNAL);
        let saved = private_json(&path).unwrap_or_default();
        let same = saved["generation"] == self.data.generation;
        let recent = saved["at"]
            .as_f64()
            .is_some_and(|at| boot_time() - at < RINGING);
        let number = |v: &Value| v.as_u64().and_then(|n| u8::try_from(n).ok());
        let list = |key: &str| saved[key].as_array().cloned().unwrap_or_default();
        self.kept
            .over
            .extend(list("over").iter().filter_map(number));
        for call in list("calls") {
            let Some(id) = number(&call["id"]) else {
                continue;
            };
            let key = u16::from(id);
            if self.calls.contains_key(&key) {
                continue;
            }
            // The port that went away had ended them. And maybe it was the
            // call itself that has brought the service down.
            let again = list("adopted").iter().any(|v| number(v) == Some(id));
            let late = call["state"] == "incoming" && !recent;
            if !same || again || late {
                self.kept.over.insert(id);
                continue;
            }
            eprintln!("cellular: taking over a call");
            self.kept.adopted.insert(key, now());
            self.calls.insert(key, call.clone());
            self.call_state();
            self.emit(&event(&call));
        }
        self.journal_calls();
        for id in self.kept.over.clone() {
            // An unknown call is refused. That is as good.
            match telephony::action(self, false, id) {
                Err(e) if e.is::<Lost>() || timed_out(&e) => return,
                _ => self.kept.over.remove(&id),
            };
        }
        self.journal_calls();
    }

    /// News about a call that we took over. If the modem had forgotten it,
    /// a new one can have the same number.
    pub(super) fn renumbered(&mut self, f: &Frame) {
        let &[id] = f.get(2) else { return };
        let key = u16::from(id);
        let Some(at) = self.kept.adopted.get_mut(&key) else {
            return;
        };
        // It is known in there, so its end will be reported as well.
        *at = f64::INFINITY;
        let begins: &[&str] = match (f.key.1, f.num(3)) {
            (775, _) | (783, Some(4..=6 | 10)) => &["incoming"],
            (783, Some(0 | 2 | 9)) => &["dialing", "alerting"],
            _ => return,
        };
        if !begins
            .iter()
            .any(|&state| self.calls[&key]["state"] == state)
        {
            self.end_call(key);
        }
    }

    /// The modem has refused to end this call. If we took it over, then it
    /// is over already.
    pub(super) fn forgotten(&mut self, id: u8) -> bool {
        let ours = self.kept.adopted.contains_key(&id.into());
        if ours {
            self.end_call(id.into());
            self.journal_calls();
        }
        ours
    }

    /// One that rings on without a word from the modem.
    pub(super) fn expire_calls(&mut self) {
        let stale = |(id, at): (&u16, &f64)| {
            let ringing = self.calls.get(id).is_some_and(|c| c["state"] == "incoming");
            (ringing && now() - at >= RINGING).then_some(*id)
        };
        if let Some(id) = self.kept.adopted.iter().find_map(stale) {
            self.end_call(id);
            self.journal_calls();
        }
    }

    /// End it for the user, whatever the modem says.
    fn end_call(&mut self, id: u16) {
        self.kept.adopted.remove(&id);
        if let Some(mut call) = self.calls.remove(&id) {
            call["state"] = json!("ended");
            call["cause"] = Value::Null;
            self.call_state();
            self.emit(&event(&call));
        }
    }

    /// Forget the calls that have ended.
    pub(super) fn settle_calls(&mut self) {
        let calls = &self.calls;
        self.kept.adopted.retain(|id, _| calls.contains_key(id));
        self.journal_calls();
    }

    /// The modem can no longer report how its calls end. An IMS call has
    /// its own worker, which decides about it.
    pub(super) fn drop_calls(&mut self) {
        let ids: Vec<_> = self.own_calls().map(|(id, _)| id).collect();
        for &id in &ids {
            self.end_call(id.into());
        }
        self.call_state();
        if !ids.is_empty() {
            self.kept.over.extend(ids);
            self.journal_calls();
        }
    }

    /// Without the service nobody could end a connected call any more. One
    /// that rings may still find the next instance.
    pub(super) fn leave_calls(&mut self) {
        let connected = |s: &Self| -> Vec<u8> {
            let ours = s.own_calls().filter(|(_, c)| c["state"] != "incoming");
            ours.map(|(id, _)| id).collect()
        };
        if self.start.silent() {
            return;
        }
        for id in connected(self) {
            let _ = telephony::action(self, false, id);
        }
        let _ = self.until(FAREWELL, |s| connected(s).is_empty());
    }
}
