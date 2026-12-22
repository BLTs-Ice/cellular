//! Messages on their way out. The network can take a minute for each part.
//! Only the client that sent the message waits for that.
use super::*;
use telephony::{Message, SEND};

const PATIENCE: f64 = 60.;

pub(super) struct Outgoing {
    message: Message,
    /// Gets the reply in the end, if it is still there by then.
    pub(super) client: Option<UnixStream>,
    /// The part that the modem is working on, and until when to wait.
    waiting: Option<(u16, f64)>,
    failed: Option<anyhow::Error>,
}

impl Service {
    pub(super) fn queue_message(&mut self, number: &str, text: &str) -> Result<()> {
        self.sms_ref = self.sms_ref.wrapping_add(1);
        let message = Message::new(self, self.sms_ref, number, text)?;
        self.outbox.push_back(Outgoing {
            message,
            client: None,
            waiting: None,
            failed: None,
        });
        Ok(())
    }

    /// Hand the next part to the modem once the one before is through.
    pub(super) fn deliver(&mut self) {
        while let Some(m) = self.outbox.front_mut() {
            if let Some(e) = m.failed.take() {
                self.finish(Err(e));
                continue;
            }
            if self.port.is_none() {
                self.finish(Err(notice!("modem_lost").into()));
                continue;
            }
            if let Some((_, end)) = m.waiting {
                if now() < end {
                    return;
                }
                self.finish(Err(
                    std::io::Error::from(std::io::ErrorKind::TimedOut).into()
                ));
                continue;
            }
            let Some(fields) = m.message.part() else {
                let result = m.message.result();
                self.finish(Ok(result));
                continue;
            };
            let sent = self
                .port
                .as_mut()
                .expect("checked")
                .send(SEND, fields, None);
            let m = self.outbox.front_mut().expect("checked");
            match sent {
                Ok(trx) => m.waiting = Some((trx, now() + PATIENCE)),
                Err(e) => m.failed = Some(e),
            }
        }
    }

    pub(super) fn message_reply(&mut self, f: &Frame) {
        let Some(m) = self.outbox.front_mut() else {
            return;
        };
        let Some((trx, _)) = m.waiting else { return };
        m.failed = match matches_reply(f, SEND, trx) {
            Ok(false) => return,
            Ok(true) => m.message.sent(f).err(),
            Err(e) => Some(e),
        };
        m.waiting = None;
    }

    fn finish(&mut self, result: Result<String>) {
        let client = self.outbox.pop_front().and_then(|m| m.client);
        let line = match &result {
            Ok(text) => format!("ok {text}\n"),
            Err(e) => {
                self.error(e);
                format!("error: {}\n", describe(e))
            }
        };
        if let Some(mut client) = client {
            let _ = client.write_all(line.as_bytes());
        }
    }
}
