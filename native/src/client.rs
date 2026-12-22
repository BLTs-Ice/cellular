//! Unprivileged, one request per connection. A disconnect after a write is
//! an unknown outcome. Reconnecting could place a second call or send twice.
use anyhow::{bail, ensure, Context, Result};
mod contact_client;
mod pin_prompt;
use base64::{engine::general_purpose::STANDARD, Engine};
use cellular::{
    board::{snapshot, Board},
    LIMIT, RUN,
};
use std::{
    env,
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    process::ExitCode,
    time::Duration,
};

const HELP: &str = "Control the Intel cellular service.

Usage:
  cellular doctor
  cellular status
  cellular modem restart
  cellular data on|off|toggle
  cellular max 2g|3g|4g
  cellular ims status
  cellular ims volte|wifi on|off
  cellular sim
  cellular sim events
  cellular sim contacts capacity|email-capacity|list
  cellular sim contacts get|check SLOT
  cellular sim contacts write|replace|remove SLOT [--stdin]
  cellular sim contacts remove-with-email SLOT [--stdin]
  cellular sim pin status
  cellular sim pin unlock|enable|disable|change|unblock [--stdin]
  cellular calls
  cellular answer [ID]
  cellular hang-up [ID]
  cellular dial NUMBER
  cellular dtmf DIGITS
  cellular sms-send NUMBER TEXT

For contacts, write requires a free slot. Enter name and number on separate
lines. For replace or remove, supply the original pair first. To erase one
linked email with its contact, use remove-with-email and enter the exact
current email on the third line. With --stdin, close the pipe after the
last line. Never put private fields in command arguments.

Enter PIN1 or PUK1 only at the hidden prompt. For a trusted UI, --stdin takes
one line for unlock, enable or disable, three for change or unblock (current PIN or
PUK, new PIN, repeat new PIN). Never put codes in arguments. No automatic retry.
Calls, messages and data can incur charges. Use another phone for emergencies.";

fn encode(args: &[String]) -> Result<String> {
    let mut line = if args[0].eq_ignore_ascii_case("sms-send") {
        ensure!(args.len() >= 3, "usage: cellular sms-send NUMBER TEXT");
        format!(
            "sms-send {} {}",
            args[1],
            STANDARD.encode(args[2..].join(" "))
        )
    } else {
        args.join(" ")
    };
    ensure!(
        !line.trim().is_empty() && !line.contains(['\r', '\n', '\0']),
        "invalid command line"
    );
    let mut words = line.split_whitespace();
    ensure!(
        !(words.next().is_some_and(|s| s.eq_ignore_ascii_case("sim"))
            && words.next().is_some_and(
                |s| s.eq_ignore_ascii_case("pin") || s.eq_ignore_ascii_case("contacts")
            )),
        "use a dedicated SIM command without private values in arguments"
    );
    ensure!(line.len() < LIMIT, "command too long");
    line.push('\n');
    Ok(line)
}

fn exchange(mut stream: UnixStream, line: &str) -> Result<String> {
    let timeout = Some(Duration::from_secs(430));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    stream.write_all(line.as_bytes())?;
    response(&mut BufReader::new(stream))
}

