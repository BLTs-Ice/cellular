//! What an app gets to see. It needs the socket and nothing else.
use super::{modem::*, *};

fn json_line(client: &mut BufReader<UnixStream>) -> Result<Value> {
    event(client)
}
/// The event with this name, past any others.
fn next(client: &mut BufReader<UnixStream>, name: &str) -> Result<Value> {
    loop {
        let v = event(client)?;
        if v["event"] == name {
            return Ok(v);
        }
    }
}
fn listen_to_all(s: &mut Service) -> Result<BufReader<UnixStream>> {
    let (a, mut b) = UnixStream::pair()?;
    b.set_read_timeout(Some(Duration::from_secs(1)))?;
    b.write_all(b"events all\n")?;
    s.handle(a)?;
    let mut reader = BufReader::new(b);
    let mut answer = String::new();
    reader.read_line(&mut answer)?;
    assert_eq!(answer, "ok\n");
    Ok(reader)
}
fn as_json(s: &mut Service, line: &str) -> Result<Value> {
    Ok(serde_json::from_str(&request(s, line.as_bytes())?)?)
}
/// The network delivers a message.
fn deliver(rig: &mut Rig, text: &str) -> Result<String> {
    let mut client = subscribe(&mut rig.s)?;
    // Sender +15550100000, an arbitrary time, the default alphabet.
    let mut pdu = vec![0x04, 11, 0x91, 0x51, 0x55, 0x10, 0x00, 0x00, 0xf0, 0, 0];
    pdu.extend([0x62, 0x21, 0x32, 0x21, 0, 0, 0]);
    let septets: Vec<u8> = text.bytes().collect();
    pdu.push(septets.len() as u8);
    let mut bits = 0u32;
    let mut held = 0;
    for c in septets {
        bits |= u32::from(c) << held;
        held += 7;
        if held >= 8 {
            pdu.push(bits as u8);
            bits >>= 8;
            held -= 8;
        }
    }
    if held > 0 {
        pdu.push(bits as u8);
    }
    let mut data = vec![0, 0, 0, 0, pdu.len() as u8 + 1, 0];
    data.extend(pdu);
    rig.modem.tell(
        (4, 769),
        vec![int(1, 0), field(2, [7]), field(5, data), field(8, [0; 4])],
    )?;
    rig.run(0.5)?;
    let v = next(&mut client, "sms")?;
    Ok(v["record"].as_str().context("record")?.to_owned())
}

#[test]
fn an_app_learns_everything_from_one_stream() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    let record = deliver(&mut rig, "hello")?;
    rig.modem.ring(3)?;
    rig.until(2., |s| s.state["call"] == "incoming")?;
    let mut app = listen_to_all(&mut rig.s)?;
    // First what there is, up to a marker.
    let v = json_line(&mut app)?;
    assert_eq!(v["event"], "status");
    assert_eq!(v["status"]["registered"], true);
    let v = json_line(&mut app)?;
    assert_eq!(
        (&v["event"], &v["kind"]),
        (&json!("sim"), &json!("snapshot"))
    );
    assert_eq!(v["state"], "ready");
    let v = json_line(&mut app)?;
    assert_eq!(
        (&v["event"], &v["state"]),
        (&json!("call"), &json!("incoming"))
    );
    assert_eq!(v["number"], "+15550100000");
    assert_eq!(json_line(&mut app)?, json!({"event":"sms","record":record}));
    assert_eq!(json_line(&mut app)?, json!({"event":"ready"}));
    // Then every change.
    assert_eq!(request(&mut rig.s, b"answer\n")?, "ok call=3\n");
    rig.until(2., |s| s.state["call"] == "active")?;
    rig.run(0.2)?;
    assert_eq!(next(&mut app, "call")?["state"], "active");
    while next(&mut app, "status")?["status"]["call"] != "active" {}
    let second = deliver(&mut rig, "again")?;
    assert_eq!(next(&mut app, "sms")?["record"], second);
    // Nothing is told twice.
    rig.run(1.)?;
    let mut last = Value::Null;
    app.get_mut()
        .set_read_timeout(Some(Duration::from_millis(100)))?;
    while let Ok(v) = event(&mut app) {
        assert_ne!(v, last);
        last = v;
    }
    Ok(())
}

