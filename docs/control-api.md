# Control API compatibility

## Versions and capability discovery

`{"op":"api_info"}` returns `control_api_version`, `c_abi_version`, the separate
application `version`, accepted canonical `commands`, static `aliases`, available
`backends`, `features`, `policy_schema_version` and `max_packet_size`. Rust uses `api_info()` and Swift uses
`apiInfo()`. C clients use the existing command entry point. C header version
macros describe the headers, while this response describes the running core.

Control API v1 accepts all its shipped names and aliases for its entire lifetime.
`stop` is state-dependent and advertised through the `legacy_stop` feature rather
than a static alias target. Removing an alias, renaming a required field or
changing its meaning requires a new control API major and an explicit v1 adapter.
Additive commands, optional response fields, capabilities and error codes are
compatible within v1. Clients tolerate unknown response fields and codes; request
and policy validation remain strict. A framing version is not a control version.

Check the backend list as well as the command list: the socket cannot expose
host packet I/O, while C/Rust providers advertise `vpn_packet`; Linux additionally
advertises `vpn_tun`. Unknown capabilities mean unsupported, not permission to
guess. Older cores may reject `api_info`; clients must explicitly fall back to
their documented legacy subset or report an unsupported core. Do not infer
capabilities from the application version string.

The C ABI is v1: existing function signatures, ownership and return conventions
remain fixed. New functions can be added. An incompatible ABI needs distinct
symbols or a new library ABI; replacing an existing signature is not allowed.
`Tests/compat/README.md` describes the frozen consumers and required CI checks.
The canonical C declarations live in `crates/forwiroh/include/forwiroh.h`; iOS
includes that file and packaged SDKs copy it.

## Resource identifiers

Tunnel creation keeps its legacy `id` and also returns `tunnel_id`. VPN creation
keeps `id` as the packet session identifier and adds `session_id` plus the separate
`tunnel_id`. Status tunnel entries keep `id` as the tunnel identifier, add its
`tunnel_id` alias and include optional `session_id` for VPNs. These identities must
not be conflated: packet I/O and VPN statistics address a session, while status
and tunnel operations address a tunnel. IDs are opaque strings; do not parse them.

Rust's supported facade returns `TunnelId`/`VpnSessionId` and typed `VpnSession`.
Swift exposes `TunnelID`, `VPNSessionID`, `Tunnel.tunnelID`, `VPNSession.sessionID`
and optional `VPNSession.tunnelID` (nil for older cores). Existing Swift string
methods remain available; typed overloads prevent passing one kind to the other.
The generic `stop` compatibility operation is resolved by the core and accepts
either legacy ID form. Kind-specific stops still reject mismatches. The CLI and
Swift generic helper use that v1 operation rather than guessing from a snapshot.

The top-level `status.require_hybrid` boolean reports the active peer policy.
With the C ABI, pass `FORWIROH_REQUIRE_HYBRID` to
`forwiroh_open_with_flags` or `forwiroh_open_desktop_with_flags` to require
X25519MLKEM768. The original functions use flags zero, allowing classical
fallback. Unknown flags fail at open. Older cores can omit the status field.

Each peer in `status` can include `key_exchange_group`, the TLS group negotiated
on the active connection shown by `path`. It is null for disconnected peers or
when the group is unavailable. Cores advertising `peer_timings` also report
`handshake_us` and `rtt_us` in microseconds. The former measures the local
connect or accept call, including outbound address lookup and excluding
the dial queue and user approval. It stays fixed until reconnection. The
latter is the smoothed RTT estimate for the selected QUIC path. A path
transition can leave both `path` and `rtt_us` null. Disconnected peers have
null timings. Older cores can omit these fields.

## Error responses

The local control socket and C ABI use the same JSON response envelope. A success
contains `data`, which can be an object, array, scalar or null:

```json
{"data": null}
```

A failure contains the existing human-readable `error` string and an additional
machine-readable `error_code`:

```json
{"error": "tunnel example is forward, expected socks", "error_code": "wrong_tunnel_kind"}
```

