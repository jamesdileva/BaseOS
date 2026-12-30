//! S17 slice 4 - ICMP echo over IPv4 (host-testable, `core`-only).
//!
//! Adds the RFC 792 echo request/reply codec (8-byte header: type, code,
//! RFC 1071 checksum, identifier, sequence, then data) and an
//! [`IcmpEndpoint`] layered over [`Ipv4Endpoint`]: it sends echo requests
//! through the ARP-resolved IPv4 path, answers inbound echo requests addressed
//! to this host with an echo reply carrying the same identifier/sequence/data,
//! and delivers inbound echo replies to the caller. Its RX path uses the
//! combined ARP/IPv4 dispatch, so inbound ARP frames are routed to the ARP
//! endpoint (learned/replied, not dropped by the IPv4 layer) and reported as
//! [`IcmpAction::Arp`]. No allocation, no live hardware: host tests drive it
//! over the reference `LoopbackNic`.
//!
//! Failure model (fail-closed, never panics, no partial mutation on refuse):
//! - ICMP message shorter than 8 bytes -> [`IcmpError::Truncated`].
//! - Type other than echo request (8) or echo reply (0) -> [`IcmpError::BadType`].
//! - Non-zero code -> [`IcmpError::BadCode`].
//! - Non-zero checksum verification -> [`IcmpError::BadChecksum`].
//! - `IcmpEchoPacket::write` payload above the IPv4 ICMP message limit
//!   ([`ICMP_MAX_MESSAGE_LEN`]); `send_echo_request` payload above the
//!   Ethernet-carried limit ([`ICMP_MAX_ETHERNET_PAYLOAD`]) ->
//!   [`IcmpError::PacketTooLarge`], buffer untouched / nothing transmitted.
//! - Build buffer too short -> [`IcmpError::BufferTooSmall`], buffer untouched.
//! - Underlying IPv4 refusal (truncated/bad header, ARP unresolved, Ethernet
//!   refusal) is preserved as [`IcmpError::Ipv4`]; ARP refusal is preserved as
//!   [`IcmpError::Arp`]; a refused echo reply sends nothing.
//!
//! Out of scope this slice: ICMP error messages (destination unreachable, time
//! exceeded, redirect), timestamp/info queries, IPv4 options/fragments, and
//! the live e1000 `Nic` seam.

use crate::arp::{ArpAction, ArpError, Ipv4Address};
use crate::eth::{EthError, EthernetFrame};
use crate::ipv4::{
    checksum, DispatchAction, DispatchError, IpProtocol, Ipv4Action, Ipv4Endpoint, Ipv4Error,
    IPV4_DEFAULT_TTL, IPV4_MAX_ETHERNET_PAYLOAD, IPV4_MAX_PACKET_LEN, IPV4_MIN_HEADER_LEN,
};
use crate::net::{MacAddress, Nic};

/// ICMP echo header length: type + code + checksum + identifier + sequence.
pub const ICMP_ECHO_HEADER_LEN: usize = 8;

/// ICMP echo reply type (0).
pub const ICMP_TYPE_ECHO_REPLY: u8 = 0;

/// ICMP echo request type (8).
pub const ICMP_TYPE_ECHO_REQUEST: u8 = 8;

/// Maximum ICMP message carried by one IPv4 packet.
pub const ICMP_MAX_MESSAGE_LEN: usize = IPV4_MAX_PACKET_LEN - IPV4_MIN_HEADER_LEN;

/// Maximum ICMP echo payload that fits one Ethernet-carried IPv4 packet.
pub const ICMP_MAX_ETHERNET_PAYLOAD: usize = IPV4_MAX_ETHERNET_PAYLOAD - ICMP_ECHO_HEADER_LEN;

/// ICMP echo message kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IcmpEchoKind {
    /// Echo reply (type 0).
    Reply,
    /// Echo request (type 8).
    Request,
}

impl IcmpEchoKind {
    /// The 8-bit ICMP type value.
    #[must_use]
    pub const fn value(self) -> u8 {
        match self {
            Self::Reply => ICMP_TYPE_ECHO_REPLY,
            Self::Request => ICMP_TYPE_ECHO_REQUEST,
        }
    }

    /// Decode an ICMP type value; anything other than echo request/reply
    /// fails closed.
    #[must_use]
    pub const fn from_type(value: u8) -> Option<Self> {
        match value {
            ICMP_TYPE_ECHO_REPLY => Some(Self::Reply),
            ICMP_TYPE_ECHO_REQUEST => Some(Self::Request),
            _ => None,
        }
    }
}

