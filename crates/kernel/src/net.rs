//! S16 slice 1 — network interface skeleton (host-testable, `core`-only).
//!
//! The roadmap's S16 work list opens with the NIC abstraction and its RX/TX
//! queues. This slice pins those contracts on the host before any driver
//! (hardware, interrupts, polling) can lean on them: a MAC value type, a
//! bounded FIFO frame queue, a link state, and the [`Nic`] device trait.
//!
//! Failure model (fail-closed, never panics, no mutation on refuse):
//! - `transmit` while the link is down → [`NicError::LinkDown`].
//! - A frame shorter than [`MIN_FRAME_LEN`] → [`NicError::FrameTooSmall`]; a
//!   frame longer than [`MAX_FRAME_LEN`] → [`NicError::FrameTooLarge`].
//! - A full TX/RX ring → [`NicError::QueueFull`] (queued frames untouched).
//! - `receive` with no queued frame → [`NicError::QueueEmpty`].
//! - `receive` into a buffer shorter than the head frame →
//!   [`NicError::BufferTooSmall`] (the frame stays queued).
//!
//! Deliberately out of scope this slice: hardware descriptors, DMA, PHY
//! link negotiation, interrupts, and polling. [`LoopbackNic`] is the
//! in-memory reference backend the host tests drive end-to-end; a real
//! driver implements the same [`Nic`] trait later.

/// Length of a MAC address in bytes.
pub const MAC_LEN: usize = 6;

/// Maximum Ethernet II frame length carried here (payload without FCS).
pub const MAX_FRAME_LEN: usize = 1514;

/// Minimum frame: destination + source MAC (6+6) + EtherType (2), no payload.
pub const MIN_FRAME_LEN: usize = 14;

/// Default RX ring depth.
pub const RX_QUEUE_DEPTH: usize = 16;

/// Default TX ring depth.
pub const TX_QUEUE_DEPTH: usize = 16;

/// Network-layer failure (never panics; no mutation on refuse).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NicError {
    /// The link is down, so no frame may leave the interface.
    LinkDown,
    /// Frame length is below [`MIN_FRAME_LEN`].
    FrameTooSmall,
    /// Frame length is above [`MAX_FRAME_LEN`].
    FrameTooLarge,
    /// The target ring is full.
    QueueFull,
    /// The source ring is empty.
    QueueEmpty,
    /// The caller buffer is too small for the head frame (frame kept queued).
    BufferTooSmall,
    /// A caller-supplied transport refused the transfer.
    Device,
}

/// A 6-byte Ethernet hardware address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MacAddress([u8; MAC_LEN]);

impl MacAddress {
    /// All-ones broadcast address.
    pub const BROADCAST: MacAddress = MacAddress([0xFF; MAC_LEN]);

    /// Wrap raw octets.
    #[must_use]
    pub const fn new(bytes: [u8; MAC_LEN]) -> Self {
        Self(bytes)
    }

    /// Borrow the raw octets.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; MAC_LEN] {
        &self.0
    }

    /// The I/G bit (first octet bit 0) is set — group addressing.
    #[must_use]
    pub const fn is_multicast(&self) -> bool {
        self.0[0] & 1 != 0
    }

    /// The I/G bit is clear — an individual (unicast) address.
    #[must_use]
    pub const fn is_unicast(&self) -> bool {
        !self.is_multicast()
    }

    /// Exactly [`MacAddress::BROADCAST`].
    #[must_use]
    pub const fn is_broadcast(&self) -> bool {
        self.0[0] == 0xFF
            && self.0[1] == 0xFF
            && self.0[2] == 0xFF
            && self.0[3] == 0xFF
            && self.0[4] == 0xFF
            && self.0[5] == 0xFF
    }
}

/// Physical link state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkState {
    /// Not connected; transmit refuses.
    Down,
    /// Connected; frames may be queued.
    Up,
}

/// Shared frame-length check (destination + source + EtherType minimum,
/// [`MAX_FRAME_LEN`] maximum).
pub fn validate_frame_len(len: usize) -> Result<(), NicError> {
    if len < MIN_FRAME_LEN {
        return Err(NicError::FrameTooSmall);
    }
    if len > MAX_FRAME_LEN {
        return Err(NicError::FrameTooLarge);
    }
    Ok(())
}

/// Bounded FIFO of fixed-capacity frames ([`FRAME`] bytes each, [`DEPTH`]
/// entries). Pushed frames keep their true length; no length is fabricated.
#[derive(Debug)]
pub struct FrameQueue<const FRAME: usize, const DEPTH: usize> {
    frames: [[u8; FRAME]; DEPTH],
    lens: [usize; DEPTH],
    head: usize,
    tail: usize,
    count: usize,
}