#[test]
fn the_older_streams_stay_as_they_were() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    let mut calls = subscribe(&mut rig.s)?;
    let mut all = listen_to_all(&mut rig.s)?;
    rig.modem.ring(3)?;
    rig.until(2., |s| s.state["call"] == "incoming")?;
    rig.run(0.2)?;
    while next(&mut all, "status")?["status"]["call"] != "incoming" {}
    assert_eq!(json_line(&mut calls)?["event"], "call");
    calls
        .get_mut()
        .set_read_timeout(Some(Duration::from_millis(100)))?;
    assert!(json_line(&mut calls).is_err());
    Ok(())
}

#[test]
fn messages_can_be_read_without_access_to_the_files() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    assert_eq!(request(&mut rig.s, b"sms-list\n")?, "ok []\n");
    let first = deliver(&mut rig, "hello")?;
    let second = deliver(&mut rig, "again")?;
    let list = request(&mut rig.s, b"sms-list\n")?;
    assert_eq!(list, format!("ok {}\n", json!([first, second])));
    let reply = request(&mut rig.s, format!("sms-read {second}\n").as_bytes())?;
    let v: Value = serde_json::from_str(reply.strip_prefix("ok ").context("ok")?)?;
    assert_eq!(v["sms"]["text"], "again");
    assert_eq!(v["sms"]["sender"], "+15550100000");
    let reply = request(&mut rig.s, format!("sms-ack {first}\n").as_bytes())?;
    assert_eq!(reply, format!("ok {first}\n"));
    let list = request(&mut rig.s, b"sms-list\n")?;
    assert_eq!(list, format!("ok {}\n", json!([second])));
    for name in [first.as_str(), "../settings.json", "7", ".json"] {
        let reply = request(&mut rig.s, format!("sms-read {name}\n").as_bytes())?;
        assert_eq!(reply, "error: Not a message record name\n", "{name}");
    }
    Ok(())
}

#[test]
fn replies_can_be_json() -> Result<()> {
    let mut rig = Rig::new()?;
    rig.attached()?;
    assert_eq!(
        as_json(&mut rig.s, "json calls\n")?,
        json!({"ok":true,"result":[]})
    );
    let v = as_json(&mut rig.s, "json answer\n")?;
    assert_eq!(v["ok"], false);
    assert_eq!(v["code"], "no_call");
    assert_eq!(v["args"], json!([]));
    assert_eq!(v["message"], "There is no call to answer or end");
    assert_eq!(
        as_json(&mut rig.s, "json dial +15550100000\n")?,
        json!({"ok":true,"result":{"call":1}})
    );
    let v = as_json(&mut rig.s, "json status\n")?;
    assert_eq!(v["result"]["registered"], true);
    assert_eq!(request(&mut rig.s, b"status\n")?, "ok\n");
    assert_eq!(as_json(&mut rig.s, "json hang-up\n")?["code"], "no_call");
    assert_eq!(
        as_json(&mut rig.s, "JSON nonsense\n")?["code"],
        "unknown_command"
    );
    let line = format!("json sms-send +15550100000 {}\n", STANDARD.encode("Hi"));
    let sent = rig.client(0., line.as_bytes());
    rig.until(10., |_| sent.is_finished())?;
    let v: Value = serde_json::from_str(&sent.join().unwrap().0)?;
    assert_eq!(v, json!({"ok":true,"result":{"reference":[1]}}));
    assert_eq!(
        as_json(&mut rig.s, "json sim\n")?["result"]["operator"],
        "001-07"
    );
    Ok(())
}
