# Test circuit-switched audio on an iPhone XR

This [experimental kernel patch](a12-baseband-pcm.patch) connects the
modem to the existing ALSA `Baseband` PCM for 2G and 3G calls. It is separate
from the [archived kernel series](../../README.md). Installing Cellular
alone leaves the device tree unchanged.

## Build the XR device tree

Use a case-sensitive filesystem, an [Orchard build setup](https://github.com/OrchardLinux/orchard/blob/bf6fc7db433e9f05973a9455425b5f0a9308d5ba/docs/tooling.md)
and a fresh checkout of [Orchard Linux](https://github.com/OrchardLinux/linux/commit/2348f4003bd6a3d80d5457573fd1dd8c7cb46113).
From the root of this Cellular branch, set `kernel` to that checkout.
The test build used Orchard CLI 0.4.69 and Orchard recipes at
`bf6fc7db433e9f05973a9455425b5f0a9308d5ba`.

```sh
set -eu
kernel=/absolute/path/to/linux
patch="$PWD/kernel/testing/n841/a12-baseband-pcm.patch"
test "$(git -C "$kernel" rev-parse HEAD)" = 2348f4003bd6a3d80d5457573fd1dd8c7cb46113
test -z "$(git -C "$kernel" status --porcelain)"
git -C "$kernel" apply --check --whitespace=error-all "$patch"
git -C "$kernel" apply "$patch"
orchard build "$kernel" --device n841 --kernel "$kernel" --json
```

The platform archive named by `output` contains
`usr/lib/modules/7.4.0-orchard-apple-16k/dtb/t8020-n841.dtb`.
Use the XR file only. With the matching kernel and modules, make a
[separate boot entry](https://github.com/OrchardLinux/orchard/blob/bf6fc7db433e9f05973a9455425b5f0a9308d5ba/docs/boot-contract.md#entries)
from the working one. Keep its kernel, initrd and options. Give the test
entry a distinct ID outside the default pattern, for example `xr-pcm`.
Put the new DTB in its own directory and point the test entry's
`devicetree` at that file. Keep the original DTB and default entry intact.
Check the selection with `orchard launch --device n841 --list`. Select
the test entry for one boot. Return to the original entry if sound fails.

## Check a call

1. Run `cellular doctor` on the XR. Look for `board` equal to `apple,n841`
   and `duplex_baseband_pcm` equal to `true`. Check that normal playback
   and the microphone still work.
2. Where the carrier still provides 2G or 3G voice, place an ordinary
   non-emergency call to a willing tester. During the connected call,
   run `cellular status`. Look for `call` equal to `active`, `rat` equal to
   `2G` or `3G`, and a modem `call_id` from 0 to 255. ID 256 means IMS.
   VoLTE and Wi-Fi Calling use a separate media path.
3. Take turns speaking. Check whether each person can hear the other
   clearly, then hang up and check normal playback again. If possible,
   try an incoming call too.

Report the kernel revision, duplex result, radio type, call direction
and what each person heard. Please omit phone numbers, device identifiers
and raw logs. If only LTE or Wi-Fi is available, the duplex result is still
useful. A real two-way 2G or 3G call remains the acceptance test.

## Wiring

The Apple device trees for N841, D321, D331 and D331p (22H374) route
`mca3a` through `i2sR aud6 pin2`. D211 (20H392) uses pin 3. The A12
phones share the same audio include and SmartIO endpoints 0x34 and 0x35.
The [existing driver](https://github.com/OrchardLinux/linux/blob/2348f4003bd6a3d80d5457573fd1dd8c7cb46113/sound/soc/apple/t8020-speakers.c#L483-L562)
takes both clocks from the modem. The patch uses two 16-bit slots and
retains the speaker and microphone routes. The current voice path handles
8, 16 and 24 kHz. Apple also lists 32 kHz on A12, which remains untested
and unsupported here.
