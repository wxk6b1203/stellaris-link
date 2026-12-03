//! On-wire IP packet framing.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use ipnet::IpNet;
use stellaris_types::{NetworkId, NodeId};

pub const HEADER_LEN: usize = 16;
pub const VERSION: u8 = 1;

/// Set on frames produced by the local replication path. Receivers must never
/// forward a replicated frame, and a replicated frame whose destination is
/// unicast is always a bug (or an attack) and is dropped.
pub const FLAG_REPLICATED: u8 = 0x04;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MeshHeader {
    pub version: u8,
    pub flags: u8,
    pub ttl: u8,
    pub network_hash: u32,
    pub flow_hash: u32,
}

impl MeshHeader {
    pub fn new(network: NetworkId, ttl: u8, flow_hash: u32) -> Self {
        Self {
            version: VERSION,
            flags: 0,
            ttl,
            network_hash: network_hash(network),
            flow_hash,
        }
    }

    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut out = [0u8; HEADER_LEN];
        out[0] = self.version;
        out[1] = self.flags;
        out[2] = self.ttl;
        out[3] = 0;
        out[4..8].copy_from_slice(&self.network_hash.to_be_bytes());
        out[8..12].copy_from_slice(&self.flow_hash.to_be_bytes());
        // 12..16 reserved
        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < HEADER_LEN {
            return None;
        }
        let version = bytes[0];
        if version != VERSION {
            return None;
        }
        Some(Self {
            version,
            flags: bytes[1],
            ttl: bytes[2],
            network_hash: u32::from_be_bytes(bytes[4..8].try_into().ok()?),
            flow_hash: u32::from_be_bytes(bytes[8..12].try_into().ok()?),
        })
    }
}

/// Stable 32-bit network discriminator carried in the mesh header.
///
/// Derived from a SHA-256 of the network UUID rather than raw UUID bytes: a
/// UUIDv7 starts with a millisecond timestamp, so raw prefixes collide for
/// networks created in the same ~65 s window.
pub fn network_hash(network: NetworkId) -> u32 {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(network.0.as_bytes());
    u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]])
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Destination {
    Unicast,
    Broadcast,
    Multicast,
}

/// Classify a packet destination against the overlay CIDR.
///
/// `255.255.255.255` and the overlay's own directed broadcast address are
/// broadcast; IPv4 224.0.0.0/4 and IPv6 ff00::/8 are multicast. Everything
/// else takes the normal unicast FIB path.
pub fn classify(dst: IpAddr, overlay: &IpNet) -> Destination {
    match dst {
        IpAddr::V4(ip) => {
            if ip.is_broadcast() {
                return Destination::Broadcast;
            }
            if let IpNet::V4(net) = overlay
                && net.prefix_len() <= 30
            {
                let mask = u32::from(net.netmask());
                let directed = u32::from(net.network()) | !mask;
                if u32::from(ip) == directed {
                    return Destination::Broadcast;
                }
            }
            if ip.is_multicast() {
                Destination::Multicast
            } else {
                Destination::Unicast
            }
        }
        IpAddr::V6(ip) => {
            if ip.is_multicast() {
                Destination::Multicast
            } else {
                Destination::Unicast
            }
        }
    }
}

/// IPv6 interface-local multicast (ff01::/16) has no meaning beyond one node
/// and is never replicated.
pub fn is_interface_local_multicast(dst: IpAddr) -> bool {
    matches!(dst, IpAddr::V6(ip) if ip.segments()[0] == 0xff01)
}

/// Link-local unicast address (fe80::/10).
pub fn is_link_local(dst: IpAddr) -> bool {
    matches!(dst, IpAddr::V6(ip) if ip.segments()[0] & 0xffc0 == 0xfe80)
}

/// A synthetic, stable link-local address for a node.
///
/// Linux TUN devices auto-generate a random stable-privacy link-local address.
/// IPv6 link-scoped multicast carries that address as its source, so peers
/// cannot validate it against the overlay credential. We replace it with an
/// address derived from the node's Ed25519 identity instead: every peer can
/// compute the same value from the authenticated `NodeId`, which keeps
/// link-scoped multicast source addresses stable and spoof-proof.
pub fn link_local_for(node: NodeId) -> Ipv6Addr {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(node.as_bytes());
    let mut iid = [0u8; 8];
    iid.copy_from_slice(&digest[..8]);
    if iid == [0u8; 8] {
        iid[7] = 1;
    }
    Ipv6Addr::new(
        0xfe80,
        0,
        0,
        0,
        u16::from_be_bytes([iid[0], iid[1]]),
        u16::from_be_bytes([iid[2], iid[3]]),
        u16::from_be_bytes([iid[4], iid[5]]),
        u16::from_be_bytes([iid[6], iid[7]]),
    )
}

/// Groups every host on the link implicitly joins, plus pure control groups.
/// They are never advertised or snooped; all of them either go to every peer
/// or are not replicated at all.
pub fn is_implicit_group(dst: IpAddr) -> bool {
    match dst {
        IpAddr::V4(ip) => matches!(
            ip.octets(),
            [224, 0, 0, 1] | [224, 0, 0, 2] | [224, 0, 0, 22]
        ),
        IpAddr::V6(ip) => {
            let segments = ip.segments();
            (segments[0] == 0xff02
                && segments[1..7].iter().all(|segment| *segment == 0)
                && matches!(segments[7], 1 | 2 | 0x16))
                || (segments[0] == 0xff02
                    && segments[1..5].iter().all(|segment| *segment == 0)
                    && segments[5] == 1
                    && segments[6] & 0xff00 == 0xff00)
        }
    }
}

/// True when a group can be replicated at all.
pub fn is_replicable_group(dst: IpAddr) -> bool {
    match dst {
        IpAddr::V4(ip) => ip.is_multicast(),
        IpAddr::V6(ip) => ip.is_multicast() && ip.segments()[0] != 0xff01,
    }
}

