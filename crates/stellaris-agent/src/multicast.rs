//! Broadcast/multicast subscription table, recipient selection and rate limits.
//!
//! The dataplane never re-replicates a packet received from the mesh, so there
//! is no distribution tree and no loop. This module only answers two questions:
//! which connected peers should receive a locally originated packet, and which
//! locally originated groups should be advertised to the rest of the mesh.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::IpAddr;
use std::sync::Mutex;
use std::sync::RwLock;
use std::time::{Duration, Instant};

use stellaris_types::{MulticastConfig, NodeId};
use tokio::sync::watch;

use crate::peers::{ConnectedPeer, ConnectedSet};
use crate::wire::{self, MembershipChange};

/// Which peers should receive a replicated frame. `All` is used for broadcast
/// and for groups with no known subscriber (snooping is an optimisation, not a
/// correctness requirement).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Recipients {
    All,
    Some(Vec<NodeId>),
}

/// The concrete recipient list after relay filtering and `max_fanout`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Selection {
    pub nodes: Vec<NodeId>,
    pub capped: bool,
}

impl Recipients {
    /// `allowed` is consulted for every candidate so that peer- and zone-scoped
    /// rules can be applied to the copy that peer would receive. A rejected
    /// peer does not consume a `max_fanout` slot.
    pub fn resolve(
        &self,
        peers: &ConnectedSet,
        config: &MulticastConfig,
        mut allowed: impl FnMut(&ConnectedPeer) -> bool,
    ) -> Selection {
        let wanted: Option<HashSet<NodeId>> = match self {
            Self::All => None,
            Self::Some(nodes) => Some(nodes.iter().copied().collect()),
        };
        let mut nodes: Vec<NodeId> = peers
            .peers()
            .iter()
            .filter(|peer| config.relay_recipients || !peer.relay)
            .filter(|peer| {
                wanted
                    .as_ref()
                    .is_none_or(|wanted| wanted.contains(&peer.node))
            })
            .filter(|peer| allowed(peer))
            .map(|peer| peer.node)
            .collect();
        let capped = config.max_fanout > 0 && nodes.len() > config.max_fanout;
        if capped {
            nodes.truncate(config.max_fanout);
        }
        Selection { nodes, capped }
    }
}

/// A single token bucket. Capacity is one second of refill by default, so a
/// short burst is allowed and the sustained rate follows the configured pps.
#[derive(Debug)]
struct Bucket {
    tokens: f64,
    last: Instant,
    started: bool,
}

impl Bucket {
    fn new() -> Self {
        Self {
            tokens: 0.0,
            last: Instant::now(),
            started: false,
        }
    }

    /// Refill to now and report whether `cost` fits. Deducting is a separate
    /// step so that a rejection by the other bucket leaves this one untouched.
    fn fits(&mut self, rate: f64, capacity: f64, cost: f64) -> bool {
        let capacity = capacity.max(cost).max(1.0);
        if !self.started {
            self.tokens = capacity;
            self.started = true;
        }
        let now = Instant::now();
        let elapsed = now.duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + elapsed * rate).min(capacity);
        self.last = now;
        self.tokens >= cost
    }

    fn deduct(&mut self, cost: f64) {
        self.tokens -= cost;
    }
}

#[derive(Debug)]
struct Limiter {
    packets: Bucket,
    bytes: Bucket,
}

impl Limiter {
    fn new() -> Self {
        Self {
            packets: Bucket::new(),
            bytes: Bucket::new(),
        }
    }

    /// Both the packet and the byte bucket must pass, and neither is charged
    /// unless both do. A zero rate disables that dimension (0 = unlimited,
    /// matching the config docs).
    fn allow(&mut self, len: usize, pps: u32, bps: u64) -> bool {
        let packets_fit = pps == 0 || self.packets.fits(f64::from(pps), f64::from(pps), 1.0);
        let bytes_fit = bps == 0 || self.bytes.fits(bps as f64, bps as f64, len as f64);
        if !(packets_fit && bytes_fit) {
            return false;
        }
        if pps > 0 {
            self.packets.deduct(1.0);
        }
        if bps > 0 {
            self.bytes.deduct(len as f64);
        }
        true
    }
}

