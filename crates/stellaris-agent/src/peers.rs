use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use anyhow::Context;
use ipnet::IpNet;
use serde::Serialize;
use stellaris_types::{Config, NodeId};

#[derive(Clone, Debug, Serialize)]
pub struct PeerState {
    pub node_id: NodeId,
    pub name: String,
    pub overlay_ip: IpAddr,
    pub endpoint_id: String,
    pub advertised: Vec<IpNet>,
    pub zone: Option<String>,
    pub connected: bool,
    pub path: Option<String>,
    pub rtt_ms: Option<u64>,
    /// Remote address of the selected transport path, if direct/relay IP.
    pub path_addr: Option<String>,
    /// Number of currently open transport paths.
    pub path_count: usize,
    /// Path MTU reported by the current transport path, if known.
    pub mtu: Option<u16>,
    /// Number of selected-path changes observed for this peer.
    pub path_changes: u64,
}

/// A connected peer as seen by the replication path. Direct paths sort before
/// relay paths so `max_fanout` always truncates the expensive copies first.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConnectedPeer {
    pub node: NodeId,
    pub overlay_ip: IpAddr,
    pub relay: bool,
    pub mtu: Option<u16>,
    /// Zone of the peer, for zone-scoped ACL rules on replicated traffic.
    pub zone: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ConnectedSet {
    peers: Vec<ConnectedPeer>,
    generation: u64,
}

impl ConnectedSet {
    pub(crate) fn new(peers: Vec<ConnectedPeer>, generation: u64) -> Self {
        Self { peers, generation }
    }

    pub fn peers(&self) -> &[ConnectedPeer] {
        &self.peers
    }

    pub fn len(&self) -> usize {
        self.peers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.peers.is_empty()
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn contains(&self, node: &NodeId) -> bool {
        self.peers.iter().any(|peer| peer.node == *node)
    }
}

#[derive(Clone, Default)]
pub struct PeerRegistry {
    inner: Arc<RwLock<HashMap<NodeId, PeerState>>>,
    /// Cached connected set. `PeerRegistry::list()` clones every `PeerState`,
    /// which is far too expensive for a per-broadcast-packet lookup.
    connected: Arc<RwLock<Arc<ConnectedSet>>>,
    generation: Arc<AtomicU64>,
}

impl PeerRegistry {
    pub fn from_config(config: &Config) -> anyhow::Result<Self> {
        let mut peers = HashMap::new();
        for peer in &config.peers {
            let node_id: NodeId = peer
                .endpoint_id
                .parse()
                .with_context(|| format!("peer {} endpoint_id", peer.name))?;
            peers.insert(
                node_id,
                PeerState {
                    node_id,
                    name: peer.name.clone(),
                    overlay_ip: peer.overlay_ip,
                    endpoint_id: peer.endpoint_id.clone(),
                    advertised: peer.advertised.clone(),
                    zone: peer.zone.clone(),
                    connected: false,
                    path: None,
                    rtt_ms: None,
                    path_addr: None,
                    path_count: 0,
                    mtu: None,
                    path_changes: 0,
                },
            );
        }
        let registry = Self {
            inner: Arc::new(RwLock::new(peers)),
            connected: Arc::new(RwLock::new(Arc::new(ConnectedSet::default()))),
            generation: Arc::new(AtomicU64::new(0)),
        };
        {
            let guard = registry.inner.write().unwrap_or_else(|e| e.into_inner());
            registry.refresh_connected(&guard);
        }
        Ok(registry)
    }

    /// Rebuild the cached connected set from the registry contents in `guard`.
    ///
    /// `guard` is the `inner` write guard of the mutation that leads here and
    /// must still be held: if a mutation released it before refreshing, two
    /// overlapping mutations could each read the other's half-finished state
    /// and install an older view over a newer one, leaving a freshly connected
    /// peer out of the snapshot until some later mutation. The lock order is
    /// always inner -> connected; `connected_snapshot()` only takes
    /// `connected`.
    fn refresh_connected(&self, guard: &HashMap<NodeId, PeerState>) {
        let mut peers: Vec<ConnectedPeer> = guard
            .values()
            .filter(|peer| peer.connected)
            .map(|peer| ConnectedPeer {
                node: peer.node_id,
                overlay_ip: peer.overlay_ip,
                relay: peer.path.as_deref() == Some("relay"),
                mtu: peer.mtu,
                zone: peer.zone.clone(),
            })
            .collect();
        peers.sort_by(|a, b| a.relay.cmp(&b.relay).then_with(|| a.node.cmp(&b.node)));
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        let set = Arc::new(ConnectedSet::new(peers, generation));
        *self.connected.write().unwrap_or_else(|e| e.into_inner()) = set;
    }

