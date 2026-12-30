//! S17 slice 2 - ARP over Ethernet II and [`Nic`] (host-testable, `core`-only).
//!
//! RFC 826 ARP for Ethernet/IPv4: a 28-byte packet codec (hardware type 1,
//! protocol type 0x0800, hardware length 6, protocol length 4, opcode 1/2), a
//! bounded fixed-capacity cache, and an [`ArpEndpoint`] that sends requests and
//! replies over [`crate::eth::EthernetEndpoint`] and learns from received
//! packets. No allocation, no live hardware: host tests drive it over the
//! reference [`crate::net::LoopbackNic`].
//!
//! Failure model (fail-closed, never panics, no partial mutation on refuse):
//! - An ARP payload shorter than [`ARP_PACKET_LEN`] -> [`ArpError::Truncated`].
//! - Any field the wire format pins (htype/ptype/hlen/plen/opcode) that does
//!   not match Ethernet/IPv4 request/reply -> the matching [`ArpError`].
//! - A sender hardware address that differs from the frame source or is not
//!   unicast -> [`ArpAction::Ignored`] (no reply, no cache mutation).
//! - A sender IP of `0.0.0.0` or this host's own IP -> [`ArpAction::Ignored`]
//!   (no cache slot consumed, no self-mapping poisoned).
//! - A reply not unicast to this host's hardware address -> [`ArpAction::Ignored`].
//! - A build buffer shorter than 28 bytes -> [`ArpError::BufferTooSmall`]
//!   (buffer left untouched).
//! - A cache insert for a new address when full -> [`ArpError::CacheFull`]
//!   (cache unchanged, no reply sent). An existing entry is updated in place.
//! - An underlying Ethernet/NIC refusal is preserved as [`ArpError::Eth`];
//!   a refused reply leaves the cache unchanged (capacity is pre-checked,
//!   the reply is sent before learning).
//!
//! Trailing bytes past the 28-byte ARP payload are ignored on parse because
//! Ethernet pads short frames to the 60-byte minimum on the wire.
//!
//! Out of scope this slice: the pending-request queue (a caller can retry
//! [`ArpEndpoint::send_request`]), cache ageing, gratuitous ARP, RARP, and the
//! live e1000 `Nic` seam (tracked with REVIEW #1431 F3 for the live slice).

use crate::eth::{EthError, EtherType, EthernetEndpoint, EthernetFrame, FrameDestination};
use crate::net::{MacAddress, Nic, MAC_LEN};

/// Exact ARP packet size for Ethernet/IPv4 (RFC 826).
pub const ARP_PACKET_LEN: usize = 28;

/// ARP hardware type for Ethernet.
pub const ARP_HARDWARE_ETHERNET: u16 = 1;

/// ARP protocol type for IPv4 (matches [`EtherType::IPV4`]).
pub const ARP_PROTOCOL_IPV4: u16 = 0x0800;

/// Hardware address length for Ethernet.
pub const ARP_HLEN_ETHERNET: u8 = 6;

/// Protocol address length for IPv4.
pub const ARP_PLEN_IPV4: u8 = 4;

/// Bounded ARP cache capacity.
pub const ARP_CACHE_CAPACITY: usize = 16;

/// A 4-byte IPv4 address in network byte order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ipv4Address([u8; 4]);

impl Ipv4Address {
    /// The all-zero (unspecified) address.
    pub const UNSPECIFIED: Ipv4Address = Ipv4Address([0; 4]);

    /// Wrap four address octets.
    #[must_use]
    pub const fn new(octets: [u8; 4]) -> Self {
        Self(octets)
    }

    /// The four address octets.
    #[must_use]
    pub const fn octets(self) -> [u8; 4] {
        self.0
    }

    /// Wire encoding (already network order).
    #[must_use]
    pub const fn to_be_bytes(self) -> [u8; 4] {
        self.0
    }

    /// Decode from wire octets.
    #[must_use]
    pub const fn from_be_bytes(bytes: [u8; 4]) -> Self {
        Self(bytes)
    }

    /// `true` for the all-zero unspecified address `0.0.0.0`.
    #[must_use]
    pub const fn is_unspecified(self) -> bool {
        self.0[0] == 0 && self.0[1] == 0 && self.0[2] == 0 && self.0[3] == 0
    }

    /// `true` for the limited broadcast address `255.255.255.255`.
    #[must_use]
    pub const fn is_broadcast(self) -> bool {
        self.0[0] == 255 && self.0[1] == 255 && self.0[2] == 255 && self.0[3] == 255
    }

    /// `true` for the class-D multicast range `224.0.0.0/4`.
    #[must_use]
    pub const fn is_multicast(self) -> bool {
        self.0[0] >= 224 && self.0[0] <= 239
    }
}