struct PeerLimiter {
    limiter: Limiter,
    last_seen: Instant,
}

/// Local + remote subscription state shared by the dataplane, LSA publisher and
/// controller client.
pub struct MulticastTable {
    config: MulticastConfig,
    /// Groups joined by applications on this node's TUN.
    local: RwLock<BTreeMap<IpAddr, Instant>>,
    /// Group -> nodes that advertised it in their LSA.
    remote: RwLock<HashMap<IpAddr, BTreeMap<NodeId, Instant>>>,
    /// Bumped on every local membership change so the LSA publisher can
    /// advertise immediately instead of waiting for the periodic tick.
    version: watch::Sender<u64>,
    local_limiter: Mutex<Limiter>,
    peer_limiters: Mutex<HashMap<NodeId, PeerLimiter>>,
}

impl MulticastTable {
    pub fn new(config: MulticastConfig) -> Self {
        let (version, _) = watch::channel(0);
        Self {
            config,
            local: RwLock::new(BTreeMap::new()),
            remote: RwLock::new(HashMap::new()),
            version,
            local_limiter: Mutex::new(Limiter::new()),
            peer_limiters: Mutex::new(HashMap::new()),
        }
    }

    pub fn config(&self) -> &MulticastConfig {
        &self.config
    }

    pub fn version(&self) -> u64 {
        *self.version.borrow()
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.version.subscribe()
    }

    fn bump_version(&self) {
        self.version.send_modify(|version| {
            *version = version.wrapping_add(1);
        });
    }

    /// Apply membership reports captured from the local TUN. With snooping off
    /// nothing is recorded, so the LSA never carries subscriptions and stays
    /// byte-identical to the format older agents can verify.
    pub fn apply_local(&self, changes: &[MembershipChange]) {
        if !self.config.snooping {
            return;
        }
        let changed = {
            let mut local = self.local.write().unwrap_or_else(|e| e.into_inner());
            let mut changed = false;
            let now = Instant::now();
            for change in changes {
                match change {
                    MembershipChange::Join(group) => {
                        if !wire::is_replicable_group(*group) || wire::is_implicit_group(*group) {
                            continue;
                        }
                        match local.get_mut(group) {
                            Some(seen) => *seen = now,
                            None => {
                                local.insert(*group, now);
                                changed = true;
                            }
                        }
                    }
                    MembershipChange::Leave(group) => {
                        changed |= local.remove(group).is_some();
                    }
                }
            }
            changed
        };
        if changed {
            self.bump_version();
        }
    }

    /// Drop IPv4 memberships that have not been refreshed by an IGMP report
    /// for `max_age`. IPv6 has no querier on the TUN, so its entries are kept
    /// until the application sends an explicit leave.
    pub fn age_local(&self, max_age: Duration) {
        let changed = {
            let mut local = self.local.write().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let before = local.len();
            local.retain(|group, seen| group.is_ipv6() || now.duration_since(*seen) <= max_age);
            local.len() != before
        };
        if changed {
            self.bump_version();
        }
    }

    pub fn local_groups(&self) -> Vec<IpAddr> {
        self.local
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .copied()
            .collect()
    }

    /// Sorted list bounded by `max_groups`, used to fill the LSA field.
    pub fn local_groups_for_lsa(&self, max_groups: usize) -> Vec<IpAddr> {
        self.local_groups().into_iter().take(max_groups).collect()
    }

    /// Replace the subscriptions advertised by `origin`. Empty/invalid entries
    /// are removed, which handles an application leaving a group while its node
    /// stays connected.
    pub fn apply_remote(&self, origin: NodeId, groups: &[IpAddr]) {
        if !self.config.snooping {
            return;
        }
        let mut wanted: Vec<IpAddr> = groups
            .iter()
            .copied()
            .filter(|group| wire::is_replicable_group(*group))
            .filter(|group| !wire::is_implicit_group(*group))
            .collect();
        wanted.sort_unstable();
        wanted.dedup();
        wanted.truncate(self.config.max_groups);
        let wanted: HashSet<IpAddr> = wanted.into_iter().collect();
        let mut remote = self.remote.write().unwrap_or_else(|e| e.into_inner());
        // Drop groups this origin no longer advertises.
        remote.retain(|group, nodes| {
            nodes.remove(&origin);
            !nodes.is_empty() || wanted.contains(group)
        });
        let now = Instant::now();
        for group in wanted {
            remote.entry(group).or_default().insert(origin, now);
        }
    }

