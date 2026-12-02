//! TUN dataplane: IP packets over iroh datagrams.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, bail};
use bytes::Bytes;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use tun_rs::{AsyncDevice, DeviceBuilder};

use crate::AgentState;
use crate::policy::{AclVerdict, QosVerdict};
use crate::transport::{InboundPacket, IrohTransport};
use crate::wire::{
    self, FLAG_REPLICATED, HEADER_LEN, MeshHeader, PacketInfo, decrement_ttl, flow_hash,
};
use stellaris_fib::FibEntry;
use stellaris_types::AclDirection;

/// Handle to the live TUN device for in-process address changes.
#[derive(Clone)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct DataplaneHandle {
    tun_name: String,
    prefix_len: u8,
    current: IpAddr,
}

impl DataplaneHandle {
    pub fn new(tun_name: String, prefix_len: u8, current: IpAddr) -> Self {
        Self {
            tun_name,
            prefix_len,
            current,
        }
    }

    pub fn current(&self) -> IpAddr {
        self.current
    }

    /// Move the TUN interface to `new_ip` in place. Existing sockets keep
    /// running; in-flight flows see a brief outage.
    pub fn reconfigure(&mut self, new_ip: IpAddr) -> anyhow::Result<()> {
        if new_ip == self.current {
            return Ok(());
        }
        if new_ip.is_ipv4() != self.current.is_ipv4() {
            bail!("changing the address family of a live TUN is not supported");
        }
        let old = self.current;
        if let Err(error) = self.set_address(new_ip) {
            let _ = self.set_address(old);
            return Err(error);
        }
        self.current = new_ip;
        Ok(())
    }

    fn set_address(&self, ip: IpAddr) -> anyhow::Result<()> {
        #[cfg(target_os = "linux")]
        {
            let cidr = format!("{ip}/{}", self.prefix_len);
            let v6 = ip.is_ipv6();
            let flush: &[&str] = if v6 {
                &[
                    "-6",
                    "addr",
                    "flush",
                    "dev",
                    &self.tun_name,
                    "scope",
                    "global",
                ]
            } else {
                &["addr", "flush", "dev", &self.tun_name, "scope", "global"]
            };
            run_ip(flush)?;
            let add: &[&str] = if v6 {
                &["-6", "addr", "add", &cidr, "dev", &self.tun_name, "nodad"]
            } else {
                &["addr", "add", &cidr, "dev", &self.tun_name]
            };
            run_ip(add)?;
            run_ip(&["link", "set", &self.tun_name, "up"])?;
            flush_route_cache();
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = ip;
            bail!("live overlay reconfiguration is implemented on Linux only")
        }
    }
}

#[cfg(target_os = "linux")]
fn run_ip(args: &[&str]) -> anyhow::Result<()> {
    let output = std::process::Command::new("ip")
        .args(args)
        .output()
        .with_context(|| format!("run ip {args:?}"))?;
    if !output.status.success() {
        bail!(
            "ip {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InboundAction {
    Deliver(Vec<u8>),
    Forward {
        next: stellaris_types::NodeId,
        frame: Bytes,
    },
    Drop(&'static str),
}

pub async fn start(
    state: AgentState,
    transport: Arc<IrohTransport>,
    mut inbound_rx: mpsc::Receiver<InboundPacket>,
) -> anyhow::Result<()> {
    let local_ip = wait_for_overlay(&state).await?;
    let tun_name = tun_name(&state);
    if !state.config.dataplane.advertise.is_empty() {
        crate::gateway::ensure_forwarding()?;
        if state.config.dataplane.nat {
            if matches!(state.config.network.cidr, ipnet::IpNet::V4(_)) {
                crate::gateway::ensure_nat(&state.config.network.cidr.to_string(), &tun_name)?;
                info!("subnet gateway NAT44 enabled");
            } else {
                crate::gateway::ensure_nat_v6(&state.config.network.cidr.to_string(), &tun_name)?;
                info!("subnet gateway NAT66 enabled");
            }
        }
        info!(
            prefixes = ?state.config.dataplane.advertise,
            "subnet gateway forwarding enabled"
        );
    }
    let prefix_len = state.config.network.cidr.prefix_len();
    // Start at the real path capacity rather than the configured TUN MTU. A
    // TUN larger than the path makes the kernel emit fragments the transport
    // will reject (and then answer with PTB), especially for ping/DF traffic.
    let initial_mtu = effective_mtu(
        state.config.dataplane.mtu,
        transport.max_datagram_size().unwrap_or(1200 + HEADER_LEN),
        local_ip.is_ipv6(),
    );
    let builder = DeviceBuilder::new().name(tun_name.clone()).mtu(initial_mtu);
    let dev = match local_ip {
        IpAddr::V4(ip) => builder
            .ipv4(ip, prefix_len, None)
            .build_async()
            .context("create TUN device (need root/CAP_NET_ADMIN)")?,
        IpAddr::V6(ip) => {
            let dev = builder
                .build_async()
                .context("create TUN device (need root/CAP_NET_ADMIN)")?;
            configure_ipv6(&tun_name, ip, prefix_len)?;
            dev
        }
    };
    let dev = Arc::new(dev);
    *state
        .dataplane_handle
        .lock()
        .unwrap_or_else(|e| e.into_inner()) =
        Some(DataplaneHandle::new(tun_name.clone(), prefix_len, local_ip));
    if state.config.multicast.enabled {
        if state.config.multicast.snooping {
            warn!(
                "multicast snooping is enabled: LSAs and controller snapshots will carry \
                 subscriptions, which nodes running an older version reject; upgrade every \
                 node before enabling it"
            );
        }
        spawn_multicast_link(dev.clone(), state.clone(), tun_name.clone());
        spawn_igmp_querier(dev.clone(), state.clone());
        spawn_multicast_maintenance(state.clone());
    }
    info!(
        tun = %tun_name,
        local = %local_ip,
        mtu = initial_mtu,
        "dataplane up"
    );

    spawn_mtu_monitor(
        dev.clone(),
        transport.clone(),
        state.config.dataplane.mtu,
        state.stats.clone(),
        state.local_overlay().is_some_and(|ip| ip.is_ipv6()),
    );
    spawn_route_reconciler(
        state.routes.clone(),
        tun_name.clone(),
        state.config.network.cidr,
        state.config.dataplane.allow_default_route,
        state.config.dataplane.replace_existing_routes,
        PathBuf::from(&state.config.node.state_dir).join("route-journal.json"),
    );

    let queue_depth = state.config.qos.queue_depth.unwrap_or(4096);
    let (egress_tx, egress_rx) = mpsc::channel::<EgressFrame>(queue_depth);
    {
        let transport = transport.clone();
        let per_priority = state.config.qos.queue_depth_per_priority;
        let queue_bytes = state.config.qos.queue_bytes;
        let queue_bytes_per_priority = state.config.qos.queue_bytes_per_priority;
        let policy = state.policy.clone();
        let stats = state.stats.clone();
        tokio::spawn(async move {
            egress_worker(
                egress_rx,
                transport,
                queue_depth,
                per_priority,
                queue_bytes,
                queue_bytes_per_priority,
                policy,
                stats,
            )
            .await;
        });
    }
    {
        let dev = dev.clone();
        let state = state.clone();
        tokio::spawn(async move {
            if let Err(e) = outbound_loop(dev, state, egress_tx).await {
                warn!(error = %e, "outbound loop stopped");
            }
        });
    }

    {
        let dev = dev.clone();
        let state = state.clone();
        let transport = transport.clone();
        tokio::spawn(async move {
            while let Some(inbound) = inbound_rx.recv().await {
                handle_inbound(&state, &dev, &transport, inbound).await;
            }
        });
    }

    Ok(())
}

#[cfg(target_os = "linux")]
fn configure_ipv6(tun: &str, ip: std::net::Ipv6Addr, prefix: u8) -> anyhow::Result<()> {
    let status = std::process::Command::new("ip")
        .args([
            "-6",
            "addr",
            "replace",
            &format!("{ip}/{prefix}"),
            "dev",
            tun,
        ])
        .status()?;
    if !status.success() {
        anyhow::bail!("ip -6 addr replace {ip}/{prefix} dev {tun} failed");
    }
    let status = std::process::Command::new("ip")
        .args(["link", "set", tun, "up"])
        .status()?;
    if !status.success() {
        anyhow::bail!("ip link set {tun} up failed");
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn configure_ipv6(tun: &str, ip: std::net::Ipv6Addr, prefix: u8) -> anyhow::Result<()> {
    let status = std::process::Command::new("ifconfig")
        .args([tun, "inet6", &format!("{ip}/{prefix}"), "up"])
        .status()?;
    if !status.success() {
        anyhow::bail!("ifconfig {tun} inet6 failed");
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn configure_ipv6(_tun: &str, _ip: std::net::Ipv6Addr, _prefix: u8) -> anyhow::Result<()> {
    anyhow::bail!("IPv6 TUN is supported on Linux/macOS only")
}

/// Give the TUN a stable, identity-derived IPv6 link-local address and make
/// it the only link-local address. IPv6 link-scoped multicast (mDNS, MLD) uses
/// this address as its source; peers can validate it against the NodeId.
#[cfg(target_os = "linux")]
fn configure_multicast_link(tun: &str, node: stellaris_types::NodeId) -> anyhow::Result<()> {
    // Stop the kernel from generating a random stable-privacy address.
    let _ = run_ip(&["link", "set", tun, "addrgenmode", "none"]);
    // A freshly created TUN may not have IPv6 enabled yet. Flushing is best
    // effort; adding the address is what matters.
    let _ = run_ip(&["-6", "addr", "flush", "dev", tun, "scope", "link"]);
    let link_local = wire::link_local_for(node);
    run_ip(&[
        "-6",
        "addr",
        "add",
        &format!("{link_local}/64"),
        "dev",
        tun,
        "nodad",
    ])?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
#[allow(dead_code)]
fn configure_multicast_link(_tun: &str, _node: stellaris_types::NodeId) -> anyhow::Result<()> {
    // macOS utun has no multicast support; IP multicast is a Linux dataplane
    // feature. Keep the rest of the dataplane working.
    Ok(())
}

/// Install the synthetic link-local address once the TUN MTU is large enough.
///
/// Linux removes an interface's IPv6 state when its MTU drops below the IPv6
/// minimum (1280), so a TUN that starts at a conservative 1200 bytes cannot
/// carry IPv6 at all. The MTU monitor raises it after the underlay path is
/// known; this task retries the address configuration whenever that happens
/// and notices a later regression to a smaller MTU.
fn spawn_multicast_link(dev: Arc<AsyncDevice>, state: AgentState, tun_name: String) {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (dev, state, tun_name);
    }
    #[cfg(target_os = "linux")]
    {
        let node = state.node_id;
        tokio::spawn(async move {
            let mut configured = false;
            let mut warned = false;
            loop {
                let mtu = dev.mtu().unwrap_or(0);
                if mtu >= 1280 {
                    if !configured {
                        match configure_multicast_link(&tun_name, node) {
                            Ok(()) => {
                                configured = true;
                                warned = false;
                                debug!(
                                    tun = %tun_name,
                                    link_local = %wire::link_local_for(node),
                                    "multicast link-local configured"
                                );
                            }
                            Err(e) => {
                                debug!(tun = %tun_name, error = %e, "link-local retry failed")
                            }
                        }
                    }
                } else if configured {
                    configured = false;
                    warn!(
                        tun = %tun_name,
                        mtu,
                        "TUN MTU is below 1280; IPv6 multicast is disabled until it recovers"
                    );
                } else if !warned && mtu > 0 {
                    warned = true;
                    debug!(
                        tun = %tun_name,
                        mtu,
                        "IPv6 multicast needs an MTU of at least 1280; waiting for path MTU discovery"
                    );
                }
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        });
    }
}

/// Inject an IGMPv2 General Query so the kernel re-reports the memberships it
/// already has. Linux only sends unsolicited reports around join time, so
/// without this an agent restart would silently lose the local table.
fn spawn_igmp_querier(dev: Arc<AsyncDevice>, state: AgentState) {
    if !cfg!(target_os = "linux") {
        // macOS utun has no multicast support; injecting IGMP would be noise.
        return;
    }
    if !state.config.multicast.snooping || !state.config.multicast.querier {
        return;
    }
    if !matches!(state.config.network.cidr, ipnet::IpNet::V4(_)) {
        return;
    }
    let interval = state.config.multicast.query_interval_secs.max(10);
    tokio::spawn(async move {
        // Give the TUN and the kernel's IGMP state a moment to settle.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        loop {
            let query = wire::igmp_general_query();
            if let Err(e) = dev.send(&query).await {
                debug!(error = %e, "failed to inject IGMP general query");
            }
            tokio::time::sleep(std::time::Duration::from_secs(interval)).await;
        }
    });
}

/// Age IPv4 memberships. Only meaningful when the querier refreshes them.
fn spawn_multicast_maintenance(state: AgentState) {
    if !state.config.multicast.snooping || !state.config.multicast.querier {
        return;
    }
    let max_age = std::time::Duration::from_secs(
        state.config.multicast.query_interval_secs.saturating_mul(3),
    );
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(30));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            state.multicast.age_local(max_age);
        }
    });
}

fn tun_name(state: &AgentState) -> String {
    if cfg!(target_os = "macos") {
        let configured = &state.config.dataplane.tun_name;
        if configured.starts_with("utun")
            && configured.len() > 4
            && configured[4..].chars().all(|c| c.is_ascii_digit())
        {
            configured.clone()
        } else {
            // tun-rs 2.8 requires utunN (a bare "utun" fails to parse).
            "utun42".to_string()
        }
    } else {
        state.config.dataplane.tun_name.clone()
    }
}

async fn wait_for_overlay(state: &AgentState) -> anyhow::Result<IpAddr> {
    if let Some(ip) = state.local_overlay() {
        return Ok(ip);
    }
    if state.config.node.ipam != stellaris_types::IpamMode::Auto {
        return local_ip(state);
    }
    // The control client runs concurrently and stores the credential before
    // the data plane starts.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        if let Some(ip) = state.local_overlay() {
            return Ok(ip);
        }
    }
    anyhow::bail!("timed out waiting for a controller-allocated overlay address")
}

fn local_ip(state: &AgentState) -> anyhow::Result<IpAddr> {
    state.local_overlay().ok_or_else(|| {
        anyhow::anyhow!(
            "no overlay address yet: set node.overlay_ip or use node.ipam = \"auto\" with a controller"
        )
    })
}

fn spawn_route_reconciler(
    routes: Arc<stellaris_routing::RouteEngine>,
    tun_name: String,
    overlay: ipnet::IpNet,
    allow_default_route: bool,
    replace_existing_routes: bool,
    journal_path: PathBuf,
) {
    let guard = Arc::new(InstalledRoutes::new(tun_name.clone(), journal_path));
    tokio::spawn(async move {
        let mut changed = routes.subscribe();
        loop {
            let desired: std::collections::BTreeSet<ipnet::IpNet> = routes
                .routes(stellaris_routing::RouteView::Rib)
                .into_iter()
                .map(|r| r.prefix)
                .filter(|p| !overlay.contains(&p.network()))
                .filter(|p| {
                    if is_default_prefix(p) && !allow_default_route {
                        warn!(%p, "refusing to install a default route without dataplane.allow_default_route");
                        false
                    } else {
                        true
                    }
                })
                .collect();

            let installed = {
                let guard = guard.prefixes.lock().unwrap_or_else(|e| e.into_inner());
                guard.clone()
            };
            for prefix in desired.difference(&installed).copied().collect::<Vec<_>>() {
                match route_state(prefix, &tun_name) {
                    RouteState::Free | RouteState::Ours => {
                        if guard.install(prefix, false) {
                            guard
                                .prefixes
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(prefix);
                        }
                    }
                    RouteState::Foreign if replace_existing_routes => {
                        warn!(%prefix, "replacing a foreign OS route (dataplane.replace_existing_routes)");
                        if guard.install(prefix, true) {
                            guard
                                .prefixes
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(prefix);
                        }
                    }
                    RouteState::Foreign => {
                        warn!(%prefix, "OS route conflict, skipping (see dataplane.replace_existing_routes)");
                    }
                }
            }
            for prefix in installed.difference(&desired).copied().collect::<Vec<_>>() {
                guard.remove(prefix);
            }
            tokio::select! {
                result = changed.changed() => {
                    if result.is_err() {
                        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    }
                }
                _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {}
            }
        }
    });
}

/// Routes we install are tagged with a private protocol number so that route
/// ownership can be checked and only our routes are removed.
#[cfg(target_os = "linux")]
const ROUTE_PROTO: &str = "240";

#[allow(dead_code)] // variants are only constructed by the Linux route probe
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RouteState {
    /// No route for this prefix exists.
    Free,
    /// The existing route was installed by us (proto tag + TUN device).
    Ours,
    /// Somebody else owns this prefix.
    Foreign,
}

fn is_default_prefix(prefix: &ipnet::IpNet) -> bool {
    prefix.prefix_len() == 0
}

/// Parse `ip route show <prefix>` output into an ownership decision.
#[cfg(target_os = "linux")]
fn route_state_from(tun: &str, output: &str) -> RouteState {
    let mut seen = false;
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        seen = true;
        if route_field_is(line, "dev", tun) && route_field_is(line, "proto", ROUTE_PROTO) {
            return RouteState::Ours;
        }
    }
    if seen {
        RouteState::Foreign
    } else {
        RouteState::Free
    }
}