/// ARP operation code (only the RFC 826 Ethernet/IPv4 pair is accepted).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArpOpcode {
    /// Request (wire value 1).
    Request,
    /// Reply (wire value 2).
    Reply,
}

impl ArpOpcode {
    /// The 16-bit wire value.
    #[must_use]
    pub const fn value(self) -> u16 {
        match self {
            Self::Request => 1,
            Self::Reply => 2,
        }
    }

    /// Decode a wire opcode; anything other than 1 or 2 fails closed.
    #[must_use]
    pub const fn from_u16(value: u16) -> Option<Self> {
        match value {
            1 => Some(Self::Request),
            2 => Some(Self::Reply),
            _ => None,
        }
    }
}

/// ARP failure (never panics; no mutation on refuse).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArpError {
    /// ARP payload shorter than [`ARP_PACKET_LEN`].
    Truncated,
    /// Hardware type was not [`ARP_HARDWARE_ETHERNET`].
    BadHardwareType,
    /// Protocol type was not [`ARP_PROTOCOL_IPV4`].
    BadProtocolType,
    /// Hardware address length was not [`ARP_HLEN_ETHERNET`].
    BadHardwareLen,
    /// Protocol address length was not [`ARP_PLEN_IPV4`].
    BadProtocolLen,
    /// Opcode was neither request (1) nor reply (2).
    BadOpcode,
    /// Caller buffer cannot hold the 28-byte packet (nothing written).
    BufferTooSmall,
    /// Cache is full and the address is new (cache unchanged).
    CacheFull,
    /// Underlying Ethernet/NIC refusal.
    Eth(EthError),
}

impl From<EthError> for ArpError {
    fn from(error: EthError) -> Self {
        Self::Eth(error)
    }
}

/// Decoded ARP packet for Ethernet/IPv4.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArpPacket {
    opcode: ArpOpcode,
    sender_mac: MacAddress,
    sender_ip: Ipv4Address,
    target_mac: MacAddress,
    target_ip: Ipv4Address,
}

impl ArpPacket {
    /// Build a request: target hardware address is all-zero as RFC 826 sends.
    #[must_use]
    pub const fn request(
        sender_mac: MacAddress,
        sender_ip: Ipv4Address,
        target_ip: Ipv4Address,
    ) -> Self {
        Self {
            opcode: ArpOpcode::Request,
            sender_mac,
            sender_ip,
            target_mac: MacAddress::new([0; MAC_LEN]),
            target_ip,
        }
    }

    /// Build a reply addressed to the requester.
    #[must_use]
    pub const fn reply(
        sender_mac: MacAddress,
        sender_ip: Ipv4Address,
        target_mac: MacAddress,
        target_ip: Ipv4Address,
    ) -> Self {
        Self {
            opcode: ArpOpcode::Reply,
            sender_mac,
            sender_ip,
            target_mac,
            target_ip,
        }
    }

    /// Parse a 28-byte Ethernet/IPv4 ARP payload. Trailing Ethernet padding is
    /// ignored; every pinned field is validated before returning.
    pub fn parse(bytes: &[u8]) -> Result<Self, ArpError> {
        if bytes.len() < ARP_PACKET_LEN {
            return Err(ArpError::Truncated);
        }
        if u16::from_be_bytes([bytes[0], bytes[1]]) != ARP_HARDWARE_ETHERNET {
            return Err(ArpError::BadHardwareType);
        }
        if u16::from_be_bytes([bytes[2], bytes[3]]) != ARP_PROTOCOL_IPV4 {
            return Err(ArpError::BadProtocolType);
        }
        if bytes[4] != ARP_HLEN_ETHERNET {
            return Err(ArpError::BadHardwareLen);
        }
        if bytes[5] != ARP_PLEN_IPV4 {
            return Err(ArpError::BadProtocolLen);
        }
        let opcode = ArpOpcode::from_u16(u16::from_be_bytes([bytes[6], bytes[7]]))
            .ok_or(ArpError::BadOpcode)?;
        let mut sender_mac = [0u8; MAC_LEN];
        sender_mac.copy_from_slice(&bytes[8..14]);
        let mut sender_ip = [0u8; 4];
        sender_ip.copy_from_slice(&bytes[14..18]);
        let mut target_mac = [0u8; MAC_LEN];
        target_mac.copy_from_slice(&bytes[18..24]);
        let mut target_ip = [0u8; 4];
        target_ip.copy_from_slice(&bytes[24..28]);
        Ok(Self {
            opcode,
            sender_mac: MacAddress::new(sender_mac),
            sender_ip: Ipv4Address::new(sender_ip),
            target_mac: MacAddress::new(target_mac),
            target_ip: Ipv4Address::new(target_ip),
        })
    }

