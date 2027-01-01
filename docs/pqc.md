# Post-quantum security

Forwiroh prefers the hybrid TLS key exchange
`X25519MLKEM768`. Upgraded peers can negotiate it on direct and relayed
connections. Older peers can connect with classical TLS key exchange.

## Iroh's roadmap

Iroh uses QUIC with TLS 1.3. Classical `X25519` key exchange leaves recorded
traffic exposed to future decryption by a sufficiently capable quantum
computer. `X25519MLKEM768` combines X25519 with ML-KEM-768. A connection that
negotiates the hybrid group protects its traffic as long as one of the two
algorithms holds. The upgrade applies to new handshakes. [Iroh's key exchange
guide](https://www.iroh.computer/blog/iroh-post-quantum-handshakes) · [RFC
10024](https://www.rfc-editor.org/rfc/rfc10024.html)

In its December 3 update, Iroh announced plans to prefer the hybrid group by
default for direct and relay TLS, retain compatibility, and let applications
require a hybrid exchange. At the time, n0's public relays still used classical
key exchange by default on the relay connection. The endpoint-to-endpoint QUIC
connection negotiates its own group inside that connection. [Iroh's December 3
update](https://www.iroh.computer/blog/iroh-the-nsa-and-pqc)

Iroh reported that the hybrid key share adds about 1 KiB to the initial flight,
so the TLS ClientHello spans multiple QUIC packets. Its December update reported
no known practical attack against the deployed algorithms. [Iroh's December 3
update](https://www.iroh.computer/blog/iroh-the-nsa-and-pqc)

Iroh authenticates endpoint IDs with Ed25519 signatures. A future quantum
attacker able to break Ed25519 could actively impersonate a peer on a new
connection. Iroh is evaluating post-quantum identities and has yet to select an
algorithm or migration format. [Iroh's identity
roadmap](https://www.iroh.computer/blog/iroh-the-nsa-and-pqc)

## What Forwiroh changed

- Commit [`6e1112c`](https://github.com/trufae/forwiroh/commit/6e1112c) switched
  Iroh 1.6.0 from `tls-ring` to `tls-aws-lc-rs`. The locked rustls 0.23.48
  provider puts `X25519MLKEM768` first. [Manifest](../crates/forwiroh/Cargo.toml) ·
  [Lockfile](../Cargo.lock) · [rustls group
  order](https://github.com/rustls/rustls/blob/v/0.23.48/rustls/src/crypto/aws_lc_rs/mod.rs)
- Live checks observed `X25519MLKEM768` between upgraded peers over both direct
  and public relay-only connections. A classical-only peer negotiated `X25519`
  in both directions. The public-relay pairing and forwarding smoke test also passed.
- Related pairing hardening verifies the Windows control-pipe owner, invalidates
  approvals after a pairing-policy change, and starts new peers with explicit
  grants only. [Windows pipe](https://github.com/trufae/forwiroh/commit/840b397) ·
  [Approval policy](https://github.com/trufae/forwiroh/commit/a57dee5) ·
  [Restricted pairing default](https://github.com/trufae/forwiroh/commit/23e7df7)

## Iroh and noq 1.7.0

[Iroh 1.7.0](https://github.com/n0-computer/iroh/releases/tag/v1.7.0)
prefers hybrid key exchange by default and offers a ring backend with ML-KEM.
Forwiroh keeps AWS-LC for both the endpoint and its HTTPS connections. A
relay's own TLS negotiation is independent of the encrypted peer connection.
The upgrade leaves Ed25519 identities and existing pairings intact.
See the [transport benchmark](../scripts/transport-bench/README.md) for a
reproducible comparison of the two TLS backends and Apple's optional UDP feature.

The negotiated group comes from noq handshake data. Iroh's
[`key_exchange_group()` helper](https://docs.rs/crate/iroh/1.7.0/source/src/endpoint/connection.rs)
is test-only. Keep the two crate pins aligned until a public accessor can
replace the downcast. A missing group fails closed in strict mode.

## Follow-ups

- [x] Report the negotiated peer key-exchange group in connection status. Add
  CI assertions for hybrid direct and relayed sessions, and for classical fallback.
- [x] Add an opt-in requirement for hybrid peer handshakes before pairing or
  forwarding. Enforcing the requirement on the peer connection lets the relay
  connection keep its own TLS compatibility policy. [Iroh connection
  API](https://github.com/n0-computer/iroh/blob/v1.7.0/iroh/src/endpoint/connection.rs)
- [x] Upgrade to noq 1.7.0 for [noq #892](https://github.com/n0-computer/noq/issues/892).
  A server rejecting a ClientHello split across two QUIC Initial packets can
  now send the close immediately. This matters for larger hybrid key shares.
  The fix runs on the rejecting endpoint, so older peers may still time out.
- [ ] Track Iroh's post-quantum endpoint identity design and review how to
  migrate saved peer identities when upstream publishes a proposal. [Iroh's
  roadmap](https://www.iroh.computer/blog/iroh-the-nsa-and-pqc)

## Require a hybrid peer connection

Start the daemon with `forwiroh serve --require-hybrid` to require
`X25519MLKEM768` before exchanging pairing or forwarding data in either
direction. In Rust, use `Options::default().require_hybrid(true)` with
`Forwiroh::open_with_options`. The requirement applies to the end-to-end peer
connection, including when it uses a relay. Classical-only peers can still
connect to daemons started without the flag.

After upgrading both devices, reconnect and check `forwiroh status`. A peer's
`key_exchange_group` describes the same active connection as its `path`.
It is null when that connection or its negotiated group is unavailable.
