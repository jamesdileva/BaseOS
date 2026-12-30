//! S17 slice 1 - Ethernet II frame layer (host-testable, `core`-only).
//!
//! The roadmap's S17 work list opens with Ethernet. This slice pins the
//! Ethernet II header on the host before any ARP/IP/UDP/TCP code leans on it: a
//! 14-byte destination/source/EtherType header codec, an [`EthernetFrame`]
//! view with an address filter, and an [`EthernetEndpoint`] that builds and
//! parses frames over any [`Nic`] implementation (the in-memory [`LoopbackNic`]
//! in tests, the live e1000 driver later).
//!
//! Failure model (fail-closed, never panics, no partial output on refuse):
//! - A raw frame shorter than the 14-byte header -> [`EthError::FrameTooShort`].
//! - A raw frame above [`MAX_FRAME_LEN`] -> [`EthError::FrameTooLarge`]. A
//!   payload above [`MAX_PAYLOAD_LEN`] likewise -> [`EthError::FrameTooLarge`]
//!   (nothing is transmitted). A `Nic::receive` reporting more bytes than the
//!   caller buffer holds is also refused with `FrameTooLarge`, never sliced.
//! - A caller buffer shorter than the frame being built ->
//!   [`EthError::BufferTooSmall`] (the buffer is left untouched).
//! - A NIC refusal (down link, queue full, ...) is preserved as
//!   [`EthError::Nic`].
//!
//! Out of scope this slice: VLAN tags, 802.3 length framing, ARP, IPv4/IPv6
//! parsing, and checksums (the FCS is the hardware's job).

use crate::net::{MacAddress, Nic, NicError, MAX_FRAME_LEN, MIN_FRAME_LEN};

/// Size of the Ethernet II header: destination + source + EtherType.
pub const ETHERNET_HEADER_LEN: usize = 14;

/// Maximum Ethernet II payload length (frame limit minus header).
pub const MAX_PAYLOAD_LEN: usize = MAX_FRAME_LEN - ETHERNET_HEADER_LEN;

/// Ethernet II failure (never panics; no mutation on refuse).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EthError {
    /// Frame shorter than the 14-byte Ethernet II header.
    FrameTooShort,
    /// Frame or payload length above the Ethernet II limit.
    FrameTooLarge,
    /// Caller buffer cannot hold the frame being built (nothing written).
    BufferTooSmall,
    /// The underlying NIC refused the transfer.
    Nic(NicError),
}

impl From<NicError> for EthError {
    fn from(error: NicError) -> Self {
        Self::Nic(error)
    }
}

/// Ethernet II EtherType (big-endian on the wire).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EtherType(u16);

impl EtherType {
    /// IPv4 payload (0x0800).
    pub const IPV4: EtherType = EtherType(0x0800);
    /// ARP payload (0x0806).
    pub const ARP: EtherType = EtherType(0x0806);
    /// IPv6 payload (0x86DD).
    pub const IPV6: EtherType = EtherType(0x86DD);

    /// Wrap a raw 16-bit type value.
    #[must_use]
    pub const fn new(value: u16) -> Self {
        Self(value)
    }

    /// The raw 16-bit value (host order).
    #[must_use]
    pub const fn value(self) -> u16 {
        self.0
    }

    /// Wire encoding (big-endian).
    #[must_use]
    pub const fn to_be_bytes(self) -> [u8; 2] {
        self.0.to_be_bytes()
    }

    /// Decode a wire value (big-endian).
    #[must_use]
    pub const fn from_be_bytes(bytes: [u8; 2]) -> Self {
        Self(u16::from_be_bytes(bytes))
    }
}

/// How a frame's destination relates to a local hardware address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameDestination {
    /// Addressed to the local unicast address.
    Local,
    /// Addressed to [`MacAddress::BROADCAST`].
    Broadcast,
    /// A multicast group address (e.g. IPv6 `33:33:xx:xx:xx:xx`). Deliberately
    /// not accepted by [`EthernetFrame::is_for`]; upper layers such as IPv6
    /// NDP opt in through [`EthernetFrame::destination`].
    Multicast,
    /// Addressed to some other unicast host.
    Other,
}

/// Borrowed Ethernet II frame: parsed header plus payload slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EthernetFrame<'a> {
    dst: MacAddress,
    src: MacAddress,
    ether_type: EtherType,
    payload: &'a [u8],
}

