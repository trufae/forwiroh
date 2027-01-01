use crate::{
    Options,
    control::{CommandError, ErrorCode},
    pairing::{self, Invitation},
    store::{Peer, Policy, Store},
    wire::{self, SETUP_TIMEOUT},
};
use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
use iroh::{
    Endpoint, EndpointAddr, EndpointId,
    endpoint::{Connection, QuicTransportConfig, RecvStream, SendStream, presets},
};
use noq::{crypto::rustls::HandshakeData, rustls::NamedGroup};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fmt,
    io::ErrorKind,
    net::SocketAddr,
    path::Path,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError, broadcast, oneshot},
    task::JoinSet,
    time::{Instant, timeout, timeout_at},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

pub const MAX_TUNNELS: usize = 64;
const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const PRE_AUTH_TIMEOUT: Duration = Duration::from_secs(5);
const PAIRING_POLICY_CHANGED: &str = "pairing policy changed. Create a new invitation";
const STREAMS_PER_DIRECTION: usize = 64;
const STREAMS_PER_PEER: usize = 32;
pub(crate) type Streams = (SendStream, RecvStream);
#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    Pair {
        id: String,
        secret: String,
        name: String,
        device: String,
        addr: EndpointAddr,
    },
    Services,
    Tcp {
        service: String,
    },
    Socks {
        host: String,
        port: u16,
    },
    Reverse {
        port: u16,
        id: String,
    },
    ReverseConnect {
        id: String,
    },
    Vpn {
        routes: Vec<ipnet::IpNet>,
        session: String,
    },
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Reply {
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error_code: Option<RejectionCode>,
    pub data: Value,
}
impl Reply {
    pub fn ok(data: Value) -> Self {
        Self {
            error: None,
            error_code: None,
            data,
        }
    }
    fn rejected(error: &anyhow::Error) -> Self {
        Self {
            error: Some(error.to_string().chars().take(512).collect()),
            error_code: error.downcast_ref::<Rejection>().and_then(|e| e.code),
            data: Value::Null,
        }
    }
    pub fn check(self) -> Result<Value> {
        if let Some(message) = self.error {
            let code = self.error_code.or(match message.as_str() {
                "peer not paired" => Some(RejectionCode::PeerNotPaired),
                "service not authorized" => Some(RejectionCode::ServiceNotAuthorized),
                _ => None,
            });
            return Err(Rejection { code, message }.into());
        }
        Ok(self.data)
    }
}
#[derive(Debug)]
struct PeerDialError(anyhow::Error);
impl std::fmt::Display for PeerDialError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, formatter)
    }
}
impl std::error::Error for PeerDialError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum RejectionCode {
    PeerNotPaired,
    ServiceNotAuthorized,
    RemoteTcp,
    #[serde(other)]
    Other,
}
#[derive(Debug)]
struct Rejection {
    code: Option<RejectionCode>,
    message: String,
}
impl Rejection {
    fn new(code: RejectionCode, error: impl fmt::Display) -> Self {
        Self {
            code: Some(code),
            message: error.to_string(),
        }
    }
    fn stage(&self, fallback: &'static str) -> &'static str {
        match self.code {
            Some(RejectionCode::PeerNotPaired) => "peer_not_paired",
            Some(RejectionCode::ServiceNotAuthorized) => "service_not_authorized",
            Some(RejectionCode::RemoteTcp) => "remote_tcp",
            _ => fallback,
        }
    }
}
impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for Rejection {}
struct PairAttempt<'a>(&'a Mutex<Option<CancellationToken>>);
impl Drop for PairAttempt<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap().take();
    }
}
struct PairConnection(Connection);
impl Drop for PairConnection {
    fn drop(&mut self) {
        self.0.close(0u32.into(), b"pairing finished");
    }
}
struct PairingApprovals {
    policy: Arc<Policy>,
    pending: HashMap<String, Pending>,
}
impl Default for PairingApprovals {
    fn default() -> Self {
        Self {
            policy: Arc::new(Policy {
                restricted: true,
                ..Policy::default()
            }),
            pending: HashMap::new(),
        }
    }
}
struct PendingGuard<'a>(&'a Mutex<PairingApprovals>, String);
impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap().pending.remove(&self.1);
    }
}
enum PairingDecision {
    Approved,
    Rejected,
    PolicyChanged,
}
struct Pending {
    peer: Peer,
    answer: oneshot::Sender<PairingDecision>,
}
struct PairProposal {
    id: String,
    expires: u64,
    name: String,
    device: String,
    addr: EndpointAddr,
}
#[derive(Clone)]
pub(crate) struct Tunnel {
    pub peer: String,
    pub kind: String,
    pub detail: String,
    pub cancel: CancellationToken,
    failure: Option<Value>,
}
#[derive(Clone)]
struct ReverseTarget {
    peer: String,
    target: SocketAddr,
    cancel: CancellationToken,
}
pub(crate) struct StreamPermit {
    _peer: OwnedSemaphorePermit,
    _total: OwnedSemaphorePermit,
}
struct StreamBudget {
    total: Arc<Semaphore>,
    peers: Mutex<HashMap<EndpointId, Weak<Semaphore>>>,
}
impl Default for StreamBudget {
    fn default() -> Self {
        Self {
            total: Arc::new(Semaphore::new(STREAMS_PER_DIRECTION)),
            peers: Mutex::default(),
        }
    }
}
impl StreamBudget {
    fn peer_limit(&self, id: EndpointId) -> Arc<Semaphore> {
        let mut peers = self.peers.lock().unwrap();
        if let Some(limit) = peers.get(&id).and_then(Weak::upgrade) {
            return limit;
        }
        peers.retain(|_, limit| limit.strong_count() > 0);
        let limit = Arc::new(Semaphore::new(STREAMS_PER_PEER));
        peers.insert(id, Arc::downgrade(&limit));
        limit
    }

    fn try_acquire(&self, id: EndpointId) -> Result<StreamPermit, TryAcquireError> {
        Ok(StreamPermit {
            _peer: self.peer_limit(id).try_acquire_owned()?,
            _total: self.total.clone().try_acquire_owned()?,
        })
    }

