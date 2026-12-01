//! Lightweight dataplane counters exposed via /v1/status.

use std::sync::atomic::{AtomicU64, Ordering};

pub struct Stats {
    pub acl_denied: AtomicU64,
    pub acl_rejected: AtomicU64,
    pub spoof_dropped: AtomicU64,
    pub frag_reassembled: AtomicU64,
    pub frag_dropped: AtomicU64,
    pub qos_rate_limited: AtomicU64,
    pub queue_dropped: AtomicU64,
    pub delivered: AtomicU64,
    pub forwarded: AtomicU64,
    pub bytes_delivered: AtomicU64,
    pub bytes_forwarded: AtomicU64,
    pub route_miss: AtomicU64,
    pub ttl_expired: AtomicU64,
    pub datagram_too_large: AtomicU64,
    pub mtu_ptb_sent: AtomicU64,
    pub mtu_changes: AtomicU64,
    pub mtu_current: AtomicU64,
    pub relay_probe_failures: AtomicU64,
    pub relay_down_events: AtomicU64,
    pub relay_connect_failures: AtomicU64,
    pub route_persist_failures: AtomicU64,
    /// Locally originated packets replicated to at least one peer.
    pub mcast_replicated: AtomicU64,
    /// Copies actually handed to the transport.
    pub mcast_copies: AtomicU64,
    /// Inner IP bytes across copies actually sent (one increment per copy).
    pub mcast_bytes: AtomicU64,
    /// Replicated/broadcast packets delivered to the local TUN.
    pub mcast_delivered: AtomicU64,
    pub mcast_local_limited: AtomicU64,
    pub mcast_peer_limited: AtomicU64,
    pub mcast_fanout_capped: AtomicU64,
    pub mcast_skipped_control: AtomicU64,
    pub mcast_malformed_control: AtomicU64,
    pub mcast_skipped_scope: AtomicU64,
    pub mcast_no_recipients: AtomicU64,
    /// A frame carried FLAG_REPLICATED but had a unicast destination.
    pub mcast_bad_destination: AtomicU64,
    /// Per-QoS-class rate-limit drops (class index in the policy file).
    pub qos_class_limited: [AtomicU64; 64],
}

impl Default for Stats {
    fn default() -> Self {
        Self {
            acl_denied: AtomicU64::new(0),
            acl_rejected: AtomicU64::new(0),
            spoof_dropped: AtomicU64::new(0),
            frag_reassembled: AtomicU64::new(0),
            frag_dropped: AtomicU64::new(0),
            qos_rate_limited: AtomicU64::new(0),
            queue_dropped: AtomicU64::new(0),
            delivered: AtomicU64::new(0),
            forwarded: AtomicU64::new(0),
            bytes_delivered: AtomicU64::new(0),
            bytes_forwarded: AtomicU64::new(0),
            route_miss: AtomicU64::new(0),
            ttl_expired: AtomicU64::new(0),
            datagram_too_large: AtomicU64::new(0),
            mtu_ptb_sent: AtomicU64::new(0),
            mtu_changes: AtomicU64::new(0),
            mtu_current: AtomicU64::new(0),
            relay_probe_failures: AtomicU64::new(0),
            relay_down_events: AtomicU64::new(0),
            relay_connect_failures: AtomicU64::new(0),
            route_persist_failures: AtomicU64::new(0),
            mcast_replicated: AtomicU64::new(0),
            mcast_copies: AtomicU64::new(0),
            mcast_bytes: AtomicU64::new(0),
            mcast_delivered: AtomicU64::new(0),
            mcast_local_limited: AtomicU64::new(0),
            mcast_peer_limited: AtomicU64::new(0),
            mcast_fanout_capped: AtomicU64::new(0),
            mcast_skipped_control: AtomicU64::new(0),
            mcast_malformed_control: AtomicU64::new(0),
            mcast_skipped_scope: AtomicU64::new(0),
            mcast_no_recipients: AtomicU64::new(0),
            mcast_bad_destination: AtomicU64::new(0),
            qos_class_limited: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }
}

impl Stats {
    pub fn inc(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    pub fn qos_limited(&self, class: Option<usize>) {
        if let Some(class) = class
            && let Some(counter) = self.qos_class_limited.get(class)
        {
            Self::inc(counter);
        }
    }

    pub fn snapshot(&self) -> serde_json::Value {
        let per_class: serde_json::Map<String, serde_json::Value> = self
            .qos_class_limited
            .iter()
            .enumerate()
            .filter_map(|(idx, counter)| {
                let value = counter.load(Ordering::Relaxed);
                (value > 0).then(|| (idx.to_string(), serde_json::json!(value)))
            })
            .collect();
        serde_json::json!({
            "acl_denied": self.acl_denied.load(Ordering::Relaxed),
            "acl_rejected": self.acl_rejected.load(Ordering::Relaxed),
            "spoof_dropped": self.spoof_dropped.load(Ordering::Relaxed),
            "frag_reassembled": self.frag_reassembled.load(Ordering::Relaxed),
            "frag_dropped": self.frag_dropped.load(Ordering::Relaxed),
            "qos_rate_limited": self.qos_rate_limited.load(Ordering::Relaxed),
            "queue_dropped": self.queue_dropped.load(Ordering::Relaxed),
            "delivered": self.delivered.load(Ordering::Relaxed),
            "forwarded": self.forwarded.load(Ordering::Relaxed),
            "bytes_delivered": self.bytes_delivered.load(Ordering::Relaxed),
            "bytes_forwarded": self.bytes_forwarded.load(Ordering::Relaxed),
            "route_miss": self.route_miss.load(Ordering::Relaxed),
            "ttl_expired": self.ttl_expired.load(Ordering::Relaxed),
            "datagram_too_large": self.datagram_too_large.load(Ordering::Relaxed),
            "mtu_ptb_sent": self.mtu_ptb_sent.load(Ordering::Relaxed),
            "mtu_changes": self.mtu_changes.load(Ordering::Relaxed),
            "mtu_current": self.mtu_current.load(Ordering::Relaxed),
            "relay_probe_failures": self.relay_probe_failures.load(Ordering::Relaxed),
            "relay_down_events": self.relay_down_events.load(Ordering::Relaxed),
            "relay_connect_failures": self.relay_connect_failures.load(Ordering::Relaxed),
            "route_persist_failures": self.route_persist_failures.load(Ordering::Relaxed),
            "mcast_replicated": self.mcast_replicated.load(Ordering::Relaxed),
            "mcast_copies": self.mcast_copies.load(Ordering::Relaxed),
            "mcast_bytes": self.mcast_bytes.load(Ordering::Relaxed),
            "mcast_delivered": self.mcast_delivered.load(Ordering::Relaxed),
            "mcast_local_limited": self.mcast_local_limited.load(Ordering::Relaxed),
            "mcast_peer_limited": self.mcast_peer_limited.load(Ordering::Relaxed),
            "mcast_fanout_capped": self.mcast_fanout_capped.load(Ordering::Relaxed),
            "mcast_skipped_control": self.mcast_skipped_control.load(Ordering::Relaxed),
            "mcast_malformed_control": self.mcast_malformed_control.load(Ordering::Relaxed),
            "mcast_skipped_scope": self.mcast_skipped_scope.load(Ordering::Relaxed),
            "mcast_no_recipients": self.mcast_no_recipients.load(Ordering::Relaxed),
            "mcast_bad_destination": self.mcast_bad_destination.load(Ordering::Relaxed),
            "qos_class_limited": per_class,
        })
    }
}