fn response(reader: &mut impl BufRead) -> Result<String> {
    let mut buf = Vec::new();
    reader.take(LIMIT as u64 + 1).read_until(b'\n', &mut buf)?;
    ensure!(buf.len() <= LIMIT, "invalid response from cellular service");
    ensure!(
        buf.pop() == Some(b'\n'),
        "connection closed before the result was confirmed"
    );
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn sim_events(mut stream: UnixStream, output: &mut impl Write) -> Result<()> {
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.write_all(b"sim events\n")?;
    let mut input = BufReader::new(stream);
    ensure!(
        response(&mut input)? == "ok",
        "SIM event stream unavailable"
    );
    input.get_ref().set_read_timeout(None)?;
    loop {
        let line = response(&mut input)?;
        let v: serde_json::Value = serde_json::from_str(&line).context("invalid SIM event")?;
        ensure!(v["event"] == "sim", "unexpected event");
        writeln!(output, "{line}")?;
        output.flush()?;
    }
}

fn run(args: &[String], run: &Path) -> Result<u8> {
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help") {
        println!("{HELP}");
        return Ok(if args.is_empty() { 2 } else { 0 });
    }
    if args == ["doctor"] {
        let here = env::current_exe()?;
        let package = here
            .parent()
            .and_then(Path::parent)
            .context("missing installation")?
            .join("lib/cellular");
        println!("{:#}", Board::system(package).report());
        return Ok(0);
    }
    if args == ["status"] {
        let v = snapshot(&run.join("status.json")).context("cellular status is unavailable")?;
        println!("{v:#}");
        return Ok(0);
    }
    if args[0].eq_ignore_ascii_case("events") {
        bail!("events is a subscription on the service socket");
    }
    if args == ["sim", "events"] {
        let socket = UnixStream::connect(run.join("control.sock"))
            .context("cellular service unavailable")?;
        sim_events(socket, &mut std::io::stdout().lock())?;
        return Ok(0);
    }
    if args.len() >= 2 && args[0] == "sim" && args[1] == "pin" {
        return pin_prompt::run(&args[2..], run);
    }
    if args.len() >= 2 && args[0] == "sim" && args[1] == "contacts" {
        return contact_client::run(&args[2..], run);
    }
    let line = encode(args)?;
    let socket =
        UnixStream::connect(run.join("control.sock")).context("cellular service unavailable")?;
    let text = exchange(socket, &line)?;
    println!("{text}");
    Ok(u8::from(!(text == "ok" || text.starts_with("ok "))))
}

fn main() -> ExitCode {
    let args = env::args_os()
        .skip(1)
        .map(|s| s.into_string())
        .collect::<Result<Vec<_>, _>>();
    let Ok(args) = args else {
        eprintln!("invalid command line");
        return ExitCode::FAILURE;
    };
    match run(&args, Path::new(RUN)) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn sim_stream_keeps_prefetched_events_and_rejects_unexpected_content() -> Result<()> {
        let (mut a, b) = UnixStream::pair()?;
        let expected = b"{\"event\":\"sim\",\"kind\":\"snapshot\",\"state\":\"absent\"}\n";
        a.write_all(b"ok\n")?;
        a.write_all(expected)?;
        a.write_all(b"{\"event\":\"call\",\"number\":\"synthetic\"}\n")?;
        a.shutdown(std::net::Shutdown::Write)?;
        let mut out = Vec::new();
        assert!(sim_events(b.try_clone()?, &mut out).is_err());
        b.shutdown(std::net::Shutdown::Write)?;
        let mut cmd = String::new();
        a.read_to_string(&mut cmd)?;
        assert_eq!(cmd, "sim events\n");
        assert_eq!(out, expected);
        Ok(())
    }

    #[test]
    fn line_safety_and_utf8_sms() {
        assert_eq!(
            encode(&strings(&["sms-send", "555", "Good\nmorning", "Alex"])).unwrap(),
            "sms-send 555 R29vZAptb3JuaW5nIEFsZXg=\n"
        );
        for args in [
            &["dial", "555\nanswer"][..],
            &["sms-send", "555\r", "abc"],
            &["sms-send", "555", &"a".repeat(50000)],
            &[""],
        ] {
            assert!(encode(&strings(args)).is_err());
        }
    }

    #[test]
    fn single_request_fragmented_reply_and_unknown_outcome() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let run_dir = tmp.path();
        let sock = UnixListener::bind(run_dir.join("control.sock"))?;
        assert!(run(&strings(&["status"]), run_dir).is_err());
        std::fs::write(run_dir.join("status.json"), r#"{"data":false}"#)?;
        assert_eq!(run(&strings(&["status"]), run_dir)?, 0);
        let peer = std::thread::spawn(move || {
            for reply in ["ok result\n", "okay\n", "ok"] {
                let (mut s, _) = sock.accept().unwrap();
                let mut request = [0; 7];
                s.read_exact(&mut request).unwrap();
                assert_eq!(&request, b"max 3g\n");
                s.write_all(&reply.as_bytes()[..1]).unwrap();
                s.write_all(&reply.as_bytes()[1..]).unwrap();
            }
        });
        let command = || run(&strings(&["max", "3g"]), run_dir);
        assert_eq!(command()?, 0);
        assert_eq!(command()?, 1);
        assert!(command()
            .unwrap_err()
            .to_string()
            .contains("before the result"));
        peer.join().unwrap();
        Ok(())
    }
}
