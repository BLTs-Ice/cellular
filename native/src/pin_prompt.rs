//! Keep PINs out of process arguments, environment variables, history and
//! response text. Obtain a short-lived, single-use challenge before asking.
use super::*;
use cellular::pin::Operation;
use std::{
    fs::File,
    io::{self, IsTerminal},
    os::fd::{AsFd, AsRawFd, RawFd},
};
use zeroize::{Zeroize, Zeroizing};

#[cfg(test)]
mod tests;

struct Hidden {
    fd: RawFd,
    original: libc::termios,
}
impl Hidden {
    fn start(file: &File) -> Result<Self> {
        let fd = file.as_raw_fd();
        let mut original = std::mem::MaybeUninit::uninit();
        // SAFETY: fd is an open terminal and tcgetattr writes the full struct.
        let original = unsafe {
            ensure!(
                libc::tcgetattr(fd, original.as_mut_ptr()) == 0,
                "no terminal"
            );
            original.assume_init()
        };
        let mut mode = original;
        // Handle cancellation and backspace ourselves, without echo or
        // allowing Ctrl-C to terminate the process before restoring the tty.
        mode.c_lflag &= !(libc::ECHO | libc::ECHONL | libc::ICANON | libc::ISIG | libc::IEXTEN);
        mode.c_cc[libc::VMIN] = 1;
        mode.c_cc[libc::VTIME] = 0;
        // SAFETY: the terminal and the termios value are live.
        ensure!(
            unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &mode) } == 0,
            "cannot hide input"
        );
        Ok(Self { fd, original })
    }
}
impl Drop for Hidden {
    fn drop(&mut self) {
        // SAFETY: this guard is dropped before the terminal is closed.
        unsafe {
            libc::tcsetattr(self.fd, libc::TCSAFLUSH, &self.original);
        }
    }
}

fn digits(reader: &mut impl Read, tty: bool) -> Result<Zeroizing<String>> {
    let mut value = Zeroizing::new(String::with_capacity(8));
    let mut byte = Zeroizing::new([0; 1]);
    loop {
        reader
            .read_exact(&mut *byte)
            .context("SIM input cancelled")?;
        match byte[0] {
            b'\n' => return Ok(value),
            b'0'..=b'9' if value.len() < 8 => value.push(byte[0] as char),
            8 | 127 if tty => {
                value.pop();
            }
            _ => bail!("invalid or cancelled SIM input"),
        }
    }
}

fn line(
    op: Operation,
    verb: &str,
    token: &str,
    reader: &mut impl Read,
    tty: bool,
) -> Result<Zeroizing<String>> {
    let mut codes = Vec::new();
    let first = match op {
        Operation::Unblock => "PUK1 from your operator",
        Operation::Enable => "Current PIN1 to enable SIM PIN protection",
        Operation::Disable => "Current PIN1 to disable SIM PIN protection",
        _ => "Current SIM PIN1",
    };
    for prompt in [first, "New SIM PIN1", "Repeat new SIM PIN1"]
        .iter()
        .take(if op.new_pin() { 3 } else { 1 })
    {
        if tty {
            eprint!("{prompt}: ");
        }
        let code = digits(reader, tty);
        if tty {
            eprintln!();
        }
        codes.push(code?);
    }
    if !tty {
        // A pipe must contain exactly one request and then EOF.
        let mut extra = Zeroizing::new([0]);
        ensure!(reader.read(&mut *extra)? == 0, "extra SIM input");
    }
    let refs: Vec<_> = codes.iter().map(|v| v.as_str()).collect();
    ensure!(
        op.valid(&refs),
        "invalid PIN or PUK, or new PINs do not match"
    );
    let mut request = Zeroizing::new(String::with_capacity(96));
    request.push_str("sim pin ");
    request.push_str(verb);
    request.push(' ');
    request.push_str(token);
    for v in refs {
        request.push(' ');
        request.push_str(v);
    }
    request.push('\n');
    Ok(request)
}

pub(super) fn run(args: &[String], root: &Path) -> Result<u8> {
    const USAGE:&str="usage: cellular sim pin status|unlock|enable|disable|change|unblock [--stdin]. Never supply digits in arguments.";
    let connect =
        || UnixStream::connect(root.join("control.sock")).context("cellular service unavailable");
    if args == ["status"] {
        let status = exchange(connect()?, "sim pin status\n")?;
        println!("{status}");
        return Ok(u8::from(!status.starts_with("ok ")));
    }
    let verb = args.first().context(USAGE)?;
    let op = Operation::parse(verb).context(USAGE)?;
    let pipe = match args {
        [_] => false,
        [_, v] if v == "--stdin" => true,
        _ => bail!(USAGE),
    };
    let mut input = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    ensure!(
        input.is_terminal() != pipe,
        "use a terminal or an explicit private --stdin pipe"
    );
    // SAFETY: only this short-lived process is made non-dumpable.
    ensure!(
        unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } == 0,
        "cannot protect SIM input"
    );
    let answer = exchange(connect()?, &format!("sim pin {verb}\n"))?;
    let Some(msg) = answer.strip_prefix("ok ") else {
        eprintln!("{answer}");
        return Ok(1);
    };
    let v: serde_json::Value = serde_json::from_str(msg).context("invalid SIM prompt")?;
    let token = v["token"]
        .as_str()
        .filter(|t| t.len() == 32 && t.bytes().all(|b| b.is_ascii_hexdigit()))
        .context("invalid SIM prompt")?;
    let left = v["attempts"]
        .as_u64()
        .filter(|n| (1..=10).contains(n))
        .context("unknown attempt count")?;
    let hidden = if pipe {
        None
    } else {
        let guard = Hidden::start(&input)?;
        eprintln!("Attempts remaining: {left}. Do not guess. Ctrl-C cancels.");
        Some(guard)
    };
    let mut request = line(op, verb, token, &mut input, !pipe)?;
    drop(hidden);
    let answer = exchange(connect()?, &request)
        .context("result unconfirmed, check cellular sim pin status before further action")?;
    request.zeroize();
    if !pipe {
        if let Some(msg) = answer.strip_prefix("ok ") {
            let summary = serde_json::from_str::<serde_json::Value>(msg)
                .context("check cellular sim pin status before further action")?;
            if summary["accepted"] == true && summary["pending"] == true {
                eprintln!("SIM request accepted. Waiting for the card to update. Do not re-enter the code.");
                eprintln!("Check cellular sim pin status or follow cellular sim events.");
                return Ok(0);
            }
        }
    }
    println!("{answer}");
    Ok(u8::from(!answer.starts_with("ok ")))
}