    /// Cheap, allocation-free snapshot of connected peers for the hot path.
    pub fn connected_snapshot(&self) -> Arc<ConnectedSet> {
        self.connected
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Ensure an authenticated inbound peer has a registry entry even if it
    /// was not configured/discovered locally, so /v1/peers and LSA views show
    /// the one-way connection.
    pub fn ensure_inbound(&self, node: NodeId) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if !guard.contains_key(&node) {
            guard.entry(node).or_insert_with(|| PeerState {
                node_id: node,
                name: format!("inbound-{}", node.short()),
                overlay_ip: std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
                endpoint_id: node.to_string(),
                advertised: Vec::new(),
                zone: None,
                connected: true,
                path: None,
                rtt_ms: None,
                path_addr: None,
                path_count: 0,
                mtu: None,
                path_changes: 0,
            });
            self.refresh_connected(&guard);
        }
    }

    pub fn remove(&self, node: &NodeId) -> bool {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let removed = guard.remove(node).is_some();
        if removed {
            self.refresh_connected(&guard);
        }
        removed
    }

    pub fn upsert(&self, peer: PeerState) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.insert(peer.node_id, peer);
        self.refresh_connected(&guard);
    }

    pub fn list(&self) -> Vec<PeerState> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<_> = guard.values().cloned().collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    pub fn get(&self, node: &NodeId) -> Option<PeerState> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.get(node).cloned()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn mark(
        &self,
        node: &NodeId,
        connected: bool,
        path: Option<String>,
        rtt_ms: Option<u64>,
        mtu: Option<u16>,
        path_addr: Option<String>,
        path_count: usize,
    ) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let changed = match guard.get_mut(node) {
            Some(peer) => {
                // A relay-to-relay switch keeps `path == "relay"`; compare
                // the concrete address as well so the API and metrics
                // reflect it.
                if connected
                    && path.is_some()
                    && (peer.path != path || (peer.connected && peer.path_addr != path_addr))
                {
                    peer.path_changes = peer.path_changes.saturating_add(1);
                }
                let changed = peer.connected != connected || peer.path != path || peer.mtu != mtu;
                peer.connected = connected;
                peer.path = path;
                peer.rtt_ms = rtt_ms;
                peer.mtu = mtu;
                peer.path_addr = path_addr;
                peer.path_count = path_count;
                changed
            }
            None => false,
        };
        if changed {
            self.refresh_connected(&guard);
        }
    }

    /// Update the overlay address of an existing peer; returns true if it
    /// changed.
    pub fn update_overlay(&self, node: &NodeId, ip: IpAddr) -> bool {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let changed = if let Some(peer) = guard.get_mut(node)
            && peer.overlay_ip != ip
        {
            peer.overlay_ip = ip;
            true
        } else {
            false
        };
        if changed {
            self.refresh_connected(&guard);
        }
        changed
    }

    pub fn connected_count(&self) -> usize {
        self.connected_snapshot().len()
    }

    pub fn total(&self) -> usize {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stellaris_types::Config;

    const PEER_B: &str = "0202020202020202020202020202020202020202020202020202020202020202";
    const PEER_C: &str = "0303030303030303030303030303030303030303030303030303030303030303";
    const PEER_D: &str = "0404040404040404040404040404040404040404040404040404040404040404";

    /// A registry built from `extra` TOML. The state directory is written
    /// with forward slashes so the TOML also parses on Windows.
    fn registry(extra: &str) -> PeerRegistry {
        let dir = std::env::temp_dir().join(format!("stellaris-peers-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let state_dir = dir.display().to_string().replace('\\', "/");
        let toml = format!(
            "[node]\nname = \"a\"\nstate_dir = \"{state_dir}\"\noverlay_ip = \"10.7.0.1\"\n\n[network]\nname = \"demo\"\ncidr = \"10.7.0.0/16\"\n\n{extra}"
        );
        PeerRegistry::from_config(&Config::from_toml(&toml).unwrap()).unwrap()
    }

    #[test]
    fn path_changes_count_selected_path_switches() {
        let registry = registry(&format!(
            "[[peers]]\nname = \"b\"\nendpoint_id = \"{PEER_B}\"\noverlay_ip = \"10.7.0.2\"\n"
        ));
        let node: NodeId = PEER_B.parse().unwrap();
        registry.mark(
            &node,
            true,
            Some("direct".into()),
            Some(5),
            Some(1200),
            None,
            0,
        );
        registry.mark(
            &node,
            true,
            Some("direct".into()),
            Some(6),
            Some(1200),
            None,
            0,
        );
        assert_eq!(registry.get(&node).unwrap().path_changes, 1);
        registry.mark(
            &node,
            true,
            Some("relay".into()),
            Some(50),
            Some(1100),
            None,
            0,
        );
        assert_eq!(registry.get(&node).unwrap().path_changes, 2);
        // Relay-to-relay switches keep `path == "relay"`; the concrete relay
        // URL must still be counted.
        registry.mark(
            &node,
            true,
            Some("relay".into()),
            Some(51),
            Some(1100),
            Some("https://r1.example/".into()),
            0,
        );
        assert_eq!(registry.get(&node).unwrap().path_changes, 3);
        registry.mark(
            &node,
            true,
            Some("relay".into()),
            Some(52),
            Some(1100),
            Some("https://r2.example/".into()),
            0,
        );
        assert_eq!(registry.get(&node).unwrap().path_changes, 4);
        registry.mark(
            &node,
            true,
            Some("relay".into()),
            Some(53),
            Some(1100),
            Some("https://r2.example/".into()),
            0,
        );
        assert_eq!(registry.get(&node).unwrap().path_changes, 4);
    }

    #[test]
    fn connected_snapshot_orders_direct_before_relay_and_tracks_changes() {
        let registry = registry(&format!(
            "[[peers]]\nname = \"b\"\nendpoint_id = \"{PEER_B}\"\noverlay_ip = \"10.7.0.2\"\n\
             [[peers]]\nname = \"c\"\nendpoint_id = \"{PEER_C}\"\noverlay_ip = \"10.7.0.3\"\n\
             [[peers]]\nname = \"d\"\nendpoint_id = \"{PEER_D}\"\noverlay_ip = \"10.7.0.4\"\n"
        ));
        let b: NodeId = PEER_B.parse().unwrap();
        let c: NodeId = PEER_C.parse().unwrap();
        let d: NodeId = PEER_D.parse().unwrap();
        assert!(registry.connected_snapshot().is_empty());
        registry.mark(&b, true, Some("relay".into()), Some(50), None, None, 1);
        registry.mark(&c, true, Some("direct".into()), Some(5), None, None, 1);
        registry.mark(&d, true, Some("direct".into()), Some(5), None, None, 1);
        let snapshot = registry.connected_snapshot();
        // Direct paths first, then node id.
        assert_eq!(
            snapshot
                .peers()
                .iter()
                .map(|peer| peer.node)
                .collect::<Vec<_>>(),
            vec![c, d, b]
        );
        assert_eq!(registry.connected_count(), 3);
        let generation = snapshot.generation();
        registry.mark(&c, false, None, None, None, None, 0);
        let snapshot = registry.connected_snapshot();
        assert_eq!(snapshot.len(), 2);
        assert!(!snapshot.contains(&c));
        assert!(snapshot.generation() > generation);
        assert!(!registry.list().is_empty());
    }

    #[test]
    fn concurrent_mutations_keep_the_connected_snapshot_current() {
        // Every mutation refreshes the snapshot while it still holds the
        // registry lock. Releasing the lock first would let two overlapping
        // refreshes install an older view over a newer one.
        let registry = Arc::new(PeerRegistry::default());
        std::thread::scope(|scope| {
            for thread in 0..8u8 {
                let registry = &registry;
                scope.spawn(move || {
                    let nodes: Vec<NodeId> = (0..8u8)
                        .map(|i| NodeId::new([thread * 8 + i + 1; 32]))
                        .collect();
                    for node in &nodes {
                        registry.ensure_inbound(*node);
                    }
                    for round in 0..300u32 {
                        let connected = round % 2 == 0;
                        for node in &nodes {
                            registry.mark(
                                node,
                                connected,
                                Some("direct".into()),
                                None,
                                None,
                                None,
                                1,
                            );
                        }
                    }
                    for node in &nodes {
                        registry.mark(node, true, Some("direct".into()), None, None, None, 1);
                    }
                });
            }
        });
        let snapshot = registry.connected_snapshot();
        let peers = registry.list();
        assert_eq!(snapshot.len(), peers.len());
        for peer in &peers {
            assert!(
                snapshot.contains(&peer.node_id),
                "{} missing from the snapshot",
                peer.name
            );
        }
    }
}
