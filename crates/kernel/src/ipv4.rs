//! S17 slice 3 - IPv4 foundation over Ethernet II and ARP (host-testable,
//! `core`-only).
//!
//! Adds the IPv4 L3 header codec and endpoint over the S17 Ethernet/ARP seam:
//! a 20-byte IPv4 header parser/builder with RFC 1071 header checksum, a
//! borrowed [`Ipv4Packet`] view, and an [`Ipv4Endpoint`] that resolves the
//! destination MAC through the [`ArpEndpoint`] cache, frames the packet on
//! [`EthernetEndpoint`], and dispatches received packets addressed to this
//! host's IP. No allocation, no live hardware.
//!
//! Failure model (fail-closed, never panics, no partial mutation on refuse):
//! - `bytes.len() < 20` or `bytes.len() < total_length` ->
//!   [`Ipv4Error::Truncated`].
//! - version != 4 -> [`Ipv4Error::BadVersion`]; IHL < 5 ->
//!   [`Ipv4Error::BadHeaderLength`]; IHL > 5 -> [`Ipv4Error::UnsupportedOptions`]
//!   (options are out of scope and refused, never silently mis-parsed).
//! - `total_length < header_length` -> [`Ipv4Error::BadTotalLength`].
//! - Reserved flag bit (0x8000) set -> [`Ipv4Error::ReservedFlag`]; MF flag
//!   set or non-zero fragment offset -> [`Ipv4Error::Fragmented`].
//! - Degenerate source address (unspecified `0.0.0.0`, limited broadcast
//!   `255.255.255.255`, or multicast `224/4`) -> [`Ipv4Error::BadSource`].
//! - Source equal to this host's own address -> [`Ipv4Action::Ignored`].
//! - Non-zero header checksum verification -> [`Ipv4Error::BadChecksum`].
//! - Build payload above 65535 - 20 (or above the Ethernet-carried limit in
//!   [`Ipv4Endpoint::send`]) -> [`Ipv4Error::PacketTooLarge`], nothing written.
//! - Build buffer too short -> [`Ipv4Error::BufferTooSmall`], buffer untouched.
//! - No cached ARP mapping for the destination -> [`Ipv4Error::ArpUnresolved`],
//!   nothing transmitted.
//! - Underlying Ethernet/NIC refusal is preserved as [`Ipv4Error::Eth`].
//!
//! Trailing bytes past `total_length` are ignored on parse because Ethernet
//! pads short frames to the 60-byte minimum on the wire.
//!
//! [`Ipv4Endpoint::dispatch_frame`] / [`Ipv4Endpoint::receive_dispatch`] add
//! the combined ARP/IPv4 RX path: EtherType ARP is routed to the underlying
//! [`ArpEndpoint`] (so inbound ARP is learned/replied, never silently dropped),
//! EtherType IPv4 goes through [`Ipv4Endpoint::process_frame`], and any other
//! EtherType is reported as [`DispatchAction::Other`] without mutation.
//! Per-layer failures are kept distinct in [`DispatchError`].
//!
//! Out of scope this slice: IPv4 options, fragmentation/reassembly, subnet
//! routing/gateway selection (on-link ARP resolution only), UDP/TCP (ICMP
//! rides in [`crate::icmp`]), IPv6, and the live e1000 `Nic` seam.

use crate::arp::{ArpAction, ArpEndpoint, ArpError, Ipv4Address};
use crate::eth::{EthError, EtherType, EthernetEndpoint, EthernetFrame, MAX_PAYLOAD_LEN};
use crate::net::{MacAddress, Nic, MAX_FRAME_LEN};

/// Minimum (and only accepted) IPv4 header length in bytes.
pub const IPV4_MIN_HEADER_LEN: usize = 20;

/// Maximum IPv4 total packet length (16-bit total_length field).
pub const IPV4_MAX_PACKET_LEN: usize = 65535;

/// Default IPv4 time-to-live for locally built packets.
pub const IPV4_DEFAULT_TTL: u8 = 64;

/// Maximum IPv4 payload that fits one Ethernet II frame.
pub const IPV4_MAX_ETHERNET_PAYLOAD: usize = MAX_PAYLOAD_LEN - IPV4_MIN_HEADER_LEN;

/// IPv4 upper-layer protocol number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpProtocol(u8);

impl IpProtocol {
    /// ICMP (1).
    pub const ICMP: IpProtocol = IpProtocol(1);
    /// TCP (6).
    pub const TCP: IpProtocol = IpProtocol(6);
    /// UDP (17).
    pub const UDP: IpProtocol = IpProtocol(17);

    /// Wrap a raw protocol number.
    #[must_use]
    pub const fn new(value: u8) -> Self {
        Self(value)
    }

    /// The raw protocol number.
    #[must_use]
    pub const fn value(self) -> u8 {
        self.0
    }
}

/// IPv4 failure (never panics; no mutation on refuse).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ipv4Error {
    /// Fewer bytes than the header, or fewer bytes than `total_length`.
    Truncated,
    /// Version nibble was not 4.
    BadVersion,
    /// IHL was below 5 (header shorter than 20 bytes).
    BadHeaderLength,
    /// IHL was above 5 (IPv4 options are not supported in this slice).
    UnsupportedOptions,
    /// `total_length` was smaller than the header length.
    BadTotalLength,
    /// Reserved flag bit (0x8000) was set.
    ReservedFlag,
    /// MF flag set or a non-zero fragment offset (fragments unsupported).
    Fragmented,
    /// Source address was unspecified, broadcast, or multicast.
    BadSource,
    /// Header checksum verification did not yield zero.
    BadChecksum,
    /// Caller build buffer cannot hold the packet (nothing written).
    BufferTooSmall,
    /// Packet or payload exceeds the IPv4/Ethernet size limit.
    PacketTooLarge,
    /// No ARP cache entry exists for the destination IP.
    ArpUnresolved,
    /// Underlying Ethernet/NIC refusal.
    Eth(EthError),
}

