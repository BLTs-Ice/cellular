//! Only the existing dialog may attach a prepared ePDG tunnel. Negotiation
//! proceeds concurrently with SIP, RTP and hangup handling on LTE.
use super::*;
use handover::{read_start, record, split};
use std::sync::mpsc::{Receiver, TryRecvError};
#[cfg(test)]
mod tests;

pub(super) struct Attempt {
    id: u64,
    expires: f64,
    card: Option<Channel>,
    challenged: bool,
    result: Receiver<Result<wifi::Prepared>>,
    ready: Option<wifi::Prepared>,
}

impl Attempt {
    fn begin(
        id: u64,
        target: &[u8],
        connector: &wifi::Connector,
        local: Ipv6Addr,
        proxy: Ipv6Addr,
    ) -> Result<Self> {
        let (expires, link) = read_start(target, boot_time())?;
        let (card, result) = connector.begin(link, (local, proxy))?;
        Ok(Self {
            id,
            expires,
            card: Some(card),
            challenged: false,
            result,
            ready: None,
        })
    }
    fn authenticate(&mut self, response: &[u8]) -> Result<()> {
        ensure!(
            self.challenged && (36..=48).contains(&response.len()),
            "usim-input"
        );
        let card = self.card.take().context("usim-inactive")?;
        ensure!(card.read(33)?.is_none(), "usim-input");
        card.send(response)
    }
    fn progress(&mut self, control: &Channel) -> Result<()> {
        if self.ready.is_some() {
            return Ok(());
        }
        match self.result.try_recv() {
            Ok(result) => {
                let ready = result?;
                ensure!(self.challenged && self.card.is_none(), "usim-inactive");
                self.ready = Some(ready);
                return control.tell(json!({"kind":"wifi","attempt":self.id,"stage":"ready"}));
            }
            Err(TryRecvError::Disconnected) => bail!("wifi-worker-exit"),
            Err(TryRecvError::Empty) => {}
        }
        if !self.challenged {
            if let Some(challenge) = self.card.as_ref().context("usim-inactive")?.read(33)? {
                ensure!(challenge.len() == 32, "usim-input");
                self.challenged = true;
                control.send(&record(b"wifi-aka ", self.id, &challenge))?;
            }
        }
        Ok(())
    }
}
impl Live<'_> {
    fn can_move(&self) -> bool {
        self.route.mux.is_some()
            && self.route.tunnel.is_none()
            && self.call.dialog.answered
            && self.call.dialog.state == "active"
            && self.call.started
            && !self.call.hanging
            && !self.call.done
            && self.call.leg.is_some()
            && self.call.media.active()
    }
    fn wifi_failure(&mut self, id: u64, err: anyhow::Error) -> Result<()> {
        if self.call.returning.as_ref().is_some_and(|a| a.id == id) {
            self.call.returning = None;
        }
        self.control.tell(
            json!({"kind":"wifi","attempt":id,"stage":"failed","reason":worker::reason(&err)}),
        )
    }
    pub(super) fn poll_wifi(&mut self) -> Result<()> {
        let Some(attempt) = &self.call.returning else {
            return Ok(());
        };
        let id = attempt.id;
        if !self.can_move() {
            return self.wifi_failure(id, anyhow::anyhow!("state-changed"));
        }
        if boot_time() >= attempt.expires {
            return self.wifi_failure(id, anyhow::anyhow!("wifi-timeout"));
        }
        if let Err(e) = self.call.returning.as_mut().unwrap().progress(self.control) {
            self.wifi_failure(id, e)?;
        }
        Ok(())
    }
    pub(super) fn wifi_command(&mut self, bytes: &[u8]) -> Result<()> {
        let Some(at) = bytes.iter().position(|&b| b == b' ') else {
            return Ok(());
        };
        let (op, rest) = bytes.split_at(at + 1);
        let Ok((id, body)) = split(rest) else {
            return Ok(());
        };
        if op == b"wifi-start " {
            if self.call.returning.is_some() || !self.can_move() {
                return self.wifi_failure(id, anyhow::anyhow!("state-changed"));
            }
            let start = self
                .route
                .connector
                .as_ref()
                .context("wifi-unavailable")
                .and_then(|c| Attempt::begin(id, body, c, self.c.local, self.c.peer));
            match start {
                Ok(pending) => self.call.returning = Some(pending),
                Err(e) => self.wifi_failure(id, e)?,
            }
            return Ok(());
        }
        let Some(p) = self.call.returning.as_ref().filter(|p| p.id == id) else {
            return Ok(());
        };
        if op == b"wifi-cancel " {
            self.call.returning = None;
            return Ok(());
        }
        if !self.can_move() || boot_time() >= p.expires {
            return self.wifi_failure(id, anyhow::anyhow!("state-changed"));
        }
        match op {
            b"wifi-reply " => {
                if let Err(e) = self.call.returning.as_mut().unwrap().authenticate(body) {
                    self.wifi_failure(id, e)?;
                }
            }
            b"wifi-commit " if body.is_empty() => {
                let pending = self.call.returning.take().unwrap();
                let switched = pending
                    .ready
                    .context("wifi-no-tunnel")
                    .and_then(|candidate| {
                        candidate.commit(
                            self.route.mux.as_mut().context("invalid-mux")?,
                            self.c.local,
                            self.c.peer,
                            pending.expires,
                        )
                    });
                match switched {
                    Err(e) => self.wifi_failure(id, e)?,
                    Ok(mut tunnel) => {
                        self.change_access(tunnel.pani.take().as_deref())?;
                        self.route.tunnel = Some(tunnel);
                        self.route.mux = None;
                        self.control
                            .tell(json!({"kind":"wifi","attempt":id,"stage":"switched"}))?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}