    async fn acquire(&self, id: EndpointId) -> Result<StreamPermit> {
        timeout(SETUP_TIMEOUT, async {
            // Wait for this peer first so a peer at its limit cannot reserve global capacity.
            Ok(StreamPermit {
                _peer: self.peer_limit(id).acquire_owned().await?,
                _total: self.total.clone().acquire_owned().await?,
            })
        })
        .await
        .context("timed out waiting for an outgoing stream slot")?
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TransportMode {
    Automatic,
    LocalOnly,
    RelayOnly,
}
struct ActiveConnection {
    conn: Connection,
    handshake_us: u64,
    key_exchange_group: Option<String>,
}

pub struct Node {
    pub endpoint: Endpoint,
    require_hybrid: bool,
    pub(crate) store: Mutex<Store>,
    invitations: Mutex<HashMap<String, Invitation>>,
    pairing: Mutex<Option<CancellationToken>>,
    pairing_approvals: Mutex<PairingApprovals>,
    connections: Mutex<HashMap<String, Vec<ActiveConnection>>>,
    dialing: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pub(crate) tunnels: Mutex<HashMap<String, Tunnel>>,
    reverse: Mutex<HashMap<String, ReverseTarget>>,
    pub(crate) vpn: Mutex<HashMap<String, crate::vpn::PacketSession>>,
    pub(crate) cancel: CancellationToken,
    pub(crate) tasks: TaskTracker,
    events: broadcast::Sender<Value>,
    // Iroh only exposes the authenticated peer ID after the handshake.
    handshake_limit: Arc<Semaphore>,
    unpaired_limit: Semaphore,
    connection_limit: Arc<Semaphore>,
    incoming_streams: StreamBudget,
    outgoing_streams: StreamBudget,
}
impl Node {
    /// Open a command-line process without an Android Java Application context.
    /// Android uses Iroh's public DNS fallbacks instead of its JNI system reader.
    pub async fn open_cli(path: &Path, name: &str, mode: TransportMode) -> Result<Arc<Self>> {
        Self::open_cli_with_options(path, name, Options::default().transport(mode)).await
    }

    pub async fn open_cli_with_options(
        path: &Path,
        name: &str,
        options: Options,
    ) -> Result<Arc<Self>> {
        #[cfg(target_os = "android")]
        let dns = Some(iroh::dns::DnsResolver::builder().build());
        #[cfg(not(target_os = "android"))]
        let dns = None;
        Self::open_with_dns(path, name, options, dns).await
    }

    pub async fn open(
        path: &Path,
        name: &str,
        key: Option<[u8; 32]>,
        mode: TransportMode,
    ) -> Result<Arc<Self>> {
        Self::open_with_dns(
            path,
            name,
            Options {
                transport: mode,
                identity: key,
                ..Options::default()
            },
            None,
        )
        .await
    }

    pub(crate) async fn open_with_dns(
        path: &Path,
        name: &str,
        options: Options,
        dns: Option<iroh::dns::DnsResolver>,
    ) -> Result<Arc<Self>> {
        pairing::validate_name(name)?;
        let mut store = Store::open(path, name, options.identity)?;
        let cfg = QuicTransportConfig::builder()
            .max_concurrent_bidi_streams(64u32.into())
            .max_concurrent_uni_streams(0u32.into())
            .stream_receive_window(256_000u32.into())
            .receive_window(
                (if cfg!(target_os = "ios") {
                    1_000_000u32
                } else {
                    4_000_000u32
                })
                .into(),
            )
            .max_idle_timeout(Some(Duration::from_secs(60).try_into()?))
            .keep_alive_interval(Duration::from_secs(20))
            .datagram_receive_buffer_size(Some(256 * 1024))
            .datagram_send_buffer_size(256 * 1024)
            .build();
        // A paired peer already knows our socket addresses. Reusing the ports lets
        // Iroh try them immediately alongside discovery and relay paths after restart.
        let builder = |[v4, v6]: [u16; 2]| -> Result<_> {
            let mut builder = match options.transport {
                TransportMode::LocalOnly => Endpoint::builder(presets::Minimal)
                    .clear_ip_transports()
                    .bind_addr((std::net::Ipv4Addr::LOCALHOST, v4))?,
                TransportMode::RelayOnly => Endpoint::builder(presets::N0).clear_ip_transports(),
                TransportMode::Automatic => {
                    let mut b = Endpoint::builder(presets::N0);
                    if v4 != 0 {
                        b = b.bind_addr((std::net::Ipv4Addr::UNSPECIFIED, v4))?;
                    }
                    if v6 != 0 {
                        b = b.bind_addr((std::net::Ipv6Addr::UNSPECIFIED, v6))?;
                    }
                    b
                }
            };
            if let Some(dns) = dns.clone() {
                builder = builder.dns_resolver(dns);
            }
            Ok(builder
                .crypto_provider(Arc::new(crate::peer_crypto_provider()))
                .secret_key(store.key.clone())
                .alpns(vec![wire::ALPN.to_vec()])
                .transport_config(cfg.clone()))
        };
        let ports = store
            .state
            .udp_ports
            .map(|port| if port >= 1024 { port } else { 0 });
        let endpoint = match builder(ports)?.bind().await {
            Err(iroh::endpoint::BindError::Sockets { .. })
                if ports != [0; 2] && options.transport != TransportMode::RelayOnly =>
            {
                // A port may have been taken, or IPv6 may no longer be available.
                builder([0; 2])?.bind().await?
            }
            result => result?,
        };
        let mut bound = store.state.udp_ports;
        for addr in endpoint.bound_sockets() {
            bound[usize::from(addr.is_ipv6())] = addr.port();
        }
        if bound != store.state.udp_ports {
            store.update(|state| state.udp_ports = bound)?;
        }
        // Address enumeration happens asynchronously after bind.
        use iroh::Watcher;
        let mut addresses = endpoint.watch_addr().stream();
        timeout(SETUP_TIMEOUT, async {
            while let Some(addr) = addresses.next().await {
                if !addr.addrs.is_empty() {
                    return;
                }
            }
        })
        .await
        .context("endpoint has no usable addresses")?;
        let (events, _) = broadcast::channel(128);
        let node = Arc::new(Self {
            endpoint,
            require_hybrid: options.require_hybrid,
            store: Mutex::new(store),
            invitations: Mutex::default(),
            pairing: Mutex::default(),
            pairing_approvals: Mutex::default(),
            connections: Mutex::default(),
            dialing: Mutex::default(),
            tunnels: Mutex::default(),
            reverse: Mutex::default(),
            vpn: Mutex::default(),
            cancel: CancellationToken::new(),
            tasks: TaskTracker::new(),
            events,
            handshake_limit: Arc::new(Semaphore::new(8)),
            unpaired_limit: Semaphore::new(4),
            connection_limit: Arc::new(Semaphore::new(if cfg!(target_os = "ios") {
                8
            } else {
                32
            })),
            incoming_streams: StreamBudget::default(),
            outgoing_streams: StreamBudget::default(),
        });
        let n = node.clone();
        node.tasks.spawn(async move {
            n.accept_loop().await;
        });
        Ok(node)
    }
    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.events.subscribe()
    }
    pub(crate) fn emit(&self, event: Value) {
        let _ = self.events.send(event);
    }
    pub fn snapshot(&self) -> Value {
        let sessions = self.vpn_tunnel_sessions();
        let store = self.store.lock().unwrap();
        let connections = self.connections.lock().unwrap();
        let peers: Vec<Value> = store.state.peers.iter().map(|(id, p)| {
            let active = connections.get(id).and_then(|v| v.iter().rev().find(|c| c.conn.close_reason().is_none()));
            let path = active.and_then(|c| selected_path(&c.conn));
            json!({"id":id,"name":p.name,"device":p.device,"policy":p.policy,"connected":active.is_some(),
                "path":path.map(|(kind, _)| kind),
                "rtt_us":path.map(|(_, rtt)| rtt.as_micros()),
                "handshake_us":active.map(|c| c.handshake_us),
                "key_exchange_group":active.and_then(|c| c.key_exchange_group.as_deref()),
                "policy_revision":crate::store::policy_revision(&p.policy).ok()})
        }).collect();
        let tunnels: Vec<Value> = self
            .tunnels
            .lock()
            .unwrap()
            .iter()
            .map(|(id, t)| json!({"id":id,"tunnel_id":id,"session_id":sessions.get(id),"peer":t.peer,"kind":t.kind,"detail":t.detail}))
            .collect();
        json!({"id":self.endpoint.id().to_string(),"name":store.state.name,"version":crate::VERSION,"require_hybrid":self.require_hybrid,"peers":peers,"tunnels":tunnels})
    }
    pub fn invitation(&self) -> Result<Invitation> {
        let invite = Invitation::new(
            self.endpoint.addr(),
            self.store.lock().unwrap().state.name.clone(),
        )?;
        let mut invites = self.invitations.lock().unwrap();
        invites.retain(|_, i| i.expires > pairing::now());
        ensure!(
            invites.len() < 8,
            "too many active invitations; revoke one first"
        );
        invites.insert(invite.id.clone(), invite.clone());
        Ok(invite)
    }
    /// Set permissions for newly paired peers before creating/redeeming invites.
    /// Changing the policy cancels requests awaiting approval.
    /// Existing peers retain their policy. This setting lasts until shutdown.
    pub fn set_pairing_policy(&self, policy: Policy) -> Result<()> {
        crate::store::check_policy_schema(1)?;
        policy.validate()?;
        let mut approvals = self.pairing_approvals.lock().unwrap();
        if *approvals.policy != policy {
            approvals.policy = Arc::new(policy);
            for (_, request) in approvals.pending.drain() {
                let _ = request.answer.send(PairingDecision::PolicyChanged);
            }
        }
        Ok(())
    }
    pub fn cancel_invitation(&self, id: &str) {
        self.invitations.lock().unwrap().remove(id);
        self.pairing_approvals.lock().unwrap().pending.remove(id);
    }
    pub fn pending(&self) -> Value {
        let approvals = self.pairing_approvals.lock().unwrap();
        Value::Array(approvals.pending.iter().map(|(id,p)| json!({
            "id":id,"name":p.peer.name,"device":p.peer.device,"peer":p.peer.addr.id.to_string(),
            "access":p.peer.policy.pairing_access(),
        })).collect())
    }
    pub fn approve(&self, id: &str, approve: bool) -> Result<()> {
        let decision = if approve {
            PairingDecision::Approved
        } else {
            PairingDecision::Rejected
        };
        let pending = self
            .pairing_approvals
            .lock()
            .unwrap()
            .pending
            .remove(id)
            .context("request no longer pending")?;
        pending
            .answer
            .send(decision)
            .map_err(|_| anyhow::anyhow!("pairing request expired"))
    }
    pub(crate) fn peer(&self, id: &str) -> Result<Peer> {
        let store = self.store.lock().unwrap();
        if let Some(peer) = store.state.peers.get(id) {
            return Ok(peer.clone());
        }
        let matches: Vec<_> = store
            .state
            .peers
            .values()
            .filter(|p| p.name == id)
            .collect();
        ensure!(
            matches.len() == 1,
            "unknown or ambiguous peer; use its endpoint ID"
        );
        Ok(matches[0].clone())
    }
    fn check_policy_update(store: &Store, id: &str, policy: &Policy) -> Result<()> {
        ensure!(store.state.peers.contains_key(id), "peer removed");
        if let Some(vpn) = &policy.vpn {
            ensure!(
                !store.state.peers.iter().any(|(other, p)| other != id
                    && p.policy.vpn.as_ref().is_some_and(|v| !v.tun.is_empty()
                        && !vpn.tun.is_empty()
                        && (v.tun == vpn.tun || v.peer_ip == vpn.peer_ip))),
                "VPN TUN and client IP must be unique per peer"
            );
        }
        Ok(())
    }
    pub fn set_policy(&self, peer: &str, policy: Policy) -> Result<()> {
        crate::store::check_policy_schema(1)?;
        policy.validate()?;
        let id = self.peer(peer)?.addr.id.to_string();
        {
            let mut store = self.store.lock().unwrap();
            Self::check_policy_update(&store, &id, &policy)?;
            if store.state.peers[&id].policy == policy {
                return Ok(());
            }
            store.update(|s| s.peers.get_mut(&id).unwrap().policy = policy)?;
        }
        self.disconnect(&id);
        self.emit(json!({"event":"peers_changed"}));
        Ok(())
    }
    pub(crate) fn allow_service(
        &self,
        peer: &str,
        service: String,
        destination: String,
    ) -> Result<()> {
        crate::store::check_policy_schema(1)?;
        let id = self.peer(peer)?.addr.id.to_string();
        {
            let mut store = self.store.lock().unwrap();
            let mut policy = store
                .state
                .peers
                .get(&id)
                .context("peer removed")?
                .policy
                .clone();
            if policy.services.get(&service) == Some(&destination) {
                return Ok(());
            }
            policy.services.insert(service, destination);
            policy.validate()?;
            Self::check_policy_update(&store, &id, &policy)?;
            store.update(|s| s.peers.get_mut(&id).unwrap().policy = policy)?;
        }
        self.disconnect(&id);
        self.emit(json!({"event":"peers_changed"}));
        Ok(())
    }
    pub(crate) fn policy_snapshot(&self, peer: &str) -> Result<Value> {
        let policy = self.peer(peer)?.policy;
        Ok(
            json!({"revision":crate::store::policy_revision(&policy)?,"policy_schema_version":crate::POLICY_SCHEMA_VERSION,"policy":policy}),
        )
    }
    pub(crate) fn policy_update(&self, peer: &str, expected: &str, patch: Value) -> Result<Value> {
        let id = self.peer(peer)?.addr.id.to_string();
        let patch = patch.as_object().ok_or_else(|| {
            CommandError::new(ErrorCode::InvalidCommand, "policy patch must be an object")
        })?;
        let result = {
            let mut store = self.store.lock().unwrap();
            let current = &store.state.peers.get(&id).context("peer removed")?.policy;
            ensure!(
                crate::store::policy_revision(current)? == expected,
                CommandError::new(
                    ErrorCode::PolicyConflict,
                    "policy changed; refresh before updating"
                )
            );
            let mut merged = serde_json::to_value(current)?;
            for (key, value) in patch {
                ensure!(
                    merged.get(key).is_some(),
                    CommandError::new(
                        ErrorCode::InvalidCommand,
                        format_args!("unknown policy field {key}")
                    )
                );
                merged[key] = value.clone();
            }
            let policy: Policy = serde_json::from_value(merged)
                .map_err(|e| ErrorCode::InvalidCommand.context(e.into()))?;
            policy
                .validate()
                .map_err(|e| ErrorCode::InvalidCommand.context(e))?;
            Self::check_policy_update(&store, &id, &policy)?;
            let revision = crate::store::policy_revision(&policy)?;
            let result = json!({"revision":revision,"policy_schema_version":crate::POLICY_SCHEMA_VERSION,"policy":policy});
            if revision == expected {
                return Ok(result);
            }
            store.update(|s| s.peers.get_mut(&id).unwrap().policy = policy)?;
            result
        };
        self.disconnect(&id);
        self.emit(json!({"event":"peers_changed"}));
        Ok(result)
    }
    pub fn rename(&self, peer: &str, name: &str) -> Result<()> {
        pairing::validate_name(name)?;
        let id = self.peer(peer)?.addr.id.to_string();
        {
            let mut store = self.store.lock().unwrap();
            ensure!(store.state.peers.contains_key(&id), "peer removed");
            store.update(|s| s.peers.get_mut(&id).unwrap().name = name.into())?;
        }
        self.emit(json!({"event":"peers_changed"}));
        Ok(())
    }
    pub fn revoke(&self, peer: &str) -> Result<()> {
        let id = self.peer(peer)?.addr.id.to_string();
        // Persist before acknowledging; close even if persistence fails.
        let result = self.store.lock().unwrap().update(|s| {
            s.peers.remove(&id);
        });
        self.disconnect(&id);
        result?;
        self.emit(json!({"event":"peers_changed"}));
        Ok(())
    }
    pub fn disconnect(&self, id: &str) {
        if let Some(conns) = self.connections.lock().unwrap().remove(id) {
            for active in conns {
                active.conn.close(0u32.into(), b"disconnected");
            }
        }
        for t in self
            .tunnels
            .lock()
            .unwrap()
            .values()
            .filter(|t| t.peer == id)
        {
            t.cancel.cancel();
        }
        self.emit(json!({"event":"disconnected","peer":id,"reason":"requested","connected":false}));
    }
    pub async fn shutdown(&self) {
        self.cancel.cancel();
        self.pairing_approvals.lock().unwrap().pending.clear();
        self.endpoint.close().await;
        self.tasks.close();
        self.tasks.wait().await;
        if let Err(error) = self.store.lock().unwrap().flush_lan_ports() {
            self.emit(
                json!({"event":"state_error","error":format!("cannot save LAN ports: {error}")}),
            );
        }
    }
    async fn accept_loop(self: Arc<Self>) {
        loop {
            tokio::select! {
                _ = self.cancel.cancelled() => break,
                incoming = self.endpoint.accept() => {
                    let Some(incoming) = incoming else {
                        if !self.cancel.is_cancelled() {
                            self.emit(json!({"event":"connection_error","stage":"accept","error":"endpoint stopped accepting connections"}));
                        }
                        break;
                    };
                    let Ok(permit) = self.handshake_limit.clone().try_acquire_owned() else {
                        incoming.refuse();
                        self.emit(json!({"event":"connection_error","stage":"handshake","error":"handshake limit reached"}));
                        continue;
                    };
                    let n = self.clone();
                    self.tasks.spawn(async move {
                        let started = Instant::now();
                        let deadline = started + PRE_AUTH_TIMEOUT;
                        let result = tokio::select! {
                            _ = n.cancel.cancelled() => return,
                            result = timeout_at(deadline, incoming) => result
                                .context("incoming handshake timed out")
                                .and_then(|result| result.context("incoming handshake failed")),
                        };
                        drop(permit);
                        let connection = match result.and_then(|conn| n.check_peer_key_exchange(conn)) {
                            Ok(connection) => connection,
                            Err(error) => {
                                n.emit(json!({"event":"connection_error","stage":"handshake","error":format!("{error:#}")}));
                                return;
                            }
                        };
                        if let Err(error) = n.clone().incoming(connection.clone(), deadline, started.elapsed()).await {
                            connection.close(1u32.into(), b"request rejected");
                            let stage = error.downcast_ref::<Rejection>().map_or("stream_setup", |e| e.stage("pairing"));
                            n.emit(json!({"event":"connection_error","peer":connection.remote_id().to_string(),"stage":stage,"error":format!("{error:#}")}));
                        }
                    });
                }
            }
        }
    }
    fn check_peer_key_exchange(&self, conn: Connection) -> Result<Connection> {
        if self.require_hybrid && peer_key_exchange_group(&conn) != Some(NamedGroup::X25519MLKEM768)
        {
            conn.close(1u32.into(), b"X25519MLKEM768 required");
            bail!("peer connection requires X25519MLKEM768");
        }
        Ok(conn)
    }

    async fn incoming(
        self: Arc<Self>,
        conn: Connection,
        deadline: Instant,
        handshake: Duration,
    ) -> Result<()> {
        let peer = conn.remote_id().to_string();
        if !self.store.lock().unwrap().state.peers.contains_key(&peer) {
            self.accept_pair(&conn, deadline).await?;
            if conn.close_reason().is_some() {
                return Ok(());
            }
        }
        let Ok(_permit) = self.connection_limit.clone().try_acquire_owned() else {
            conn.close(1u32.into(), b"connection limit reached");
            self.emit(json!({"event":"connection_error","peer":peer,"stage":"connection_limit","error":"connection limit reached"}));
            return Ok(());
        };
        self.register(&conn, handshake)?;
        self.connection_loop(conn).await
    }
    async fn accept_pair(&self, conn: &Connection, deadline: Instant) -> Result<()> {
        let _permit = self
            .unpaired_limit
            .try_acquire()
            .context("unpaired connection limit reached")?;
        let (mut send, mut recv) = timeout_at(deadline, conn.accept_bi()).await??;
        let request = timeout_at(deadline, wire::read(&mut recv)).await??;
        let (outcome, reply_deadline) = match self.pair_proposal(conn, request) {
            Ok(proposal) => {
                let outcome = tokio::select! {
                    _ = self.cancel.cancelled() => bail!("stopping"),
                    _ = conn.closed() => bail!("disconnected"),
                    result = self.approve_pair(proposal) => result,
                };
                (outcome, Instant::now() + SETUP_TIMEOUT)
            }
            Err(error) => (Err(error), deadline),
        };
        let (reply, result) = match outcome {
            Ok(data) => (Reply::ok(data), Ok(())),
            Err(error) => (Reply::rejected(&error), Err(error)),
        };
        timeout_at(reply_deadline, wire::write(&mut send, &reply)).await??;
        send.finish()?;
        // Closing the connection can discard a reply that has not been acknowledged.
        let ack_deadline = reply_deadline.min(Instant::now() + Duration::from_secs(2));
        tokio::select! {
            _ = self.cancel.cancelled() => {},
            _ = timeout_at(ack_deadline, send.stopped()) => {},
        }
        result
    }
    fn pair_proposal(&self, conn: &Connection, request: Request) -> Result<PairProposal> {
        let Request::Pair {
            id,
            secret,
            name,
            device,
            addr,
        } = request
        else {
            return Err(Rejection::new(RejectionCode::PeerNotPaired, "peer not paired").into());
        };
        pairing::validate_name(&name)?;
        pairing::validate_name(&device)?;
        ensure!(addr.id == conn.remote_id(), "identity mismatch");
        ensure!(addr.addrs.len() <= 16, "too many peer addresses");
        let peer_id = addr.id.to_string();
        self.store.lock().unwrap().check_peer_capacity(&peer_id)?;
        let expires = {
            let mut invites = self.invitations.lock().unwrap();
            let i = invites.get(&id).context("invitation unavailable")?;
            ensure!(i.expires > pairing::now(), "invitation expired");
            ensure!(
                bool::from(i.secret.as_bytes().ct_eq(secret.as_bytes())),
                "invalid invitation proof"
            );
            // Atomic consumption precedes human approval: simultaneous scans cannot both succeed.
            invites.remove(&id).unwrap().expires
        };
        Ok(PairProposal {
            id,
            expires,
            name,
            device,
            addr,
        })
    }
    async fn approve_pair(
        &self,
        PairProposal {
            id,
            expires,
            name,
            device,
            addr,
        }: PairProposal,
    ) -> Result<Value> {
        let peer_id = addr.id.to_string();
        let (tx, rx) = oneshot::channel();
        let (policy, existing_policy, peer) = {
            let mut approvals = self.pairing_approvals.lock().unwrap();
            let policy = approvals.policy.clone();
            let existing_policy = self
                .store
                .lock()
                .unwrap()
                .state
                .peers
                .get(&peer_id)
                .map(|existing| existing.policy.clone());
            let peer = Peer {
                name,
                device,
                addr,
                policy: existing_policy.as_ref().unwrap_or(&policy).clone(),
            };
            approvals.pending.insert(
                id.clone(),
                Pending {
                    peer: peer.clone(),
                    answer: tx,
                },
            );
            self.emit(json!({"event":"pair_request","id":id,"name":peer.name,"peer":peer_id}));
            (policy, existing_policy, peer)
        };
        let pending = PendingGuard(&self.pairing_approvals, id);
        let result = timeout(
            Duration::from_secs(120.min(expires.saturating_sub(pairing::now()))),
            rx,
        )
        .await;
        drop(pending);
        match result {
            Ok(Ok(PairingDecision::Approved)) => {}
            Ok(Ok(PairingDecision::PolicyChanged)) => bail!(PAIRING_POLICY_CHANGED),
            _ => bail!("pairing rejected or timed out"),
        }
        {
            let approvals = self.pairing_approvals.lock().unwrap();
            // Approval can be queued before a policy change. Keep the check and save atomic.
            ensure!(
                Arc::ptr_eq(&policy, &approvals.policy),
                PAIRING_POLICY_CHANGED
            );
            let mut store = self.store.lock().unwrap();
            ensure!(
                store
                    .state
                    .peers
                    .get(&peer_id)
                    .map(|existing| &existing.policy)
                    == existing_policy.as_ref(),
                PAIRING_POLICY_CHANGED
            );
            store.check_peer_capacity(&peer_id)?;
            store.update(|s| {
                s.peers
                    .entry(peer_id.clone())
                    .and_modify(|existing| {
                        existing.device = peer.device.clone();
                        existing.addr = peer.addr.clone();
                    })
                    .or_insert(peer);
            })?;
        }
        self.emit(json!({"event":"paired","peer":peer_id}));
        Ok(json!({"name":self.store.lock().unwrap().state.name,"addr":self.endpoint.addr()}))
    }
    pub async fn pair(self: &Arc<Self>, uri: &str, device: &str) -> Result<String> {
        let invite = Invitation::parse(uri)?;
        self.store
            .lock()
            .unwrap()
            .check_peer_capacity(&invite.addr.id.to_string())?;
        let cancel = self.cancel.child_token();
        {
            let mut current = self.pairing.lock().unwrap();
            ensure!(current.is_none(), "another pairing attempt is active");
            *current = Some(cancel.clone());
        }
        let _attempt = PairAttempt(&self.pairing);
        tokio::select! {
            _ = cancel.cancelled() => bail!("pairing cancelled"),
            result = self.pair_invitation(invite, device) => result,
        }
    }
    pub fn pair_cancel(&self) {
        if let Some(cancel) = self.pairing.lock().unwrap().as_ref() {
            cancel.cancel();
        }
    }
    async fn pair_invitation(self: &Arc<Self>, invite: Invitation, device: &str) -> Result<String> {
        ensure!(
            invite.addr.id != self.endpoint.id(),
            "cannot pair with self"
        );
        let _permit = self
            .connection_limit
            .clone()
            .try_acquire_owned()
            .context("connection limit reached")?;
        let conn = timeout(
            SETUP_TIMEOUT,
            self.endpoint.connect(invite.addr.clone(), wire::ALPN),
        )
        .await??;
        let conn = self.check_peer_key_exchange(conn)?;
        let _connection = PairConnection(conn.clone());
        let result = async {
            let (mut send, mut recv) = conn.open_bi().await?;
            let name = self.store.lock().unwrap().state.name.clone();
            wire::write(
                &mut send,
                &Request::Pair {
                    id: invite.id,
                    secret: invite.secret,
                    name,
                    device: device.into(),
                    addr: self.endpoint.addr(),
                },
            )
            .await?;
            send.finish()?;
            let reply: Reply = timeout(Duration::from_secs(125), wire::read(&mut recv)).await??;
            let data = reply.check()?;
            let addr: EndpointAddr = serde_json::from_value(data["addr"].clone())?;
            ensure!(addr.id == conn.remote_id(), "server identity mismatch");
            let name = data["name"].as_str().context("missing name")?.to_owned();
            pairing::validate_name(&name)?;
            let id = addr.id.to_string();
            let approvals = self.pairing_approvals.lock().unwrap();
            let peer = Peer {
                name,
                device: "computer".into(),
                addr,
                policy: (*approvals.policy).clone(),
            };
            let mut store = self.store.lock().unwrap();
            store.check_peer_capacity(&id)?;
            store.update(|s| {
                s.peers
                    .entry(id.clone())
                    .and_modify(|existing| existing.addr = peer.addr.clone())
                    .or_insert(peer);
            })?;
            Ok::<_, anyhow::Error>(id)
        }
        .await;
        conn.close(0u32.into(), b"pairing complete");
        let id = result?;
        self.emit(json!({"event":"paired","peer":id}));
        Ok(id)
    }
    fn cached_connection(&self, id: &str, excluding: Option<usize>) -> Option<Connection> {
        self.connections
            .lock()
            .unwrap()
            .get(id)
            .and_then(|list| {
                list.iter()
                    .rev()
                    .map(|active| &active.conn)
                    .find(|connection| {
                        Some(connection.stable_id()) != excluding
                            && connection.close_reason().is_none()
                    })
            })
            .cloned()
    }
    pub(crate) async fn connection(self: &Arc<Self>, peer: &str) -> Result<Connection> {
        self.connection_excluding(peer, None)
            .await
            .map(|(conn, _)| conn)
    }
    async fn connection_excluding(
        self: &Arc<Self>,
        peer: &str,
        excluding: Option<usize>,
    ) -> Result<(Connection, bool)> {
        let p = self.peer(peer)?;
        let id = p.addr.id.to_string();
        ensure!(!self.cancel.is_cancelled(), "stopping");
        if let Some(conn) = self.cached_connection(&id, excluding) {
            return Ok((conn, true));
        }
        // Queueing behind another dial is part of this caller's setup budget.
        let deadline = Instant::now() + SETUP_TIMEOUT;
        let dial = {
            let mut dialing = self.dialing.lock().unwrap();
            dialing.retain(|_, gate| Arc::strong_count(gate) > 1);
            dialing.entry(id.clone()).or_default().clone()
        };
        let _dial = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => bail!("stopping"),
            guard = timeout_at(deadline, dial.lock()) => guard.context("timed out waiting for peer dial")?,
        };
        if let Some(conn) = self.cached_connection(&id, excluding) {
            return Ok((conn, true));
        }
        let permit = self
            .connection_limit
            .clone()
            .try_acquire_owned()
            .context("connection limit reached")?;
        self.emit(json!({"event":"connecting","peer":id}));
        let started = Instant::now();
        let result = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(anyhow::anyhow!("stopping")),
            result = timeout_at(deadline, self.endpoint.connect(p.addr, wire::ALPN)) => {
                result.context("peer connection timed out")
                    .and_then(|result| result.context("peer connection failed"))
            },
        };
        let conn = match result.and_then(|conn| self.check_peer_key_exchange(conn)) {
            Ok(conn) => conn,
            Err(error) => {
                self.emit(
                    json!({"event":"connection_error","peer":id,"error":format!("{error:#}")}),
                );
                return Err(error);
            }
        };
        let handshake = started.elapsed();
        // Policy may have been revoked while dialing.
        if self.peer(&id).is_err() {
            conn.close(0u32.into(), b"revoked");
            bail!("peer revoked");
        }
        self.register(&conn, handshake)?;
        let n = self.clone();
        let c = conn.clone();
        self.tasks.spawn(async move {
            let _permit = permit;
            let _ = n.connection_loop(c).await;
        });
        Ok((conn, false))
    }
    fn register(&self, conn: &Connection, handshake: Duration) -> Result<()> {
        let peer = conn.remote_id().to_string();
        let handshake_us = handshake.as_micros() as u64;
        let key_exchange_group = peer_key_exchange_group(conn).map(|group| format!("{group:?}"));
        let store = self.store.lock().unwrap();
        ensure!(store.state.peers.contains_key(&peer), "peer revoked");
        let mut conns = self.connections.lock().unwrap();
        let list = conns.entry(peer.clone()).or_default();
        list.retain(|c| c.conn.close_reason().is_none());
        ensure!(list.len() < 2, "peer connection limit reached");
        list.push(ActiveConnection {
            conn: conn.clone(),
            handshake_us,
            key_exchange_group,
        });
        self.emit(json!({"event":"connected","peer":peer,"handshake_us":handshake_us}));
        Ok(())
    }
    async fn connection_loop(self: Arc<Self>, conn: Connection) -> Result<()> {
        let mut streams = JoinSet::new();
        let mut paths = conn.paths_stream();
        let result: Result<()> = loop {
            tokio::select! {
                _ = self.cancel.cancelled() => break Ok(()),
                _ = conn.closed() => break Ok(()),
                Some(_) = streams.join_next(), if !streams.is_empty() => {},
                Some(paths) = paths.next() => {
                    self.check_vpn_paths(&conn);
                    if let Some(path) = paths.iter().find(|p| p.is_selected()) {
                        let peer = conn.remote_id().to_string();
                        if let iroh::TransportAddr::Ip(addr) = path.remote_addr() {
                            self.store.lock().unwrap().remember_lan_port(&peer, *addr);
                        }
                        self.emit(json!({"event":"path","peer":peer,"path":path_kind(&path),"rtt_us":path.rtt().as_micros()}));
                    }
                },
                datagram = conn.read_datagram() => { match datagram { Ok(p) => self.receive_packet(&conn, p), Err(_) => break Ok(()) } },
                stream = conn.accept_bi() => {
                    let (send, recv) = match stream { Ok(s) => s, Err(e) => break Err(e.into()) };
                    let Ok(permit) = self.incoming_streams.try_acquire(conn.remote_id()) else { drop((send,recv)); continue; };
                    let n = self.clone(); let c = conn.clone();
                    streams.spawn(async move { let _permit = permit; n.handle_stream(c, send, recv).await; });
                }
            }
        };
        let reason = conn
            .close_reason()
            .map(|error| error.to_string())
            .or_else(|| result.as_ref().err().map(|error| error.to_string()))
            .unwrap_or_else(|| "endpoint stopping".into());
        conn.close(0u32.into(), b"session closed");
        streams.abort_all();
        while streams.join_next().await.is_some() {}
        let peer = conn.remote_id().to_string();
        let connected = {
            let mut connections = self.connections.lock().unwrap();
            let connected = connections.get_mut(&peer).is_some_and(|list| {
                list.retain(|connection| connection.conn.close_reason().is_none());
                !list.is_empty()
            });
            if !connected {
                connections.remove(&peer);
            }
            connected
        };
        self.emit(
            json!({"event":"disconnected","peer":peer,"reason":reason,"connected":connected}),
        );
        result
    }
    async fn handle_stream(
        self: Arc<Self>,
        conn: Connection,
        mut send: SendStream,
        mut recv: RecvStream,
    ) {
        let mut stage = "stream_setup";
        let result = async {
            let request: Request = timeout(SETUP_TIMEOUT, wire::read(&mut recv)).await??;
            let peer = self.store.lock().unwrap().state.peers
                .get(&conn.remote_id().to_string()).cloned();
            let p = Self::checked(&mut send, peer.ok_or_else(|| {
                Rejection::new(RejectionCode::PeerNotPaired, "peer not paired").into()
            })).await?;
            match request {
                Request::Services => { wire::write(&mut send, &Reply::ok(json!({"version":crate::VERSION,"services":p.policy.services.keys().collect::<Vec<_>>(),"restricted":p.policy.restricted,"socks":!p.policy.restricted || !p.policy.socks_networks.is_empty(),"reverse_ports":p.policy.reverse_ports,"vpn":p.policy.vpn,"vpn_available":!p.policy.restricted || p.policy.vpn.is_some(),"vpn_packet_format":2}))).await?; send.finish()?; }
                Request::Tcp { service } => {
                    let tcp = Self::checked(&mut send, async {
                        let destination = match p.policy.services.get(&service) {
                            Some(destination) => destination.as_str(),
                            None if !p.policy.restricted => service.as_str(),
                            None => return Err(Rejection::new(RejectionCode::ServiceNotAuthorized, "service not authorized").into()),
                        };
                        self.emit(json!({"event":"access_request","peer":conn.remote_id().to_string(),"name":p.name,"kind":"tcp","destination":destination}));
                        // Reserve time for the failure reply within the client's setup timeout.
                        timeout(TCP_CONNECT_TIMEOUT, TcpStream::connect(destination)).await
                            .context("remote TCP connection timed out")
                            .and_then(|result| result.context("remote TCP connection failed"))
                            .map_err(|error| Rejection::new(RejectionCode::RemoteTcp, format_args!("{error:#}")).into())
                    }.await).await?;
                    wire::write(&mut send, &Reply::ok(Value::Null)).await?;
                    stage = "bridge";
                    return crate::tcp::bridge(tcp, send, recv, self.cancel.clone()).await;
                }
                Request::Socks { host, port } => {
                    self.emit(json!({"event":"access_request","peer":conn.remote_id().to_string(),"name":p.name,"kind":"socks","host":host,"port":port}));
                    let tcp = Self::checked(&mut send, crate::socks::connect_allowed(&p.policy, &host, port).await).await?;
                    wire::write(&mut send, &Reply::ok(Value::Null)).await?;
                    return crate::tcp::bridge(tcp, send, recv, self.cancel.clone()).await;
                }
                Request::Reverse { port, id } => {
                    let listener = Self::checked(&mut send, async {
                        ensure!(port != 0 && (!p.policy.restricted || p.policy.reverse_ports.contains(&port)), "reverse listener not authorized");
                        ensure!(id.len() == 43, "invalid tunnel ID");
                        self.emit(json!({"event":"access_request","peer":conn.remote_id().to_string(),"name":p.name,"kind":"reverse","port":port}));
                        Ok(TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await?)
                    }.await).await?;
                    wire::write(&mut send, &Reply::ok(Value::Null)).await?;
                    return self.reverse_listener(conn.clone(), listener, id, send, recv).await;
                }
                Request::ReverseConnect { id } => {
                    let (tcp, stop) = Self::checked(&mut send, async {
                        let target = self.reverse.lock().unwrap().get(&id).cloned().context("reverse rule no longer active")?;
                        ensure!(target.peer == conn.remote_id().to_string(), "wrong reverse peer");
                        ensure!(!target.cancel.is_cancelled(), "reverse stopped");
                        let tcp = timeout(SETUP_TIMEOUT, TcpStream::connect(target.target)).await??;
                        Ok((tcp, target.cancel))
                    }.await).await?;
                    wire::write(&mut send, &Reply::ok(Value::Null)).await?;
                    return crate::tcp::bridge(tcp, send, recv, stop).await;
                }
                Request::Vpn { routes, session } => return self.accept_vpn(conn.clone(), p.policy, routes, session, send, recv).await,
                request @ Request::Pair { .. } => {
                    let result = match self.pair_proposal(&conn, request) {
                        Ok(proposal) => self.approve_pair(proposal).await,
                        Err(error) => Err(error),
                    };
                    let data = Self::checked(&mut send, result).await?;
                    wire::write(&mut send, &Reply::ok(data)).await?;
                    send.finish()?;
                }
            }
            Ok(())
        }.await;
        // Stream errors are observable; data-phase errors reset the stream via RAII.
        if let Err(e) = result {
            let stage = e
                .downcast_ref::<Rejection>()
                .map_or(stage, |e| e.stage(stage));
            self.emit(json!({"event":"stream_error","peer":conn.remote_id().to_string(),"stage":stage,"error":format!("{e:#}")}));
        }
    }
    pub(crate) async fn checked<T>(send: &mut SendStream, result: Result<T>) -> Result<T> {
        if let Err(e) = &result {
            let reply = Reply::rejected(e);
            let _ = timeout(SETUP_TIMEOUT, wire::write(send, &reply)).await;
            let _ = send.finish();
        }
        result
    }
    async fn request(
        conn: &Connection,
        req: &Request,
        budget: Duration,
    ) -> Result<(Streams, Reply)> {
        timeout(budget, async {
            let (mut s, mut r) = conn.open_bi().await?;
            wire::write(&mut s, req).await?;
            let reply = wire::read(&mut r).await?;
            Ok(((s, r), reply))
        })
        .await?
    }
    pub(crate) async fn request_peer(
        self: &Arc<Self>,
        peer: &str,
        req: &Request,
    ) -> Result<(Connection, Streams, Value, StreamPermit)> {
        let (mut conn, cached) = self
            .connection_excluding(peer, None)
            .await
            .map_err(PeerDialError)?;
        let peer_id = conn.remote_id();
        let permit = self.outgoing_streams.acquire(peer_id).await?;
        // The UI's Connect action fetches an in-memory service list. If the
        // peer restarted, a cached direct path can look live until QUIC times
        // out. Retry this read-only probe early, without shortening TCP setup,
        // closing other streams or cutting into a fresh dial's setup budget.
        let budget = if cached
            && matches!(req, Request::Services)
            && conn
                .paths()
                .iter()
                .any(|path| path.is_selected() && path.is_ip())
        {
            Duration::from_secs(2)
        } else {
            SETUP_TIMEOUT
        };
        let (streams, reply) = match Self::request(&conn, req, budget).await {
            Ok(result) => result,
            Err(error) => {
                let transport_error = error.is::<tokio::time::error::Elapsed>()
                    || error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                        matches!(
                            error.kind(),
                            ErrorKind::ConnectionAborted
                                | ErrorKind::ConnectionReset
                                | ErrorKind::BrokenPipe
                                | ErrorKind::TimedOut
                        )
                    });
                let retry_cached = cached
                    && transport_error
                    && matches!(
                        req,
                        Request::Services | Request::Tcp { .. } | Request::Socks { .. }
                    );
                if conn.close_reason().is_none() && !retry_cached {
                    return Err(error);
                }
                // Keep existing streams alive and share a replacement dial with other retries.
                let id = peer_id.to_string();
                conn = self
                    .connection_excluding(&id, Some(conn.stable_id()))
                    .await
                    .map_err(PeerDialError)?
                    .0;
                ensure!(
                    conn.remote_id() == peer_id,
                    "peer changed during stream retry"
                );
                let result = Self::request(&conn, req, SETUP_TIMEOUT).await?;
                // A fallback can be older than the stalled connection. Prefer the
                // one that answered so the next stream avoids another timeout.
                if let Some(list) = self.connections.lock().unwrap().get_mut(&id)
                    && let Some(index) = list
                        .iter()
                        .position(|c| c.conn.stable_id() == conn.stable_id())
                {
                    let last = list.len() - 1;
                    list.swap(index, last);
                }
                result
            }
        };
        Ok((conn, streams, reply.check()?, permit))
    }
    pub async fn services(self: &Arc<Self>, peer: &str) -> Result<Value> {
        let (_, (mut s, _), v, _permit) = self.request_peer(peer, &Request::Services).await?;
        s.finish()?;
        Ok(v)
    }
    pub(crate) fn add_tunnel(
        &self,
        peer: String,
        kind: &str,
        detail: String,
    ) -> Result<(String, CancellationToken)> {
        let mut tunnels = self.tunnels.lock().unwrap();
        ensure!(tunnels.len() < MAX_TUNNELS, "tunnel limit reached");
        let id = pairing::random()?;
        let cancel = self.cancel.child_token();
        tunnels.insert(
            id.clone(),
            Tunnel {
                peer,
                kind: kind.into(),
                detail,
                cancel: cancel.clone(),
                failure: None,
            },
        );
        self.emit(json!({"event":"tunnels_changed"}));
        Ok((id, cancel))
    }
    pub(crate) fn remove_tunnel(&self, id: &str) {
        if let Some(t) = self.tunnels.lock().unwrap().remove(id) {
            t.cancel.cancel();
        }
        self.emit(json!({"event":"tunnels_changed"}));
    }
    pub fn tunnel_kind(&self, id: &str) -> Option<String> {
        let kind = self.tunnels.lock().unwrap().get(id).map(|t| t.kind.clone());
        kind.or_else(|| {
            self.vpn
                .lock()
                .unwrap()
                .contains_key(id)
                .then(|| "vpn".into())
        })
    }
    pub(crate) fn stop_tunnel(&self, id: &str, kind: &str) -> Result<()> {
        let tunnel = {
            let mut tunnels = self.tunnels.lock().unwrap();
            if let Some(tunnel) = tunnels.get(id) {
                ensure!(
                    tunnel.kind == kind,
                    CommandError::new(
                        ErrorCode::WrongTunnelKind,
                        format_args!("tunnel {id} is {}, expected {kind}", tunnel.kind)
                    )
                );
                tunnels.remove(id)
            } else {
                drop(tunnels);
                ensure!(
                    kind == "vpn" || !self.vpn.lock().unwrap().contains_key(id),
                    CommandError::new(
                        ErrorCode::WrongTunnelKind,
                        format_args!("tunnel {id} is vpn, expected {kind}")
                    )
                );
                None
            }
        };
        if let Some(tunnel) = tunnel {
            tunnel.cancel.cancel();
            self.emit(json!({"event":"tunnels_changed"}));
        }
        Ok(())
    }
    /// Stop a forward. Missing IDs succeed; IDs belonging to another kind fail.
    pub fn forward_stop(&self, id: &str) -> Result<()> {
        self.stop_tunnel(id, "forward")
    }
    pub(crate) fn tunnel_failure(&self, id: &str) -> Value {
        self.tunnels
            .lock()
            .unwrap()
            .get(id)
            .and_then(|tunnel| tunnel.failure.clone())
            .unwrap_or(Value::Null)
    }
    fn forward_error(
        &self,
        peer: &str,
        id: &str,
        stage: &str,
        retryable: bool,
        error: &anyhow::Error,
    ) {
        let event = json!({"event":"tunnel_error","peer":peer,"tunnel":id,"stage":stage,"retryable":retryable,"error":format!("{error:#}")});
        if let Some(tunnel) = self.tunnels.lock().unwrap().get_mut(id) {
            tunnel.failure = Some(event.clone());
        }
        self.emit(event);
    }
    pub async fn forward(
        self: &Arc<Self>,
        peer: &str,
        listen: SocketAddr,
        service: String,
    ) -> Result<String> {
        let p = self.peer(peer)?;
        let listener = TcpListener::bind(listen).await?;
        let (id, cancel) = self.add_tunnel(
            p.addr.id.to_string(),
            "forward",
            format!("{} → {service}", listener.local_addr()?),
        )?;
        let n = self.clone();
        let task_id = id.clone();
        self.tasks.spawn(async move {
            let mut sockets = JoinSet::new();
            loop { tokio::select! {
                _ = cancel.cancelled() => break,
                Some(_) = sockets.join_next(), if !sockets.is_empty() => {},
                accepted = listener.accept(), if sockets.len() < 64 => {
                    let Ok((mut tcp,_)) = accepted else { break; };
                    let n = n.clone(); let peer = p.addr.id.to_string(); let service = service.clone(); let stop = cancel.clone(); let tunnel = task_id.clone();
                    sockets.spawn(async move {
                        let (s, r, _permit) = match n.request_peer(&peer, &Request::Tcp { service }).await {
                            Ok((_, (s, r), _, permit)) => (s, r, permit),
                            Err(error) => {
                                let (stage, retryable) = if let Some(error) = error.downcast_ref::<Rejection>() {
                                    (error.stage("stream_setup"), matches!(error.code, Some(RejectionCode::RemoteTcp)))
                                } else if error.is::<PeerDialError>() {
                                    ("peer_dial", true)
                                } else {
                                    ("stream_setup", true)
                                };
                                n.forward_error(&peer, &tunnel, stage, retryable, &error);
                                return;
                            }
                        };
                        n.emit(json!({"event":"tunnel_ready","peer":peer,"tunnel":tunnel}));
                        if let Err(error) = crate::tcp::bridge(&mut tcp, s, r, stop).await {
                            n.forward_error(&peer, &tunnel, "bridge", true, &error);
                        }
                    });
                }
            }}
            sockets.abort_all(); while sockets.join_next().await.is_some() {}
            n.remove_tunnel(&task_id);
        });
        Ok(id)
    }
    /// Stop a reverse forward. Missing IDs succeed; another kind is an error.
    pub fn reverse_stop(&self, id: &str) -> Result<()> {
        self.stop_tunnel(id, "reverse")
    }
    /// Start a reverse forward; `reverse_stop` closes its listener and streams.
    pub async fn reverse_start(
        self: &Arc<Self>,
        peer: &str,
        port: u16,
        target: SocketAddr,
    ) -> Result<String> {
        ensure!(target.ip().is_loopback(), "reverse target must be loopback");
        let c = self.connection(peer).await?;
        let (id, cancel) = self.add_tunnel(
            c.remote_id().to_string(),
            "reverse",
            format!("{port} → {target}"),
        )?;
        self.reverse.lock().unwrap().insert(
            id.clone(),
            ReverseTarget {
                peer: c.remote_id().to_string(),
                target,
                cancel: cancel.clone(),
            },
        );
        let streams = self
            .request_peer(
                peer,
                &Request::Reverse {
                    port,
                    id: id.clone(),
                },
            )
            .await;
        let (c, (mut send, mut recv), _, permit) = match streams {
            Ok(s) => s,
            Err(e) => {
                self.reverse.lock().unwrap().remove(&id);
                self.remove_tunnel(&id);
                return Err(e);
            }
        };
        let n = self.clone();
        let task_id = id.clone();
        self.tasks.spawn(async move {
            let _permit = permit;
            let mut byte = [0];
            tokio::select! { _ = cancel.cancelled() => {}, _ = recv.read(&mut byte) => {}, _ = c.closed() => {} }
            let _ = send.finish();
            n.reverse.lock().unwrap().remove(&task_id); n.remove_tunnel(&task_id);
        });
        Ok(id)
    }
    async fn reverse_listener(
        self: &Arc<Self>,
        conn: Connection,
        listener: TcpListener,
        id: String,
        mut send: SendStream,
        mut recv: RecvStream,
    ) -> Result<()> {
        let mut sockets = JoinSet::new();
        let mut byte = [0];
        loop {
            tokio::select! {
                _ = self.cancel.cancelled() => break,
                _ = recv.read(&mut byte) => break,
                _ = conn.closed() => break,
                Some(_) = sockets.join_next(), if !sockets.is_empty() => {},
                accepted = listener.accept(), if sockets.len() < 64 => {
                    let (tcp,_) = accepted?; let c = conn.clone(); let id = id.clone(); let n = self.clone();
                    sockets.spawn(async move {
                        let _permit = n.outgoing_streams.acquire(c.remote_id()).await?;
                        let ((s,r),reply) = Self::request(&c, &Request::ReverseConnect { id }, SETUP_TIMEOUT).await?;
                        reply.check()?;
                        crate::tcp::bridge(tcp,s,r,n.cancel.clone()).await
                    });
                }
            }
        }
        sockets.abort_all();
        while sockets.join_next().await.is_some() {}
        send.finish()?;
        Ok(())
    }
}
fn peer_key_exchange_group(conn: &Connection) -> Option<NamedGroup> {
    conn.handshake_data()?
        .downcast::<HandshakeData>()
        .ok()?
        .negotiated_key_exchange_group
}

