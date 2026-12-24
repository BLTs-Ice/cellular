//! Ownership of the internet context survives RPC reconnects. A late STOP
//! response must not retire a different session, even after a CID is reused.
use crate::{apn::Apn, ari::*, carrier::Plmn, network, sys::*};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    os::unix::fs::MetadataExt,
    path::Path,
};

pub fn generation(f: &File) -> Result<Value> {
    let m = f.metadata()?;
    Ok(json!([
        m.dev(),
        m.ino(),
        m.ctime() * 1_000_000_000 + m.ctime_nsec()
    ]))
}

pub fn cid(v: &Value) -> Option<u32> {
    v.as_u64()
        .filter(|&n| n < u32::MAX as u64)
        .map(|n| n as u32)
}

pub fn saved(path: &Path, generation: &Value) -> Option<Value> {
    let v = private_json(path).ok()?;
    let meta = path.symlink_metadata().ok()?;
    let modified = meta.mtime() * 1_000_000_000 + meta.mtime_nsec();
    if v["if_id"] != 0 || modified < generation[2].as_i64()? {
        return None;
    }
    cid(&v["cid"])?;
    Some(v)
}

/// The session an earlier port left in the modem. A driver reload does not
/// end it, and the modem refuses another one for the same APN.
pub fn leftover(path: &Path) -> Option<Value> {
    private_json(path).ok().filter(|v| cid(&v["cid"]).is_some())
}

/// How long to wait for the report that a session has ended.
pub const CLOSING: f64 = 3.;

#[derive(Default)]
pub struct Session {
    pub generation: Value,
    pub starting: Option<u32>,
    /// The session that is about to become active, and until when.
    pub waiting: Option<(u32, f64)>,
    pub uncertain: bool,
    pub accepted: Option<u32>,
    pub stopped: BTreeSet<u32>,
    /// Sessions of any kind that the modem has agreed to close, and when. It
    /// reports the end about 0.2 s later. Until then the access point is
    /// occupied, and a new session for it fails.
    pub closing: BTreeMap<u32, f64>,
    pub other: BTreeSet<u32>,
    pub active: BTreeMap<u32, Value>,
    pub seen: BTreeSet<u32>,
    pub reused: bool,
    pub stop_pending: Option<u32>,
    pub waiting_rat: bool,
    pub home: bool,
    pub v4_start: bool,
    pub v4_only: bool,
    pub swept: bool,
    pub apn: Option<Apn>,
    /// The home network whose missing APN is in the log already.
    pub no_apn: Option<Plmn>,
    pub timed_out: bool,
    pub dual: bool,
    pub rejected: bool,
    /// The modem reported our own request as failed for any other reason.
    pub failed: bool,
    pub retry_v4: Option<f64>,
    pub recovering: bool,
    pub book: Value,
    pub stop_owner: bool,
    pub retry_at: f64,
    pub retry_delay: u32,
    pub connected: f64,
    /// Since when the outcome of a START or STOP is unknown, and how often
    /// the STOP was repeated since.
    pub doubt: Option<(f64, u8)>,
}

