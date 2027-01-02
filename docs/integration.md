# Integrating the Intel modem provider

## Image layout

Build and stage the provider as described in the [README](../README.md).
Install the staged files through the distribution's package manager. Preserve
the directory layout and ownership. The runtime checks the contents of
`/usr/lib/cellular` against its SHA-256 manifest. Package those files as
root-owned and read-only to other users. Finish stripping and other processing
before calculating the manifest, or disable post-processing for this package.

The target needs IOSM with the XMM7480 ROM port, WWAN links, a matching
device tree, iproute2, kmod, systemd, NetworkManager, mobile-broadband-provider-info, curl and the
runtime libraries from the build. IMS also needs XFRM, ESP for IPv4 and IPv6,
the XFRM statistics interface and a supported audio path. The programs that
carry the sound of calls expect the `tablet` session at UID 1000 with D-Bus and
PulseAudio-compatible sockets. They serve circuit-switched calls, too. Install
[Phone](https://github.com/BLTs-Ice/phone) with its user agent for a dialer. If
its older PCM helper is running, the provider leaves the audio to that helper.

Install `cellular-intel` for the Intel XMM7480. It provides one client,
`/usr/bin/cellular`, and the disabled system unit
[`cellular.service`](../packaging/cellular.service). The unit requires an
explicit `/etc/cellular/enabled` marker, the device's activation ticket and a
signed modem boot ticket. The service ends at once, without an error, if the
phone has no [device profile](#adding-another-board) or its modem is not in
the place that the profile gives. The staging tool does not create the marker
or provision the modem.
[Local device inputs](#local-device-inputs) tells where they come from.

## Moving from a pre-release installation

If you tested `cellular-xmm7480`, finish any active call and stop and
disable `d211-cellular.service` before replacing the old package. Back up
`/var/lib/d211-cellular` on the same device. Restore its contents under
`/var/lib/cellular`, preserving owners and permissions. Never merge data
from different devices. The new package leaves existing state untouched.
Check the saved data and IMS preferences before enabling the new unit.

Update Phone and Mobile Data together. For a custom desktop profile, use
`/usr/bin/cellular` and the paths below. The package leaves `/usr/local`
to the administrator. Runtime files under `/run/cellular` survive a
service restart, so that it can resume the modem's data session, but not a reboot.

## Local device inputs

At a cold boot the service starts the modem, whatever is chosen for mobile
data. Calls and messages depend on it. Enabling the unit is therefore the
decision that makes the SIM available to the carrier. Mobile data stays off
until it was turned on, which can incur carrier charges. The modem takes
most of a minute to start. A running service alone does not guarantee
network registration, calls or SMS.

The modem needs files that Apple made for one phone. Use only authorized
inputs from that specific phone. Never commit or distribute them. The
service does not issue tickets, retrieve activation material or write the
modem's flash. Only an explicit user request can submit a SIM PIN or PUK.

### Modem files

An Orchard installation copies them from the phone's iOS partition to
`/usr/lib/firmware/apple/ice17`, where only root can read them. Apple's
public settings for the board's modem go to
`/usr/lib/firmware/apple/ice17-default`. Install the system again if it was
installed before Orchard did this, or provision the files by hand.

Files provisioned by hand go before the installed ones. Under
`/var/lib/cellular/` the service expects the following.

| Path | Purpose |
| --- | --- |
| `firmware/bbcl` and `firmware/bbpc` | Original sealed factory envelopes |
| `firmware/ios/` | Signed modem ticket, images, provisioning and configuration files. The [device profile](#adding-another-board) lists them |
| `firmware/ios/mrc.dat` | Result of the memory training under iOS, for a modem with the boot method `devlink`. Without it the modem trains from the start |
| `memory-training.dat` | Written by the service if the modem sends a new result. It goes before `mrc.dat`, which stays as it is |
| `default-bundle/` | If available, board-specific signed PRI and global settings with their corresponding property lists |

Keep firmware directories private to root (0700) and private files at 0600.
The modem verifies its firmware. A boot failure is a reason to check the
board, kernel and local provisioning. Do not substitute another device's
files. Use a separate recovery path until the full service has been tested.

### Activation ticket

iOS keeps the ticket on its encrypted data volume. No installer can read it,
so copy it once from iOS running on the same phone.

1. Start iOS and get root access to it over USB. [Resize APFS](https://github.com/OrchardLinux/resize-apfs)
   can do that for developers. Install its app with
   `./resize-apfs boot --dopamine --ssh`, then open it on the phone.
2. On the computer, copy the preferences that hold the ticket. `iproxy` is
   part of libusbmuxd.

   ```sh
   umask 077
   iproxy 2222 22 &
   ssh -p 2222 root@localhost \
     cat /var/wireless/Library/Preferences/com.apple.commcenter.device_specific_nobackup.plist \
     > commcenter.plist
   kill %1
   ```

3. Start Linux, copy the file to the phone and store its ticket. The file
   holds more private data, so delete it from the phone and the computer.

   ```sh
   sudo cellular provision commcenter.plist
   rm commcenter.plist
   ```

4. Turn the service on. This makes the SIM available to the carrier.

   ```sh
   sudo install -D -m 644 /dev/null /etc/cellular/enabled
   sudo systemctl enable --now cellular
   ```

## Writing a phone app

The service needs no app. It starts the modem, keeps mobile data, VoLTE and
Wi-Fi Calling connected, carries the sound of calls, wakes the phone and keeps
it awake during a call, and stores received messages. An app adds what a
person needs on top of that: it rings, shows the caller, answers, keeps a
history and tells what is wrong. This section is the whole contract.
[Phone's modem guide](https://github.com/BLTs-Ice/phone/blob/main/docs/modems.md)
describes the part of it that Phone uses.

### Connecting

Connect to the Unix stream socket `/run/cellular/control.sock`. Root and
members of the primary group of the account `tablet` may do so. The app runs
as an ordinary user and needs no other privilege. The sound of a call always
goes to the session of `tablet`, which must have UID 1000.

- One connection carries one request: a line of UTF-8 text that ends with LF,
  at most 65536 bytes long. Send it within two seconds.
- The answer is one line: `ok`, `ok RESULT` or `error: TEXT`. The text is
  English and meant for people.
- Put the word `json` in front of a request to get the answer as a JSON
  object: `{"ok":true,"result":...}` or
  `{"ok":false,"code":"no_call","args":[],"message":"There is no call to answer or end"}`.
  Decide and translate by `code`. The [catalogue](../native/messages.json)
  lists every code as `error.CODE` with its placeholders `%1`, `%2`, which
  stand for `args`. The code `unexpected` has a text only. A line that is no
  valid request at all is always answered in plain text.
- Most answers take a fraction of a second. Changing the network type can take
  more than half a minute, and each part of a message up to one minute. The
  command line client gives up after 430 seconds.
- If the connection closes without an answer, the outcome is unknown. Never
  repeat `dial` or `sms-send` by yourself then.

The commands below work in the same way as `cellular COMMAND` in a shell.
There, `cellular --json COMMAND` prints the JSON form, and the exit status is
zero on success. `cellular sms-send NUMBER TEXT` takes the plain text.

| Request | Effect and result |
| --- | --- |
| `dial NUMBER` | Call. Returns `call=ID`, as JSON `{"call":ID}` |
| `answer [ID]` | Answer the call that rings |
| `hang-up [ID]` | End or decline a call. Without an ID, the most urgent one: ringing before connected |
| `dtmf DIGITS` | Send 1 to 32 tones into the connected call: `0-9`, `*`, `#`, `A-D` |
| `calls` | The current calls as a JSON list |
| `sms-send NUMBER BASE64` | Send a text, encoded as Base64 of its UTF-8 form. The answer comes when the network has taken every part: `reference=1,2`, as JSON `{"reference":[1,2]}` |
| `sms-list` | The names of the stored messages, oldest first |
| `sms-read RECORD` | One stored message, see [below](#messages) |
| `sms-ack RECORD` | Delete it |
| `events all` | Subscribe, see [below](#events) |
| `status` | As text only `ok`. As JSON the whole [status](#status) |
| `data on`, `data off` | Mobile data. `ok` means that the wish is saved. The connection may still be on its way, and the service keeps trying |
| `max 2g`, `max 3g`, `max 4g` | The fastest network type to use |
| `ims volte on`, `ims wifi on`, or `off` | Calls over LTE and over Wi-Fi |
| `modem restart` | See [below](#when-the-modem-stops-answering) |

The commands for the [SIM PIN](#sim-pin-and-tray-events) and the
[SIM phonebook](#sim-phonebook) have sections of their own.

### Events

Send `events all` and keep the connection open. After the `ok` line come JSON
objects, one per line: first everything there is, up to a line that says
`ready`, and then each change as it happens. No polling is needed.

```text
{"event":"status","status":{"modem_state":"ready","registered":true,"bars":3,...}}
{"event":"sim","kind":"snapshot","state":"ready","enabled":false}
{"event":"call","id":3,"direction":"incoming","state":"incoming","number":"+12025550100","cause":null}
{"event":"sms","record":"1735689600000000000.json"}
{"event":"ready"}
{"event":"call","id":3,"direction":"incoming","state":"active","number":"+12025550100","cause":null}
{"event":"status","status":{"call":"active","call_id":3,...}}
```

- Do not send anything else on this connection, and do not close your side of
  it for writing. Either one ends the subscription.
- Read all the time. The service never waits for a client. It drops one whose
  buffer is full.
- Ignore events, fields and values that you do not know. More may follow.
- When the connection ends, connect again after a second or two. The lines up
  to `ready` are the truth then: a call that is not among them is over.

There are two older forms. `events` sends the calls there are, and after that
events of the kinds `call`, `sms` and `sim`. `sim events` sends only those
about the SIM. An app that needs no signal strength can use `events` to be
woken less often. In a shell, `cellular events` prints `events all`.

### Calls

| `state` | Meaning |
| --- | --- |
| `incoming` | It rings. Play a tone, light the screen and offer to answer |
| `connecting` | It was answered and is not connected yet |
| `dialing`, `alerting` | Outgoing: on its way, and ringing at the other end |
| `active` | Connected. The service carries the sound |
| `held` | On hold at the network's side |
| `ending` | It is about to end |
| `ended` | Over. This is the last event about this call, and the ID may be used again |

`number` is empty if the caller withholds it. `cause` is the number that the
modem gives for the end of a call, or null. `bearer` appears only with calls
over IMS and is `volte` or `wificalling`. It can change during a call. The
objects in the answer to `calls` also have `since`, the time at which the call
began, in seconds since 1970.

- The service opens the microphone and the speaker by itself when a call is
  connected. Volume, mute and the choice of the speaker are those of the sound
  server (PipeWire or PulseAudio).
- It also lets the caller hear that it rings at the other end, so an app plays
  nothing for `alerting`. Over 4G and Wi-Fi some networks play a ringing tone or
  an announcement of their own. The service opens the sound for that, but keeps
  the microphone silent until the answer. If the network plays nothing, and in
  every call over 2G and 3G, the service plays a ringing tone.
- If the sound server restarts during a call, the service opens both again. A
  call whose sound cannot be opened goes on without it.
- The service blocks suspend from the first sign of a call until it is over.
  It does not light the screen. On Omarchy A, `omarchy-powerctl wake` does,
  and the phone stays awake for ten seconds after an event has woken it.
- If nobody is connected to the service, nothing rings, and there is no list
  of missed calls. Keep the app's listener running in the background.
- If the service crashes, the modem goes on with its own calls. The next
  instance starts within a second or so and reports them again. A call over
  IMS ends. A regular stop or restart of the service ends every connected
  call.
- A second call can ring during the first one. `hang-up` declines it, and the
  first one goes on. No command holds, swaps or joins calls.

**Emergency calls are not supported.** `dial` refuses the usual emergency
numbers with the code `emergency_unsupported`. Tell the user to take another
phone.

### Messages

Every received message, or part of a long one, is a record until an app
acknowledges it. The records survive a restart of the phone. The event names
the record, and `sms-read` returns it.

```json
{"kind":"sms","time":1735689600.5,"sms":{"sender":"+12025550100","text":"Hello","time":"2025-01-01T00:00:00+00:00","alphabet":"gsm7","part":null},"fields":{}}
```

- `sms.time` is the time stamp of the network, `time` the phone's own clock.
- `part` is null, or for a long message `[REFERENCE, COUNT, INDEX]`, with the
  index beginning at 1. Join the parts of one sender and reference. They can
  come in any order.
- An `alphabet` of `8bit` means that `text` holds bytes in hexadecimal, for
  example of a notification about a picture message.
- A delivery report has `report` in place of `sms`. A record with neither
  could not be decoded. `fields` keeps what the modem delivered.
- Save the message first, then send `sms-ack`. After a crash in between, the
  same record comes again. Its name is unique.
- Only one program may acknowledge. Others can read along.

The files are in `/var/lib/cellular/incoming-sms`, readable for the same group
as the socket. Messages use the mobile network. Wi-Fi Calling does not carry
them.

### Status

The file `/run/cellular/status.json` has the same content as the `status`
events. Everybody can read it, so there is no number and no name in it. It is
replaced as a whole on each change, and it is missing while the service does
not run.

| Field | Meaning |
| --- | --- |
| `modem_state` | See [the table below](#when-the-modem-stops-answering). `modem` is true while the port is in use |
| `sim_lock` | `ready`, `pin`, `puk`, `blocked`, `absent`, `initializing`, `other` or `unknown` |
| `registered` | Connected to a mobile network. Calls and messages work |
| `rat` | The current network: `2G`, `3G`, `4G` or empty |
| `signal`, `bars` | Signal strength in percent, and as 0 to 4 bars |
| `data_wanted`, `data` | Mobile data is turned on, and it is connected |
| `reachable` | The last test of the connection: true, false or null for not tested. On 2G a call takes the place of mobile data. `data` stays true then, and this is null until shortly after the call |
| `max`, `max_active` | The network type chosen, and the one that the modem uses |
| `ims` | Registered for calls over `volte` or `wificalling`, or empty |
| `ims_volte`, `ims_wifi` | What the user has chosen |
| `ims_blocked` | The network refused these. The service asks again after six hours, or when the choice is turned off and on |
| `call`, `call_id` | State and ID of the most urgent call, or `idle` and null |
| `busy` | What the service is doing right now, as a text. `busy_code` and `busy_arg` belong to it |
| `error`, `radio_error` | What went wrong last, in general and with the network type, with `_code` and `_arg` in the same way. Empty when it is solved |
| `capabilities` | What this phone can do. Hide the rest |

When `capabilities.national_dialing` is true, pass the user's digits to
`dial` with the original national or international prefix. The service
chooses the dialling plan and call path. This flag is independent of current
IMS registration. It does not expose the subscriber's phone number or region.

`cellular sim` prints the network code and, if the card has it, the name of
the operator as `operator` and `spn`.

### What is missing

Besides emergency calls, there are no commands for holding and joining calls,
service codes that expect an answer (USSD), picture messages (MMS), a flight
mode and the name of the network in use. VoLTE needs mobile data turned on.

## ModemManager

The modem answers neither AT nor MBIM, so ModemManager cannot drive it. The
optional `cellular-mbim.service` gives it a stand-in: `cellular-mbim` creates
an MBIM port through the kernel's `wwan_userport` driver
(`CONFIG_WWAN_USERPORT`) and answers it from the service's state. ModemManager, NetworkManager and desktop panels then see
the SIM, registration and signal, and can turn mobile data on and off.

    systemctl enable --now cellular-mbim ModemManager

The udev rule `78-cellular.rules` keeps ModemManager off the modem's own
ports. The operator is the SIM's home network, named from
`serviceproviders.xml`. A network scan lists only the network in use, since
the service cannot scan. The stand-in does not report the IMEI, IMSI or ICCID,
carries no SMS, and uses the service's APN rather than ModemManager's.

## SIM PIN and tray events

The interactive owner supports the following PIN1 operations on an Intel
modem. Keep the same card inserted throughout a prompt. Check the
[validation record](validation.md#sim-pin1) before testing on a real SIM.

| Command | Required state | Input in prompt order |
| --- | --- | --- |
| `cellular sim pin status` | Service attached | None |
| `cellular sim pin unlock` | `pin` | Current PIN1 |
| `cellular sim pin enable` | `ready`, protection disabled | Current PIN1 |
| `cellular sim pin change` | `ready`, protection enabled | Current PIN1, new PIN1, repeat new PIN1 |
| `cellular sim pin disable` | `ready`, protection enabled | Current PIN1 |
| `cellular sim pin unblock` | `puk`, PIN attempts exhausted | Operator-issued PUK1, new PIN1, repeat new PIN1 |

Unlock applies to the current session. Enable and disable change whether
the card requires PIN1 after a restart or reinsertion. The stored PIN
stays the same. Change and unblock write a new PIN to the SIM. The provider
accepts four to eight ASCII digits for PIN1 and exactly eight for PUK1.
It preserves leading zeros. PIN2, PUK2 and network locks are outside this
interface. Never guess a PIN or PUK. A wrong entry can consume an attempt.
Contact the operator if a code is unknown or the card reports `blocked`.

The client hides terminal input. A trusted application may use `--stdin`
with a dedicated pipe, one line per prompt and EOF after the last newline.
Do not pass credentials in arguments, environment variables, logs or files.
The client uses two connections to the local control socket. A request
`sim pin ACTION` checks state and returns a single-use token valid for
120 seconds. The second sends the action, token and input fields. The
service rechecks the card, counters and activity before a single submission.
A detected card event cancels an outstanding prompt. No request is replayed.
Check status after any timeout. An accepted request can precede registration.
An `accepted: true` result with `pending: true` means the modem accepted the
request before the expected card state was observed. Wait for a state
event or read status again. Never resubmit the credentials automatically.
Existing data and IMS preferences still apply after unlock.

The `sim pin status` command returns `ok` followed by JSON with `state`, `enabled`,
`pin_attempts` and `puk_attempts`. A null field means unknown. The shared
snapshot only adds `sim_lock` and `sim_pin_enabled` plus the `sim_pin`
capability. States are `unknown`, `absent`, `initializing`, `pin`, `puk`,
`blocked`, `other` and `ready`. Follow `cellular sim events` to get one
initial snapshot followed by newline-delimited events until disconnect.
This uses a dedicated `sim events` subscription that excludes calls,
messages, card identifiers and attempt counters. Every event stream emits
`event=sim` and `kind=state` after a confirmed change. Hardware notices
may produce `edge-in`, `edge-out`, `debounce`, `inserted` or `removed`.
A modem status indication produces `refresh`. Read the confirmed state
before acting. Firmware can omit notices. The service also checks the SIM
at the existing registration interval of about 15 seconds. A short swap
between polls with no indication can go undetected.

## SIM phonebook

The `sim_contacts` capability indicates that the provider understands the
commands. Check `sim_lock` for `ready` and handle errors for the actual
card. All commands use the same private control socket as the rest of
`cellular`. No daemon runs on behalf of the address book. Listing or
editing a contact does not dial, send SMS or enable data. There is no
import into the desktop contacts database.

| CLI | Result or action |
| --- | --- |
| `cellular sim contacts capacity` | Count all primary slots. No names, numbers or addresses in the response. |
| `cellular sim contacts email-capacity` | Count physical email slots across the public phonebook, including occupied rows without a usable pointer. |
| `cellular sim contacts list` | Return the counts and all occupied slots, in slot order. |
| `cellular sim contacts get SLOT` | Read one slot, including its `empty` flag. |
| `cellular sim contacts check SLOT` | Read and compare the empty slot and check for links. Does not create a write token, reserve space or prove that the card will allow a write. |
| `cellular sim contacts write SLOT` | Add a name and number to an empty slot. |
| `cellular sim contacts replace SLOT` | Replace a matching primary name and number. |
| `cellular sim contacts remove SLOT` | Erase a matching primary entry. |
| `cellular sim contacts remove-with-email SLOT` | Erase a contact with one confirmed, unshared email and no other linked content. |

### Reading contacts and capacity

Success has an `ok ` prefix followed by JSON. The CLI returns a nonzero
exit status on failure. Slot numbers are one-based across the public
phonebook in reference file order. Each entry in `books` gives the first
slot, slot count and `name_bytes`. The name budget is in encoded bytes.
Characters can take different amounts of space. `max_digits` is the
primary number limit for a new entry. It excludes the optional leading
plus sign. `total`, `used` and `free` count primary slots, including
occupied but unreadable ones. Linked email addresses share a contact's
slot for the primary quota. Separate email files can have a smaller
capacity. The email quota reports only `total`, `scanned`, `used` and
`free`, all zero if the layout has no email files. In the primary
quota, `first_free` is null when full. Check it before an edit because
an empty record can retain linked data.

For a synthetic three-slot card, a completed capacity response looks like
the following.

```text
ok {"total":3,"scanned":3,"used":1,"free":2,"first_free":2,"books":[{"first":1,"count":3,"name_bytes":16}],"max_digits":20}
```

For a visible entry, `complete` describes the primary name and number.
Unsupported extended numbers return a null number and `extension=true`.
An unreadable number must never become a dial target. A hidden entry
exposes only its position and flags. Use `emails` for valid Type 1 and
Type 2 email records. `email_incomplete` warns of a malformed pointer,
backlink or address. An I/O error can abort the whole read. Never
interpret an interrupted scan as an empty phonebook.

The CLI joins pages before printing the result. A direct socket client
sends `sim contacts list`, `sim contacts capacity` or
`sim contacts email-capacity` and then
`sim contacts next TOKEN` on a new connection for each `next` value.
Each page scans up to 16 slots and yields after about 250 ms between
slots. A slow modem request can take longer. Only the last page
contains the counts. One scan is active at a time. A continuation token
expires after 30 seconds and can be used once. Discard all partial data
if the card changes, the scan is superseded or any page fails. Check
the slot again before acting on its contents.

### Editing a primary entry

Run the CLI without contact arguments. In a private terminal, enter
each field on its own line and confirm the verb and slot. Input can
be visible. A trusted UI can pass `--stdin` with a private pipe after
obtaining consent. Close the pipe immediately after the last newline.
No extra confirmation is read in pipe mode.

| Action | Fields in order |
| --- | --- |
| `write` | New name, new number |
| `replace` | Current name, current number, new name, new number |
| `remove` | Current name, current number |
| `remove-with-email` | Current name, current number, current email |

Supply the exact current fields, including case and any leading plus.
New numbers must contain 1 to 20 ASCII digits with an optional leading
plus. A name can be empty. Names must fit in the selected record using
unpacked GSM or a supported UCS-2 representation. Long or unsupported
names are rejected without truncation.

For the socket protocol, request `sim contacts VERB SLOT` first. The
reply contains the slot, name and number limits and a single-use
`token`. Submit `sim contacts VERB SLOT TOKEN FIELDS` within 120 seconds.
Encode each field separately as hexadecimal UTF-8, with a single hyphen
for an empty field. Do not put field data or tokens in process arguments,
logs, notifications, shell history or reports. The CLI handles this
protocol. The provider retains the original record's digest during the
prompt and sends no contact content in the public snapshot or events.

Only an identified USIM with a supported public phonebook can be edited.
The provider checks the card, layout, original record and linked files
again on submission. An occupied slot, hidden content, an extension or
an existing auxiliary record can prevent an edit. Adding or replacing
an email address, additional numbers or groups is unsupported. There is no
general file-access endpoint. Cards with a synchronisation identifier
require a single public record set and a matching GSM mapping. In this
case the card manages the change indication through that mapping.
The service never resets or reallocates synchronisation identifiers.

The explicit `remove-with-email` operation requires one public record
set with one email field. For an indirect reference it validates the
return link and scans the other index rows for conflicting references
before any write. It clears and verifies the email before clearing its
index pointer and finally the primary entry. The result includes
`email_removed=true` on success. These card writes are **not atomic**.
On a failed check or a lost response it stops. A partially completed
delete may leave an empty email with a stale pointer, or a primary
entry without an email. There is no automatic rollback or bulk erase.

The service issues at most one primary record update and verifies the result
through both read paths. A confirmed edit returns `slot`,
`verified=true` and the resulting `empty` state. The card can commit
an update before the response is lost. On any failure or disconnect,
read the affected slot on the same SIM and reconcile it with the
requested change. Never retry automatically.

File formats follow [TS 31.102 §4.4.2](https://www.etsi.org/deliver/etsi_ts/131100_131199/131102/17.12.00_60/ts_131102v171200p.pdf#page=132),
[TS 102 221 Annex A](https://www.etsi.org/deliver/etsi_ts/102200_102299/102221/17.01.00_60/ts_102221v170100p.pdf#page=156)
and [TS 51.011 §10.5.1](https://www.etsi.org/deliver/etsi_ts/151000_151099/151011/04.15.00_60/ts_151011v041500p.pdf#page=91).

## SIM and network selection

The signed files belong to the phone. The service obtains the home MCC and
MNC from the active SIM's IMSI and the MNC length reported by EF_AD. If the
modem does not report the IMSI, the service reads it from the card. It keeps
leading zeroes when looking up the network. A missing or invalid length
blocks new Internet and IMS sessions. The service never guesses the length
from a country, phone number or serving network. A change of subscriber
invalidates the previous APN and IMS session, even on the same network.
Data and IMS preferences are device settings. Turn them off before swapping
cards if the next subscription should stay offline.

For mobile data the service reads
`/usr/share/mobile-broadband-provider-info/apns-conf.xml` from the
[system database](https://gitlab.gnome.org/GNOME/mobile-broadband-provider-info).
It considers enabled, general-purpose data entries for the exact MCC and
MNC. It prefers `internet` only when the database lists it for that network.
Otherwise a single eligible APN is required. Without one, the log of the
service says why. The service never cycles through alternatives or supplies
database passwords. APNs requiring credentials and automatic MVNO matching are
unsupported. Plan-specific settings can differ even within a single network.

If your provider confirms a different Internet APN without credentials, use
an optional root-owned regular file `/etc/cellular/apns.json` with mode
`0600`. Each key is the exact home code printed by `cellular sim`. The
following example uses a synthetic test network.

```json
{"001-07":"data.example"}
```

The override applies to the next Internet connection. Keep credentials and
subscriber identifiers out of this file. MMS, IMS and emergency APNs cannot
be used as Internet overrides.

The service asks for IPv4 and IPv6 in one session. If the network assigns
both, only IPv4 is used, and IPv6 stays off on the cellular link. IPv6 is
set up if the network assigns nothing else. Such a session has no IPv4 of
its own: programs reach IPv4-only servers only through the DNS64 of the
network. The network may report the APN with the operator part of the home
network appended, as in `data.example.mnc007.mcc001.gprs`.

The voice service derives the standard IMS domain, EAP identity and ePDG
name from the SIM using [3GPP TS 23.003](https://www.etsi.org/deliver/etsi_ts/123000_123099/123003/18.06.00_60/ts_123003v180600p.pdf).
The APN database supplies no entitlement or operator-specific IMS settings.
For IMS registration, the provider uses the domain and identities from
the ISIM when available. Otherwise it derives them from the USIM. It does
not negotiate operator entitlement or implement a custom gateway directory.
VoLTE requires LTE registration on the home network or an equivalent
network listed by the SIM, plus an active data connection requested by
the user. Wi-Fi Calling can register without cellular coverage and still
requires a provisioned SIM and a verified gateway.

Wi-Fi Calling tries the home gateway name first. A mutual EAP-AKA gateway
that explicitly returns a four-byte zero IPv4 identity can trigger one
retry with that exact identity. A different name, a certificate error or
an authentication rejection does not trigger this retry. The service still
requires an authenticated tunnel to the selected peer.

For an IMS call, a full international number with a leading `+` and
7 to 15 digits keeps its destination. For other numbers, the service
uses the home region of the public phone number returned at IMS
registration. A French line can dial `0612345678` as `+33612345678`.
An Italian line keeps the zero in `0212345678` as `+390212345678`.
International access prefixes such as `00` and `011` depend on the
home plan. Use `+` and the full country code when travelling.

The service checks national numbers against the bundled numbering plans
before selecting IMS. If the region is unknown or the plan cannot resolve
the digits, the original input follows the existing modem path. This also
applies when a carrier selection code could change the destination.
Short codes and service strings stay outside IMS. Emergency calling is
unsupported.

## Verify the image

Run `cellular doctor` as a regular user. It reads local hardware and service
metadata without starting a service or opening a modem, microphone, control
socket or network connection. It never reads tickets, SIM files or message
history. The output uses a fixed set of fields. It omits phone numbers,
serial numbers, carrier names, addresses and free-form errors.

| Result | Interpretation |
| --- | --- |
| `unsupported-or-undetected` | No matching device tree and Intel PCI ID. Expected on a development computer. |
| `iosm` is false | The XMM transport has not bound to the modem at the PCI address in the device profile. |
| `port` is `rom` | The temporary signed boot interface exists. Registration has not been established. |
| `port` is `runtime` | The RPC port belongs to that PCI endpoint. Check service registration separately. |
| `port` is `unavailable` | No matching character device is present, or its ownership could not be verified. |
| `duplex_baseband_pcm` is true | ALSA advertises both voice directions. Audio quality still needs a call test. |
| `control_socket` is true | The socket exists. The report does not connect to it to check liveness. |

From a trusted, fully installed image the following command checks ownership,
integrity and local support without starting the service or registering a SIM.

```sh
sudo /usr/lib/cellular/cellulard --check
```

`IMS available: false` is expected in offline builds and on boards without
the required kernel and audio interfaces. On a provisioned test phone,
enabling the service makes the SIM available to the carrier. Calls, messages
and data may incur charges. A new profile allows up to 4G, retains 2G
and 3G fallback, and leaves mobile data off. On a board with IMS support,
the absence of `/var/lib/cellular/ims.json` enables both VoLTE and Wi-Fi
Calling preferences. Starting the service may therefore initiate IMS
registration over an existing Wi-Fi connection. The package leaves the
service disabled.

Saved preferences take precedence, including explicit opt-outs. The
service keeps both preferences off if their file is invalid, unreadable
or a symlink. Unsupported boards never enable IMS. On an existing phone
use `cellular ims volte on` and `cellular ims wifi on` to opt back in.
Check `registered` in `cellular ims status`. An enabled preference alone
does not confirm registration or guarantee that a call will stay on LTE.

Once the unit is running, `cellular status` reads a JSON snapshot. The Mobile
Data panel uses the control commands below. Commands that change preferences
take effect on the phone. For the complete interface, see
[Writing a phone app](#writing-a-phone-app).

| Command | Effect |
| --- | --- |
| `cellular max 2g`, `cellular max 3g`, `cellular max 4g` | Set the highest permitted radio technology |
| `cellular data on` or `cellular data off` | Change packet service preference |
| `cellular modem restart` | Restart the modem, see [below](#when-the-modem-stops-answering) |
| `cellular ims status` | Check the active registration, for how many seconds the network has granted it (`lifetime`) and how often it was renewed, where IMS is supported |
| `cellular ims volte on` or `off` | Change the LTE voice preference |
| `cellular ims wifi on` or `off` | Change the Wi-Fi Calling preference |

If the modem does not answer a change of the network type, the service
repeats it after 30 seconds and then less often, up to every ten minutes. It
does not do so during a call or after a refusal.

The service blocks suspend while a call is ringing, connecting or active,
and for up to two minutes while it starts the modem. While it runs, it also
lets the modem wake the phone if the kernel offers a `power/wakeup` control
for the modem's PCI device.

### When the modem stops answering

`modem_state` in the snapshot tells how the modem is doing.

| `modem_state` | Meaning |
| --- | --- |
| `off` | No supported modem was found |
| `starting` | It is being started, or the service is connecting to it |
| `ready` | It answers. See `registered` and `sim_lock` for the network and the SIM |
| `silent` | It stopped answering. A restart follows as soon as it is allowed |
| `restarting` | The service is restarting it |
| `dead` | Three restarts did not help. Ask the user to restart the phone |

The service calls the modem silent after three requests and ten seconds
without a message of any kind. It then binds the kernel driver to the modem
again, which takes a few seconds and keeps the modem's firmware running if
that is still alive. If only the modem's boot ROM is left, the service loads
the firmware again, as after a cold boot. It never resets the PCI bus.

- **Never during a call.** An active call keeps the modem from being
  restarted, over Wi-Fi as well. A hang-up works even if the modem does not
  confirm it. A call that nobody answered ends after 30 seconds of silence,
  and a connected one after five minutes.
- **Not too often.** The first restart happens at once. The next one waits
  for one minute after it, and each further one twice as long as before, up
  to half an hour. Ten minutes without trouble start this over.
- **Commands fail quickly** with `modem_silent`. Preferences such as
  `data on` or `max 3g` are saved nevertheless.
- `cellular modem restart` asks for a restart at once. It is refused during
  a call. The reply comes before the restart is finished. Follow
  `modem_state` for its result.

The snapshot lives at `/run/cellular/status.json`. The control socket
at `/run/cellular/control.sock` is mode 0660 for root and the desktop
account's primary group. Membership grants access to chargeable operations.
Keep that group private. Received messages wait in
`/var/lib/cellular/incoming-sms` until an app takes them over. Records of the
current calls and sessions are in `/run/cellular`, readable for root only.
Keep the spool, call records, logs
and all subscriber information out of reports and public test fixtures.

When mobile data is enabled, connectivity checks may resolve `example.com`
through the carrier and make HTTPS requests to Cloudflare or Google over
the cellular interface. IMS uses the carrier's normal SIM authentication.
Wi-Fi Calling is preferred when both services are enabled and Wi-Fi is
usable. Transfer to LTE during a call needs both preferences and actual LTE
coverage. A failed IMS dial is never redialed automatically.

For Wi-Fi Calling, the carrier receives the associated access point's MAC
address (BSSID) in the SIP `P-Access-Network-Info` header, as specified in
[GSMA IR.51 section 2.2.1](https://www.gsma.com/newsroom/wp-content/uploads/IR.51-v10.0.pdf).
The service checks `iw` when available and can use NetworkManager's cached
association without scanning. It omits the header if the address is unknown.
Switching between Wi-Fi and LTE replaces the previous access information
and schedules a new registration. The Wi-Fi network name and password are
never included in this header. Keep access point and cell identifiers out
of public reports.

Wi-Fi is off while the phone sleeps, so no call could come in that way. When
the screen goes dark, the service therefore signs off from Wi-Fi Calling and
registers VoLTE instead. Without VoLTE it leaves calls to the older networks.
It goes back to Wi-Fi Calling when the screen is on again, from VoLTE only
after a minute. If there is no mobile network for calls either, Wi-Fi Calling
stays registered, but calls reach the phone only while it is awake. The
service takes the screen for dark when `bl_power` of every device in
`/sys/class/backlight` is other than zero.

Everything the modem receives ends the sleep. Falling asleep causes traffic of
its own: Wi-Fi goes off, and programs turn to the mobile network. The modem
may therefore wake the phone only from the moment everything is ready for the
sleep, when systemd runs `system-sleep/cellular`. Another way to suspend the
phone has to run that file as well, or calls do not wake it. Messages about
calls and texts stop a sleep at any time.

The network registers the phone for a limited time, `lifetime` seconds in
`cellular ims status`. The service renews that after half of the time, at the
latest after 30 minutes, also during a call. It cannot do so while the phone
sleeps, because the kernel has no alarm that wakes this phone. Once the time
is up, calls arrive through the older networks, if at all. The service
registers again as soon as the phone wakes up.

### Returning an answered LTE call to Wi-Fi

This experimental path needs both preferences enabled, a single answered
IMS call with active media, a matching home SIM and an owned LTE IMS
bearer. The Wi-Fi interface and its IPv4 address must be stable for five
seconds. The service tries once per LTE leg. If a Wi-Fi DNS server does
not answer the gateway query within 1.5 seconds, the service sends it
once more on the same socket. The total wait for replies is still three
seconds per server. This happens before IKE or SIM authentication.
Disabling Wi-Fi again after a successful switch can trigger the existing
transfer to LTE.

The service asks the Wi-Fi gateway for the call's current IPv6 address
during IKE authentication. See [3GPP TS 24.302, handover attach](https://www.etsi.org/deliver/etsi_TS/124300_124399/124302/17.09.00_60/ts_124302v170900p.pdf#page=80).
The gateway can [assign a different address](https://docs.strongswan.org/docs/6.1/swanctl/swanctlConf.html).
The worker requires the original address and proxy (P-CSCF), an authenticated
gateway and an installed tunnel. It keeps the existing dialog and media
sockets. A failed check discards the candidate and leaves the local LTE
routes in place. The carrier may already have released the old bearer,
so continuity depends on the network.

Check `cellular ims status` while the call is active. A pending
`wificalling` request alone says nothing about the active route.
`registered` changes after the worker confirms the switch. The
`transfer` object reports the target, result and, on success, elapsed
time in `route_ms` including negotiation. The `media` field in that
object becomes `two-way` only after both RTP counters and the microphone
and playback counters advance again. Measure any audible gap separately.
If a pending transfer is interrupted, `phase` records the last step
and `reason` records a fixed status code. A later registration can
replace `last` without erasing the transfer failure.
Each new call clears the previous transfer result.

## Adding another board

Each board with an Intel modem has a [device profile](../devices),
`devices/BOARD/modem.json`. `BOARD` is the name in the device tree's
`compatible`, without `apple,`. The [board resolver](../native/src/board.rs)
refuses a profile with a missing or malformed field, and it uses the modem
only if the device at that PCI address has the profile's vendor and device ID.

| Field | Meaning |
| --- | --- |
| `provider` | `xmm` and the digits of the PCI device ID |
| `compatible` | The board in the device tree, such as `apple,d211` |
| `vendor`, `device` | PCI IDs as sysfs shows them. The vendor is always Intel |
| `address` | PCI address of the modem, such as `0000:01:00.0` |
| `slot` | Optional PCI hotplug slot address matching `/sys/bus/pci/slots/*/address`, such as `0000:00:03`, for a modem left powered off at boot |
| `boot` | How the modem takes its first image, `psi_ram.bin`. `port`: through `/dev/wwan0xmmboot0`, which is there from the start. `devlink`: the driver takes it with `devlink dev flash` and opens the port afterwards. Such a modem trains its memory before the second image, `ebl.bin`, and takes that one without a checksum |
| `firmware` | Apple's name for the modem, such as `ice17`. An Orchard installation keeps the phone's own files in `/usr/lib/firmware/apple/NAME` and the public settings in `NAME-default` next to it |
| `files` | What the boot loader may ask for. The service refuses to start the modem if one is missing, and to send any other file. `bbticket.der`, `psi_ram.bin` and `ebl.bin` are always needed and not listed |
| `optional` | Those of `files` that a phone may not have. The modem gets them empty. May be left out |
| `networks` | `2g`, `3g` and `4g`, or the first of them |
| `pri` | Name of the board's signed settings in the public bundle. Without it the service does not load any |
| `extras` | What the modem wants beyond the requests of the XMM7480. May be left out. `clock`: the time, before it checks the activation ticket. `attach-apn`: the access point for its first connection to LTE, and a request to look for a network whenever it has none. `session-defaults`: all fields of the request for a data session, also those with the usual value |
| `validation` | `untested` until someone has tried the board. For readers only |

`calib.nvm` and `bbpac.der` come from the factory envelopes `bbcl` and `bbpc`.
All other names are file names. Files other than `.elf` go to the modem with a
header of eight bytes, which the service adds.

A modem from another maker needs its own service,
driver and endpoints. Keep the status and control contracts documented in
[Phone's modem guide](https://github.com/BLTs-Ice/phone/blob/main/docs/modems.md).
Add the appropriate device and provider records in [Mobile Data](https://github.com/BLTs-Ice/mobile-data).
Limit the network choices to the features shared by the board and the running
service. Calls need no entry there: they have sound, and VoLTE and Wi-Fi
Calling are available, where the device tree has the modem's sound link,
`/sound/baseband`. The kernel calls its PCM `Baseband`.
Report a new board as unverified until tested.

Run offline fixtures before connecting hardware. On the phone, verify the
ROM port and the unrelated Wi-Fi endpoint first. Test signed boot, packet
service, SMS, calls, audio in both directions and recovery separately. Record
the kernel revision and the board identifier without including subscriber
or device identifiers.