    /// Serialize into the 28-byte wire layout. Fails closed on a short buffer.
    pub fn write(&self, out: &mut [u8]) -> Result<usize, ArpError> {
        if out.len() < ARP_PACKET_LEN {
            return Err(ArpError::BufferTooSmall);
        }
        out[0..2].copy_from_slice(&ARP_HARDWARE_ETHERNET.to_be_bytes());
        out[2..4].copy_from_slice(&ARP_PROTOCOL_IPV4.to_be_bytes());
        out[4] = ARP_HLEN_ETHERNET;
        out[5] = ARP_PLEN_IPV4;
        out[6..8].copy_from_slice(&self.opcode.value().to_be_bytes());
        out[8..14].copy_from_slice(self.sender_mac.as_bytes());
        out[14..18].copy_from_slice(&self.sender_ip.to_be_bytes());
        out[18..24].copy_from_slice(self.target_mac.as_bytes());
        out[24..28].copy_from_slice(&self.target_ip.to_be_bytes());
        Ok(ARP_PACKET_LEN)
    }

    /// Operation (request or reply).
    #[must_use]
    pub const fn opcode(&self) -> ArpOpcode {
        self.opcode
    }

    /// Sender hardware address.
    #[must_use]
    pub const fn sender_mac(&self) -> MacAddress {
        self.sender_mac
    }

    /// Sender protocol address.
    #[must_use]
    pub const fn sender_ip(&self) -> Ipv4Address {
        self.sender_ip
    }

    /// Target hardware address.
    #[must_use]
    pub const fn target_mac(&self) -> MacAddress {
        self.target_mac
    }

    /// Target protocol address.
    #[must_use]
    pub const fn target_ip(&self) -> Ipv4Address {
        self.target_ip
    }
}

/// One cached IPv4 -> MAC mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ArpEntry {
    ip: Ipv4Address,
    mac: MacAddress,
}

/// Bounded fixed-capacity ARP cache. `learn` updates an existing address in
/// place; a new address in a full cache fails closed without mutation.
#[derive(Debug, Clone)]
pub struct ArpCache<const N: usize = ARP_CACHE_CAPACITY> {
    entries: [Option<ArpEntry>; N],
}

impl<const N: usize> ArpCache<N> {
    /// Build an empty cache.
    #[must_use]
    pub const fn new() -> Self {
        Self { entries: [None; N] }
    }

    /// Look up the cached hardware address for `ip`.
    #[must_use]
    pub fn lookup(&self, ip: Ipv4Address) -> Option<MacAddress> {
        self.entries
            .iter()
            .flatten()
            .find(|entry| entry.ip == ip)
            .map(|entry| entry.mac)
    }

    /// Number of cached mappings.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.iter().flatten().count()
    }

    /// `true` when no mapping is cached.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// `true` when every slot is occupied.
    #[must_use]
    pub fn is_full(&self) -> bool {
        self.len() == N
    }

    /// Record `ip -> mac`, updating an existing entry or filling a free slot.
    /// A new address when full returns [`ArpError::CacheFull`] with no change.
    pub fn learn(&mut self, ip: Ipv4Address, mac: MacAddress) -> Result<(), ArpError> {
        for entry in self.entries.iter_mut().flatten() {
            if entry.ip == ip {
                entry.mac = mac;
                return Ok(());
            }
        }
        for slot in &mut self.entries {
            if slot.is_none() {
                *slot = Some(ArpEntry { ip, mac });
                return Ok(());
            }
        }
        Err(ArpError::CacheFull)
    }
}

impl<const N: usize> Default for ArpCache<N> {
    fn default() -> Self {
        Self::new()
    }
}

/// Result of feeding one received Ethernet frame to [`ArpEndpoint`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArpAction {
    /// EtherType was not ARP; nothing was parsed or changed.
    NotArp,
    /// Well-formed ARP not addressed to this host, for another IP, or with an
    /// unbound/non-unicast sender hardware address.
    Ignored,
    /// A reply for this host was learned into the cache.
    Learned,
    /// A request for this host's IP was answered and the sender learned.
    Replied,
}

/// ARP layered over an [`EthernetEndpoint`] and its [`Nic`].
#[derive(Debug)]
pub struct ArpEndpoint<N: Nic> {
    eth: EthernetEndpoint<N>,
    local_ip: Ipv4Address,
    cache: ArpCache<ARP_CACHE_CAPACITY>,
}

impl<N: Nic> ArpEndpoint<N> {
    /// Bind an Ethernet endpoint and local IPv4 address.
    #[must_use]
    pub const fn new(nic: N, local_ip: Ipv4Address) -> Self {
        Self {
            eth: EthernetEndpoint::new(nic),
            local_ip,
            cache: ArpCache::new(),
        }
    }

    /// This host's hardware address.
    #[must_use]
    pub fn local_mac(&self) -> MacAddress {
        self.eth.local_mac()
    }

