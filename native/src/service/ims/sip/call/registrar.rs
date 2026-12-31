//! The worker with a registrar at the other end of a loopback connection.
//! Nothing leaves this computer.
use super::{
    tests::{client, packet},
    *,
};
use std::{
    io::{Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    thread,
    time::{Duration, Instant},
};

/// How much faster time passes.
const PACE: f64 = 40.;

struct Registrar {
    tcp: TcpStream,
    buffer: Vec<u8>,
    listener: TcpListener,
    owner: Channel,
}
impl Registrar {
    fn sleep(&self, seconds: f64) {
        thread::sleep(Duration::from_secs_f64(seconds / PACE));
    }
    /// Close the connection.
    fn hang_up(&mut self) {
        self.tcp.shutdown(std::net::Shutdown::Both).unwrap();
    }
    /// Whether the worker opens a new one within so many seconds.
    fn accept(&mut self, seconds: f64) -> bool {
        self.listener.set_nonblocking(true).unwrap();
        let end = Instant::now() + Duration::from_secs_f64(seconds / PACE);
        while Instant::now() < end {
            while let Ok(Some(_)) = self.owner.read(2048) {}
            if let Ok((tcp, _)) = self.listener.accept() {
                tcp.set_nonblocking(false).unwrap();
                tcp.set_read_timeout(Some(Duration::from_millis(5)))
                    .unwrap();
                (self.tcp, self.buffer) = (tcp, Vec::new());
                return true;
            }
            thread::sleep(Duration::from_millis(2));
        }
        false
    }
    /// The next request with this method, if one comes within so many seconds.
    fn wait(&mut self, method: &str, seconds: f64) -> Option<Message> {
        let end = Instant::now() + Duration::from_secs_f64(seconds / PACE);
        while Instant::now() < end {
            // Reports to the service. Nobody else reads them here.
            while let Ok(Some(_)) = self.owner.read(2048) {}
            if let Some(end) = message::split(&self.buffer) {
                let head = Message::head(&self.buffer[..end]).unwrap();
                self.buffer.drain(..end + 4 + head.length().unwrap());
                if head.start.starts_with(method) {
                    return Some(head);
                }
                continue;
            }
            let mut bytes = [0; 4096];
            match self.tcp.read(&mut bytes) {
                Ok(0) => return None,
                Ok(n) => self.buffer.extend(&bytes[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => return None,
            }
        }
        None
    }
    /// Whether the worker asks for a ringing tone, or no longer, within so many
    /// seconds.
    fn rings(&self, ring: bool, seconds: f64) -> bool {
        let end = Instant::now() + Duration::from_secs_f64(seconds / PACE);
        while Instant::now() < end {
            while let Ok(Some(report)) = self.owner.read(2048) {
                let report: Value = serde_json::from_slice(&report).unwrap();
                if report["ring"] == ring {
                    return true;
                }
            }
            thread::sleep(Duration::from_millis(2));
        }
        false
    }
    fn answer(&mut self, request: &Message, status: &str, seconds: u32) {
        let get = |name| request.one(name).unwrap();
        let contact = get("contact").rsplit_once('=').unwrap().0;
        let answer = format!(
            "SIP/2.0 {status}\r\nVia: {}\r\nCall-ID: {}\r\nCSeq: {}\r\nContact: {contact}={seconds}\r\nContent-Length: 0\r\n\r\n",
            get("via"),
            get("call-id"),
            get("cseq")
        );
        self.tcp.write_all(answer.as_bytes()).unwrap();
    }
}

/// Runs the worker, registered for so many seconds, until the registrar hangs
/// up the connection for good. The result is why it ended.
fn serve(
    valid: u32,
    prepare: impl FnOnce(&mut Live),
    registrar: impl FnOnce(&mut Registrar) + Send + 'static,
) -> String {
    serve_over(false, valid, prepare, registrar)
}
/// `again`: the worker may open another connection.
fn serve_over(
    again: bool,
    valid: u32,
    prepare: impl FnOnce(&mut Live),
    registrar: impl FnOnce(&mut Registrar) + Send + 'static,
) -> String {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let near = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let far = listener.accept().unwrap().0;
    far.set_read_timeout(Some(Duration::from_millis(5)))
        .unwrap();
    let (control, owner) = Channel::pair().unwrap();
    let peer = thread::spawn(move || {
        let mut peer = Registrar {
            tcp: far,
            buffer: Vec::new(),
            listener,
            owner,
        };
        registrar(&mut peer);
        // Only the connection is closed. The service is still there.
        peer.owner
    });
    pace::set(PACE);
    let mut c = client("2001:db8::40");
    let mut flow = Flow::over(near, again).unwrap();
    let mut route = Route {
        local: c.local,
        mux: None,
        tunnel: None,
        connector: None,
    };
    let mut live = Live {
        c: &mut c,
        flow: &mut flow,
        route: &mut route,
        control: &control,
        call: Current::default(),
        grant: Grant::new(boot_time(), valid).unwrap(),
        renewal: None,
        access_changed: false,
        retry: 0.,
        checked: f64::NEG_INFINITY,
        result: "waiting",
    };
    prepare(&mut live);
    let result = live.run();
    pace::set(1.);
    peer.join().unwrap();
    result.map_or_else(|e| e.to_string(), |()| "closed".into())
}
/// Somebody is talking.
fn connected(live: &mut Live) {
    live.call.started = true;
    live.call.dialog.answered = true;
    live.call.dialog.state = "active";
}

#[test]
fn a_late_renewal_on_the_old_route_cannot_hide_a_new_access_network() {
    const LTE: &str = "3GPP-E-UTRAN-FDD;utran-cell-id-3gpp=0010712340ABCDEF";
    const WIFI: &str = "IEEE-802.11;i-wlan-node-id=02abcdef1234";
    let end = serve(
        3600,
        |live| {
            connected(live);
            live.change_access(Some(LTE)).unwrap();
            live.stay_registered().unwrap();
            assert!(live.renewal.is_some());
            live.change_access(Some(WIFI)).unwrap();
        },
        |r| {
            let old = r.wait("REGISTER", 20.).expect("missing LTE renewal");
            assert_eq!(old.one("p-access-network-info").unwrap(), LTE);
            r.answer(&old, "200 OK", 3600);
            let new = r.wait("REGISTER", 20.).expect("missing Wi-Fi renewal");
            assert_eq!(new.one("p-access-network-info").unwrap(), WIFI);
            assert_ne!(old.one("cseq").unwrap(), new.one("cseq").unwrap());
            r.answer(&new, "200 OK", 3600);
            assert!(r.wait("REGISTER", 8.).is_none());
        },
    );
    assert_eq!(end, "sip-empty");
}
#[test]
fn a_long_call_keeps_its_registration() {
    let end = serve(240, connected, |r| {
        for _ in 0..2 {
            let request = r.wait("REGISTER", 200.).expect("no renewal");
            r.answer(&request, "200 OK", 240);
        }
        r.wait("REGISTER", 20.);
    });
    assert_eq!(end, "sip-empty");
}
#[test]
fn a_call_goes_on_without_a_renewal() {
    let end = serve(240, connected, |r| {
        let first = r.wait("REGISTER", 200.).expect("no renewal");
        r.answer(&first, "500 Server Internal Error", 0);
        // The second one is lost.
        r.wait("REGISTER", 200.).expect("no second try");
        let third = r.wait("REGISTER", 200.).expect("no third try");
        r.answer(&third, "200 OK", 240);
        r.wait("REGISTER", 60.);
    });
    assert_eq!(end, "sip-empty");
}
#[test]
fn a_call_that_comes_during_a_renewal_goes_on_ringing() {
    let mut caller = client("2001:db8::42");
    let invite = Dialog::default()
        .actions(&mut caller, Op::Dial, b"+12025550123")
        .unwrap();
    let invite = packet(&invite, b"INVITE ");
    let end = serve(
        240,
        |_| (),
        move |r| {
            r.wait("REGISTER", 200.).expect("no renewal");
            r.tcp.write_all(&invite).unwrap();
            r.wait("SIP/2.0 180", 5.).expect("does not ring");
            // Nobody answers the request to renew. That is no reason to hang up.
            assert!(r.wait("SIP/2.0 4", 30.).is_none());
        },
    );
    assert_eq!(end, "sip-empty");
}
#[test]
fn a_registration_that_ran_out_in_sleep_is_left_alone() {
    let end = serve(
        60,
        |_| pace::sleep(60.),
        |r| {
            // The network has forgotten the phone and its keys.
            assert!(r.wait("REGISTER", 30.).is_none());
        },
    );
    assert_eq!(end, "ims-expired");
}

#[test]
fn a_connection_that_was_idle_is_opened_again() {
    let end = serve_over(
        true,
        3600,
        |_| (),
        |r| {
            r.sleep(300.);
            for _ in 0..2 {
                r.hang_up();
                assert!(r.accept(5.), "not opened again");
                // The answer proves that the phone is still registered.
                let request = r.wait("REGISTER", 5.).expect("no renewal");
                r.answer(&request, "200 OK", 3600);
                r.sleep(90.);
            }
            // The phone hears that it is not.
            r.hang_up();
            assert!(r.accept(5.));
            let request = r.wait("REGISTER", 5.).expect("no renewal");
            r.answer(&request, "403 Forbidden", 0);
            assert!(!r.accept(20.));
        },
    );
    assert_eq!(end, "ims-refresh");
}
#[test]
fn a_network_that_hangs_up_after_each_answer_is_asked_once() {
    let end = serve_over(
        true,
        240,
        |_| (),
        |r| {
            r.wait("SUBSCRIBE", 5.).expect("no subscription");
            // It may have forgotten the phone, so that is asked at once.
            // After that a renewal is due every 120 seconds, and only then.
            r.hang_up();
            for limit in [5., 30., 30.] {
                assert!(r.accept(limit), "no connection for the renewal");
                let request = r.wait("REGISTER", 5.).expect("no renewal");
                r.answer(&request, "200 OK", 240);
                r.hang_up();
                assert!(!r.accept(100.));
            }
            // Now it hangs up instead of an answer, and once more.
            for _ in 0..2 {
                assert!(r.accept(30.));
                r.wait("REGISTER", 5.).expect("no renewal");
                r.hang_up();
            }
            assert!(!r.accept(20.));
        },
    );
    assert_eq!(end, "sip-empty");
}
#[test]
fn a_network_that_forgets_the_phone_at_once_is_noticed() {
    // Seen 11 seconds after a registration that followed one the phone
    // could not sign off from.
    let end = serve_over(
        true,
        7200,
        |_| (),
        |r| {
            r.wait("SUBSCRIBE", 5.).expect("no subscription");
            r.sleep(11.);
            r.hang_up();
            assert!(r.accept(5.), "not opened again");
            r.wait("REGISTER", 5.).expect("no renewal");
            r.hang_up();
            assert!(!r.accept(20.));
        },
    );
    assert_eq!(end, "sip-empty");
}
#[test]
fn a_request_after_a_long_sleep_uses_a_new_connection() {
    // The network has hung up, and the renewal is due, at the same time.
    let end = serve_over(
        true,
        240,
        |_| {
            pace::sleep(130.);
            nap(5.);
        },
        |r| {
            r.hang_up();
            assert!(r.accept(20.), "no connection for the renewal");
            let request = r.wait("REGISTER", 5.).expect("no renewal");
            assert!(request.one("cseq").unwrap().ends_with(" REGISTER"));
            r.answer(&request, "200 OK", 240);
            // One request was enough.
            assert!(r.wait("REGISTER", 60.).is_none());
            r.owner.send(b"close").unwrap();
            r.sleep(5.);
        },
    );
    assert_eq!(end, "closed");
}
#[test]
fn a_caller_hears_that_it_rings() {
    let dial = |live: &mut Live| live.perform(Op::Dial, b"+12025550123").unwrap();
    let end = serve(240, dial, |r| {
        let invite = r.wait("INVITE ", 40.).expect("does not call");
        let get = |name| invite.one(name).unwrap();
        let say = |status, media| {
            format!(
                "SIP/2.0 {status}\r\nVia: {}\r\nFrom: {}\r\nTo: {};tag=1\r\nCall-ID: {}\r\nCSeq: {}\r\n\
                 {media}Content-Length: 0\r\n\r\n",
                get("via"),
                get("from"),
                get("to"),
                get("call-id"),
                get("cseq")
            )
        };
        // The network looks for the other phone.
        let looking = say("183 Session Progress", "P-Early-Media: inactive, gated\r\n");
        r.tcp.write_all(looking.as_bytes()).unwrap();
        assert!(!r.rings(true, 10.));
        r.tcp.write_all(say("180 Ringing", "").as_bytes()).unwrap();
        assert!(r.rings(true, 40.));
        // From here on the network plays something.
        let playing = say("180 Ringing", "P-Early-Media: sendrecv, gated\r\n");
        r.tcp.write_all(playing.as_bytes()).unwrap();
        assert!(r.rings(false, 40.));
    });
    assert_eq!(end, "sip-empty");
}
#[test]
fn a_call_outlives_its_connection() {
    let end = serve_over(true, 240, connected, |r| {
        r.sleep(70.);
        // The renewal gets no answer either.
        r.hang_up();
        assert!(r.accept(5.));
        r.wait("REGISTER", 5.).expect("no renewal");
        r.hang_up();
        assert!(r.accept(100.), "no second try");
        r.wait("REGISTER", 5.).expect("no renewal");
        r.sleep(30.);
        // Only the service ends the call.
        r.owner.send(b"close").unwrap();
        r.sleep(5.);
    });
    // The call engine has no step for the end of a call it never heard of.
    assert_eq!(end, "ims-step");
}

#[test]
fn the_owner_gets_the_region_without_the_registered_number() {
    for region in ["FR", "TR", "US", ""] {
        let end = serve(
            240,
            |live| live.c.region = region,
            move |r| {
                let deadline = Instant::now() + Duration::from_secs(1);
                loop {
                    assert!(Instant::now() < deadline, "missing registration report");
                    if let Some(bytes) = r.owner.read(2048).unwrap() {
                        let report: Value = serde_json::from_slice(&bytes).unwrap();
                        if report["kind"] == "ready" {
                            assert_eq!(
                                report,
                                json!({"kind":"ready","seconds":240,"region":region})
                            );
                            break;
                        }
                    }
                    r.sleep(0.1);
                }
                r.owner.send(b"close").unwrap();
                r.sleep(5.);
            },
        );
        assert_eq!(end, "closed");
    }
}
