# LTE on an Intel iPhone 8 Plus

On 12 December 2026 a D211 downloaded **2,097,152 bytes over LTE** after a
clean Omarchy A installation. A single run on one SIM established that the
signed modem loader, WWAN control port and packet interface work together.
The service was disabled on installation and stopped after the test.

## Tested software

| Component | Revision |
| --- | --- |
| Installed image | `dev-20261212-195350`, AArch64, apple-16k |
| Linux | [PR 404 at c9537cdf7b6f](https://github.com/OrchardLinux/linux/pull/404), `7.3.0-rc1-orchard-apple-16k` |
| Provider | [e8b6d10d12bf](https://github.com/BLTs-Ice/cellular/commit/e8b6d10d12bfe0497036d36c60f04b3960c63f61), `cellular-xmm7480 0.r1797101529.ge8b6d10d12bf-1` |
| Omarchy A | `0.5.0.r137.gd45e0ab-5`, local image selection including Orchard Qt Quick |
| Qt Quick and WPE WebKit | `1:6.12.1-2` and `1:2.54.4-8` |

The running kernel notes matched the local Orchard build. All 87 package
entries passed the device integrity check and the 43 runtime files matched
their hashes. The desktop apps and Mobile Data panel were absent.

## Signed startup and network test

In the preceding installation, the loader rejected a large read before SIM
registration. A synthetic request for the full main image reproduced the
failure. The revised loader accepts up to 32 MiB for that image, retains
the 8 MiB limit for other files and writes at most 512 KiB per chunk.

1. We restored this phone's private modem files separately from the image
   and started the service for the test. The ROM port gave way to
   `/dev/wwan0xmmrpc0`. The request to enable data took **13.77 s**, including
   modem startup and SIM registration.
2. The first connected sample showed 3G. Five seconds later the modem
   reported LTE. All seven samples during the transfer showed LTE.
3. With Wi-Fi down, the HTTPS client bound to WWAN link 0 on the modem's PCI
   device. It used IPv4, bypassed proxies and returned HTTP 200. The interface
   received 2,194,460 bytes during the request. This counter includes overhead
   and may include background traffic. It cannot determine the carrier's bill.
4. We turned mobile data off, stopped the service and removed the temporary
   activation marker. The runtime port remained present. The WWAN interface
   had only a link-local IPv6 address and no default route.

The client limited the transfer to 64 KiB/s to keep the load steady.
It completed in 32.56 s. The limit prevents a throughput estimate.

## Resource use

The [sampler](../native/src/dev/measure.rs) collected one observation every
five seconds. Screen brightness stayed at 2047, all six cores were online
and Wi-Fi stayed off. Values below are median memory and mean CPU over the
intervals between samples. System CPU uses all six cores. Service CPU uses
one core as the denominator and includes workers in the service cgroup.
Proportional set size (PSS) counts shared pages in proportion to usage.

| Window | Samples | System RAM | System CPU | Service PSS | Service CPU |
| --- | ---: | ---: | ---: | ---: | ---: |
| Service stopped, 60 s | 13 | 605.38 MiB | 0.52% | — | — |
| USB SSH control, 30 MiB in 30 s | 7 | 599.08 MiB | 1.66% | — | — |
| Service started, data off, 15 s | 4 | 686.96 MiB | 2.92% | 26.07 MiB | 0.03% |
| Connected, no test transfer, 60 s | 13 | 654.97 MiB | 0.77% | 26.08 MiB | 0.51% |
| During the LTE download, 30 s | 7 | 658.05 MiB | 0.55% | 26.07 MiB | 0.17% |

The connected window includes the initial change of radio technology.
System RAM rose by 49.59 MiB relative to the stopped window, including the
service, caches, kernel allocations and other processes. The brief startup
window includes transient activity. A single run cannot isolate the cost
of the modem or explain the difference between the CPU averages.
USB supplied power at 100% battery, so battery drain remains unknown.

## Limits

The earlier [two-image comparison](d211-resources.md) used a different set
of desktop packages. All three installations reported a non-executable
big-core helper and a failed offline channel switch. The current run covered
one download and shutdown. It did not exercise 2G or 3G downloads, suspend,
SMS, a microphone, calls or IMS registration. The [validation record](validation.md)
lists call results from the earlier transport separately.
