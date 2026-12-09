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
//! Precedence: `transmit` checks link state before frame length, so an invalid
//! frame on a down link yields [`NicError::LinkDown`] (not `FrameTooSmall`/
//! `FrameTooLarge`). Callers must bring the link up before judging length.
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
    ///
    /// Link state is checked before frame length: a down link returns
    /// [`NicError::LinkDown`] even if the frame is also invalid.
    fn transmit(&mut self, frame: &[u8]) -> Result<(), NicError>;

    /// Dequeue one received frame into `buf`, returning its length.
    ///
    /// Link-independent by contract: frames already queued on the RX ring are
    /// still deliverable while the link is down (they arrived before the drop),
    /// so `receive` does not consult [`Nic::link`]. A driver must not assume a
    /// down link flushes or hides queued frames.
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

/// Reference NIC driver over the [`Nic`] trait, modelled as two descriptor
/// rings: a TX ring the caller enqueues into and a distinct RX ring the driver
/// dequeues from. No hardware, DMA, or interrupts are wired yet — [`Self::service_tx`]
/// stands in for descriptor completion by moving finished TX frames onto the RX
/// ring, so a host test drives the whole path.
///
/// The defaults are [`TX_QUEUE_DEPTH`] and [`RX_QUEUE_DEPTH`]; tests use
/// shallower rings to reach the full/partial-service edges cheaply.
#[derive(Debug)]
pub struct RingNic<const TX_DEPTH: usize = TX_QUEUE_DEPTH, const RX_DEPTH: usize = RX_QUEUE_DEPTH> {
    mac: MacAddress,
    link: LinkState,
    tx: FrameQueue<MAX_FRAME_LEN, TX_DEPTH>,
    rx: FrameQueue<MAX_FRAME_LEN, RX_DEPTH>,
}

impl<const TX_DEPTH: usize, const RX_DEPTH: usize> RingNic<TX_DEPTH, RX_DEPTH> {
    /// Build an up-link driver bound to `mac` with empty TX/RX rings.
    #[must_use]
    pub const fn new(mac: MacAddress) -> Self {
        Self {
            mac,
            link: LinkState::Up,
            tx: FrameQueue::new(),
            rx: FrameQueue::new(),
        }
    }

    /// Build a driver in an explicit link state.
    #[must_use]
    pub const fn with_link(mac: MacAddress, link: LinkState) -> Self {
        Self {
            mac,
            link,
            tx: FrameQueue::new(),
            rx: FrameQueue::new(),
        }
    }

    /// Set the link state (models PHY up/down).
    pub fn set_link(&mut self, link: LinkState) {
        self.link = link;
    }

    /// Number of frames waiting on the TX ring for completion.
    #[must_use]
    pub const fn tx_pending(&self) -> usize {
        self.tx.len()
    }

    /// Number of completed frames waiting on the RX ring for delivery.
    #[must_use]
    pub const fn rx_ready(&self) -> usize {
        self.rx.len()
    }

    /// Stand-in for descriptor completion: move finished TX frames onto the RX
    /// ring, returning how many moved. Bounded and lossless — service stops as
    /// soon as the RX ring is full, leaving the rest queued on TX.
    pub fn service_tx(&mut self) -> usize {
        let mut moved = 0;
        let mut buf = [0u8; MAX_FRAME_LEN];
        while !self.tx.is_empty() && !self.rx.is_full() {
            let Ok(len) = self.tx.pop(&mut buf) else {
                break;
            };
            // Unreachable by invariant: the loop guard keeps `rx` non-full and
            // the popped frame is already `<= MAX_FRAME_LEN`, so the push cannot
            // fail. If a future change breaks that, the frame is lost — make it
            // loud in debug builds rather than silently dropping it.
            let pushed = self.rx.push(&buf[..len]);
            debug_assert!(
                pushed.is_ok(),
                "rx slot is guaranteed free by the !rx.is_full() guard"
            );
            if pushed.is_err() {
                break;
            }
            moved += 1;
        }
        moved
    }
}