/// True when the packet is IGMP, MLD or ICMPv6 Neighbor Discovery.
///
/// These are local link protocols. In the overlay they are replaced by the
/// LSA subscription sync (IGMP/MLD) or are meaningless without NDP
/// (133..=136), so they are never replicated.
pub fn is_membership_control(info: &PacketInfo, packet: &[u8]) -> bool {
    match info.protocol {
        2 => true,
        58 => upper_layer(packet).is_some_and(|layer| {
            // Only the first fragment contains the ICMPv6 header. A
            // non-first fragment's payload byte must not be mistaken for an
            // MLD/NDP type (that would drop arbitrary large ICMPv6 data).
            !is_non_first_fragment(&layer)
                && layer.protocol == 58
                && packet
                    .get(layer.offset)
                    .is_some_and(|kind| matches!(kind, 130..=136 | 143))
        }),
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MembershipChange {
    Join(IpAddr),
    Leave(IpAddr),
}

/// Parse an IGMP/MLD membership report into join/leave changes.
///
/// Returns `None` only when the packet cannot be an IGMP/MLD report at all.
/// A valid control packet without membership records (e.g. an IGMP query)
/// returns `Some(vec![])`. Every access is bounds-checked; malformed records
/// abort the whole parse instead of applying a partial update.
pub fn membership_changes(packet: &[u8], info: &PacketInfo) -> Option<Vec<MembershipChange>> {
    let UpperLayer {
        protocol,
        offset,
        fragment_offset,
    } = upper_layer(packet)?;
    if info.protocol != protocol {
        return None;
    }
    // A non-first fragment of a control packet carries no IGMP/MLD header.
    // Its payload bytes must not be read as a report: that would advertise
    // an arbitrary "group" taken from the middle of the datagram.
    if fragment_offset.is_some_and(|offset| offset > 0) {
        return Some(Vec::new());
    }
    let kind = *packet.get(offset)?;
    match (protocol, kind) {
        // IGMPv1/v2 membership report / leave.
        (2, 0x12 | 0x16) => Some(vec![MembershipChange::Join(read_v4(packet, offset + 4)?)]),
        (2, 0x17) => Some(vec![MembershipChange::Leave(read_v4(packet, offset + 4)?)]),
        // IGMPv3 membership report.
        (2, 0x22) => {
            let count = read_u16(packet, offset + 6)?;
            parse_records(packet, offset + 8, count, 4, 4)
        }
        // IGMP query: valid control, no membership change.
        (2, 0x11) => Some(Vec::new()),
        // MLDv1 listener report / done.
        (58, 131) => Some(vec![MembershipChange::Join(read_v6(packet, offset + 8)?)]),
        (58, 132) => Some(vec![MembershipChange::Leave(read_v6(packet, offset + 8)?)]),
        // MLDv2 membership report.
        (58, 143) => {
            let count = read_u16(packet, offset + 6)?;
            parse_records(packet, offset + 8, count, 16, 16)
        }
        // MLD query and the remaining ICMPv6 control types.
        (58, 130 | 133..=136) => Some(Vec::new()),
        _ => None,
    }
    .map(|changes| {
        changes
            .into_iter()
            .filter(|change| match change {
                MembershipChange::Join(group) | MembershipChange::Leave(group) => {
                    is_replicable_group(*group)
                }
            })
            .collect()
    })
}

fn read_u16(packet: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_be_bytes([
        *packet.get(offset)?,
        *packet.get(offset + 1)?,
    ]))
}

fn read_v4(packet: &[u8], offset: usize) -> Option<IpAddr> {
    let octets: [u8; 4] = packet.get(offset..offset + 4)?.try_into().ok()?;
    Some(IpAddr::V4(Ipv4Addr::from(octets)))
}

fn read_v6(packet: &[u8], offset: usize) -> Option<IpAddr> {
    let octets: [u8; 16] = packet.get(offset..offset + 16)?.try_into().ok()?;
    Some(IpAddr::V6(Ipv6Addr::from(octets)))
}

/// Parse the group-record list shared by IGMPv3 and MLDv2.
fn parse_records(
    packet: &[u8],
    start: usize,
    count: u16,
    group_len: usize,
    source_len: usize,
) -> Option<Vec<MembershipChange>> {
    // Bound the work done for a hostile packet before touching the record loop.
    if usize::from(count) > 4096 {
        return None;
    }
    let mut offset = start;
    let mut changes = Vec::new();
    for _ in 0..count {
        let record = packet.get(offset..offset + 4)?;
        let record_type = record[0];
        let aux_len = usize::from(record[1]) * 4;
        let sources = usize::from(u16::from_be_bytes([record[2], record[3]]));
        let group = match group_len {
            4 => read_v4(packet, offset + 4)?,
            16 => read_v6(packet, offset + 4)?,
            _ => return None,
        };
        let sources_end = offset
            .checked_add(4 + group_len)?
            .checked_add(sources.checked_mul(source_len)?)?;
        if sources_end > packet.len() {
            return None;
        }
        let next = sources_end.checked_add(aux_len)?;
        if next > packet.len() {
            return None;
        }
        match record_type {
            // MODE_IS_INCLUDE with no sources is a leave; with sources it is
            // a join. MODE_IS_EXCLUDE is a join (the empty list means "all").
            1 => changes.push(if sources == 0 {
                MembershipChange::Leave(group)
            } else {
                MembershipChange::Join(group)
            }),
            2 | 4 | 5 => changes.push(MembershipChange::Join(group)),
            // CHANGE_TO_INCLUDE_MODE with no sources leaves the group;
            // BLOCK_OLD_SOURCES (6) does not change membership.
            3 => changes.push(if sources == 0 {
                MembershipChange::Leave(group)
            } else {
                MembershipChange::Join(group)
            }),
            _ => {}
        }
        offset = next;
    }
    Some(changes)
}

/// Build an IGMPv2 General Query from 0.0.0.0 to 224.0.0.1.
///
/// The source must not be the local interface address: Linux ignores queries
/// that appear to come from itself, so an agent-sourced query with the overlay
/// IP would never refresh the local membership table. 0.0.0.0 is the standard
/// "no address yet" querier source and is accepted by the kernel.
pub fn igmp_general_query() -> Vec<u8> {
    let mut packet = vec![0u8; 28];
    packet[0] = 0x45;
    packet[2..4].copy_from_slice(&28u16.to_be_bytes());
    packet[8] = 1;
    packet[9] = 2;
    packet[12..16].copy_from_slice(&[0, 0, 0, 0]);
    packet[16..20].copy_from_slice(&[224, 0, 0, 1]);
    recompute_ipv4_checksum(&mut packet);
    packet[20] = 0x11;
    packet[21] = 10; // 1 second maximum response time
    let sum = checksum(&packet[20..]);
    packet[22..24].copy_from_slice(&sum.to_be_bytes());
    packet
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PacketInfo {
    pub src: IpAddr,
    pub dst: IpAddr,
    pub ttl: u8,
    pub protocol: u8,
    pub src_port: Option<u16>,
    pub dst_port: Option<u16>,
    /// Present for IPv4/IPv6 fragments. Non-first fragments have no ports.
    pub fragment: Option<FragmentInfo>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FragmentInfo {
    pub id: u32,
    pub offset: u16,
    pub more: bool,
}

impl PacketInfo {
    pub fn parse(packet: &[u8]) -> Option<Self> {
        match packet.first()? >> 4 {
            4 => parse_v4(packet),
            6 => parse_v6(packet),
            _ => None,
        }
    }
}

fn parse_v4(packet: &[u8]) -> Option<PacketInfo> {
    if packet.len() < 20 {
        return None;
    }
    let ihl = (packet[0] & 0x0f) as usize * 4;
    if ihl < 20 || packet.len() < ihl {
        return None;
    }
    let protocol = packet[9];
    let ttl = packet[8];
    let src = Ipv4Addr::new(packet[12], packet[13], packet[14], packet[15]);
    let dst = Ipv4Addr::new(packet[16], packet[17], packet[18], packet[19]);
    let frag = u16::from_be_bytes([packet[6], packet[7]]);
    let offset = (frag & 0x1fff) * 8;
    let more = frag & 0x2000 != 0;
    let fragment = (offset > 0 || more).then_some(FragmentInfo {
        id: u16::from_be_bytes([packet[4], packet[5]]) as u32,
        offset,
        more,
    });
    let (src_port, dst_port) = if offset == 0 {
        ports(packet, ihl, protocol)
    } else {
        (None, None)
    };
    Some(PacketInfo {
        src: IpAddr::V4(src),
        dst: IpAddr::V4(dst),
        ttl,
        protocol,
        src_port,
        dst_port,
        fragment,
    })
}

fn parse_v6(packet: &[u8]) -> Option<PacketInfo> {
    if packet.len() < 40 {
        return None;
    }
    let mut next = packet[6];
    let ttl = packet[7];
    let src = Ipv6Addr::from(<[u8; 16]>::try_from(&packet[8..24]).ok()?);
    let dst = Ipv6Addr::from(<[u8; 16]>::try_from(&packet[24..40]).ok()?);
    let mut offset = 40;
    let mut fragment = None;
    let mut ports_protocol;
    while matches!(next, 0 | 43 | 60) {
        if packet.len() < offset + 2 {
            return None;
        }
        let len = (packet[offset + 1] as usize + 1) * 8;
        if packet.len() < offset + len {
            return None;
        }
        next = packet[offset];
        offset += len;
    }
    // The final next-header value is the upper-layer protocol once all
    // extension headers have been walked. Without this, a packet carrying a
    // Hop-by-Hop Router Alert (MLD) or Destination Options header would be
    // reported as protocol 0/43/60 instead of ICMPv6/TCP/UDP.
    ports_protocol = next;
    if next == 44 {
        if packet.len() < offset + 8 {
            return None;
        }
        ports_protocol = packet[offset];
        let field = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]);
        let frag_offset = field >> 3;
        let more = field & 1 != 0;
        fragment = Some(FragmentInfo {
            id: u32::from_be_bytes([
                packet[offset + 4],
                packet[offset + 5],
                packet[offset + 6],
                packet[offset + 7],
            ]),
            offset: frag_offset * 8,
            more,
        });
        offset += 8;
    }
    let (src_port, dst_port) = if fragment.is_none_or(|f| f.offset == 0) {
        ports(packet, offset, ports_protocol)
    } else {
        (None, None)
    };
    Some(PacketInfo {
        src: IpAddr::V6(src),
        dst: IpAddr::V6(dst),
        ttl,
        protocol: ports_protocol,
        src_port,
        dst_port,
        fragment,
    })
}

fn ports(packet: &[u8], offset: usize, protocol: u8) -> (Option<u16>, Option<u16>) {
    if !matches!(protocol, 6 | 17) || packet.len() < offset + 4 {
        return (None, None);
    }
    let src = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
    let dst = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]);
    (Some(src), Some(dst))
}

