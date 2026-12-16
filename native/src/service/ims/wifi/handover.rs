//! A connector retained in the phone's original network namespace.
//! The preparation thread owns the IKE namespace for this tunnel's lifetime.
//! The live dialog, media sockets and SIP IPsec state never move.
use super::*;
use std::{
    sync::mpsc::{self, Receiver, Sender, SyncSender},
    sync::Arc,
    thread,
};

type Target = (String, Ipv4Addr);
struct Request {
    target: Target,
    existing: (Ipv6Addr, Ipv6Addr),
    ike: Channel,
    result: Sender<Result<Prepared>>,
}

pub(in crate::service::ims) struct Connector {
    requests: Option<SyncSender<Request>>,
    thread: Option<thread::JoinHandle<()>>,
    subscriber: Arc<Subscription>,
}

impl Connector {
    pub fn new(subscriber: Arc<Subscription>) -> Result<Self> {
        // A rendezvous, not a queue. Never start work for a call that
        // ended while a previous IKE session was shutting down.
        let (requests, pending) = mpsc::sync_channel::<Request>(0);
        let owner = subscriber.clone();
        let thread = thread::Builder::new()
            .name("ims-wlan".into())
            .spawn(move || {
                // One IKE instance per registration. Never overlap the old
                // charon and a new one, including during cancellation.
                while let Ok(req) = pending.recv() {
                    let id = owner.clone();
                    if let Ok(job) = thread::Builder::new()
                        .name("ims-epdg".into())
                        .spawn(move || req.run(&id))
                    {
                        let _ = job.join();
                    }
                }
            })?;
        Ok(Self {
            requests: Some(requests),
            thread: Some(thread),
            subscriber,
        })
    }
    pub fn begin(
        &self,
        target: Target,
        existing: (Ipv6Addr, Ipv6Addr),
    ) -> Result<(Channel, Receiver<Result<Prepared>>)> {
        let (card, ike) = Channel::pair()?;
        card.send(self.subscriber.nai().as_bytes())?;
        let (result, rx) = mpsc::channel();
        self.requests
            .as_ref()
            .context("wifi-unavailable")?
            .try_send(Request {
                target,
                existing,
                ike,
                result,
            })
            .map_err(|_| anyhow::anyhow!("wifi-busy"))?;
        Ok((card, rx))
    }
}

impl Drop for Connector {
    fn drop(&mut self) {
        // Route drops the tunnel first. Reap charon and its VICI socket
        // before the worker exits, within the owner's close deadline.
        drop(self.requests.take());
        if let Some(job) = self.thread.take() {
            let end = now() + 12.;
            while !job.is_finished() && now() < end {
                nap(0.01);
            }
            if job.is_finished() {
                let _ = job.join();
            }
        }
    }
}

impl Request {
    fn run(self, id: &Subscription) {
        let prepared = (|| {
            ensure!(link::wifi_link()? == self.target, "wifi-no-link");
            Prepared::negotiate(&self.target.0, id, &self.ike, Some(self.existing))
        })();
        match prepared {
            Ok(mut p) => {
                // PR_SET_PDEATHSIG tracks the actual spawning thread.
                // Stay alive as long as the SIP thread owns this gateway.
                let (retire, done) = mpsc::channel();
                p.uplink.retire = Some(retire);
                if self.result.send(Ok(p)).is_ok() {
                    drop(done.recv());
                }
            }
            Err(e) => {
                let _ = self.result.send(Err(e));
            }
        }
    }
}
