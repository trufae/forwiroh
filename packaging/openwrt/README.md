# OpenWrt package

`packaging/openwrt/forwiroh` is an OpenWrt package for the `forwiroh` CLI and
daemon. It installs:

- `/usr/bin/forwiroh`
- `/etc/init.d/forwiroh`, a procd service running `forwiroh serve`
- `/etc/config/forwiroh`, UCI options for the service (disabled by default)

It also pulls in `kmod-tun` for the legacy kernel TUN VPN backend/client.
Ordinary TCP forwards, reverse forwards, SOCKS5 and the rootless VPN exit
need no TUN device.

## Requirements

A current OpenWrt tree (main/snapshot) using the in-tree Rust toolchain
(`include/rust-package.mk`, `CONFIG_USE_RUST_TOOLCHAIN`). Forwiroh needs Rust
1.95 or newer. Older trees whose Rust comes from the packages feed are not
supported.

## Build

From the OpenWrt build root, add this directory as a local feed:

```sh
echo "src-link forwiroh /path/to/forwiroh/packaging/openwrt" >> feeds.conf
./scripts/feeds update forwiroh
./scripts/feeds install forwiroh
make menuconfig   # Network -> VPN -> forwiroh
make package/forwiroh/download package/forwiroh/compile V=s
```

The download step fetches the release tag archive and generates a vendored
crate tarball (`forwiroh-<version>-vendor.tar.zst`), so the build itself runs
offline.

## Configure and run

```sh
uci set forwiroh.main.name='router'
uci set forwiroh.main.enabled='1'
uci commit forwiroh
service forwiroh start
logread -e forwiroh
```

Options in `/etc/config/forwiroh`:

| Option | Default | Meaning |
| --- | --- | --- |
| `enabled` | `0` | Start the daemon. |
| `name` | `openwrt` | Name advertised to peers during pairing. |
| `relay_only` | `0` | Pass `--relay-only`. |
| `require_hybrid` | `0` | Pass `--require-hybrid`. |
| `state` | unset | Pass `--state DIR`; also pass it to every CLI command. |

The daemon runs as root with `HOME=/root`, so state lives in
`/root/.local/state/forwiroh`, and plain CLI commands in an SSH session
(`forwiroh pair`, `forwiroh status`, `forwiroh allow ...`) talk to it without
extra flags. That directory is kept across sysupgrade.

## Updating to a new release

Bump `PKG_VERSION`, set `PKG_VENDOR_HASH` to the SHA-256 of
`https://codeload.github.com/trufae/forwiroh/tar.gz/v<version>`, run
`make package/forwiroh/download`, then set `PKG_HASH` to the hash of the
generated `dl/forwiroh-<version>-vendor.tar.zst` (or run
`make package/forwiroh/check FIXUP=1`).
