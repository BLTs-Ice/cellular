# Validation record

## Native provider

The Rust client and service passed an offline test on aarch64 with the
Omarchy A `60f317b` userspace and no Python interpreter. The test verified
the manifest, loaded the native SIP library, ran the media self-test and
checked that installation left activation off. With no devices exposed, the
owner published idle state, accepted local control requests, rejected a
second owner, cleaned up its socket and restarted. Two synthetic SIP peers
negotiated AMR-WB and exercised cancellation before answer.

### SIM PIN1

On 16 December 2026, D211 running `edgecell2` used a RAM-only build of
`2484b32` with a PIN-protected card. The service received actual modem
indications for both directions. From the first observed edge to the
corresponding state, removal took 304 ms and reinsertion took 792 ms.
The `inserted` indication arrived 304 ms after the inward edge. These are
single measurements at the event client. An empty tray was not tested.

The owner supplied the correct PIN once. The first read after acceptance
was inconclusive during SIM refresh. Within 520 ms of the first refresh
the SIM-only stream reported `ready`. The phone registered on LTE, with
protection still enabled and the counters unchanged at 3 PIN and 10 PUK
attempts. The service had no restarts. Data and IMS stayed off. The
temporary service and sleep inhibitor were removed and the installed
package was verified. The subsequent explicit `pending` response for
this timing window is covered by a synthetic transport test.

On the same D211 and card, the RAM-only build from `fc06c18` disabled
PIN1 and the card returned to `ready` on reinsertion without an unlock.
After re-enabling protection, the owner changed the four-digit PIN to a
temporary six-digit one. Reinserting the card led to `pin` in 792 ms.
The modem accepted one unlock with the new code. The first reply had
`accepted=true` and `pending=true`. The SIM stream reported `ready`
504 ms after the first refresh. LTE registration followed. The owner
restored the original PIN and disabled protection with that PIN. Two
subsequent reads reported `ready`, protection off and 3 PIN and 10 PUK
attempts left. No data or IMS sessions were started. The service ran
without a restart and was removed after the test. The installed package
and modem inputs were unchanged. These results cover one card.

Offline fixtures check all five PIN1 operations, PIN and PUK counters,
leading zeros, confirmation, malformed frames, rejected codes, timeout
and ambiguous results. Socket tests cover stale and replayed prompts,
removal during input, replacement with matching lock state, changes
during the last status read, registration gating and redaction.
The rejection and PUK1 cases use synthetic codes only. No incorrect code
was submitted to a real card.

### SIM phonebook

On 16 December 2026 a temporary Rust reader on D211 `edgecell2`
scanned one public USIM phonebook with 250 records. Each record had
16 bytes for the name and 14 bytes for the number and links. All
250 slots were initially free. After two contacts were added on a
Samsung Galaxy S23 and the card was reinserted, a second full scan
reported 2 used and 248 free. The phone compared both names and
international numbers locally, including a 12-character Turkish
name. One contact had no email pointer. The other used the second
index byte, pointing into a 150-record email file. Both the return
link and the email text matched. The third slot was blank. No
contact details were included in the host-side observations.

On the same boot the first three records matched through both the
public USIM phonebook and the GSM mapping. A single addition to the
first free slot returned a verified match for a name containing a
Turkish letter and an international number. A full read confirmed
3 used, 247 free and both originals unchanged. Removing that test
entry returned the quota to 2 used, 248 free. Deleting the other
entry without an email left the linked entry and 249 free slots.

The final package, built from the same 138 files as `3c31d3a`, ran in
RAM on that boot. It found 1 occupied primary record and 1 occupied
email record. After explicit approval, `remove-with-email` matched
the remaining test contact, checked the other index rows and verified
each record update. Independent scans then reported 0 of 250 primary
slots and 0 of 150 email slots used. The list was empty. Both `get`
and the read-only `check` command confirmed all three test slots
were empty. The card was ready with PIN protection disabled. The
temporary owner stopped and the original package and all 22 device
inputs still matched their checksums.