/// Stable 5-tuple flow hash (FNV-1a).
pub fn flow_hash(info: &PacketInfo) -> u32 {
    let mut hash = 0x811c9dc5u32;
    let mut write = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= *byte as u32;
            hash = hash.wrapping_mul(0x01000193);
        }
    };
    match info.src {
        IpAddr::V4(ip) => write(&ip.octets()),
        IpAddr::V6(ip) => write(&ip.octets()),
    }
    match info.dst {
        IpAddr::V4(ip) => write(&ip.octets()),
        IpAddr::V6(ip) => write(&ip.octets()),
    }
    write(&[info.protocol]);
    if info.fragment.is_none() {
        write(&info.src_port.unwrap_or(0).to_be_bytes());
        write(&info.dst_port.unwrap_or(0).to_be_bytes());
    }
    hash
}

/// Set the DSCP field (IPv4 TOS / IPv6 traffic class), preserving ECN.
pub fn set_dscp(packet: &mut [u8], dscp: u8) -> bool {
    if dscp > 63 {
        return false;
    }
    match packet.first().map(|b| b >> 4) {
        Some(4) if packet.len() >= 20 => {
            packet[1] = (packet[1] & 0x03) | ((dscp & 0x3f) << 2);
            recompute_ipv4_checksum(packet);
            true
        }
        Some(6) if packet.len() >= 40 => {
            let ecn = packet[1] & 0x3f;
            packet[0] = (packet[0] & 0xf0) | ((dscp >> 2) & 0x0f);
            packet[1] = ((dscp & 0x03) << 6) | ecn;
            true
        }
        _ => false,
    }
}

pub fn dscp(packet: &[u8]) -> Option<u8> {
    match packet.first().map(|b| b >> 4) {
        Some(4) if packet.len() >= 20 => Some(packet[1] >> 2),
        Some(6) if packet.len() >= 40 => Some(((packet[0] & 0x0f) << 2) | (packet[1] >> 6)),
        _ => None,
    }
}