/// ICMP failure (never panics; no mutation on refuse).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IcmpError {
    /// ICMP message shorter than the 8-byte echo header.
    Truncated,
    /// Type was not echo request (8) or echo reply (0).
    BadType,
    /// Code field was not zero.
    BadCode,
    /// Checksum verification did not yield zero.
    BadChecksum,
    /// Caller build buffer cannot hold the message (nothing written).
    BufferTooSmall,
    /// Message exceeds the ICMP/IPv4 message limit on write, or the
    /// Ethernet-carried payload limit on send.
    PacketTooLarge,
    /// Underlying IPv4 refusal.
    Ipv4(Ipv4Error),
    /// Underlying ARP refusal during combined RX dispatch.
    Arp(ArpError),
}

impl From<Ipv4Error> for IcmpError {
    fn from(error: Ipv4Error) -> Self {
        Self::Ipv4(error)
    }
}

impl From<DispatchError> for IcmpError {
    fn from(error: DispatchError) -> Self {
        match error {
            DispatchError::Arp(error) => Self::Arp(error),
            DispatchError::Ipv4(error) => Self::Ipv4(error),
        }
    }
}

impl From<EthError> for IcmpError {
    fn from(error: EthError) -> Self {
        Self::Ipv4(Ipv4Error::Eth(error))
    }
}

/// Borrowed ICMP echo message: validated header fields plus data slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IcmpEchoPacket<'a> {
    kind: IcmpEchoKind,
    identifier: u16,
    sequence: u16,
    payload: &'a [u8],
}

impl<'a> IcmpEchoPacket<'a> {
    /// Build an echo request carrying `identifier`, `sequence`, and `payload`.
    #[must_use]
    pub const fn request(identifier: u16, sequence: u16, payload: &'a [u8]) -> Self {
        Self {
            kind: IcmpEchoKind::Request,
            identifier,
            sequence,
            payload,
        }
    }

    /// Build an echo reply carrying `identifier`, `sequence`, and `payload`.
    #[must_use]
    pub const fn reply(identifier: u16, sequence: u16, payload: &'a [u8]) -> Self {
        Self {
            kind: IcmpEchoKind::Reply,
            identifier,
            sequence,
            payload,
        }
    }

    /// Parse and validate an ICMP echo message. Fails closed on a short
    /// message, non-echo type, non-zero code, or bad checksum.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, IcmpError> {
        if bytes.len() < ICMP_ECHO_HEADER_LEN {
            return Err(IcmpError::Truncated);
        }
        let kind = IcmpEchoKind::from_type(bytes[0]).ok_or(IcmpError::BadType)?;
        if bytes[1] != 0 {
            return Err(IcmpError::BadCode);
        }
        if checksum(bytes) != 0 {
            return Err(IcmpError::BadChecksum);
        }
        Ok(Self {
            kind,
            identifier: u16::from_be_bytes([bytes[4], bytes[5]]),
            sequence: u16::from_be_bytes([bytes[6], bytes[7]]),
            payload: &bytes[ICMP_ECHO_HEADER_LEN..],
        })
    }

    /// Serialize into `out`, returning the ICMP message length. Fails closed
    /// without touching `out` when the message exceeds the IP message limit
    /// ([`ICMP_MAX_MESSAGE_LEN`]) or `out` is too short. Ethernet-carried
    /// sending enforces [`ICMP_MAX_ETHERNET_PAYLOAD`] separately.
    pub fn write(&self, out: &mut [u8]) -> Result<usize, IcmpError> {
        let total = ICMP_ECHO_HEADER_LEN
            .checked_add(self.payload.len())
            .ok_or(IcmpError::PacketTooLarge)?;
        if total > ICMP_MAX_MESSAGE_LEN {
            return Err(IcmpError::PacketTooLarge);
        }
        if out.len() < total {
            return Err(IcmpError::BufferTooSmall);
        }
        out[0] = self.kind.value();
        out[1] = 0;
        out[2..4].copy_from_slice(&0u16.to_be_bytes());
        out[4..6].copy_from_slice(&self.identifier.to_be_bytes());
        out[6..8].copy_from_slice(&self.sequence.to_be_bytes());
        out[ICMP_ECHO_HEADER_LEN..total].copy_from_slice(self.payload);
        let message_checksum = checksum(&out[..total]);
        out[2..4].copy_from_slice(&message_checksum.to_be_bytes());
        Ok(total)
    }

    /// Message kind (request or reply).
    #[must_use]
    pub const fn kind(&self) -> IcmpEchoKind {
        self.kind
    }

    /// Echo identifier.
    #[must_use]
    pub const fn identifier(&self) -> u16 {
        self.identifier
    }

    /// Echo sequence number.
    #[must_use]
    pub const fn sequence(&self) -> u16 {
        self.sequence
    }

    /// Echo data payload (possibly empty).
    #[must_use]
    pub const fn payload(&self) -> &'a [u8] {
        self.payload
    }
}