#[cfg(target_os = "linux")]
fn route_state(prefix: ipnet::IpNet, tun: &str) -> RouteState {
    let mut command = std::process::Command::new("ip");
    if matches!(prefix, ipnet::IpNet::V6(_)) {
        command.arg("-6");
    }
    let output = command
        .args(["route", "show", &prefix.to_string()])
        .output();
    match output {
        Ok(out) if out.status.success() => {
            route_state_from(tun, &String::from_utf8_lossy(&out.stdout))
        }
        Ok(out) => {
            debug!(%prefix, code = ?out.status.code(), "ip route show failed; skipping");
            RouteState::Foreign
        }
        Err(e) => {
            debug!(%prefix, error = %e, "failed to spawn ip route show; skipping");
            RouteState::Foreign
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn route_state(_prefix: ipnet::IpNet, _tun: &str) -> RouteState {
    // Ownership tagging is Linux-only; other platforms keep the previous
    // behaviour and only rely on the device when removing.
    RouteState::Free
}

/// A route that was replaced with `replace_existing_routes`. The original
/// `ip route show` lines are journaled before the TUN route is installed so a
/// crash can restore the host route on the next start.
#[cfg(target_os = "linux")]
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct RouteJournal {
    entries: Vec<RouteJournalEntry>,
}

#[cfg(target_os = "linux")]
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct RouteJournalEntry {
    prefix: String,
    lines: Vec<String>,
}

/// Owns installed OS routes, restores replaced foreign routes, and journaled
/// crash recovery.
struct InstalledRoutes {
    tun: String,
    prefixes: Mutex<std::collections::BTreeSet<ipnet::IpNet>>,
    backup: Mutex<BTreeMap<ipnet::IpNet, Vec<String>>>,
    journal: PathBuf,
}

impl InstalledRoutes {
    fn new(tun: String, journal: PathBuf) -> Self {
        let routes = Self {
            tun,
            prefixes: Mutex::new(std::collections::BTreeSet::new()),
            backup: Mutex::new(BTreeMap::new()),
            journal,
        };
        #[cfg(target_os = "linux")]
        {
            routes.recover_journal();
            routes.remove_orphans();
        }
        routes
    }

    fn install(&self, prefix: ipnet::IpNet, foreign: bool) -> bool {
        if foreign {
            let lines = capture_os_route(prefix, &self.tun);
            self.backup
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(prefix, lines);
            // Journal before touching the host route: a crash between these
            // two steps can still restore the original on next start.
            self.save_journal();
        }
        let ok = install_os_route(prefix, &self.tun);
        if !ok && foreign {
            self.backup
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&prefix);
            self.save_journal();
        }
        ok
    }

    fn remove(&self, prefix: ipnet::IpNet) {
        remove_os_route(prefix, &self.tun);
        let saved = self
            .backup
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&prefix);
        if let Some(lines) = saved {
            restore_os_route(prefix, &lines);
        }
        self.prefixes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&prefix);
        self.save_journal();
    }

    #[cfg(target_os = "linux")]
    fn save_journal(&self) {
        let entries: Vec<RouteJournalEntry> = self
            .backup
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(prefix, lines)| RouteJournalEntry {
                prefix: prefix.to_string(),
                lines: lines.clone(),
            })
            .collect();
        if entries.is_empty() {
            let _ = std::fs::remove_file(&self.journal);
            return;
        }
        let journal = RouteJournal { entries };
        let Ok(bytes) = serde_json::to_vec_pretty(&journal) else {
            return;
        };
        let _ = crate::fsutil::write_atomic(&self.journal, &bytes);
    }

    #[cfg(not(target_os = "linux"))]
    fn save_journal(&self) {}

    #[cfg(target_os = "linux")]
    fn recover_journal(&self) {
        let Ok(bytes) = std::fs::read(&self.journal) else {
            return;
        };
        let journal: RouteJournal = match serde_json::from_slice(&bytes) {
            Ok(journal) => journal,
            Err(e) => {
                warn!(path = %self.journal.display(), error = %e, "ignoring corrupt route journal");
                let _ = std::fs::remove_file(&self.journal);
                return;
            }
        };
        for entry in journal.entries {
            let Ok(prefix) = entry.prefix.parse::<ipnet::IpNet>() else {
                continue;
            };
            remove_os_route(prefix, &self.tun);
            if !entry.lines.is_empty() {
                info!(%prefix, "restoring host route replaced before crash");
                restore_os_route(prefix, &entry.lines);
            }
        }
        let _ = std::fs::remove_file(&self.journal);
    }

    #[cfg(not(target_os = "linux"))]
    #[allow(dead_code)]
    fn recover_journal(&self) {}

    /// Remove proto-240 routes left by a previous process when there was no
    /// journal (e.g. crash after install of a previously-free prefix).
    #[cfg(target_os = "linux")]
    fn remove_orphans(&self) {
        for family in ["-4", "-6"] {
            let output = std::process::Command::new("ip")
                .args([family, "route", "show", "proto", ROUTE_PROTO])
                .output();
            let Ok(output) = output else { continue };
            if !output.status.success() {
                continue;
            }
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                if !route_field_is(line, "dev", &self.tun) {
                    continue;
                }
                let Some(prefix) = line.split_whitespace().next() else {
                    continue;
                };
                let Ok(prefix) = prefix.parse::<ipnet::IpNet>() else {
                    continue;
                };
                debug!(%prefix, tun = %self.tun, "removing orphaned OS route");
                remove_os_route(prefix, &self.tun);
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    #[allow(dead_code)]
    fn remove_orphans(&self) {}
}

impl Drop for InstalledRoutes {
    fn drop(&mut self) {
        let prefixes: Vec<_> = self
            .prefixes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .copied()
            .collect();
        for prefix in prefixes {
            self.remove(prefix);
        }
        let _ = std::fs::remove_file(&self.journal);
    }
}

/// True when a whitespace token sequence contains `field value` as adjacent
/// tokens. Unlike substring matching this cannot confuse `stellaris0` with
/// `stellaris0x` or `proto 240` with `proto 2400`.
#[cfg(target_os = "linux")]
fn route_field_is(line: &str, field: &str, value: &str) -> bool {
    let mut tokens = line.split_whitespace();
    while let Some(token) = tokens.next() {
        if token == field {
            return tokens.next() == Some(value);
        }
    }
    false
}

#[cfg(target_os = "linux")]
fn capture_os_route(prefix: ipnet::IpNet, tun: &str) -> Vec<String> {
    let mut command = std::process::Command::new("ip");
    if matches!(prefix, ipnet::IpNet::V6(_)) {
        command.arg("-6");
    }
    let output = command
        .args(["route", "show", &prefix.to_string()])
        .output();
    let Ok(output) = output else {
        warn!(%prefix, "failed to capture the route being replaced");
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && !(route_field_is(line, "dev", tun) && route_field_is(line, "proto", ROUTE_PROTO))
        })
        .map(str::to_string)
        .collect()
}

