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
sockets. Install [Phone](https://github.com/BLTs-Ice/phone) with its user agent
and the PCM helper for circuit-switched calls.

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
to the administrator. Runtime files under `/run` are ephemeral.

## Local device inputs

At a cold boot the service waits for a saved mobile data preference or an
explicit `cellular data on` before starting a modem that is still in ROM.
Turning data on can incur carrier charges. A running service alone does
not guarantee network registration, calls or SMS.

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
directory. VoLTE requires a matching home LTE registration. Wi-Fi calling
can register without cellular coverage and still requires a provisioned SIM
and a verified gateway. Both features start disabled. For an IMS call,
supply the full international number starting with `+` and the country
code. Short codes and emergency calling are unsupported.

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
and data may incur charges. New profiles start with mobile data and IMS off.
Saved choices are restored on subsequent boots.

Once the unit is running, `cellular status` reads a JSON snapshot. The Mobile
Data panel uses the control commands below. Commands that change preferences
take effect on the phone.

| Command | Effect |
| --- | --- |
| `cellular max 2g`, `cellular max 3g`, `cellular max 4g` | Set the highest permitted radio technology |
| `cellular data on` or `cellular data off` | Change packet service preference |
| `cellular ims status` | Check the active registration and renewal count where IMS is supported |
| `cellular ims volte on` or `off` | Change the LTE voice preference |
| `cellular ims wifi on` or `off` | Change the Wi-Fi Calling preference |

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