fn recompute_ipv4_checksum(packet: &mut [u8]) {
    let ihl = (packet[0] & 0x0f) as usize * 4;
    if packet.len() < ihl || ihl < 20 {
        return;
    }
    packet[10] = 0;
    packet[11] = 0;
    let mut sum = 0u32;
    for chunk in packet[..ihl].chunks(2) {
        let word = if chunk.len() == 2 {
            u16::from_be_bytes([chunk[0], chunk[1]])
        } else {
            u16::from_be_bytes([chunk[0], 0])
        };
        sum += word as u32;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    packet[10..12].copy_from_slice(&(!(sum as u16)).to_be_bytes());
}

/// Clamp the TCP MSS option to the overlay MTU. Returns true if modified.
pub fn clamp_tcp_mss(packet: &mut [u8], mtu: u16) -> bool {
    let Some(layer) = upper_layer(packet) else {
        return false;
    };
    // Only the first fragment opens with the TCP header. A non-first
    // fragment's payload is mid-stream data; parsing it as a header could
    // "find" an MSS option and rewrite payload bytes.
    if layer.protocol != 6 || is_non_first_fragment(&layer) {
        return false;
    }
    match packet.first().map(|b| b >> 4) {
        Some(4) => {
            let max = mtu.saturating_sub(40);
            clamp_tcp(packet, layer.offset, max, true)
        }
        Some(6) => {
            // Follow IPv6 extension headers to the TCP header. Stopping at
            // the fixed header would skip MSS clamping for packets carrying
            // Hop-by-Hop/Destination options.
            let max = mtu.saturating_sub(60);
            clamp_tcp(packet, layer.offset, max, false)
        }
        _ => false,
    }
}

fn clamp_tcp(packet: &mut [u8], offset: usize, max_mss: u16, v4: bool) -> bool {
    if packet.len() < offset + 20 {
        return false;
    }
    let data_offset = (packet[offset + 12] >> 4) as usize * 4;
    if data_offset < 20 || packet.len() < offset + data_offset {
        return false;
    }
    let mut pos = offset + 20;
    let end = offset + data_offset;
    let mut mss_pos = None;
    while pos < end {
        let kind = packet[pos];
        if kind == 0 {
            break;
        }
        if kind == 1 {
            pos += 1;
            continue;
        }
        if pos + 1 >= end {
            break;
        }
        let len = packet[pos + 1] as usize;
        if len < 2 || pos + len > end {
            break;
        }
        if kind == 2 && len == 4 {
            mss_pos = Some(pos + 2);
            break;
        }
        pos += len;
    }
    let Some(mss_pos) = mss_pos else {
        return false;
    };
    let mss = u16::from_be_bytes([packet[mss_pos], packet[mss_pos + 1]]);
    if mss <= max_mss {
        return false;
    }
    packet[mss_pos..mss_pos + 2].copy_from_slice(&max_mss.to_be_bytes());
    packet[offset + 16] = 0;
    packet[offset + 17] = 0;
    let tcp_len = packet.len() - offset;
    let mut sum = 0u32;
    if v4 {
        for chunk in packet[12..20].chunks(2) {
            sum += u16::from_be_bytes([chunk[0], chunk[1]]) as u32;
        }
        sum += 6;
        sum += tcp_len as u32;
    } else {
        for chunk in packet[8..40].chunks(2) {
            sum += u16::from_be_bytes([chunk[0], chunk[1]]) as u32;
        }
        sum += (tcp_len as u32) >> 16;
        sum += (tcp_len as u32) & 0xffff;
        sum += 6;
    }
    let mut i = offset;
    while i + 1 < packet.len() {
        sum += u16::from_be_bytes([packet[i], packet[i + 1]]) as u32;
        i += 2;
    }
    if i < packet.len() {
        sum += u16::from_be_bytes([packet[i], 0]) as u32;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    packet[offset + 16..offset + 18].copy_from_slice(&(!(sum as u16)).to_be_bytes());
    true
}

/// Build an ICMP/ICMPv6 "packet too big" error addressed to the original source.
pub fn icmp_too_big(original: &[u8], mtu: u16, local: IpAddr, overlay: &IpNet) -> Option<Vec<u8>> {
    let info = PacketInfo::parse(original)?;
    // Broadcast/multicast never triggers ICMP (RFC 1812 §4.3.2.7,
    // RFC 4443 §2.4); the classifier also covers directed broadcasts.
    if is_icmp_error(original) || classify(info.dst, overlay) != Destination::Unicast {
        return None; // never generate errors for errors, but ICMP Echo may get PTB
    }
    match (local, info.src) {
        (IpAddr::V4(src), IpAddr::V4(dst)) => {
            let quote = original.len().min(28);
            let total = 20 + 8 + quote;
            let mut out = vec![0u8; total];
            out[0] = 0x45;
            out[2..4].copy_from_slice(&(total as u16).to_be_bytes());
            out[8] = 64;
            out[9] = 1;
            out[12..16].copy_from_slice(&src.octets());
            out[16..20].copy_from_slice(&dst.octets());
            recompute_ipv4_checksum(&mut out);
            out[20] = 3; // destination unreachable
            out[21] = 4; // fragmentation needed
            out[26..28].copy_from_slice(&mtu.to_be_bytes());
            out[28..28 + quote].copy_from_slice(&original[..quote]);
            let sum = checksum(&out[20..]);
            out[22..24].copy_from_slice(&sum.to_be_bytes());
            Some(out)
        }
        (IpAddr::V6(src), IpAddr::V6(dst)) => {
            let quote = original.len().min(1232);
            let total = 40 + 8 + quote;
            let mut out = vec![0u8; total];
            out[0] = 0x60;
            out[4..6].copy_from_slice(&((8 + quote) as u16).to_be_bytes());
            out[6] = 58;
            out[7] = 64;
            out[8..24].copy_from_slice(&src.octets());
            out[24..40].copy_from_slice(&dst.octets());
            out[40] = 2; // packet too big
            out[44..48].copy_from_slice(&(mtu as u32).to_be_bytes());
            out[48..48 + quote].copy_from_slice(&original[..quote]);
            let sum = checksum_v6(&src.octets(), &dst.octets(), 58, &out[40..]);
            out[42..44].copy_from_slice(&sum.to_be_bytes());
            Some(out)
        }
        _ => None,
    }
}

/// Where the upper-layer payload starts, after IPv4 options or IPv6
/// extension headers.
struct UpperLayer {
    protocol: u8,
    offset: usize,
    /// How far into the fragmented datagram this packet begins, in octets
    /// (IPv6's 8-octet field units are normalized here). `Some(0)` is the
    /// first fragment; only that one opens with the upper-layer header.
    fragment_offset: Option<u16>,
}

fn upper_layer(packet: &[u8]) -> Option<UpperLayer> {
    match packet.first()? >> 4 {
        4 => {
            if packet.len() < 20 {
                return None;
            }
            let ihl = usize::from(packet[0] & 0x0f) * 4;
            if ihl < 20 || packet.len() < ihl {
                return None;
            }
            let fragment_offset = (u16::from_be_bytes([packet[6], packet[7]]) & 0x1fff) * 8;
            Some(UpperLayer {
                protocol: packet[9],
                offset: ihl,
                fragment_offset: Some(fragment_offset),
            })
        }
        6 if packet.len() >= 40 => {
            let mut next = packet[6];
            let mut offset = 40usize;
            let mut fragment_offset = None;
            for _ in 0..8 {
                match next {
                    0 | 43 | 60 => {
                        if packet.len() < offset + 2 {
                            return None;
                        }
                        let length = (usize::from(packet[offset + 1]) + 1) * 8;
                        if packet.len() < offset + length {
                            return None;
                        }
                        next = packet[offset];
                        offset += length;
                    }
                    51 => {
                        if packet.len() < offset + 2 {
                            return None;
                        }
                        let length = (usize::from(packet[offset + 1]) + 2) * 4;
                        if packet.len() < offset + length {
                            return None;
                        }
                        next = packet[offset];
                        offset += length;
                    }
                    44 => {
                        if packet.len() < offset + 8 {
                            return None;
                        }
                        let field = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]);
                        fragment_offset = Some(field & 0xfff8);
                        next = packet[offset];
                        offset += 8;
                    }
                    _ => {
                        return Some(UpperLayer {
                            protocol: next,
                            offset,
                            fragment_offset,
                        });
                    }
                }
            }
            None
        }
        _ => None,
    }
}

/// True when the packet is anything other than the first fragment of a
/// fragmented datagram: its payload is mid-stream data, not a header.
fn is_non_first_fragment(layer: &UpperLayer) -> bool {
    layer.fragment_offset.is_some_and(|offset| offset > 0)
}

/// True when the packet is itself an ICMP error (never answer those again).
pub(crate) fn is_icmp_error(original: &[u8]) -> bool {
    let Some(layer) = upper_layer(original) else {
        return true;
    };
    // Do not inspect the payload of a non-first fragment: it has no ICMP
    // header, and generating an error for a fragment is not useful. Treat it
    // as "do not answer" (true) rather than misclassifying payload bytes.
    if is_non_first_fragment(&layer) {
        return true;
    }
    match layer.protocol {
        1 => matches!(original.get(layer.offset), Some(3 | 4 | 5 | 11 | 12)),
        58 => matches!(original.get(layer.offset), Some(1..=4)),
        _ => false,
    }
}

/// Build an ICMP administratively-prohibited error for a denied packet.
///
/// Quoting is limited to the IP header + 8 bytes as required by RFC 792/4443.
pub fn icmp_admin_prohibited(original: &[u8], local: IpAddr, overlay: &IpNet) -> Option<Vec<u8>> {
    let info = PacketInfo::parse(original)?;
    if is_icmp_error(original) || classify(info.dst, overlay) != Destination::Unicast {
        return None; // never generate errors for errors or replicated traffic
    }
    match (local, info.src) {
        (IpAddr::V4(src), IpAddr::V4(dst)) => {
            let quote = original.len().min(28);
            let total = 20 + 8 + quote;
            let mut out = vec![0u8; total];
            out[0] = 0x45;
            out[2..4].copy_from_slice(&(total as u16).to_be_bytes());
            out[8] = 64;
            out[9] = 1;
            out[12..16].copy_from_slice(&src.octets());
            out[16..20].copy_from_slice(&dst.octets());
            recompute_ipv4_checksum(&mut out);
            out[20] = 3; // destination unreachable
            out[21] = 13; // administratively prohibited
            out[28..28 + quote].copy_from_slice(&original[..quote]);
            let sum = checksum(&out[20..]);
            out[22..24].copy_from_slice(&sum.to_be_bytes());
            Some(out)
        }
        (IpAddr::V6(src), IpAddr::V6(dst)) => {
            let quote = original.len().min(1232);
            let total = 40 + 8 + quote;
            let mut out = vec![0u8; total];
            out[0] = 0x60;
            out[4..6].copy_from_slice(&((8 + quote) as u16).to_be_bytes());
            out[6] = 58;
            out[7] = 64;
            out[8..24].copy_from_slice(&src.octets());
            out[24..40].copy_from_slice(&dst.octets());
            out[40] = 1; // destination unreachable
            out[41] = 1; // administratively prohibited
            out[48..48 + quote].copy_from_slice(&original[..quote]);
            let sum = checksum_v6(&src.octets(), &dst.octets(), 58, &out[40..]);
            out[42..44].copy_from_slice(&sum.to_be_bytes());
            Some(out)
        }
        _ => None,
    }
}