fn selected_path(conn: &Connection) -> Option<(&'static str, Duration)> {
    let paths = conn.paths();
    let path = paths.iter().find(|p| p.is_selected())?;
    Some((path_kind(&path)?, path.rtt()))
}

fn path_kind(path: &iroh::endpoint::Path<'_>) -> Option<&'static str> {
    if path.is_ip() {
        Some("direct")
    } else if path.is_relay() {
        Some("relay")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn stream_slots_are_isolated_and_outgoing_waits_are_bounded() {
        let incoming = StreamBudget::default();
        let outgoing = StreamBudget::default();
        let first = iroh::SecretKey::generate().public();
        let second = iroh::SecretKey::generate().public();
        let third = iroh::SecretKey::generate().public();

        let _incoming: Vec<_> = (0..STREAMS_PER_PEER)
            .map(|_| incoming.try_acquire(first).unwrap())
            .collect();
        assert!(incoming.try_acquire(first).is_err());
        assert!(incoming.try_acquire(second).is_ok());
        let first_outgoing: Vec<_> = (0..STREAMS_PER_PEER)
            .map(|_| outgoing.try_acquire(first).unwrap())
            .collect();

        let start = Instant::now();
        let error = outgoing.acquire(first).await.err().unwrap();
        assert_eq!(
            error.to_string(),
            "timed out waiting for an outgoing stream slot"
        );
        assert_eq!(start.elapsed(), SETUP_TIMEOUT);
        let _second_outgoing: Vec<_> = (0..STREAMS_PER_DIRECTION - STREAMS_PER_PEER)
            .map(|_| outgoing.try_acquire(second).unwrap())
            .collect();

        assert!(incoming.try_acquire(third).is_ok());
        let third_limit = outgoing.peer_limit(third);
        assert!(outgoing.acquire(third).await.is_err());
        assert_eq!(third_limit.available_permits(), STREAMS_PER_PEER);
        drop(first_outgoing);
        assert!(outgoing.acquire(third).await.is_ok());
    }

    #[tokio::test]
    async fn full_unpaired_pool_leaves_capacity_for_paired_connections() {
        let dir = tempfile::tempdir().unwrap();
        let node = Node::open(dir.path(), "node", None, TransportMode::LocalOnly)
            .await
            .unwrap();
        let _unpaired = node
            .unpaired_limit
            .try_acquire_many(node.unpaired_limit.available_permits() as u32)
            .unwrap();

        for (name, incoming) in [("incoming", true), ("outgoing", false)] {
            let peer_dir = tempfile::tempdir().unwrap();
            let peer = Node::open(peer_dir.path(), name, None, TransportMode::LocalOnly)
                .await
                .unwrap();
            for (local, remote) in [(&node, &peer), (&peer, &node)] {
                let addr = remote.endpoint.addr();
                local
                    .store
                    .lock()
                    .unwrap()
                    .update(|state| {
                        state.peers.insert(
                            addr.id.to_string(),
                            Peer {
                                name: remote.endpoint.id().to_string(),
                                device: "test".into(),
                                addr,
                                policy: Policy::default(),
                            },
                        );
                    })
                    .unwrap();
            }
            let (caller, remote) = if incoming {
                (&peer, &node)
            } else {
                (&node, &peer)
            };
            caller
                .services(&remote.endpoint.id().to_string())
                .await
                .unwrap();
            peer.shutdown().await;
        }
        node.shutdown().await;
    }
}