The live phonebook test covered single-bank Type 2 email on one SIM.
The second SIM was used only for network tests. Replacing a name and
number has synthetic coverage. Adding an email is unsupported.

Offline tests cover GSM and UCS-2 coding, primary quota and paging,
hidden entries, stale links, a changed card or record, protected
secondary fields, cancelled requests and unconfirmed updates.
Synthetic modem tests exercise single-record add, replace and erase,
including the mapped path for a synchronised phonebook. They also
exercise linked removal with a changed email, a second owner,
a rejected update and a lost reply.

### Automatic registration preferences

Offline tests start a supported phone with an empty state directory.
The radio permits 4G, both IMS preferences are enabled and mobile data
stays off. There is no registration until a suitable bearer is available.
Fixtures cover all four saved combinations, malformed preferences, a
dangling symlink, an absent state directory and unsupported hardware.
The two live call tests below used explicit preferences before this
default changed.

### SIM and network selection

Offline tests on aarch64 exercised two- and three-digit network codes,
leading zeroes, a SIM change within one home network, distinct subscriber
identities, roaming and incomplete registration records. Synthetic SIP
registrations used the native library. A challenge from a different home
domain and a Wi-Fi tunnel to a different gateway were both rejected.
The tests also kept IMS and MMS bearers out of Internet APN selection.
These checks neither place a call nor establish carrier entitlement.

### Recovery, calls and sleep

Offline tests drive the event loop of the service against a scripted modem
that keeps its sessions and calls while the port or the service goes away.
It falls silent, loses its firmware or its port, answers late or not at
all, refuses sessions, closes them and uses their numbers again. The tests
cover the way back in each case, calls in every one of these situations,
a crash during a call, the block on sleep, the move of calls from Wi-Fi to
the modem when the screen goes dark, and several clients at once.

Long calls and registrations that run out are tested against a scripted
registrar on a loopback connection and between two offline call engines.
The longest call on record on a phone lasted 49 seconds. So no phone has
shown yet that a call outlives the 30 minutes of its session timer or the
time of its registration.

None of this has run on a phone. The script answers at once, so its times
say nothing about a network. Whether a new binding of the driver revives a
modem that has stopped answering is unknown.

### Native provider on D211

On 16 December 2026, an Intel iPhone 8 Plus (D211, XMM7480) ran two builds
with the same SIM on Omarchy A. Both passed an HTTPS request bound to WWAN
(HTTP 200 and a nonempty body), one outgoing SMS, a verified reply and an
answered, outgoing VoLTE call. Each call carried AMR-WB media in both
directions for part of the 14.4 seconds between answer and hang-up.
The service reported zero restarts. Phone Suite was absent and system
sleep was inhibited. This check covers modem reception only. Storage in
the Messages client remains unverified.

