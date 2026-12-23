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
    owner: Channel,
}
impl Registrar {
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
/// up the connection. The result is why it ended.
fn serve(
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
            owner,
        };
        registrar(&mut peer);
        // Only the connection is closed. The service is still there.
        peer.owner
    });
    pace::set(PACE);
    let mut c = client("2001:db8::40");
    let mut flow = Flow::over(near).unwrap();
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
        retry: 0.,
        result: "waiting",
    };
    prepare(&mut live);
    let result = live.run();
    pace::set(1.);
    peer.join().unwrap();
    result.unwrap_err().to_string()
}
/// Somebody is talking.
fn connected(live: &mut Live) {
    live.call.started = true;
    live.call.dialog.answered = true;
    live.call.dialog.state = "active";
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