/// Result of feeding one received Ethernet frame to [`IcmpEndpoint`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IcmpAction<'a> {
    /// EtherType was neither IPv4 nor ARP.
    NotIpv4,
    /// Frame was not addressed to this host, carried another protocol, or was
    /// otherwise ignored by the IPv4 layer.
    Ignored,
    /// An ARP frame was routed to and handled by the ARP endpoint.
    Arp(ArpAction),
    /// An echo request for this host was answered with an echo reply.
    Replied,
    /// A well-formed echo reply addressed to this host.
    EchoReply(IcmpEchoPacket<'a>),
}

/// ICMP echo layered over an [`Ipv4Endpoint`] and its `Nic`.
#[derive(Debug)]
pub struct IcmpEndpoint<N: Nic> {
    ipv4: Ipv4Endpoint<N>,
}

impl<N: Nic> IcmpEndpoint<N> {
    /// Bind an IPv4 endpoint and local IPv4 address. `local_ip` must be a
    /// valid unicast host address; the constructor does not validate it, and a
    /// degenerate value would make `send` emit a source `parse` rejects as
    /// `BadSource` (live wiring must supply a real address).
    #[must_use]
    pub const fn new(nic: N, local_ip: Ipv4Address) -> Self {
        Self {
            ipv4: Ipv4Endpoint::new(nic, local_ip),
        }
    }

    /// This host's hardware address.
    #[must_use]
    pub fn local_mac(&self) -> MacAddress {
        self.ipv4.local_mac()
    }

    /// This host's IPv4 address.
    #[must_use]
    pub const fn local_ip(&self) -> Ipv4Address {
        self.ipv4.local_ip()
    }

    /// Borrow the underlying IPv4 endpoint.
    #[must_use]
    pub const fn ipv4(&self) -> &Ipv4Endpoint<N> {
        &self.ipv4
    }

    /// Mutably borrow the underlying IPv4 endpoint.
    pub fn ipv4_mut(&mut self) -> &mut Ipv4Endpoint<N> {
        &mut self.ipv4
    }

    /// Build and send an ICMP echo request to `dst_ip` through the IPv4/ARP
    /// path. Fails closed without transmitting when the payload does not fit
    /// one Ethernet-carried IPv4 packet, the ARP mapping is missing, or the
    /// NIC refuses.
    pub fn send_echo_request(
        &mut self,
        dst_ip: Ipv4Address,
        identifier: u16,
        sequence: u16,
        payload: &[u8],
    ) -> Result<(), IcmpError> {
        if payload.len() > ICMP_MAX_ETHERNET_PAYLOAD {
            return Err(IcmpError::PacketTooLarge);
        }
        let message = IcmpEchoPacket::request(identifier, sequence, payload);
        let mut wire = [0u8; IPV4_MAX_ETHERNET_PAYLOAD];
        let len = message.write(&mut wire[..ICMP_ECHO_HEADER_LEN + payload.len()])?;
        self.ipv4
            .send(dst_ip, IpProtocol::ICMP, IPV4_DEFAULT_TTL, &wire[..len])?;
        Ok(())
    }

