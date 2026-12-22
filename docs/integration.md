# Integrating the XMM7480 provider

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
the XFRM statistics interface and a supported audio path. The D211 media worker
expects the `tablet` session at UID 1000 with D-Bus and PulseAudio-compatible
sockets. The provider also carries the audio of circuit-switched calls. Install
[Phone](https://github.com/BLTs-Ice/phone) with its user agent for a dialer. If
its older PCM helper is running, the provider leaves the audio to that helper.

Install `cellular-intel` for the Intel XMM7480. It provides one client,
`/usr/bin/cellular`, and the disabled system unit
[`cellular.service`](../packaging/cellular.service). The unit requires an
explicit `/etc/cellular/enabled` marker, PCI endpoint `0000:01:00.0`, the
device's activation ticket and a signed modem boot ticket. The staging tool
does not create the marker or provision the modem.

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

The provider expects a previously provisioned device. Use only authorized
inputs from that specific phone. Never commit or distribute them. The
service does not issue tickets, retrieve activation material or write the
modem's flash. Only an explicit user request can submit a SIM PIN or PUK.

Under `/var/lib/cellular/` the expected inputs are as follows.

| Path | Purpose |
| --- | --- |
| `activation-ticket.der` | Normal device activation |
| `firmware/bbcl` and `firmware/bbpc` | Original sealed factory envelopes |
| `firmware/ios/` | Signed modem ticket, images, provisioning and configuration files listed by the [loader](../native/src/firmware.rs) |
| `default-bundle/` | If available, board-specific signed PRI and global settings with their corresponding property lists |

Keep firmware directories private to root (0700) and private files at 0600.
The modem verifies its firmware. A boot failure is a reason to check the
board, kernel and local provisioning. Do not substitute another device's
files. Use a separate recovery path until the full service has been tested.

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
messages, card identifiers and attempt counters. Both this subscription
and the existing `events` stream emit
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
MNC from the active SIM's IMSI and the MNC length reported by EF_AD. It keeps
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
Otherwise a single eligible APN is required. The service never cycles through
alternatives or supplies database passwords. APNs requiring credentials and
automatic MVNO matching are unsupported. Plan-specific settings can differ
even within a single network.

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

The voice service derives the standard IMS domain, EAP identity and ePDG
name from the SIM using [3GPP TS 23.003](https://www.etsi.org/deliver/etsi_ts/123000_123099/123003/18.06.00_60/ts_123003v180600p.pdf).
The APN database supplies no entitlement or operator-specific IMS settings.
This provider uses USIM-based identities. It does not import separate ISIM
identities, negotiate operator entitlement or implement a custom gateway
directory. The provider requires a matching home LTE registration and an
active user-requested data connection for VoLTE. Wi-Fi Calling can
register without cellular coverage and still requires a provisioned SIM
and a verified gateway. For an IMS call, supply the full international
number starting with `+` and the country code, or a national number with
its leading zero. The service completes a national number with the country
code of the subscriber's own number. It refuses this for Italy and San
Marino, where the zero is part of the international form. Other numbers,
such as short codes, use circuit-switched calling even while IMS is
registered. Emergency calling is unsupported.

## Verify the image

Run `cellular doctor` as a regular user. It reads local hardware and service
metadata without starting a service or opening a modem, microphone, control
socket or network connection. It never reads tickets, SIM files or message
history. The output uses a fixed set of fields. It omits phone numbers,
serial numbers, carrier names, addresses and free-form errors.

| Result | Interpretation |
| --- | --- |
| `unsupported-or-undetected` | No matching device tree and Intel PCI ID. Expected on a development computer. |
| `iosm` is false | The XMM transport has not bound to the expected PCI endpoint. |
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
take effect on the phone.

| Command | Effect |
| --- | --- |
| `cellular max 2g`, `cellular max 3g`, `cellular max 4g` | Set the highest permitted radio technology |
| `cellular data on` or `cellular data off` | Change packet service preference |
| `cellular modem restart` | Restart the modem, see [below](#when-the-modem-stops-answering) |
| `cellular ims status` | Check the active registration and renewal count where IMS is supported |
| `cellular ims volte on` or `off` | Change the LTE voice preference |
| `cellular ims wifi on` or `off` | Change the Wi-Fi Calling preference |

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
Keep that group private. The user agent imports incoming messages from
`/var/lib/cellular/incoming-sms`. Keep the spool, call records, logs
and all subscriber information out of reports and public test fixtures.

When mobile data is enabled, connectivity checks may resolve `example.com`
through the carrier and make HTTPS requests to Cloudflare or Google over
the cellular interface. IMS uses the carrier's normal SIM authentication.
Wi-Fi Calling is preferred when both services are enabled and Wi-Fi is
usable. Transfer to LTE during a call needs both preferences and actual LTE
coverage. A failed IMS dial is never redialed automatically.

### Returning an answered LTE call to Wi-Fi

This experimental path needs both preferences enabled, a single answered
IMS call with active media, a matching home SIM and an owned LTE IMS
bearer. The Wi-Fi interface and its IPv4 address must be stable for five
seconds. The service tries once per LTE leg. Disabling Wi-Fi again after
a successful switch can trigger the existing transfer to LTE.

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
Each new call clears the previous transfer result.

## Adding another board

Use the [device profiles](../devices) and the [board resolver](../native/src/board.rs)
only for matching Intel hardware. A different modem needs its own service,
driver and endpoints. Keep the status and control contracts documented in
[Phone's modem guide](https://github.com/BLTs-Ice/phone/blob/main/docs/modems.md).
Add the appropriate device and provider records in [Mobile Data](https://github.com/BLTs-Ice/mobile-data).
Limit the network choices and IMS flags to the features shared by the board
and the running service. Report a new board as unverified until tested.

Run offline fixtures before connecting hardware. On the phone, verify the
ROM port and the unrelated Wi-Fi endpoint first. Test signed boot, packet
service, SMS, calls, audio in both directions and recovery separately. Record
the kernel revision and the board identifier without including subscriber
or device identifiers.
