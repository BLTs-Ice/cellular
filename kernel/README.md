# XMM7480 kernel driver

This directory contains the [20 kernel patches](patches) for the Intel
iPhone 8, 8 Plus and X. The complete kernel is available in
[BLTs-Ice/linux](https://github.com/BLTs-Ice/linux/tree/c9537cdf7b6f835e285d9749a229b1bf6d8911c0).
The [series manifest](series.json) pins the base, each commit, the SHA-256
of each patch and the resulting Git tree. These files stay outside the
installed userspace service.

## Map of the changes

| Patches | Purpose |
| --- | --- |
| 01–03 | XMM7480 bindings, PCI power sequencing and A11 AOP baseband presence |
| 04–08 | IOSM DMA synchronization, DART window, pipe flags, session flow control and sleep handshake |
| 09–11 | Temporary WWAN boot port, error handling and the XMM7480 RAM loader interface |
| 12–17 | Audio bindings, shared MCA clock and full-duplex baseband PCM |
| 18–19 | Intel A11 PCIe wiring and the shared iPhone 8 Plus audio path |
| 20 | IOSM, XFRM and IPv4/IPv6 ESP options for both Orchard arm64 configurations |

The Intel models use PCIe port 2 with a 32 MiB DMA window behind DART 2.
Wi-Fi stays on port 3 and moves to bus 2 behind DART 3. The Qualcomm
variants retain their own PCIe topology. The D21 and D211 share the 8 Plus
audio wiring. D21 still needs its own modem transport.

## Verify the snapshot

Run the first command from the cellular checkout. It validates every patch
without requiring a kernel checkout. The second command also replays the
patches against a local Git repository containing the [base commit](https://github.com/OrchardLinux/linux/commit/b482bfe204a0c080707b697818f3b813d46cdfa3)
and all affected base files.

```sh
tools/check-kernel
tools/check-kernel "$LINUX_REPO"
```

Replay uses a temporary bare repository and index. It reads the base objects
locally and checks the resulting tree against
`673fec0d07b940627b1164bdbad83f4ab23c69ab`. The supplied checkout, branches
and index stay untouched. A partial clone must already have the required
objects.

## Build the pinned driver

Use the [Orchard checkout](https://github.com/OrchardLinux/orchard) and a
case-sensitive filesystem. The example below uses a new Git worktree in an
existing Orchard kernel repository. Choose an unused directory. This downloads
kernel sources and builds the D211 RAM image on the host. It does not boot,
flash or connect to the phone.

```sh
set -eu
trees="$HOME/projects/OrchardLinux/trees"
linux_repo="$trees/linux.git"
kernel_tree="$trees/cs/xmm7480-c9537cdf"
revision=c9537cdf7b6f835e285d9749a229b1bf6d8911c0
git -C "$linux_repo" fetch --no-tags https://github.com/BLTs-Ice/linux.git "$revision"
git -C "$linux_repo" worktree add --detach "$kernel_tree" "$revision"
test "$(git -C "$kernel_tree" rev-parse HEAD)" = "$revision"
cd "$ORCHARD"
bin/orchard build examples/hardware-check --device d211 --kernel "$kernel_tree"
```

An alternative for an offline build is to start with a clean detached
worktree at `b482bfe204a0c080707b697818f3b813d46cdfa3` and apply
`git am "$CELLULAR"/kernel/patches/*.patch` there. Set `CELLULAR` to the
absolute path of this project. Commit IDs may change on replay. Before
building, compare `git rev-parse HEAD^{tree}` with the tree ID above. Use one
method only, since the pinned driver revision already contains every patch.

## Interface and hardware evidence

| Stage | What a successful check establishes |
| --- | --- |
| PCI | `8086:7480` binds to `iosm` at `0000:01:00.0` |
| ROM | `/dev/wwan0xmmboot0` exists for the device's privileged signed loader |
| Runtime | After signed boot, `/dev/wwan0xmmrpc0` carries control traffic and WWAN link 0 carries data |
| Voice | On the 8 Plus, ALSA exposes a separate duplex `Baseband` PCM on MCA3A, two 16-bit slots at 8, 16 or 24 kHz |

On 12 December 2026 a D211 booted the standard hardware-check RAM image
with kernel `7.3.0-rc1-orchard-apple-16k`. The host first timed out waiting
for Linux over USB. Reconnecting the cable exposed the same session. The
kernel notes and the loaded build IDs matched. All three staged module files
matched the phone byte for byte. PCI, the root-only ROM port, the AOP
baseband service, the Wi-Fi endpoint, XFRM statistics and both closed PCM
directions were present.

The RAM test stopped at the ROM port. A [clean installation on the same
D211](../docs/d211-live.md) later verified signed boot, the XMMRPC port,
SIM registration and a 2 MiB HTTPS transfer over LTE with this series.
Voice quality and SMS still need testing on this transport. See the
[service integration guide](../docs/integration.md) for the private inputs
and the [validation record](../docs/validation.md) for the earlier prototype.

The [kernel license](COPYING) and the individual files' SPDX notices apply
to this series. See [GPL-2.0](LICENSES/preferred/GPL-2.0),
[Linux-syscall-note](LICENSES/exceptions/Linux-syscall-note),
[BSD-2-Clause](LICENSES/preferred/BSD-2-Clause) and
[MIT](LICENSES/preferred/MIT).