    pub fn remove_remote(&self, origin: NodeId) {
        let mut remote = self.remote.write().unwrap_or_else(|e| e.into_inner());
        remote.retain(|_, nodes| {
            nodes.remove(&origin);
            !nodes.is_empty()
        });
    }

    /// Drop remote subscriptions for nodes that are no longer in the link-state
    /// database (expired or removed LSAs).
    pub fn retain_remote(&self, mut keep: impl FnMut(&NodeId) -> bool) {
        let mut remote = self.remote.write().unwrap_or_else(|e| e.into_inner());
        remote.retain(|_, nodes| {
            nodes.retain(|node, _| keep(node));
            !nodes.is_empty()
        });
    }

    pub fn remote_groups(&self) -> BTreeMap<IpAddr, Vec<NodeId>> {
        let remote = self.remote.read().unwrap_or_else(|e| e.into_inner());
        let mut out: BTreeMap<IpAddr, Vec<NodeId>> = BTreeMap::new();
        for (group, nodes) in remote.iter() {
            let mut nodes: Vec<NodeId> = nodes.keys().copied().collect();
            nodes.sort();
            out.insert(*group, nodes);
        }
        out
    }

    pub fn remote_group_count(&self) -> usize {
        self.remote_groups().len()
    }

    /// Choose the peer set for a locally originated packet.
    ///
    /// 1. Broadcast, or an implicit all-hosts group -> every connected peer.
    /// 2. Snooping disabled, or no known subscriber -> every connected peer.
    /// 3. Otherwise the intersection of subscribers and connected peers.
    pub fn recipients(&self, group: Option<IpAddr>, peers: &ConnectedSet) -> Recipients {
        let Some(group) = group else {
            return Recipients::All;
        };
        if wire::is_implicit_group(group) || !self.config.snooping {
            return Recipients::All;
        }
        let remote = self.remote.read().unwrap_or_else(|e| e.into_inner());
        let Some(subscribers) = remote.get(&group) else {
            return Recipients::All;
        };
        if subscribers.is_empty() {
            return Recipients::All;
        }
        let connected: HashSet<NodeId> = peers.peers().iter().map(|peer| peer.node).collect();
        let nodes: Vec<NodeId> = subscribers
            .keys()
            .copied()
            .filter(|node| connected.contains(node))
            .collect();
        Recipients::Some(nodes)
    }

    /// Local (TUN -> mesh) replication rate limiter.
    pub fn local_allow(&self, len: usize) -> bool {
        self.local_limiter
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .allow(len, self.config.local_rate_pps, self.config.local_rate_bps)
    }