impl<const FRAME: usize, const DEPTH: usize> FrameQueue<FRAME, DEPTH> {
    /// Build an empty queue.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            frames: [[0u8; FRAME]; DEPTH],
            lens: [0usize; DEPTH],
            head: 0,
            tail: 0,
            count: 0,
        }
    }

    /// Number of queued frames.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.count
    }

    /// `true` when no frame is queued.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// `true` when the ring is full.
    #[must_use]
    pub fn is_full(&self) -> bool {
        self.count == DEPTH
    }

    /// Push a copy of `frame` at the tail. `FrameTooLarge` if it does not fit
    /// [`FRAME`] bytes; `QueueFull` if the ring is full (no mutation).
    pub fn push(&mut self, frame: &[u8]) -> Result<(), NicError> {
        if frame.len() > FRAME {
            return Err(NicError::FrameTooLarge);
        }
        if self.is_full() {
            return Err(NicError::QueueFull);
        }
        self.frames[self.tail][..frame.len()].copy_from_slice(frame);
        self.lens[self.tail] = frame.len();
        self.tail = if self.tail + 1 == DEPTH {
            0
        } else {
            self.tail + 1
        };
        self.count += 1;
        Ok(())
    }

    /// Copy the head frame into `out`, consuming it. `QueueEmpty` if nothing
    /// is queued; `BufferTooSmall` if `out` cannot hold it (frame kept).
    pub fn pop(&mut self, out: &mut [u8]) -> Result<usize, NicError> {
        if self.is_empty() {
            return Err(NicError::QueueEmpty);
        }
        let len = self.lens[self.head];
        if out.len() < len {
            return Err(NicError::BufferTooSmall);
        }
        out[..len].copy_from_slice(&self.frames[self.head][..len]);
        self.head = if self.head + 1 == DEPTH {
            0
        } else {
            self.head + 1
        };
        self.count -= 1;
        Ok(len)
    }
}

impl<const FRAME: usize, const DEPTH: usize> Default for FrameQueue<FRAME, DEPTH> {
    fn default() -> Self {
        Self::new()
    }
}

/// One network interface: identity, link state, and one-frame RX/TX verbs.
pub trait Nic {
    /// Hardware address of this interface.
    fn mac(&self) -> MacAddress;

    /// Current link state.
    fn link(&self) -> LinkState;

    /// Queue one frame for transmission (length must be within
    /// [`MIN_FRAME_LEN`]..=[`MAX_FRAME_LEN`]).
    fn transmit(&mut self, frame: &[u8]) -> Result<(), NicError>;

    /// Dequeue one received frame into `buf`, returning its length.
    fn receive(&mut self, buf: &mut [u8]) -> Result<usize, NicError>;
}

/// In-memory reference backend: a transmitted frame becomes the next
/// receivable frame (a loopback media), exercising the full [`Nic`] verb
/// shape without hardware.
#[derive(Debug)]
pub struct LoopbackNic {
    mac: MacAddress,
    link: LinkState,
    media: FrameQueue<MAX_FRAME_LEN, RX_QUEUE_DEPTH>,
}

impl LoopbackNic {
    /// Build an up-link loopback interface bound to `mac`.
    #[must_use]
    pub const fn new(mac: MacAddress) -> Self {
        Self {
            mac,
            link: LinkState::Up,
            media: FrameQueue::new(),
        }
    }

    /// Build an interface in an explicit link state.
    #[must_use]
    pub const fn with_link(mac: MacAddress, link: LinkState) -> Self {
        Self {
            mac,
            link,
            media: FrameQueue::new(),
        }
    }

    /// Set the link state (models PHY up/down).
    pub fn set_link(&mut self, link: LinkState) {
        self.link = link;
    }
}

impl Nic for LoopbackNic {
    fn mac(&self) -> MacAddress {
        self.mac
    }

    fn link(&self) -> LinkState {
        self.link
    }

    fn transmit(&mut self, frame: &[u8]) -> Result<(), NicError> {
        if self.link != LinkState::Up {
            return Err(NicError::LinkDown);
        }
        validate_frame_len(frame.len())?;
        self.media.push(frame)?;
        Ok(())
    }

