# Integrating the XMM7480 provider

## Image layout

Build and stage the provider as described in the [README](../README.md).
Install the staged files through the distribution's package manager. Preserve
the directory layout and ownership. The runtime checks the contents of
`/usr/lib/cellular` against its SHA-256 manifest. Package those files as
root-owned and read-only to other users. Finish stripping and other processing
before calculating the manifest, or disable post-processing for this package.

The target needs IOSM with the XMM7480 ROM port, WWAN links, a matching
device tree, iproute2, kmod, Python, systemd, NetworkManager, curl and the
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
service does not issue tickets, retrieve activation material, unlock a SIM
or write the modem's flash.

Under `/var/lib/cellular/` the expected inputs are as follows.

| Path | Purpose |
| --- | --- |
| `activation-ticket.der` | Normal device activation |
| `firmware/bbcl` and `firmware/bbpc` | Original sealed factory envelopes |
| `firmware/ios/` | Signed modem ticket, images, provisioning and configuration files listed by the [loader](../providers/xmm7480/boot/firmware.py) |
| `default-bundle/` | If available, board-specific signed PRI and global settings with their corresponding property lists |

Keep firmware directories private to root (0700) and private files at 0600.
The modem verifies its firmware. A boot failure is a reason to check the
board, kernel and local provisioning. Do not substitute another device's
files. Use a separate recovery path until the full service has been tested.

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
sudo python3 -IBS /usr/lib/cellular/d211ims/runtime.py --check
```

`IMS available: False` is expected in offline builds and on boards without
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

## Adding another board

Use the [device profiles](../devices) and the [board resolver](../providers/xmm7480/board.py)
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