impl From<EthError> for Ipv4Error {
    fn from(error: EthError) -> Self {
        Self::Eth(error)
    }
}

/// RFC 1071 Internet checksum over `bytes`: one's complement of the folded
/// 16-bit big-endian word sum, with a trailing odd byte padded low. A buffer
/// that already carries a correct checksum field sums to zero.
#[must_use]
pub fn checksum(bytes: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut index = 0;
    while index + 1 < bytes.len() {
        sum += u32::from(u16::from_be_bytes([bytes[index], bytes[index + 1]]));
        index += 2;
    }
    if index < bytes.len() {
        sum += u32::from(bytes[index]) << 8;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

/// Borrowed IPv4 packet: validated header fields plus payload slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ipv4Packet<'a> {
    src: Ipv4Address,
    dst: Ipv4Address,
    protocol: IpProtocol,
    ttl: u8,
    payload: &'a [u8],
}

impl<'a> Ipv4Packet<'a> {
    /// Parse and validate an IPv4 packet. Fails closed on a bad version, IHL,
    /// total length, fragment, or header checksum; trailing padding is ignored.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, Ipv4Error> {
        if bytes.len() < IPV4_MIN_HEADER_LEN {
            return Err(Ipv4Error::Truncated);
        }
        if bytes[0] >> 4 != 4 {
            return Err(Ipv4Error::BadVersion);
        }
        let ihl = usize::from(bytes[0] & 0x0F);
        if ihl < 5 {
            return Err(Ipv4Error::BadHeaderLength);
        }
        if ihl > 5 {
            return Err(Ipv4Error::UnsupportedOptions);
        }
        let total_len = usize::from(u16::from_be_bytes([bytes[2], bytes[3]]));
        if total_len < IPV4_MIN_HEADER_LEN {
            return Err(Ipv4Error::BadTotalLength);
        }
        if bytes.len() < total_len {
            return Err(Ipv4Error::Truncated);
        }
        let flags_fragment = u16::from_be_bytes([bytes[6], bytes[7]]);
        if flags_fragment & 0x8000 != 0 {
            return Err(Ipv4Error::ReservedFlag);
        }
        if flags_fragment & 0x2000 != 0 || flags_fragment & 0x1FFF != 0 {
            return Err(Ipv4Error::Fragmented);
        }
        if checksum(&bytes[..IPV4_MIN_HEADER_LEN]) != 0 {
            return Err(Ipv4Error::BadChecksum);
        }
        let mut src = [0u8; 4];
        src.copy_from_slice(&bytes[12..16]);
        let src = Ipv4Address::new(src);
        if src.is_unspecified() || src.is_broadcast() || src.is_multicast() {
            return Err(Ipv4Error::BadSource);
        }
        let mut dst = [0u8; 4];
        dst.copy_from_slice(&bytes[16..20]);
        Ok(Self {
            src,
            dst: Ipv4Address::new(dst),
            protocol: IpProtocol::new(bytes[9]),
            ttl: bytes[8],
            payload: &bytes[IPV4_MIN_HEADER_LEN..total_len],
        })
    }

    /// Source IPv4 address.
    #[must_use]
    pub const fn src(&self) -> Ipv4Address {
        self.src
    }

    /// Destination IPv4 address.
    #[must_use]
    pub const fn dst(&self) -> Ipv4Address {
        self.dst
    }

    /// Upper-layer protocol number.
    #[must_use]
    pub const fn protocol(&self) -> IpProtocol {
        self.protocol
    }

    /// Time-to-live field.
    #[must_use]
    pub const fn ttl(&self) -> u8 {
        self.ttl
    }

    /// Payload bytes (possibly empty).
    #[must_use]
    pub const fn payload(&self) -> &'a [u8] {
        self.payload
    }
}

/// Write an IPv4 packet with a 20-byte header (no options, DF not set) into
/// `out`, returning its total length. Fails closed without touching `out` when
/// the packet exceeds [`IPV4_MAX_PACKET_LEN`] or `out` is too short.
pub fn write_packet(
    out: &mut [u8],
    src: Ipv4Address,
    dst: Ipv4Address,
    protocol: IpProtocol,
    ttl: u8,
    payload: &[u8],
) -> Result<usize, Ipv4Error> {
    let total = IPV4_MIN_HEADER_LEN
        .checked_add(payload.len())
        .ok_or(Ipv4Error::PacketTooLarge)?;
    if total > IPV4_MAX_PACKET_LEN {
        return Err(Ipv4Error::PacketTooLarge);
    }
    if out.len() < total {
        return Err(Ipv4Error::BufferTooSmall);
    }
    out[0] = 0x45;
    out[1] = 0;
    out[2..4].copy_from_slice(&(total as u16).to_be_bytes());
    out[4..6].copy_from_slice(&0u16.to_be_bytes());
    out[6..8].copy_from_slice(&0u16.to_be_bytes());
    out[8] = ttl;
    out[9] = protocol.value();
    out[10..12].copy_from_slice(&0u16.to_be_bytes());
    out[12..16].copy_from_slice(&src.to_be_bytes());
    out[16..20].copy_from_slice(&dst.to_be_bytes());
    out[IPV4_MIN_HEADER_LEN..total].copy_from_slice(payload);
    let header_checksum = checksum(&out[..IPV4_MIN_HEADER_LEN]);
    out[10..12].copy_from_slice(&header_checksum.to_be_bytes());
    Ok(total)
}