    /// This host's IPv4 address.
    #[must_use]
    pub const fn local_ip(&self) -> Ipv4Address {
        self.local_ip
    }

    /// Borrow the ARP cache.
    #[must_use]
    pub const fn cache(&self) -> &ArpCache<ARP_CACHE_CAPACITY> {
        &self.cache
    }

    /// Borrow the underlying Ethernet endpoint.
    #[must_use]
    pub const fn eth(&self) -> &EthernetEndpoint<N> {
        &self.eth
    }

    /// Mutably borrow the underlying Ethernet endpoint.
    pub fn eth_mut(&mut self) -> &mut EthernetEndpoint<N> {
        &mut self.eth
    }

    /// Broadcast an ARP request for `target_ip` with this host's identity.
    pub fn send_request(&mut self, target_ip: Ipv4Address) -> Result<(), ArpError> {
        let packet = ArpPacket::request(self.local_mac(), self.local_ip, target_ip);
        let mut payload = [0u8; ARP_PACKET_LEN];
        let len = packet.write(&mut payload)?;
        self.eth
            .send(MacAddress::BROADCAST, EtherType::ARP, &payload[..len])?;
        Ok(())
    }

    /// Unicast an ARP reply to `target_mac`/`target_ip` with this host's
    /// identity.
    pub fn send_reply(
        &mut self,
        target_mac: MacAddress,
        target_ip: Ipv4Address,
    ) -> Result<(), ArpError> {
        let packet = ArpPacket::reply(self.local_mac(), self.local_ip, target_mac, target_ip);
        let mut payload = [0u8; ARP_PACKET_LEN];
        let len = packet.write(&mut payload)?;
        self.eth.send(target_mac, EtherType::ARP, &payload[..len])?;
        Ok(())
    }

    /// Process one parsed Ethernet frame: learn matching replies, answer
    /// requests for this host's IP, and ignore everything else. A malformed
    /// ARP payload fails closed before any cache mutation.
    pub fn process_frame(&mut self, frame: &EthernetFrame<'_>) -> Result<ArpAction, ArpError> {
        if frame.ether_type() != EtherType::ARP {
            return Ok(ArpAction::NotArp);
        }
        if !frame.is_for(self.local_mac()) {
            return Ok(ArpAction::Ignored);
        }
        let packet = ArpPacket::parse(frame.payload())?;
        if packet.sender_mac() != frame.src() || !packet.sender_mac().is_unicast() {
            return Ok(ArpAction::Ignored);
        }
        if packet.sender_ip() == Ipv4Address::UNSPECIFIED || packet.sender_ip() == self.local_ip {
            return Ok(ArpAction::Ignored);
        }
        match packet.opcode() {
            ArpOpcode::Request => {
                if packet.target_ip() != self.local_ip {
                    return Ok(ArpAction::Ignored);
                }
                if self.cache.lookup(packet.sender_ip()).is_none() && self.cache.is_full() {
                    return Err(ArpError::CacheFull);
                }
                self.send_reply(packet.sender_mac(), packet.sender_ip())?;
                self.cache.learn(packet.sender_ip(), packet.sender_mac())?;
                Ok(ArpAction::Replied)
            }
            ArpOpcode::Reply => {
                if frame.destination(self.local_mac()) != FrameDestination::Local {
                    return Ok(ArpAction::Ignored);
                }
                if packet.target_ip() != self.local_ip || packet.target_mac() != self.local_mac() {
                    return Ok(ArpAction::Ignored);
                }
                self.cache.learn(packet.sender_ip(), packet.sender_mac())?;
                Ok(ArpAction::Learned)
            }
        }
    }