impl Session {
    pub fn new(generation: Value, book: Value) -> Result<Self> {
        let book = if book["generation"] == generation {
            ensure!(
                book["unanswered"].is_object()
                    && (book["pending"].is_null()
                        || (cid(&book["pending"]["cid"]).is_some()
                            && book["pending"]["confirmed"].is_boolean())),
                "invalid STOP state"
            );
            book
        } else {
            json!({"generation":generation,"pending":null,"unanswered":{}})
        };
        Ok(Self {
            generation,
            book,
            retry_delay: 5,
            ..Self::default()
        })
    }
    pub fn cancel_v4(&mut self) {
        self.dual = false;
        self.rejected = false;
        self.failed = false;
        self.retry_v4 = None;
        self.v4_start = false;
    }
    pub fn discard_profile(&mut self) {
        self.cancel_v4();
        self.apn = None;
        self.active.clear();
        self.accepted = None;
        self.starting = None;
        self.stop_pending = None;
        self.connected = 0.;
        self.home = false;
        self.v4_only = false;
        self.retry_delay = 5;
        self.retry_at = 0.;
        // Keep uncertain START and pending STOP barriers until resolved by
        // the modem or a new RPC generation. Never retry them on a SIM swap.
    }
    pub fn closing(&self) -> bool {
        !self.book["pending"].is_null()
    }
    pub fn confirmed(&self) -> bool {
        self.book["pending"]["confirmed"] == true
    }
    /// The modem answered the pending STOP, but not with success. It does
    /// not know this session, or no longer lets go of it.
    pub fn refused(&self) -> bool {
        self.closing()
            && !self.confirmed()
            && self.stop_owner
            && self.book["unanswered"]
                .as_object()
                .is_some_and(|m| !m.contains_key(&self.book["pending"]["trx"].to_string()))
    }
    pub fn journal(&mut self, path: &Path, book: Value) -> Result<()> {
        write_json(path, &book, 0o600)?;
        self.book = book;
        Ok(())
    }
    pub fn intent(&mut self, path: &Path, seq: u16, id: u32, reason: Stop) -> Result<u16> {
        let mut b = self.book.clone();
        let mut trx = seq % 2047 + 1;
        let pending = b["unanswered"]
            .as_object_mut()
            .context("invalid STOP journal")?;
        for _ in 0..2047 {
            if !pending.contains_key(&trx.to_string()) {
                break;
            }
            trx = trx % 2047 + 1;
        }
        let unique = !pending.contains_key(&trx.to_string());
        pending.insert(trx.to_string(), json!(unique.then_some(id)));
        b["pending"] = json!({"cid":id,"trx":trx,"confirmed":false});
        if reason == Stop::Health {
            b["health_recycled"] = json!(true);
        }
        if reason == Stop::Activation {
            b["activation_recycled"] = json!(true);
        }
        self.journal(path, b)?;
        self.stop_owner = unique;
        self.starting = None;
        self.active.remove(&id);
        Ok(trx)
    }
    /// Whether the access points of closed sessions can be used again.
    pub fn vacated(&self) -> bool {
        self.closing.values().all(|t| now() - t >= CLOSING)
    }
    pub fn observe_closing(&mut self, f: &Frame) {
        match (f.key, f.num(3)) {
            ((3, 515), Some(0)) if f.instance() => {
                if let Some(id) = f.num(5) {
                    self.closing.insert(id, now());
                }
            }
            ((3, 770), _) if f.instance() => {
                if let Some(id) = f.num(2) {
                    self.closing.remove(&id);
                }
            }
            _ => {}
        }
    }
    pub fn observe_stop(&mut self, path: &Path, f: &Frame) -> Result<()> {
        if !matches!(f.key, (3, 515 | 770))
            || !f.instance()
            || self.book["generation"] != self.generation
        {
            return Ok(());
        }
        let mut b = self.book.clone();
        if f.key == (3, 515) {
            let key = f.trx.to_string();
            if let (Some(id), Some(rc)) = (f.num(5), f.num(3)) {
                if b["unanswered"][&key] == id {
                    b["unanswered"].as_object_mut().unwrap().remove(&key);
                    if self.stop_owner
                        && b["pending"]["trx"] == f.trx
                        && b["pending"]["cid"] == id
                        && rc == 0
                    {
                        b["pending"]["confirmed"] = json!(true);
                    }
                }
            }
        } else if self.closing() && f.num(2).is_some_and(|id| b["pending"]["cid"] == id) {
            b["pending"]["confirmed"] = json!(true);
        }
        if b != self.book {
            self.journal(path, b)?;
        }
        if self.confirmed() {
            self.stop_owner = false;
        }
        Ok(())
    }