/// Result of feeding one received Ethernet frame to [`Ipv4Endpoint`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ipv4Action<'a> {
    /// EtherType was not IPv4; nothing was parsed or changed.
    NotIpv4,
    /// Frame was not addressed to this host's MAC, or the packet was not
    /// addressed to this host's IP.
    Ignored,
    /// A well-formed IPv4 packet addressed to this host.
    Received(Ipv4Packet<'a>),
}

/// Result of combined ARP/IPv4 RX dispatch for one Ethernet frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchAction<'a> {
    /// An ARP frame was handled by the [`ArpEndpoint`].
    Arp(ArpAction),
    /// An IPv4 frame was handled by [`Ipv4Endpoint::process_frame`].
    Ipv4(Ipv4Action<'a>),
    /// EtherType was neither ARP nor IPv4; nothing was parsed or changed.
    Other,
}

/// Failure from combined ARP/IPv4 RX dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchError {
    /// ARP layer refusal (malformed ARP addressed to this host, cache full,
    /// or Ethernet/NIC refusal while replying).
    Arp(ArpError),
    /// IPv4/Ethernet layer refusal (malformed addressed IPv4 or Ethernet/NIC
    /// refusal).
    Ipv4(Ipv4Error),
}

/// IPv4 layered over an [`ArpEndpoint`] and its [`Nic`].
#[derive(Debug)]
pub struct Ipv4Endpoint<N: Nic> {
    arp: ArpEndpoint<N>,
}

impl<N: Nic> Ipv4Endpoint<N> {
    /// Bind an ARP endpoint and local IPv4 address. `local_ip` must be a
    /// valid unicast host address; the constructor does not validate it, and a
    /// degenerate value would make `send` emit a source `parse` rejects as
    /// `BadSource` (live wiring must supply a real address).
    #[must_use]
    pub const fn new(nic: N, local_ip: Ipv4Address) -> Self {
        Self {
            arp: ArpEndpoint::new(nic, local_ip),
        }
    }

    /// This host's hardware address.
    #[must_use]
    pub fn local_mac(&self) -> MacAddress {
        self.arp.local_mac()
    }

    /// This host's IPv4 address.
    #[must_use]
    pub const fn local_ip(&self) -> Ipv4Address {
        self.arp.local_ip()
    }

    /// Borrow the underlying ARP endpoint.
    #[must_use]
    pub const fn arp(&self) -> &ArpEndpoint<N> {
        &self.arp
    }

    /// Mutably borrow the underlying ARP endpoint.
    pub fn arp_mut(&mut self) -> &mut ArpEndpoint<N> {
        &mut self.arp
    }

    /// Borrow the underlying Ethernet endpoint.
    #[must_use]
    pub const fn eth(&self) -> &EthernetEndpoint<N> {
        self.arp.eth()
    }

    /// Mutably borrow the underlying Ethernet endpoint.
    pub fn eth_mut(&mut self) -> &mut EthernetEndpoint<N> {
        self.arp.eth_mut()
    }

    /// Build and send an IPv4 packet from this host to `dst_ip` using the ARP
    /// cache for the destination MAC. The packet must fit one Ethernet frame
    /// (payload at most [`IPV4_MAX_ETHERNET_PAYLOAD`]). Fails closed without
    /// transmitting when the payload is oversized, the ARP mapping is missing,
    /// or the NIC refuses.
    pub fn send(
        &mut self,
        dst_ip: Ipv4Address,
        protocol: IpProtocol,
        ttl: u8,
        payload: &[u8],
    ) -> Result<(), Ipv4Error> {
        if payload.len() > IPV4_MAX_ETHERNET_PAYLOAD {
            return Err(Ipv4Error::PacketTooLarge);
        }
        let mut wire = [0u8; MAX_FRAME_LEN];
        let len = write_packet(&mut wire, self.local_ip(), dst_ip, protocol, ttl, payload)?;
        let dst_mac = self
            .arp
            .cache()
            .lookup(dst_ip)
            .ok_or(Ipv4Error::ArpUnresolved)?;
        self.arp
            .eth_mut()
            .send(dst_mac, EtherType::IPV4, &wire[..len])?;
        Ok(())
    }