#[allow(clippy::chunks_exact_to_as_chunks)]
fn checksum(bytes: &[u8]) -> u16 {
    let mut sum = 0u32;
    let mut chunks = bytes.chunks_exact(2);
    for chunk in &mut chunks {
        sum += u16::from_be_bytes([chunk[0], chunk[1]]) as u32;
    }
    if let Some(rest) = chunks.remainder().first() {
        sum += u16::from_be_bytes([*rest, 0]) as u32;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

#[allow(clippy::chunks_exact_to_as_chunks)]
fn checksum_v6(src: &[u8; 16], dst: &[u8; 16], next: u8, payload: &[u8]) -> u16 {
    let mut sum = 0u32;
    for chunk in src.chunks_exact(2) {
        sum += u16::from_be_bytes([chunk[0], chunk[1]]) as u32;
    }
    for chunk in dst.chunks_exact(2) {
        sum += u16::from_be_bytes([chunk[0], chunk[1]]) as u32;
    }
    sum += (payload.len() as u32) >> 16;
    sum += (payload.len() as u32) & 0xffff;
    sum += next as u32;
    let mut chunks = payload.chunks_exact(2);
    for chunk in &mut chunks {
        sum += u16::from_be_bytes([chunk[0], chunk[1]]) as u32;
    }
    if let Some(rest) = chunks.remainder().first() {
        sum += u16::from_be_bytes([*rest, 0]) as u32;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// Decrement IPv4 TTL / IPv6 hop limit in place. Returns false if it would reach 0.
pub fn decrement_ttl(packet: &mut [u8]) -> bool {
    match packet.first().map(|b| b >> 4) {
        Some(4) if packet.len() >= 20 => {
            if packet[8] <= 1 {
                return false;
            }
            packet[8] -= 1;
            // IPv4 header checksum.
            packet[10] = 0;
            packet[11] = 0;
            let ihl = (packet[0] & 0x0f) as usize * 4;
            if packet.len() >= ihl {
                let mut sum = 0u32;
                for chunk in packet[..ihl].chunks(2) {
                    let word = if chunk.len() == 2 {
                        u16::from_be_bytes([chunk[0], chunk[1]])
                    } else {
                        u16::from_be_bytes([chunk[0], 0])
                    };
                    sum += word as u32;
                }
                while sum >> 16 != 0 {
                    sum = (sum & 0xffff) + (sum >> 16);
                }
                let checksum = !(sum as u16);
                packet[10..12].copy_from_slice(&checksum.to_be_bytes());
            }
            true
        }
        Some(6) if packet.len() >= 40 => {
            if packet[7] <= 1 {
                return false;
            }
            packet[7] -= 1;
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overlay() -> IpNet {
        "10.0.0.0/8".parse().unwrap()
    }

    fn v4_packet() -> Vec<u8> {
        let mut p = vec![0u8; 20 + 8];
        p[0] = 0x45;
        p[8] = 64;
        p[9] = 6;
        p[12..16].copy_from_slice(&[10, 7, 0, 1]);
        p[16..20].copy_from_slice(&[10, 7, 0, 2]);
        p[20..22].copy_from_slice(&1234u16.to_be_bytes());
        p[22..24].copy_from_slice(&80u16.to_be_bytes());
        p
    }

    #[test]
    fn classify_covers_broadcast_multicast_and_directed_broadcast() {
        let overlay: ipnet::IpNet = "10.7.0.0/16".parse().unwrap();
        assert_eq!(
            classify("255.255.255.255".parse().unwrap(), &overlay),
            Destination::Broadcast
        );
        assert_eq!(
            classify("10.7.255.255".parse().unwrap(), &overlay),
            Destination::Broadcast
        );
        assert_eq!(
            classify("10.7.0.1".parse().unwrap(), &overlay),
            Destination::Unicast
        );
        assert_eq!(
            classify("224.0.0.1".parse().unwrap(), &overlay),
            Destination::Multicast
        );
        assert_eq!(
            classify("239.1.1.1".parse().unwrap(), &overlay),
            Destination::Multicast
        );
        assert_eq!(
            classify("ff02::fb".parse().unwrap(), &overlay),
            Destination::Multicast
        );
        assert_eq!(
            classify("fd00::1".parse().unwrap(), &overlay),
            Destination::Unicast
        );
        // A /31 has no directed broadcast address.
        let p2p: ipnet::IpNet = "10.9.0.0/31".parse().unwrap();
        assert_eq!(
            classify("10.9.0.1".parse().unwrap(), &p2p),
            Destination::Unicast
        );
        assert!(is_interface_local_multicast("ff01::1".parse().unwrap()));
        assert!(!is_interface_local_multicast("ff02::1".parse().unwrap()));
    }

    #[test]
    fn implicit_groups_include_solicited_node_and_control_groups() {
        for group in [
            "224.0.0.1",
            "224.0.0.2",
            "224.0.0.22",
            "ff02::1",
            "ff02::2",
            "ff02::16",
            "ff02::1:ff12:3456",
        ] {
            assert!(is_implicit_group(group.parse().unwrap()), "{group}");
        }
        assert!(!is_implicit_group("239.1.1.1".parse().unwrap()));
        assert!(!is_implicit_group("ff02::fb".parse().unwrap()));
    }

    #[test]
    fn link_local_is_stable_and_identity_derived() {
        let node = NodeId::new([7u8; 32]);
        let address = link_local_for(node);
        assert_eq!(address, link_local_for(node));
        assert!(is_link_local(IpAddr::V6(address)));
        assert_ne!(address, link_local_for(NodeId::new([8u8; 32])));
        assert_eq!(address.segments()[0], 0xfe80);
    }

    fn igmp_v2(kind: u8, group: [u8; 4]) -> Vec<u8> {
        let mut packet = vec![0u8; 28];
        packet[0] = 0x45;
        packet[2..4].copy_from_slice(&28u16.to_be_bytes());
        packet[8] = 1;
        packet[9] = 2;
        packet[12..16].copy_from_slice(&[10, 7, 0, 1]);
        packet[16..20].copy_from_slice(&[224, 0, 0, 22]);
        packet[20] = kind;
        packet[24..28].copy_from_slice(&group);
        packet
    }

    #[test]
    fn parses_igmp_v2_join_and_leave() {
        let join = igmp_v2(0x16, [239, 1, 1, 1]);
        let info = PacketInfo::parse(&join).unwrap();
        assert_eq!(
            membership_changes(&join, &info).unwrap(),
            vec![MembershipChange::Join("239.1.1.1".parse().unwrap())]
        );
        let leave = igmp_v2(0x17, [239, 1, 1, 1]);
        let info = PacketInfo::parse(&leave).unwrap();
        assert_eq!(
            membership_changes(&leave, &info).unwrap(),
            vec![MembershipChange::Leave("239.1.1.1".parse().unwrap())]
        );
        // Queries are control packets, not membership changes.
        let query = igmp_v2(0x11, [0, 0, 0, 0]);
        let info = PacketInfo::parse(&query).unwrap();
        assert!(membership_changes(&query, &info).unwrap().is_empty());
    }

    #[test]
    fn parses_igmp_v3_group_records() {
        let mut packet = vec![0u8; 20 + 8 + 8 + 8];
        let total = packet.len() as u16;
        packet[0] = 0x45;
        packet[2..4].copy_from_slice(&total.to_be_bytes());
        packet[8] = 1;
        packet[9] = 2;
        packet[12..16].copy_from_slice(&[10, 7, 0, 1]);
        packet[16..20].copy_from_slice(&[224, 0, 0, 22]);
        packet[20] = 0x22;
        packet[26..28].copy_from_slice(&2u16.to_be_bytes());
        // Record 1: CHANGE_TO_EXCLUDE_MODE -> join.
        packet[28] = 4;
        packet[32..36].copy_from_slice(&[239, 1, 1, 1]);
        // Record 2: CHANGE_TO_INCLUDE_MODE with no sources -> leave.
        packet[36] = 3;
        packet[40..44].copy_from_slice(&[239, 2, 2, 2]);
        let info = PacketInfo::parse(&packet).unwrap();
        assert_eq!(
            membership_changes(&packet, &info).unwrap(),
            vec![
                MembershipChange::Join("239.1.1.1".parse().unwrap()),
                MembershipChange::Leave("239.2.2.2".parse().unwrap())
            ]
        );
        // A truncated record list must not apply a partial update.
        let info = PacketInfo::parse(&packet[..40]).unwrap();
        assert!(membership_changes(&packet[..40], &info).is_none());
    }

    #[test]
    fn parses_mld_v1_and_v2() {
        let mut v1 = vec![0u8; 40 + 24];
        v1[0] = 0x60;
        v1[6] = 58;
        v1[40] = 131;
        v1[48..64].copy_from_slice(&"ff02::fb".parse::<Ipv6Addr>().unwrap().octets());
        let info = PacketInfo::parse(&v1).unwrap();
        assert_eq!(
            membership_changes(&v1, &info).unwrap(),
            vec![MembershipChange::Join("ff02::fb".parse().unwrap())]
        );
        v1[40] = 132;
        let info = PacketInfo::parse(&v1).unwrap();
        assert_eq!(
            membership_changes(&v1, &info).unwrap(),
            vec![MembershipChange::Leave("ff02::fb".parse().unwrap())]
        );

        let mut v2 = vec![0u8; 40 + 8 + 20];
        v2[0] = 0x60;
        v2[6] = 58;
        v2[40] = 143;
        v2[46..48].copy_from_slice(&1u16.to_be_bytes());
        v2[48] = 4;
        v2[52..68].copy_from_slice(&"ff02::fb".parse::<Ipv6Addr>().unwrap().octets());
        let info = PacketInfo::parse(&v2).unwrap();
        assert_eq!(
            membership_changes(&v2, &info).unwrap(),
            vec![MembershipChange::Join("ff02::fb".parse().unwrap())]
        );
    }

    #[test]
    fn identifies_membership_and_ndp_control_packets() {
        let igmp = igmp_v2(0x16, [239, 1, 1, 1]);
        assert!(is_membership_control(
            &PacketInfo::parse(&igmp).unwrap(),
            &igmp
        ));
        let mut mld = vec![0u8; 48];
        mld[0] = 0x60;
        mld[6] = 58;
        mld[40] = 143;
        assert!(is_membership_control(
            &PacketInfo::parse(&mld).unwrap(),
            &mld
        ));
        let mut ndp = vec![0u8; 48];
        ndp[0] = 0x60;
        ndp[6] = 58;
        ndp[40] = 135;
        assert!(is_membership_control(
            &PacketInfo::parse(&ndp).unwrap(),
            &ndp
        ));
        let mut udp = vec![0u8; 28];
        udp[0] = 0x45;
        udp[9] = 17;
        assert!(!is_membership_control(
            &PacketInfo::parse(&udp).unwrap(),
            &udp
        ));
    }

    #[test]
    fn igmp_query_has_a_valid_checksum() {
        let query = igmp_general_query();
        assert_eq!(query.len(), 28);
        assert_eq!(query[9], 2);
        assert_eq!(&query[12..16], &[0, 0, 0, 0]);
        assert_eq!(&query[16..20], &[224, 0, 0, 1]);
        assert_eq!(query[20], 0x11);
        assert_eq!(checksum(&query[20..]), 0);
    }

    #[test]
    fn icmp_errors_are_suppressed_for_replicated_destinations() {
        let overlay: ipnet::IpNet = "10.7.0.0/16".parse().unwrap();
        let mut packet = v4_packet();
        packet[16..20].copy_from_slice(&[224, 0, 0, 1]);
        assert!(icmp_too_big(&packet, 1200, "10.7.0.1".parse().unwrap(), &overlay).is_none());
        assert!(icmp_admin_prohibited(&packet, "10.7.0.1".parse().unwrap(), &overlay).is_none());
        packet[16..20].copy_from_slice(&[10, 7, 255, 255]);
        assert!(icmp_too_big(&packet, 1200, "10.7.0.1".parse().unwrap(), &overlay).is_none());
        packet[16..20].copy_from_slice(&[10, 7, 0, 2]);
        assert!(icmp_too_big(&packet, 1200, "10.7.0.1".parse().unwrap(), &overlay).is_some());
    }

    #[test]
    fn header_roundtrip() {
        let h = MeshHeader::new(NetworkId::new(), 64, 0xdeadbeef);
        let encoded = h.encode();
        assert_eq!(MeshHeader::decode(&encoded).unwrap(), h);
        assert!(MeshHeader::decode(&encoded[..10]).is_none());
    }

    #[test]
    fn parse_v4() {
        let p = v4_packet();
        let info = PacketInfo::parse(&p).unwrap();
        assert_eq!(info.src, "10.7.0.1".parse::<IpAddr>().unwrap());
        assert_eq!(info.dst, "10.7.0.2".parse::<IpAddr>().unwrap());
        assert_eq!(info.src_port, Some(1234));
        assert_eq!(info.dst_port, Some(80));
        assert_eq!(info.protocol, 6);
    }

    #[test]
    fn ttl_decrement_checksum() {
        let mut p = v4_packet();
        assert!(decrement_ttl(&mut p));
        assert_eq!(p[8], 63);
        assert_ne!(u16::from_be_bytes([p[10], p[11]]), 0);
    }

    #[test]
    fn dscp_roundtrip_and_checksum() {
        let mut p = v4_packet();
        assert!(set_dscp(&mut p, 46));
        assert_eq!(dscp(&p), Some(46));
        assert_ne!(u16::from_be_bytes([p[10], p[11]]), 0);
        let mut v6 = vec![0u8; 40];
        v6[0] = 0x60;
        assert!(set_dscp(&mut v6, 46));
        assert_eq!(dscp(&v6), Some(46));
    }
    #[test]
    fn clamps_ipv4_tcp_mss() {
        let mut p = vec![0u8; 44];
        p[0] = 0x45;
        p[2..4].copy_from_slice(&44u16.to_be_bytes());
        p[9] = 6;
        p[12..16].copy_from_slice(&[10, 0, 0, 1]);
        p[16..20].copy_from_slice(&[10, 0, 0, 2]);
        p[20 + 12] = 6 << 4;
        p[40] = 2;
        p[41] = 4;
        p[42..44].copy_from_slice(&1460u16.to_be_bytes());
        assert!(clamp_tcp_mss(&mut p, 1200));
        assert_eq!(u16::from_be_bytes([p[42], p[43]]), 1160);
        assert!(!clamp_tcp_mss(&mut p, 1200));
    }

    #[test]
    fn clamps_ipv6_tcp_mss() {
        let mut p = vec![0u8; 64];
        p[0] = 0x60;
        p[4..6].copy_from_slice(&24u16.to_be_bytes());
        p[6] = 6;
        p[40 + 12] = 6 << 4;
        p[60] = 2;
        p[61] = 4;
        p[62..64].copy_from_slice(&1460u16.to_be_bytes());
        assert!(clamp_tcp_mss(&mut p, 1200));
        assert_eq!(u16::from_be_bytes([p[62], p[63]]), 1140);
    }
    #[test]
    fn clamps_ipv6_tcp_mss_after_extension_headers() {
        let mut packet = vec![0u8; 40 + 8 + 24];
        packet[0] = 0x60;
        packet[6] = 0; // Hop-by-Hop
        packet[40] = 6; // TCP
        packet[41] = 0; // 8-byte extension header
        packet[48 + 12] = 6 << 4;
        packet[68] = 2;
        packet[69] = 4;
        packet[70..72].copy_from_slice(&1460u16.to_be_bytes());
        assert!(clamp_tcp_mss(&mut packet, 1200));
        assert_eq!(u16::from_be_bytes([packet[70], packet[71]]), 1140);
    }

    /// Bytes that merely look like a TCP header with an MSS option.
    fn fake_tcp_header(packet: &mut [u8], at: usize) {
        packet[at + 12] = 6 << 4; // data offset 24
        packet[at + 20] = 2; // MSS option
        packet[at + 21] = 4;
        packet[at + 22..at + 24].copy_from_slice(&1460u16.to_be_bytes());
    }

    #[test]
    fn non_first_fragments_are_never_parsed_as_tcp() {
        // IPv6: Fragment header with a non-zero offset, then "payload".
        let mut v6 = vec![0u8; 40 + 8 + 24];
        v6[0] = 0x60;
        v6[6] = 44;
        v6[40] = 6;
        v6[42..44].copy_from_slice(&(8u16 << 3).to_be_bytes());
        fake_tcp_header(&mut v6, 48);
        let before = v6.clone();
        assert!(!clamp_tcp_mss(&mut v6, 1200));
        assert_eq!(v6, before, "non-first IPv6 fragment payload was rewritten");

        // IPv4: protocol TCP with a non-zero fragment offset.
        let mut v4 = vec![0u8; 20 + 24];
        v4[0] = 0x45;
        v4[6] = 0x00;
        v4[7] = 0x40; // offset 8 units, no more fragments
        v4[9] = 6;
        fake_tcp_header(&mut v4, 20);
        let before = v4.clone();
        assert!(!clamp_tcp_mss(&mut v4, 1200));
        assert_eq!(v4, before, "non-first IPv4 fragment payload was rewritten");
    }

    #[test]
    fn first_fragments_are_still_clamped() {
        // IPv4 first fragment (offset 0, more fragments follow).
        let mut v4 = vec![0u8; 20 + 24];
        v4[0] = 0x45;
        v4[6] = 0x20; // more fragments
        v4[9] = 6;
        fake_tcp_header(&mut v4, 20);
        assert!(clamp_tcp_mss(&mut v4, 1200));
        assert_eq!(u16::from_be_bytes([v4[42], v4[43]]), 1160);

        // IPv6 first fragment behind a Fragment header.
        let mut v6 = vec![0u8; 40 + 8 + 24];
        v6[0] = 0x60;
        v6[6] = 44;
        v6[40] = 6;
        v6[42..44].copy_from_slice(&1u16.to_be_bytes()); // offset 0, M=1
        fake_tcp_header(&mut v6, 48);
        assert!(clamp_tcp_mss(&mut v6, 1200));
        assert_eq!(u16::from_be_bytes([v6[70], v6[71]]), 1140);
    }

    #[test]
    fn non_first_control_fragment_is_not_read_as_a_report() {
        // A non-first fragment of an ICMPv6 datagram whose first payload byte
        // happens to be the MLD "listener report" type.
        let mut packet = vec![0u8; 40 + 8 + 24];
        packet[0] = 0x60;
        packet[6] = 44;
        packet[40] = 58;
        packet[42..44].copy_from_slice(&(8u16 << 3).to_be_bytes());
        packet[48] = 131;
        packet[56..72].copy_from_slice(&"ff02::fb".parse::<Ipv6Addr>().unwrap().octets());
        let info = PacketInfo::parse(&packet).unwrap();
        assert_eq!(info.protocol, 58);
        assert_eq!(
            membership_changes(&packet, &info),
            Some(Vec::new()),
            "payload bytes were taken for a group address"
        );
        assert!(
            !is_membership_control(&info, &packet),
            "non-first ICMPv6 payload was mistaken for membership control"
        );
        assert!(
            is_icmp_error(&packet),
            "non-first fragment must not be parsed for an ICMP error type"
        );
    }

    #[test]
    fn parses_ipv4_fragment_offsets() {
        let mut p = vec![0u8; 40];
        p[0] = 0x45;
        p[6..8].copy_from_slice(&0x2000u16.to_be_bytes()); // MF, offset 0
        p[9] = 6;
        p[20..22].copy_from_slice(&1234u16.to_be_bytes());
        p[22..24].copy_from_slice(&80u16.to_be_bytes());
        let info = PacketInfo::parse(&p).unwrap();
        assert_eq!(
            info.fragment,
            Some(FragmentInfo {
                id: 0,
                offset: 0,
                more: true
            })
        );
        assert_eq!(info.src_port, Some(1234));
        p[6..8].copy_from_slice(&185u16.to_be_bytes()); // offset 1480
        let info = PacketInfo::parse(&p).unwrap();
        assert_eq!(
            info.fragment,
            Some(FragmentInfo {
                id: 0,
                offset: 1480,
                more: false
            })
        );
        assert_eq!(info.src_port, None);
    }

    #[test]
    fn parses_ipv6_upper_layer_protocol_after_extension_headers() {
        let mut packet = vec![0u8; 48 + 8];
        packet[0] = 0x60;
        packet[6] = 0; // Hop-by-Hop
        packet[40] = 17; // UDP
        packet[41] = 0; // 8-byte extension header
        packet[42] = 5; // Router Alert
        packet[44] = 2; // option length
        packet[48..50].copy_from_slice(&1234u16.to_be_bytes());
        packet[50..52].copy_from_slice(&9999u16.to_be_bytes());
        let info = PacketInfo::parse(&packet).unwrap();
        assert_eq!(info.protocol, 17);
        assert_eq!(info.src_port, Some(1234));
        assert_eq!(info.dst_port, Some(9999));
        assert!(!is_membership_control(
            &PacketInfo {
                protocol: 0,
                ..info
            },
            &packet
        ));
    }

    #[test]
    fn parses_mld_v2_with_router_alert_extension_header() {
        let mut packet = vec![0u8; 40 + 8 + 8 + 20];
        packet[0] = 0x60;
        packet[6] = 0; // Hop-by-Hop
        packet[40] = 58; // ICMPv6
        packet[41] = 0;
        packet[48] = 143;
        packet[54..56].copy_from_slice(&1u16.to_be_bytes());
        packet[56] = 4;
        packet[60..76].copy_from_slice(&"ff02::fb".parse::<Ipv6Addr>().unwrap().octets());
        let info = PacketInfo::parse(&packet).unwrap();
        assert_eq!(info.protocol, 58);
        assert!(is_membership_control(&info, &packet));
        assert_eq!(
            membership_changes(&packet, &info).unwrap(),
            vec![MembershipChange::Join("ff02::fb".parse().unwrap())]
        );
    }

    #[test]
    fn parses_ipv6_fragment_header() {
        let mut p = vec![0u8; 60];
        p[0] = 0x60;
        p[6] = 44;
        p[40] = 6;
        p[42..44].copy_from_slice(&0x0001u16.to_be_bytes()); // MF, offset 0
        p[48..50].copy_from_slice(&1234u16.to_be_bytes());
        p[50..52].copy_from_slice(&80u16.to_be_bytes());
        let info = PacketInfo::parse(&p).unwrap();
        assert_eq!(
            info.fragment,
            Some(FragmentInfo {
                id: 0,
                offset: 0,
                more: true
            })
        );
        assert_eq!(info.src_port, Some(1234));
        p[42..44].copy_from_slice(&(185u16 << 3).to_be_bytes());
        let info = PacketInfo::parse(&p).unwrap();
        assert_eq!(
            info.fragment,
            Some(FragmentInfo {
                id: 0,
                offset: 1480,
                more: false
            })
        );
        assert_eq!(info.src_port, None);
    }
    #[test]
    fn network_hash_is_stable_and_discriminating() {
        let a = NetworkId::new();
        let b = NetworkId::new();
        assert_eq!(network_hash(a), network_hash(a));
        assert_ne!(network_hash(a), network_hash(b));
    }

    #[test]
    fn fragments_hash_without_ports() {
        let mut first = vec![0u8; 40];
        first[0] = 0x45;
        first[6..8].copy_from_slice(&0x2000u16.to_be_bytes());
        first[9] = 17;
        first[20..22].copy_from_slice(&1234u16.to_be_bytes());
        first[22..24].copy_from_slice(&53u16.to_be_bytes());
        let mut rest = vec![0u8; 40];
        rest[0] = 0x45;
        rest[6..8].copy_from_slice(&185u16.to_be_bytes());
        rest[9] = 17;
        let a = PacketInfo::parse(&first).unwrap();
        let b = PacketInfo::parse(&rest).unwrap();
        assert_eq!(flow_hash(&a), flow_hash(&b));
    }
    #[test]
    fn icmp_echo_can_receive_ptb_but_icmp_errors_cannot() {
        let mut echo = vec![0u8; 28];
        echo[0] = 0x45;
        echo[9] = 1;
        echo[12..16].copy_from_slice(&[10, 0, 0, 1]);
        echo[16..20].copy_from_slice(&[10, 0, 0, 2]);
        echo[20] = 8; // echo request
        assert!(icmp_too_big(&echo, 1200, "10.0.0.2".parse().unwrap(), &overlay()).is_some());
        echo[20] = 3; // destination unreachable
        assert!(icmp_too_big(&echo, 1200, "10.0.0.2".parse().unwrap(), &overlay()).is_none());

        // IPv4 options move the ICMP type byte.
        let mut options = vec![0u8; 32];
        options[0] = 0x46;
        options[9] = 1;
        options[12..16].copy_from_slice(&[10, 0, 0, 1]);
        options[16..20].copy_from_slice(&[10, 0, 0, 2]);
        options[24] = 8;
        assert!(icmp_too_big(&options, 1200, "10.0.0.2".parse().unwrap(), &overlay()).is_some());

        let mut echo6 = vec![0u8; 48];
        echo6[0] = 0x60;
        echo6[6] = 58;
        echo6[8..24].copy_from_slice(&"fd00::1".parse::<Ipv6Addr>().unwrap().octets());
        echo6[24..40].copy_from_slice(&"fd00::2".parse::<Ipv6Addr>().unwrap().octets());
        echo6[40] = 128;
        assert!(icmp_too_big(&echo6, 1200, "fd00::2".parse().unwrap(), &overlay()).is_some());
        echo6[40] = 1;
        assert!(icmp_too_big(&echo6, 1200, "fd00::2".parse().unwrap(), &overlay()).is_none());
    }

    #[test]
    fn builds_ipv4_packet_too_big() {
        let mut orig = vec![0u8; 30];
        orig[0] = 0x45;
        orig[9] = 17;
        orig[12..16].copy_from_slice(&[10, 0, 0, 1]);
        orig[16..20].copy_from_slice(&[10, 0, 0, 2]);
        let err = icmp_too_big(&orig, 1200, "10.0.0.99".parse().unwrap(), &overlay()).unwrap();
        assert_eq!(err[9], 1);
        assert_eq!(err[20], 3);
        assert_eq!(err[21], 4);
        assert_eq!(u16::from_be_bytes([err[26], err[27]]), 1200);
        assert_eq!(&err[16..20], &[10, 0, 0, 1]);
    }

    #[test]
    fn builds_icmp_admin_prohibited_v4() {
        let mut orig = vec![0u8; 30];
        orig[0] = 0x45;
        orig[9] = 17;
        orig[12..16].copy_from_slice(&[10, 0, 0, 1]);
        orig[16..20].copy_from_slice(&[10, 0, 0, 2]);
        let err = icmp_admin_prohibited(&orig, "10.0.0.99".parse().unwrap(), &overlay()).unwrap();
        assert_eq!(err[9], 1);
        assert_eq!(err[20], 3);
        assert_eq!(err[21], 13);
        assert_eq!(&err[12..16], &[10, 0, 0, 99]);
        // The ICMP checksum must validate.
        assert_eq!(checksum(&err[20..]), 0);
        // ICMP errors are never answered with another error ...
        orig[9] = 1;
        orig[20] = 3; // destination unreachable
        assert!(icmp_admin_prohibited(&orig, "10.0.0.99".parse().unwrap(), &overlay()).is_none());
        // ... but an echo request may be rejected (ping shows the error).
        orig[20] = 8;
        assert!(icmp_admin_prohibited(&orig, "10.0.0.99".parse().unwrap(), &overlay()).is_some());
    }

    #[test]
    fn builds_icmp_admin_prohibited_v6() {
        let mut orig = vec![0u8; 60];
        orig[0] = 0x60;
        orig[6] = 17;
        orig[8..24].copy_from_slice(&"fd00::1".parse::<Ipv6Addr>().unwrap().octets());
        orig[24..40].copy_from_slice(&"fd00::2".parse::<Ipv6Addr>().unwrap().octets());
        let err = icmp_admin_prohibited(&orig, "fd00::99".parse().unwrap(), &overlay()).unwrap();
        assert_eq!(err[6], 58);
        assert_eq!(err[40], 1);
        assert_eq!(err[41], 1);
    }

    #[test]
    fn builds_ipv6_packet_too_big() {
        let mut orig = vec![0u8; 60];
        orig[0] = 0x60;
        orig[6] = 17;
        orig[8..24].copy_from_slice(&"fd00::1".parse::<Ipv6Addr>().unwrap().octets());
        orig[24..40].copy_from_slice(&"fd00::2".parse::<Ipv6Addr>().unwrap().octets());
        let err = icmp_too_big(&orig, 1280, "fd00::99".parse().unwrap(), &overlay()).unwrap();
        assert_eq!(err[6], 58);
        assert_eq!(err[40], 2);
        assert_eq!(
            u32::from_be_bytes([err[44], err[45], err[46], err[47]]),
            1280
        );
    }
}
