# Cellular

[![Check the cellular provider](https://github.com/BLTs-Ice/cellular/actions/workflows/check.yml/badge.svg)](https://github.com/BLTs-Ice/cellular/actions/workflows/check.yml)

Linux kernel changes and an experimental modem service for the Intel XMM7480 on A11 iPhones. One process owns the ARI control channel. It publishes modem state and handles mobile data, SMS, cellular calls, VoLTE and Wi-Fi Calling.

**An Intel iPhone 8 Plus kept a call connected from VoLTE to Wi-Fi Calling and back on two networks.** The [field tests](docs/validation.md#returning-to-wi-fi-during-a-call) used two local Rust builds and one provisioned SIM per network. The [original published build](docs/validation.md#native-provider-on-d211) passed LTE data, an outgoing VoLTE call and SMS in both directions on the same phone. Emergency calling is unsupported. Keep a working phone available.

## Recommended

Use [**Phone Suite**](https://github.com/BLTs-Ice/phone-suite) for the Omarchy A interface. It bundles [Phone](https://github.com/BLTs-Ice/phone), [Contacts](https://github.com/BLTs-Ice/contacts), [Messages](https://github.com/BLTs-Ice/messages) and the [Mobile Data](https://github.com/BLTs-Ice/mobile-data) panel. The Phone agent connects calls and SMS to the modem service. The panel reads signal strength and controls the available network features.

The suite and Cellular ship separately. You can build and test this provider without installing the suite. The service runs without any app, and [your own](docs/integration.md#writing-a-phone-app) can use the same interface as Phone.

## Installing the service

The `cellular-intel` package provides a Rust client at `/usr/bin/cellular`
and a disabled `cellular.service` running `/usr/lib/cellular/cellulard`.
Both run without Python on the device. The service keeps persistent state in
`/var/lib/cellular` and the
control socket in `/run/cellular`. See the [integration guide](docs/integration.md)
for provisioning and upgrades from the pre-release package.

On a provisioned iPhone 8 or 8 Plus, a new profile allows up to 4G
and enables VoLTE and Wi-Fi Calling preferences. Mobile data starts off.
This provider needs a working mobile data connection for VoLTE. It can
register over suitable Wi-Fi independently. The carrier must support
the service on the active SIM. Run `cellular ims status` to check the
actual registration. Saved choices, including either feature being
off, survive an upgrade.

The current provider supports the XMM7480. There is also a profile for the
iPhone XR (N841, XMM7560), which has a
[different firmware boot sequence](https://github.com/OrchardLinux/orchard/blob/main/docs/bring-up/n841.md#cellular).
It follows notes from a working start-up on an XR. In its
[first run on a phone](https://github.com/OrchardLinux/packages/pull/97) the
modem started, registered on LTE and sent a text. Mobile data failed, because
this modem does not report the identity on the SIM. The service now reads it
from the card, and LTE data has worked on two phones since, on
[Telstra](https://github.com/OrchardLinux/packages/pull/97#issuecomment-8107881115)
and on [AT&T](https://github.com/BLTs-Ice/cellular/issues/6). It has no calls.

## Getting started

| Start here | Contents |
| --- | --- |
| [Kernel driver](kernel/README.md) | 20 patches, the pinned Linux source tree and replay instructions |
| [Userspace build](#build-and-test-without-a-phone) | One checkout, native build and offline tests |
| [Arch Linux ARM package](#arch-linux-arm-package) | Build and inspect a disabled service for aarch64 |
| [Integration guide](docs/integration.md) | Local device inputs, capabilities, diagnostics and commands |
| [Writing a phone app](docs/integration.md#writing-a-phone-app) | The complete interface for calls, messages, events and status |
| [Validation record](docs/validation.md) | Hardware evidence, field results and open tests |
| [Clean installations](docs/d211-resources.md) | Resource use with and without the XMM7480 driver, before provisioning |
| [LTE field test](docs/d211-live.md) | Signed boot, network registration, data transfer, service memory and CPU |

## What has been tested

The [validation record](docs/validation.md) lists the provider and kernel
for each test. The 3G voice results below predate the Rust port.

| Board | Model | Hardware profile | Evidence |
| --- | --- | --- | --- |
| [D211](devices/d211/modem.json) | iPhone 8 Plus, Intel | 2G, 3G, LTE, baseband PCM and IMS | Signed boot, XMMRPC, LTE data, 3G voice, modem-level SMS and outgoing VoLTE. A local build also switched an active call to Wi-Fi and back. |
| [D201](devices/d201/modem.json) | iPhone 8, Intel | 2G, 3G, LTE, baseband PCM and IMS | Unverified |
| [D221](devices/d221/modem.json) | iPhone X, Intel | 2G, 3G and LTE. No calls until the kernel supports its sound | Unverified |
| [N841](devices/n841/modem.json) | iPhone XR, Intel | 2G, 3G and LTE. No calls | Start, LTE registration, LTE data, SMS in both directions, and data after sleep, all reported by testers. See above |
| [D321](devices/d321/modem.json) | iPhone XS, Intel | 2G, 3G and LTE. No calls | Unverified. Same modem and wiring as the XR |
| [D331](devices/d331/modem.json), [D331P](devices/d331p/modem.json) | iPhone XS Max, Intel | 2G, 3G and LTE. No calls | D331P: start, LTE registration and LTE data on postmarketOS, reported by the contributor. D331 unverified |

The D211 prototype used a different kernel transport. It carried mobile data on 2G, 3G and LTE, sent and received SMS, and handled circuit-switched calls. Incoming and outgoing VoLTE and Wi-Fi calls carried AMR-WB audio in both directions. The dialer provides mute, speaker routing and speaker echo cancellation.

A live Wi-Fi call continued over LTE in both call directions. LTE setup took 559 ms for the outgoing test and 851 ms for the incoming test. These are path setup times. Both listeners reported uninterrupted speech. With only 3G available the call dropped. No 3G voice transfer is implemented.

The service reads the home network from the active SIM. It selects an Internet APN from the system's mobile broadband database and derives the standard IMS domain and Wi-Fi calling gateway separately. See [SIM and network selection](docs/integration.md#sim-and-network-selection) for limitations and local APN overrides. An operator must provision the line for voice service. The earlier calls used one subscription and do not establish compatibility with other networks. The Intel profiles apply only to Intel modems.

### SIM PIN1

Run `cellular sim pin status` with the service running to check the card
before entering anything. If it reports `pin` and you know the current PIN,
use `cellular sim pin unlock` and follow the hidden prompt. To watch the
tray and card state, run `cellular sim events`. Do not guess or
put codes in the command line. See [SIM PIN and tray events](docs/integration.md#sim-pin-and-tray-events)
for the experimental enable, change, disable and PUK1 operations and their test coverage.

### SIM phonebook

With a ready card, `cellular sim contacts capacity` reports the slot counts
and the space available for a name in each phonebook. Use
`cellular sim contacts email-capacity` to count the separate email slots.
Run `cellular sim contacts list` or `cellular sim contacts get SLOT` only
in a private terminal. They print personal data, including linked email addresses
when the card supplies them. Slots start at 1.

The experimental edit commands change the card itself. Check an empty slot
with `cellular sim contacts check SLOT` before adding a name and number.
See the [phonebook contract](docs/integration.md#sim-phonebook) for edit
confirmation, card requirements and how to handle an uncertain outcome.

## Build and test without a phone

Use a fresh Linux checkout with Rust 1.89 or newer, Cargo, a C++23 compiler, GNU Make, Git, curl, OpenSSL, pkg-config, GnuPG with gpgv, binutils, file, tar, gzip and bzip2. Preparation, staging and host checks use the `cellular-dev` helper from this repository. Install the development files for alsa-lib, libpulse, libsystemd, webrtc-audio-processing-1 and opencore-amr. The [CI workflow](.github/workflows/check.yml) lists the Arch Linux packages.

```sh
git clone https://github.com/BLTs-Ice/cellular.git
cd cellular
tools/fetch-sources
JOBS=3 tools/build
tools/check
```

Only the clone and fetch steps require a network. The fetcher includes the nine shared audio files from [Phone](https://github.com/BLTs-Ice/phone/tree/1818ab05ebf744abdb99de4353a35225ff7160f1/voice). It verifies existing downloads on repeat runs. The build checks the [public input hashes](packaging/sources.sha256), the [audio source hashes](packaging/voice.sha256) and the strongSwan release signature. Offline packagers can use `tools/build /path/to/phone/voice /path/to/sources` with matching inputs.

The fetcher gets the strongSwan archive and its detached signature from the [upstream GitHub release](https://github.com/strongswan/strongswan/releases/tag/6.2.0), with [the project download site](https://download.strongswan.org/) as a fallback. The [public release key](packaging/keys/STRONGSWAN-RELEASE-PGP-KEY) is a pinned copy of [the upstream key](https://download.strongswan.org/STRONGSWAN-RELEASE-PGP-KEY). The same file hashes and signing fingerprint apply to both sources.

The fetcher also downloads the crates pinned by [Cargo.lock](Cargo.lock) for the build host. The build and tests use Cargo's frozen mode. Keep the same Cargo cache for all three commands.

The tests use synthetic SIM, network, voice and SMS fixtures. They do not contact a carrier or open a microphone. Run `cellular doctor` after installation for a read-only local report. It omits numbers, SIM data, network names and operator names.

To assemble an image overlay, choose a new staging directory.

```sh
stage=$(mktemp -d)
tools/stage "$stage"
tools/check-stage "$stage"
```

The overlay includes a systemd unit, client and runtime files. It leaves activation off. Read the [integration guide](docs/integration.md) before packaging anything for a device.

## Arch Linux ARM package

Run the following in a clean Git checkout as a regular user on an aarch64 Arch Linux ARM system. Install `base-devel` and the dependencies listed in the [package recipe](packaging/arch/PKGBUILD.in) first.

```sh
tools/fetch-sources
JOBS=4 tools/package
(cd out/packages && sha256sum -c *.sha256)
```

The package tool uses the current commit and the verified source files. It builds with `makepkg`, runs the tests and checks an extracted copy of the final archive. The unsigned `cellular-intel` package and its checksum are in `out/packages/`. You can inspect the package with `pacman -Qip`. No installation, network registration or kernel change occurs.

The target still needs a compatible kernel, matching userspace libraries and its own [private modem inputs](docs/integration.md#local-device-inputs). The service stays disabled until the owner provisions it. Existing experimental installations may already provide the same CLI or unit. Resolve package ownership before installing.

## Architecture

- [Board identification](native/src/board.rs) matches the device-tree compatible string and the PCI address, vendor and device ID. Each [board profile](docs/integration.md#adding-another-board) declares these, the first boot step, the firmware files, the capabilities and the carrier bundle family.
- The [client](native/src/client.rs) and [owner](native/src/daemon.rs) use the existing local control protocol. The owner handles WWAN boot, ARI, registration, packet service, SMS and circuit-switched calls.
- The [IMS service](native/src/service/ims) manages LTE and Wi-Fi registration, renewal, SIP dialogs and call transfer. It talks to the private strongSwan process over VICI and uses the native SIP and audio engines. Only the owner opens the modem control endpoint.
- A board with another modem needs a provider for its own endpoints. Reuse the [Phone protocol](https://github.com/BLTs-Ice/phone/blob/main/docs/modems.md) and publish only the features that provider supports.

## Sources and licensing

The [kernel snapshot](kernel) follows [Linux's own licensing](kernel/COPYING) and each file's SPDX terms. Its complete source and history are on [BLTs-Ice/linux](https://github.com/BLTs-Ice/linux/tree/c9537cdf7b6f835e285d9749a229b1bf6d8911c0).

The service uses the [GNU GPL v3](LICENSE). The strongSwan SIM adapter carries [GPL-2.0-or-later](LICENSE.ike). Shared Phone audio code carries the [MIT license](LICENSE.phone). ARI framing follows the public documentation from [aristoteles](https://github.com/seemoo-lab/aristoteles).

National dialling uses [phonenumbers-rs](https://github.com/MasonLyons/phonenumbers-rs) with [Google libphonenumber](https://github.com/google/libphonenumber) data under the [Apache License 2.0](LICENSE.numbering). Number lookups run locally.

The build fetches [Catcrafts imsd](https://forgejo.catcrafts.net/Catcrafts/imsd) at `c3b7d01d433b5aca7e50cc5468dc11cd5646c44c`, [strongSwan](https://www.strongswan.org/download.html) 6.2.0 and [vo-amrwbenc](https://sourceforge.net/projects/opencore-amr/files/vo-amrwbenc/) 0.1.3. The staging tool installs their license files and notices. Apple firmware, factory calibration, tickets, user records and credentials are excluded.