| Build | Kernel | Provider |
| --- | --- | --- |
| [Published package and diagnostic output](https://github.com/OrchardLinux/packages/pull/97#issuecomment-7762709443) | [Linux main at 189dc4e4c75b](https://github.com/OrchardLinux/linux/commit/189dc4e4c75b911aa3a927b86d360fd8c15bf166), dev-20261216.0416 | `89d0adef11b9` |
| Local build | Same base with D211 suspend and optional modem wake changes, `edgecell2` | `490c08503c26`, SIM-based profile selection, display-aware signal reporting and in-call transfer |

### Returning to Wi-Fi during a call

In a separate test with the local build above, a single outgoing call
stayed active for 48.6 seconds after answer. It started on VoLTE with
Wi-Fi off. After the phone joined Wi-Fi, both the call and the IMS
registration moved to Wi-Fi Calling. Switching off the Wi-Fi radio
returned both to VoLTE. The call identifier and start time stayed the
same until the test client hung up. There was one dial request.

| Switch | Service `route_ms` | Result | Media after the switch |
| --- | ---: | --- | --- |
| VoLTE → Wi-Fi Calling | 1419 | `same-address` | `two-way` |
| Wi-Fi Calling → VoLTE | 660 | `same-address` | `two-way` |

The service times include route negotiation. Joining Wi-Fi and waiting
for the link to stabilize took additional time. After each switch the
transmit, playback, microphone and received media counters all advanced.
The last active sample showed 10 gaps in the RTP sequence, up from 2 just
before Wi-Fi was disabled. The other party reported no audible interruption.
These counters cannot determine the length of an audible gap. This one
call covers one SIM, one Wi-Fi network and an outgoing VoLTE start.

#### Second network

On the same D211 and `edgecell2` boot, a second SIM on a different home
network used the RAM-only build matching `3c31d3a`. The provider selected
the Internet profile from the system database without a local APN
override. With Wi-Fi off, an HTTPS request bound to the modem succeeded.
One outgoing SMS reached the peer. The phone matched the sender and
the expected reply locally. The provider reported zero restarts.

One outgoing AMR-WB call stayed active for 38.6 seconds. All sampled
radio states were 4G. The IMS bearer moved from VoLTE to Wi-Fi Calling
and back to VoLTE, keeping the same call and address. The provider
reported route times of 1,517 ms and 390 ms respectively. The first
Wi-Fi call sample came 6.160 seconds after joining Wi-Fi. The first
VoLTE sample on return came 1.331 seconds after disabling Wi-Fi.
Media counters advanced in both directions after both switches.
The RTP sequence gap counter rose from 0 to 153 and then to 201.
The listener reported no audible interruption on either network.
The counters cannot establish how audio sounded throughout either call.

Both field runs used explicit IMS preferences. They cover outgoing
calls that started on LTE. Incoming calls, calls starting on Wi-Fi
and other networks require separate checks.

#### Offline checks and repeat procedure

Offline fixtures cover the SIM and link checks, timeouts, an address
or proxy change, cancellation, late replies, bearer ownership and
the two-way media counter check.

After fetching the build inputs, run [tools/check-handover](../tools/check-handover)
as a regular user on Linux with iproute2, util-linux, unprivileged user
and network namespaces, IPv6 and access to `/dev/net/tun`. This separate
test runs in disposable namespaces with no physical interfaces. It keeps
one TCP stream and two UDP sockets open across a cancelled attempt and
two LTE → Wi-Fi → LTE cycles. One cycle reuses the address and the other
recovers the original address on the same LTE prefix. A stand-in TUN
replaces the WWAN device and an isolated peer replaces the outside
network. This checks Linux routing and socket continuity. It does not
exercise a SIM, a carrier gateway, IPsec, SIP negotiation or speech.

The same command checks the data link. Another TUN stands in for the modem,
and a small router behind it announces IPv6 prefixes. The tests connect,
reconnect and change between IPv4 and IPv6, with forwarding turned on and
with a network that announces no prefix. They do not touch NetworkManager.

For a field test, start an answered VoLTE call with Wi-Fi disconnected,
then join a known network. Confirm the same dialog, a switch in
[`cellular ims status`](integration.md#returning-an-answered-lte-call-to-wi-fi),
traffic on the new path and speech in both directions before testing
the return to LTE. Record a refused switch and any loss of media separately.

### Call and suspend fixes on D211

On 18 and 19 December 2026 an Intel iPhone 8 Plus (D211) ran the changes
below on top of `8989e14`, in local builds with extra diagnostic logging.
The kernel had unpublished IOSM and suspend changes. The exact published
revision has not been run on a phone.

* Some calls ended as soon as they were answered. The network had rejected
  an SDP answer that left out the offered AMR mode set. With the mode set
  repeated, later incoming and outgoing calls stayed up.
* The listener confirmed that comfort noise no longer clicks while the
  other side is silent.
* A national number with a leading zero was placed over VoLTE and connected.
* Unplugged, the phone slept for 134 seconds. An incoming call woke it
  through the modem, and it stayed awake for the 21 seconds it rang.
* One outgoing 2G call carried audio in both directions through the new
  audio worker, within the microphone limit described below. The worker
  stopped when the call ended.
* Mobile data and VoLTE came back by themselves after each service restart.

The IPv4-only retry now also applies on 2G and LTE. This part has unit
tests but no confirmed field result.

The bottom microphone is quiet on this phone: the other side heard speech
only from very close. Its input was about five to six times weaker than the
top one. The cause is unknown and these changes do not address it.

### Calls on 2G and mobile data on D211

On 23 December 2026 an incoming call woke the phone and reached it on 2G. The
service took the silence of the data session during the call for a fault. It
closed the session and asked for a new one while the call was still active.
After the call the modem reported that one as failed, with cause 0 and without
an APN. The service did not recognize it as its own and waited for it until it
was restarted. Mobile data and VoLTE stayed away.

* A second call reproduced this: LTE to 2G for the call, and back to LTE
  without data. Closing the failed session and asking for a new one brought
  data back within half a second.
* With the fix, a call of 61 seconds took the same way. The session stayed,
  and data worked on LTE after the call.
* A call that rang on 3G was moved to 2G by the network two seconds after it
  was answered. Four downloads during the call timed out. The session stayed,
  and data worked on 3G after the call. The listener heard both sides without
  noise.

## Earlier hardware tests

The following hardware results predate the Rust port. They apply to the
indicated board, provider and transport.

| Test | Public driver, D211 | Earlier D211 prototype |
| --- | --- | --- |
| PCI enumeration, AOP and Wi-Fi endpoint | Passed | Passed |
| Privileged WWAN ROM port | Passed | Different boot transport |
| Duplex baseband PCM | Playback and capture ran during an answered call | Audio exercised on calls |
| Device-specific signed boot and XMMRPC | Passed with provider `e8b6d10` | Used the earlier transport |
| LTE internet access | [2 MiB HTTPS download, HTTP 200](d211-live.md) | Passed |
| 3G internet access | Registration observed, data transfer pending | Passed |
| 2G internet access | Pending | Passed |
| SMS submission and reception | Delivery confirmed and reply decoded by the modem service. Inbox storage needs another test | Passed |
| Circuit-switched voice | Three outgoing calls with LTE to 3G fallback | Passed |
| Incoming and outgoing VoLTE | Pending | AMR-WB audio in both directions |
| Incoming and outgoing Wi-Fi Calling | Pending | AMR-WB audio in both directions |
| Wi-Fi to LTE during an answered call | Pending | Passed in both call directions |
| Wi-Fi to 3G during an answered call | Unsupported | Call dropped |

## Public driver

The [kernel snapshot](../kernel/README.md) ends at
`c9537cdf7b6f835e285d9749a229b1bf6d8911c0`. Both Orchard arm64 configurations
built, producing 156 modules for apple-16k and 124 for apple-4k.
All 58 Orchard kernel source tests passed locally. The three changed binding
schemas and the matching nodes in six A11 device trees passed targeted
validation. This was a targeted check. Other schemas in the source tree
reported parser warnings. Strict checkpatch reported one file-path warning.
The kernel builds also reported an existing G10P prototype warning.

The RAM test on 12 December 2026 used an Intel iPhone 8 Plus. The AOP
reported the baseband service ready, IOSM exposed a root-only
`/dev/wwan0xmmboot0` and ALSA showed one capture and one playback stream
for `Baseband`. The entire session ran without loading personalized modem
firmware, registering a SIM, using the microphone or installing this image.
D201, D221 and other modems have no hardware validation for this series.

Two [clean D211 installations](d211-resources.md) then confirmed that the
ROM port and duplex PCM also appear on the installed candidate. Both
installations reached the desktop and SSH. The package integrity check found
all 87 entries intact. The service stayed disabled during this comparison.

The first attempt to load the signed firmware on the second install failed
before SIM registration. A whole-image read exceeded the loader's limit.
After the fix, a [third clean installation](d211-live.md) on the same phone
completed signed startup and a SIM registration. The first sample reported
3G. Every sample during the HTTPS transfer reported LTE. Data was turned off
and the service stopped at the end of the run. The IMS capability probe
checked prerequisites only. No call, microphone, SMS or IMS session was used.

## Calls and SMS on the WWAN transport

On 13 December 2026 an Intel iPhone 8 Plus booted a clean local Omarchy A
image (`dev-20261213-100853`) built with Orchard
[`4f0882af7c72`](https://github.com/OrchardLinux/orchard/commit/4f0882af7c72dd3fa1663efa7dfa93f05b9d6ecd),
Linux [`46195d4b3d80`](https://github.com/OrchardLinux/linux/commit/46195d4b3d8024a002d2fa9230039f0ca5bdbcc8)
and provider [`5a56c491f694`](https://github.com/BLTs-Ice/cellular/tree/5a56c491f694d0c3cecee804f40caf37038dc60a).
The running kernel notes and installed kernel and device tree matched the
local build. The owner supplied the signed modem inputs separately. Data
activation took 12.74 seconds. Wi-Fi, VoLTE and Wi-Fi Calling stayed off.

Three outgoing calls fell back to 3G, lasted about 22, 21 and 13 seconds
and returned to LTE after hang-up. On the second call both 16 kHz stereo
streams ran and the uplink sounded quiet. The tester confirmed improved
microphone level on the third call with the internal source set to 300%
in a separate WirePlumber configuration. The service reported internet
access about 65 seconds after the return to LTE. A later 1 KiB HTTPS
request bound to WWAN succeeded without cycling data.

The other phone received a single SMS. The service logged a successful
delivery report and decoded the incoming reply. The temporary client did
not store the reply. Its isolated profile omitted the inbox path, and
the service's restrictive umask left the files readable only by root.
The updated writer grants the phone agent's group read access to new
records. Local checks covered a new and an existing inbox and denied
an unrelated user access. The fix still needs a device test with the
inbox path configured. It leaves previously queued records untouched.

## Earlier prototype

The earlier D211 system used a separate transport and one provisioned SIM.
Two consecutive calls shared the same Wi-Fi registration.
Both callers confirmed clear speech. When Wi-Fi was deliberately disabled
during an answered call, LTE setup took **559 ms outgoing** and **851 ms
incoming**. Both calls remained connected. These times measure bearer setup.
Packets can arrive late or be lost during the transition, so these numbers
do not measure audible gaps. The prototype test covered Wi-Fi to LTE only.

With the radio limited to 3G, the call ended when Wi-Fi disappeared. Do not
rely on continuity without LTE coverage. VoLTE requires LTE registration.
Carrier support is also required for IMS and Wi-Fi Calling.

## What offline tests establish

The [check script](../tools/check) exercises synthetic protocol peers,
malformed messages, call state, SMS, packet sessions, registration and
renewal, access changes, media controls and staged-file integrity. It does
not verify personalized firmware, radio performance, tariffs, call quality,
standby power or suspend reliability. A green test run cannot establish
carrier compatibility.

## Repeating a field test

Use a spare phone with a recovery path and a second device you control.
Keep only one host session connected to the test phone. Start with the
read-only [diagnostics](integration.md#verify-the-image). Confirm the
hardware identity, ROM or runtime port and the PCM separately. For a
provisioned device, record outcomes for registration, data, SMS and
answered calls in each direction separately. Check uncapped LTE and
3G-only coverage separately. Do not place test calls to emergency services.

Report the board code, kernel revision, provider commit, enabled features,
pass or fail, and whether the other party heard speech. Omit subscriber
details, destinations, call audio, tickets, network credentials, packet
captures and raw logs.