    /// Process one parsed Ethernet frame via combined ARP/IPv4 dispatch: ARP
    /// frames go to the ARP endpoint (learn/reply), and IPv4 echo requests for
    /// this host are answered (using the learned ARP mapping for the sender)
    /// while IPv4 echo replies are delivered. Non-ICMP IPv4 and non-IP/non-ARP
    /// frames are ignored without error; malformed addressed ARP or ICMP fails
    /// closed with no reply transmitted.
    pub fn process_frame<'a>(
        &mut self,
        frame: &EthernetFrame<'a>,
    ) -> Result<IcmpAction<'a>, IcmpError> {
        let packet = match self.ipv4.dispatch_frame(frame)? {
            DispatchAction::Other => return Ok(IcmpAction::NotIpv4),
            DispatchAction::Arp(action) => return Ok(IcmpAction::Arp(action)),
            DispatchAction::Ipv4(Ipv4Action::NotIpv4) => return Ok(IcmpAction::Ignored),
            DispatchAction::Ipv4(Ipv4Action::Ignored) => return Ok(IcmpAction::Ignored),
            DispatchAction::Ipv4(Ipv4Action::Received(packet)) => packet,
        };
        if packet.protocol() != IpProtocol::ICMP {
            return Ok(IcmpAction::Ignored);
        }
        let echo = IcmpEchoPacket::parse(packet.payload())?;
        match echo.kind() {
            IcmpEchoKind::Reply => Ok(IcmpAction::EchoReply(echo)),
            IcmpEchoKind::Request => {
                let reply =
                    IcmpEchoPacket::reply(echo.identifier(), echo.sequence(), echo.payload());
                let mut wire = [0u8; IPV4_MAX_ETHERNET_PAYLOAD];
                let len = reply.write(&mut wire)?;
                self.ipv4.send(
                    packet.src(),
                    IpProtocol::ICMP,
                    IPV4_DEFAULT_TTL,
                    &wire[..len],
                )?;
                Ok(IcmpAction::Replied)
            }
        }
    }

    /// Receive one frame from the NIC and process it as ICMP over IPv4.
    pub fn receive<'a>(&mut self, buf: &'a mut [u8]) -> Result<IcmpAction<'a>, IcmpError> {
        let (_, frame) = self.ipv4.eth_mut().receive(buf)?;
        self.process_frame(&frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arp::{ArpAction, ArpPacket, ARP_PACKET_LEN};
    use crate::eth::{write_frame, EtherType, MAX_PAYLOAD_LEN};
    use crate::ipv4::write_packet;
    use crate::net::{LinkState, LoopbackNic, NicError, MAX_FRAME_LEN};

    const LOCAL_MAC: MacAddress = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]);
    const PEER_MAC: MacAddress = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x02]);
    const LOCAL_IP: Ipv4Address = Ipv4Address::new([192, 168, 1, 10]);
    const PEER_IP: Ipv4Address = Ipv4Address::new([192, 168, 1, 20]);

    fn endpoint() -> IcmpEndpoint<LoopbackNic> {
        IcmpEndpoint::new(LoopbackNic::new(LOCAL_MAC), LOCAL_IP)
    }

    fn inject(icmp: &mut IcmpEndpoint<LoopbackNic>, frame: &[u8]) {
        icmp.ipv4_mut()
            .eth_mut()
            .nic_mut()
            .transmit(frame)
            .expect("inject");
    }

    fn learn_peer(icmp: &mut IcmpEndpoint<LoopbackNic>) {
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
        inject(icmp, &frame[..flen]);
        let mut buf = [0u8; MAX_FRAME_LEN];
        assert_eq!(
            icmp.ipv4_mut().arp_mut().receive(&mut buf).unwrap(),
            ArpAction::Learned
        );
    }

    fn ipv4_frame(
        src_mac: MacAddress,
        dst_mac: MacAddress,
        packet: &[u8],
    ) -> ([u8; MAX_FRAME_LEN], usize) {
        let mut frame = [0u8; MAX_FRAME_LEN];
        let len = write_frame(&mut frame, dst_mac, src_mac, EtherType::IPV4, packet).unwrap();
        (frame, len)
    }

    fn echo_frame(
        src_ip: Ipv4Address,
        dst_ip: Ipv4Address,
        message: &IcmpEchoPacket<'_>,
    ) -> ([u8; MAX_FRAME_LEN], usize) {
        let mut icmp_wire = [0u8; MAX_PAYLOAD_LEN];
        let ilen = message.write(&mut icmp_wire).unwrap();
        let mut ip_wire = [0u8; MAX_PAYLOAD_LEN];
        let plen = write_packet(
            &mut ip_wire,
            src_ip,
            dst_ip,
            IpProtocol::ICMP,
            IPV4_DEFAULT_TTL,
            &icmp_wire[..ilen],
        )
        .unwrap();
        ipv4_frame(PEER_MAC, LOCAL_MAC, &ip_wire[..plen])
    }

    fn expect_no_tx(icmp: &mut IcmpEndpoint<LoopbackNic>) {
        let mut buf = [0u8; MAX_FRAME_LEN];
        assert_eq!(
            icmp.ipv4_mut().eth_mut().receive(&mut buf).unwrap_err(),
            EthError::Nic(NicError::QueueEmpty)
        );
    }

    #[test]
    fn echo_wire_layout_and_checksum_round_trip() {
        let empty = IcmpEchoPacket::request(0, 0, b"");
        let mut out = [0u8; ICMP_ECHO_HEADER_LEN];
        let len = empty.write(&mut out).unwrap();
        assert_eq!(len, ICMP_ECHO_HEADER_LEN);
        assert_eq!(out[0], ICMP_TYPE_ECHO_REQUEST);
        assert_eq!(out[1], 0);
        assert_eq!(&out[2..4], &0xF7FFu16.to_be_bytes());
        assert_eq!(checksum(&out), 0);
        assert_eq!(IcmpEchoPacket::parse(&out).unwrap(), empty);

        let request = IcmpEchoPacket::request(0x1234, 7, b"ping");
        let mut wire = [0u8; 32];
        let len = request.write(&mut wire).unwrap();
        assert_eq!(len, ICMP_ECHO_HEADER_LEN + 4);
        assert_eq!(&wire[4..6], &0x1234u16.to_be_bytes());
        assert_eq!(&wire[6..8], &7u16.to_be_bytes());
        assert_eq!(checksum(&wire[..len]), 0);
        let parsed = IcmpEchoPacket::parse(&wire[..len]).unwrap();
        assert_eq!(parsed, request);
        assert_eq!(parsed.kind(), IcmpEchoKind::Request);
        assert_eq!(parsed.kind().value(), ICMP_TYPE_ECHO_REQUEST);
        assert_eq!(parsed.identifier(), 0x1234);
        assert_eq!(parsed.sequence(), 7);
        assert_eq!(parsed.payload(), b"ping");

        let reply = IcmpEchoPacket::reply(0x1234, 7, b"ping");
        let mut reply_wire = [0u8; 32];
        let rlen = reply.write(&mut reply_wire).unwrap();
        assert_eq!(reply_wire[0], ICMP_TYPE_ECHO_REPLY);
        assert_eq!(IcmpEchoPacket::parse(&reply_wire[..rlen]).unwrap(), reply);
        assert_eq!(reply.kind(), IcmpEchoKind::Reply);
        assert_eq!(IcmpEchoKind::from_type(3), None);
    }

    #[test]
    fn parse_rejects_truncated_bad_type_code_and_checksum() {
        let request = IcmpEchoPacket::request(1, 2, b"x");
        let mut wire = [0u8; 16];
        let len = request.write(&mut wire).unwrap();
        assert_eq!(
            IcmpEchoPacket::parse(&wire[..ICMP_ECHO_HEADER_LEN - 1]).unwrap_err(),
            IcmpError::Truncated
        );
        assert_eq!(
            IcmpEchoPacket::parse(&[]).unwrap_err(),
            IcmpError::Truncated
        );

        let mut bad_type = wire;
        bad_type[0] = 3;
        bad_type[2..4].copy_from_slice(&0u16.to_be_bytes());
        let csum = checksum(&bad_type[..len]);
        bad_type[2..4].copy_from_slice(&csum.to_be_bytes());
        assert_eq!(
            IcmpEchoPacket::parse(&bad_type[..len]).unwrap_err(),
            IcmpError::BadType
        );

        let mut bad_code = wire;
        bad_code[1] = 1;
        bad_code[2..4].copy_from_slice(&0u16.to_be_bytes());
        let csum = checksum(&bad_code[..len]);
        bad_code[2..4].copy_from_slice(&csum.to_be_bytes());
        assert_eq!(
            IcmpEchoPacket::parse(&bad_code[..len]).unwrap_err(),
            IcmpError::BadCode
        );

        let mut bad_checksum = wire;
        bad_checksum[4] ^= 0xFF;
        assert_eq!(
            IcmpEchoPacket::parse(&bad_checksum[..len]).unwrap_err(),
            IcmpError::BadChecksum
        );
    }

    #[test]
    fn write_refuses_short_buffer_and_oversize_without_mutation() {
        let request = IcmpEchoPacket::request(1, 2, b"payload");
        let mut out = [0xEEu8; ICMP_ECHO_HEADER_LEN + 3];
        assert_eq!(
            request.write(&mut out).unwrap_err(),
            IcmpError::BufferTooSmall
        );
        assert!(out.iter().all(|&b| b == 0xEE));

        let huge = [0u8; ICMP_MAX_MESSAGE_LEN];
        let oversized = IcmpEchoPacket::request(1, 2, &huge);
        let mut small = [0xEEu8; ICMP_ECHO_HEADER_LEN];
        assert_eq!(
            oversized.write(&mut small).unwrap_err(),
            IcmpError::PacketTooLarge
        );
        assert!(small.iter().all(|&b| b == 0xEE));
    }

    #[test]
    fn send_echo_request_requires_arp_and_emits_icmp_over_ipv4() {
        let mut icmp = endpoint();
        assert_eq!(
            icmp.send_echo_request(PEER_IP, 0x4242, 1, b"hello")
                .unwrap_err(),
            IcmpError::Ipv4(Ipv4Error::ArpUnresolved)
        );
        expect_no_tx(&mut icmp);

        learn_peer(&mut icmp);
        icmp.send_echo_request(PEER_IP, 0x4242, 1, b"hello")
            .unwrap();
        let mut buf = [0u8; MAX_FRAME_LEN];
        let (len, frame) = icmp.ipv4_mut().eth_mut().receive(&mut buf).unwrap();
        assert_eq!(frame.dst(), PEER_MAC);
        assert_eq!(frame.src(), LOCAL_MAC);
        assert_eq!(frame.ether_type(), EtherType::IPV4);
        let packet = write_packet_parse(frame.payload());
        assert_eq!(packet.src(), LOCAL_IP);
        assert_eq!(packet.dst(), PEER_IP);
        assert_eq!(packet.protocol(), IpProtocol::ICMP);
        assert_eq!(packet.ttl(), IPV4_DEFAULT_TTL);
        let echo = IcmpEchoPacket::parse(packet.payload()).unwrap();
        assert_eq!(echo.kind(), IcmpEchoKind::Request);
        assert_eq!(echo.identifier(), 0x4242);
        assert_eq!(echo.sequence(), 1);
        assert_eq!(echo.payload(), b"hello");
        assert_eq!(len, 14 + IPV4_MIN_HEADER_LEN + ICMP_ECHO_HEADER_LEN + 5);
    }

    fn write_packet_parse(bytes: &[u8]) -> crate::ipv4::Ipv4Packet<'_> {
        crate::ipv4::Ipv4Packet::parse(bytes).unwrap()
    }

    #[test]
    fn send_echo_request_refuses_oversized_payload_before_tx() {
        let mut icmp = endpoint();
        learn_peer(&mut icmp);
        let payload = [0u8; ICMP_MAX_ETHERNET_PAYLOAD + 1];
        assert_eq!(
            icmp.send_echo_request(PEER_IP, 1, 1, &payload).unwrap_err(),
            IcmpError::PacketTooLarge
        );
        expect_no_tx(&mut icmp);

        let max_payload = [0u8; ICMP_MAX_ETHERNET_PAYLOAD];
        icmp.send_echo_request(PEER_IP, 1, 1, &max_payload).unwrap();
        let mut buf = [0u8; MAX_FRAME_LEN];
        let (len, frame) = icmp.ipv4_mut().eth_mut().receive(&mut buf).unwrap();
        assert_eq!(len, MAX_FRAME_LEN);
        assert_eq!(frame.ether_type(), EtherType::IPV4);
    }

    #[test]
    fn inbound_echo_request_is_answered_with_matching_reply() {
        let mut icmp = endpoint();
        learn_peer(&mut icmp);
        let request = IcmpEchoPacket::request(0x0055, 9, b"ping-data");
        let (frame, len) = echo_frame(PEER_IP, LOCAL_IP, &request);
        inject(&mut icmp, &frame[..len]);
        let mut buf = [0u8; MAX_FRAME_LEN];
        assert_eq!(icmp.receive(&mut buf).unwrap(), IcmpAction::Replied);

        let (_, reply_frame) = icmp.ipv4_mut().eth_mut().receive(&mut buf).unwrap();
        assert_eq!(reply_frame.dst(), PEER_MAC);
        assert_eq!(reply_frame.src(), LOCAL_MAC);
        assert_eq!(reply_frame.ether_type(), EtherType::IPV4);
        let packet = write_packet_parse(reply_frame.payload());
        assert_eq!(packet.src(), LOCAL_IP);
        assert_eq!(packet.dst(), PEER_IP);
        assert_eq!(packet.protocol(), IpProtocol::ICMP);
        let reply = IcmpEchoPacket::parse(packet.payload()).unwrap();
        assert_eq!(reply.kind(), IcmpEchoKind::Reply);
        assert_eq!(reply.identifier(), 0x0055);
        assert_eq!(reply.sequence(), 9);
        assert_eq!(reply.payload(), b"ping-data");
        assert_eq!(checksum(packet.payload()), 0);
    }

    #[test]
    fn inbound_echo_request_without_arp_mapping_fails_closed() {
        let mut icmp = endpoint();
        let request = IcmpEchoPacket::request(1, 1, b"no-arp");
        let (frame, len) = echo_frame(PEER_IP, LOCAL_IP, &request);
        inject(&mut icmp, &frame[..len]);
        let mut buf = [0u8; MAX_FRAME_LEN];
        assert_eq!(
            icmp.receive(&mut buf).unwrap_err(),
            IcmpError::Ipv4(Ipv4Error::ArpUnresolved)
        );
        expect_no_tx(&mut icmp);
    }

    #[test]
    fn inbound_echo_reply_is_delivered_to_caller() {
        let mut icmp = endpoint();
        let reply = IcmpEchoPacket::reply(0x7777, 3, b"pong");
        let (frame, len) = echo_frame(PEER_IP, LOCAL_IP, &reply);
        inject(&mut icmp, &frame[..len]);
        let mut buf = [0u8; MAX_FRAME_LEN];
        match icmp.receive(&mut buf).unwrap() {
            IcmpAction::EchoReply(packet) => {
                assert_eq!(packet.kind(), IcmpEchoKind::Reply);
                assert_eq!(packet.identifier(), 0x7777);
                assert_eq!(packet.sequence(), 3);
                assert_eq!(packet.payload(), b"pong");
            }
            other => panic!("expected EchoReply, got {other:?}"),
        }
        expect_no_tx(&mut icmp);
    }

    #[test]
    fn non_icmp_and_non_ipv4_frames_are_ignored_without_reply() {
        let mut icmp = endpoint();
        learn_peer(&mut icmp);
        let mut udp_wire = [0u8; 64];
        let ulen = write_packet(
            &mut udp_wire,
            PEER_IP,
            LOCAL_IP,
            IpProtocol::UDP,
            IPV4_DEFAULT_TTL,
            b"udp",
        )
        .unwrap();
        let (frame, len) = ipv4_frame(PEER_MAC, LOCAL_MAC, &udp_wire[..ulen]);
        inject(&mut icmp, &frame[..len]);
        let mut buf = [0u8; MAX_FRAME_LEN];
        assert_eq!(icmp.receive(&mut buf).unwrap(), IcmpAction::Ignored);
        expect_no_tx(&mut icmp);

        let mut other = [0u8; 60];
        let olen = write_frame(&mut other, LOCAL_MAC, PEER_MAC, EtherType::IPV6, b"v6").unwrap();
        inject(&mut icmp, &other[..olen]);
        assert_eq!(icmp.receive(&mut buf).unwrap(), IcmpAction::NotIpv4);
        expect_no_tx(&mut icmp);
    }

    #[test]
    fn receive_routes_arp_frames_to_arp_endpoint_not_dropped() {
        let mut icmp = endpoint();
        let mut buf = [0u8; MAX_FRAME_LEN];

        // A unicast ARP reply for this host is learned through IcmpEndpoint.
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
        inject(&mut icmp, &frame[..flen]);
        assert_eq!(
            icmp.receive(&mut buf).unwrap(),
            IcmpAction::Arp(ArpAction::Learned)
        );
        assert_eq!(
            icmp.ipv4().arp().cache().lookup(PEER_IP),
            Some(PEER_MAC),
            "ARP reply must populate the cache instead of being dropped"
        );
        expect_no_tx(&mut icmp);

        // The learned mapping unblocks a normal ICMP echo request.
        icmp.send_echo_request(PEER_IP, 0x0102, 3, b"via-arp")
            .unwrap();
        let (_, sent) = icmp.ipv4_mut().eth_mut().receive(&mut buf).unwrap();
        assert_eq!(sent.dst(), PEER_MAC);
        assert_eq!(sent.ether_type(), EtherType::IPV4);
    }

    #[test]
    fn receive_answers_arp_request_through_combined_dispatch() {
        let mut icmp = endpoint();
        let request = ArpPacket::request(PEER_MAC, PEER_IP, LOCAL_IP);
        let mut payload = [0u8; ARP_PACKET_LEN];
        let plen = request.write(&mut payload).unwrap();
        let mut frame = [0u8; MAX_FRAME_LEN];
        let flen = write_frame(
            &mut frame,
            MacAddress::BROADCAST,
            PEER_MAC,
            EtherType::ARP,
            &payload[..plen],
        )
        .unwrap();
        inject(&mut icmp, &frame[..flen]);
        let mut buf = [0u8; MAX_FRAME_LEN];
        assert_eq!(
            icmp.receive(&mut buf).unwrap(),
            IcmpAction::Arp(ArpAction::Replied)
        );
        assert_eq!(icmp.ipv4().arp().cache().lookup(PEER_IP), Some(PEER_MAC));
        let (_, sent) = icmp.ipv4_mut().eth_mut().receive(&mut buf).unwrap();
        assert_eq!(sent.dst(), PEER_MAC);
        assert_eq!(sent.ether_type(), EtherType::ARP);
        let arp_reply = ArpPacket::parse(sent.payload()).unwrap();
        assert_eq!(arp_reply.opcode(), crate::arp::ArpOpcode::Reply);
        assert_eq!(arp_reply.sender_ip(), LOCAL_IP);
        assert_eq!(arp_reply.target_ip(), PEER_IP);
    }

    #[test]
    fn malformed_arp_fails_closed_without_reply() {
        let mut icmp = endpoint();
        let mut raw = [0u8; MAX_FRAME_LEN];
        let len = write_frame(
            &mut raw,
            MacAddress::BROADCAST,
            PEER_MAC,
            EtherType::ARP,
            &[0u8; ARP_PACKET_LEN - 1],
        )
        .unwrap();
        inject(&mut icmp, &raw[..len]);
        let mut buf = [0u8; MAX_FRAME_LEN];
        assert_eq!(
            icmp.receive(&mut buf).unwrap_err(),
            IcmpError::Arp(crate::arp::ArpError::Truncated)
        );
        assert!(icmp.ipv4().arp().cache().is_empty());
        expect_no_tx(&mut icmp);
    }

    #[test]
    fn malformed_icmp_fails_closed_without_reply() {
        let mut icmp = endpoint();
        learn_peer(&mut icmp);
        let request = IcmpEchoPacket::request(1, 2, b"bad");
        let mut icmp_wire = [0u8; 32];
        let ilen = request.write(&mut icmp_wire).unwrap();
        let mut ip_wire = [0u8; 64];
        let plen = write_packet(
            &mut ip_wire,
            PEER_IP,
            LOCAL_IP,
            IpProtocol::ICMP,
            IPV4_DEFAULT_TTL,
            &icmp_wire[..ilen],
        )
        .unwrap();
        let mut bad_checksum = ip_wire;
        bad_checksum[IPV4_MIN_HEADER_LEN + 4] ^= 0xFF;
        let (frame, len) = ipv4_frame(PEER_MAC, LOCAL_MAC, &bad_checksum[..plen]);
        inject(&mut icmp, &frame[..len]);
        let mut buf = [0u8; MAX_FRAME_LEN];
        assert_eq!(icmp.receive(&mut buf).unwrap_err(), IcmpError::BadChecksum);
        expect_no_tx(&mut icmp);

        let mut bad_type = icmp_wire;
        bad_type[0] = 11;
        bad_type[2..4].copy_from_slice(&0u16.to_be_bytes());
        let csum = checksum(&bad_type[..ilen]);
        bad_type[2..4].copy_from_slice(&csum.to_be_bytes());
        let mut ip_wire = [0u8; 64];
        let plen = write_packet(
            &mut ip_wire,
            PEER_IP,
            LOCAL_IP,
            IpProtocol::ICMP,
            IPV4_DEFAULT_TTL,
            &bad_type[..ilen],
        )
        .unwrap();
        let (frame, len) = ipv4_frame(PEER_MAC, LOCAL_MAC, &ip_wire[..plen]);
        inject(&mut icmp, &frame[..len]);
        assert_eq!(icmp.receive(&mut buf).unwrap_err(), IcmpError::BadType);
        expect_no_tx(&mut icmp);
    }

    #[test]
    fn link_down_reply_refusal_propagates_as_ipv4_error() {
        let mut icmp = endpoint();
        learn_peer(&mut icmp);
        let request = IcmpEchoPacket::request(4, 5, b"down");
        let (frame, len) = echo_frame(PEER_IP, LOCAL_IP, &request);
        inject(&mut icmp, &frame[..len]);
        icmp.ipv4_mut()
            .eth_mut()
            .nic_mut()
            .set_link(LinkState::Down);
        let mut buf = [0u8; MAX_FRAME_LEN];
        assert_eq!(
            icmp.receive(&mut buf).unwrap_err(),
            IcmpError::Ipv4(Ipv4Error::Eth(EthError::Nic(NicError::LinkDown)))
        );
    }
}
