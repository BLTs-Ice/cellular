//! What clients are told, and in which form. Every one of them gets its own
//! connection. A client that does not read what it asked for is dropped.
use super::*;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Topic {
    /// The SIM and its PIN, for a prompt that shall know nothing else.
    Sim,
    /// Calls, messages and the SIM.
    Phone,
    /// The status as well, and everything there is at the start.
    All,
}
impl Topic {
    pub(super) fn of(words: &[&str]) -> Option<Self> {
        match words {
            ["sim", "events"] => Some(Self::Sim),
            ["events"] => Some(Self::Phone),
            ["events", "all"] => Some(Self::All),
            _ => None,
        }
    }
    fn covers(self, event: &Value) -> bool {
        match self {
            Self::Sim => event["event"] == "sim",
            Self::Phone => event["event"] != "status",
            Self::All => true,
        }
    }
}

pub(super) struct Subscriber {
    pub(super) stream: UnixStream,
    topic: Topic,
}
const SUBSCRIBERS: usize = 64;

/// Where the answer to a request goes, and whether as JSON.
pub(super) struct Reply {
    pub(super) stream: UnixStream,
    pub(super) json: bool,
}
impl Reply {
    pub(super) fn send(&mut self, result: &Result<String>) -> std::io::Result<()> {
        let line = match (result, self.json) {
            (Ok(text), false) if text.is_empty() => "ok".to_owned(),
            (Ok(text), false) => format!("ok {text}"),
            (Err(e), false) => format!("error: {}", describe(e)),
            (Ok(text), true) => json!({"ok":true,"result":structure(text)}).to_string(),
            (Err(e), true) => {
                let e = describe(e);
                json!({"ok":false,"code":e.code,"args":e.args,"message":e.to_string()}).to_string()
            }
        };
        self.stream.write_all(format!("{line}\n").as_bytes())
    }
}
/// Some answers are JSON already, others are words like `call=3`.
fn structure(text: &str) -> Value {
    if text.is_empty() {
        return Value::Null;
    }
    if let Ok(v) = serde_json::from_str(text) {
        return v;
    }
    let field = |word: &str| {
        let (key, value) = word.split_once('=')?;
        let number = |s: &str| s.parse::<u64>().map_or_else(|_| json!(s), |n| json!(n));
        let value = match key {
            "call" => number(value),
            "reference" => value.split(',').map(number).collect(),
            _ => json!(value),
        };
        Some((key.to_owned(), value))
    };
    text.split_whitespace()
        .map(field)
        .collect::<Option<serde_json::Map<_, _>>>()
        .map_or_else(|| json!(text), Value::Object)
}

impl Service {
    pub(super) fn emit(&mut self, v: &Value) {
        let line = format!("{v}\n");
        self.subscribers
            .retain_mut(|c| !c.topic.covers(v) || c.stream.write_all(line.as_bytes()).is_ok());
        if v["event"] == "call" {
            // Whatever the service is waiting for right now, the phone must
            // not go back to sleep in the meantime.
            self.stay_awake();
        }
    }
    /// The same as in the file, without having to watch it.
    pub(super) fn emit_status(&mut self) {
        if self.told != self.state && self.subscribers.iter().any(|c| c.topic == Topic::All) {
            self.told = self.state.clone();
            self.emit(&json!({"event":"status","status":self.state}));
        }
    }
    pub(super) fn subscribe(&mut self, mut to: Reply, topic: Topic) -> Result<()> {
        ensure!(self.subscribers.len() < SUBSCRIBERS, "subscriber limit");
        let mut lines = vec![];
        if topic == Topic::All {
            lines.push(json!({"event":"status","status":self.state}));
        }
        if topic != Topic::Phone {
            let sim = self.radio.sim.status;
            lines.push(json!({"event":"sim","kind":"snapshot",
                "state":sim.lock.label(),"enabled":sim.enabled}));
        }
        if topic != Topic::Sim {
            let ims = self.state["ims_call"].as_str().unwrap_or_default();
            for call in self.calls.values() {
                let mut v = calls::event(call);
                if !ims.is_empty() && self.state["call_id"] == call["id"] {
                    v["bearer"] = json!(ims);
                }
                lines.push(v);
            }
        }
        if topic == Topic::All {
            for record in self.records()? {
                lines.push(json!({"event":"sms","record":record}));
            }
            lines.push(json!({"event":"ready"}));
        }
        // It has asked for this and is about to read it, so this can wait
        // for a moment. Later events cannot.
        to.send(&Ok(String::new()))?;
        let lines: String = lines.iter().map(|v| format!("{v}\n")).collect();
        to.stream.write_all(lines.as_bytes())?;
        to.stream.set_nonblocking(true)?;
        self.subscribers.push(Subscriber {
            stream: to.stream,
            topic,
        });
        Ok(())
    }
}