    pub fn observe_data(&mut self, f: &Frame, saved: Option<u32>) {
        if !f.instance() {
            return;
        }
        let Some(id) = f.num(2).filter(|&n| n != u32::MAX) else {
            return;
        };
        if f.key == (3, 770) {
            self.stopped.insert(id);
            self.active.remove(&id);
            // The modem may give this number to the next session.
            self.other.remove(&id);
            if Some(id) == self.starting {
                self.starting = None;
            }
            if Some(id) == saved {
                self.stop_pending = Some(id);
            }
        } else if f.key == (3, 769) {
            // An empty, failed activation of our own request. It names no
            // APN, but there is no doubt whose it is.
            if Some(id) == self.accepted
                && Some(id) == self.starting
                && f.num(4) == Some(1)
                && f.get(5) == [0; 24]
                && f.get(6) == [0; 101]
            {
                // The only observed cause eligible for a single IPv4-only
                // retry on the home PLMN. The network sends it on 2G and 3G.
                // The modem then repeats it by itself on every RAT, LTE
                // included, until it restarts.
                if self.dual
                    && f.get(16) == [50, 0, 0, 0, 1, 0, 0, 0]
                    && f.num(17) == Some(u32::MAX)
                {
                    self.rejected = true;
                } else {
                    self.failed = true;
                }
                return;
            }
            let Some(apn) = self.apn.as_ref().filter(|apn| apn.matches(f.get(6))) else {
                self.other.insert(id);
                if Some(id) == self.accepted {
                    self.cancel_v4();
                }
                return;
            };
            let activation = network::activation(f, apn);
            if Some(id) == self.accepted {
                // The modem keeps refusing dual-stack until it restarts, so
                // later sessions of this generation ask for IPv4 directly.
                if self.v4_start && activation.is_some() {
                    self.v4_only = true;
                }
                self.cancel_v4();
            }
            if let Some(v) = activation {
                self.active.insert(id, v);
                if self.stop_pending == Some(id) {
                    self.stop_pending = None;
                }
            }
        }
    }

    /// The one quick retry for a session that did not become active.
    pub fn may_recycle(&self, id: u32) -> bool {
        self.owns(id) && self.book["activation_recycled"] != true
    }
    /// A STOP for this session can only end our own attempt.
    pub fn owns(&self, id: u32) -> bool {
        self.accepted == Some(id)
            && self.starting == Some(id)
            && !self.other.contains(&id)
            && !self.stopped.contains(&id)
            && self.stop_pending != Some(id)
            && !self.closing()
            && self.book["unanswered"]
                .as_object()
                .is_some_and(|m| !m.values().any(|v| v.is_null() || *v == id))
    }
    pub fn start_fields(&mut self) -> Result<Vec<Field>> {
        let apn = self.apn.as_ref().context("missing data APN")?.field();
        let ipv4 = self.retry_v4.is_some() || self.v4_only;
        self.cancel_v4();
        self.dual = !ipv4 && self.home;
        self.v4_start = ipv4;
        let mut fields = vec![
            int(1, 0),
            field(4, apn),
            int(5, if ipv4 { 1 } else { 3 }),
            int(8, 1),
        ];
        if !ipv4 {
            fields.push(int(12, 1));
        }
        fields.extend(ints(&[(20, 1), (23, 1), (31, 0)]));
        Ok(fields)
    }
    pub fn retry(&mut self) {
        if self.connected > 0.0 && now() - self.connected >= 120.0 {
            self.retry_delay = 5;
        }
        self.connected = 0.;
        self.retry_at = now() + f64::from(self.retry_delay);
        self.retry_delay = (self.retry_delay * 2).min(120);
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    User,
    Health,
    Activation,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recovered_stop_needs_an_indication_from_the_same_port() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("pdp-stop.json");
        let generation = json!([1, 2, 3]);
        let mut first = Session::new(generation.clone(), json!({}))?;
        let trx = first.intent(&path, 2047, 0, Stop::Activation)?;
        assert_eq!(trx, 1);
        let read_book = || -> Result<Value> {
            let file = File::open(&path)?;
            assert_eq!(file.metadata()?.mode() & 0o777, 0o600);
            private_json(&path)
        };
        let mut restored = Session::new(generation, read_book()?)?;
        assert!(
            restored.closing()
                && !restored.stop_owner
                && restored.book["activation_recycled"] == true
        );
        let ack = Frame {
            key: (3, 515),
            seq: 1,
            trx,
            fields: ints(&[(1, 0), (3, 0), (5, 0)]),
        };
        restored.observe_stop(&path, &ack)?;
        assert!(!restored.confirmed());
        for fields in [
            ints(&[(1, 0), (2, 1)]),
            ints(&[(1, 0), (2, 0), (2, 0)]),
            ints(&[(1, 1), (2, 0)]),
        ] {
            restored.observe_stop(
                &path,
                &Frame {
                    key: (3, 770),
                    seq: 2,
                    trx: 0,
                    fields,
                },
            )?;
            assert!(!restored.confirmed());
        }
        restored.observe_stop(
            &path,
            &Frame {
                key: (3, 770),
                seq: 3,
                trx: 0,
                fields: ints(&[(1, 0), (2, 0)]),
            },
        )?;
        assert!(restored.confirmed());
        let changed = Session::new(json!([1, 2, 4]), read_book()?)?;
        assert!(!changed.closing());
        assert!(changed.book["activation_recycled"].is_null());
        Ok(())
    }

