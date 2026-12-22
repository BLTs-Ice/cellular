# Resource use on the Intel iPhone 8 Plus

On 12 December 2026 we installed two clean Omarchy A images on the same
D211. Both booted, showed the desktop and accepted SSH over USB. The
second image added the [kernel series](https://github.com/OrchardLinux/linux/pull/404)
and the `cellular-xmm7480` package. The modem stayed in the ROM phase.
The service was disabled and had no resident process in either measurement.
These numbers cover installation and driver discovery. A [separate field
test](d211-live.md) measured the service while registered and moving data.

## Results

Memory columns are medians in MiB. CPU is the mean busy percentage across
all six online cores. Each process column lists RSS followed by PSS.

| Image and workload | System used | CPU | QuickShell RSS / PSS | Labwc RSS / PSS | Modem processes |
| --- | ---: | ---: | ---: | ---: | ---: |
| A, idle | 592.55 | 0.39% | 223.09 / 183.87 | 82.02 / 48.30 | 0 |
| B, idle | 612.17 | 0.38% | 215.39 / 181.20 | 70.06 / 42.22 | 0 |
| A, USB transfer | 589.44 | 1.59% | 223.28 / 183.96 | 82.02 / 48.30 | 0 |
| B, USB transfer | 606.44 | 1.80% | 215.39 / 181.20 | 70.06 / 42.22 | 0 |

The B idle window above began after an explicit screen-unlocked check.
Three other B idle windows measured 605.44, 606.16 and 604.38 MiB, with
0.43%, 0.55% and 0.62% CPU. The first covered desktop warm-up. A repeat
of the B USB transfer measured 609.97 MiB and 1.93% CPU. Only one clean
installation per image was sampled. No statistical significance is implied.

* The system figure is `MemTotal - MemAvailable`. The observed difference
  of roughly 12–20 MiB at idle includes changes in kernel allocations,
  filesystem caches and unrelated processes. It cannot be assigned to the
  driver. Process memory is already part of that total.
* The IOSM module reported 114,688 bytes (112 KiB) in `/sys/module/iosm/coresize`.
  This counts the loaded module and excludes allocations such as DMA buffers.
  The installed package occupied 3.41 MiB of storage. The two expanded
  root images differed by 3,571,712 bytes.
* Five separate `cellular doctor` invocations on B took a median 61.75 ms
  of wall time and 60.97 ms of CPU time, with a median peak RSS of 13.63 MiB
  measured by `wait4`. The diagnostic exits after printing its report.
* The battery was full, with USB connected and its status reporting charging.
  The battery interface measures net battery flow. It cannot establish the
  device's total power draw in this setup. No battery-life estimate follows.

## Inputs and checks

| Component | A | B |
| --- | --- | --- |
| Omarchy A | `7005cc0dbaa2` | Same desktop, plus one image package |
| Orchard | `1f4e8f9717db` | Same base with the A11 catalog changes |
| Packages | `6f5e690f8a15` | Same base with a local provider recipe |
| Linux, apple-16k | `b482bfe204a0` | `c9537cdf7b6f` |
| Running kernel notes, SHA-256 prefix | `38201eb71e32ef93` | `6c31459c4a7f22e5` |
| Root block image, SHA-256 prefix | `dfd26a12f387636f` | `19add431ef229ba4` |
| Cellular provider | Absent | `1694beb6619f`, disabled |
| IOSM | Disabled | XMM7480 ROM port, root-only |
| ALSA Baseband | Absent | One capture and one playback stream |

Both builds used Orchard CLI 0.4.13 through the matching checkout's
`bin/orchard build`. Both kernels reported the same release string, so
we compared the SHA-256 of `/sys/kernel/notes` to the notes of each
local kernel. Removing the one extra provider from the installed package
inventory gave the same package names and versions. The desktop package
file hashes and modes also matched. Neither image contained Phone,
Contacts, Messages, the Mobile Data panel or the personalized modem files.

An earlier stock build used an overly restrictive build umask. The desktop
could not read its theme. It was rebuilt with umask 022 and the failed
installation contributed no measurements. Both successful images reported
the same two failed units at first login. The big-core workqueue helper
had mode 0644 and could not execute. The first-boot edge channel change
could not reach its repository. These conditions were left unchanged.

## Repeating the comparison

Start with a disposable Linux installation on a supported test phone.
Keep the display on, Wi-Fi down, the same brightness (2047 of 2047 here)
and the same USB connection. Check the foreground session before starting.
Use a trusted SSH alias that routes exclusively over the USB cable. The
[collector](../native/src/dev/measure.rs) is part of `cellular-dev`, which `tools/build`
creates on an aarch64 host. The cellular package does not install or invoke it.
The figures above came from an earlier Python version of the same collector.
The `sampler` figure describes that version.

```sh
set -o pipefail
scp out/target/release/cellular-dev iphone:/tmp/
timeout -k 3 85 ssh -T iphone 'timeout -k 3 72 /tmp/cellular-dev measure idle 60 5' \
  > idle.jsonl
timeout -k 3 52 ssh -T iphone 'timeout -k 3 42 /tmp/cellular-dev measure usb 30 5' \
  2> usb.jsonl | wc -c
ssh -T iphone 'rm /tmp/cellular-dev'
```

The `idle` command records 13 observations over 60 seconds. The `usb` command
writes 31,457,280 zero bytes through the existing SSH session at 1 MiB/s
and records seven observations over 30 seconds. It exercises SSH and USB
without contacting a carrier. Verify the byte count, stable display state,
Wi-Fi state and power source. We discarded one control run in which the
screen dimmed and then turned off.

Each observation reports system and process memory in KiB and cgroup
`charged` memory in bytes. Missing PSS stays null. The first observation
has no CPU delta. Later observations use aggregate `/proc/stat` ticks
excluding idle and I/O wait for system CPU, and process ticks or cgroup
`cpu.stat` for percentages relative to one core. The `sampler` field includes
the sender thread during a USB transfer. It averaged about 0.21% of one
core at idle. The collector omits process IDs, command lines, addresses,
network names and subscriber information.

For a provisioned run, measure the entire service cgroup, including
short-lived workers. PSS requires sufficient local permissions. Keep idle,
packet transfer and call measurements separate. See the
[validation record](validation.md) for the tested scope.
