# Validation record

The kernel probe and the earlier field trials cover different parts of the
system. Use the board and revision in this table when evaluating a result.

| Test | Public driver, D211 | Earlier D211 prototype |
| --- | --- | --- |
| PCI enumeration, AOP and Wi-Fi endpoint | Passed | Passed |
| Privileged WWAN ROM port | Passed | Different boot transport |
| Duplex baseband PCM | Listed by ALSA, streams closed | Audio exercised on calls |
| Device-specific signed boot and XMMRPC | Pending | Used the earlier transport |
| Internet access on 2G, 3G and LTE | Pending | Passed |
| SMS submission and reception | Pending | Passed |
| Circuit-switched voice | Pending | Passed |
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

## Earlier prototype

The earlier D211 system used a separate transport and a provisioned SIM on
network 286-03. Two consecutive calls shared the same Wi-Fi registration.
Both callers confirmed clear speech. When Wi-Fi was deliberately disabled
during an answered call, LTE setup took **559 ms outgoing** and **851 ms
incoming**. Both calls remained connected. These times measure bearer setup.
Packets can arrive late or be lost during the transition, so these numbers
do not measure audible gaps. No reverse in-call transfer is claimed.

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
