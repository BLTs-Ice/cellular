//! The service uses one connection per bounded page. Only print a
//! complete result. Never concatenate results from different scans.
use super::*;
use serde_json::Value;
fn page(run: &Path, line: &str) -> Result<Value> {
    let sock =
        UnixStream::connect(run.join("control.sock")).context("cellular service unavailable")?;
    let result = exchange(sock, line)?;
    if result.starts_with("error: ") {
        bail!("{result}")
    }
    serde_json::from_str(
        result
            .strip_prefix("ok ")
            .context("invalid contacts response")?,
    )
    .context("invalid contacts response")
}

fn read(args: &[String], run: &Path) -> Result<Value> {
    let list = match args {
        [op] if matches!(op.as_str(), "list" | "capacity" | "email-capacity") => op == "list",
        [op, s]
            if matches!(op.as_str(), "get" | "check")
                && !s.is_empty()
                && s.bytes().all(|v| v.is_ascii_digit())
                && s.len() <= 5 =>
        {
            return page(run, &format!("sim contacts {op} {s}\n"))
        }
        _ => bail!("usage: cellular sim contacts capacity|email-capacity|list|get SLOT|check SLOT"),
    };
    let mut line = format!("sim contacts {}\n", args[0]);
    let mut seen = 0;
    let mut total = None;
    let mut contacts = Vec::new();
    loop {
        let mut v = page(run, &line)?;
        let n = v["total"].as_u64().context("missing SIM quota")?;
        if n == 0 && total.is_none() && args[0] == "email-capacity" {
            ensure!(
                v["scanned"] == 0 && v["used"] == 0 && v["free"] == 0 && v.get("next").is_none(),
                "invalid email quota"
            );
            return Ok(v);
        }
        ensure!(
            (1..=16 * 254).contains(&n) && *total.get_or_insert(n) == n,
            "SIM capacity changed"
        );
        let done = v["scanned"].as_u64().context("missing SIM progress")?;
        ensure!(
            done > seen && done <= n && done - seen <= 16,
            "invalid SIM progress"
        );
        if list {
            let mut rows = v["contacts"]
                .as_array_mut()
                .context("missing SIM contacts")?
                .drain(..);
            for item in &mut rows {
                let slot = item["slot"].as_u64().context("missing contact slot")?;
                ensure!(slot > seen && slot <= done, "invalid contact slot");
                seen = slot;
                contacts.push(item)
            }
        }
        seen = done;
        if seen == n {
            let used = v["used"].as_u64().context("missing used count")?;
            ensure!(
                v.get("next").is_none() && used <= n && v["free"] == n - used,
                "invalid SIM quota"
            );
            if list {
                ensure!(contacts.len() as u64 == used, "missing contacts");
                v["contacts"] = Value::Array(contacts);
            }
            return Ok(v);
        }
        let token = v["next"].as_str().context("incomplete contacts response")?;
        ensure!(
            token.len() == 32 && token.bytes().all(|c| c.is_ascii_hexdigit()),
            "invalid page"
        );
        line = format!("sim contacts next {token}\n");
    }
}
// A terminal user must confirm the slot. An integrating application must
// select --stdin explicitly and send a single bounded, newline-framed edit.
fn input(reader: &mut impl BufRead, prompt: &str, tty: bool) -> Result<zeroize::Zeroizing<String>> {
    if tty {
        eprint!("{prompt}");
        std::io::stderr().flush()?;
    }
    let mut line = zeroize::Zeroizing::new(String::with_capacity(770));
    reader
        .take(770)
        .read_line(&mut line)
        .context("could not read contact")?;
    ensure!(
        line.pop() == Some('\n') && !line.chars().any(char::is_control) && line.len() <= 768,
        "invalid or cancelled entry"
    );
    Ok(line)
}