#[cfg(not(target_os = "linux"))]
fn capture_os_route(_prefix: ipnet::IpNet, _tun: &str) -> Vec<String> {
    Vec::new()
}

#[cfg(target_os = "linux")]
fn restore_os_route(prefix: ipnet::IpNet, lines: &[String]) {
    for line in lines {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.is_empty() || route_field_is(line, "proto", ROUTE_PROTO) {
            continue;
        }
        let mut command = std::process::Command::new("ip");
        if matches!(prefix, ipnet::IpNet::V6(_)) {
            command.arg("-6");
        }
        let status = command.args(["route", "replace"]).args(&tokens).status();
        match status {
            Ok(s) if s.success() => {}
            Ok(s) => warn!(%prefix, code = ?s.code(), "failed to restore replaced host route"),
            Err(e) => warn!(%prefix, error = %e, "failed to start ip route restore"),
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn restore_os_route(_prefix: ipnet::IpNet, _lines: &[String]) {}

#[cfg(target_os = "linux")]
fn install_os_route(prefix: ipnet::IpNet, tun: &str) -> bool {
    let mut command = std::process::Command::new("ip");
    if matches!(prefix, ipnet::IpNet::V6(_)) {
        command.arg("-6");
    }
    let status = command
        .args([
            "route",
            "replace",
            &prefix.to_string(),
            "dev",
            tun,
            "proto",
            ROUTE_PROTO,
        ])
        .status();
    match status {
        Ok(s) if s.success() => true,
        Ok(s) => {
            warn!(%prefix, %tun, code = ?s.code(), "ip route replace failed");
            false
        }
        Err(e) => {
            warn!(%prefix, error = %e, "failed to spawn ip route");
            false
        }
    }
}

#[cfg(target_os = "linux")]
fn remove_os_route(prefix: ipnet::IpNet, tun: &str) {
    let mut command = std::process::Command::new("ip");
    if matches!(prefix, ipnet::IpNet::V6(_)) {
        command.arg("-6");
    }
    let _ = command
        .args([
            "route",
            "del",
            &prefix.to_string(),
            "dev",
            tun,
            "proto",
            ROUTE_PROTO,
        ])
        .status();
}

#[cfg(target_os = "macos")]
fn install_os_route(prefix: ipnet::IpNet, tun: &str) -> bool {
    let family = if matches!(prefix, ipnet::IpNet::V6(_)) {
        "-inet6"
    } else {
        "-inet"
    };
    let status = std::process::Command::new("route")
        .args([
            "-n",
            "add",
            family,
            "-net",
            &prefix.to_string(),
            "-interface",
            tun,
        ])
        .status();
    match &status {
        Ok(s) if s.success() => {}
        Ok(s) => warn!(%prefix, %tun, code = ?s.code(), "macOS route add failed"),
        Err(e) => warn!(%prefix, %tun, error = %e, "failed to spawn macOS route"),
    }
    matches!(status, Ok(s) if s.success())
}

#[cfg(target_os = "macos")]
fn remove_os_route(prefix: ipnet::IpNet, tun: &str) {
    let family = if matches!(prefix, ipnet::IpNet::V6(_)) {
        "-inet6"
    } else {
        "-inet"
    };
    let status = std::process::Command::new("route")
        .args([
            "-n",
            "delete",
            family,
            "-net",
            &prefix.to_string(),
            "-interface",
            tun,
        ])
        .status();
    match status {
        Ok(s) if s.success() => {}
        Ok(s) => warn!(%prefix, %tun, code = ?s.code(), "macOS route delete failed"),
        Err(e) => warn!(%prefix, %tun, error = %e, "failed to spawn macOS route delete"),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn install_os_route(_prefix: ipnet::IpNet, _tun: &str) -> bool {
    false
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn remove_os_route(_prefix: ipnet::IpNet, _tun: &str) {}

/// Effective TUN MTU for a given underlay datagram limit.
///
/// IPv6 links must carry at least 1280-byte packets; shrinking the TUN below
/// that would silently disable IPv6, so we clamp and keep generating PTBs via
/// the path-MTU logic instead.
fn effective_mtu(configured_max: u16, max_datagram: usize, ipv6: bool) -> u16 {
    let floor = if ipv6 { 1280 } else { 576 };
    // `max_datagram` is the QUIC application datagram limit; the mesh header
    // is the only extra overhead before the inner IP packet. Keep this in sync
    // with `path_mtu`, which uses the same subtraction.
    max_datagram
        .saturating_sub(HEADER_LEN)
        .min(configured_max as usize)
        .max(floor as usize) as u16
}

#[cfg(target_os = "linux")]
fn flush_route_cache() {
    let _ = std::process::Command::new("ip")
        .args(["route", "flush", "cache"])
        .status();
}

#[cfg(not(target_os = "linux"))]
fn flush_route_cache() {}

fn spawn_mtu_monitor(
    dev: Arc<AsyncDevice>,
    transport: Arc<IrohTransport>,
    configured_max: u16,
    stats: Arc<crate::stats::Stats>,
    ipv6: bool,
) {
    tokio::spawn(async move {
        // Before the first connection the real path is unknown; start
        // conservatively so the TUN never begins larger than the path.
        let initial_datagram = transport.max_datagram_size().unwrap_or(1200 + HEADER_LEN);
        let mut current = effective_mtu(configured_max, initial_datagram, ipv6);
        stats
            .mtu_current
            .store(u64::from(current), std::sync::atomic::Ordering::Relaxed);
        let mut warned = false;
        // QUIC's initial datagram size is conservative and can dip to ~1200
        // when a path is revalidated. Lowering the TUN MTU immediately makes it
        // flap and leaves stale PMTU entries in the kernel route cache, so only
        // accept a smaller value after it has persisted for a minute.
        const LOWER_AFTER_SAMPLES: u32 = 30;
        let mut low_streak = 0u32;
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let Some(max) = transport.max_datagram_size() else {
                continue;
            };
            let target = effective_mtu(configured_max, max, ipv6);
            if ipv6 && max < 1280 + HEADER_LEN + 32 && !warned {
                warned = true;
                warn!(
                    underlay_max = max,
                    "IPv6 requires at least 1280-byte packets; TUN MTU held at 1280 and oversized packets rely on PTB/MSS"
                );
            }
            if target < current {
                low_streak = low_streak.saturating_add(1);
                if low_streak < LOWER_AFTER_SAMPLES {
                    continue;
                }
            } else {
                low_streak = 0;
            }
            if target != current {
                let raised = target > current;
                match dev.set_mtu(target) {
                    Ok(()) => {
                        info!(from = current, to = target, "TUN MTU adjusted");
                        current = target;
                        stats
                            .mtu_current
                            .store(u64::from(target), std::sync::atomic::Ordering::Relaxed);
                        crate::stats::Stats::inc(&stats.mtu_changes);
                        if raised {
                            // PMTUD may have cached the old, smaller MTU.
                            flush_route_cache();
                        }
                    }
                    Err(e) => debug!(error = %e, target, "failed to adjust TUN MTU"),
                }
            }
        }
    });
}

/// A replicated frame carries one copy of the bytes for a list of peers. It
/// occupies a single egress queue slot, so a broadcast cannot fill the queue
/// with N copies.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Next {
    One(stellaris_types::NodeId),
    Many(Vec<stellaris_types::NodeId>),
}

impl Next {
    fn nodes(&self) -> &[stellaris_types::NodeId] {
        match self {
            Self::One(node) => std::slice::from_ref(node),
            Self::Many(nodes) => nodes,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum OutboundDecision {
    Unicast {
        next: stellaris_types::NodeId,
        frame: Bytes,
        priority: i32,
        class: Option<usize>,
    },
    Replicate {
        frame: Bytes,
        recipients: Vec<stellaris_types::NodeId>,
        priority: i32,
        class: Option<usize>,
    },
}

#[derive(Debug)]
struct EgressFrame {
    next: Next,
    frame: Bytes,
    priority: i32,
    class: Option<usize>,
    sequence: u64,
}

impl EgressFrame {
    /// Bytes this frame puts on the wire. A replicated frame is stored once
    /// but sent once per recipient, so queue byte limits must see the copies.
    fn wire_bytes(&self) -> usize {
        self.frame.len() * self.next.nodes().len()
    }
}

impl PartialEq for EgressFrame {
    fn eq(&self, other: &Self) -> bool {
        self.priority == other.priority && self.sequence == other.sequence
    }
}
impl Eq for EgressFrame {}
impl Ord for EgressFrame {
    fn cmp(&self, other: &Self) -> Ordering {
        self.priority
            .cmp(&other.priority)
            // Higher priority first; earlier sequence first for equal priority.
            .then_with(|| other.sequence.cmp(&self.sequence))
    }
}
impl PartialOrd for EgressFrame {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[allow(clippy::too_many_arguments)]
async fn egress_worker(
    mut rx: mpsc::Receiver<EgressFrame>,
    transport: Arc<IrohTransport>,
    queue_depth: usize,
    per_priority_depth: Option<usize>,
    queue_bytes: Option<usize>,
    queue_bytes_per_priority: Option<usize>,
    policy: Arc<std::sync::RwLock<crate::policy::Policy>>,
    stats: Arc<crate::stats::Stats>,
) {
    let mut queue = BinaryHeap::new();
    let mut by_priority: std::collections::BTreeMap<i32, usize> = std::collections::BTreeMap::new();
    let mut bytes_by_priority: std::collections::BTreeMap<i32, usize> =
        std::collections::BTreeMap::new();
    let mut by_class: std::collections::BTreeMap<usize, usize> = std::collections::BTreeMap::new();
    let mut bytes_by_class: std::collections::BTreeMap<usize, usize> =
        std::collections::BTreeMap::new();
    let mut queued_bytes = 0usize;
    let push = |queue: &mut BinaryHeap<EgressFrame>,
                counts: &mut std::collections::BTreeMap<i32, usize>,
                byte_counts: &mut std::collections::BTreeMap<i32, usize>,
                class_counts: &mut std::collections::BTreeMap<usize, usize>,
                class_bytes: &mut std::collections::BTreeMap<usize, usize>,
                queued_bytes: &mut usize,
                frame: EgressFrame| {
        let current = counts.get(&frame.priority).copied().unwrap_or(0);
        let full_priority = per_priority_depth.is_some_and(|cap| current >= cap);
        let current_bytes = byte_counts.get(&frame.priority).copied().unwrap_or(0);
        let frame_bytes = frame.wire_bytes();
        let full_priority_bytes =
            queue_bytes_per_priority.is_some_and(|cap| current_bytes + frame_bytes > cap);
        let full_bytes = queue_bytes.is_some_and(|cap| *queued_bytes + frame_bytes > cap);
        let class_full = frame.class.is_some_and(|class| {
            policy
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .class_queue_caps(class)
                .is_some_and(|(depth, bytes)| {
                    depth.is_some_and(|cap| class_counts.get(&class).copied().unwrap_or(0) >= cap)
                        || bytes.is_some_and(|cap| {
                            class_bytes.get(&class).copied().unwrap_or(0) + frame_bytes > cap
                        })
                })
        });
        if queue.len() >= queue_depth
            || full_priority
            || full_priority_bytes
            || full_bytes
            || class_full
        {
            crate::stats::Stats::inc(&stats.queue_dropped);
            return;
        }
        *counts.entry(frame.priority).or_default() += 1;
        *byte_counts.entry(frame.priority).or_default() += frame_bytes;
        if let Some(class) = frame.class {
            *class_counts.entry(class).or_default() += 1;
            *class_bytes.entry(class).or_default() += frame_bytes;
        }
        *queued_bytes += frame_bytes;
        queue.push(frame);
    };
    loop {
        if queue.is_empty() {
            let Some(frame) = rx.recv().await else {
                break;
            };
            push(
                &mut queue,
                &mut by_priority,
                &mut bytes_by_priority,
                &mut by_class,
                &mut bytes_by_class,
                &mut queued_bytes,
                frame,
            );
        }
        tokio::select! {
            frame = rx.recv() => {
                if let Some(frame) = frame {
                    push(
                &mut queue,
                &mut by_priority,
                &mut bytes_by_priority,
                &mut by_class,
                &mut bytes_by_class,
                &mut queued_bytes,
                frame,
            );
                } else {
                    while let Some(frame) = queue.pop() {
                        send_egress(&transport, &stats, frame).await;
                    }
                    break;
                }
            }
            Some(frame) = async { queue.pop() } => {
                if let Some(count) = by_priority.get_mut(&frame.priority) {
                    *count = count.saturating_sub(1);
                }
                if let Some(bytes) = bytes_by_priority.get_mut(&frame.priority) {
                    *bytes = bytes.saturating_sub(frame.wire_bytes());
                }
                if let Some(class) = frame.class {
                    if let Some(count) = by_class.get_mut(&class) {
                        *count = count.saturating_sub(1);
                    }
                    if let Some(bytes) = bytes_by_class.get_mut(&class) {
                        *bytes = bytes.saturating_sub(frame.wire_bytes());
                    }
                }
                queued_bytes = queued_bytes.saturating_sub(frame.wire_bytes());
                send_egress(&transport, &stats, frame).await;
            }
        }
    }
}

async fn send_egress(transport: &IrohTransport, stats: &crate::stats::Stats, frame: EgressFrame) {
    let replicated = matches!(frame.next, Next::Many(_));
    for node in frame.next.nodes() {
        match transport.send(*node, frame.frame.clone()).await {
            Ok(()) => {
                if replicated {
                    crate::stats::Stats::inc(&stats.mcast_copies);
                    stats.mcast_bytes.fetch_add(
                        frame.frame.len().saturating_sub(HEADER_LEN) as u64,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
            }
            Err(e) => {
                if is_datagram_too_large(&e) {
                    crate::stats::Stats::inc(&stats.datagram_too_large);
                }
                debug!(peer = %node.short(), error = %e, "egress send failed");
            }
        }
    }
}

fn outbound_ptb(
    state: &AgentState,
    packet: &[u8],
    next: stellaris_types::NodeId,
) -> Option<Vec<u8>> {
    let v6 = packet.first().is_some_and(|b| b >> 4 == 6);
    let df = packet.len() >= 8 && packet[0] >> 4 == 4 && packet[6] & 0x40 != 0;
    if !v6 && !df {
        return None;
    }
    let peer = state.peers.get(&next)?;
    let mtu = path_mtu(state, Some(&peer), packet);
    if packet.len() <= mtu as usize {
        return None;
    }
    // Present the PTB as coming from the next-hop overlay address, as a
    // downstream router would. Writing it with our own source address makes
    // the kernel discard the self-generated ICMP error.
    wire::icmp_too_big(packet, mtu, peer.overlay_ip, &state.config.network.cidr)
}

async fn outbound_loop(
    dev: Arc<AsyncDevice>,
    state: AgentState,
    egress_tx: mpsc::Sender<EgressFrame>,
) -> anyhow::Result<()> {
    let mut buf = vec![0u8; 65535];
    let mut sequence = 0u64;
    loop {
        let n = dev.recv(&mut buf).await.context("TUN recv")?;
        if n == 0 {
            continue;
        }
        let decision = match route_outbound_priority(&state, &buf[..n]) {
            Some(decision) => decision,
            None => continue,
        };
        sequence = sequence.wrapping_add(1);
        let egress = match decision {
            OutboundDecision::Unicast {
                next,
                frame,
                priority,
                class,
            } => {
                if let Some(error) = outbound_ptb(&state, &buf[..n], next) {
                    if let Err(e) = dev.send(&error).await {
                        debug!(error = %e, "TUN PTB send failed");
                    }
                    continue;
                }
                EgressFrame {
                    next: Next::One(next),
                    frame,
                    priority,
                    class,
                    sequence,
                }
            }
            OutboundDecision::Replicate {
                frame,
                recipients,
                priority,
                class,
            } => EgressFrame {
                next: Next::Many(recipients),
                frame,
                priority,
                class,
                sequence,
            },
        };
        if egress_tx.try_send(egress).is_err() {
            crate::stats::Stats::inc(&state.stats.queue_dropped);
        }
    }
}

/// Turn an outbound IP packet into (next hop, framed datagram), if a unicast
/// route exists. Replicated broadcast/multicast is handled by the dataplane
/// loop and is intentionally not returned here.
pub fn route_outbound(
    state: &AgentState,
    packet: &[u8],
) -> Option<(stellaris_types::NodeId, Bytes)> {
    match route_outbound_priority(state, packet) {
        Some(OutboundDecision::Unicast { next, frame, .. }) => Some((next, frame)),
        _ => None,
    }
}

fn route_outbound_priority(state: &AgentState, packet: &[u8]) -> Option<OutboundDecision> {
    let info = PacketInfo::parse(packet)?;
    let local = state.local_overlay()?;
    if info.dst == local {
        return None;
    }
    if state.config.multicast.enabled {
        // IGMP/MLD are consumed locally (and refresh the subscription table);
        // NDP has no meaning without link-local end-to-end support. None of
        // them is ever replicated.
        if wire::is_membership_control(&info, packet) {
            if state.config.multicast.snooping {
                match wire::membership_changes(packet, &info) {
                    Some(changes) => state.multicast.apply_local(&changes),
                    None => crate::stats::Stats::inc(&state.stats.mcast_malformed_control),
                }
            }
            crate::stats::Stats::inc(&state.stats.mcast_skipped_control);
            return None;
        }
        match wire::classify(info.dst, &state.config.network.cidr) {
            wire::Destination::Unicast => {}
            wire::Destination::Broadcast => {
                return replicate_outbound(state, &info, packet, None);
            }
            wire::Destination::Multicast => {
                if wire::is_interface_local_multicast(info.dst) {
                    crate::stats::Stats::inc(&state.stats.mcast_skipped_scope);
                    return None;
                }
                return replicate_outbound(state, &info, packet, Some(info.dst));
            }
        }
    }
    let entry = state.routes.lookup(info.dst)?;
    let next = select_connected(state, &entry, flow_hash(&info))?;
    if next.node == state.node_id {
        return None;
    }

    let peer = state.peers.get(&next.node);
    let zone = peer.as_ref().and_then(|p| p.zone.as_deref());
    let direction = if state
        .config
        .dataplane
        .advertise
        .iter()
        .any(|prefix| prefix.contains(&info.src))
    {
        AclDirection::Forward
    } else {
        AclDirection::Outbound
    };
    let policy = state.policy.read().unwrap_or_else(|e| e.into_inner());
    if let AclVerdict::Deny(rule) = policy.check(direction, &info, Some(next.node), zone) {
        crate::stats::Stats::inc(&state.stats.acl_denied);
        tracing::warn!(
            target: "stellaris_audit",
            action = "deny",
            direction = "outbound",
            rule = %rule,
            src = %info.src,
            dst = %info.dst,
            protocol = info.protocol,
            peer = %next.node.short(),
            "acl denied"
        );
        return None;
    }
    let priority = policy.qos_priority(&info);
    let class = policy.qos_class_index(&info);
    let mut packet = packet.to_vec();
    let mtu = path_mtu(state, peer.as_ref(), &packet);
    wire::clamp_tcp_mss(&mut packet, mtu);
    let header = MeshHeader::new(state.network, 64, flow_hash(&info));
    let mut frame = Vec::with_capacity(HEADER_LEN + packet.len());
    frame.extend_from_slice(&header.encode());
    frame.extend_from_slice(&packet);
    if policy.apply_qos(
        &mut frame[HEADER_LEN..],
        &info,
        crate::policy::QosDirection::Outbound,
    ) == QosVerdict::RateLimited
    {
        crate::stats::Stats::inc(&state.stats.qos_rate_limited);
        state.stats.qos_limited(class);
        return None;
    }
    Some(OutboundDecision::Unicast {
        next: next.node,
        frame: Bytes::from(frame),
        priority,
        class,
    })
}

/// Replicate one locally originated broadcast/multicast packet. QoS sees the
/// source packet exactly once; every copy shares the same marked bytes.
///
/// ACL is evaluated once per candidate recipient, with that peer's identity
/// and zone, so a rule such as `peer = X` or `zone = Y` applies to the copy
/// that peer would have received.
fn replicate_outbound(
    state: &AgentState,
    info: &PacketInfo,
    packet: &[u8],
    group: Option<std::net::IpAddr>,
) -> Option<OutboundDecision> {
    let direction = if state
        .config
        .dataplane
        .advertise
        .iter()
        .any(|prefix| prefix.contains(&info.src))
    {
        AclDirection::Forward
    } else {
        AclDirection::Outbound
    };
    let peers = state.peers.connected_snapshot();
    let policy = state.policy.read().unwrap_or_else(|e| e.into_inner());
    let mut denied = Vec::new();
    let selection = state.multicast.recipients(group, &peers).resolve(
        &peers,
        &state.config.multicast,
        |peer| match policy.check(direction, info, Some(peer.node), peer.zone.as_deref()) {
            AclVerdict::Allow => true,
            AclVerdict::Deny(rule) => {
                denied.push((peer.node, rule));
                false
            }
        },
    );
    if !denied.is_empty() {
        crate::stats::Stats::inc(&state.stats.acl_denied);
        let denied_peers: Vec<String> = denied.iter().map(|(node, _)| node.short()).collect();
        tracing::warn!(
            target: "stellaris_audit",
            action = "deny",
            direction = "outbound",
            rule = %denied[0].1,
            src = %info.src,
            dst = %info.dst,
            protocol = info.protocol,
            peer = %denied_peers.join(","),
            "acl denied replicated packet"
        );
    }
    if selection.nodes.is_empty() {
        // ACL denials are counted above; this only covers "nobody is
        // connected" (or every path is filtered out by configuration).
        if denied.is_empty() {
            crate::stats::Stats::inc(&state.stats.mcast_no_recipients);
        }
        return None;
    }
    let priority = policy.qos_priority(info);
    let class = policy.qos_class_index(info);
    let mut marked = packet.to_vec();
    if policy.apply_qos(&mut marked, info, crate::policy::QosDirection::Outbound)
        == QosVerdict::RateLimited
    {
        crate::stats::Stats::inc(&state.stats.qos_rate_limited);
        state.stats.qos_limited(class);
        return None;
    }
    if !state.multicast.local_allow(marked.len()) {
        crate::stats::Stats::inc(&state.stats.mcast_local_limited);
        return None;
    }
    if selection.capped {
        crate::stats::Stats::inc(&state.stats.mcast_fanout_capped);
    }
    crate::stats::Stats::inc(&state.stats.mcast_replicated);
    let mut header = MeshHeader::new(state.network, 64, flow_hash(info));
    header.flags |= FLAG_REPLICATED;
    let mut frame = Vec::with_capacity(HEADER_LEN + marked.len());
    frame.extend_from_slice(&header.encode());
    frame.extend_from_slice(&marked);
    Some(OutboundDecision::Replicate {
        frame: Bytes::from(frame),
        recipients: selection.nodes,
        priority,
        class,
    })
}

/// Destination address from an IP header, even for a non-first fragment.
fn payload_destination(payload: &[u8]) -> Option<std::net::IpAddr> {
    match payload.first().map(|byte| byte >> 4) {
        Some(4) if payload.len() >= 20 => Some(std::net::IpAddr::V4(std::net::Ipv4Addr::new(
            payload[16],
            payload[17],
            payload[18],
            payload[19],
        ))),
        Some(6) if payload.len() >= 40 => {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&payload[24..40]);
            Some(std::net::IpAddr::V6(std::net::Ipv6Addr::from(octets)))
        }
        _ => None,
    }
}

async fn handle_inbound(
    state: &AgentState,
    dev: &Arc<AsyncDevice>,
    transport: &Arc<IrohTransport>,
    inbound: InboundPacket,
) {
    // Reassemble fragments before ACL/transit decisions so rules see the
    // complete L4 header. Validate the mesh header, peer and source first:
    // unauthenticated/unknown or spoofed fragments must not occupy reassembly
    // state at all.
    let (framed, acl_original, reassembled) = {
        let payload = match inbound.packet.get(HEADER_LEN..) {
            Some(payload) => payload,
            None => {
                crate::stats::Stats::inc(&state.stats.frag_dropped);
                return;
            }
        };
        let Some(header) = MeshHeader::decode(&inbound.packet) else {
            crate::stats::Stats::inc(&state.stats.frag_dropped);
            return;
        };
        let replicated = header.flags & FLAG_REPLICATED != 0;
        if header.network_hash != wire::network_hash(state.network)
            || state.peers.get(&inbound.from).is_none()
        {
            crate::stats::Stats::inc(&state.stats.frag_dropped);
            return;
        }
        // Extract the source even for non-first/extension-header fragments
        // where PacketInfo::parse may not see an L4 header yet.
        let source =
            match payload.first().map(|byte| byte >> 4) {
                Some(4) if payload.len() >= 20 => Some(std::net::IpAddr::V4(
                    std::net::Ipv4Addr::new(payload[12], payload[13], payload[14], payload[15]),
                )),
                Some(6) if payload.len() >= 40 => {
                    let mut octets = [0u8; 16];
                    octets.copy_from_slice(&payload[8..24]);
                    Some(std::net::IpAddr::V6(std::net::Ipv6Addr::from(octets)))
                }
                _ => None,
            };
        if let Some(src) = source {
            // Extract the destination from the IP header directly: non-first
            // fragments have no L4 header, but the link-local multicast
            // exception must still apply before reassembly.
            let multicast_destination = state.config.multicast.enabled
                && payload_destination(payload).is_some_and(|dst| {
                    matches!(
                        wire::classify(dst, &state.config.network.cidr),
                        wire::Destination::Broadcast | wire::Destination::Multicast
                    )
                });
            let link_local_source = multicast_destination
                && wire::is_link_local(src)
                && src == std::net::IpAddr::V6(wire::link_local_for(inbound.from));
            if !link_local_source
                && !crate::membership::inbound_source_allowed(state, inbound.from, src)
            {
                crate::stats::Stats::inc(&state.stats.spoof_dropped);
                return;
            }
        }
        let outcome = {
            let mut reassembly = state.reassembly.lock().unwrap_or_else(|e| e.into_inner());
            reassembly.process(inbound.from, payload, std::time::Instant::now())
        };
        match outcome {
            crate::reassembly::Outcome::Pass => {
                (inbound.packet.clone(), Some(payload.to_vec()), false)
            }
            crate::reassembly::Outcome::Buffered => return,
            crate::reassembly::Outcome::Dropped(reason) => {
                crate::stats::Stats::inc(&state.stats.frag_dropped);
                debug!(from = %inbound.from.short(), reason, "fragment dropped");
                return;
            }
            crate::reassembly::Outcome::Complete(inner) => {
                crate::stats::Stats::inc(&state.stats.frag_reassembled);
                let original = inner.clone();
                let flow = PacketInfo::parse(&inner).map_or(0, |info| flow_hash(&info));
                let mut header = MeshHeader::new(state.network, 64, flow);
                if replicated {
                    header.flags |= FLAG_REPLICATED;
                }
                let mut frame = Vec::with_capacity(HEADER_LEN + inner.len());
                frame.extend_from_slice(&header.encode());
                frame.extend_from_slice(&inner);
                (bytes::Bytes::from(frame), Some(original), true)
            }
        }
    };
    match decide_inbound_inner(state, inbound.from, &framed, !reassembled) {
        InboundAction::Deliver(packet) => {
            crate::stats::Stats::inc(&state.stats.delivered);
            state
                .stats
                .bytes_delivered
                .fetch_add(packet.len() as u64, std::sync::atomic::Ordering::Relaxed);
            if let Err(e) = dev.send(&packet).await {
                debug!(error = %e, "TUN send failed");
            }
        }
        InboundAction::Forward { next, frame } => {
            crate::stats::Stats::inc(&state.stats.forwarded);
            state.stats.bytes_forwarded.fetch_add(
                frame.len().saturating_sub(HEADER_LEN) as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
            if let Err(e) = transport.send(next, frame).await {
                if is_datagram_too_large(&e) {
                    crate::stats::Stats::inc(&state.stats.datagram_too_large);
                }
                debug!(peer = %next.short(), error = %e, "transit send failed");
            }
        }
        InboundAction::Drop(reason) => {
            match reason {
                "acl denied" => {
                    // `inbound.packet` still carries the mesh header; ICMP
                    // must quote the inner IP packet only.
                    let original = acl_original.clone().unwrap_or_else(|| {
                        inbound
                            .packet
                            .get(HEADER_LEN..)
                            .unwrap_or_default()
                            .to_vec()
                    });
                    if state.config.acl.deny_action == stellaris_types::AclDenyAction::Reject
                        && let Some(local) = state.local_overlay()
                        && let Some(icmp) = wire::icmp_admin_prohibited(
                            &original,
                            local,
                            &state.config.network.cidr,
                        )
                        && let Some(info) = PacketInfo::parse(&original)
                    {
                        let header = MeshHeader::new(state.network, 64, flow_hash(&info));
                        let mut frame = Vec::with_capacity(HEADER_LEN + icmp.len());
                        frame.extend_from_slice(&header.encode());
                        frame.extend_from_slice(&icmp);
                        match transport
                            .send(inbound.from, bytes::Bytes::from(frame))
                            .await
                        {
                            Ok(()) => {
                                crate::stats::Stats::inc(&state.stats.acl_rejected);
                                tracing::info!(
                                    target: "stellaris_audit",
                                    action = "reject",
                                    from = %inbound.from.short(),
                                    src = %info.src,
                                    dst = %info.dst,
                                    protocol = info.protocol,
                                    "acl rejected with icmp administratively prohibited"
                                );
                            }
                            Err(e) => debug!(error = %e, "failed to send acl reject icmp"),
                        }
                    }
                }
                "spoofed source" => crate::stats::Stats::inc(&state.stats.spoof_dropped),
                _ => {}
            }
            debug!(from = %inbound.from.short(), reason, "inbound packet dropped");
        }
    }
}

fn is_datagram_too_large(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}").to_ascii_lowercase();
    text.contains("too large")
        || text.contains("datagram too large")
        || text.contains("max datagram")
}

fn select_connected<'a>(
    state: &AgentState,
    entry: &'a FibEntry,
    flow: u32,
) -> Option<&'a stellaris_fib::FibNextHop> {
    entry.select_where(flow, |node| {
        state.peers.get(&node).is_some_and(|peer| peer.connected)
    })
}

fn path_mtu(state: &AgentState, peer: Option<&crate::PeerState>, packet: &[u8]) -> u16 {
    let v6 = packet.first().is_some_and(|b| b >> 4 == 6);
    // When no peer path MTU is known yet, use the configured overlay MTU.
    // The old hard-coded 1100 fallback caused bogus PTB values during startup.
    let configured = if v6 {
        state.config.dataplane.mtu.max(1280)
    } else {
        state.config.dataplane.mtu
    };
    let path = peer
        .and_then(|peer| peer.mtu)
        .map(|mtu| mtu.saturating_sub(HEADER_LEN as u16));
    // Do not clamp the *usable* path MTU to IPv6's 1280 floor. If the
    // underlay cannot carry 1296 bytes, holding 1280 here makes the PTB path
    // unreachable and clamps MSS to a segment that transport will drop.
    // `configured` bounds the local TUN, not the peer path. Once a peer MTU
    // is known, use its underlay-derived value; capping it by a smaller local
    // TUN would reject legitimate inbound packets and generate bogus PTBs.
    path.unwrap_or(configured).max(576)
}

fn too_big_action(
    state: &AgentState,
    packet: &[u8],
    peer: Option<&crate::PeerState>,
) -> Option<InboundAction> {
    let mtu = path_mtu(state, peer, packet);
    if packet.len() <= mtu as usize {
        return None;
    }
    let local = state.local_overlay()?;
    let mut error = wire::icmp_too_big(packet, mtu, local, &state.config.network.cidr)?;
    let error_info = PacketInfo::parse(&error)?;
    let entry = state.routes.lookup(error_info.dst)?;
    let next = select_connected(state, &entry, flow_hash(&error_info))?;
    if next.node == state.node_id {
        return None;
    }
    let header = MeshHeader::new(state.network, 64, flow_hash(&error_info));
    let mut frame = Vec::with_capacity(HEADER_LEN + error.len());
    frame.extend_from_slice(&header.encode());
    frame.append(&mut error);
    crate::stats::Stats::inc(&state.stats.mtu_ptb_sent);
    Some(InboundAction::Forward {
        next: next.node,
        frame: Bytes::from(frame),
    })
}

/// Deliver a broadcast/multicast packet to the local TUN.
///
/// This path is deliberately separate from the unicast path: replicated
/// traffic is never forwarded, never clamped and never answered with ICMP.
fn deliver_multicast(
    state: &AgentState,
    from: stellaris_types::NodeId,
    peer: &crate::PeerState,
    info: &PacketInfo,
    payload: &[u8],
) -> InboundAction {
    if wire::is_membership_control(info, payload) {
        crate::stats::Stats::inc(&state.stats.mcast_skipped_control);
        return InboundAction::Drop("replicated control");
    }
    if !state.multicast.peer_allow(from, payload.len()) {
        crate::stats::Stats::inc(&state.stats.mcast_peer_limited);
        return InboundAction::Drop("mcast rate limited");
    }
    let policy = state.policy.read().unwrap_or_else(|e| e.into_inner());
    if let AclVerdict::Deny(rule) = policy.check(
        AclDirection::Inbound,
        info,
        Some(from),
        peer.zone.as_deref(),
    ) {
        crate::stats::Stats::inc(&state.stats.acl_denied);
        tracing::warn!(
            target: "stellaris_audit",
            action = "deny",
            direction = "inbound",
            rule = %rule,
            src = %info.src,
            dst = %info.dst,
            protocol = info.protocol,
            from = %from.short(),
            "acl denied replicated packet"
        );
        return InboundAction::Drop("acl denied");
    }
    let mut delivered = payload.to_vec();
    let class = policy.qos_class_index(info);
    if policy.apply_qos(&mut delivered, info, crate::policy::QosDirection::Inbound)
        == QosVerdict::RateLimited
    {
        crate::stats::Stats::inc(&state.stats.qos_rate_limited);
        state.stats.qos_limited(class);
        return InboundAction::Drop("qos rate limit");
    }
    crate::stats::Stats::inc(&state.stats.mcast_delivered);
    InboundAction::Deliver(delivered)
}

/// Pure decision function for inbound packets; unit-testable without TUN.
pub fn decide_inbound(
    state: &AgentState,
    from: stellaris_types::NodeId,
    packet: &[u8],
) -> InboundAction {
    decide_inbound_inner(state, from, packet, true)
}

fn decide_inbound_inner(
    state: &AgentState,
    from: stellaris_types::NodeId,
    packet: &[u8],
    allow_oversized_ptb: bool,
) -> InboundAction {
    if packet.len() < HEADER_LEN {
        return InboundAction::Drop("short packet");
    }
    let Some(header) = MeshHeader::decode(packet) else {
        return InboundAction::Drop("bad header");
    };
    if header.network_hash != wire::network_hash(state.network) {
        return InboundAction::Drop("wrong network");
    }
    let payload = &packet[HEADER_LEN..];
    let Some(info) = PacketInfo::parse(payload) else {
        return InboundAction::Drop("unparsable payload");
    };
    debug!(
        from = %from.short(),
        src = %info.src,
        dst = %info.dst,
        bytes = payload.len(),
        "inbound mesh packet"
    );

    let Some(peer) = state.peers.get(&from) else {
        return InboundAction::Drop("unknown peer");
    };
    let destination = wire::classify(info.dst, &state.config.network.cidr);
    let replicated = header.flags & FLAG_REPLICATED != 0;
    if state.config.multicast.enabled {
        // A replicated frame must never carry a unicast destination. This is
        // defence in depth: no code path produces one, but a future bug or a
        // malicious peer must not turn replication into unicast transit.
        if replicated && destination == wire::Destination::Unicast {
            crate::stats::Stats::inc(&state.stats.mcast_bad_destination);
            return InboundAction::Drop("replicated unicast");
        }
    }
    // IPv6 link-scoped multicast carries the sender's synthetic link-local
    // source, which is derived from the authenticated NodeId. It is not in the
    // overlay credential, so validate it separately. A plain link-local source
    // must never be accepted for unicast.
    let link_local_source = state.config.multicast.enabled
        && matches!(
            destination,
            wire::Destination::Broadcast | wire::Destination::Multicast
        )
        && wire::is_link_local(info.src)
        && info.src == std::net::IpAddr::V6(wire::link_local_for(from));
    if !link_local_source && !crate::membership::inbound_source_allowed(state, from, info.src) {
        return InboundAction::Drop("spoofed source");
    }
    if state.config.multicast.enabled
        && matches!(
            destination,
            wire::Destination::Broadcast | wire::Destination::Multicast
        )
    {
        return deliver_multicast(state, from, &peer, &info, payload);
    }
    if allow_oversized_ptb
        && let Some(action) = too_big_action(state, payload, state.peers.get(&from).as_ref())
    {
        return action;
    }
    let Some(local) = state.local_overlay() else {
        return InboundAction::Drop("no local overlay IP");
    };
    let is_local = info.dst == local;
    let is_gateway = state
        .config
        .dataplane
        .advertise
        .iter()
        .any(|prefix| prefix.contains(&info.dst));
    let direction = if is_local {
        AclDirection::Inbound
    } else {
        AclDirection::Forward
    };
    let policy = state.policy.read().unwrap_or_else(|e| e.into_inner());
    if let AclVerdict::Deny(rule) = policy.check(direction, &info, Some(from), peer.zone.as_deref())
    {
        crate::stats::Stats::inc(&state.stats.acl_denied);
        tracing::warn!(
            target: "stellaris_audit",
            action = "deny",
            direction = "inbound",
            rule = %rule,
            src = %info.src,
            dst = %info.dst,
            protocol = info.protocol,
            from = %from.short(),
            "acl denied"
        );
        return InboundAction::Drop("acl denied");
    }

    if is_local || is_gateway {
        let mut delivered = payload.to_vec();
        let sender = state.peers.get(&from);
        let mtu = path_mtu(state, sender.as_ref(), &delivered);
        wire::clamp_tcp_mss(&mut delivered, mtu);
        let class = policy.qos_class_index(&info);
        if policy.apply_qos(&mut delivered, &info, crate::policy::QosDirection::Inbound)
            == QosVerdict::RateLimited
        {
            crate::stats::Stats::inc(&state.stats.qos_rate_limited);
            state.stats.qos_limited(class);
            return InboundAction::Drop("qos rate limit");
        }
        return InboundAction::Deliver(delivered);
    }

    // Transit: decrement TTL and forward if a route exists.
    let mut forwarded = payload.to_vec();
    if !decrement_ttl(&mut forwarded) {
        crate::stats::Stats::inc(&state.stats.ttl_expired);
        return InboundAction::Drop("ttl expired");
    }
    let class = policy.qos_class_index(&info);
    if policy.apply_qos(&mut forwarded, &info, crate::policy::QosDirection::Transit)
        == QosVerdict::RateLimited
    {
        crate::stats::Stats::inc(&state.stats.qos_rate_limited);
        state.stats.qos_limited(class);
        return InboundAction::Drop("qos rate limit");
    }
    let Some(entry) = state.routes.lookup(info.dst) else {
        crate::stats::Stats::inc(&state.stats.route_miss);
        return InboundAction::Drop("no transit route");
    };
    let Some(next) = select_connected(state, &entry, flow_hash(&info)) else {
        return InboundAction::Drop("no next hop");
    };
    if next.node == state.node_id {
        return InboundAction::Drop("transit loop");
    }
    let next_peer = state.peers.get(&next.node);
    let mtu = path_mtu(state, next_peer.as_ref(), &forwarded);
    if forwarded.len() > mtu as usize {
        // Transit is the only place that can tell the source about a smaller
        // next hop. Quote the original packet and send the PTB back to the
        // previous hop; do not silently hand an oversized frame to transport.
        if let Some(local) = state.local_overlay()
            && let Some(error) = wire::icmp_too_big(payload, mtu, local, &state.config.network.cidr)
            && let Some(error_info) = PacketInfo::parse(&error)
        {
            let header = MeshHeader::new(state.network, 64, flow_hash(&error_info));
            let mut frame = Vec::with_capacity(HEADER_LEN + error.len());
            frame.extend_from_slice(&header.encode());
            frame.extend_from_slice(&error);
            crate::stats::Stats::inc(&state.stats.mtu_ptb_sent);
            return InboundAction::Forward {
                next: from,
                frame: Bytes::from(frame),
            };
        }
        return InboundAction::Drop("transit packet exceeds next-hop mtu");
    }
    wire::clamp_tcp_mss(&mut forwarded, mtu);
    let mut frame = Vec::with_capacity(HEADER_LEN + forwarded.len());
    frame.extend_from_slice(&header.encode());
    frame.extend_from_slice(&forwarded);
    InboundAction::Forward {
        next: next.node,
        frame: Bytes::from(frame),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stellaris_types::{Config, NodeId};

    fn node(n: u8) -> NodeId {
        NodeId::new([n; 32])
    }

    fn state() -> AgentState {
        let dir =
            std::env::temp_dir().join(format!("stellaris-dataplane-test-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        // Forward slashes keep the TOML valid on Windows as well.
        let state_dir = dir.display().to_string().replace('\\', "/");
        let toml = format!(
            r#"
[node]
name = "a"
state_dir = "{state_dir}"
overlay_ip = "10.7.0.1"

[network]
name = "demo"
cidr = "10.7.0.0/16"

[[peers]]
name = "b"
endpoint_id = "{}"
overlay_ip = "10.7.0.2"
advertised = ["192.168.50.0/24"]

[[peers]]
name = "c"
endpoint_id = "{}"
overlay_ip = "10.7.0.3"

[[routes]]
prefix = "10.8.0.0/16"
via = "c"

[multicast]
snooping = true
"#,
            hex::encode([2u8; 32]),
            hex::encode([3u8; 32])
        );
        let state = AgentState::build(Config::from_toml(&toml).unwrap()).unwrap();
        mark_all_connected(&state);
        state
    }

    /// Two connected peers (b, c) plus `extra` config appended. The state
    /// directory is written with forward slashes so the TOML also parses on
    /// Windows.
    fn state_with(extra: &str) -> AgentState {
        let dir =
            std::env::temp_dir().join(format!("stellaris-mcast-acl-test-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let state_dir = dir.display().to_string().replace('\\', "/");
        let toml = format!(
            r#"
[node]
name = "a"
state_dir = "{state_dir}"
overlay_ip = "10.7.0.1"

[network]
name = "demo"
cidr = "10.7.0.0/16"

[[peers]]
name = "b"
endpoint_id = "{}"
overlay_ip = "10.7.0.2"

[[peers]]
name = "c"
endpoint_id = "{}"
overlay_ip = "10.7.0.3"

{extra}
"#,
            hex::encode([2u8; 32]),
            hex::encode([3u8; 32]),
        );
        let state = AgentState::build(Config::from_toml(&toml).unwrap()).unwrap();
        mark_all_connected(&state);
        state
    }

    fn mark_all_connected(state: &AgentState) {
        for peer in state.peers.list() {
            state.peers.mark(
                &peer.node_id,
                true,
                Some("direct".into()),
                Some(1),
                Some(1400),
                Some("127.0.0.1:1".into()),
                1,
            );
        }
    }

    fn state_v6() -> AgentState {
        let dir =
            std::env::temp_dir().join(format!("stellaris-dataplane-v6-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let toml = format!(
            r#"
[node]
name = "a"
state_dir = "{}"
overlay_ip = "fd00::1"

[network]
name = "demo6"
cidr = "fd00::/64"

[[peers]]
name = "b"
endpoint_id = "{}"
overlay_ip = "fd00::2"
"#,
            dir.display(),
            hex::encode([2u8; 32]),
        );
        let state = AgentState::build(Config::from_toml(&toml).unwrap()).unwrap();
        mark_all_connected(&state);
        state
    }

    fn v6(src: [u8; 16], dst: [u8; 16], hop: u8) -> Vec<u8> {
        let mut p = vec![0u8; 40 + 8];
        p[0] = 0x60;
        p[4..6].copy_from_slice(&8u16.to_be_bytes());
        p[6] = 17;
        p[7] = hop;
        p[8..24].copy_from_slice(&src);
        p[24..40].copy_from_slice(&dst);
        p[40..42].copy_from_slice(&1234u16.to_be_bytes());
        p[42..44].copy_from_slice(&53u16.to_be_bytes());
        p
    }

    fn v4(src: [u8; 4], dst: [u8; 4], ttl: u8) -> Vec<u8> {
        let mut p = vec![0u8; 20 + 8];
        p[0] = 0x45;
        p[8] = ttl;
        p[9] = 17;
        p[12..16].copy_from_slice(&src);
        p[16..20].copy_from_slice(&dst);
        p[20..22].copy_from_slice(&1234u16.to_be_bytes());
        p[22..24].copy_from_slice(&53u16.to_be_bytes());
        p
    }

    fn framed(state: &AgentState, packet: &[u8], flags: u8) -> Vec<u8> {
        let mut header = MeshHeader::new(state.network, 64, 0);
        header.flags = flags;
        let mut frame = Vec::with_capacity(HEADER_LEN + packet.len());
        frame.extend_from_slice(&header.encode());
        frame.extend_from_slice(packet);
        frame
    }

    fn replicate(state: &AgentState, packet: &[u8]) -> OutboundDecision {
        route_outbound_priority(state, packet).expect("replication decision")
    }

    #[test]
    fn broadcast_replicates_to_connected_peers_and_not_the_fib() {
        let state = state();
        let packet = v4([10, 7, 0, 1], [255, 255, 255, 255], 64);
        match replicate(&state, &packet) {
            OutboundDecision::Replicate {
                frame, recipients, ..
            } => {
                assert_eq!(recipients, vec![node(2), node(3)]);
                assert_eq!(
                    state
                        .stats
                        .mcast_replicated
                        .load(std::sync::atomic::Ordering::Relaxed),
                    1
                );
                assert_eq!(
                    MeshHeader::decode(&frame).unwrap().flags & FLAG_REPLICATED,
                    FLAG_REPLICATED
                );
                assert_eq!(&frame[HEADER_LEN..], &packet);
            }
            other => panic!("expected replicate, got {other:?}"),
        }
        assert!(route_outbound(&state, &packet).is_none());
        // Directed broadcast for the overlay CIDR is classified the same way.
        let directed = v4([10, 7, 0, 1], [10, 7, 255, 255], 64);
        assert!(matches!(
            replicate(&state, &directed),
            OutboundDecision::Replicate { .. }
        ));
    }

    #[test]
    fn multicast_replicates_only_to_known_subscribers() {
        let state = state();
        state
            .multicast
            .apply_remote(node(2), &["239.1.1.1".parse().unwrap()]);
        let packet = v4([10, 7, 0, 1], [239, 1, 1, 1], 64);
        match replicate(&state, &packet) {
            OutboundDecision::Replicate { recipients, .. } => {
                assert_eq!(recipients, vec![node(2)]);
            }
            other => panic!("expected replicate, got {other:?}"),
        }
        let unknown = v4([10, 7, 0, 1], [239, 9, 9, 9], 64);
        match replicate(&state, &unknown) {
            OutboundDecision::Replicate { recipients, .. } => {
                assert_eq!(recipients, vec![node(2), node(3)]);
            }
            other => panic!("expected flood, got {other:?}"),
        }
    }

    #[test]
    fn igmp_reports_update_the_local_table_and_are_never_replicated() {
        let state = state();
        let mut packet = vec![0u8; 28];
        packet[0] = 0x45;
        packet[2..4].copy_from_slice(&28u16.to_be_bytes());
        packet[8] = 1;
        packet[9] = 2;
        packet[12..16].copy_from_slice(&[10, 7, 0, 1]);
        packet[16..20].copy_from_slice(&[224, 0, 0, 22]);
        packet[20] = 0x16;
        packet[24..28].copy_from_slice(&[239, 1, 1, 1]);
        assert!(route_outbound_priority(&state, &packet).is_none());
        assert_eq!(
            state.multicast.local_groups(),
            vec!["239.1.1.1".parse::<std::net::IpAddr>().unwrap()]
        );
        assert_eq!(
            state
                .stats
                .mcast_skipped_control
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
    }

    #[test]
    fn inbound_broadcast_is_delivered_once_and_never_forwarded() {
        let state = state();
        let packet = v4([10, 7, 0, 2], [255, 255, 255, 255], 64);
        let frame = framed(&state, &packet, FLAG_REPLICATED);
        assert_eq!(
            decide_inbound(&state, node(2), &frame),
            InboundAction::Deliver(packet.clone())
        );
        assert_eq!(
            state
                .stats
                .mcast_delivered
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        // Even if the FIB has a matching route, a multicast/broadcast packet
        // is only delivered, never decremented and forwarded.
        let multicast = v4([10, 7, 0, 2], [239, 1, 1, 1], 64);
        assert_eq!(
            decide_inbound(
                &state,
                node(2),
                &framed(&state, &multicast, FLAG_REPLICATED)
            ),
            InboundAction::Deliver(multicast)
        );
    }

    #[test]
    fn replicated_unicast_is_dropped() {
        let state = state();
        let packet = v4([10, 7, 0, 2], [10, 7, 0, 1], 64);
        let frame = framed(&state, &packet, FLAG_REPLICATED);
        assert_eq!(
            decide_inbound(&state, node(2), &frame),
            InboundAction::Drop("replicated unicast")
        );
        assert_eq!(
            state
                .stats
                .mcast_bad_destination
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
    }

    #[test]
    fn oversized_replicated_packet_is_delivered_without_a_ptb() {
        let state = state();
        state.peers.mark(
            &node(2),
            true,
            Some("direct".into()),
            Some(5),
            Some(1000),
            None,
            0,
        );
        let mut packet = v4([10, 7, 0, 2], [255, 255, 255, 255], 64);
        packet.resize(1400, 0);
        packet[2..4].copy_from_slice(&1400u16.to_be_bytes());
        assert_eq!(
            decide_inbound(&state, node(2), &framed(&state, &packet, FLAG_REPLICATED)),
            InboundAction::Deliver(packet)
        );
        assert_eq!(
            state
                .stats
                .mtu_ptb_sent
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
    }

    #[test]
    fn link_local_source_must_match_the_authenticated_peer() {
        let state = state();
        let source = wire::link_local_for(node(2));
        let packet = v6(
            source.octets(),
            "ff02::fb".parse::<std::net::Ipv6Addr>().unwrap().octets(),
            1,
        );
        let frame = framed(&state, &packet, FLAG_REPLICATED);
        assert!(matches!(
            decide_inbound(&state, node(2), &frame),
            InboundAction::Deliver(_)
        ));
        // The same source claimed by a different peer is spoofing.
        assert_eq!(
            decide_inbound(&state, node(3), &frame),
            InboundAction::Drop("spoofed source")
        );
    }

    #[test]
    fn inbound_multicast_acl_denial_does_not_emit_icmp() {
        let state = state_with(
            "[acl]\ndefault_action = \"allow\"\n[[acl.rules]]\nname = \"deny-mcast\"\naction = \"deny\"\ndirection = \"inbound\"\ndst = \"239.1.1.1/32\"\n",
        );
        let packet = v4([10, 7, 0, 2], [239, 1, 1, 1], 64);
        assert_eq!(
            decide_inbound(&state, node(2), &framed(&state, &packet, FLAG_REPLICATED)),
            InboundAction::Drop("acl denied")
        );
        assert_eq!(
            state
                .stats
                .acl_rejected
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
    }

    fn counter(counter: &std::sync::atomic::AtomicU64) -> u64 {
        counter.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn broadcast() -> Vec<u8> {
        v4([10, 7, 0, 1], [255, 255, 255, 255], 64)
    }

    #[test]
    fn outbound_acl_peer_rule_removes_only_that_recipient() {
        let state = state_with(&format!(
            "[acl]\ndefault_action = \"allow\"\n[[acl.rules]]\nname = \"not-c\"\naction = \"deny\"\ndirection = \"outbound\"\npeer = \"{}\"\n",
            hex::encode([3u8; 32])
        ));
        match replicate(&state, &broadcast()) {
            OutboundDecision::Replicate { recipients, .. } => {
                assert_eq!(recipients, vec![node(2)], "c's copy must be dropped")
            }
            other => panic!("expected replicate, got {other:?}"),
        }
        assert_eq!(counter(&state.stats.acl_denied), 1);
        assert_eq!(counter(&state.stats.mcast_no_recipients), 0);
    }

    #[test]
    fn outbound_acl_zone_rule_removes_only_that_recipient() {
        let state = state_with(&format!(
            "[[peers]]\nname = \"d\"\nendpoint_id = \"{}\"\noverlay_ip = \"10.7.0.4\"\nzone = \"az-b\"\n\n[acl]\ndefault_action = \"allow\"\n[[acl.rules]]\nname = \"not-az-b\"\naction = \"deny\"\ndirection = \"outbound\"\nzone = \"az-b\"\n",
            hex::encode([4u8; 32])
        ));
        match replicate(&state, &broadcast()) {
            OutboundDecision::Replicate { recipients, .. } => {
                assert_eq!(recipients, vec![node(2), node(3)])
            }
            other => panic!("expected replicate, got {other:?}"),
        }
        assert_eq!(counter(&state.stats.acl_denied), 1);
    }

    #[test]
    fn outbound_acl_allow_rule_scoped_to_a_peer_keeps_only_that_copy() {
        let state = state_with(&format!(
            "[acl]\ndefault_action = \"deny\"\n[[acl.rules]]\nname = \"only-b\"\naction = \"allow\"\ndirection = \"outbound\"\npeer = \"{}\"\n",
            hex::encode([2u8; 32])
        ));
        match replicate(&state, &broadcast()) {
            OutboundDecision::Replicate { recipients, .. } => {
                assert_eq!(recipients, vec![node(2)])
            }
            other => panic!("expected replicate, got {other:?}"),
        }
        assert_eq!(
            counter(&state.stats.acl_denied),
            1,
            "c fell through to the default"
        );
    }

    #[test]
    fn outbound_acl_denying_the_group_drops_the_whole_packet() {
        let state = state_with(
            "[acl]\ndefault_action = \"allow\"\n[[acl.rules]]\nname = \"deny-mcast\"\naction = \"deny\"\ndirection = \"outbound\"\ndst = \"224.0.0.0/4\"\n",
        );
        let multicast = v4([10, 7, 0, 1], [239, 1, 1, 1], 64);
        assert!(route_outbound_priority(&state, &multicast).is_none());
        assert_eq!(
            counter(&state.stats.acl_denied),
            1,
            "counted once per source packet, like a denied unicast packet"
        );
        assert_eq!(counter(&state.stats.mcast_no_recipients), 0);
        // Broadcast is a different destination class and still replicates.
        assert!(matches!(
            replicate(&state, &broadcast()),
            OutboundDecision::Replicate {
                recipients,
                ..
            } if recipients == vec![node(2), node(3)]
        ));
    }

    #[test]
    fn outbound_uses_fib() {
        let state = state();
        let p = v4([10, 7, 0, 1], [10, 7, 0, 2], 64);
        let (next, frame) = route_outbound(&state, &p).unwrap();
        assert_eq!(next, node(2));
        assert_eq!(frame.len(), HEADER_LEN + p.len());
        assert_eq!(
            MeshHeader::decode(&frame).unwrap().network_hash,
            wire::network_hash(state.network)
        );
    }

    #[test]
    fn peer_advertised_prefix_is_routable() {
        let state = state();
        let p = v4([10, 7, 0, 1], [192, 168, 50, 10], 64);
        let (next, _) = route_outbound(&state, &p).unwrap();
        assert_eq!(next, node(2));
    }

    #[test]
    fn inbound_local_delivers() {
        let state = state();
        let p = v4([10, 7, 0, 2], [10, 7, 0, 1], 64);
        let mut frame = Vec::new();
        frame.extend_from_slice(&MeshHeader::new(state.network, 64, 0).encode());
        frame.extend_from_slice(&p);
        assert_eq!(
            decide_inbound(&state, node(2), &frame),
            InboundAction::Deliver(p)
        );
    }

    #[test]
    fn inbound_spoof_drops() {
        let state = state();
        let p = v4([10, 7, 0, 99], [10, 7, 0, 1], 64);
        let mut frame = Vec::new();
        frame.extend_from_slice(&MeshHeader::new(state.network, 64, 0).encode());
        frame.extend_from_slice(&p);
        assert_eq!(
            decide_inbound(&state, node(2), &frame),
            InboundAction::Drop("spoofed source")
        );
    }

    #[test]
    fn inbound_transit_forwards_and_decrements_ttl() {
        let state = state();
        let p = v4([10, 7, 0, 2], [10, 8, 0, 1], 64);
        let mut frame = Vec::new();
        frame.extend_from_slice(&MeshHeader::new(state.network, 64, 0).encode());
        frame.extend_from_slice(&p);
        match decide_inbound(&state, node(2), &frame) {
            InboundAction::Forward { next, frame } => {
                assert_eq!(next, node(3));
                let payload = &frame[HEADER_LEN..];
                assert_eq!(payload[8], 63);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn gateway_advertised_prefix_is_delivered_to_tun() {
        let dir =
            std::env::temp_dir().join(format!("stellaris-gateway-test-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let toml = format!(
            r#"
[node]
name = "b"
state_dir = "{}"
overlay_ip = "10.7.0.2"

[network]
name = "demo"
cidr = "10.7.0.0/16"

[dataplane]
advertise = ["192.168.50.0/24"]

[[peers]]
name = "a"
endpoint_id = "{}"
overlay_ip = "10.7.0.1"
"#,
            dir.display(),
            hex::encode([1u8; 32])
        );
        let state = AgentState::build(Config::from_toml(&toml).unwrap()).unwrap();
        let p = v4([10, 7, 0, 1], [192, 168, 50, 3], 64);
        let mut frame = Vec::new();
        frame.extend_from_slice(&MeshHeader::new(state.network, 64, 0).encode());
        frame.extend_from_slice(&p);
        assert_eq!(
            decide_inbound(&state, node(1), &frame),
            InboundAction::Deliver(p)
        );
    }

    #[test]
    fn egress_queue_orders_by_priority() {
        let mut heap = BinaryHeap::new();
        for (priority, sequence) in [(0, 1), (10, 2), (5, 3)] {
            heap.push(EgressFrame {
                next: Next::One(node(1)),
                frame: Bytes::new(),
                priority,
                class: None,
                sequence,
            });
        }
        assert_eq!(heap.pop().unwrap().priority, 10);
        assert_eq!(heap.pop().unwrap().priority, 5);
        assert_eq!(heap.pop().unwrap().priority, 0);
    }

    #[test]
    fn replicated_frames_are_metered_per_copy() {
        let single = EgressFrame {
            next: Next::One(node(1)),
            frame: Bytes::from_static(&[0u8; 100]),
            priority: 0,
            class: None,
            sequence: 0,
        };
        assert_eq!(single.wire_bytes(), 100);
        let replicated = EgressFrame {
            next: Next::Many(vec![node(1), node(2), node(3)]),
            ..single
        };
        assert_eq!(replicated.wire_bytes(), 300);
    }

    #[test]
    fn acl_denies_outbound_ssh_and_qos_marks_https() {
        let dir =
            std::env::temp_dir().join(format!("stellaris-policy-test-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let toml = format!(
            r#"
[node]
name = "a"
state_dir = "{}"
overlay_ip = "10.7.0.1"

[network]
name = "demo"
cidr = "10.7.0.0/16"

[acl]
[[acl.rules]]
name = "deny-ssh"
action = "deny"
direction = "outbound"
protocol = 6
dst_port = 22

[qos]
enabled = true
[[qos.classes]]
name = "https"
dscp = 46
dst_port = 443

[[peers]]
name = "b"
endpoint_id = "{}"
overlay_ip = "10.7.0.2"
"#,
            dir.display(),
            hex::encode([2u8; 32])
        );
        let state = AgentState::build(Config::from_toml(&toml).unwrap()).unwrap();
        mark_all_connected(&state);

        let ssh = v4([10, 7, 0, 1], [10, 7, 0, 2], 64);
        // v4() uses port 53; rewrite to TCP/22.
        let mut ssh = ssh;
        ssh[9] = 6;
        ssh[22..24].copy_from_slice(&22u16.to_be_bytes());
        assert!(route_outbound(&state, &ssh).is_none());

        let mut https = v4([10, 7, 0, 1], [10, 7, 0, 2], 64);
        https[9] = 6;
        https[22..24].copy_from_slice(&443u16.to_be_bytes());
        let (_, frame) = route_outbound(&state, &https).unwrap();
        assert_eq!(wire::dscp(&frame[HEADER_LEN..]), Some(46));
    }

    #[test]
    fn acl_denies_inbound() {
        let dir =
            std::env::temp_dir().join(format!("stellaris-policy-in-test-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let toml = format!(
            r#"
[node]
name = "a"
state_dir = "{}"
overlay_ip = "10.7.0.1"

[network]
name = "demo"
cidr = "10.7.0.0/16"

[acl]
[[acl.rules]]
name = "deny-http"
action = "deny"
direction = "inbound"
protocol = 6
dst_port = 80

[[peers]]
name = "b"
endpoint_id = "{}"
overlay_ip = "10.7.0.2"
"#,
            dir.display(),
            hex::encode([2u8; 32])
        );
        let state = AgentState::build(Config::from_toml(&toml).unwrap()).unwrap();
        let mut p = v4([10, 7, 0, 2], [10, 7, 0, 1], 64);
        p[9] = 6;
        p[22..24].copy_from_slice(&80u16.to_be_bytes());
        let mut frame = MeshHeader::new(state.network, 64, 0).encode().to_vec();
        frame.extend_from_slice(&p);
        assert_eq!(
            decide_inbound(&state, node(2), &frame),
            InboundAction::Drop("acl denied")
        );
    }

    #[test]
    fn advertised_source_from_gateway_is_allowed() {
        let state = state();
        // c (192.168.50.3) is behind peer b; b relays the reply to a.
        let p = v4([192, 168, 50, 3], [10, 7, 0, 1], 64);
        let mut frame = Vec::new();
        frame.extend_from_slice(&MeshHeader::new(state.network, 64, 0).encode());
        frame.extend_from_slice(&p);
        assert_eq!(
            decide_inbound(&state, node(2), &frame),
            InboundAction::Deliver(p)
        );
    }
    #[test]
    fn ipv6_mtu_never_drops_below_1280() {
        assert_eq!(effective_mtu(1400, 1200, true), 1280);
        assert_eq!(effective_mtu(1400, 1200, false), 1184);
        assert_eq!(effective_mtu(1280, 1500, true), 1280);
        assert_eq!(effective_mtu(900, 1500, false), 900);
    }

    #[test]
    fn default_routes_are_opt_in() {
        assert!(is_default_prefix(&"0.0.0.0/0".parse().unwrap()));
        assert!(is_default_prefix(&"::/0".parse().unwrap()));
        assert!(!is_default_prefix(&"10.0.0.0/8".parse().unwrap()));
        assert!(!is_default_prefix(&"2001:db8::/32".parse().unwrap()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn route_ownership_is_parsed_from_ip_output() {
        use super::RouteState;
        let ours = format!("10.9.0.0/16 dev stellaris0 proto {ROUTE_PROTO} scope link");
        assert_eq!(route_state_from("stellaris0", &ours), RouteState::Ours);
        let foreign = "10.9.0.0/16 dev eth0 scope link";
        assert_eq!(route_state_from("stellaris0", foreign), RouteState::Foreign);
        assert_eq!(route_state_from("stellaris0", ""), RouteState::Free);
        // Same device but not our proto tag is still foreign.
        let untagged = "10.9.0.0/16 dev stellaris0 scope link";
        assert_eq!(
            route_state_from("stellaris0", untagged),
            RouteState::Foreign
        );
        // Token matching must not mistake a longer interface/proto name.
        let longer_dev = "10.9.0.0/16 dev stellaris0x proto 240 scope link";
        assert_eq!(
            route_state_from("stellaris0", longer_dev),
            RouteState::Foreign
        );
        let longer_proto = "10.9.0.0/16 dev stellaris0 proto 2400 scope link";
        assert_eq!(
            route_state_from("stellaris0", longer_proto),
            RouteState::Foreign
        );
        assert!(route_field_is(&ours, "dev", "stellaris0"));
        assert!(!route_field_is(&longer_dev, "dev", "stellaris0"));
    }

    #[test]
    fn transit_too_big_returns_ptb_to_previous_hop() {
        let state = state();
        let from = node(2);
        let next = node(3);
        // Previous hop can carry the packet; the next hop cannot.
        state.peers.mark(
            &from,
            true,
            Some("direct".into()),
            Some(1),
            Some(1500),
            None,
            1,
        );
        state.peers.mark(
            &next,
            true,
            Some("direct".into()),
            Some(1),
            Some(1100),
            None,
            1,
        );
        let mut packet = v4([10, 7, 0, 2], [10, 8, 0, 5], 64);
        packet[9] = 17;
        packet.resize(1400, 0);
        packet[2..4].copy_from_slice(&1400u16.to_be_bytes());
        let info = PacketInfo::parse(&packet).unwrap();
        let header = MeshHeader::new(state.network, 64, flow_hash(&info));
        let mut framed = Vec::with_capacity(HEADER_LEN + packet.len());
        framed.extend_from_slice(&header.encode());
        framed.extend_from_slice(&packet);
        match decide_inbound(&state, from, &framed) {
            InboundAction::Forward { next: hop, frame } => {
                assert_eq!(hop, from, "PTB must go back to the previous hop");
                let inner = &frame[HEADER_LEN..];
                assert_eq!(inner[0] >> 4, 4);
                assert_eq!(inner[9], 1, "expected ICMP");
            }
            other => panic!("expected PTB forward, got {other:?}"),
        }
    }

    #[test]
    fn ipv6_path_mtu_is_not_pinned_to_1280() {
        let state = state_v6();
        let peer = node(2);
        state.peers.mark(
            &peer,
            true,
            Some("direct".into()),
            Some(1),
            Some(1248),
            None,
            1,
        );
        let mut packet = v6(
            [0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
            [0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2],
            64,
        );
        packet.resize(700, 0);
        let peer = state.peers.get(&peer);
        let mtu = path_mtu(&state, peer.as_ref(), &packet);
        assert_eq!(mtu, 1232, "usable MTU must follow the underlay, not 1280");
    }

    #[test]
    fn path_mtu_limits_clamped_mss() {
        let state = state();
        state.peers.mark(
            &node(2),
            true,
            Some("direct".into()),
            Some(5),
            Some(1100),
            None,
            0,
        );
        let mut p = vec![0u8; 44];
        p[0] = 0x45;
        p[2..4].copy_from_slice(&44u16.to_be_bytes());
        p[8] = 64;
        p[9] = 6;
        p[12..16].copy_from_slice(&[10, 7, 0, 1]);
        p[16..20].copy_from_slice(&[10, 7, 0, 2]);
        p[32] = 6 << 4;
        p[40] = 2;
        p[41] = 4;
        p[42..44].copy_from_slice(&1460u16.to_be_bytes());
        let (_, frame) = route_outbound(&state, &p).unwrap();
        // path MTU 1100 - mesh header 16 = 1084; MSS = 1084 - 40.
        assert_eq!(
            u16::from_be_bytes([frame[HEADER_LEN + 42], frame[HEADER_LEN + 43]]),
            1044
        );
    }

    #[test]
    fn ipv6_outbound_uses_fib() {
        let state = state_v6();
        let p = v6(
            "fd00::1".parse::<std::net::Ipv6Addr>().unwrap().octets(),
            "fd00::2".parse::<std::net::Ipv6Addr>().unwrap().octets(),
            64,
        );
        let (next, frame) = route_outbound(&state, &p).unwrap();
        assert_eq!(next, node(2));
        assert_eq!(frame.len(), HEADER_LEN + p.len());
    }

    #[test]
    fn ipv6_inbound_local_delivers() {
        let state = state_v6();
        let p = v6(
            "fd00::2".parse::<std::net::Ipv6Addr>().unwrap().octets(),
            "fd00::1".parse::<std::net::Ipv6Addr>().unwrap().octets(),
            64,
        );
        let mut frame = Vec::new();
        frame.extend_from_slice(&MeshHeader::new(state.network, 64, 0).encode());
        frame.extend_from_slice(&p);
        assert_eq!(
            decide_inbound(&state, node(2), &frame),
            InboundAction::Deliver(p)
        );
    }
    #[test]
    fn oversized_outbound_df_generates_peer_sourced_ptb() {
        let state = state();
        state.peers.mark(
            &node(2),
            true,
            Some("direct".into()),
            Some(5),
            Some(1000),
            None,
            0,
        );
        let mut p = vec![0u8; 1400];
        p[0] = 0x45;
        p[2..4].copy_from_slice(&1400u16.to_be_bytes());
        p[6] = 0x40;
        p[8] = 64;
        p[9] = 17;
        p[12..16].copy_from_slice(&[10, 7, 0, 1]);
        p[16..20].copy_from_slice(&[10, 7, 0, 2]);
        let error = outbound_ptb(&state, &p, node(2)).expect("PTB");
        assert_eq!(error[0] >> 4, 4);
        assert_eq!(&error[12..16], &[10, 7, 0, 2]);
        assert_eq!(&error[16..20], &[10, 7, 0, 1]);
        assert_eq!(error[20], 3);
        assert_eq!(error[21], 4);
        assert_eq!(u16::from_be_bytes([error[26], error[27]]), 984);
    }

    #[test]
    fn oversized_inbound_generates_packet_too_big() {
        let state = state();
        state.peers.mark(
            &node(2),
            true,
            Some("direct".into()),
            Some(5),
            Some(1000),
            None,
            0,
        );
        let mut p = vec![0u8; 1400];
        p[0] = 0x45;
        p[2..4].copy_from_slice(&1400u16.to_be_bytes());
        p[8] = 64;
        p[9] = 17;
        p[12..16].copy_from_slice(&[10, 7, 0, 2]);
        p[16..20].copy_from_slice(&[10, 7, 0, 1]);
        let mut frame = Vec::new();
        frame.extend_from_slice(&MeshHeader::new(state.network, 64, 0).encode());
        frame.extend_from_slice(&p);
        match decide_inbound(&state, node(2), &frame) {
            InboundAction::Forward { frame, .. } => {
                let payload = &frame[HEADER_LEN..];
                assert_eq!(payload[0] >> 4, 4);
                assert_eq!(payload[9], 1);
                assert_eq!(payload[20], 3);
                assert_eq!(payload[21], 4);
                assert_eq!(u16::from_be_bytes([payload[26], payload[27]]), 984);
            }
            other => panic!("expected ICMP forward, got {other:?}"),
        }
    }
}