impl<'a> EthernetFrame<'a> {
    /// Parse a raw frame. Fails closed on anything shorter than the header or
    /// longer than [`MAX_FRAME_LEN`]; an empty payload is valid.
    pub fn parse(frame: &'a [u8]) -> Result<Self, EthError> {
        if frame.len() < ETHERNET_HEADER_LEN {
            return Err(EthError::FrameTooShort);
        }
        if frame.len() > MAX_FRAME_LEN {
            return Err(EthError::FrameTooLarge);
        }
        let mut dst = [0u8; 6];
        let mut src = [0u8; 6];
        dst.copy_from_slice(&frame[0..6]);
        src.copy_from_slice(&frame[6..12]);
        let ether_type = EtherType::from_be_bytes([frame[12], frame[13]]);
        Ok(Self {
            dst: MacAddress::new(dst),
            src: MacAddress::new(src),
            ether_type,
            payload: &frame[ETHERNET_HEADER_LEN..],
        })
    }

    /// Destination hardware address.
    #[must_use]
    pub const fn dst(&self) -> MacAddress {
        self.dst
    }

    /// Source hardware address.
    #[must_use]
    pub const fn src(&self) -> MacAddress {
        self.src
    }

    /// Payload EtherType.
    #[must_use]
    pub const fn ether_type(&self) -> EtherType {
        self.ether_type
    }

    /// Payload bytes (possibly empty).
    #[must_use]
    pub const fn payload(&self) -> &'a [u8] {
        self.payload
    }

    /// Classify the destination relative to `local`.
    #[must_use]
    pub fn destination(&self, local: MacAddress) -> FrameDestination {
        if self.dst == local {
            FrameDestination::Local
        } else if self.dst.is_broadcast() {
            FrameDestination::Broadcast
        } else if self.dst.is_multicast() {
            FrameDestination::Multicast
        } else {
            FrameDestination::Other
        }
    }

    /// `true` when `local` may accept this frame: addressed to it or broadcast.
    /// Multicast is deliberately excluded; IPv6 NDP opts in via
    /// [`Self::destination`].
    #[must_use]
    pub fn is_for(&self, local: MacAddress) -> bool {
        matches!(
            self.destination(local),
            FrameDestination::Local | FrameDestination::Broadcast
        )
    }
}

/// Write an Ethernet II frame into `out`, returning its total length.
///
/// Fails closed without touching `out` when `payload` exceeds
/// [`MAX_PAYLOAD_LEN`] or `out` cannot hold the header plus payload.
pub fn write_frame(
    out: &mut [u8],
    dst: MacAddress,
    src: MacAddress,
    ether_type: EtherType,
    payload: &[u8],
) -> Result<usize, EthError> {
    if payload.len() > MAX_PAYLOAD_LEN {
        return Err(EthError::FrameTooLarge);
    }
    let total = ETHERNET_HEADER_LEN + payload.len();
    if out.len() < total {
        return Err(EthError::BufferTooSmall);
    }
    out[0..6].copy_from_slice(dst.as_bytes());
    out[6..12].copy_from_slice(src.as_bytes());
    out[12..14].copy_from_slice(&ether_type.to_be_bytes());
    out[ETHERNET_HEADER_LEN..total].copy_from_slice(payload);
    Ok(total)
}

/// A NIC bound to Ethernet framing: builds and parses Ethernet II frames over
/// the [`Nic`] transmit/receive verbs. The source MAC comes from the interface
/// identity, never from the caller.
#[derive(Debug)]
pub struct EthernetEndpoint<N: Nic> {
    nic: N,
}

impl<N: Nic> EthernetEndpoint<N> {
    /// Bind an interface to Ethernet framing.
    #[must_use]
    pub const fn new(nic: N) -> Self {
        Self { nic }
    }

    /// Borrow the underlying NIC.
    #[must_use]
    pub const fn nic(&self) -> &N {
        &self.nic
    }

    /// Mutably borrow the underlying NIC.
    pub fn nic_mut(&mut self) -> &mut N {
        &mut self.nic
    }

    /// This interface's own hardware address.
    #[must_use]
    pub fn local_mac(&self) -> MacAddress {
        self.nic.mac()
    }