    fn receive(&mut self, buf: &mut [u8]) -> Result<usize, NicError> {
        self.media.pop(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_of(len: usize, tag: u8) -> std::vec::Vec<u8> {
        let mut frame = std::vec![tag; len];
        frame[0] = 0x02;
        frame
    }

    #[test]
    fn mac_classification() {
        let unicast = MacAddress::new([0x02, 0, 0, 0, 0, 1]);
        assert!(unicast.is_unicast());
        assert!(!unicast.is_multicast());
        assert!(!unicast.is_broadcast());

        let multicast = MacAddress::new([0x01, 0x00, 0x5E, 0, 0, 1]);
        assert!(multicast.is_multicast());
        assert!(!multicast.is_unicast());

        let broadcast = MacAddress::BROADCAST;
        assert!(broadcast.is_broadcast());
        assert!(broadcast.is_multicast());
        assert!(!broadcast.is_unicast());
        assert_eq!(broadcast.as_bytes(), &[0xFF; MAC_LEN]);
    }

    #[test]
    fn frame_length_bounds_are_pinned() {
        assert_eq!(validate_frame_len(0), Err(NicError::FrameTooSmall));
        assert_eq!(
            validate_frame_len(MIN_FRAME_LEN - 1),
            Err(NicError::FrameTooSmall)
        );
        assert_eq!(validate_frame_len(MIN_FRAME_LEN), Ok(()));
        assert_eq!(validate_frame_len(MAX_FRAME_LEN), Ok(()));
        assert_eq!(
            validate_frame_len(MAX_FRAME_LEN + 1),
            Err(NicError::FrameTooLarge)
        );
    }

    #[test]
    fn loopback_roundtrip_preserves_bytes() {
        let mac = MacAddress::new([0x02, 0, 0, 0, 0, 0x42]);
        let mut nic = LoopbackNic::new(mac);
        assert_eq!(nic.mac(), mac);
        assert_eq!(nic.link(), LinkState::Up);

        let sent = frame_of(60, 0xA5);
        assert_eq!(nic.transmit(&sent), Ok(()));

        let mut buf = [0u8; 64];
        assert_eq!(nic.receive(&mut buf), Ok(sent.len()));
        assert_eq!(&buf[..sent.len()], sent.as_slice());
        assert_eq!(nic.receive(&mut buf), Err(NicError::QueueEmpty));
    }

    #[test]
    fn link_down_refuses_transmit_without_queuing() {
        let mut nic = LoopbackNic::with_link(MacAddress::BROADCAST, LinkState::Down);
        assert_eq!(nic.link(), LinkState::Down);
        assert_eq!(nic.transmit(&frame_of(64, 0x11)), Err(NicError::LinkDown));

        let mut buf = [0u8; 64];
        assert_eq!(nic.receive(&mut buf), Err(NicError::QueueEmpty));

        nic.set_link(LinkState::Up);
        assert_eq!(nic.transmit(&frame_of(64, 0x11)), Ok(()));
    }

    #[test]
    fn oversized_and_undersized_frames_are_refused() {
        let mut nic = LoopbackNic::new(MacAddress::new([0x02, 0, 0, 0, 0, 1]));
        assert_eq!(
            nic.transmit(&frame_of(MIN_FRAME_LEN - 1, 0)),
            Err(NicError::FrameTooSmall)
        );
        assert_eq!(
            nic.transmit(&frame_of(MAX_FRAME_LEN + 1, 0)),
            Err(NicError::FrameTooLarge)
        );
    }

    #[test]
    fn full_ring_refuses_and_fifo_drain_keeps_order() {
        let mut nic = LoopbackNic::new(MacAddress::new([0x02, 0, 0, 0, 0, 1]));
        for i in 0..RX_QUEUE_DEPTH {
            assert_eq!(nic.transmit(&frame_of(20, i as u8)), Ok(()));
        }
        assert_eq!(nic.transmit(&frame_of(20, 0xFF)), Err(NicError::QueueFull));

        let mut buf = [0u8; 32];
        for i in 0..RX_QUEUE_DEPTH {
            let len = nic.receive(&mut buf).expect("queued frame");
            assert_eq!(len, 20);
            assert_eq!(buf[1], i as u8, "FIFO order preserved");
        }
        assert_eq!(nic.receive(&mut buf), Err(NicError::QueueEmpty));
    }

    #[test]
    fn short_receive_buffer_does_not_consume() {
        let mut nic = LoopbackNic::new(MacAddress::new([0x02, 0, 0, 0, 0, 1]));
        let sent = frame_of(60, 0x5A);
        assert_eq!(nic.transmit(&sent), Ok(()));

        let mut small = [0u8; 10];
        assert_eq!(nic.receive(&mut small), Err(NicError::BufferTooSmall));

        let mut buf = [0u8; 64];
        assert_eq!(nic.receive(&mut buf), Ok(sent.len()));
        assert_eq!(&buf[..sent.len()], sent.as_slice());
    }

    #[test]
    fn frame_queue_reports_fit_and_depth() {
        let mut q: FrameQueue<32, 2> = FrameQueue::new();
        assert!(q.is_empty());
        assert_eq!(q.len(), 0);
        assert_eq!(q.push(&[0u8; 33]), Err(NicError::FrameTooLarge));

        assert_eq!(q.push(&[1u8; 32]), Ok(()));
        assert_eq!(q.push(&[2u8; 32]), Ok(()));
        assert!(q.is_full());
        assert_eq!(q.len(), 2);
        assert_eq!(q.push(&[3u8; 32]), Err(NicError::QueueFull));

        let mut out = [0u8; 32];
        assert_eq!(q.pop(&mut out), Ok(32));
        assert_eq!(out, [1u8; 32]);
        assert!(!q.is_full());
        assert!(!q.is_empty());
    }
}