    /// Receive one frame from the NIC and process it as ARP.
    pub fn receive(&mut self, buf: &mut [u8]) -> Result<ArpAction, ArpError> {
        let (_, frame) = self.eth.receive(buf)?;
        self.process_frame(&frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eth::write_frame;
    use crate::net::{LinkState, LoopbackNic, NicError, MAX_FRAME_LEN};

    const LOCAL_MAC: MacAddress = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]);
    const PEER_MAC: MacAddress = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x02]);
    const LOCAL_IP: Ipv4Address = Ipv4Address::new([192, 168, 1, 10]);
    const PEER_IP: Ipv4Address = Ipv4Address::new([192, 168, 1, 20]);

    fn arp_endpoint() -> ArpEndpoint<LoopbackNic> {
        ArpEndpoint::new(LoopbackNic::new(LOCAL_MAC), LOCAL_IP)
    }

    fn arp_frame(dst: MacAddress, packet: &ArpPacket) -> ([u8; MAX_FRAME_LEN], usize) {
        let mut payload = [0u8; ARP_PACKET_LEN];
        let plen = packet.write(&mut payload).unwrap();
        let mut frame = [0u8; MAX_FRAME_LEN];
        let len = write_frame(
            &mut frame,
            dst,
            packet.sender_mac(),
            EtherType::ARP,
            &payload[..plen],
        )
        .unwrap();
        (frame, len)
    }

    fn inject(endpoint: &mut ArpEndpoint<LoopbackNic>, frame: &[u8]) {
        endpoint
            .eth_mut()
            .nic_mut()
            .transmit(frame)
            .expect("inject");
    }

    #[test]
    fn request_wire_layout_is_rfc826() {
        let packet = ArpPacket::request(LOCAL_MAC, LOCAL_IP, PEER_IP);
        let mut out = [0u8; ARP_PACKET_LEN];
        let len = packet.write(&mut out).unwrap();
        assert_eq!(len, ARP_PACKET_LEN);
        assert_eq!(&out[0..2], &[0x00, 0x01], "htype Ethernet");
        assert_eq!(&out[2..4], &[0x08, 0x00], "ptype IPv4");
        assert_eq!(out[4], 6, "hlen");
        assert_eq!(out[5], 4, "plen");
        assert_eq!(&out[6..8], &[0x00, 0x01], "request");
        assert_eq!(&out[8..14], LOCAL_MAC.as_bytes().as_slice());
        assert_eq!(&out[14..18], &[192, 168, 1, 10]);
        assert_eq!(&out[18..24], &[0; 6], "request target hardware is zero");
        assert_eq!(&out[24..28], &[192, 168, 1, 20]);
        let parsed = ArpPacket::parse(&out).unwrap();
        assert_eq!(parsed, packet);
        assert_eq!(parsed.opcode(), ArpOpcode::Request);
        assert_eq!(parsed.sender_mac(), LOCAL_MAC);
        assert_eq!(parsed.sender_ip(), LOCAL_IP);
        assert_eq!(parsed.target_mac(), MacAddress::new([0; 6]));
        assert_eq!(parsed.target_ip(), PEER_IP);
    }

    #[test]
    fn reply_round_trips_and_ignores_trailing_padding() {
        let packet = ArpPacket::reply(PEER_MAC, PEER_IP, LOCAL_MAC, LOCAL_IP);
        let mut wire = [0xAAu8; 46];
        let len = packet.write(&mut wire).unwrap();
        assert_eq!(len, ARP_PACKET_LEN);
        let parsed = ArpPacket::parse(&wire).unwrap();
        assert_eq!(parsed, packet);
        assert_eq!(parsed.opcode(), ArpOpcode::Reply);
        assert_eq!(parsed.target_mac(), LOCAL_MAC);
        assert_eq!(parsed.target_ip(), LOCAL_IP);
    }

    #[test]
    fn parse_rejects_truncated_and_bad_fields() {
        let packet = ArpPacket::request(LOCAL_MAC, LOCAL_IP, PEER_IP);
        let mut wire = [0u8; ARP_PACKET_LEN];
        packet.write(&mut wire).unwrap();
        assert_eq!(
            ArpPacket::parse(&wire[..ARP_PACKET_LEN - 1]).unwrap_err(),
            ArpError::Truncated
        );
        assert_eq!(ArpPacket::parse(&[]).unwrap_err(), ArpError::Truncated);

        let mut bad = wire;
        bad[1] = 2;
        assert_eq!(
            ArpPacket::parse(&bad).unwrap_err(),
            ArpError::BadHardwareType
        );
        let mut bad = wire;
        bad[2] = 0x86;
        bad[3] = 0xDD;
        assert_eq!(
            ArpPacket::parse(&bad).unwrap_err(),
            ArpError::BadProtocolType
        );
        let mut bad = wire;
        bad[4] = 7;
        assert_eq!(
            ArpPacket::parse(&bad).unwrap_err(),
            ArpError::BadHardwareLen
        );
        let mut bad = wire;
        bad[5] = 6;
        assert_eq!(
            ArpPacket::parse(&bad).unwrap_err(),
            ArpError::BadProtocolLen
        );
        for opcode in [0u16, 3, 0xFFFF] {
            let mut bad = wire;
            bad[6..8].copy_from_slice(&opcode.to_be_bytes());
            assert_eq!(ArpPacket::parse(&bad).unwrap_err(), ArpError::BadOpcode);
        }
    }

    #[test]
    fn write_refuses_short_buffer_without_mutation() {
        let packet = ArpPacket::request(LOCAL_MAC, LOCAL_IP, PEER_IP);
        let mut out = [0xEEu8; ARP_PACKET_LEN - 1];
        assert_eq!(
            packet.write(&mut out).unwrap_err(),
            ArpError::BufferTooSmall
        );
        assert!(out.iter().all(|&b| b == 0xEE));
    }

    #[test]
    fn cache_learns_updates_and_fails_closed_when_full() {
        let mut cache: ArpCache<2> = ArpCache::new();
        assert!(cache.is_empty());
        assert_eq!(cache.lookup(PEER_IP), None);
        cache.learn(PEER_IP, PEER_MAC).unwrap();
        assert_eq!(cache.lookup(PEER_IP), Some(PEER_MAC));
        assert_eq!(cache.len(), 1);
        let new_mac = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x99]);
        cache.learn(PEER_IP, new_mac).unwrap();
        assert_eq!(cache.lookup(PEER_IP), Some(new_mac));
        assert_eq!(cache.len(), 1, "an update does not consume a slot");
        cache.learn(LOCAL_IP, LOCAL_MAC).unwrap();
        assert!(cache.is_full());
        let third = Ipv4Address::new([10, 0, 0, 1]);
        assert_eq!(
            cache.learn(third, PEER_MAC).unwrap_err(),
            ArpError::CacheFull
        );
        assert_eq!(cache.lookup(third), None);
        assert_eq!(cache.lookup(PEER_IP), Some(new_mac));
        assert_eq!(cache.lookup(LOCAL_IP), Some(LOCAL_MAC));
    }

    #[test]
    fn endpoint_sends_broadcast_request_over_nic() {
        let mut arp = arp_endpoint();
        arp.send_request(PEER_IP).unwrap();
        let mut buf = [0u8; MAX_FRAME_LEN];
        let (len, frame) = arp.eth_mut().receive(&mut buf).unwrap();
        assert_eq!(frame.dst(), MacAddress::BROADCAST);
        assert_eq!(frame.src(), LOCAL_MAC);
        assert_eq!(frame.ether_type(), EtherType::ARP);
        let packet = ArpPacket::parse(frame.payload()).unwrap();
        assert_eq!(packet.opcode(), ArpOpcode::Request);
        assert_eq!(packet.sender_mac(), LOCAL_MAC);
        assert_eq!(packet.sender_ip(), LOCAL_IP);
        assert_eq!(packet.target_mac(), MacAddress::new([0; 6]));
        assert_eq!(packet.target_ip(), PEER_IP);
        assert_eq!(len, 14 + ARP_PACKET_LEN);
        assert!(frame.is_for(PEER_MAC));
        assert!(arp.cache().is_empty(), "sending a request learns nothing");
    }

    #[test]
    fn endpoint_replies_to_request_for_local_ip_and_learns_sender() {
        let mut arp = arp_endpoint();
        let request = ArpPacket::request(PEER_MAC, PEER_IP, LOCAL_IP);
        let (frame, len) = arp_frame(MacAddress::BROADCAST, &request);
        inject(&mut arp, &frame[..len]);
        let mut buf = [0u8; MAX_FRAME_LEN];
        assert_eq!(arp.receive(&mut buf).unwrap(), ArpAction::Replied);
        assert_eq!(arp.cache().lookup(PEER_IP), Some(PEER_MAC));
        let (_, reply_frame) = arp.eth_mut().receive(&mut buf).unwrap();
        assert_eq!(reply_frame.dst(), PEER_MAC);
        assert_eq!(reply_frame.src(), LOCAL_MAC);
        assert_eq!(reply_frame.ether_type(), EtherType::ARP);
        let reply = ArpPacket::parse(reply_frame.payload()).unwrap();
        assert_eq!(reply.opcode(), ArpOpcode::Reply);
        assert_eq!(reply.sender_mac(), LOCAL_MAC);
        assert_eq!(reply.sender_ip(), LOCAL_IP);
        assert_eq!(reply.target_mac(), PEER_MAC);
        assert_eq!(reply.target_ip(), PEER_IP);
    }

    #[test]
    fn endpoint_ignores_request_for_another_host_without_reply_or_learn() {
        let mut arp = arp_endpoint();
        let other_ip = Ipv4Address::new([192, 168, 1, 99]);
        let request = ArpPacket::request(PEER_MAC, PEER_IP, other_ip);
        let (frame, len) = arp_frame(MacAddress::BROADCAST, &request);
        inject(&mut arp, &frame[..len]);
        let mut buf = [0u8; MAX_FRAME_LEN];
        assert_eq!(arp.receive(&mut buf).unwrap(), ArpAction::Ignored);
        assert!(arp.cache().is_empty());
        assert_eq!(
            arp.eth_mut().receive(&mut buf).unwrap_err(),
            EthError::Nic(NicError::QueueEmpty),
            "no reply must be transmitted"
        );
    }

    #[test]
    fn endpoint_learns_reply_for_local_ip_and_ignores_mismatched_target() {
        let mut arp = arp_endpoint();
        let reply = ArpPacket::reply(PEER_MAC, PEER_IP, LOCAL_MAC, LOCAL_IP);
        let (frame, len) = arp_frame(LOCAL_MAC, &reply);
        inject(&mut arp, &frame[..len]);
        let mut buf = [0u8; MAX_FRAME_LEN];
        assert_eq!(arp.receive(&mut buf).unwrap(), ArpAction::Learned);
        assert_eq!(arp.cache().lookup(PEER_IP), Some(PEER_MAC));

        let mismatched = ArpPacket::reply(PEER_MAC, PEER_IP, LOCAL_MAC, PEER_IP);
        let (frame, len) = arp_frame(LOCAL_MAC, &mismatched);
        inject(&mut arp, &frame[..len]);
        assert_eq!(arp.receive(&mut buf).unwrap(), ArpAction::Ignored);
        assert_eq!(
            arp.cache().lookup(PEER_IP),
            Some(PEER_MAC),
            "ignored reply must not overwrite the learned mapping"
        );
    }

    #[test]
    fn endpoint_ignores_foreign_frames_and_malformed_arp_fails_closed() {
        let mut arp = arp_endpoint();
        let mut buf = [0u8; MAX_FRAME_LEN];
        let request = ArpPacket::request(PEER_MAC, PEER_IP, LOCAL_IP);

        let mut other_dst_payload = [0u8; ARP_PACKET_LEN];
        let plen = request.write(&mut other_dst_payload).unwrap();
        let mut other_dst = [0u8; MAX_FRAME_LEN];
        let other_len = write_frame(
            &mut other_dst,
            MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x77]),
            PEER_MAC,
            EtherType::ARP,
            &other_dst_payload[..plen],
        )
        .unwrap();
        inject(&mut arp, &other_dst[..other_len]);
        assert_eq!(arp.receive(&mut buf).unwrap(), ArpAction::Ignored);
        assert!(arp.cache().is_empty());

        let (mut non_arp, non_arp_len) = arp_frame(MacAddress::BROADCAST, &request);
        non_arp[12] = 0x08;
        non_arp[13] = 0x00;
        inject(&mut arp, &non_arp[..non_arp_len]);
        assert_eq!(arp.receive(&mut buf).unwrap(), ArpAction::NotArp);
        assert!(arp.cache().is_empty());

        let mut payload = [0u8; ARP_PACKET_LEN];
        request.write(&mut payload).unwrap();
        let mut raw = [0u8; MAX_FRAME_LEN];
        let len = write_frame(
            &mut raw,
            MacAddress::BROADCAST,
            PEER_MAC,
            EtherType::ARP,
            &payload[..ARP_PACKET_LEN - 1],
        )
        .unwrap();
        inject(&mut arp, &raw[..len]);
        assert_eq!(arp.receive(&mut buf).unwrap_err(), ArpError::Truncated);
        assert!(
            arp.cache().is_empty(),
            "malformed ARP must not mutate cache"
        );

        let mut bad_opcode = payload;
        bad_opcode[6..8].copy_from_slice(&3u16.to_be_bytes());
        let len = write_frame(
            &mut raw,
            MacAddress::BROADCAST,
            PEER_MAC,
            EtherType::ARP,
            &bad_opcode,
        )
        .unwrap();
        inject(&mut arp, &raw[..len]);
        assert_eq!(arp.receive(&mut buf).unwrap_err(), ArpError::BadOpcode);
        assert!(
            arp.cache().is_empty(),
            "malformed ARP must not mutate cache"
        );
        assert_eq!(
            arp.eth_mut().receive(&mut buf).unwrap_err(),
            EthError::Nic(NicError::QueueEmpty),
            "a refused request must not transmit a reply"
        );
    }

    #[test]
    fn refused_reply_leaves_cache_unchanged() {
        let mut arp = arp_endpoint();
        let request = ArpPacket::request(PEER_MAC, PEER_IP, LOCAL_IP);
        let (frame, len) = arp_frame(MacAddress::BROADCAST, &request);
        inject(&mut arp, &frame[..len]);
        arp.eth_mut().nic_mut().set_link(LinkState::Down);
        let mut buf = [0u8; MAX_FRAME_LEN];
        assert_eq!(
            arp.receive(&mut buf).unwrap_err(),
            ArpError::Eth(EthError::Nic(NicError::LinkDown))
        );
        assert!(
            arp.cache().is_empty(),
            "a refused reply must not leave a partial cache mutation"
        );
        assert_eq!(
            arp.eth_mut().receive(&mut buf).unwrap_err(),
            EthError::Nic(NicError::QueueEmpty),
            "no reply was transmitted"
        );
    }

    #[test]
    fn forged_or_non_unicast_sender_mac_is_ignored() {
        let mut arp = arp_endpoint();
        let other_mac = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x44]);
        let mut buf = [0u8; MAX_FRAME_LEN];

        let spoofed_request = ArpPacket::request(other_mac, PEER_IP, LOCAL_IP);
        let mut payload = [0u8; ARP_PACKET_LEN];
        let plen = spoofed_request.write(&mut payload).unwrap();
        let mut raw = [0u8; MAX_FRAME_LEN];
        let len = write_frame(
            &mut raw,
            MacAddress::BROADCAST,
            PEER_MAC,
            EtherType::ARP,
            &payload[..plen],
        )
        .unwrap();
        inject(&mut arp, &raw[..len]);
        assert_eq!(arp.receive(&mut buf).unwrap(), ArpAction::Ignored);
        assert!(arp.cache().is_empty(), "spoofed sha must not be learned");

        let spoofed_reply = ArpPacket::reply(other_mac, PEER_IP, LOCAL_MAC, LOCAL_IP);
        let mut payload = [0u8; ARP_PACKET_LEN];
        let plen = spoofed_reply.write(&mut payload).unwrap();
        let mut raw = [0u8; MAX_FRAME_LEN];
        let len = write_frame(
            &mut raw,
            LOCAL_MAC,
            PEER_MAC,
            EtherType::ARP,
            &payload[..plen],
        )
        .unwrap();
        inject(&mut arp, &raw[..len]);
        assert_eq!(arp.receive(&mut buf).unwrap(), ArpAction::Ignored);
        assert!(arp.cache().is_empty(), "spoofed reply sha is not learned");

        for sha in [
            MacAddress::BROADCAST,
            MacAddress::new([0x01, 0x00, 0x5E, 0, 0, 1]),
        ] {
            let request = ArpPacket::request(sha, PEER_IP, LOCAL_IP);
            let mut payload = [0u8; ARP_PACKET_LEN];
            let plen = request.write(&mut payload).unwrap();
            let mut raw = [0u8; MAX_FRAME_LEN];
            let len = write_frame(
                &mut raw,
                MacAddress::BROADCAST,
                sha,
                EtherType::ARP,
                &payload[..plen],
            )
            .unwrap();
            inject(&mut arp, &raw[..len]);
            assert_eq!(arp.receive(&mut buf).unwrap(), ArpAction::Ignored);
            assert!(
                arp.cache().is_empty(),
                "non-unicast sha must not be learned or replied to"
            );
        }
        assert_eq!(
            arp.eth_mut().receive(&mut buf).unwrap_err(),
            EthError::Nic(NicError::QueueEmpty),
            "no reply must be transmitted for rejected senders"
        );
    }

    #[test]
    fn broadcast_dst_reply_and_degenerate_sender_ip_are_ignored() {
        let mut arp = arp_endpoint();
        let mut buf = [0u8; MAX_FRAME_LEN];

        let reply = ArpPacket::reply(PEER_MAC, PEER_IP, LOCAL_MAC, LOCAL_IP);
        let (frame, len) = arp_frame(MacAddress::BROADCAST, &reply);
        inject(&mut arp, &frame[..len]);
        assert_eq!(arp.receive(&mut buf).unwrap(), ArpAction::Ignored);
        assert!(
            arp.cache().is_empty(),
            "broadcast-dst reply must not be learned"
        );

        for sender_ip in [Ipv4Address::UNSPECIFIED, LOCAL_IP] {
            let request = ArpPacket::request(PEER_MAC, sender_ip, LOCAL_IP);
            let (frame, len) = arp_frame(MacAddress::BROADCAST, &request);
            inject(&mut arp, &frame[..len]);
            assert_eq!(arp.receive(&mut buf).unwrap(), ArpAction::Ignored);
            assert!(
                arp.cache().is_empty(),
                "degenerate request sender_ip must not be learned"
            );

            let reply = ArpPacket::reply(PEER_MAC, sender_ip, LOCAL_MAC, LOCAL_IP);
            let (frame, len) = arp_frame(LOCAL_MAC, &reply);
            inject(&mut arp, &frame[..len]);
            assert_eq!(arp.receive(&mut buf).unwrap(), ArpAction::Ignored);
            assert!(
                arp.cache().is_empty(),
                "degenerate reply sender_ip must not be learned"
            );
        }
        assert_eq!(
            arp.eth_mut().receive(&mut buf).unwrap_err(),
            EthError::Nic(NicError::QueueEmpty),
            "no reply must be transmitted for ignored senders"
        );
    }

    #[test]
    fn link_down_refusal_propagates_as_eth_error() {
        let mut arp =
            ArpEndpoint::new(LoopbackNic::with_link(LOCAL_MAC, LinkState::Down), LOCAL_IP);
        assert_eq!(
            arp.send_request(PEER_IP).unwrap_err(),
            ArpError::Eth(EthError::Nic(NicError::LinkDown))
        );
    }
}