    /// Frame and transmit `payload` as an Ethernet II frame to `dst`.
    ///
    /// Fails closed: an oversized payload or a NIC refusal returns an error
    /// and nothing is transmitted.
    pub fn send(
        &mut self,
        dst: MacAddress,
        ether_type: EtherType,
        payload: &[u8],
    ) -> Result<(), EthError> {
        let mut frame = [0u8; MAX_FRAME_LEN];
        let len = write_frame(&mut frame, dst, self.nic.mac(), ether_type, payload)?;
        self.nic.transmit(&frame[..len])?;
        Ok(())
    }

    /// Receive one raw frame from the NIC and parse its Ethernet II header.
    /// The payload borrows `buf`, so nothing is copied.
    pub fn receive<'a>(
        &mut self,
        buf: &'a mut [u8],
    ) -> Result<(usize, EthernetFrame<'a>), EthError> {
        let len = self.nic.receive(buf)?;
        if len > buf.len() {
            return Err(EthError::FrameTooLarge);
        }
        let frame = EthernetFrame::parse(&buf[..len])?;
        Ok((len, frame))
    }
}

/// The Ethernet II header is exactly the NIC minimum frame ([`MIN_FRAME_LEN`]),
/// and a maximum EtherType payload plus that header fills [`MAX_FRAME_LEN`].
const _: () = assert!(ETHERNET_HEADER_LEN == MIN_FRAME_LEN);
const _: () = assert!(MAX_PAYLOAD_LEN + ETHERNET_HEADER_LEN == MAX_FRAME_LEN);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{LinkState, LoopbackNic, NicError};

    const A: MacAddress = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]);
    const B: MacAddress = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x02]);

    #[test]
    fn round_trip_over_loopback_nic() {
        let mut net = EthernetEndpoint::new(LoopbackNic::new(A));
        let payload = b"hello ethernet";
        net.send(B, EtherType::IPV4, payload).expect("send");
        let mut buf = [0u8; MAX_FRAME_LEN];
        let (len, frame) = net.receive(&mut buf).expect("receive");
        assert_eq!(len, ETHERNET_HEADER_LEN + payload.len());
        assert_eq!(frame.dst(), B);
        assert_eq!(frame.src(), A, "source MAC comes from the NIC identity");
        assert_eq!(frame.ether_type(), EtherType::IPV4);
        assert_eq!(frame.payload(), payload);
        assert!(!frame.is_for(A), "unicast to another host is not for A");
        assert!(frame.is_for(B));
    }

    #[test]
    fn ethertype_is_big_endian_on_the_wire() {
        let mut out = [0u8; MAX_FRAME_LEN];
        let len = write_frame(&mut out, B, A, EtherType::ARP, &[]).unwrap();
        assert_eq!(len, ETHERNET_HEADER_LEN);
        assert_eq!(&out[12..14], &[0x08, 0x06]);
        assert_eq!(&out[0..6], B.as_bytes().as_slice());
        let frame = EthernetFrame::parse(&out[..len]).unwrap();
        assert_eq!(frame.ether_type(), EtherType::ARP);
        assert_eq!(frame.ether_type().value(), 0x0806);
        assert!(frame.payload().is_empty());
    }

    #[test]
    fn parse_rejects_short_frames_and_accepts_header_only() {
        let short = [0u8; ETHERNET_HEADER_LEN - 1];
        assert_eq!(
            EthernetFrame::parse(&short).unwrap_err(),
            EthError::FrameTooShort
        );
        let header_only = [0u8; ETHERNET_HEADER_LEN];
        let frame = EthernetFrame::parse(&header_only).unwrap();
        assert!(frame.payload().is_empty());
    }

    #[test]
    fn parse_rejects_frames_above_the_ethernet_limit() {
        let oversized = [0u8; MAX_FRAME_LEN + 1];
        assert_eq!(
            EthernetFrame::parse(&oversized).unwrap_err(),
            EthError::FrameTooLarge
        );
        let max = [0u8; MAX_FRAME_LEN];
        let frame = EthernetFrame::parse(&max).unwrap();
        assert_eq!(frame.payload().len(), MAX_PAYLOAD_LEN);
    }

    #[test]
    fn multicast_is_not_for_local_but_is_classified() {
        let multicast = MacAddress::new([0x33, 0x33, 0x00, 0x00, 0x00, 0x01]);
        let mut out = [0u8; MAX_FRAME_LEN];
        let len = write_frame(&mut out, multicast, A, EtherType::IPV6, b"ndp").unwrap();
        let frame = EthernetFrame::parse(&out[..len]).unwrap();
        assert!(!frame.is_for(A), "multicast must be an explicit opt-in");
        assert_eq!(frame.destination(A), FrameDestination::Multicast);
    }

    #[test]
    fn destination_classifies_all_four_cases() {
        let multicast = MacAddress::new([0x01, 0x00, 0x5E, 0x00, 0x00, 0x01]);
        let mut out = [0u8; MAX_FRAME_LEN];
        for (dst, expected) in [
            (A, FrameDestination::Local),
            (MacAddress::BROADCAST, FrameDestination::Broadcast),
            (multicast, FrameDestination::Multicast),
            (B, FrameDestination::Other),
        ] {
            let len = write_frame(&mut out, dst, A, EtherType::IPV4, b"x").unwrap();
            let frame = EthernetFrame::parse(&out[..len]).unwrap();
            assert_eq!(frame.destination(A), expected, "dst {dst:?}");
        }
    }

    #[test]
    fn broadcast_is_accepted_for_any_local_address() {
        let mut out = [0u8; MAX_FRAME_LEN];
        let len = write_frame(&mut out, MacAddress::BROADCAST, A, EtherType::IPV6, b"x").unwrap();
        let frame = EthernetFrame::parse(&out[..len]).unwrap();
        assert!(frame.is_for(A));
        assert!(frame.is_for(B));
    }

    #[test]
    fn oversized_payload_is_refused_without_transmitting() {
        let mut net = EthernetEndpoint::new(LoopbackNic::new(A));
        let payload = [0xAAu8; MAX_PAYLOAD_LEN + 1];
        assert_eq!(
            net.send(B, EtherType::IPV4, &payload).unwrap_err(),
            EthError::FrameTooLarge
        );
        let mut buf = [0u8; MAX_FRAME_LEN];
        assert_eq!(
            net.receive(&mut buf).unwrap_err(),
            EthError::Nic(NicError::QueueEmpty),
            "a refused frame must not reach the NIC"
        );
    }

    #[test]
    fn max_payload_fills_the_frame_exactly() {
        let mut net = EthernetEndpoint::new(LoopbackNic::new(A));
        let payload = [0x5Au8; MAX_PAYLOAD_LEN];
        net.send(B, EtherType::IPV4, &payload).unwrap();
        let mut buf = [0u8; MAX_FRAME_LEN];
        let (len, frame) = net.receive(&mut buf).unwrap();
        assert_eq!(len, MAX_FRAME_LEN);
        assert_eq!(frame.payload(), &payload[..]);
    }

    #[test]
    fn short_build_buffer_is_refused_and_left_untouched() {
        let mut out = [0xEEu8; ETHERNET_HEADER_LEN];
        let payload = [0x11u8; 4];
        assert_eq!(
            write_frame(&mut out, B, A, EtherType::IPV4, &payload).unwrap_err(),
            EthError::BufferTooSmall
        );
        assert!(
            out.iter().all(|&b| b == 0xEE),
            "a refused build must not write partial output"
        );
    }

    struct LyingNic {
        mac: MacAddress,
        reported: usize,
    }

    impl Nic for LyingNic {
        fn mac(&self) -> MacAddress {
            self.mac
        }
        fn link(&self) -> LinkState {
            LinkState::Up
        }
        fn transmit(&mut self, _frame: &[u8]) -> Result<(), NicError> {
            Ok(())
        }
        fn receive(&mut self, _buf: &mut [u8]) -> Result<usize, NicError> {
            Ok(self.reported)
        }
    }

    #[test]
    fn nic_reporting_more_than_the_buffer_is_refused_not_panicked() {
        let mut net = EthernetEndpoint::new(LyingNic {
            mac: A,
            reported: MAX_FRAME_LEN + 1,
        });
        let mut buf = [0u8; MAX_FRAME_LEN];
        assert_eq!(
            net.receive(&mut buf).unwrap_err(),
            EthError::FrameTooLarge,
            "a hostile NIC length must fail closed before slicing"
        );
        let mut short = EthernetEndpoint::new(LyingNic {
            mac: A,
            reported: 8,
        });
        assert_eq!(
            short.receive(&mut buf).unwrap_err(),
            EthError::FrameTooShort
        );
    }

    #[test]
    fn link_down_refusal_propagates_as_nic_error() {
        let mut net = EthernetEndpoint::new(LoopbackNic::with_link(A, LinkState::Down));
        assert_eq!(
            net.send(B, EtherType::IPV4, b"payload").unwrap_err(),
            EthError::Nic(NicError::LinkDown)
        );
    }
}