impl<const TX_DEPTH: usize, const RX_DEPTH: usize> Nic for RingNic<TX_DEPTH, RX_DEPTH> {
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
        self.tx.push(frame)
    }

    fn receive(&mut self, buf: &mut [u8]) -> Result<usize, NicError> {
        self.rx.pop(buf)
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

    fn ring_nic(mac: MacAddress) -> RingNic<4, 4> {
        RingNic::new(mac)
    }

    #[test]
    fn ring_driver_separates_tx_and_rx_until_service() {
        let mut nic = ring_nic(MacAddress::new([0x02, 0, 0, 0, 0, 7]));
        let sent = frame_of(60, 0xC3);
        assert_eq!(nic.transmit(&sent), Ok(()));
        assert_eq!(nic.tx_pending(), 1);
        assert_eq!(nic.rx_ready(), 0);

        let mut buf = [0u8; 64];
        assert_eq!(nic.receive(&mut buf), Err(NicError::QueueEmpty));

        assert_eq!(nic.service_tx(), 1);
        assert_eq!(nic.tx_pending(), 0);
        assert_eq!(nic.rx_ready(), 1);

        assert_eq!(nic.receive(&mut buf), Ok(sent.len()));
        assert_eq!(&buf[..sent.len()], sent.as_slice());
        assert_eq!(nic.receive(&mut buf), Err(NicError::QueueEmpty));
    }

    #[test]
    fn ring_driver_fifo_roundtrip_preserves_order() {
        let mut nic = ring_nic(MacAddress::new([0x02, 0, 0, 0, 0, 8]));
        for i in 0..4u8 {
            assert_eq!(nic.transmit(&frame_of(20, i)), Ok(()));
        }
        assert_eq!(nic.service_tx(), 4);

        let mut buf = [0u8; 32];
        for i in 0..4u8 {
            let len = nic.receive(&mut buf).expect("delivered frame");
            assert_eq!(len, 20);
            assert_eq!(buf[1], i, "FIFO TX->RX order preserved");
        }
        assert_eq!(nic.receive(&mut buf), Err(NicError::QueueEmpty));
    }

    #[test]
    fn ring_driver_tx_full_refuses_without_side_effect() {
        let mut nic = ring_nic(MacAddress::new([0x02, 0, 0, 0, 0, 9]));
        for i in 0..4u8 {
            assert_eq!(nic.transmit(&frame_of(20, i)), Ok(()));
        }
        assert_eq!(nic.tx_pending(), 4);
        assert_eq!(nic.transmit(&frame_of(20, 0xFF)), Err(NicError::QueueFull));
        assert_eq!(nic.tx_pending(), 4, "refused frame not queued");
        assert_eq!(nic.rx_ready(), 0, "service not implied by transmit");
    }

    #[test]
    fn ring_driver_service_stops_when_rx_full_then_resumes() {
        let mut nic: RingNic<4, 2> = RingNic::new(MacAddress::new([0x02, 0, 0, 0, 0, 0x0A]));
        for i in 0..4u8 {
            assert_eq!(nic.transmit(&frame_of(20, i)), Ok(()));
        }

        assert_eq!(nic.service_tx(), 2, "rx ring holds only two");
        assert_eq!(nic.rx_ready(), 2);
        assert_eq!(nic.tx_pending(), 2, "remainder kept on tx, not dropped");
        assert_eq!(nic.service_tx(), 0, "no room until rx drains");

        let mut buf = [0u8; 32];
        assert_eq!(nic.receive(&mut buf), Ok(20));
        assert_eq!(buf[1], 0);
        assert_eq!(nic.service_tx(), 1, "one slot freed, one more moves");
        assert_eq!(nic.tx_pending(), 1);
    }

    #[test]
    fn ring_driver_link_down_refuses_transmit_but_drains_queue() {
        let mut nic = RingNic::<4, 4>::new(MacAddress::new([0x02, 0, 0, 0, 0, 0x0B]));
        let sent = frame_of(64, 0x44);
        assert_eq!(nic.transmit(&sent), Ok(()));
        assert_eq!(nic.service_tx(), 1);

        nic.set_link(LinkState::Down);
        assert_eq!(nic.link(), LinkState::Down);
        assert_eq!(nic.transmit(&frame_of(64, 0x55)), Err(NicError::LinkDown));

        let mut buf = [0u8; 64];
        assert_eq!(
            nic.receive(&mut buf),
            Ok(sent.len()),
            "pre-drop frame stays deliverable while link is down"
        );
    }

    #[test]
    fn ring_driver_short_buffer_keeps_frame() {
        let mut nic = ring_nic(MacAddress::new([0x02, 0, 0, 0, 0, 0x0C]));
        let sent = frame_of(60, 0x77);
        assert_eq!(nic.transmit(&sent), Ok(()));
        assert_eq!(nic.service_tx(), 1);

        let mut small = [0u8; 10];
        assert_eq!(nic.receive(&mut small), Err(NicError::BufferTooSmall));
        assert_eq!(nic.rx_ready(), 1, "short buffer must not consume");

        let mut buf = [0u8; 64];
        assert_eq!(nic.receive(&mut buf), Ok(sent.len()));
        assert_eq!(&buf[..sent.len()], sent.as_slice());
    }

    #[test]
    fn ring_driver_default_depths_match_constants() {
        // The const-generic defaults must track the exported constants; a
        // drift to a literal would otherwise pass every other test.
        let mut nic: RingNic = RingNic::new(MacAddress::new([0x02, 0, 0, 0, 0, 0x0D]));
        for i in 0..TX_QUEUE_DEPTH {
            assert_eq!(nic.transmit(&frame_of(20, i as u8)), Ok(()));
        }
        assert_eq!(nic.tx_pending(), TX_QUEUE_DEPTH);
        assert_eq!(nic.transmit(&frame_of(20, 0xFF)), Err(NicError::QueueFull));

        // Pin the default RX capacity independently: a wider TX ring can
        // enqueue more than one RX ring's worth, and service stops at exactly
        // RX_QUEUE_DEPTH.
        let mut wide_tx: RingNic<64> = RingNic::new(MacAddress::new([0x02, 0, 0, 0, 0, 0x0E]));
        for i in 0..64u8 {
            assert_eq!(wide_tx.transmit(&frame_of(20, i)), Ok(()));
        }
        assert_eq!(wide_tx.service_tx(), RX_QUEUE_DEPTH);
        assert_eq!(wide_tx.rx_ready(), RX_QUEUE_DEPTH);
        assert_eq!(wide_tx.tx_pending(), 64 - RX_QUEUE_DEPTH);
    }

    #[test]
    fn transmit_reports_link_down_before_length() {
        let mut nic = RingNic::<4, 4>::with_link(MacAddress::BROADCAST, LinkState::Down);
        assert_eq!(
            nic.transmit(&frame_of(MIN_FRAME_LEN - 1, 0)),
            Err(NicError::LinkDown)
        );
        assert_eq!(
            nic.transmit(&frame_of(MAX_FRAME_LEN + 1, 0)),
            Err(NicError::LinkDown)
        );

        nic.set_link(LinkState::Up);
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
    fn loopback_receive_ignores_link_state_by_contract() {
        let mut nic = LoopbackNic::with_link(MacAddress::BROADCAST, LinkState::Up);
        let sent = frame_of(64, 0x21);
        assert_eq!(nic.transmit(&sent), Ok(()));

        nic.set_link(LinkState::Down);
        let mut buf = [0u8; 64];
        assert_eq!(
            nic.receive(&mut buf),
            Ok(sent.len()),
            "queued frame drains even after the link drops"
        );
    }
}