fn compose(
    op: &str,
    slot: usize,
    token: &str,
    reader: &mut impl BufRead,
    tty: bool,
) -> Result<zeroize::Zeroizing<String>> {
    ensure!(
        token.len() == 32 && token.bytes().all(|c| c.is_ascii_hexdigit()),
        "invalid change token"
    );
    let mut line = zeroize::Zeroizing::new(String::with_capacity(6300));
    line.push_str(&format!("sim contacts {op} {slot} {token}"));
    for (title, include) in [
        ("Current name: ", op != "write"),
        ("Current number: ", op != "write"),
        ("Current email: ", op == "remove-with-email"),
        ("New name: ", matches!(op, "write" | "replace")),
        ("New number: ", matches!(op, "write" | "replace")),
    ] {
        if include {
            let value = input(reader, title, tty)?;
            line.push(' ');
            if value.is_empty() {
                line.push('-')
            } else {
                line.push_str(&zeroize::Zeroizing::new(hex::encode(value.as_bytes())));
            }
        }
    }
    if tty {
        let expected = format!("{} {slot}", op.to_ascii_uppercase());
        let answer = input(
            reader,
            &format!("Type {expected} to confirm this SIM change: "),
            true,
        )?;
        ensure!(answer.as_str() == expected, "cancelled before writing")
    } else {
        ensure!(
            reader.fill_buf()?.is_empty(),
            "unexpected input, no change sent"
        );
    }
    line.push('\n');
    Ok(line)
}
fn edit(args: &[String], run: &Path) -> Result<Value> {
    use std::io::IsTerminal;
    let [op, s, flags @ ..] = args else {
        bail!("supply a SIM slot")
    };
    let slot = s
        .parse::<usize>()
        .ok()
        .filter(|q| *q > 0 && *q <= 16 * 254 && q.to_string() == *s)
        .context("invalid SIM slot")?;
    let tty = std::io::stdin().is_terminal();
    ensure!(
        (tty && flags.is_empty()) || (!tty && flags == ["--stdin"]),
        "use the prompt or --stdin without contact data in arguments"
    );
    let state = page(run, &format!("sim contacts {op} {slot}\n"))?;
    ensure!(state["slot"] == slot, "wrong SIM slot");
    let token = state["token"].as_str().context("missing change token")?;
    let line = compose(op, slot, token, &mut std::io::stdin().lock(), tty)?;
    let result = page(run, &line)?;
    ensure!(
        result["verified"] == true
            && result["slot"] == slot
            && result["empty"] == matches!(op.as_str(), "remove" | "remove-with-email")
            && (op != "remove-with-email" || result["email_removed"] == true),
        "write unconfirmed, inspect the slot before retrying"
    );
    Ok(result)
}
pub(super) fn run(args: &[String], run: &Path) -> Result<u8> {
    let result = match args.first().map(String::as_str) {
        Some("write" | "replace" | "remove" | "remove-with-email") => edit(args, run)?,
        _ => read(args, run)?,
    };
    writeln!(std::io::stdout().lock(), "ok {result}")?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::net::UnixListener;

    #[test]
    fn contacts_compose_is_bounded_and_preserves_case() -> Result<()> {
        let key = "a".repeat(32);
        let mut pipe = "Işık\n+12025550162\n".as_bytes();
        let msg = compose("write", 3, &key, &mut pipe, false)?;
        assert_eq!(
            *msg,
            format!(
                "sim contacts write 3 {key} {} {}\n",
                hex::encode("Işık"),
                hex::encode("+12025550162")
            )
        );
        for data in [
            "\n123",
            "name\n",
            "X\n123\nold\n",
            "a\0b\n123\n",
            "x\r\n3\n",
        ] {
            assert!(compose("write", 1, &key, &mut data.as_bytes(), false).is_err());
        }
        let over = format!("{}\n123\n", "x".repeat(769));
        assert!(compose("write", 1, &key, &mut over.as_bytes(), false).is_err());
        assert!(compose("replace", 1, &key, &mut "New\n123\n".as_bytes(), false).is_err());
        assert!(compose(
            "remove",
            1,
            &key,
            &mut "x\n123\nNew\n234\n".as_bytes(),
            false
        )
        .is_err());
        assert!(compose(
            "remove",
            1,
            &key,
            &mut "x\n123\nREMOVE 2\n".as_bytes(),
            true
        )
        .is_err());
        assert!(compose(
            "remove",
            1,
            &key,
            &mut "x\n123\nREMOVE 1\n".as_bytes(),
            true
        )
        .is_ok());
        assert!(encode(&["sIM contacts write 3 token name number".into()]).is_err());
        Ok(())
    }

    #[test]
    fn contacts_linked_removal_requires_exactly_three_fields() -> Result<()> {
        let key = "a".repeat(32);
        for data in ["Name\n123\n", "Name\n123\na@example.test\nother\n"] {
            assert!(compose("remove-with-email", 2, &key, &mut data.as_bytes(), false).is_err());
        }
        let msg = compose(
            "remove-with-email",
            2,
            &key,
            &mut "Yild\n123\nz@example.test\n".as_bytes(),
            false,
        )?;
        assert_eq!(
            *msg,
            format!(
                "sim contacts remove-with-email 2 {key} {} {} {}\n",
                hex::encode("Yild"),
                hex::encode("123"),
                hex::encode("z@example.test")
            )
        );
        Ok(())
    }
    fn paged(last: Value) -> Result<Value> {
        let tmp = tempfile::tempdir()?;
        let socket = UnixListener::bind(tmp.path().join("control.sock"))?;
        let t = std::thread::spawn(move || -> Result<()> {
            let key = "b".repeat(32);
            for (cmd, r) in [
                (
                    "sim contacts list\n".to_owned(),
                    json!({"total":17,"scanned":16,"next":key,"contacts":[{"slot":1,"name":"A"}]}),
                ),
                (format!("sim contacts next {key}\n"), last),
            ] {
                let (mut s, _) = socket.accept()?;
                let mut got = String::new();
                BufReader::new(&s).read_line(&mut got)?;
                assert_eq!(got, cmd);
                writeln!(s, "ok {r}")?;
            }
            Ok(())
        });
        let out = read(&["list".into()], tmp.path());
        t.join().unwrap()?;
        out
    }
    #[test]
    fn contacts_accept_only_complete_ordered_pages() -> Result<()> {
        let last =
            json!({"total":17,"scanned":17,"contacts":[{"slot":17,"name":"B"}],"used":2,"free":15});
        let ok = paged(last.clone())?;
        assert_eq!(
            ok["contacts"],
            json!([{"slot":1,"name":"A"},{"slot":17,"name":"B"}])
        );
        for (key, bad) in [
            ("contacts", json!([{"slot":1}])),
            ("scanned", json!(16)),
            ("total", json!(18)),
            ("free", json!(13)),
            ("next", json!("more")),
            ("contacts", json!([])),
        ] {
            let mut body = last.clone();
            body[key] = bad;
            assert!(paged(body).is_err());
        }
        Ok(())
    }
}