| Code | Meaning |
| --- | --- |
| `invalid_command` | The request is invalid JSON, has an unknown operation, or fails command field validation. |
| `wrong_tunnel_kind` | A stop request names a live tunnel or VPN session of another kind. The resource remains active. |
| `unsupported_backend` | The requested backend is unavailable on this host, such as a Linux TUN client on macOS. |
| `core_stopped` | The core is shutting down or has stopped. |
| `invalid_packet` | The packet buffer or IP header is invalid. |
| `buffer_too_small` | A receive buffer is smaller than the published capacity; no packet was consumed. |
| `session_not_found` | The packet session no longer exists. |
| `policy_conflict` | The policy changed since the supplied revision. Refresh before retrying. |
| `unsupported_policy_schema` | A legacy full-policy replacement cannot represent the running policy schema. |
| `operation_failed` | Another operation failure, including I/O, peer lookup, policy or pairing errors. |

Codes come from typed errors rather than matching message text. Messages retain
their existing behavior and may change independently of their code. Invalid
framing, truncated connections and read timeouts can still close the control
connection before a command response is possible.

Existing clients can continue reading only `error`. New clients should accept
responses without `error_code` from older cores and preserve unknown future codes.
An unrecognized code is still a failure when `error` is present. Success envelopes
do not include an error code. These command codes are separate from the existing
peer-to-peer rejection protocol.

The Swift SDK exposes the optional code as `ForwirohError.code`; its existing
`message` and localized description remain available. Local validation errors and
older cores can have a nil code. Closing the SDK produces `core_stopped` on later
calls. Swift preserves unknown code strings for forward compatibility.
Error equality remains message-based for compatibility; compare `code` explicitly
when branching on the failure category.

Rust callers can inspect `CommandError` through `anyhow::Error::downcast_ref` and
read its `code()`. `ErrorCode` is non-exhaustive so callers can handle future
categories. Socket and FFI responses are formatted by `control::response`.

The C packet API requires `FORWIROH_MAX_PACKET_SIZE` (65535) receive bytes,
independently of the VPN MTU. `forwiroh_max_packet_size()` reports that capacity.
Legacy packet functions retain their integer returns. Their `_ex` equivalents
also return owned error JSON through an optional `char **error`; success and
closed-session EOF clear that pointer. Free non-null errors with `string_free`.
Use one reader per packet session. A too-small buffer never consumes a packet.

The shared requests in
`crates/forwiroh/tests/fixtures/control-errors.json` run through both the FFI
regressions and the daemon smoke test. They cover canonical names, compatibility
aliases, malformed JSON, field validation and unavailable backends.

## Successful responses and policy evolution

`crates/forwiroh/tests/fixtures/control-success.json` is shared by Rust and Swift. It freezes
legacy and current status, invitation, pending pairing, VPN and event shapes.
Optional additions and unknown event names are accepted. Missing legacy policy
lists default to empty and `restricted` defaults to false, preserving v1 behavior.
Owned Rust and Swift policy models retain unknown fields, including nested VPN
fields, when decoded and re-encoded. They do not grant those unknown permissions.

New editors use `peer_policy_get` to obtain `policy`, an opaque `revision`, and
`policy_schema_version`. Send `peer_policy_update` with `peer`, `expected_revision`
and a `patch` object containing only the top-level fields being changed. Each
named field is replaced in full; for example, `services` replaces the whole
service map, while an omitted `vpn` is preserved and `vpn: null` removes it.
Unknown request fields are rejected. Revision comparison and persistence occur
under the same state lock. A stale revision returns `policy_conflict` without a
write; fetch again and reconcile the intended change. An empty or unchanged patch
does not disconnect the peer. Revisions are content tags, not counters: returning
to the same policy can return the same tag. Do not parse them.

The v1 `peer_policy` and `pairing_policy` operations retain schema-1 full
replacement semantics. Policy fields and their defaults are frozen by fixtures.
Without a `pairing_policy` override, newly paired peers start with an empty
restricted policy. `peer_pending` includes an optional `access` summary that
clients can display during approval.
Adding a permission or changing its default requires an explicit policy-schema
review and version change, including nested VPN permissions. The legacy setter
guards reject a newer schema with `unsupported_policy_schema` until a deliberate
adapter is provided. Future policy changes must also define safe behavior for
old persisted state. Never silently reset newly introduced permissions through
an older client's full-policy replacement.