    /// Process one parsed Ethernet frame: deliver well-formed IPv4 addressed
    /// to this host, ignore foreign destinations or a self-sourced packet,
    /// and fail closed on malformed addressed IPv4. ARP frames return
    /// [`Ipv4Action::NotIpv4`]; feed them to [`ArpEndpoint::process_frame`]
    /// via [`Self::arp_mut`].
    pub fn process_frame<'a>(
        &mut self,
        frame: &EthernetFrame<'a>,
    ) -> Result<Ipv4Action<'a>, Ipv4Error> {
        if frame.ether_type() != EtherType::IPV4 {
            return Ok(Ipv4Action::NotIpv4);
        }
        if !frame.is_for(self.local_mac()) {
            return Ok(Ipv4Action::Ignored);
        }
        let packet = Ipv4Packet::parse(frame.payload())?;
        if packet.dst() != self.local_ip() || packet.src() == self.local_ip() {
            return Ok(Ipv4Action::Ignored);
        }
        Ok(Ipv4Action::Received(packet))
    }

    /// Receive one frame from the NIC and process it as IPv4.
    pub fn receive<'a>(&mut self, buf: &'a mut [u8]) -> Result<Ipv4Action<'a>, Ipv4Error> {
        let (_, frame) = self.arp.eth_mut().receive(buf)?;
        self.process_frame(&frame)
    }

    /// Dispatch one parsed Ethernet frame by EtherType: ARP goes to the
    /// underlying [`ArpEndpoint`] (learn/reply), IPv4 goes to
    /// [`Self::process_frame`], and every other EtherType is
    /// [`DispatchAction::Other`] without mutation.
    pub fn dispatch_frame<'a>(
        &mut self,
        frame: &EthernetFrame<'a>,
    ) -> Result<DispatchAction<'a>, DispatchError> {
        match frame.ether_type() {
            EtherType::ARP => self
                .arp
                .process_frame(frame)
                .map(DispatchAction::Arp)
                .map_err(DispatchError::Arp),
            EtherType::IPV4 => self
                .process_frame(frame)
                .map(DispatchAction::Ipv4)
                .map_err(DispatchError::Ipv4),
            _ => Ok(DispatchAction::Other),
        }
    }

    /// Receive one frame from the NIC and dispatch it to ARP or IPv4 by
    /// EtherType. Unlike [`Self::receive`], an inbound ARP frame is not
    /// dropped: it is learned or answered through the [`ArpEndpoint`].
    pub fn receive_dispatch<'a>(
        &mut self,
        buf: &'a mut [u8],
    ) -> Result<DispatchAction<'a>, DispatchError> {
        let (_, frame) = self
            .arp
            .eth_mut()
            .receive(buf)
            .map_err(|error| DispatchError::Ipv4(Ipv4Error::Eth(error)))?;
        self.dispatch_frame(&frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arp::{ArpAction, ArpPacket, ARP_PACKET_LEN};
    use crate::eth::write_frame;
    use crate::net::{LinkState, LoopbackNic, NicError};

    const LOCAL_MAC: MacAddress = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]);
    const PEER_MAC: MacAddress = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x02]);
    const LOCAL_IP: Ipv4Address = Ipv4Address::new([192, 168, 1, 10]);
    const PEER_IP: Ipv4Address = Ipv4Address::new([192, 168, 1, 20]);

    fn endpoint() -> Ipv4Endpoint<LoopbackNic> {
        Ipv4Endpoint::new(LoopbackNic::new(LOCAL_MAC), LOCAL_IP)
    }

    fn inject(ipv4: &mut Ipv4Endpoint<LoopbackNic>, frame: &[u8]) {
        ipv4.eth_mut().nic_mut().transmit(frame).expect("inject");
    }

    fn learn_peer(ipv4: &mut Ipv4Endpoint<LoopbackNic>) {
        let reply = ArpPacket::reply(PEER_MAC, PEER_IP, LOCAL_MAC, LOCAL_IP);
        let mut payload = [0u8; ARP_PACKET_LEN];
        let plen = reply.write(&mut payload).unwrap();
        let mut frame = [0u8; MAX_FRAME_LEN];
        let flen = write_frame(
            &mut frame,
            LOCAL_MAC,
            PEER_MAC,
            EtherType::ARP,
            &payload[..plen],
        )
        .unwrap();
        inject(ipv4, &frame[..flen]);
        let mut buf = [0u8; MAX_FRAME_LEN];
        assert_eq!(
            ipv4.arp_mut().receive(&mut buf).unwrap(),
            ArpAction::Learned
        );
    }

    fn ipv4_frame(dst_mac: MacAddress, packet: &[u8]) -> ([u8; MAX_FRAME_LEN], usize) {
        let mut frame = [0u8; MAX_FRAME_LEN];
        let len = write_frame(&mut frame, dst_mac, PEER_MAC, EtherType::IPV4, packet).unwrap();
        (frame, len)
    }

    #[test]
    fn checksum_matches_rfc1071_vector() {
        let mut header = [
            0x45, 0x00, 0x00, 0x73, 0x00, 0x00, 0x40, 0x00, 0x40, 0x11, 0x00, 0x00, 0xC0, 0xA8,
            0x00, 0x01, 0xC0, 0xA8, 0x00, 0xC7,
        ];
        assert_eq!(checksum(&header), 0xB861);
        header[10] = 0xB8;
        header[11] = 0x61;
        assert_eq!(checksum(&header), 0);
    }

    #[test]
    fn write_packet_round_trips_over_parse() {
        let payload = b"hello ipv4";
        let mut wire = [0u8; 64];
        let len = write_packet(
            &mut wire,
            LOCAL_IP,
            PEER_IP,
            IpProtocol::UDP,
            IPV4_DEFAULT_TTL,
            payload,
        )
        .unwrap();
        assert_eq!(len, IPV4_MIN_HEADER_LEN + payload.len());
        assert_eq!(wire[0], 0x45);
        assert_eq!(&wire[2..4], &(len as u16).to_be_bytes());
        assert_eq!(wire[8], 64);
        assert_eq!(wire[9], 17);
        assert_eq!(checksum(&wire[..IPV4_MIN_HEADER_LEN]), 0);
        let packet = Ipv4Packet::parse(&wire[..len]).unwrap();
        assert_eq!(packet.src(), LOCAL_IP);
        assert_eq!(packet.dst(), PEER_IP);
        assert_eq!(packet.protocol(), IpProtocol::UDP);
        assert_eq!(packet.protocol().value(), 17);
        assert_eq!(packet.ttl(), IPV4_DEFAULT_TTL);
        assert_eq!(packet.payload(), payload);
    }

    #[test]
    fn parse_rejects_truncated_and_bad_version() {
        let mut wire = [0u8; 32];
        let len = write_packet(
            &mut wire,
            LOCAL_IP,
            PEER_IP,
            IpProtocol::ICMP,
            IPV4_DEFAULT_TTL,
            b"x",
        )
        .unwrap();
        assert_eq!(
            Ipv4Packet::parse(&wire[..len - 1]).unwrap_err(),
            Ipv4Error::Truncated
        );
        assert_eq!(
            Ipv4Packet::parse(&wire[..IPV4_MIN_HEADER_LEN - 1]).unwrap_err(),
            Ipv4Error::Truncated
        );
        let mut bad = wire;
        bad[0] = 0x65;
        assert_eq!(
            Ipv4Packet::parse(&bad[..len]).unwrap_err(),
            Ipv4Error::BadVersion
        );
    }

    #[test]
    fn parse_rejects_bad_ihl_including_options() {
        let mut wire = [0u8; 32];
        let len = write_packet(
            &mut wire,
            LOCAL_IP,
            PEER_IP,
            IpProtocol::TCP,
            IPV4_DEFAULT_TTL,
            b"x",
        )
        .unwrap();
        let mut short_header = wire;
        short_header[0] = 0x44;
        assert_eq!(
            Ipv4Packet::parse(&short_header[..len]).unwrap_err(),
            Ipv4Error::BadHeaderLength
        );
        let mut options = wire;
        options[0] = 0x46;
        assert_eq!(
            Ipv4Packet::parse(&options[..len]).unwrap_err(),
            Ipv4Error::UnsupportedOptions
        );
    }

    #[test]
    fn parse_rejects_bad_total_length() {
        let mut wire = [0u8; 32];
        let len = write_packet(
            &mut wire,
            LOCAL_IP,
            PEER_IP,
            IpProtocol::UDP,
            IPV4_DEFAULT_TTL,
            b"abcd",
        )
        .unwrap();
        let mut short_total = wire;
        short_total[2..4].copy_from_slice(&19u16.to_be_bytes());
        assert_eq!(
            Ipv4Packet::parse(&short_total[..len]).unwrap_err(),
            Ipv4Error::BadTotalLength
        );
        let mut long_total = wire;
        long_total[2..4].copy_from_slice(&((len + 2) as u16).to_be_bytes());
        assert_eq!(
            Ipv4Packet::parse(&long_total[..len]).unwrap_err(),
            Ipv4Error::Truncated
        );
    }

    #[test]
    fn parse_rejects_fragments_but_accepts_df() {
        let mut wire = [0u8; 32];
        let len = write_packet(
            &mut wire,
            LOCAL_IP,
            PEER_IP,
            IpProtocol::UDP,
            IPV4_DEFAULT_TTL,
            b"frag",
        )
        .unwrap();
        let mut with_df = wire;
        with_df[6..8].copy_from_slice(&0x4000u16.to_be_bytes());
        with_df[10..12].copy_from_slice(&0u16.to_be_bytes());
        let df_checksum = checksum(&with_df[..IPV4_MIN_HEADER_LEN]);
        with_df[10..12].copy_from_slice(&df_checksum.to_be_bytes());
        assert_eq!(
            Ipv4Packet::parse(&with_df[..len]).unwrap().payload(),
            b"frag"
        );
        let mut with_mf = wire;
        with_mf[6..8].copy_from_slice(&0x2000u16.to_be_bytes());
        with_mf[10..12].copy_from_slice(&0u16.to_be_bytes());
        let mf_checksum = checksum(&with_mf[..IPV4_MIN_HEADER_LEN]);
        with_mf[10..12].copy_from_slice(&mf_checksum.to_be_bytes());
        assert_eq!(
            Ipv4Packet::parse(&with_mf[..len]).unwrap_err(),
            Ipv4Error::Fragmented
        );
        let mut with_offset = wire;
        with_offset[6..8].copy_from_slice(&0x0001u16.to_be_bytes());
        with_offset[10..12].copy_from_slice(&0u16.to_be_bytes());
        let offset_checksum = checksum(&with_offset[..IPV4_MIN_HEADER_LEN]);
        with_offset[10..12].copy_from_slice(&offset_checksum.to_be_bytes());
        assert_eq!(
            Ipv4Packet::parse(&with_offset[..len]).unwrap_err(),
            Ipv4Error::Fragmented
        );
    }

    #[test]
    fn parse_rejects_bad_checksum() {
        let mut wire = [0u8; 32];
        let len = write_packet(
            &mut wire,
            LOCAL_IP,
            PEER_IP,
            IpProtocol::UDP,
            IPV4_DEFAULT_TTL,
            b"corrupt",
        )
        .unwrap();
        let mut bad = wire;
        bad[8] = 65;
        assert_eq!(
            Ipv4Packet::parse(&bad[..len]).unwrap_err(),
            Ipv4Error::BadChecksum
        );
    }

    #[test]
    fn parse_ignores_trailing_ethernet_padding() {
        let payload = b"pad";
        let mut wire = [0xAAu8; 60];
        let len = write_packet(
            &mut wire,
            LOCAL_IP,
            PEER_IP,
            IpProtocol::ICMP,
            IPV4_DEFAULT_TTL,
            payload,
        )
        .unwrap();
        assert!(len < 60);
        let packet = Ipv4Packet::parse(&wire).unwrap();
        assert_eq!(packet.payload(), payload);
    }

    #[test]
    fn write_refuses_short_buffer_without_mutation() {
        let payload = b"payload";
        let mut out = [0xEEu8; IPV4_MIN_HEADER_LEN + 3];
        assert_eq!(
            write_packet(
                &mut out,
                LOCAL_IP,
                PEER_IP,
                IpProtocol::UDP,
                IPV4_DEFAULT_TTL,
                payload,
            )
            .unwrap_err(),
            Ipv4Error::BufferTooSmall
        );
        assert!(out.iter().all(|&b| b == 0xEE));
    }

    #[test]
    fn write_refuses_packet_above_the_ipv4_limit() {
        let payload = [0u8; IPV4_MAX_PACKET_LEN - IPV4_MIN_HEADER_LEN + 1];
        let mut out = [0xEEu8; IPV4_MIN_HEADER_LEN];
        assert_eq!(
            write_packet(
                &mut out,
                LOCAL_IP,
                PEER_IP,
                IpProtocol::UDP,
                IPV4_DEFAULT_TTL,
                &payload,
            )
            .unwrap_err(),
            Ipv4Error::PacketTooLarge
        );
        assert!(out.iter().all(|&b| b == 0xEE));
    }

    #[test]
    fn send_requires_arp_resolution_and_transmits_nothing() {
        let mut ipv4 = endpoint();
        assert_eq!(
            ipv4.send(PEER_IP, IpProtocol::UDP, IPV4_DEFAULT_TTL, b"hi")
                .unwrap_err(),
            Ipv4Error::ArpUnresolved
        );
        let mut buf = [0u8; MAX_FRAME_LEN];
        assert_eq!(
            ipv4.eth_mut().receive(&mut buf).unwrap_err(),
            EthError::Nic(NicError::QueueEmpty)
        );
    }

    #[test]
    fn send_uses_learned_arp_mapping_and_parses_back() {
        let mut ipv4 = endpoint();
        learn_peer(&mut ipv4);
        ipv4.send(PEER_IP, IpProtocol::UDP, 32, b"dgram").unwrap();
        let mut buf = [0u8; MAX_FRAME_LEN];
        let (len, frame) = ipv4.eth_mut().receive(&mut buf).unwrap();
        assert_eq!(frame.dst(), PEER_MAC);
        assert_eq!(frame.src(), LOCAL_MAC);
        assert_eq!(frame.ether_type(), EtherType::IPV4);
        let packet = Ipv4Packet::parse(frame.payload()).unwrap();
        assert_eq!(packet.src(), LOCAL_IP);
        assert_eq!(packet.dst(), PEER_IP);
        assert_eq!(packet.protocol(), IpProtocol::UDP);
        assert_eq!(packet.ttl(), 32);
        assert_eq!(packet.payload(), b"dgram");
        assert_eq!(len, 14 + IPV4_MIN_HEADER_LEN + 5);
    }

    #[test]
    fn receive_delivers_local_packet_and_ignores_foreign_or_other_types() {
        let mut ipv4 = endpoint();
        let mut packet_wire = [0u8; 64];
        let plen = write_packet(
            &mut packet_wire,
            PEER_IP,
            LOCAL_IP,
            IpProtocol::ICMP,
            IPV4_DEFAULT_TTL,
            b"icmp",
        )
        .unwrap();
        let (frame, len) = ipv4_frame(LOCAL_MAC, &packet_wire[..plen]);
        inject(&mut ipv4, &frame[..len]);
        let mut buf = [0u8; MAX_FRAME_LEN];
        match ipv4.receive(&mut buf).unwrap() {
            Ipv4Action::Received(packet) => {
                assert_eq!(packet.src(), PEER_IP);
                assert_eq!(packet.dst(), LOCAL_IP);
                assert_eq!(packet.protocol(), IpProtocol::ICMP);
                assert_eq!(packet.payload(), b"icmp");
            }
            other => panic!("expected Received, got {other:?}"),
        }

        let (foreign_mac_frame, foreign_mac_len) = ipv4_frame(PEER_MAC, &packet_wire[..plen]);
        inject(&mut ipv4, &foreign_mac_frame[..foreign_mac_len]);
        assert_eq!(ipv4.receive(&mut buf).unwrap(), Ipv4Action::Ignored);

        let mut foreign_ip_wire = [0u8; 64];
        let foreign_ip_len = write_packet(
            &mut foreign_ip_wire,
            PEER_IP,
            Ipv4Address::new([192, 168, 1, 99]),
            IpProtocol::UDP,
            IPV4_DEFAULT_TTL,
            b"x",
        )
        .unwrap();
        let (foreign_ip_frame, foreign_ip_flen) =
            ipv4_frame(LOCAL_MAC, &foreign_ip_wire[..foreign_ip_len]);
        inject(&mut ipv4, &foreign_ip_frame[..foreign_ip_flen]);
        assert_eq!(ipv4.receive(&mut buf).unwrap(), Ipv4Action::Ignored);

        let mut non_ipv4 = [0u8; 60];
        let non_ipv4_len = write_frame(
            &mut non_ipv4,
            LOCAL_MAC,
            PEER_MAC,
            EtherType::ARP,
            &[0u8; 28],
        )
        .unwrap();
        inject(&mut ipv4, &non_ipv4[..non_ipv4_len]);
        assert_eq!(ipv4.receive(&mut buf).unwrap(), Ipv4Action::NotIpv4);
    }

    #[test]
    fn receive_fails_closed_on_malformed_addressed_ipv4() {
        let mut ipv4 = endpoint();
        let mut packet_wire = [0u8; 64];
        let plen = write_packet(
            &mut packet_wire,
            PEER_IP,
            LOCAL_IP,
            IpProtocol::UDP,
            IPV4_DEFAULT_TTL,
            b"bad",
        )
        .unwrap();
        packet_wire[8] = 1;
        let (frame, len) = ipv4_frame(LOCAL_MAC, &packet_wire[..plen]);
        inject(&mut ipv4, &frame[..len]);
        let mut buf = [0u8; MAX_FRAME_LEN];
        assert_eq!(ipv4.receive(&mut buf).unwrap_err(), Ipv4Error::BadChecksum);

        let mut short_wire = [0u8; 64];
        let slen = write_packet(
            &mut short_wire,
            PEER_IP,
            LOCAL_IP,
            IpProtocol::UDP,
            IPV4_DEFAULT_TTL,
            b"xx",
        )
        .unwrap();
        let (frame, len) = ipv4_frame(LOCAL_MAC, &short_wire[..slen - 2]);
        inject(&mut ipv4, &frame[..len]);
        assert_eq!(ipv4.receive(&mut buf).unwrap_err(), Ipv4Error::Truncated);
    }

    #[test]
    fn send_refuses_oversized_ethernet_payload_before_arp_or_tx() {
        let mut ipv4 = endpoint();
        learn_peer(&mut ipv4);
        let payload = [0u8; IPV4_MAX_ETHERNET_PAYLOAD + 1];
        assert_eq!(
            ipv4.send(PEER_IP, IpProtocol::UDP, IPV4_DEFAULT_TTL, &payload)
                .unwrap_err(),
            Ipv4Error::PacketTooLarge
        );
        let mut buf = [0u8; MAX_FRAME_LEN];
        assert_eq!(
            ipv4.eth_mut().receive(&mut buf).unwrap_err(),
            EthError::Nic(NicError::QueueEmpty)
        );
    }

    #[test]
    fn parse_rejects_reserved_flag_and_degenerate_source() {
        let mut wire = [0u8; 32];
        let len = write_packet(
            &mut wire,
            LOCAL_IP,
            PEER_IP,
            IpProtocol::UDP,
            IPV4_DEFAULT_TTL,
            b"flags",
        )
        .unwrap();
        let mut reserved = wire;
        reserved[6..8].copy_from_slice(&0x8000u16.to_be_bytes());
        reserved[10..12].copy_from_slice(&0u16.to_be_bytes());
        let reserved_checksum = checksum(&reserved[..IPV4_MIN_HEADER_LEN]);
        reserved[10..12].copy_from_slice(&reserved_checksum.to_be_bytes());
        assert_eq!(
            Ipv4Packet::parse(&reserved[..len]).unwrap_err(),
            Ipv4Error::ReservedFlag
        );

        for bad_src in [
            Ipv4Address::UNSPECIFIED,
            Ipv4Address::new([255, 255, 255, 255]),
            Ipv4Address::new([224, 0, 0, 1]),
            Ipv4Address::new([239, 255, 255, 255]),
        ] {
            let mut bad = [0u8; 32];
            let blen = write_packet(
                &mut bad,
                bad_src,
                PEER_IP,
                IpProtocol::UDP,
                IPV4_DEFAULT_TTL,
                b"src",
            )
            .unwrap();
            assert_eq!(
                Ipv4Packet::parse(&bad[..blen]).unwrap_err(),
                Ipv4Error::BadSource
            );
        }
        let mut ok = [0u8; 32];
        let ok_len = write_packet(
            &mut ok,
            Ipv4Address::new([223, 255, 255, 255]),
            PEER_IP,
            IpProtocol::UDP,
            IPV4_DEFAULT_TTL,
            b"ok",
        )
        .unwrap();
        assert!(Ipv4Packet::parse(&ok[..ok_len]).is_ok());
    }

    #[test]
    fn receive_ignores_self_sourced_packet() {
        let mut ipv4 = endpoint();
        let mut packet_wire = [0u8; 64];
        let plen = write_packet(
            &mut packet_wire,
            LOCAL_IP,
            LOCAL_IP,
            IpProtocol::UDP,
            IPV4_DEFAULT_TTL,
            b"self",
        )
        .unwrap();
        let (frame, len) = ipv4_frame(LOCAL_MAC, &packet_wire[..plen]);
        inject(&mut ipv4, &frame[..len]);
        let mut buf = [0u8; MAX_FRAME_LEN];
        assert_eq!(ipv4.receive(&mut buf).unwrap(), Ipv4Action::Ignored);
    }

    #[test]
    fn link_down_refusal_propagates_as_eth_error() {
        let mut ipv4 = endpoint();
        learn_peer(&mut ipv4);
        ipv4.eth_mut().nic_mut().set_link(LinkState::Down);
        assert_eq!(
            ipv4.send(PEER_IP, IpProtocol::UDP, IPV4_DEFAULT_TTL, b"x")
                .unwrap_err(),
            Ipv4Error::Eth(EthError::Nic(NicError::LinkDown))
        );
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

    #[test]
    fn dispatch_routes_arp_reply_to_arp_endpoint_and_learns_sender() {
        let mut ipv4 = endpoint();
        let reply = ArpPacket::reply(PEER_MAC, PEER_IP, LOCAL_MAC, LOCAL_IP);
        let (frame, len) = arp_frame(LOCAL_MAC, &reply);
        inject(&mut ipv4, &frame[..len]);
        let mut buf = [0u8; MAX_FRAME_LEN];
        assert_eq!(
            ipv4.receive_dispatch(&mut buf).unwrap(),
            DispatchAction::Arp(ArpAction::Learned)
        );
        assert_eq!(
            ipv4.arp().cache().lookup(PEER_IP),
            Some(PEER_MAC),
            "ARP must be learned through combined dispatch, not dropped"
        );
        // The learned mapping unblocks IPv4 send without a separate ARP RX.
        ipv4.send(PEER_IP, IpProtocol::UDP, IPV4_DEFAULT_TTL, b"ok")
            .unwrap();
        let (_, sent) = ipv4.eth_mut().receive(&mut buf).unwrap();
        assert_eq!(sent.dst(), PEER_MAC);
        assert_eq!(sent.ether_type(), EtherType::IPV4);
    }

    #[test]
    fn dispatch_routes_arp_request_and_sends_reply() {
        let mut ipv4 = endpoint();
        let request = ArpPacket::request(PEER_MAC, PEER_IP, LOCAL_IP);
        let (frame, len) = arp_frame(MacAddress::BROADCAST, &request);
        inject(&mut ipv4, &frame[..len]);
        let mut buf = [0u8; MAX_FRAME_LEN];
        assert_eq!(
            ipv4.receive_dispatch(&mut buf).unwrap(),
            DispatchAction::Arp(ArpAction::Replied)
        );
        assert_eq!(ipv4.arp().cache().lookup(PEER_IP), Some(PEER_MAC));
        let (_, sent) = ipv4.eth_mut().receive(&mut buf).unwrap();
        assert_eq!(sent.dst(), PEER_MAC);
        assert_eq!(sent.ether_type(), EtherType::ARP);
        let reply = ArpPacket::parse(sent.payload()).unwrap();
        assert_eq!(reply.opcode(), crate::arp::ArpOpcode::Reply);
        assert_eq!(reply.sender_mac(), LOCAL_MAC);
        assert_eq!(reply.sender_ip(), LOCAL_IP);
        assert_eq!(reply.target_mac(), PEER_MAC);
        assert_eq!(reply.target_ip(), PEER_IP);
    }

    #[test]
    fn dispatch_routes_ipv4_and_reports_other_ethertypes() {
        let mut ipv4 = endpoint();
        let mut packet_wire = [0u8; 64];
        let plen = write_packet(
            &mut packet_wire,
            PEER_IP,
            LOCAL_IP,
            IpProtocol::UDP,
            IPV4_DEFAULT_TTL,
            b"dgram",
        )
        .unwrap();
        let (frame, len) = ipv4_frame(LOCAL_MAC, &packet_wire[..plen]);
        inject(&mut ipv4, &frame[..len]);
        let mut buf = [0u8; MAX_FRAME_LEN];
        match ipv4.receive_dispatch(&mut buf).unwrap() {
            DispatchAction::Ipv4(Ipv4Action::Received(packet)) => {
                assert_eq!(packet.src(), PEER_IP);
                assert_eq!(packet.dst(), LOCAL_IP);
                assert_eq!(packet.protocol(), IpProtocol::UDP);
                assert_eq!(packet.payload(), b"dgram");
            }
            other => panic!("expected Ipv4(Received), got {other:?}"),
        }
        assert!(ipv4.arp().cache().is_empty());

        let mut other = [0u8; 60];
        let olen = write_frame(&mut other, LOCAL_MAC, PEER_MAC, EtherType::IPV6, b"v6").unwrap();
        inject(&mut ipv4, &other[..olen]);
        assert_eq!(
            ipv4.receive_dispatch(&mut buf).unwrap(),
            DispatchAction::Other
        );
        assert!(ipv4.arp().cache().is_empty());
    }

    #[test]
    fn dispatch_ignores_foreign_arp_and_ipv4_frames() {
        let mut ipv4 = endpoint();
        let mut buf = [0u8; MAX_FRAME_LEN];
        let other_mac = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x77]);
        let reply = ArpPacket::reply(PEER_MAC, PEER_IP, LOCAL_MAC, LOCAL_IP);
        let (frame, len) = arp_frame(other_mac, &reply);
        inject(&mut ipv4, &frame[..len]);
        assert_eq!(
            ipv4.receive_dispatch(&mut buf).unwrap(),
            DispatchAction::Arp(ArpAction::Ignored)
        );
        assert!(ipv4.arp().cache().is_empty());

        let mut packet_wire = [0u8; 64];
        let plen = write_packet(
            &mut packet_wire,
            PEER_IP,
            Ipv4Address::new([192, 168, 1, 99]),
            IpProtocol::UDP,
            IPV4_DEFAULT_TTL,
            b"foreign",
        )
        .unwrap();
        let (frame, len) = ipv4_frame(LOCAL_MAC, &packet_wire[..plen]);
        inject(&mut ipv4, &frame[..len]);
        assert_eq!(
            ipv4.receive_dispatch(&mut buf).unwrap(),
            DispatchAction::Ipv4(Ipv4Action::Ignored)
        );
    }

    #[test]
    fn dispatch_fails_closed_on_malformed_arp_and_ipv4() {
        let mut ipv4 = endpoint();
        let mut buf = [0u8; MAX_FRAME_LEN];
        let mut raw = [0u8; MAX_FRAME_LEN];
        let bad_arp_len = write_frame(
            &mut raw,
            MacAddress::BROADCAST,
            PEER_MAC,
            EtherType::ARP,
            &[0u8; ARP_PACKET_LEN - 1],
        )
        .unwrap();
        inject(&mut ipv4, &raw[..bad_arp_len]);
        assert_eq!(
            ipv4.receive_dispatch(&mut buf).unwrap_err(),
            DispatchError::Arp(crate::arp::ArpError::Truncated)
        );
        assert!(ipv4.arp().cache().is_empty());
        assert_eq!(
            ipv4.eth_mut().receive(&mut buf).unwrap_err(),
            EthError::Nic(NicError::QueueEmpty),
            "malformed ARP must not transmit a reply"
        );

        let mut packet_wire = [0u8; 64];
        let plen = write_packet(
            &mut packet_wire,
            PEER_IP,
            LOCAL_IP,
            IpProtocol::UDP,
            IPV4_DEFAULT_TTL,
            b"bad",
        )
        .unwrap();
        packet_wire[8] = 1;
        let (frame, len) = ipv4_frame(LOCAL_MAC, &packet_wire[..plen]);
        inject(&mut ipv4, &frame[..len]);
        assert_eq!(
            ipv4.receive_dispatch(&mut buf).unwrap_err(),
            DispatchError::Ipv4(Ipv4Error::BadChecksum)
        );
        assert_eq!(
            ipv4.eth_mut().receive(&mut buf).unwrap_err(),
            EthError::Nic(NicError::QueueEmpty)
        );
    }
}