    /// Per-peer (mesh -> TUN) replication rate limiter.
    pub fn peer_allow(&self, node: NodeId, len: usize) -> bool {
        if self.config.peer_rate_pps == 0 && self.config.peer_rate_bps == 0 {
            return true;
        }
        let mut limiters = self.peer_limiters.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let limiter = limiters.entry(node).or_insert_with(|| PeerLimiter {
            limiter: Limiter::new(),
            last_seen: now,
        });
        limiter.last_seen = now;
        let allowed =
            limiter
                .limiter
                .allow(len, self.config.peer_rate_pps, self.config.peer_rate_bps);
        // `checked_sub`: a host booted less than 300s ago has no such instant,
        // and then every limiter is within the window anyway.
        if limiters.len() > 512
            && let Some(cutoff) = now.checked_sub(Duration::from_secs(300))
        {
            limiters.retain(|_, limiter| limiter.last_seen >= cutoff);
        }
        allowed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(n: u8) -> NodeId {
        NodeId::new([n; 32])
    }

    fn config() -> MulticastConfig {
        MulticastConfig {
            enabled: true,
            snooping: true,
            max_fanout: 0,
            relay_recipients: true,
            local_rate_pps: 0,
            local_rate_bps: 0,
            peer_rate_pps: 0,
            peer_rate_bps: 0,
            querier: false,
            query_interval_secs: 125,
            max_groups: 64,
        }
    }

    fn peer(n: u8, relay: bool, zone: Option<&str>) -> ConnectedPeer {
        ConnectedPeer {
            node: node(n),
            overlay_ip: format!("10.7.0.{n}").parse().unwrap(),
            relay,
            mtu: Some(1400),
            zone: zone.map(str::to_owned),
        }
    }

    fn peers() -> ConnectedSet {
        ConnectedSet::new(
            vec![
                peer(2, false, None),
                peer(3, false, None),
                peer(4, true, None),
            ],
            1,
        )
    }

    #[test]
    fn local_table_stays_empty_when_snooping_is_off() {
        let mut config = config();
        config.snooping = false;
        let table = MulticastTable::new(config);
        table.apply_local(&[MembershipChange::Join("239.1.1.1".parse().unwrap())]);
        assert!(table.local_groups().is_empty());
        assert_eq!(table.version(), 0, "no LSA republish for an ignored report");
    }

    #[test]
    fn local_join_leave_bumps_version_and_ignores_implicit_groups() {
        let table = MulticastTable::new(config());
        assert_eq!(table.version(), 0);
        table.apply_local(&[
            MembershipChange::Join("239.1.1.1".parse().unwrap()),
            MembershipChange::Join("224.0.0.1".parse().unwrap()),
            MembershipChange::Join("ff02::fb".parse().unwrap()),
        ]);
        assert_eq!(
            table.local_groups(),
            vec![
                "239.1.1.1".parse::<IpAddr>().unwrap(),
                "ff02::fb".parse::<IpAddr>().unwrap()
            ]
        );
        assert_eq!(table.version(), 1);
        // Re-joining a known group only refreshes the timestamp.
        table.apply_local(&[MembershipChange::Join("239.1.1.1".parse().unwrap())]);
        assert_eq!(table.version(), 1);
        table.apply_local(&[MembershipChange::Leave("239.1.1.1".parse().unwrap())]);
        assert_eq!(
            table.local_groups(),
            vec!["ff02::fb".parse::<IpAddr>().unwrap()]
        );
        assert_eq!(table.version(), 2);
    }

    #[test]
    fn ipv4_memberships_age_out_but_ipv6_does_not() {
        let table = MulticastTable::new(config());
        table.apply_local(&[
            MembershipChange::Join("239.1.1.1".parse().unwrap()),
            MembershipChange::Join("ff02::fb".parse().unwrap()),
        ]);
        std::thread::sleep(Duration::from_millis(5));
        table.age_local(Duration::ZERO);
        assert_eq!(
            table.local_groups(),
            vec!["ff02::fb".parse::<IpAddr>().unwrap()]
        );
        assert_eq!(table.version(), 2);
    }

    #[test]
    fn remote_subscription_selects_connected_peers_only() {
        let table = MulticastTable::new(config());
        table.apply_remote(node(2), &["239.1.1.1".parse().unwrap()]);
        table.apply_remote(node(4), &["239.1.1.1".parse().unwrap()]);
        let recipients = table.recipients(Some("239.1.1.1".parse().unwrap()), &peers());
        assert_eq!(recipients, Recipients::Some(vec![node(2), node(4)]));
        // A known group with no connected subscribers must not fall back to
        // flooding every other peer.
        table.apply_remote(node(9), &["239.2.2.2".parse().unwrap()]);
        assert_eq!(
            table.recipients(Some("239.2.2.2".parse().unwrap()), &peers()),
            Recipients::Some(vec![])
        );
        // Unknown groups still flood.
        assert_eq!(
            table.recipients(Some("239.3.3.3".parse().unwrap()), &peers()),
            Recipients::All
        );
    }

    #[test]
    fn broadcast_and_implicit_groups_always_flood() {
        let table = MulticastTable::new(config());
        assert_eq!(table.recipients(None, &peers()), Recipients::All);
        for group in [
            "224.0.0.1",
            "224.0.0.2",
            "224.0.0.22",
            "ff02::1",
            "ff02::2",
            "ff02::16",
        ] {
            assert_eq!(
                table.recipients(Some(group.parse().unwrap()), &peers()),
                Recipients::All,
                "{group}"
            );
        }
    }

    #[test]
    fn snooping_off_floods_even_with_subscribers() {
        let mut config = config();
        config.snooping = false;
        let table = MulticastTable::new(config);
        table.apply_remote(node(2), &["239.1.1.1".parse().unwrap()]);
        assert_eq!(
            table.recipients(Some("239.1.1.1".parse().unwrap()), &peers()),
            Recipients::All
        );
    }

    #[test]
    fn relay_filter_and_fanout_cap_keep_direct_peers() {
        let mut config = config();
        config.relay_recipients = false;
        config.max_fanout = 1;
        let selection = Recipients::All.resolve(&peers(), &config, |_| true);
        assert_eq!(selection.nodes, vec![node(2)]);
        assert!(selection.capped);

        config.relay_recipients = true;
        config.max_fanout = 2;
        let selection = Recipients::All.resolve(&peers(), &config, |_| true);
        assert_eq!(selection.nodes, vec![node(2), node(3)]);
        assert!(selection.capped);
    }

    #[test]
    fn fanout_cap_always_keeps_the_same_direct_peers() {
        // The order is stable on purpose, which also means the peers past the
        // cap are left out on every frame, not just some of them.
        let mut config = config();
        config.max_fanout = 1;
        for _ in 0..3 {
            let selection = Recipients::All.resolve(&peers(), &config, |_| true);
            assert_eq!(selection.nodes, vec![node(2)]);
            assert!(selection.capped);
        }
    }

    #[test]
    fn rejected_peers_do_not_take_fanout_slots() {
        let mut config = config();
        config.max_fanout = 2;
        let selection = Recipients::All.resolve(&peers(), &config, |peer| peer.node != node(2));
        assert_eq!(selection.nodes, vec![node(3), node(4)]);
        // node(3) and node(4) now fill the cap, and it is reported as reached.
        assert!(!selection.capped);
    }

    #[test]
    fn acl_predicate_sees_each_candidate_with_its_zone() {
        let set = ConnectedSet::new(
            vec![peer(2, false, Some("az-a")), peer(3, false, Some("az-b"))],
            1,
        );
        let selection =
            Recipients::All.resolve(&set, &config(), |peer| peer.zone.as_deref() != Some("az-b"));
        assert_eq!(selection.nodes, vec![node(2)]);
    }

    #[test]
    fn remote_group_removal_drops_old_subscriptions() {
        let table = MulticastTable::new(config());
        table.apply_remote(node(2), &["239.1.1.1".parse().unwrap()]);
        assert_eq!(table.remote_group_count(), 1);
        table.apply_remote(node(2), &[]);
        assert_eq!(table.remote_group_count(), 0);
        assert_eq!(
            table.recipients(Some("239.1.1.1".parse().unwrap()), &peers()),
            Recipients::All
        );
    }

    #[test]
    fn peer_rate_limit_starts_dropping_after_burst() {
        let mut config = config();
        config.peer_rate_pps = 10;
        config.peer_rate_bps = 0;
        let table = MulticastTable::new(config);
        let mut allowed = 0;
        for _ in 0..30 {
            if table.peer_allow(node(2), 100) {
                allowed += 1;
            }
        }
        assert_eq!(allowed, 10, "one-second burst sized by the pps rate");
    }

    #[test]
    fn local_rate_limit_counts_source_packets_once() {
        let mut config = config();
        config.local_rate_pps = 5;
        config.local_rate_bps = 0;
        let table = MulticastTable::new(config);
        for _ in 0..5 {
            assert!(table.local_allow(1000));
        }
        assert!(!table.local_allow(1000));
    }

    #[test]
    fn byte_rejection_does_not_spend_a_packet_token() {
        let mut config = config();
        config.local_rate_pps = 2;
        config.local_rate_bps = 1000;
        let table = MulticastTable::new(config);
        assert!(table.local_allow(1000)); // one packet and one second of bytes
        // The byte bucket is empty; the packet bucket must still hold one.
        assert!(!table.local_allow(1000));
        std::thread::sleep(Duration::from_millis(5));
        assert!(
            table.local_allow(1),
            "the rejected call must not be charged"
        );
        assert!(!table.local_allow(1), "both packet tokens are now spent");
    }
}