    #[test]
    fn do_not_resend_ambiguous_stop_or_accept_refused_reply() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let p = tmp.path().join("pdp-stop.json");
        let mut s = Session::new(json!([1, 2, 3]), json!({}))?;
        s.accepted = Some(0);
        s.starting = Some(0);
        s.book["unanswered"]["4"] = Value::Null;
        assert!(!s.may_recycle(0));
        s.book["unanswered"] = json!({"1":0});
        assert!(!s.may_recycle(0));
        let trx = s.intent(&p, 0, 0, Stop::Health)?;
        assert_eq!(trx, 2);
        assert_eq!(s.book["health_recycled"], true);
        for (rc, id) in [(0, 1), (1, 0), (0, 0)] {
            let reply = Frame {
                key: (3, 515),
                seq: 1,
                trx,
                fields: ints(&[(1, 0), (3, rc), (5, id)]),
            };
            s.observe_stop(&p, &reply)?;
            assert!(!s.confirmed());
        }
        assert!(s.closing());
        Ok(())
    }

    #[test]
    fn ipv4_retry_only_after_recognized_rejection_and_only_once() -> Result<()> {
        let mut s = Session::new(json!([1, 2, 3]), json!({}))?;
        assert!(s.start_fields().is_err());
        s.apn = Some(Apn::parse("bearer.example")?);
        s.home = true;
        s.accepted = Some(0);
        s.starting = Some(0);
        let mut fields = ints(&[(1, 0), (2, 0), (4, 1), (17, u32::MAX)]);
        fields.extend([
            field(5, vec![0; 24]),
            field(6, vec![0; 101]),
            field(16, vec![50, 0, 0, 0, 1, 0, 0, 0]),
        ]);
        let rejected = Frame {
            key: (3, 769),
            seq: 1,
            trx: 0,
            fields,
        };
        for i in 0..rejected.fields.len() {
            s.start_fields()?;
            let mut other = rejected.clone();
            other.fields[i].data[0] ^= 1;
            s.observe_data(&other, None);
            assert!(!s.rejected);
            // Another cause is still a failure of our own request.
            let cause = matches!(other.fields[i].tag, 16 | 17);
            assert_eq!(s.failed, cause);
            assert_eq!(s.owns(0), !s.other.contains(&0));
            assert!(!cause || s.owns(0));
            s.other.clear();
        }
        s.start_fields()?;
        s.observe_data(&rejected, None);
        assert!(s.rejected && s.dual && s.may_recycle(0));
        s.retry_v4 = Some(now());
        let mut start = Frame {
            key: (3, 258),
            seq: 1,
            trx: 0,
            fields: s.start_fields()?,
        };
        assert_eq!(start.get(4), b"bearer.example\0");
        assert_eq!(start.num(5), Some(1));
        assert_eq!(start.num(12), None);
        assert!(!s.dual && s.retry_v4.is_none() && !s.rejected);
        s.observe_data(&rejected, None);
        assert!(!s.rejected);
        start.fields = s.start_fields()?;
        assert_eq!(start.num(5), Some(3));
        assert_eq!(start.num(12), Some(1));
        assert!(s.dual);
        Ok(())
    }

    #[test]
    fn accepted_ipv4_retry_keeps_ipv4_until_the_profile_changes() -> Result<()> {
        let mut s = Session::new(json!([1, 2, 3]), json!({}))?;
        s.apn = Some(Apn::parse("bearer.example")?);
        // Home on any RAT. Away from home there is no retry at all.
        s.start_fields()?;
        assert!(!s.dual);
        s.home = true;
        s.start_fields()?;
        assert!(s.dual && !s.v4_start);
        let mut address = vec![0u8; 24];
        address[0] = 1;
        address[4..8].copy_from_slice(&[10, 0, 0, 1]);
        let mut fields = ints(&[(1, 0), (2, 7), (4, 0)]);
        fields.extend([field(5, address), field(6, b"bearer.example\0".to_vec())]);
        let active = Frame {
            key: (3, 769),
            seq: 1,
            trx: 0,
            fields,
        };
        // An accepted dual-stack start leaves the choice open.
        s.accepted = Some(7);
        s.starting = Some(7);
        s.observe_data(&active, None);
        assert!(s.active.contains_key(&7) && !s.v4_only);
        // An accepted IPv4-only retry is remembered.
        s.active.clear();
        s.retry_v4 = Some(now());
        let start = Frame {
            key: (3, 258),
            seq: 1,
            trx: 0,
            fields: s.start_fields()?,
        };
        assert_eq!(start.num(5), Some(1));
        assert!(s.v4_start && !s.dual);
        s.observe_data(&active, None);
        assert!(s.active.contains_key(&7) && s.v4_only && !s.v4_start);
        let again = Frame {
            key: (3, 258),
            seq: 2,
            trx: 0,
            fields: s.start_fields()?,
        };
        assert_eq!(again.num(5), Some(1));
        assert_eq!(again.num(12), None);
        assert!(!s.dual);
        // Another SIM starts over with dual-stack.
        s.discard_profile();
        assert!(!s.v4_only);
        Ok(())
    }

    #[test]
    fn delayed_stop_reply_after_cid_reuse() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let p = tmp.path().join("stop");
        let mut s = Session::new(json!([1, 2, 3]), json!({}))?;
        let trx = s.intent(&p, 1, 11, Stop::Health)?;
        let stopped = Frame {
            key: (3, 770),
            seq: 0,
            trx: 0,
            fields: ints(&[(1, 0), (2, 11)]),
        };
        s.observe_stop(&p, &stopped)?;
        assert!(s.confirmed());
        s.book["pending"] = Value::Null;
        let next = s.intent(&p, 1, 11, Stop::User)?;
        assert_ne!(trx, next);
        let mut reply = Frame {
            key: (3, 515),
            seq: 1,
            trx,
            fields: ints(&[(1, 0), (3, 0), (5, 11)]),
        };
        s.observe_stop(&p, &reply)?;
        assert!(!s.confirmed());
        reply.trx = next;
        s.observe_stop(&p, &reply)?;
        assert!(s.confirmed());
        let reloaded = Session::new(json!([1, 2, 4]), s.book)?;
        assert!(!reloaded.closing());
        Ok(())
    }
    #[test]
    fn no_unowned_recycle() -> Result<()> {
        let mut s = Session::new(json!([1, 2, 3]), json!({}))?;
        s.accepted = Some(3);
        s.starting = Some(3);
        assert!(s.may_recycle(3));
        s.observe_data(
            &Frame {
                key: (3, 769),
                seq: 0,
                trx: 0,
                fields: vec![int(1, 0), int(2, 3), field(6, b"ims\0".to_vec())],
            },
            None,
        );
        assert!(!s.may_recycle(3));
        assert!(!s.may_recycle(4));
        Ok(())
    }
}
