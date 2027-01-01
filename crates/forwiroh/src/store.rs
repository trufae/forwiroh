//! One owner per state directory; atomic, owner-only persistence.
use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use ipnet::IpNet;
use iroh::{EndpointAddr, SecretKey};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

const MAX_PEERS: usize = 64;

pub(crate) fn check_policy_schema(version: u32) -> Result<()> {
    anyhow::ensure!(
        version == crate::POLICY_SCHEMA_VERSION,
        crate::CommandError::new(
            crate::ErrorCode::UnsupportedPolicySchema,
            "policy schema is unsupported; use revision-checked policy updates"
        )
    );
    Ok(())
}
pub(crate) fn policy_revision(policy: &Policy) -> Result<String> {
    Ok(format!(
        "p{}:{}",
        crate::POLICY_SCHEMA_VERSION,
        blake3::hash(&serde_json::to_vec(policy)?).to_hex()
    ))
}

#[cfg(test)]
mod policy_contract_tests {
    #[test]
    fn legacy_replacements_fail_closed_on_an_unknown_schema() {
        super::check_policy_schema(crate::POLICY_SCHEMA_VERSION).unwrap();
        let error = super::check_policy_schema(crate::POLICY_SCHEMA_VERSION + 1).unwrap_err();
        assert_eq!(
            error.downcast_ref::<crate::CommandError>().unwrap().code(),
            crate::ErrorCode::UnsupportedPolicySchema
        );
    }
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    /// Paired peers may access any TCP destination unless restrictions are enabled.
    #[serde(default)]
    pub restricted: bool,
    #[serde(default)]
    pub services: BTreeMap<String, String>,
    /// Restricted SOCKS destinations must match a CIDR and port; DNS resolves on the exit.
    #[serde(default)]
    pub socks_networks: Vec<ipnet::IpNet>,
    #[serde(default)]
    pub socks_ports: Vec<u16>,
    #[serde(default)]
    pub reverse_ports: Vec<u16>,
    #[serde(default)]
    pub vpn: Option<VpnPolicy>,
}
impl Policy {
    pub(crate) fn pairing_access(&self) -> String {
        let mut grants = Vec::new();
        if self.restricted {
            grants.extend(
                self.services
                    .iter()
                    .map(|(name, addr)| format!("TCP {name} ({addr})")),
            );
            if !self.socks_networks.is_empty() && !self.socks_ports.is_empty() {
                grants.push(format!(
                    "SOCKS to {} on ports {}",
                    grant_list(&self.socks_networks),
                    grant_list(&self.socks_ports)
                ));
            }
            if !self.reverse_ports.is_empty() {
                grants.push(format!(
                    "Reverse forwards on ports {}",
                    grant_list(&self.reverse_ports)
                ));
            }
        } else {
            grants.push(
                "TCP and SOCKS to any destination\nReverse forwards on any available port".into(),
            );
        }
        if let Some(vpn) = &self.vpn {
            grants.push(format!("VPN routes {}", grant_list(&vpn.routes)));
        } else if !self.restricted {
            grants.push("VPN to any destination".into());
        }
        if grants.is_empty() {
            return "No services granted. Grant access after pairing.".into();
        }
        grants.join("\n")
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.services.len() <= 32
                && self.socks_networks.len() <= 64
                && self.socks_ports.len() <= 64
                && self.reverse_ports.len() <= 32,
            "policy limit exceeded"
        );
        for (name, address) in &self.services {
            crate::pairing::validate_name(name)?;
            let address: std::net::SocketAddr = address
                .parse()
                .context("service destination must be a numeric IP:port")?;
            ensure!(address.port() != 0, "service port must be nonzero");
        }
        ensure!(
            !self.socks_ports.contains(&0) && !self.reverse_ports.contains(&0),
            "permission ports must be nonzero"
        );
        if let Some(vpn) = &self.vpn {
            ensure!(
                !vpn.routes.is_empty() && vpn.routes.len() <= 16,
                "specify 1–16 VPN routes"
            );
            ensure!(
                vpn.peer_ip.is_private()
                    && vpn.local_ip.is_private()
                    && vpn.peer_ip != vpn.local_ip,
                "VPN needs distinct private IPv4 addresses"
            );
            ensure!(
                vpn.tun.len() < 16
                    && vpn
                        .tun
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
                "invalid TUN name"
            );
        }
        Ok(())
    }
}
fn grant_list(entries: &[impl ToString]) -> String {
    entries
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VpnPolicy {
    pub routes: Vec<IpNet>,
    pub local_ip: std::net::Ipv4Addr,
    pub peer_ip: std::net::Ipv4Addr,
    /// Empty selects the rootless socket exit. Nonempty uses a legacy Linux TUN.
    #[serde(default)]
    pub tun: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Peer {
    pub name: String,
    pub device: String,
    pub addr: EndpointAddr,
    #[serde(default)]
    pub policy: Policy,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct State {
    pub version: u8,
    pub name: String,
    pub peers: BTreeMap<String, Peer>,
    /// Last bound IPv4 and IPv6 UDP ports. Zero requests an ephemeral port.
    #[serde(default)]
    pub(crate) udp_ports: [u16; 2],
}
pub struct Store {
    pub state: State,
    pub key: SecretKey,
    path: PathBuf,
    _lock: File,
    learned_ports: bool,
}
fn restricted(path: &Path) -> Result<OpenOptions> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    ensure!(!path.is_symlink(), "refusing symlink");
    Ok(opts)
}
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    if tmp.exists() {
        fs::remove_file(&tmp)?;
    }
    let mut f = restricted(&tmp)?.open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    fs::rename(&tmp, path)?;
    #[cfg(unix)]
    File::open(path.parent().context("missing parent")?)?.sync_all()?;
    Ok(())
}
impl Store {
    /// The external key is supplied by the iOS Keychain and never written to disk.
    pub fn open(path: &Path, name: &str, external_key: Option<[u8; 32]>) -> Result<Self> {
        ensure!(!path.is_symlink(), "state directory must not be a symlink");
        fs::create_dir_all(path)?;
        #[cfg(windows)]
        crate::windows::OwnerSecurity::new()?.apply(path)?;
        let mut lock_options = OpenOptions::new();
        lock_options
            .read(true)
            .write(true)
            .create(true)
            .truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            lock_options.mode(0o600);
        }
        let lock = lock_options.open(path.join("lock"))?;
        lock.try_lock_exclusive()
            .context("state is already in use; use the running daemon")?;
        let key = if let Some(key) = external_key {
            SecretKey::from_bytes(&key)
        } else {
            let key_path = path.join("identity");
            if key_path.exists() {
                ensure!(!key_path.is_symlink(), "identity must not be a symlink");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    ensure!(
                        fs::metadata(&key_path)?.permissions().mode() & 0o077 == 0,
                        "identity permissions must be 0600"
                    );
                }
                let bytes: [u8; 32] = fs::read(&key_path)?
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("invalid identity"))?;
                SecretKey::from_bytes(&bytes)
            } else {
                let mut bytes = [0; 32];
                getrandom::fill(&mut bytes)?;
                let key = SecretKey::from_bytes(&bytes);
                atomic_write(&key_path, &bytes)?;
                key
            }
        };
        let state_path = path.join("peers.json");
        let state = if state_path.exists() {
            serde_json::from_slice(&fs::read(&state_path)?)?
        } else {
            State {
                version: 1,
                name: name.into(),
                peers: BTreeMap::new(),
                udp_ports: [0; 2],
            }
        };
        ensure!(state.version == 1, "unsupported state version");
        ensure!(state.peers.len() <= MAX_PEERS, "peer limit exceeded");
        for peer in state.peers.values() {
            peer.policy.validate()?;
        }
        let store = Self {
            state,
            key,
            path: path.into(),
            _lock: lock,
            learned_ports: false,
        };
        store.save()?;
        Ok(store)
    }
    pub(crate) fn check_peer_capacity(&self, id: &str) -> Result<()> {
        ensure!(
            self.state.peers.len() < MAX_PEERS || self.state.peers.contains_key(id),
            "peer limit reached"
        );
        Ok(())
    }
    /// Only repair a port for a known LAN address on an authenticated path.
    /// Never accumulate candidates or replace discovery and relay information.
    pub(crate) fn remember_lan_port(&mut self, peer: &str, addr: std::net::SocketAddr) {
        use iroh::TransportAddr::Ip;
        use std::net::IpAddr;
        let local = match addr.ip() {
            IpAddr::V4(ip) => ip.is_private() || ip.is_loopback(),
            IpAddr::V6(ip) => ip.is_unique_local() || ip.is_loopback(),
        };
        if !local || addr.port() < 1024 {
            return;
        }
        let Some(peer) = self.state.peers.get_mut(peer) else {
            return;
        };
        let addrs = &mut peer.addr.addrs;
        if addrs.contains(&Ip(addr)) {
            return;
        }
        let previous = addrs.len();
        addrs.retain(|a| !matches!(a, Ip(old) if old.ip() == addr.ip()));
        if addrs.len() != previous {
            addrs.insert(Ip(addr));
            self.learned_ports = true;
        }
    }

    /// Coalesce address changes without fsync on the QUIC processing path.
    pub(crate) fn flush_lan_ports(&self) -> Result<()> {
        if self.learned_ports {
            self.save()?;
        }
        Ok(())
    }

    pub fn save(&self) -> Result<()> {
        atomic_write(
            &self.path.join("peers.json"),
            &serde_json::to_vec_pretty(&self.state)?,
        )
    }
    pub fn update(&mut self, change: impl FnOnce(&mut State)) -> Result<()> {
        let previous = self.state.clone();
        change(&mut self.state);
        if let Err(e) = self.save() {
            self.state = previous;
            return Err(e);
        }
        Ok(())
    }
}
