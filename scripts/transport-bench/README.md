# Iroh loopback comparison

Run `python3 scripts/transport-bench/run.py` from the repository root with
Python 3.11+ and the pinned Rust toolchain. The script builds a separate
project under `target/transport-bench` using the workspace's Iroh and noq
versions and a copy of Cargo.lock. Building outside the application avoids
Cargo combining the two TLS providers. For first-build timing, pass
`--isolate-builds` on a fresh checkout with dependencies already downloaded.
The default shares intermediate build products across cases.

Each run discards a warm-up, checks X25519MLKEM768 at both ends of 30 fresh
client connections and measures six 16 MiB QUIC stream transfers. Setup ends
when both sides complete the handshake. The table shows one arm64 macOS run
with Rust 1.100.1, Iroh and noq 1.7.0 and the size-optimized release profile.

| Iroh features | Executable bytes | Setup median | Setup p95 | Median MiB/s |
| --- | ---: | ---: | ---: | ---: |
| tls-aws-lc-rs | 4,343,296 | 1.26 ms | 1.46 ms | 101.9 |
| tls-ring-ml-kem | 3,902,576 | 1.71 ms | 2.96 ms | 98.9 |
| tls-aws-lc-rs + fast-apple-datapath | 4,359,872 | 1.25 ms | 1.46 ms | 101.9 |

The smaller ring executable traded size for slower setup in this sample.
The Apple flag alone showed no throughput gain. In noq-udp 1.7.0 the
[private UDP APIs](https://docs.rs/crate/noq-udp/1.7.0/source/src/unix.rs)
also require explicit runtime activation. This comparison only enables the
Cargo feature. Keep AWS-LC and the standard socket path in shipped builds.

These measurements cover the benchmark executable and loopback transport.
Measure on a device before drawing conclusions about APK size, battery use,
wireless latency or VPN throughput.
