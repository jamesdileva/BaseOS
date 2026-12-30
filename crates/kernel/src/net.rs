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
//!
//! S16 slice 3a adds the hardware-facing discovery half: enumerate a PCIe
//! function advertising the network-controller base class, decode its BAR0
//! memory window, and read one status dword over that window. It reuses the
//! already-proven [`crate::nvme::Ecam`]/[`crate::nvme::Mmio`] provider rails so
//! the live path can be wired exactly like the NVMe ECAM/BAR0 slice. Still out
//! of scope: DMA, descriptor rings, interrupts, polling, and link negotiation;
//! the identity read is pure synchronous MMIO.
//!
//! S16 slice 4 adds the host-verifiable e1000 descriptor-ownership model: the
//! 16-byte legacy TX/RX descriptor layout (little-endian) plus a bounded ring
//! state machine that hands buffer ownership to the device and back. It performs
//! no DMA and touches no MMIO; the live slice drives the same calls against DMA
//! memory and the e1000 TDT/TDH/RDT/RDH registers.
//!
//! S16 slice 5a adds the host-verifiable DMA/register half: the e1000 BAR0
//! register map and `TCTL`/`RCTL`/`TIPG` values, a fail-closed [`NicRingSpec`]
//! (16-byte aligned base, 128-byte-multiple length), volatile descriptor
//! store/load with a seq-cst compiler fence *before* the `TDT`/`RDT` doorbell
//! (REVIEW #1311 risks 1-2), and the ordered `IMC`/`TIPG`/ring/`RCTL`/`TCTL`
//! bring-up. It still touches no live MMIO; the live slice binds `MmioWrite`
//! to the identity-proven BAR0 window and drives one real TX/RX pair.
//!
//! S16 slice 5b closes the pre-live review gaps on the host: raise and *verify*
//! the link (`CTRL.SLU` then `STATUS.LU`, failing closed) before any ring is
//! armed or the transmitter enabled (REVIEW #1313 F2), program receive-address
//! slot 0 (`RAL0`/`RAH0` + `RAH.AV`) so the NIC's own unicast address is
//! admitted by the RX filter instead of relying on broadcast-only `RCTL.BAM`
//! (REVIEW #1313 F1), and pin the fence's x86-TSO/coherent-DMA assumption in
//! the code (REVIEW #1313 F3). Still no live MMIO.
//!
//! S16 slice 5c closes the remaining pre-live findings: a refused `STATUS` read
//! now reports `ReadRefused` instead of being folded into `LinkDown` (REVIEW
//! #1315 F7), the link wait is bounded in wall-clock nanoseconds against a
//! caller-supplied monotonic clock rather than a read count that drains in
//! milliseconds (REVIEW #1315 F8), and a mid-sequence bring-up failure resets
//! the device (`CTRL.RST` + bounded self-clear) so a retry never runs against
//! armed rings or a half-enabled device (REVIEW #1315 F4). Still no live MMIO.
//!
//! S16 slice 5k fixes the loopback mechanism before the live caller ships: the
//! one-shot probe now enters *PHY* loopback by writing `BMCR.LOOPBACK` over
//! `MDIC`, because QEMU's legacy e1000 (82540EM) ignores `RCTL.LBM` (REVIEW
//! #1333 F1). The `MDIC` transaction is bounded and fails closed. The probe
//! frame must be broadcast-addressed ([`LOOPBACK_FRAME_DST`]) since `RAL0`/
//! `RAH0` sit outside the mapped BAR window (REVIEW #1333 F2).

use baseos_boot_info::{write_str, write_u64_dec, write_u64_hex};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};

use crate::cpu::IrqGuard;
use crate::nvme::{
    pci_vendor_id, Bdf, Ecam, Mmio, MmioWrite, PCI_BAR0_OFFSET, PCI_BAR_FLAG_MASK,
    PCI_BAR_IO_SPACE, PCI_BAR_TYPE_64, PCI_BAR_TYPE_MASK, PCI_CLASS_OFFSET, PCI_NO_VENDOR,
    PCI_VENDOR_ID_MASK, PCI_VENDOR_OFFSET,
};
use crate::page_table::IdentityWindow;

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
    ///
    /// Length invariant: a conforming driver returns `len <= buf.len()` (the
    /// reference backends copy into `buf` and return the copied count).
    /// [`crate::eth::EthernetEndpoint::receive`] re-checks this fail-closed and
    /// refuses a larger report instead of panicking on a slice.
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

/// PCI base class for network controllers (class code `0x02`).
pub const PCI_CLASS_NETWORK: u32 = 0x02;

/// Vendor id of the QEMU `e1000` (82540EM) NIC the live QEMU gate targets.
pub const NIC_E1000_VENDOR_ID: u16 = 0x8086;

/// Device id of the QEMU `e1000` (82540EM) NIC the live QEMU gate targets.
pub const NIC_E1000_DEVICE_ID: u16 = 0x100e;

/// BAR-relative offset of the status dword read as the identity witness.
///
/// This slice reads one dword over the mapped window purely to prove the MMIO
/// mapping is live and readable; it does not program the device. The value is
/// reported verbatim (QEMU's e1000 keeps its STATUS register here), so a wrong
/// or unmapped BAR0 fails closed instead of claiming an identity it never read.
pub const NIC_STATUS_REG_OFFSET: u32 = 0x0008;

/// One PCIe function located as a network controller, with the config-space
/// identity and the decoded BAR0 MMIO base.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NicFunction {
    /// Bus/device/function address the identity was read from.
    pub bdf: Bdf,
    /// Base of the memory-mapped register window (BAR0, flags masked).
    pub bar0: u64,
    /// 16-bit vendor id from the config dword.
    pub vendor_id: u16,
    /// 16-bit device id from the high half of the config dword.
    pub device_id: u16,
    /// Raw class-code dword (base class in bits 31:24).
    pub class: u32,
}

impl NicFunction {
    /// `true` when this function is the pinned QEMU `e1000` (82540EM).
    ///
    /// A readable status dword only proves MMIO works, not device identity, so
    /// the live QEMU gate requires this exact vendor/device pair (REVIEW #1300
    /// risk 2: never let status alone satisfy `NIC-HW ok=1`).
    #[must_use]
    pub const fn is_e1000(&self) -> bool {
        self.vendor_id == NIC_E1000_VENDOR_ID && self.device_id == NIC_E1000_DEVICE_ID
    }
}

/// PCI config-space dword containing Interrupt Line (byte 0) + Interrupt Pin
/// (byte 1), the routed IRQ line firmware/OS programs for a PCI function.
pub const PCI_INTERRUPT_LINE_OFFSET: u16 = 0x3C;

/// Extract the routed IRQ line byte from a [`PCI_INTERRUPT_LINE_OFFSET`] dword.
///
/// Only the low byte is the line; the pin sits in byte 1 and must never bleed
/// into the line index (S16 #135: a pin of 1 with line 11 must be line 11, not
/// 0x10B folded onto a bogus vector).
#[must_use]
pub const fn pci_interrupt_line(dword: u32) -> u8 {
    dword as u8
}

/// Extract the Interrupt Pin byte from a [`PCI_INTERRUPT_LINE_OFFSET`] dword.
///
/// Pin 0 means the function routes no interrupt; the live NIC-IRQ witness
/// refuses it fail-closed rather than treating the line byte as usable.
#[must_use]
pub const fn pci_interrupt_pin(dword: u32) -> u8 {
    (dword >> 8) as u8
}

/// Read the routed IRQ line byte for a located NIC function from PCI config.
///
/// Fails closed with [`NicDiscoveryError::EcamUnreadable`] when the config
/// dword cannot be read; the caller decides whether an unrouted line (>= 16)
/// is legal. No device state is written.
pub fn read_nic_interrupt_line<E: Ecam>(ecam: &E, bdf: Bdf) -> Result<u8, NicDiscoveryError> {
    let dword = ecam
        .read_u32(bdf, PCI_INTERRUPT_LINE_OFFSET)
        .ok_or(NicDiscoveryError::EcamUnreadable)?;
    Ok(pci_interrupt_line(dword))
}

/// Identity plus one MMIO status dword read from a located network function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NicIdentity {
    /// The located function and its config identity.
    pub function: NicFunction,
    /// Status dword read over the BAR0 window.
    pub status: u32,
}

/// Fail-closed NIC discovery/identity failure (never panics; no device state is
/// written on any path).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NicDiscoveryError {
    /// No function on the (sparse) bus advertised the network-controller class.
    NoController,
    /// A matching function's config dword could not be read.
    EcamUnreadable,
    /// BAR0 is zero, I/O-space, or a reserved BAR type (not a 32/64-bit MMIO
    /// window this driver can map).
    BadBar,
    /// A network function was found, but its vendor/device identity is not the
    /// `e1000` the live QEMU gate pins (a readable status is not identity).
    UnexpectedId,
    /// The status dword could not be read over the mapped window.
    UnreadableStatus,
}

impl NicDiscoveryError {
    /// Stable fail-closed reason token for the `NIC-HW ok=0 reason=<token>` witness.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::NoController => "no-controller",
            Self::EcamUnreadable => "ecam-unreadable",
            Self::BadBar => "bad-bar",
            Self::UnexpectedId => "unexpected-id",
            Self::UnreadableStatus => "status-unreadable",
        }
    }
}

/// Find the first function advertising the network-controller base class.
///
/// Scans buses/devices/functions in ascending order. A config dword the ECAM
/// backend cannot read is treated as "no function here" (enumeration is
/// sparse); a matching function whose BAR0 is missing or malformed fails closed
/// with [`NicDiscoveryError::EcamUnreadable`] / [`NicDiscoveryError::BadBar`].
pub fn find_nic<E: Ecam>(ecam: &E) -> Result<NicFunction, NicDiscoveryError> {
    for bus in 0..=255u8 {
        for device in 0..32u8 {
            for function in 0..8u8 {
                let bdf = Bdf::new(bus, device, function);
                let Some(vendor) = ecam.read_u32(bdf, PCI_VENDOR_OFFSET) else {
                    continue;
                };
                if pci_vendor_id(vendor) == PCI_NO_VENDOR {
                    continue;
                }
                let Some(class) = ecam.read_u32(bdf, PCI_CLASS_OFFSET) else {
                    continue;
                };
                if (class >> 24) & 0xFF != PCI_CLASS_NETWORK {
                    continue;
                }
                return read_nic_function(ecam, bdf, vendor, class);
            }
        }
    }
    Err(NicDiscoveryError::NoController)
}

/// Decode BAR0 for an already-classified function. A 64-bit memory BAR reads
/// the upper address dword; a 32-bit memory BAR uses only the low dword; I/O or
/// reserved types fail closed (the driver maps MMIO only).
fn read_nic_function<E: Ecam>(
    ecam: &E,
    bdf: Bdf,
    vendor: u32,
    class: u32,
) -> Result<NicFunction, NicDiscoveryError> {
    let bar0_low = u64::from(
        ecam.read_u32(bdf, PCI_BAR0_OFFSET)
            .ok_or(NicDiscoveryError::EcamUnreadable)?,
    );
    if bar0_low & PCI_BAR_IO_SPACE != 0 {
        return Err(NicDiscoveryError::BadBar);
    }
    let bar0 = if bar0_low & PCI_BAR_TYPE_MASK == PCI_BAR_TYPE_64 {
        let high = u64::from(
            ecam.read_u32(bdf, PCI_BAR0_OFFSET + 4)
                .ok_or(NicDiscoveryError::EcamUnreadable)?,
        );
        (high << 32) | (bar0_low & !PCI_BAR_FLAG_MASK)
    } else if bar0_low & PCI_BAR_TYPE_MASK == 0 {
        bar0_low & !PCI_BAR_FLAG_MASK
    } else {
        return Err(NicDiscoveryError::BadBar);
    };
    if bar0 == 0 {
        return Err(NicDiscoveryError::BadBar);
    }
    Ok(NicFunction {
        bdf,
        bar0,
        vendor_id: (vendor & PCI_VENDOR_ID_MASK) as u16,
        device_id: (vendor >> 16) as u16,
        class,
    })
}

/// Read the status dword over a located function's BAR0 MMIO window.
///
/// The caller must have proven the window is identity-mapped (the live path
/// mints an [`crate::page_table::IdentityWindow`] exactly like the NVMe BAR0
/// slice). A failed read is [`NicDiscoveryError::UnreadableStatus`], never a
/// fabricated value.
pub fn read_nic_identity<M: Mmio>(
    function: NicFunction,
    mmio: &M,
) -> Result<NicIdentity, NicDiscoveryError> {
    let status = mmio
        .read_u32(NIC_STATUS_REG_OFFSET)
        .ok_or(NicDiscoveryError::UnreadableStatus)?;
    Ok(NicIdentity { function, status })
}

/// Emit `NIC-HW ok=<0|1> ...` for the live discovery/identity slice.
///
/// Success pins `bdf`, `bar0`, `vid`, `did`, the raw `class` dword, and the
/// status dword read over the window. A failure prints a stable
/// `NIC-HW ok=0 reason=<token>`. The QEMU gate additionally pins
/// `vid=0x8086 did=0x100e`, so a readable status alone cannot pass.
pub fn write_nic_line<E>(
    result: Result<NicIdentity, NicDiscoveryError>,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    match result {
        Ok(nic) => {
            write_str(emit, "NIC-HW ok=1 bdf=")?;
            write_u64_dec(emit, u64::from(nic.function.bdf.raw()))?;
            write_str(emit, " bar0=")?;
            write_u64_hex(emit, nic.function.bar0)?;
            write_str(emit, " vid=")?;
            write_u64_hex(emit, u64::from(nic.function.vendor_id))?;
            write_str(emit, " did=")?;
            write_u64_hex(emit, u64::from(nic.function.device_id))?;
            write_str(emit, " class=")?;
            write_u64_hex(emit, u64::from(nic.function.class))?;
            write_str(emit, " status=")?;
            write_u64_hex(emit, u64::from(nic.status))?;
            write_str(emit, "\n")
        }
        Err(err) => {
            write_str(emit, "NIC-HW ok=0 reason=")?;
            write_str(emit, err.token())?;
            write_str(emit, "\n")
        }
    }
}

/// Size of one legacy e1000 transmit/receive descriptor in bytes.
pub const E1000_DESCRIPTOR_LEN: usize = 16;

/// TX descriptor command: end of packet.
pub const TX_DESC_CMD_EOP: u8 = 0x01;

/// TX descriptor command: insert the Ethernet frame check sequence.
pub const TX_DESC_CMD_IFCS: u8 = 0x02;

/// TX descriptor command: report status (device sets DD when done).
pub const TX_DESC_CMD_RS: u8 = 0x08;

/// TX descriptor status: descriptor done (device has consumed the buffer).
pub const TX_DESC_STATUS_DD: u8 = 0x01;

/// RX descriptor status: descriptor done (device has filled the buffer).
pub const RX_DESC_STATUS_DD: u8 = 0x01;

/// RX descriptor status: end of packet.
pub const RX_DESC_STATUS_EOP: u8 = 0x02;

/// One legacy e1000 16-byte **transmit** descriptor, decoded from its on-ring
/// byte layout.
///
/// The device reads and writes this structure directly over DMA, so the bytes
/// are fixed: `buffer_addr` (8, little-endian), `length` (2), `cso` (1), `cmd`
/// (1), `status` (1), `css` (1), `special` (2). The ring ownership protocol
/// rides on `status`: a cleared [`TX_DESC_STATUS_DD`] means the device owns the
/// buffer; the device sets it to hand ownership back.
///
/// This is a *distinct type* from [`RxDescriptor`] on purpose. The two legacy
/// descriptors share only `buffer_addr`/`length`/`status`/`special`; past
/// `length` they diverge (TX offset 10=`cso`, 11=`cmd`, 13=`css`; RX offset
/// 10..12=`checksum`, 13=`errors`). Keeping them separate makes it impossible
/// to mis-map a TX command byte onto an RX checksum word.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TxDescriptor {
    /// DMA address of the frame buffer.
    pub buffer_addr: u64,
    /// Frame length in bytes.
    pub length: u16,
    /// Checksum offset (unused here).
    pub cso: u8,
    /// Command bits.
    pub cmd: u8,
    /// Status bits (device-written ownership/completion).
    pub status: u8,
    /// Checksum start (unused here).
    pub css: u8,
    /// Device-specific control (unused here).
    pub special: u16,
}

impl TxDescriptor {
    /// An all-zero descriptor (device-owned, no buffer/length).
    pub const ZERO: Self = Self {
        buffer_addr: 0,
        length: 0,
        cso: 0,
        cmd: 0,
        status: 0,
        css: 0,
        special: 0,
    };

    /// Serialize to the exact 16-byte little-endian transmit layout.
    #[must_use]
    pub fn to_bytes(self) -> [u8; E1000_DESCRIPTOR_LEN] {
        let mut out = [0u8; E1000_DESCRIPTOR_LEN];
        out[0..8].copy_from_slice(&self.buffer_addr.to_le_bytes());
        out[8..10].copy_from_slice(&self.length.to_le_bytes());
        out[10] = self.cso;
        out[11] = self.cmd;
        out[12] = self.status;
        out[13] = self.css;
        out[14..16].copy_from_slice(&self.special.to_le_bytes());
        out
    }

    /// Decode a descriptor from its 16-byte little-endian transmit layout.
    #[must_use]
    pub fn from_bytes(bytes: &[u8; E1000_DESCRIPTOR_LEN]) -> Self {
        let mut addr = [0u8; 8];
        addr.copy_from_slice(&bytes[0..8]);
        let mut length = [0u8; 2];
        length.copy_from_slice(&bytes[8..10]);
        let mut special = [0u8; 2];
        special.copy_from_slice(&bytes[14..16]);
        Self {
            buffer_addr: u64::from_le_bytes(addr),
            length: u16::from_le_bytes(length),
            cso: bytes[10],
            cmd: bytes[11],
            status: bytes[12],
            css: bytes[13],
            special: u16::from_le_bytes(special),
        }
    }
}

/// One legacy e1000 16-byte **receive** descriptor, decoded from its on-ring
/// byte layout.
///
/// The device writes this structure directly over DMA. The fixed layout is
/// `buffer_addr` (8, little-endian), `length` (2, offset 8..10), `checksum`
/// (2, offset 10..12), `status` (1, offset 12), `errors` (1, offset 13),
/// `special` (2, offset 14..16). The device sets [`RX_DESC_STATUS_DD`] (and
/// usually [`RX_DESC_STATUS_EOP`]) in `status` to hand a filled buffer back.
/// See [`TxDescriptor`] for why RX and TX are separate types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RxDescriptor {
    /// DMA address of the frame buffer.
    pub buffer_addr: u64,
    /// Frame length in bytes (device-written).
    pub length: u16,
    /// Fragment checksum (device-written, unused here).
    pub checksum: u16,
    /// Status bits (device-written ownership/completion).
    pub status: u8,
    /// Error bits (device-written, unused here).
    pub errors: u8,
    /// Device-specific control (device-written, unused here).
    pub special: u16,
}

impl RxDescriptor {
    /// An all-zero descriptor (device-owned, no buffer/length).
    pub const ZERO: Self = Self {
        buffer_addr: 0,
        length: 0,
        checksum: 0,
        status: 0,
        errors: 0,
        special: 0,
    };

    /// Serialize to the exact 16-byte little-endian receive layout.
    #[must_use]
    pub fn to_bytes(self) -> [u8; E1000_DESCRIPTOR_LEN] {
        let mut out = [0u8; E1000_DESCRIPTOR_LEN];
        out[0..8].copy_from_slice(&self.buffer_addr.to_le_bytes());
        out[8..10].copy_from_slice(&self.length.to_le_bytes());
        out[10..12].copy_from_slice(&self.checksum.to_le_bytes());
        out[12] = self.status;
        out[13] = self.errors;
        out[14..16].copy_from_slice(&self.special.to_le_bytes());
        out
    }

    /// Decode a descriptor from its 16-byte little-endian receive layout.
    #[must_use]
    pub fn from_bytes(bytes: &[u8; E1000_DESCRIPTOR_LEN]) -> Self {
        let mut addr = [0u8; 8];
        addr.copy_from_slice(&bytes[0..8]);
        let mut length = [0u8; 2];
        length.copy_from_slice(&bytes[8..10]);
        let mut checksum = [0u8; 2];
        checksum.copy_from_slice(&bytes[10..12]);
        let mut special = [0u8; 2];
        special.copy_from_slice(&bytes[14..16]);
        Self {
            buffer_addr: u64::from_le_bytes(addr),
            length: u16::from_le_bytes(length),
            checksum: u16::from_le_bytes(checksum),
            status: bytes[12],
            errors: bytes[13],
            special: u16::from_le_bytes(special),
        }
    }
}

/// Bounded TX descriptor ring modelling the driver→device→driver ownership
/// handoff for the legacy e1000 transmit path (host-only; no MMIO/DMA).
///
/// `post` fills the next slot and clears [`TX_DESC_STATUS_DD`] so the device
/// owns the frame; `complete` models the device setting DD; `reclaim` gives a
/// completed buffer back to the driver in FIFO order and re-arms the slot. A
/// full ring refuses [`NicError::QueueFull`] without touching any descriptor.
#[derive(Debug, Clone)]
pub struct TxDescriptorRing<const DEPTH: usize> {
    descriptors: [TxDescriptor; DEPTH],
    head: usize,
    tail: usize,
    outstanding: usize,
}

impl<const DEPTH: usize> TxDescriptorRing<DEPTH> {
    /// Build an empty ring; every slot starts device-owned and zeroed.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            descriptors: [TxDescriptor::ZERO; DEPTH],
            head: 0,
            tail: 0,
            outstanding: 0,
        }
    }

    /// Ring capacity in descriptors.
    #[must_use]
    pub const fn capacity(&self) -> usize {
        DEPTH
    }

    /// Descriptors currently owned by the device (posted, not yet reclaimed).
    #[must_use]
    pub const fn outstanding(&self) -> usize {
        self.outstanding
    }

    /// `true` when every slot is posted and awaiting completion.
    #[must_use]
    pub const fn is_full(&self) -> bool {
        self.outstanding == DEPTH
    }

    /// Inspect a slot without transferring ownership.
    #[must_use]
    pub fn descriptor(&self, slot: usize) -> Option<TxDescriptor> {
        self.descriptors.get(slot).copied()
    }

    /// Post `length` bytes at `buffer_addr` to the next slot and hand ownership
    /// to the device. Refuses a full ring without side effects.
    pub fn post(&mut self, buffer_addr: u64, length: u16) -> Result<usize, NicError> {
        if self.outstanding == DEPTH {
            return Err(NicError::QueueFull);
        }
        let slot = self.head;
        self.descriptors[slot] = TxDescriptor {
            buffer_addr,
            length,
            cso: 0,
            cmd: TX_DESC_CMD_EOP | TX_DESC_CMD_IFCS | TX_DESC_CMD_RS,
            status: 0,
            css: 0,
            special: 0,
        };
        self.head = (self.head + 1) % DEPTH;
        self.outstanding += 1;
        Ok(slot)
    }

    /// Model the device completing `slot` by setting [`TX_DESC_STATUS_DD`].
    /// Only an outstanding, not-yet-completed slot may be completed.
    pub fn complete(&mut self, slot: usize) -> Result<(), NicError> {
        let Some(descriptor) = self.descriptors.get_mut(slot) else {
            return Err(NicError::Device);
        };
        if descriptor.cmd == 0 || descriptor.status & TX_DESC_STATUS_DD != 0 {
            return Err(NicError::Device);
        }
        descriptor.status |= TX_DESC_STATUS_DD;
        Ok(())
    }

    /// Reclaim the oldest completed buffer, returning `(buffer_addr, length)`
    /// and re-arming its slot to device-owned. Returns `None` while the oldest
    /// posted descriptor is still device-owned or the ring is empty.
    pub fn reclaim(&mut self) -> Option<(u64, u16)> {
        if self.outstanding == 0 {
            return None;
        }
        let descriptor = self.descriptors[self.tail];
        if descriptor.status & TX_DESC_STATUS_DD == 0 {
            return None;
        }
        let finished = (descriptor.buffer_addr, descriptor.length);
        self.descriptors[self.tail] = TxDescriptor::ZERO;
        self.tail = (self.tail + 1) % DEPTH;
        self.outstanding -= 1;
        Some(finished)
    }
}

impl<const DEPTH: usize> Default for TxDescriptorRing<DEPTH> {
    fn default() -> Self {
        Self::new()
    }
}

/// Bounded RX descriptor ring modelling the driver→device→driver ownership
/// handoff for the legacy e1000 receive path (host-only; no MMIO/DMA).
///
/// The driver arms each slot with an empty buffer (device-owned); `device_fill`
/// models the device writing a frame and setting DD|EOP; `take` returns the
/// buffer to the driver and re-arms the slot (keeping its address) for reuse.
#[derive(Debug, Clone)]
pub struct RxDescriptorRing<const DEPTH: usize> {
    descriptors: [RxDescriptor; DEPTH],
    head: usize,
    tail: usize,
    ready: usize,
}

impl<const DEPTH: usize> RxDescriptorRing<DEPTH> {
    /// Build a ring with `buffers` armed as empty, device-owned slots.
    #[must_use]
    pub fn new(buffers: [u64; DEPTH]) -> Self {
        let mut descriptors = [RxDescriptor::ZERO; DEPTH];
        for (index, buffer_addr) in buffers.into_iter().enumerate() {
            descriptors[index].buffer_addr = buffer_addr;
        }
        Self {
            descriptors,
            head: 0,
            tail: 0,
            ready: 0,
        }
    }

    /// Ring capacity in descriptors.
    #[must_use]
    pub const fn capacity(&self) -> usize {
        DEPTH
    }

    /// Descriptors holding a frame the driver has not yet taken.
    #[must_use]
    pub const fn ready(&self) -> usize {
        self.ready
    }

    /// Inspect a slot without transferring ownership.
    #[must_use]
    pub fn descriptor(&self, slot: usize) -> Option<RxDescriptor> {
        self.descriptors.get(slot).copied()
    }

    /// Model the device filling the next device-owned slot with a `length`-byte
    /// frame and setting DD|EOP. Refuses a full ring without side effects.
    pub fn device_fill(&mut self, length: u16) -> Result<usize, NicError> {
        if self.ready == DEPTH {
            return Err(NicError::QueueFull);
        }
        let slot = self.head;
        let descriptor = &mut self.descriptors[slot];
        descriptor.length = length;
        descriptor.status = RX_DESC_STATUS_DD | RX_DESC_STATUS_EOP;
        self.head = (self.head + 1) % DEPTH;
        self.ready += 1;
        Ok(slot)
    }

    /// Take the oldest ready buffer, returning `(buffer_addr, length)` and
    /// re-arming its slot (address kept, status cleared) for the device.
    /// Returns `None` when no completed frame is waiting.
    pub fn take(&mut self) -> Option<(u64, u16)> {
        if self.ready == 0 {
            return None;
        }
        let descriptor = self.descriptors[self.tail];
        if descriptor.status & RX_DESC_STATUS_DD == 0 {
            return None;
        }
        let received = (descriptor.buffer_addr, descriptor.length);
        self.descriptors[self.tail].length = 0;
        self.descriptors[self.tail].checksum = 0;
        self.descriptors[self.tail].status = 0;
        self.descriptors[self.tail].errors = 0;
        self.tail = (self.tail + 1) % DEPTH;
        self.ready -= 1;
        Some(received)
    }
}

/// BAR0-relative offset of the e1000 device-control register (`CTRL`).
pub const E1000_REG_CTRL: u32 = 0x0000;

/// BAR0-relative offset of the e1000 device-status register (`STATUS`).
pub const E1000_REG_STATUS: u32 = 0x0008;

/// BAR0-relative offset of the e1000 interrupt-cause-read register (`ICR`).
/// A read returns the pending cause bits and clears them (the ISR claim step).
pub const E1000_REG_ICR: u32 = 0x00C0;

/// BAR0-relative offset of the e1000 interrupt-mask-set register (`IMS`).
pub const E1000_REG_IMS: u32 = 0x00D0;

/// BAR0-relative offset of the e1000 interrupt-mask-clear register (`IMC`).
pub const E1000_REG_IMC: u32 = 0x00D8;

/// `ICR.RXDMT0` (bit 4): the RX descriptor ring hit its minimum threshold.
pub const E1000_ICR_RXDMT0: u32 = 1 << 4;

/// `ICR.RXO` (bit 6): the receiver overran a descriptor.
pub const E1000_ICR_RXO: u32 = 1 << 6;

/// `ICR.RXT0` (bit 7): the receiver timer fired after a frame arrived.
pub const E1000_ICR_RXT0: u32 = 1 << 7;

/// Interrupt cause bits that mean at least one RX completion needs service.
pub const E1000_ICR_RX_MASK: u32 = E1000_ICR_RXT0 | E1000_ICR_RXDMT0 | E1000_ICR_RXO;

/// Interrupt mask the driver sets (`IMS`) to request RX interrupts.
pub const E1000_IMS_RX: u32 = E1000_ICR_RX_MASK;

/// BAR0-relative offset of the e1000 MDI control register (`MDIC`), used to
/// read/write the PHY registers.
pub const E1000_REG_MDIC: u32 = 0x0020;

/// BAR0-relative offset of the e1000 receive-control register (`RCTL`).
pub const E1000_REG_RCTL: u32 = 0x0100;

/// BAR0-relative offset of the e1000 receive-address low register for slot 0
/// (`RAL0`, low 32 bits of one admitted MAC).
pub const E1000_REG_RAL0: u32 = 0x5400;

/// BAR0-relative offset of the e1000 receive-address high register for slot 0
/// (`RAH0`, upper 16 MAC bits plus [`E1000_RAH_AV`]).
pub const E1000_REG_RAH0: u32 = 0x5404;

/// BAR0-relative offset of the e1000 transmit-control register (`TCTL`).
pub const E1000_REG_TCTL: u32 = 0x0400;

/// BAR0-relative offset of the e1000 transmit-inter-packet-gap register (`TIPG`).
pub const E1000_REG_TIPG: u32 = 0x0410;

/// BAR0-relative offset of the e1000 RX descriptor-ring base low dword.
pub const E1000_REG_RDBAL: u32 = 0x2800;

/// BAR0-relative offset of the e1000 RX descriptor-ring base high dword.
pub const E1000_REG_RDBAH: u32 = 0x2804;

/// BAR0-relative offset of the e1000 RX descriptor-ring length register.
pub const E1000_REG_RDLEN: u32 = 0x2808;

/// BAR0-relative offset of the e1000 RX descriptor-ring head register.
pub const E1000_REG_RDH: u32 = 0x2810;

/// BAR0-relative offset of the e1000 RX descriptor-ring tail register.
pub const E1000_REG_RDT: u32 = 0x2818;

/// BAR0-relative offset of the e1000 TX descriptor-ring base low dword.
pub const E1000_REG_TDBAL: u32 = 0x3800;

/// BAR0-relative offset of the e1000 TX descriptor-ring base high dword.
pub const E1000_REG_TDBAH: u32 = 0x3804;

/// BAR0-relative offset of the e1000 TX descriptor-ring length register.
pub const E1000_REG_TDLEN: u32 = 0x3808;

/// BAR0-relative offset of the e1000 TX descriptor-ring head register.
pub const E1000_REG_TDH: u32 = 0x3810;

/// BAR0-relative offset of the e1000 TX descriptor-ring tail register.
pub const E1000_REG_TDT: u32 = 0x3818;

/// `CTRL.SLU`: set link up (drives PHY autonegotiation on the 82540EM).
pub const E1000_CTRL_SLU: u32 = 1 << 6;

/// `CTRL.RST`: device reset (self-clearing).
pub const E1000_CTRL_RST: u32 = 1 << 26;

/// `STATUS.LU`: the link is up (autonegotiation complete).
pub const E1000_STATUS_LU: u32 = 1 << 1;

/// `RCTL.EN`: receive enable.
pub const E1000_RCTL_EN: u32 = 1 << 1;

/// `RCTL.BAM`: accept broadcast frames (without it broadcasts are dropped).
pub const E1000_RCTL_BAM: u32 = 1 << 15;

/// `RAH.AV`: this receive-address slot is valid — the NIC admits frames whose
/// destination matches `RAL0`/`RAH0`.
pub const E1000_RAH_AV: u32 = 1 << 31;

/// `TCTL.EN`: transmit enable.
pub const E1000_TCTL_EN: u32 = 1 << 1;

/// `TCTL.PSP`: pad short packets to the 64-byte Ethernet minimum.
pub const E1000_TCTL_PSP: u32 = 1 << 3;

/// `TCTL.CT`: collision threshold (0x0F in bits 4..12).
pub const E1000_TCTL_CT: u32 = 0x0F << 4;

/// `TCTL.COLD`: collision distance (0x40 in bits 12..22).
pub const E1000_TCTL_COLD: u32 = 0x40 << 12;

/// Default `TIPG` (IPGT=10, IPGR1=8, IPGR2=6), the value the 82540EM expects.
pub const E1000_TIPG_DEFAULT: u32 = 0x0060_200A;

/// `TCTL` value the driver programs: enable, pad short packets, default
/// collision threshold/distance.
pub const E1000_TCTL_VALUE: u32 = E1000_TCTL_EN | E1000_TCTL_PSP | E1000_TCTL_CT | E1000_TCTL_COLD;

/// `RCTL` value the driver programs: enable plus broadcast accept.
pub const E1000_RCTL_VALUE: u32 = E1000_RCTL_EN | E1000_RCTL_BAM;

/// `MDIC.OP` = `01` (MDI write).
pub const E1000_MDIC_OP_WRITE: u32 = 1 << 26;

/// `MDIC.OP` = `10` (MDI read), used by the wire-loss probe to read `BMCR`
/// back and prove PHY loopback is NOT enabled (`loop=0`).
pub const E1000_MDIC_OP_READ: u32 = 2 << 26;

/// `MDIC.R`: the previous MDI transaction completed; self-clears on read.
pub const E1000_MDIC_READY: u32 = 1 << 28;

/// `MDIC.E`: the previous MDI transaction failed (no PHY acknowledged).
pub const E1000_MDIC_ERROR: u32 = 1 << 30;

/// MDI PHY address of the 82540EM transceiver.
pub const E1000_PHY_ADDR: u32 = 1;

/// MII register 0: the basic mode control register (`BMCR`).
pub const E1000_MII_BMCR: u32 = 0;

/// `BMCR.LOOPBACK`: drive the PHY into internal loopback. This is the loopback
/// mode QEMU's legacy `e1000` (82540EM, did `0x100e`) actually honors, unlike
/// `RCTL.LBM` (REVIEW #1333 F1).
pub const E1000_MII_BMCR_LOOPBACK: u32 = 1 << 14;

/// Bounded `MDIC.R` polls before a stalled MDI transaction fails closed.
pub const NIC_MDIC_POLL_LIMIT: u32 = 10_000;

/// Required alignment of a descriptor-ring base (`TDBAL`/`RDBAL`).
pub const E1000_RING_ALIGN: u64 = 16;

/// A descriptor-ring length must be a non-zero multiple of this many bytes.
pub const E1000_RING_LEN_MULTIPLE: u64 = 128;

/// Upper bound on a descriptor-ring length accepted here (82540EM limit).
pub const E1000_MAX_RING_BYTES: u64 = 0x1_0000;

/// A fully validated legacy e1000 descriptor-ring geometry.
///
/// Construction is the fail-closed gate the reviewer requires (REVIEW #1311
/// risk 2): a ring base must be [`E1000_RING_ALIGN`]-byte aligned, and its
/// length a non-zero multiple of [`E1000_RING_LEN_MULTIPLE`] no larger than
/// [`E1000_MAX_RING_BYTES`]. Programming helpers accept only this type, so an
/// unvalidated base/length can never reach `TDBAL`/`RDBAL`/`TDLEN`/`RDLEN`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NicRingSpec {
    base: u64,
    len: u64,
}

impl NicRingSpec {
    /// Validate and wrap a ring base/length pair.
    ///
    /// Crate-internal on purpose (REVIEW #1321 residual): code outside this
    /// module must mint a spec from real backing memory with
    /// [`Self::from_buffer`], so a live caller cannot hand-supply a `(base, len)`
    /// pair that describes memory it does not own.
    pub(crate) fn new(base: u64, len: u64) -> Result<Self, NicBringupError> {
        if base == 0 || !base.is_multiple_of(E1000_RING_ALIGN) {
            return Err(NicBringupError::BadRingBase);
        }
        if len == 0 || !len.is_multiple_of(E1000_RING_LEN_MULTIPLE) || len > E1000_MAX_RING_BYTES {
            return Err(NicBringupError::BadRingLength);
        }
        Ok(Self { base, len })
    }

    /// Mint a spec from the actual backing DMA slice, **proven** to lie inside
    /// a paging-owned [`IdentityWindow`], so the programmed `base`/`len` are
    /// exactly the physical memory the device will touch (REVIEW #1317 F5,
    /// REVIEW #1323 risk c).
    ///
    /// Without the window witness this constructor could mint a spec for a
    /// stack array or `Vec` and program `TDBAL`/`RDBAL` with a *virtual*
    /// address: the device would then DMA to a physical address that is not
    /// the buffer. The witness makes the slice's address its physical address
    /// by construction, not by assumption. The slice must already be
    /// [`E1000_RING_ALIGN`]-aligned.
    pub fn from_buffer(window: IdentityWindow, buffer: &[u8]) -> Result<Self, NicBringupError> {
        let base = buffer.as_ptr() as u64;
        let len = buffer.len() as u64;
        if !window.contains_range(base, len) {
            return Err(NicBringupError::RingNotIdentityMapped);
        }
        Self::new(base, len)
    }

    /// Mint a spec for a DMA frame the boot `FrameAllocator` handed out at
    /// `frame_base`, proving the frame lies inside `window` **and** that the
    /// window is the same identity frame (`window.base() == frame_base`).
    ///
    /// This is the allocator-facing companion to [`Self::from_buffer`]: the live
    /// path already has the physical base it allocated before it has a Rust
    /// slice, so it binds the geometry to the frame identity here, then arms
    /// descriptors through [`Self::check_backing`] /
    /// [`store_tx_descriptor_in`]/[`store_rx_descriptor_in`]. A window minted
    /// for a *different* frame (the "programmed one frame's base with another
    /// frame's proof" bug REVIEW #1325 risk (d) names) is refused instead of
    /// silently accepted.
    ///
    /// The `window.base() == frame_base` rule intentionally refuses a *larger*
    /// region window whose base lies below the frame and merely *contains* it
    /// (base < frame), even though containment alone would be safe. That is
    /// fail-closed so one frame can never borrow a sibling frame's proof. The
    /// live path therefore mints the window from the ring's **first** allocated
    /// frame: `frame_base` is that first frame's base and `frame_len` is the
    /// whole ring length, so the window may legitimately span multiple
    /// contiguous frames (up to [`E1000_MAX_RING_BYTES`]) -- it must start at
    /// the first frame and cover `frame_len`, not be a bare 4 KiB per-frame
    /// window (REVIEW #1327 F2, REVIEW #1329 F3, pinned by
    /// [`tests::ring_spec_from_frame_requires_the_windows_own_frame`]).
    pub fn from_frame(
        window: IdentityWindow,
        frame_base: u64,
        frame_len: u64,
    ) -> Result<Self, NicBringupError> {
        if window.base() != frame_base {
            return Err(NicBringupError::RingFrameMismatch);
        }
        if !window.contains_range(frame_base, frame_len) {
            return Err(NicBringupError::RingNotIdentityMapped);
        }
        Self::new(frame_base, frame_len)
    }

    /// Refuse a backing slice that is not the exact buffer this spec describes.
    ///
    /// This is the checked binding at the store/program site (REVIEW #1317 F5):
    /// a caller can otherwise point `TDBAL`/`RDBAL` at an address with no owned
    /// mapping (or a shorter buffer) and have the device DMA into
    /// unmapped/foreign memory.
    pub fn check_backing(&self, buffer: &[u8]) -> Result<(), NicBringupError> {
        if buffer.as_ptr() as u64 == self.base && buffer.len() as u64 == self.len {
            Ok(())
        } else {
            Err(NicBringupError::RingBackingMismatch)
        }
    }

    /// Physical base of the descriptor ring.
    #[must_use]
    pub const fn base(&self) -> u64 {
        self.base
    }

    /// Ring length in bytes.
    #[must_use]
    pub const fn len(&self) -> u64 {
        self.len
    }

    /// A validated ring is never empty (its length is a non-zero multiple of
    /// [`E1000_RING_LEN_MULTIPLE`]); present to pair with [`Self::len`].
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        false
    }

    /// Number of 16-byte descriptors the ring holds.
    #[must_use]
    pub const fn descriptors(&self) -> u32 {
        (self.len / E1000_DESCRIPTOR_LEN as u64) as u32
    }

    /// Low dword of the 64-bit ring base (`TDBAL`/`RDBAL`).
    #[must_use]
    pub const fn base_low(&self) -> u32 {
        self.base as u32
    }

    /// High dword of the 64-bit ring base (`TDBAH`/`RDBAH`).
    #[must_use]
    pub const fn base_high(&self) -> u32 {
        (self.base >> 32) as u32
    }
}

/// Fail-closed e1000 ring bring-up failure (never panics; no partial claim).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NicBringupError {
    /// A ring base was zero or not [`E1000_RING_ALIGN`]-byte aligned.
    BadRingBase,
    /// A ring length was zero, not a [`E1000_RING_LEN_MULTIPLE`] multiple, or
    /// above [`E1000_MAX_RING_BYTES`].
    BadRingLength,
    /// A descriptor slot index/range fell outside the ring buffer.
    BadSlot,
    /// A ring's backing slice did not match the programmed `base`/`len`
    /// (REVIEW #1317 F5): programming the device to DMA into memory that is not
    /// the owned, mapped buffer is refused rather than done silently.
    RingBackingMismatch,
    /// A ring spec was minted from a slice outside the [`IdentityWindow`]
    /// witness (REVIEW #1323 risk c): the slice address is not proven to be a
    /// physical address, so it cannot be programmed as a DMA base.
    RingNotIdentityMapped,
    /// A ring spec was minted with a window whose base is not the frame the
    /// allocator handed out (REVIEW #1325 risk (d)): the proof belongs to a
    /// different frame, so the programmed DMA base would not be the proven one.
    RingFrameMismatch,
    /// The MMIO backend refused a register write.
    WriteRefused,
    /// The MMIO backend refused a register read.
    ReadRefused,
    /// `STATUS.LU` never reported link up before the wall-clock deadline
    /// (REVIEW #1315 F8).
    LinkDown,
    /// `CTRL.RST` did not self-clear within the reset poll bound.
    ResetTimeout,
    /// The TX descriptor never reported `DD` within the poll bound.
    TxTimeout,
    /// The RX descriptor never reported `DD` within the poll bound.
    RxTimeout,
    /// `MDIC.R` never set within the poll bound (the PHY did not answer).
    MdicTimeout,
    /// `MDIC.E` reported a failed MDI transaction.
    MdicError,
}

impl NicBringupError {
    /// Stable fail-closed reason token for the `NIC` witness.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::BadRingBase => "bad-ring-base",
            Self::BadRingLength => "bad-ring-length",
            Self::BadSlot => "bad-slot",
            Self::RingBackingMismatch => "ring-backing-mismatch",
            Self::RingNotIdentityMapped => "ring-not-identity-mapped",
            Self::RingFrameMismatch => "ring-frame-mismatch",
            Self::WriteRefused => "write-refused",
            Self::ReadRefused => "read-refused",
            Self::LinkDown => "link-down",
            Self::ResetTimeout => "reset-timeout",
            Self::TxTimeout => "tx-timeout",
            Self::RxTimeout => "rx-timeout",
            Self::MdicTimeout => "mdic-timeout",
            Self::MdicError => "mdic-error",
        }
    }
}

fn descriptor_range(ring: &[u8], slot: usize) -> Result<usize, NicBringupError> {
    let offset = slot
        .checked_mul(E1000_DESCRIPTOR_LEN)
        .ok_or(NicBringupError::BadSlot)?;
    let end = offset
        .checked_add(E1000_DESCRIPTOR_LEN)
        .ok_or(NicBringupError::BadSlot)?;
    if end > ring.len() {
        return Err(NicBringupError::BadSlot);
    }
    Ok(offset)
}

/// Serialize a TX descriptor into the DMA ring at `slot` with volatile stores,
/// then issue a seq-cst compiler fence so the bytes are ordered **before** the
/// `TDT` doorbell (REVIEW #1311 risk 1). The caller must write the doorbell
/// only after this returns; a plain `to_bytes` copy would let the compiler
/// reorder or dead-store-eliminate the descriptor, publishing a torn entry.
///
/// Crate-internal on purpose (REVIEW #1321 residual): the live path must call
/// [`store_tx_descriptor_in`], which proves the ring is the exact buffer the
/// programmed `TDBAL`/`TDLEN` describe before storing.
///
/// The fence is a *compiler* fence only. That is sound here because the target
/// is x86-64 (TSO: stores reach memory in program order) and the descriptor
/// memory is coherent DMA. On write-combining memory or a weak memory model an
/// `sfence`/cache-maintenance would also be required (REVIEW #1313 F3).
pub(crate) fn store_tx_descriptor(
    ring: &mut [u8],
    slot: usize,
    descriptor: TxDescriptor,
) -> Result<(), NicBringupError> {
    let offset = descriptor_range(ring, slot)?;
    let bytes = descriptor.to_bytes();
    let base = ring.as_mut_ptr();
    for (index, byte) in bytes.iter().enumerate() {
        // SAFETY: `offset + index` is inside `ring` (checked above); volatile
        // stops the compiler from eliding the store into shared DMA memory.
        unsafe { core::ptr::write_volatile(base.add(offset + index), *byte) };
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    Ok(())
}

/// Serialize an RX descriptor into the DMA ring at `slot` with volatile stores
/// and a trailing seq-cst compiler fence, exactly like [`store_tx_descriptor`].
///
/// Crate-internal on purpose (REVIEW #1321 residual): the live path must call
/// [`store_rx_descriptor_in`] so the ring is proven to be the programmed
/// `RDBAL`/`RDLEN` buffer before the store.
pub(crate) fn store_rx_descriptor(
    ring: &mut [u8],
    slot: usize,
    descriptor: RxDescriptor,
) -> Result<(), NicBringupError> {
    let offset = descriptor_range(ring, slot)?;
    let bytes = descriptor.to_bytes();
    let base = ring.as_mut_ptr();
    for (index, byte) in bytes.iter().enumerate() {
        // SAFETY: `offset + index` is inside `ring` (checked above); volatile
        // stops the compiler from eliding the store into shared DMA memory.
        unsafe { core::ptr::write_volatile(base.add(offset + index), *byte) };
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    Ok(())
}

/// Store a TX descriptor after proving `ring` is the exact buffer `spec`
/// describes (REVIEW #1317 F5). This is the checked form the live path uses so
/// a descriptor store and the `TDBAL`/`RDBAL` program can never disagree about
/// which memory the device DMAs into.
pub fn store_tx_descriptor_in(
    spec: NicRingSpec,
    ring: &mut [u8],
    slot: usize,
    descriptor: TxDescriptor,
) -> Result<(), NicBringupError> {
    spec.check_backing(ring)?;
    store_tx_descriptor(ring, slot, descriptor)
}

/// Checked [`store_rx_descriptor`] counterpart binding `ring` to `spec`
/// (REVIEW #1317 F5).
pub fn store_rx_descriptor_in(
    spec: NicRingSpec,
    ring: &mut [u8],
    slot: usize,
    descriptor: RxDescriptor,
) -> Result<(), NicBringupError> {
    spec.check_backing(ring)?;
    store_rx_descriptor(ring, slot, descriptor)
}
/// device-written status byte is never served from a stale register.
pub fn load_tx_descriptor(ring: &[u8], slot: usize) -> Result<TxDescriptor, NicBringupError> {
    let offset = descriptor_range(ring, slot)?;
    let mut bytes = [0u8; E1000_DESCRIPTOR_LEN];
    let base = ring.as_ptr();
    for (index, byte) in bytes.iter_mut().enumerate() {
        // SAFETY: `offset + index` is inside `ring` (checked above); volatile
        // reads observe the device's DMA update of the shared status byte.
        *byte = unsafe { core::ptr::read_volatile(base.add(offset + index)) };
    }
    Ok(TxDescriptor::from_bytes(&bytes))
}

/// Load an RX descriptor from the DMA ring at `slot` with volatile loads.
pub fn load_rx_descriptor(ring: &[u8], slot: usize) -> Result<RxDescriptor, NicBringupError> {
    let offset = descriptor_range(ring, slot)?;
    let mut bytes = [0u8; E1000_DESCRIPTOR_LEN];
    let base = ring.as_ptr();
    for (index, byte) in bytes.iter_mut().enumerate() {
        // SAFETY: `offset + index` is inside `ring` (checked above); volatile
        // reads observe the device's DMA update of length/status/errors.
        *byte = unsafe { core::ptr::read_volatile(base.add(offset + index)) };
    }
    Ok(RxDescriptor::from_bytes(&bytes))
}

fn write_reg<M: MmioWrite>(mmio: &mut M, offset: u32, value: u32) -> Result<(), NicBringupError> {
    if mmio.write_u32(offset, value) {
        Ok(())
    } else {
        Err(NicBringupError::WriteRefused)
    }
}

/// Disable every e1000 interrupt source (`IMC` is write-to-clear then mask).
pub fn mask_nic_interrupts<M: MmioWrite>(mmio: &mut M) -> Result<(), NicBringupError> {
    write_reg(mmio, E1000_REG_IMC, u32::MAX)
}

/// Enable the e1000 RX interrupt sources (`IMS` write) so a completed receive
/// raises the NIC interrupt line. The IDT-vector/PIC wiring is the live
/// caller's job; this only unmasks the device side.
pub fn enable_rx_interrupts<M: MmioWrite>(mmio: &mut M) -> Result<(), NicBringupError> {
    write_reg(mmio, E1000_REG_IMS, E1000_IMS_RX)
}

/// Claim the e1000 interrupt cause by reading `ICR` (the read clears the cause
/// bits). This is the ISR step before counting a completion.
pub fn claim_nic_interrupt<M: Mmio>(mmio: &M) -> Result<u32, NicBringupError> {
    mmio.read_u32(E1000_REG_ICR)
        .ok_or(NicBringupError::ReadRefused)
}

/// ISR-shared RX completion counter (S16 residual #128/#134, #135/#136).
///
/// The NIC interrupt handler claims the cause ([`claim_nic_interrupt`]) and
/// records one completion per interrupt carrying an RX cause bit
/// ([`E1000_ICR_RX_MASK`]); task-context service drains [`Self::take_pending`]
/// under the same [`IrqGuard`] critical section instead of spinning on the RX
/// descriptor's `DD` bit. Both mutations require the `&IrqGuard` proof token
/// (the timer `tick_gated`/`take_gated` convention): the ISR side proves
/// interrupts are masked while it writes, and the task side proves the drain
/// is atomic against a concurrent arrival. Saturating; never panics.
///
/// All fields are atomics so the ISR and task sides may share `&RxIrqCounter`
/// without a `&mut` alias: the volatile/atomic access is what stops the task's
/// hot poll loop from caching a stale `pending` across `sti` (REVIEW #1393
/// F1). Single-core ownership means ordering is for compiler visibility, not
/// multi-core mutual exclusion; the `IrqGuard` token still owns the protocol.
#[derive(Debug)]
pub struct RxIrqCounter {
    pending: AtomicU32,
    completions: AtomicU32,
    spurious: AtomicU32,
}

impl RxIrqCounter {
    /// Empty counter: no completions recorded and nothing pending.
    pub const fn new() -> Self {
        Self {
            pending: AtomicU32::new(0),
            completions: AtomicU32::new(0),
            spurious: AtomicU32::new(0),
        }
    }

    fn saturating_add(counter: &AtomicU32) {
        let _ = counter.fetch_update(Ordering::AcqRel, Ordering::Acquire, |value| {
            Some(value.saturating_add(1))
        });
    }

    /// ISR side: record a claimed `ICR` value. An RX cause bit adds one pending
    /// completion; a cause with no RX bit is counted spurious and leaves
    /// `pending` untouched so the service loop never grows a phantom wakeup.
    pub fn record_isr(&self, _gate: &IrqGuard, icr: u32) {
        if icr & E1000_ICR_RX_MASK == 0 {
            Self::saturating_add(&self.spurious);
            return;
        }
        Self::saturating_add(&self.pending);
        Self::saturating_add(&self.completions);
    }

    /// Task side: atomically drain and return the pending completion count.
    pub fn take_pending(&self, _gate: &IrqGuard) -> u32 {
        self.pending.swap(0, Ordering::AcqRel)
    }

    /// Total completions the ISR recorded (monotonic, saturating).
    pub fn completions(&self) -> u32 {
        self.completions.load(Ordering::Acquire)
    }

    /// Pending completions not yet drained by the task.
    pub fn pending(&self) -> u32 {
        self.pending.load(Ordering::Acquire)
    }

    /// Interrupts claimed whose cause had no RX bit.
    pub fn spurious(&self) -> u32 {
        self.spurious.load(Ordering::Acquire)
    }
}

impl Default for RxIrqCounter {
    fn default() -> Self {
        Self::new()
    }
}

/// Body the guest ISR runs once the NIC vector is installed: claim the device
/// interrupt (`ICR` read) and record it in the completion counter under the
/// interrupt-masked gate. Returns whether an RX completion was recorded.
pub fn service_nic_irq<M: Mmio>(
    mmio: &M,
    counter: &RxIrqCounter,
    gate: &IrqGuard,
) -> Result<bool, NicBringupError> {
    let icr = claim_nic_interrupt(mmio)?;
    let rx = icr & E1000_ICR_RX_MASK != 0;
    counter.record_isr(gate, icr);
    Ok(rx)
}

/// Raw-base ISR body for the live e1000 vector (S16 #135).
///
/// The live interrupt stub has no borrowed [`Mmio`] window: it can only reach
/// the device through the identity-mapped BAR0 base the bring-up stored before
/// `sti`. This is the same claim-and-record step as [`service_nic_irq`] but
/// reads `ICR` through that raw base, so the guest stub can call it directly.
/// A zero base fails closed ([`NicBringupError::ReadRefused`]) instead of
/// dereferencing physical page zero.
///
/// # Safety
/// `base` must be the identity-mapped, at-least-4-byte-aligned BAR0 base of a
/// live e1000 proven by the bring-up window, and the caller must already hold
/// the interrupt-masked [`IrqGuard`] (the vector gate cleared IF on entry).
pub unsafe fn service_nic_irq_at(
    base: u64,
    counter: &RxIrqCounter,
    gate: &IrqGuard,
) -> Result<bool, NicBringupError> {
    if base == 0 {
        return Err(NicBringupError::ReadRefused);
    }
    // SAFETY: caller proved `base` is the identity-mapped BAR0 window of the
    // live device; the read is the e1000 `ICR` claim (read-clears), exactly
    // like `claim_nic_interrupt`.
    let icr = unsafe { core::ptr::read_volatile((base + u64::from(E1000_REG_ICR)) as *const u32) };
    let rx = icr & E1000_ICR_RX_MASK != 0;
    counter.record_isr(gate, icr);
    Ok(rx)
}

/// Fail-closed reasons the live NIC IRQ install path refuses (S16 #135).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NicIrqError {
    /// Line 0 (the timer's own vector) or a line past 15.
    InvalidLine,
    /// The identity-mapped BAR0 base was zero.
    ZeroBase,
    /// The shared ISR state was already installed.
    AlreadyInstalled,
    /// The IDT refused the NIC vector (not in the free PIC range).
    Unwired,
}

impl NicIrqError {
    /// Stable fail-closed reason token for the `NIC-IRQ ok=0 reason=<token>`.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::InvalidLine => "invalid-line",
            Self::ZeroBase => "zero-base",
            Self::AlreadyInstalled => "already-installed",
            Self::Unwired => "unwired",
        }
    }
}

/// Pure live-IRQ target selection from the e1000's routed PCI line (S16 #135).
///
/// Returns `(IDT vector, slave_half)`: line 0 is the timer's own vector and is
/// refused (never collides with `VECTOR_TIMER`); lines 1..=7 map to master
/// vectors (the master stub owns one master EOI) and lines 8..=15 map to slave
/// vectors (the slave stub owns slave-then-master EOI). Lines past 15 are
/// refused rather than folded modulo 8 onto an unrelated vector.
#[must_use]
pub const fn nic_irq_target(line: u8) -> Option<(usize, bool)> {
    if line == 0 || line >= 16 {
        return None;
    }
    match crate::timer::pic_vector_for_line(line) {
        Some(vector) => Some((vector, line >= 8)),
        None => None,
    }
}

/// Shared live NIC-IRQ state (S16 #135): the BAR0 identity base the ISR reads
/// through plus the ISR-shared completion counter the task loop drains.
///
/// The live path installs one of these once (under `cli`, after the BAR0
/// identity window is proven) and then the vector stub services it per
/// interrupt; the task loop drains pending completions under the same
/// [`IrqGuard`] proof token the counter already requires. Host tests exercise
/// the whole path against a real in-memory register page, so the raw read and
/// the drain are falsifiable without hardware.
///
/// Every mutable field is atomic (REVIEW #1393 F1), so both the ISR and task
/// sides take `&self`: no `&mut` alias is created across interrupt delivery
/// and the task's hot drain loop cannot cache a stale `pending`. Single-core
/// ownership plus the `IrqGuard` token remain the synchronization protocol.
///
/// Deliberately **not** `Copy`/`Clone` (REVIEW #1388 finding 2): this is the
/// single shared ISR + task state. A value copy would let the ISR increment a
/// copy's counter while the task drains the original, so it could never
/// observe the completion. Keep it behind one static/owner reference.
#[derive(Debug)]
pub struct NicIrqState {
    base: AtomicU64,
    line: AtomicU8,
    installed: AtomicBool,
    counter: RxIrqCounter,
}

impl NicIrqState {
    /// Empty state: no base installed, nothing counted.
    pub const fn new() -> Self {
        Self {
            base: AtomicU64::new(0),
            line: AtomicU8::new(0),
            installed: AtomicBool::new(false),
            counter: RxIrqCounter::new(),
        }
    }

    /// Install the identity-mapped BAR0 base and routed PIC line once. Returns
    /// `false` (and leaves the state uninstalled) for a zero base or a line
    /// that is not a legal NIC target (0 collides with the timer; >15 has no
    /// PIC vector) so the ISR can never read physical page zero or classify an
    /// invalid line as real.
    ///
    /// # Safety
    /// `base` must be the identity-mapped BAR0 base of the live e1000 (proven
    /// by the bring-up window); `service` dereferences it per interrupt.
    pub unsafe fn install(&self, base: u64, line: u8) -> bool {
        if base == 0 || nic_irq_target(line).is_none() {
            return false;
        }
        self.base.store(base, Ordering::Release);
        self.line.store(line, Ordering::Release);
        self.installed.store(true, Ordering::Release);
        true
    }

    /// Installed BAR0 base (`0` when not installed).
    pub fn base(&self) -> u64 {
        self.base.load(Ordering::Acquire)
    }

    /// Installed routed PIC line (`0` when not installed).
    pub fn line(&self) -> u8 {
        self.line.load(Ordering::Acquire)
    }

    /// Whether a base has been installed.
    pub fn is_installed(&self) -> bool {
        self.installed.load(Ordering::Acquire)
    }

    /// ISR side: claim `ICR` through the installed base and record one
    /// completion per RX cause. Fails closed if no base is installed.
    pub fn service(&self, gate: &IrqGuard) -> Result<bool, NicBringupError> {
        if !self.is_installed() {
            return Err(NicBringupError::ReadRefused);
        }
        // SAFETY: `install` proved a non-zero identity-mapped BAR0 base; the
        // caller holds the interrupt-masked gate.
        unsafe { service_nic_irq_at(self.base(), &self.counter, gate) }
    }

    /// Task side: atomically drain and return the pending completion count.
    pub fn take_pending(&self, gate: &IrqGuard) -> u32 {
        self.counter.take_pending(gate)
    }

    /// Total completions the ISR recorded (monotonic, saturating).
    pub fn completions(&self) -> u32 {
        self.counter.completions()
    }

    /// Pending completions not yet drained by the task.
    pub fn pending(&self) -> u32 {
        self.counter.pending()
    }

    /// Interrupts claimed whose cause had no RX bit.
    pub fn spurious(&self) -> u32 {
        self.counter.spurious()
    }
}

impl Default for NicIrqState {
    fn default() -> Self {
        Self::new()
    }
}

/// Minimal port-I/O seam for the live NIC ISR's 8259 spurious gate
/// (S16 #135/#137). The live ISR drives the real 8259; host tests supply a mock
/// that refuses any sequence other than OCW3 [`crate::timer::PIC_OCW3_READ_ISR`]
/// followed by a command-port read, so the gate ordering is falsifiable.
pub trait NicPicPort {
    /// Write one byte to a PIC port (OCW3 select or an EOI command).
    fn write_port(&mut self, port: u16, value: u8);
    /// Read one byte from a PIC port (the selected ISR).
    fn read_port(&mut self, port: u16) -> u8;
}

/// Run the 8259 spurious gate, device service, and EOI for one NIC interrupt
/// (S16 #135/#137).
///
/// Ordering is the contract (all under the interrupt gate's IF=0):
/// 1. Only IRQ7/IRQ15 can be spurious, so only those read their PIC ISR
///    (OCW3 [`crate::timer::PIC_OCW3_READ_ISR`] then command-port read)
///    **before** touching the device.
/// 2. Spurious: never call `service` (reading `ICR` on a phantom click can
///    claim a masked/stale cause and record a fake completion). IRQ7 skips
///    EOI too; IRQ15 sends only the master EOI (slave ISR bit 7 is clear, so
///    a slave EOI would clear an unrelated real slave line).
/// 3. Real: call `service`, then send the EOI plan for the routed line. EOI
///    still runs when `service` errors, so a refused `ICR` read cannot wedge
///    the 8259.
pub fn deliver_nic_irq<P, S>(pic: &mut P, line: u8, mut service: S) -> Result<bool, NicBringupError>
where
    P: NicPicPort,
    S: FnMut() -> Result<bool, NicBringupError>,
{
    use crate::timer::{
        classify_pic_irq, pic_class_eoi_writes, PicIrqClass, PICM_CMD, PICS_CMD, PIC_OCW3_READ_ISR,
    };
    if line == 0 || line >= 16 {
        // An unroutable NIC line must never claim a cause or EOI someone
        // else's in-service line; fail closed.
        return Ok(false);
    }
    let class = if line == 7 || line == 15 {
        let slave = line == 15;
        let cmd = if slave { PICS_CMD } else { PICM_CMD };
        pic.write_port(cmd, PIC_OCW3_READ_ISR);
        let isr = pic.read_port(cmd);
        if slave {
            classify_pic_irq(line, 0, isr)
        } else {
            classify_pic_irq(line, isr, 0)
        }
    } else {
        PicIrqClass::Real
    };
    let result = match class {
        PicIrqClass::Real => service(),
        PicIrqClass::SpuriousMaster | PicIrqClass::SpuriousSlave => Ok(false),
    };
    if let Some((writes, count)) = pic_class_eoi_writes(line, class) {
        let mut i = 0;
        while i < count {
            let (port, value) = writes[i];
            pic.write_port(port, value);
            i += 1;
        }
    }
    result
}

/// Device-side seam for the live NIC-IRQ quiesce sequence (S16 #135/#137):
/// mask the e1000 interrupt sources, then drop any pending cause by reading
/// `ICR`. The PIC restoration is deliberately not part of this trait so the
/// caller must run it on every exit (including both error paths).
pub trait NicQuiesce {
    /// Disable all e1000 interrupt sources (`IMC` write).
    fn mask_nic(&mut self) -> Result<(), NicBringupError>;
    /// Read `ICR` once to drop any pending interrupt cause.
    fn drain_pending(&mut self) -> Result<(), NicBringupError>;
}

/// Quiesce under `cli`: mask device interrupts, drain the pending cause, then
/// **always** restore the PIC mask — even if masking or draining failed
/// (zero base / refused write) (S16 #135/#137). Returns the first device
/// error after restoration has run; the PIC baseline is never left unmasked
/// because of a device-side failure.
pub fn quiesce_nic_irq<Q, R>(device: &mut Q, mut restore_pic: R) -> Result<(), NicBringupError>
where
    Q: NicQuiesce,
    R: FnMut(),
{
    let result = (|| {
        device.mask_nic()?;
        device.drain_pending()?;
        Ok(())
    })();
    restore_pic();
    result
}

/// Shared NIC IRQ entry stub source (S16 #135/#137).
///
/// Two entry points remain so the IDT installer chooses by PIC half, but the
/// body is identical: the conditional spurious gate, device claim, and EOI
/// plan live in the testable Rust dispatcher [`deliver_nic_irq`]. That is what
/// makes a spurious IRQ15 able to skip the slave EOI entirely while a real
/// IRQ15 still EOIs slave-then-master (S16 #137; the old stub unconditionally
/// EOId both, which would clear an unrelated in-service slave line on a
/// spurious IRQ15).
///
/// Same Win64-ABI contract as the timer stub: 9-push Win64+SysV volatile
/// superset, 32-byte shadow space, no destructive `and rsp`, `iretq` (never
/// park). The saved frame guards every register the Rust body may clobber.
macro_rules! nic_isr_stub_asm {
    () => {
        r#"
    .global baseos_isr_nic_master
    baseos_isr_nic_master:
        push rax
        push rcx
        push rdx
        push rsi
        push rdi
        push r8
        push r9
        push r10
        push r11
        sub rsp, 32
        call nic_irq_rust
        add rsp, 32
        pop r11
        pop r10
        pop r9
        pop r8
        pop rdi
        pop rsi
        pop rdx
        pop rcx
        pop rax
        iretq

    .global baseos_isr_nic_slave
    baseos_isr_nic_slave:
        push rax
        push rcx
        push rdx
        push rsi
        push rdi
        push r8
        push r9
        push r10
        push r11
        sub rsp, 32
        call nic_irq_rust
        add rsp, 32
        pop r11
        pop r10
        pop r9
        pop r8
        pop rdi
        pop rsi
        pop rdx
        pop rcx
        pop rax
        iretq
    "#
    };
}

/// Re-export the stub text for host tests (`macro_rules!` is textual scope;
/// this `const fn` gives tests a plain `&str` without exporting the macro).
#[cfg(test)]
pub(crate) const fn nic_stub_text() -> &'static str {
    nic_isr_stub_asm!()
}

// S16 #135 slice 2b: consume the stubs in the guest binary (same pattern as
// `timer_isr_stub_asm!` in `timer.rs`). Linked but unwired until the live
// bring-up calls `nic_irq_prepare`: host builds only link the text via tests.
#[cfg(not(test))]
core::arch::global_asm!(nic_isr_stub_asm!());

/// Guest-only shared live NIC IRQ state (S16 #135).
///
/// Installed once by [`nic_irq_prepare`] before the NIC vector is unmasked;
/// the ISR body [`nic_irq_rust`] records into it and the task loop drains it
/// via [`NicIrqLiveWait`]. Single-core post-EBS boot owns it; all shared
/// fields are atomic (REVIEW #1393 F1), so both sides use a shared `&` instead
/// of `static mut` / `&mut` aliasing across interrupt delivery. Host tests
/// exercise the same [`NicIrqState`] on the stack instead of the static.
#[cfg(not(test))]
static NIC_IRQ_STATE: NicIrqState = NicIrqState::new();

/// Guest-only port write for the live NIC IRQ path (S16 #137).
///
/// # Safety
/// ISR/quiesce context under `cli`; single-core boot owns the 8259 pair.
#[cfg(not(test))]
#[inline(always)]
unsafe fn port_outb(port: u16, value: u8) {
    core::arch::asm!(
        "out dx, al",
        in("dx") port,
        in("al") value,
        options(nomem, nostack, preserves_flags),
    );
}

/// Guest-only port read for the live NIC IRQ path (S16 #137).
///
/// # Safety
/// ISR/quiesce context under `cli`; single-core boot owns the 8259 pair.
#[cfg(not(test))]
#[inline(always)]
unsafe fn port_inb(port: u16) -> u8 {
    let value: u8;
    core::arch::asm!(
        "in al, dx",
        in("dx") port,
        out("al") value,
        options(nomem, nostack, preserves_flags),
    );
    value
}

/// Live 8259 port backend for [`deliver_nic_irq`] (S16 #137).
#[cfg(not(test))]
struct PortPic;

#[cfg(not(test))]
impl NicPicPort for PortPic {
    fn write_port(&mut self, port: u16, value: u8) {
        // SAFETY: ISR context under cli; single-core boot owns the PIC.
        unsafe { port_outb(port, value) };
    }

    fn read_port(&mut self, port: u16) -> u8 {
        // SAFETY: ISR context under cli; single-core boot owns the PIC.
        unsafe { port_inb(port) }
    }
}

/// Identity-mapped BAR0 dword backend over the installed raw base for the live
/// quiesce sequence (S16 #137). Base 0 refuses every access, matching the
/// zero-base fail-closed rule of [`service_nic_irq_at`].
#[cfg(not(test))]
#[derive(Debug, Clone, Copy)]
struct InstalledBar {
    base: u64,
}

#[cfg(not(test))]
impl crate::nvme::provider_sealed::Sealed for InstalledBar {}

#[cfg(not(test))]
impl Mmio for InstalledBar {
    const SOURCE: crate::nvme::NvmeSource = crate::nvme::NvmeSource::Hardware;

    fn read_u32(&self, offset: u32) -> Option<u32> {
        if self.base == 0 {
            return None;
        }
        // SAFETY: installed base is the identity-mapped BAR0 window proven by
        // the bring-up; offset is a dword-aligned e1000 register offset.
        Some(unsafe { core::ptr::read_volatile((self.base + u64::from(offset)) as *const u32) })
    }

    fn read_u64(&self, offset: u32) -> Option<u64> {
        let lo = u64::from(self.read_u32(offset)?);
        let hi = u64::from(self.read_u32(offset.checked_add(4)?)?);
        Some((hi << 32) | lo)
    }
}

#[cfg(not(test))]
impl MmioWrite for InstalledBar {
    fn write_u32(&mut self, offset: u32, value: u32) -> bool {
        if self.base == 0 {
            return false;
        }
        // SAFETY: installed base is the identity-mapped BAR0 window proven by
        // the bring-up; offset is a dword-aligned e1000 register offset.
        unsafe {
            core::ptr::write_volatile((self.base + u64::from(offset)) as *mut u32, value);
        }
        true
    }
}

#[cfg(not(test))]
impl NicQuiesce for InstalledBar {
    fn mask_nic(&mut self) -> Result<(), NicBringupError> {
        mask_nic_interrupts(self)
    }

    fn drain_pending(&mut self) -> Result<(), NicBringupError> {
        claim_nic_interrupt(self).map(|_| ())
    }
}

/// Guest Rust body of the live NIC ISR (S16 #135/#137).
///
/// Called from `baseos_isr_nic_master` / `baseos_isr_nic_slave` after the
/// Win64-volatile frame is saved and before `iretq`. The interrupt gate
/// already cleared IF on entry, so the [`IrqGuard`] contract holds. Runs the
/// spurious gate (`IRQ7`/`IRQ15` ISR check before any `ICR` read), the claim +
/// completion record, and the conditional EOI through [`deliver_nic_irq`];
/// never drains or dispatches the task side in the ISR.
#[cfg(not(test))]
#[no_mangle]
pub extern "C" fn nic_irq_rust() {
    // SAFETY: guest IRQ context only (interrupt gate cleared IF); single-core
    // post-EBS boot owns `NIC_IRQ_STATE`, installed before the vector line was
    // unmasked. When the state is installed, `deliver_nic_irq` sends the PIC
    // EOI even if `service` refuses, so a real in-service line cannot wedge.
    // When the state is uninstalled (`line() == 0`), `deliver_nic_irq` fails
    // closed immediately with no service and no EOI. That branch is defensive
    // only: the gate is wired together with the install and unwired on a
    // refused install, so this stub cannot run while uninstalled (REVIEW
    // #1403 F3a, #1405 F4).
    unsafe {
        let gate = IrqGuard::enter();
        let mut pic = PortPic;
        let _ = deliver_nic_irq(&mut pic, NIC_IRQ_STATE.line(), || {
            NIC_IRQ_STATE.service(&gate)
        });
    }
}

/// Guest-only: install the shared NIC IRQ state + IDT gate and unmask the
/// e1000's routed PIC line (S16 #135).
///
/// Run post-EBS on the boot thread with interrupts masked. Loads the kernel
/// GDT/IDT (the later timer bring-up reloads them idempotently), wires only
/// the NIC vector chosen by [`nic_irq_target`] to its half's stub, remaps the
/// PIC to the IRQ0 baseline, then unmasks the NIC line (plus the cascade IRQ2
/// for a slave line). The state is installed before the line is unmasked and
/// the gate is live before any interrupt can arrive, so an unmasked line can
/// never vector into a missing gate or a zero base.
///
/// # Safety
/// `base` must be the identity-mapped BAR0 base of the live e1000 proven by
/// the bring-up window; the caller must not switch address spaces or reset the
/// device while the vector stays unmasked.
#[cfg(not(test))]
pub unsafe fn nic_irq_prepare(line: u8, base: u64) -> Result<usize, NicIrqError> {
    let Some((vector, slave)) = nic_irq_target(line) else {
        return Err(NicIrqError::InvalidLine);
    };
    if !crate::cpu::nic_vector_allowed(vector) {
        return Err(NicIrqError::Unwired);
    }
    // SAFETY: single-core post-EBS boot owns the static; every shared field is
    // atomic so the ISR and task sides only ever hold shared references.
    unsafe {
        if NIC_IRQ_STATE.is_installed() {
            return Err(NicIrqError::AlreadyInstalled);
        }
        crate::cpu::load_gdt();
        crate::cpu::load_idt();
        if !crate::cpu::wire_nic_gate(vector, slave) {
            return Err(NicIrqError::Unwired);
        }
        crate::timer::remap_pic();
        if !NIC_IRQ_STATE.install(base, line) {
            // Roll the wired gate back so a refused install (zero base;
            // `line` was validated above) leaves no stale NIC gate behind
            // (REVIEW #1403 F3b). Residual (REVIEW #1405): if the routed line
            // is 7 or 15, a late spurious IRQ7/15 after rollback would `#GP`
            // instead of hitting the 8259 spurious gate; accepted because the
            // line was never unmasked, so no real in-service line can arrive.
            // `vector` passed `nic_vector_allowed` (and `wire_nic_gate`), so
            // `clear_nic_gate` cannot refuse; the bool is dropped explicitly.
            let _ = crate::cpu::unwire_nic_gate(vector);
            return Err(NicIrqError::ZeroBase);
        }
        // `nic_irq_target` above proved `line` is 1..=15, so
        // `pic_unmask_line` cannot refuse and there is no unmask-failure to
        // roll back (REVIEW #1405 F4).
        crate::timer::unmask_irq_line(line);
    }
    Ok(vector)
}

/// Guest-only: re-mask the PIC back to the IRQ0-only baseline and disable the
/// e1000 interrupt sources after a live NIC IRQ window (S16 #135/#137).
///
/// The caller must already have masked interrupts (`cli`). Order matters:
/// 1. write `IMC=0xFFFFFFFF` through the installed base (device side),
/// 2. read `ICR` once to drop any pending interrupt cause,
/// 3. restore the PIC mask — **always**, even if step 1/2 failed (zero base /
///    refused write), so the 8259 can never be left with the NIC line open.
///
/// The shared state (base + recorded completions) stays installed so the
/// witness can still read the ISR-recorded counts.
///
/// # Safety
/// Post-EBS boot thread only, `cli` in effect.
#[cfg(not(test))]
pub unsafe fn nic_irq_quiesce() {
    let mut bar = InstalledBar {
        base: NIC_IRQ_STATE.base(),
    };
    let _ = quiesce_nic_irq(&mut bar, || {
        // SAFETY: caller holds `cli`; single-core boot owns the PIC.
        unsafe { crate::timer::restore_irq0_mask() };
    });
}

/// Program the transmit inter-packet gap ([`E1000_TIPG_DEFAULT`]).
pub fn set_tipg<M: MmioWrite>(mmio: &mut M) -> Result<(), NicBringupError> {
    write_reg(mmio, E1000_REG_TIPG, E1000_TIPG_DEFAULT)
}

/// Program the TX descriptor ring base/length and reset its head/tail to zero.
///
/// The `spec` is already validated, so `TDBAL`/`TDBAH`/`TDLEN` can never be
/// written with a misaligned base or a bad length (REVIEW #1311 risk 2).
pub fn program_tx_ring<M: MmioWrite>(
    mmio: &mut M,
    spec: NicRingSpec,
) -> Result<(), NicBringupError> {
    write_reg(mmio, E1000_REG_TDBAL, spec.base_low())?;
    write_reg(mmio, E1000_REG_TDBAH, spec.base_high())?;
    write_reg(mmio, E1000_REG_TDLEN, spec.len() as u32)?;
    write_reg(mmio, E1000_REG_TDH, 0)?;
    write_reg(mmio, E1000_REG_TDT, 0)
}

/// Program the RX descriptor ring base/length, reset its head to zero, and arm
/// every slot by pointing the tail at the last descriptor.
pub fn program_rx_ring<M: MmioWrite>(
    mmio: &mut M,
    spec: NicRingSpec,
) -> Result<(), NicBringupError> {
    program_rx_ring_with_tail(mmio, spec, spec.descriptors() - 1)
}

/// Program the RX descriptor ring and arm exactly `tail` descriptors
/// (`RDT = tail`, `RDH = 0`), so descriptors outside `0..tail` are never handed
/// to the device.
///
/// The one-shot live proof fills a single descriptor and therefore must not use
/// [`program_rx_ring`]'s "arm every slot" tail: the remaining zeroed descriptors
/// would point the device at physical address 0. `tail` must be non-zero (at
/// least one buffer armed) and strictly below the ring's descriptor count.
pub fn program_rx_ring_with_tail<M: MmioWrite>(
    mmio: &mut M,
    spec: NicRingSpec,
    tail: u32,
) -> Result<(), NicBringupError> {
    let descriptors = spec.descriptors();
    if tail == 0 || tail >= descriptors {
        return Err(NicBringupError::BadSlot);
    }
    write_reg(mmio, E1000_REG_RDBAL, spec.base_low())?;
    write_reg(mmio, E1000_REG_RDBAH, spec.base_high())?;
    write_reg(mmio, E1000_REG_RDLEN, spec.len() as u32)?;
    write_reg(mmio, E1000_REG_RDH, 0)?;
    write_reg(mmio, E1000_REG_RDT, tail)
}

/// Enable the transmitter with padding and the default collision parameters.
pub fn enable_transmitter<M: MmioWrite>(mmio: &mut M) -> Result<(), NicBringupError> {
    write_reg(mmio, E1000_REG_TCTL, E1000_TCTL_VALUE)
}

/// Enable the receiver and accept broadcast frames (REVIEW #1311 risk 3: a
/// receiver without `RCTL.BAM` silently drops broadcasts).
pub fn enable_receiver<M: MmioWrite>(mmio: &mut M) -> Result<(), NicBringupError> {
    write_reg(mmio, E1000_REG_RCTL, E1000_RCTL_VALUE)
}

/// Clear `RCTL.EN` while preserving the other receive bits, so an
/// enabled-then-disabled receiver is exercised rather than a never-enabled one.
///
/// The caller MUST read `RCTL` back after this write (the [`run_rx_disabled_drop`]
/// witness does) because a write that silently did not stick must not be
/// mistaken for a disabled receiver.
pub fn disable_receiver<M: MmioWrite>(mmio: &mut M) -> Result<(), NicBringupError> {
    write_reg(mmio, E1000_REG_RCTL, E1000_RCTL_VALUE & !E1000_RCTL_EN)
}

/// Put the transceiver into internal PHY loopback by writing `BMCR.LOOPBACK`
/// (`0x4000`) to MII register 0 of PHY address 1 over `MDIC`.
///
/// This is the loopback mode QEMU's legacy `e1000` (82540EM) honors: its
/// `e1000_send_packet` loops a transmitted frame back only when
/// `BMCR.LOOPBACK` is set, while `RCTL.LBM` is merely stored (REVIEW #1333
/// F1). The `MDIC` write is polled for `R`/`E` and fails closed, so a PHY that
/// never acknowledges cannot hang the boot path.
pub fn enable_phy_loopback<M: Mmio + MmioWrite>(mmio: &mut M) -> Result<(), NicBringupError> {
    let command = (E1000_PHY_ADDR << 21)
        | (E1000_MII_BMCR << 16)
        | E1000_MII_BMCR_LOOPBACK
        | E1000_MDIC_OP_WRITE;
    write_reg(mmio, E1000_REG_MDIC, command)?;
    for _ in 0..NIC_MDIC_POLL_LIMIT {
        let mdic = mmio
            .read_u32(E1000_REG_MDIC)
            .ok_or(NicBringupError::ReadRefused)?;
        if mdic & E1000_MDIC_ERROR != 0 {
            return Err(NicBringupError::MdicError);
        }
        if mdic & E1000_MDIC_READY != 0 {
            return Ok(());
        }
        core::hint::spin_loop();
    }
    Err(NicBringupError::MdicTimeout)
}

/// Read `BMCR.LOOPBACK` back over `MDIC` (MII register 0, PHY address 1).
///
/// S16 #128 wire-loss probe: wire mode must NOT use PHY loopback, so the live
/// witness reads `BMCR` after bring-up and reports the bit for the gate to pin
/// `loop=0`. The same bounded READY/ERROR poll as [`enable_phy_loopback`] keeps
/// an unresponsive PHY fail-closed.
pub fn read_phy_loopback<M: Mmio + MmioWrite>(mmio: &mut M) -> Result<bool, NicBringupError> {
    let command = (E1000_PHY_ADDR << 21) | (E1000_MII_BMCR << 16) | E1000_MDIC_OP_READ;
    write_reg(mmio, E1000_REG_MDIC, command)?;
    for _ in 0..NIC_MDIC_POLL_LIMIT {
        let mdic = mmio
            .read_u32(E1000_REG_MDIC)
            .ok_or(NicBringupError::ReadRefused)?;
        if mdic & E1000_MDIC_ERROR != 0 {
            return Err(NicBringupError::MdicError);
        }
        if mdic & E1000_MDIC_READY != 0 {
            return Ok(mdic & E1000_MII_BMCR_LOOPBACK != 0);
        }
        core::hint::spin_loop();
    }
    Err(NicBringupError::MdicTimeout)
}

/// Wall-clock budget for `STATUS.LU` to report link up after `CTRL.SLU`.
///
/// Real copper autonegotiation can take seconds; a bounded *count* of
/// back-to-back MMIO reads drains in milliseconds and would false-`LinkDown` a
/// healthy link, so the wait is bounded in nanoseconds against a caller-supplied
/// monotonic clock instead (REVIEW #1315 F8).
pub const NIC_LINK_TIMEOUT_NANOS: u64 = 3_000_000_000;

/// Consecutive polls during which the caller's clock reports the same value
/// before [`wait_link_up`] treats the clock as frozen and fails closed.
///
/// The wall-clock budget alone cannot terminate if `clock()` never advances
/// (a misconfigured TSC, or a caller passing a constant clock); this
/// belt-and-suspenders bound guarantees the single-threaded boot path always
/// terminates (REVIEW #1317 F9). It is only reached on a non-advancing clock
/// because any advance defers to the nanosecond budget.
pub const NIC_LINK_FROZEN_POLLS: u32 = 1_000_000;

/// Maximum `CTRL.RST` self-clear polls during a failure reset. Reset completes
/// in microseconds, so a small poll bound is ample and keeps a wedged device
/// from hanging the boot path.
pub const NIC_RESET_POLL_LIMIT: u32 = 10_000;

/// `true` when `STATUS.LU` reports the link up. A refused status read is folded
/// into "not up" here; [`wait_link_up`] distinguishes a refused read and reports
/// [`NicBringupError::ReadRefused`] instead.
pub fn link_is_up<M: Mmio>(mmio: &M) -> bool {
    mmio.read_u32(E1000_REG_STATUS)
        .is_some_and(|status| status & E1000_STATUS_LU != 0)
}

/// Read `CTRL`, set `CTRL.SLU`, and write it back so the PHY drives toward link
/// up. Other control bits are preserved. A refused `CTRL` read fails closed.
pub fn set_link_up<M: Mmio + MmioWrite>(mmio: &mut M) -> Result<(), NicBringupError> {
    let ctrl = mmio
        .read_u32(E1000_REG_CTRL)
        .ok_or(NicBringupError::ReadRefused)?;
    write_reg(mmio, E1000_REG_CTRL, ctrl | E1000_CTRL_SLU)
}

/// Poll `STATUS.LU` until it is up or `timeout_nanos` elapses on `clock`.
///
/// A refused `STATUS` read returns [`NicBringupError::ReadRefused`] immediately
/// (never folded into `LinkDown`) so a bad MMIO binding is not misreported as a
/// PHY fault (REVIEW #1315 F7). A genuinely-not-up link fails closed with
/// [`NicBringupError::LinkDown`] once the wall-clock budget is spent (REVIEW
/// #1315 F8). `clock` returns monotonic nanoseconds; the host passes a counter,
/// the guest passes a TSC-derived clock. If the clock stops advancing, a
/// consecutive-poll bound ([`NIC_LINK_FROZEN_POLLS`]) fails closed with
/// [`NicBringupError::LinkDown`] so a frozen clock can never hang the boot path
/// (REVIEW #1317 F9).
pub fn wait_link_up<M, C>(
    mmio: &M,
    clock: &mut C,
    timeout_nanos: u64,
) -> Result<(), NicBringupError>
where
    M: Mmio,
    C: FnMut() -> u64,
{
    let start = clock();
    let mut last = start;
    let mut stalled: u32 = 0;
    loop {
        match mmio.read_u32(E1000_REG_STATUS) {
            None => return Err(NicBringupError::ReadRefused),
            Some(status) if status & E1000_STATUS_LU != 0 => return Ok(()),
            Some(_) => {}
        }
        let now = clock();
        if now.saturating_sub(start) >= timeout_nanos {
            return Err(NicBringupError::LinkDown);
        }
        if now == last {
            stalled += 1;
            if stalled >= NIC_LINK_FROZEN_POLLS {
                return Err(NicBringupError::LinkDown);
            }
        } else {
            stalled = 0;
        }
        last = now;
        core::hint::spin_loop();
    }
}

/// Reset the device via `CTRL.RST` and wait, bounded, for the self-clearing bit
/// to fall. Returns [`NicBringupError::ResetTimeout`] if it never clears.
///
/// Used to return a device to a known state after a mid-sequence bring-up
/// failure, so a retry never runs against armed rings or a half-enabled device
/// (REVIEW #1315 F4).
pub fn reset_device<M: Mmio + MmioWrite>(mmio: &mut M) -> Result<(), NicBringupError> {
    write_reg(mmio, E1000_REG_CTRL, E1000_CTRL_RST)?;
    for _ in 0..NIC_RESET_POLL_LIMIT {
        let ctrl = mmio
            .read_u32(E1000_REG_CTRL)
            .ok_or(NicBringupError::ReadRefused)?;
        if ctrl & E1000_CTRL_RST == 0 {
            return Ok(());
        }
    }
    Err(NicBringupError::ResetTimeout)
}

/// Program receive-address slot 0 (`RAL0`/`RAH0`) to `mac` and set `RAH.AV`.
///
/// QEMU's e1000 filters receive frames by `RAL`/`RAH`; without this slot a
/// unicast frame addressed to the NIC's own MAC is dropped and `DD` never sets,
/// so a receive poll would spin forever (REVIEW #1313 F1). `RCTL.BAM` alone only
/// admits broadcasts. `RAL0` holds the low 32 MAC bits (little-endian); `RAH0`
/// holds the high 16 bits plus [`E1000_RAH_AV`].
pub fn program_receive_address<M: MmioWrite>(
    mmio: &mut M,
    mac: MacAddress,
) -> Result<(), NicBringupError> {
    let bytes = mac.as_bytes();
    let low = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let high = E1000_RAH_AV | u32::from(bytes[4]) | (u32::from(bytes[5]) << 8);
    write_reg(mmio, E1000_REG_RAL0, low)?;
    write_reg(mmio, E1000_REG_RAH0, high)
}

/// Program both rings and enable TX/RX in the order the 82540EM expects:
/// mask interrupts, set `TIPG`, arm RX then TX rings, then enable both engines.
///
/// Both specs are validated before any register write, so a bad geometry fails
/// closed without leaving a half-programmed device.
pub fn bring_up_rings<M: MmioWrite>(
    mmio: &mut M,
    tx: NicRingSpec,
    rx: NicRingSpec,
) -> Result<(), NicBringupError> {
    mask_nic_interrupts(mmio)?;
    set_tipg(mmio)?;
    program_rx_ring(mmio, rx)?;
    program_tx_ring(mmio, tx)?;
    enable_receiver(mmio)?;
    enable_transmitter(mmio)
}

/// Full fail-closed bring-up: mask IRQs, set `TIPG`, raise and **verify** the
/// link, program the slot-0 receive address, arm both rings, then enable RX/TX.
///
/// The link is verified (`CTRL.SLU` then a bounded `STATUS.LU` poll) *before*
/// any ring is armed or the transmitter is enabled, so a down link fails closed
/// with [`NicBringupError::LinkDown`] instead of ringing a `TDT` that may never
/// drain (REVIEW #1313 F2). `mac` fills `RAL0`/`RAH0` so the NIC admits its own
/// unicast address rather than broadcast-only traffic (REVIEW #1313 F1).
///
/// If any step fails, the device is reset via [`reset_device`] (best effort —
/// the original error is what is returned, and a reset on a device that never
/// accepted a write is harmless), so a retry never runs against armed rings /
/// an enabled RX with TX off / a stale receive address (REVIEW #1315 F4). Both
/// specs are validated before the first register write.
pub fn bring_up_nic<M, C>(
    mmio: &mut M,
    mac: MacAddress,
    tx: NicRingSpec,
    rx: NicRingSpec,
    clock: &mut C,
) -> Result<(), NicBringupError>
where
    M: Mmio + MmioWrite,
    C: FnMut() -> u64,
{
    match bring_up_nic_sequence(mmio, mac, tx, rx, clock) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = reset_device(mmio);
            Err(err)
        }
    }
}

fn bring_up_nic_sequence<M, C>(
    mmio: &mut M,
    mac: MacAddress,
    tx: NicRingSpec,
    rx: NicRingSpec,
    clock: &mut C,
) -> Result<(), NicBringupError>
where
    M: Mmio + MmioWrite,
    C: FnMut() -> u64,
{
    mask_nic_interrupts(mmio)?;
    set_tipg(mmio)?;
    set_link_up(mmio)?;
    wait_link_up(mmio, clock, NIC_LINK_TIMEOUT_NANOS)?;
    program_receive_address(mmio, mac)?;
    program_rx_ring(mmio, rx)?;
    program_tx_ring(mmio, tx)?;
    enable_receiver(mmio)?;
    enable_transmitter(mmio)
}

/// Result of one live loopback TX/RX pair (both descriptors reached `DD`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NicLoopbackOutcome {
    /// TX descriptor reported `DD` (device consumed the frame).
    pub tx_done: bool,
    /// RX descriptor reported `DD` (device filled the armed buffer).
    pub rx_done: bool,
    /// Device-written RX frame length.
    pub rx_len: u16,
    /// Device-written RX error bits.
    pub rx_errors: u8,
    /// Descriptor-poll ticks spent servicing this one frame (the TX doorbell
    /// plus both completion polls), in caller `clock` units. Excludes bring-up
    /// and the receiver settle, so it lines up with [`NicBurstOutcome::elapsed`]
    /// which is measured over the burst's service loop only.
    pub service_ticks: u64,
    /// Descriptor polls spent servicing this one frame (TX + RX).
    pub service_polls: u32,
}

#[cfg(test)]
fn poll_tx_done(ring: &[u8], limit: u32) -> Result<bool, NicBringupError> {
    poll_tx_slot(ring, 0, limit).map(|_| true)
}

fn poll_tx_slot(ring: &[u8], slot: usize, limit: u32) -> Result<u32, NicBringupError> {
    for attempt in 0..limit {
        if load_tx_descriptor(ring, slot)?.status & TX_DESC_STATUS_DD != 0 {
            return Ok(attempt + 1);
        }
        core::hint::spin_loop();
    }
    Err(NicBringupError::TxTimeout)
}

#[cfg(test)]
fn poll_rx_done(ring: &[u8], limit: u32) -> Result<RxDescriptor, NicBringupError> {
    poll_rx_slot(ring, 0, limit).map(|(descriptor, _)| descriptor)
}

fn poll_rx_slot(
    ring: &[u8],
    slot: usize,
    limit: u32,
) -> Result<(RxDescriptor, u32), NicBringupError> {
    for attempt in 0..limit {
        let descriptor = load_rx_descriptor(ring, slot)?;
        if descriptor.status & RX_DESC_STATUS_DD != 0 {
            return Ok((descriptor, attempt + 1));
        }
        core::hint::spin_loop();
    }
    Err(NicBringupError::RxTimeout)
}

/// Wall-clock budget for one echoed frame to land in the RX ring during the
/// wire probe (S16 #128).
///
/// Bounded in nanoseconds on the caller's monotonic clock, not in spins, so a
/// peer with real latency/jitter is not misread as a wire drop (REVIEW #1413
/// F1). The peer latency margin is part of this budget; a late echo that
/// arrives after it is still reconciled by the probe's late-echo path.
pub const NIC_WIRE_RX_TIMEOUT_NANOS: u64 = 100_000_000;

/// Hard cap on total RX polls in [`poll_rx_slot_timed`], independent of the
/// clock (REVIEW #1415 nit 2).
///
/// The frozen-clock bound only catches a clock that never moves; a clock that
/// crawls (e.g. one tick per poll) would let the loop run for `timeout_nanos`
/// iterations. This cap guarantees termination for any clock: at a realistic
/// poll cost a 100 ms budget finishes far below it. The live NIC-WIRE
/// witness still feeds a PIT-calibrated TSC-normalized nanosecond clock.
pub const NIC_WIRE_RX_HARD_POLLS: u32 = 16_000_000;

/// Measured cost of one [`poll_rx_slot_timed`] wait (S16 #128 slice2b).
///
/// `polls` counts completed descriptor loads in the wait (including the poll
/// that found `DD`; a ring-load error returns the count of prior completed
/// loads without counting the failed one), and `wait_nanos` is the caller-clock
/// delta across the same wait.
/// The wire outcome accumulates both so the live witness can report the
/// measured `ns/poll` and compare the 100 ms budget against the 16M hard cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RxPollStats {
    polls: u32,
    wait_nanos: u64,
}

/// Poll an RX slot until `DD` is set, the wall-clock budget is spent, the
/// clock stops advancing for `frozen_limit` consecutive polls, or `hard_limit`
/// total polls have run. Returns the wait result plus its measured
/// [`RxPollStats`] on every path, including timeouts and ring-load errors.
///
/// Mirrors [`wait_link_up`]: the nanosecond budget handles a slow peer, the
/// frozen-clock poll bound handles a clock that never advances, and the hard
/// poll cap handles a clock that crawls (REVIEW #1413 F1, REVIEW #1415 nit 2).
/// `descriptor` is reloaded every poll.
fn poll_rx_slot_timed<C>(
    ring: &[u8],
    slot: usize,
    clock: &mut C,
    timeout_nanos: u64,
    frozen_limit: u32,
    hard_limit: u32,
) -> (Result<(RxDescriptor, u32), NicBringupError>, RxPollStats)
where
    C: FnMut() -> u64,
{
    let start = clock();
    let mut last = start;
    let mut stalled: u32 = 0;
    let mut polls: u32 = 0;
    loop {
        let descriptor = match load_rx_descriptor(ring, slot) {
            Ok(descriptor) => descriptor,
            Err(err) => {
                return (
                    Err(err),
                    RxPollStats {
                        polls,
                        wait_nanos: last.saturating_sub(start),
                    },
                );
            }
        };
        if descriptor.status & RX_DESC_STATUS_DD != 0 {
            let end = clock();
            let total = polls.saturating_add(1);
            return (
                Ok((descriptor, total)),
                RxPollStats {
                    polls: total,
                    wait_nanos: end.saturating_sub(start),
                },
            );
        }
        polls = polls.saturating_add(1);
        let now = clock();
        let spent = now.saturating_sub(start);
        if polls >= hard_limit || spent >= timeout_nanos {
            return (
                Err(NicBringupError::RxTimeout),
                RxPollStats {
                    polls,
                    wait_nanos: spent,
                },
            );
        }
        if now == last {
            stalled = stalled.saturating_add(1);
            if stalled >= frozen_limit {
                return (
                    Err(NicBringupError::RxTimeout),
                    RxPollStats {
                        polls,
                        wait_nanos: spent,
                    },
                );
            }
        } else {
            stalled = 0;
        }
        last = now;
        core::hint::spin_loop();
    }
}

/// Poll an RX slot for the whole bound and report whether the device ever set
/// `DD` (rather than failing on a timeout). A disabled receiver must leave the
/// descriptor untouched, so "no `DD` by the end of the bound" is the positive
/// drop evidence and a `DD` is the failure; see [`run_rx_disabled_drop`].
fn poll_rx_until_dd(
    ring: &[u8],
    slot: usize,
    limit: u32,
) -> Result<Option<RxDescriptor>, NicBringupError> {
    for _ in 0..limit {
        let descriptor = load_rx_descriptor(ring, slot)?;
        if descriptor.status & RX_DESC_STATUS_DD != 0 {
            return Ok(Some(descriptor));
        }
        core::hint::spin_loop();
    }
    Ok(None)
}

/// Destination the one-shot loopback frame must use.
///
/// `RAL0`/`RAH0` live at BAR offset `0x5400`, outside the 4-page window the
/// live path maps, so the probe cannot program the NIC's unicast address.
/// `RCTL.BAM` admits a broadcast frame instead (REVIEW #1333 F2).
pub const LOOPBACK_FRAME_DST: MacAddress = MacAddress::BROADCAST;

/// Virtual-milliseconds the live caller must let pass after `enable_receiver`
/// (the `RCTL` write) before the TX tail may be rung.
///
/// QEMU's e1000 arms `flush_queue_timer` for 1000 ms on **every** `RCTL` write
/// and `e1000_can_receive`/`e1000_receive_iov` both refuse while that timer is
/// pending, so a looped-back frame sent right after the receiver is enabled is
/// silently dropped and `DD` never sets (REVIEW #1335 F4). A 1200 ms budget
/// leaves margin; the live caller waits on the PIT, the same
/// `QEMU_CLOCK_VIRTUAL` domain the flush timer uses.
pub const NIC_RX_FLUSH_SETTLE_MS: u32 = 1_200;

/// Wire one TX and one RX descriptor into caller-owned rings, bring the device
/// up in PHY loopback, ring the TX tail, and poll both descriptors to `DD`.
///
/// This is the live slice's checked path. Descriptors are stored through
/// [`store_tx_descriptor_in`]/[`store_rx_descriptor_in`], so each ring slice
/// must be the exact backing `spec` describes. The RX ring arms exactly the one
/// filled descriptor ([`program_rx_ring_with_tail`]), never the zeroed rest of
/// the ring. Both completion polls are bounded; a timeout (or any bring-up
/// failure) resets the device before returning, mirroring [`bring_up_nic`].
///
/// The link is raised and the transceiver put into internal loopback via
/// [`enable_phy_loopback`]: `RCTL.LBM` is a no-op on QEMU's 82540EM (REVIEW
/// #1333 F1). The TX frame must be addressed to [`LOOPBACK_FRAME_DST`] (broadcast)
/// because the receive-address registers are outside the mapped BAR window
/// (REVIEW #1333 F2); a unicast frame is filtered out and `DD` never sets.
///
/// The caller still owns the frames and must free them after inspecting the RX
/// buffer.
///
/// `settle` is invoked once, after `enable_receiver` and before the PHY
/// loopback/TX, and MUST block for at least [`NIC_RX_FLUSH_SETTLE_MS`] of
/// `QEMU_CLOCK_VIRTUAL` time. QEMU's e1000 drops every received frame while its
/// `RCTL`-triggered `flush_queue_timer` is pending, so ringing the tail too soon
/// discards the loopback frame (REVIEW #1335 F4).
#[allow(clippy::too_many_arguments)]
pub fn run_loopback_probe<M, C, S>(
    mmio: &mut M,
    tx: NicRingSpec,
    tx_ring: &mut [u8],
    tx_frame: u64,
    tx_len: u16,
    rx: NicRingSpec,
    rx_ring: &mut [u8],
    rx_buffer: u64,
    rx_len: u16,
    clock: &mut C,
    settle: &mut S,
    poll_limit: u32,
) -> Result<NicLoopbackOutcome, NicBringupError>
where
    M: Mmio + MmioWrite,
    C: FnMut() -> u64,
    S: FnMut(),
{
    if poll_limit == 0 {
        return Err(NicBringupError::BadSlot);
    }
    let tx_descriptor = TxDescriptor {
        buffer_addr: tx_frame,
        length: tx_len,
        cso: 0,
        cmd: TX_DESC_CMD_EOP | TX_DESC_CMD_IFCS | TX_DESC_CMD_RS,
        status: 0,
        css: 0,
        special: 0,
    };
    store_tx_descriptor_in(tx, tx_ring, 0, tx_descriptor)?;
    let rx_descriptor = RxDescriptor {
        buffer_addr: rx_buffer,
        length: rx_len,
        checksum: 0,
        status: 0,
        errors: 0,
        special: 0,
    };
    store_rx_descriptor_in(rx, rx_ring, 0, rx_descriptor)?;

    let bring_up = (|| {
        mask_nic_interrupts(mmio)?;
        set_tipg(mmio)?;
        set_link_up(mmio)?;
        wait_link_up(mmio, clock, NIC_LINK_TIMEOUT_NANOS)?;
        program_rx_ring_with_tail(mmio, rx, 1)?;
        program_tx_ring(mmio, tx)?;
        enable_receiver(mmio)?;
        // The RCTL write above just armed QEMU's 1000 ms flush timer. Do not
        // ring the tail until it has expired or the loopback frame is dropped
        // (REVIEW #1335 F4).
        settle();
        enable_phy_loopback(mmio)?;
        enable_transmitter(mmio)
    })();
    if let Err(err) = bring_up {
        let _ = reset_device(mmio);
        return Err(err);
    }
    // Descriptor 0 was posted above, so the tail advances by exactly one.
    // The service window opens with the doorbell and closes after both polls so
    // it measures the same per-frame work the sustained burst times inside its
    // loop, excluding bring-up and the receiver settle.
    let service_start = clock();
    if !mmio.write_u32(E1000_REG_TDT, 1) {
        let _ = reset_device(mmio);
        return Err(NicBringupError::WriteRefused);
    }

    let tx_polls = match poll_tx_slot(tx_ring, 0, poll_limit) {
        Ok(polls) => polls,
        Err(err) => {
            let _ = reset_device(mmio);
            return Err(err);
        }
    };
    let (completed, rx_polls) = match poll_rx_slot(rx_ring, 0, poll_limit) {
        Ok(result) => result,
        Err(err) => {
            let _ = reset_device(mmio);
            return Err(err);
        }
    };
    let service_ticks = clock().saturating_sub(service_start);
    Ok(NicLoopbackOutcome {
        tx_done: true,
        rx_done: completed.status & RX_DESC_STATUS_DD != 0,
        rx_len: completed.length,
        rx_errors: completed.errors,
        service_ticks,
        service_polls: tx_polls + rx_polls,
    })
}

/// Counted result of one sustained polling burst (S16 residual, board #128).
///
/// `lost` counts attempted frames that did not complete cleanly: a TX/RX
/// timeout, a device RX error, a short/oversized RX length, or an RX magic
/// mismatch. The service stops at the first lost frame (ring state after a
/// drop cannot be trusted to stay slot-aligned) and resets the device, so a
/// partial burst is witnessed with its counts instead of being folded into a
/// bare error token. `elapsed` is in the caller's `clock` units, measured
/// over the service loop only (bring-up, settle and reset excluded).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NicBurstOutcome {
    /// Frames the service attempted (`attempted == rx_ok + lost` on a break,
    /// `== frame_count` on a clean burst).
    pub attempted: u32,
    /// Frames whose TX descriptor reported `DD`.
    pub tx_ok: u32,
    /// Frames received cleanly (DD, no errors, in-range length, magic match).
    pub rx_ok: u32,
    /// Attempted frames that were lost (timeout, error, or content mismatch).
    pub lost: u32,
    /// Summed device RX error bits, plus one per content/length mismatch.
    pub rx_errors: u32,
    /// Total descriptor polls spent in the service loop.
    pub polls: u32,
    /// Service-loop elapsed time in caller `clock` units (saturating).
    pub elapsed: u64,
    /// Service ticks for the first serviced frame (slot 0), measured from the
    /// top of its loop iteration through both completion polls (board #132).
    pub first_frame_ticks: u64,
    /// Summed service ticks for the steady frames (slots `1..frame_count`).
    pub steady_ticks: u64,
    /// Number of steady frames whose ticks were summed (`0` when the burst
    /// serviced only the first frame before stopping).
    pub steady_frames: u32,
    /// Device-written length of the most recent RX completion (0 if none).
    pub last_rx_len: u16,
}

/// Sustained polling service: bring the device up once (same order as
/// [`run_loopback_probe`]), then service `frame_count` sequential TX/RX
/// frames, polling each descriptor to `DD` before ringing the next tail. The
/// descriptor slot advances as `slot % descriptors`, so a burst longer than
/// the ring wraps instead of being refused (board #131). This is the polling
/// alternative to interrupt servicing for the masked-IRQ boot path (board
/// #128): one bring-up and one receiver settle serve the whole burst.
///
/// Every RX slot is pre-armed before the receiver is enabled
/// (`program_rx_ring_with_tail(.., min(frame_count, descriptors - 1))`, all
/// pointing at the one `rx_buffer`; the caller reuses a single TX/RX frame
/// pair across the burst because each frame is inspected before the next is
/// rung). Each wrapped slot is re-armed (`DD` cleared) just before its frame
/// and the RX tail `RDT` is moved to that slot's own index after each
/// completion, keeping an `N - 1` window so the device refills the slot on the
/// next lap (moving it to `index + 1` would collapse the window and stall the
/// next frame). Each received frame must carry `expected_magic` at offset 14
/// with `rx_len` covering it, so a `DD` over the wrong DMA target counts as
/// lost instead of passing.
///
/// `rx_frame` is the backing slice of `rx_buffer`: its address must equal
/// `rx_buffer` and it must cover `rx_len`, the same checked-backing rule the
/// rings use, so the magic check reads the buffer the device DMAs into.
/// `clock` supplies monotonic ticks for the elapsed measurement.
///
/// Hard failures (geometry, bring-up, store, or doorbell) return `Err` after
/// a best-effort [`reset_device`]; a lost frame returns `Ok` with `lost > 0`
/// (device reset best-effort) so the caller can witness the counts. On a
/// clean burst the device is left enabled for the caller to reset, exactly
/// like [`run_loopback_probe`].
#[allow(clippy::too_many_arguments)]
pub fn run_loopback_burst<M, C, S>(
    mmio: &mut M,
    tx: NicRingSpec,
    tx_ring: &mut [u8],
    tx_frame: u64,
    tx_len: u16,
    rx: NicRingSpec,
    rx_ring: &mut [u8],
    rx_buffer: u64,
    rx_frame: &[u8],
    rx_len: u16,
    expected_magic: &[u8],
    frame_count: u32,
    clock: &mut C,
    settle: &mut S,
    poll_limit: u32,
) -> Result<NicBurstOutcome, NicBringupError>
where
    M: Mmio + MmioWrite,
    C: FnMut() -> u64,
    S: FnMut(),
{
    if poll_limit == 0 || frame_count == 0 {
        return Err(NicBringupError::BadSlot);
    }
    if expected_magic.is_empty()
        || (tx_len as usize) < 14 + expected_magic.len()
        || rx_len < tx_len
        || rx_frame.len() < (rx_len as usize)
    {
        return Err(NicBringupError::BadSlot);
    }
    if rx_frame.as_ptr() as u64 != rx_buffer {
        return Err(NicBringupError::RingBackingMismatch);
    }
    let tx_descriptors = tx.descriptors() as usize;
    let rx_descriptors = rx.descriptors() as usize;
    for slot in 0..(frame_count as usize).min(rx_descriptors) {
        store_rx_descriptor_in(
            rx,
            rx_ring,
            slot,
            RxDescriptor {
                buffer_addr: rx_buffer,
                length: rx_len,
                checksum: 0,
                status: 0,
                errors: 0,
                special: 0,
            },
        )?;
    }

    let bring_up = (|| {
        mask_nic_interrupts(mmio)?;
        set_tipg(mmio)?;
        set_link_up(mmio)?;
        wait_link_up(mmio, clock, NIC_LINK_TIMEOUT_NANOS)?;
        let initial_tail = (frame_count as usize).min(rx_descriptors - 1) as u32;
        program_rx_ring_with_tail(mmio, rx, initial_tail)?;
        program_tx_ring(mmio, tx)?;
        enable_receiver(mmio)?;
        settle();
        enable_phy_loopback(mmio)?;
        enable_transmitter(mmio)
    })();
    if let Err(err) = bring_up {
        let _ = reset_device(mmio);
        return Err(err);
    }

    let mut outcome = NicBurstOutcome {
        attempted: 0,
        tx_ok: 0,
        rx_ok: 0,
        lost: 0,
        rx_errors: 0,
        polls: 0,
        elapsed: 0,
        first_frame_ticks: 0,
        steady_ticks: 0,
        steady_frames: 0,
        last_rx_len: 0,
    };
    let start = clock();
    for slot in 0..frame_count {
        outcome.attempted += 1;
        let frame_start = clock();
        let index = slot as usize % tx_descriptors;
        let rx_index = slot as usize % rx_descriptors;
        // Re-arm the RX descriptor before this frame: after a wrap it still
        // carries the previous lap's DD, which would be misread as a fresh
        // completion (board #131).
        if let Err(err) = store_rx_descriptor_in(
            rx,
            rx_ring,
            rx_index,
            RxDescriptor {
                buffer_addr: rx_buffer,
                length: rx_len,
                checksum: 0,
                status: 0,
                errors: 0,
                special: 0,
            },
        ) {
            let _ = reset_device(mmio);
            return Err(err);
        }
        let tx_descriptor = TxDescriptor {
            buffer_addr: tx_frame,
            length: tx_len,
            cso: 0,
            cmd: TX_DESC_CMD_EOP | TX_DESC_CMD_IFCS | TX_DESC_CMD_RS,
            status: 0,
            css: 0,
            special: 0,
        };
        if let Err(err) = store_tx_descriptor_in(tx, tx_ring, index, tx_descriptor) {
            let _ = reset_device(mmio);
            return Err(err);
        }
        let tx_tail = ((index + 1) % tx_descriptors) as u32;
        if !mmio.write_u32(E1000_REG_TDT, tx_tail) {
            let _ = reset_device(mmio);
            return Err(NicBringupError::WriteRefused);
        }
        match poll_tx_slot(tx_ring, index, poll_limit) {
            Ok(polls) => {
                outcome.polls += polls;
                outcome.tx_ok += 1;
            }
            Err(NicBringupError::TxTimeout) => {
                outcome.polls += poll_limit;
                outcome.lost += 1;
                break;
            }
            Err(err) => {
                let _ = reset_device(mmio);
                return Err(err);
            }
        }
        match poll_rx_slot(rx_ring, rx_index, poll_limit) {
            Ok((completed, polls)) => {
                outcome.polls += polls;
                // Return the just-serviced buffer to the device by moving the RX
                // tail to this slot's own index. With `RDH == rx_index + 1`, that
                // leaves an `N - 1`-descriptor window (`{rx_index + 1 ..= rx_index
                // - 1}`) which re-admits `rx_index` after one full lap. Setting
                // the tail to `rx_index + 1` instead collapses the window to zero
                // (`RDH == RDT`), so the device stops refilling and the very next
                // frame times out -- the live NIC-SVC `tx=2 rx=1` regression.
                let rdt = rx_index;
                if !mmio.write_u32(E1000_REG_RDT, rdt as u32) {
                    let _ = reset_device(mmio);
                    return Err(NicBringupError::WriteRefused);
                }
                outcome.last_rx_len = completed.length;
                let magic_ok = completed.length as usize >= 14 + expected_magic.len()
                    && rx_frame[14..14 + expected_magic.len()] == *expected_magic;
                if completed.errors != 0 {
                    outcome.rx_errors += u32::from(completed.errors);
                    outcome.lost += 1;
                    break;
                }
                if completed.length < tx_len || completed.length > rx_len || !magic_ok {
                    outcome.rx_errors += 1;
                    outcome.lost += 1;
                    break;
                }
                outcome.rx_ok += 1;
                let frame_ticks = clock().saturating_sub(frame_start);
                if slot == 0 {
                    outcome.first_frame_ticks = frame_ticks;
                } else {
                    outcome.steady_ticks = outcome.steady_ticks.saturating_add(frame_ticks);
                    outcome.steady_frames += 1;
                }
            }
            Err(NicBringupError::RxTimeout) => {
                outcome.polls += poll_limit;
                outcome.lost += 1;
                break;
            }
            Err(err) => {
                let _ = reset_device(mmio);
                return Err(err);
            }
        }
    }
    outcome.elapsed = clock().saturating_sub(start);
    if outcome.lost > 0 {
        let _ = reset_device(mmio);
    }
    Ok(outcome)
}

/// Result of the wire packet-loss probe (S16 #128).
///
/// Unlike [`NicBurstOutcome`] the service does not stop at the first miss: the
/// peer deliberately drops the frames in the injected set `D`, so a missing
/// echo is expected and the loop must keep sending the remaining frames to
/// prove recovery after a drop. `missing_mask` records which sequence numbers
/// never echoed; the witness compares it against the structural `D`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NicWireOutcome {
    /// Frames the probe attempted.
    pub attempted: u32,
    /// Frames whose TX descriptor reached `DD`.
    pub tx_ok: u32,
    /// Frames whose echo came back with the matching magic and sequence byte.
    pub rx_ok: u32,
    /// Bit `i` set when frame `i` got no echo within the RX poll bound.
    pub missing_mask: u32,
    /// Count of RX completions that failed the error/length/magic/sequence
    /// check (a nonzero value means the wire path produced bad data, not a
    /// permitted drop).
    pub errors: u32,
    /// True when a frame sent after a missing slot was echoed back, proving
    /// the receiver did not stall after the drop.
    pub recovered: bool,
    /// Total RX poll iterations spent across every wait in the probe (S16 #128
    /// slice2b). A frame that echoes immediately costs one poll; a timed-out
    /// frame costs the whole budget's worth of polls. With `rx_wait_nanos`
    /// this gives the measured `ns/poll` the live witness reports to justify
    /// [`NIC_WIRE_RX_HARD_POLLS`].
    pub rx_polls: u32,
    /// Total nanoseconds spent inside RX waits, summed over every frame from
    /// the clock handed to [`run_wire_loss_probe`] (S16 #128 slice2b).
    pub rx_wait_nanos: u64,
}

/// Run the live wire packet-loss probe: bring the receiver up WITHOUT PHY
/// loopback, program the MAC into `RAL0`/`RAH0`, then send `frame_count`
/// sequential frames whose payload is `magic || seq` at offset 14. Each frame
/// waits for its TX completion and, when a well-formed echo arrives (the peer
/// swaps the Ethernet addresses and returns everything not in the injected drop
/// set), for the next RX descriptor. The RX wait is bounded by
/// [`NIC_WIRE_RX_TIMEOUT_NANOS`] on `clock` (peer latency/jitter margin is
/// inside that budget); `poll_limit` is only the frozen-clock termination
/// guard, matching [`wait_link_up`]. A timeout records the frame in
/// `missing_mask` and continues; a malformed or unexpected completion counts
/// as `errors` and stops the loop fail-closed.
///
/// A late echo of a frame that already timed out is recognised by its sequence
/// byte: it clears that bit in `missing_mask`, is counted as `rx_ok`, and the
/// probe keeps waiting for the current frame instead of misreading the stale
/// completion as a sequence error (REVIEW #1413 F1). Only a structurally bad
/// frame or an echo that is neither the current frame nor a still-missing
/// earlier frame is an error.
///
/// `recovered` is computed after the loop: it is true when at least one frame
/// echoed (`rx_ok > 0`) in a run that also recorded missing slots, proving the
/// receiver did not go mute after a drop. A drop set that contains only the
/// final sequence therefore still reports `recovered = true` (REVIEW #1413 F3).
///
/// Reset contract: bring-up failures and fatal I/O errors attempt a
/// best-effort reset before returning `Err` (a refused reset there is
/// discarded, matching [`bring_up_nic`]). On `Ok`, any `errors > 0` or
/// `missing_mask != 0` attempts a best-effort reset before returning so a
/// failed or lossy probe does not leave an enabled NIC with an armed/dirty
/// ring; a clean echo-all run leaves the device up (REVIEW #1413 F2). Because
/// the reset is best-effort, the live caller re-runs [`reset_device`] after
/// the probe and fails closed (`ResetFailed`) if that explicit reset is
/// refused (REVIEW #1415 nit 1).
///
/// The RX ring pre-arms one descriptor per frame (only the RX head advances on
/// a completion, so a dropped frame consumes no slot); the tail roll matches
/// [`run_loopback_burst`]. `tx_frame_buf` must be the backing slice of
/// `tx_frame` and carry `magic` at offset 14; the probe writes only the
/// sequence byte. `settle` MUST block for at least [`NIC_RX_FLUSH_SETTLE_MS`]
/// of `QEMU_CLOCK_VIRTUAL` time (same QEMU `RCTL` flush-timer rule as the
/// loopback probes).
#[allow(clippy::too_many_arguments)]
pub fn run_wire_loss_probe<M, C, S>(
    mmio: &mut M,
    mac: MacAddress,
    tx: NicRingSpec,
    tx_ring: &mut [u8],
    tx_frame: u64,
    tx_frame_buf: &mut [u8],
    tx_len: u16,
    rx: NicRingSpec,
    rx_ring: &mut [u8],
    rx_buffer: u64,
    rx_frame: &[u8],
    rx_len: u16,
    magic: &[u8],
    frame_count: u32,
    clock: &mut C,
    settle: &mut S,
    poll_limit: u32,
) -> Result<NicWireOutcome, NicBringupError>
where
    M: Mmio + MmioWrite,
    C: FnMut() -> u64,
    S: FnMut(),
{
    let tx_descriptors = tx.descriptors() as usize;
    let rx_descriptors = rx.descriptors() as usize;
    let seq_offset = 14 + magic.len();
    if poll_limit == 0
        || frame_count == 0
        || frame_count > 32
        || (frame_count as usize) > tx_descriptors
        || (frame_count as usize) > rx_descriptors
    {
        return Err(NicBringupError::BadSlot);
    }
    if magic.is_empty()
        || seq_offset >= tx_len as usize
        || tx_frame_buf.len() < tx_len as usize
        || tx_frame_buf.as_ptr() as u64 != tx_frame
        || rx_frame.len() < rx_len as usize
        || rx_frame.as_ptr() as u64 != rx_buffer
        || rx_len < tx_len
    {
        return Err(NicBringupError::BadSlot);
    }
    for slot in 0..frame_count as usize {
        store_rx_descriptor_in(
            rx,
            rx_ring,
            slot,
            RxDescriptor {
                buffer_addr: rx_buffer,
                length: rx_len,
                checksum: 0,
                status: 0,
                errors: 0,
                special: 0,
            },
        )?;
    }

    let bring_up = (|| {
        mask_nic_interrupts(mmio)?;
        set_tipg(mmio)?;
        set_link_up(mmio)?;
        wait_link_up(mmio, clock, NIC_LINK_TIMEOUT_NANOS)?;
        program_receive_address(mmio, mac)?;
        let initial_tail = (frame_count as usize).min(rx_descriptors - 1) as u32;
        program_rx_ring_with_tail(mmio, rx, initial_tail)?;
        program_tx_ring(mmio, tx)?;
        enable_receiver(mmio)?;
        settle();
        // NO enable_phy_loopback here: wire mode must reach the peer.
        enable_transmitter(mmio)
    })();
    if let Err(err) = bring_up {
        let _ = reset_device(mmio);
        return Err(err);
    }

    let mut outcome = NicWireOutcome {
        attempted: 0,
        tx_ok: 0,
        rx_ok: 0,
        missing_mask: 0,
        errors: 0,
        recovered: false,
        rx_polls: 0,
        rx_wait_nanos: 0,
    };
    let mut rx_next = 0usize;
    'frames: for seq in 0..frame_count {
        outcome.attempted += 1;
        let tx_index = seq as usize % tx_descriptors;
        tx_frame_buf[seq_offset] = seq as u8;
        let tx_descriptor = TxDescriptor {
            buffer_addr: tx_frame,
            length: tx_len,
            cso: 0,
            cmd: TX_DESC_CMD_EOP | TX_DESC_CMD_IFCS | TX_DESC_CMD_RS,
            status: 0,
            css: 0,
            special: 0,
        };
        if let Err(err) = store_tx_descriptor_in(tx, tx_ring, tx_index, tx_descriptor) {
            let _ = reset_device(mmio);
            return Err(err);
        }
        let tx_tail = ((tx_index + 1) % tx_descriptors) as u32;
        if !mmio.write_u32(E1000_REG_TDT, tx_tail) {
            let _ = reset_device(mmio);
            return Err(NicBringupError::WriteRefused);
        }
        match poll_tx_slot(tx_ring, tx_index, poll_limit) {
            Ok(_) => outcome.tx_ok += 1,
            Err(err) => {
                let _ = reset_device(mmio);
                return Err(err);
            }
        }
        'wait: loop {
            let rx_index = rx_next % rx_descriptors;
            let (polled, stats) = poll_rx_slot_timed(
                rx_ring,
                rx_index,
                clock,
                NIC_WIRE_RX_TIMEOUT_NANOS,
                poll_limit,
                NIC_WIRE_RX_HARD_POLLS,
            );
            outcome.rx_polls = outcome.rx_polls.saturating_add(stats.polls);
            outcome.rx_wait_nanos = outcome.rx_wait_nanos.saturating_add(stats.wait_nanos);
            match polled {
                Ok((completed, _)) => {
                    let length = completed.length as usize;
                    let structural_ok = completed.errors == 0
                        && length > seq_offset
                        && length <= rx_len as usize
                        && rx_frame[14..seq_offset] == *magic;
                    if !structural_ok {
                        outcome.errors += 1;
                        break 'frames;
                    }
                    let echoed_seq = rx_frame[seq_offset] as u32;
                    if !mmio.write_u32(E1000_REG_RDT, rx_index as u32) {
                        let _ = reset_device(mmio);
                        return Err(NicBringupError::WriteRefused);
                    }
                    rx_next += 1;
                    if echoed_seq == seq {
                        outcome.rx_ok += 1;
                        break 'wait;
                    }
                    if echoed_seq < seq && (outcome.missing_mask >> echoed_seq) & 1 != 0 {
                        // Late echo of a frame that already timed out: it was
                        // on the wire after all, so clear the miss and keep
                        // waiting for the current frame in the next slot.
                        outcome.missing_mask &= !(1 << echoed_seq);
                        outcome.rx_ok += 1;
                        continue 'wait;
                    }
                    outcome.errors += 1;
                    break 'frames;
                }
                Err(NicBringupError::RxTimeout) => {
                    outcome.missing_mask |= 1 << seq;
                    break 'wait;
                }
                Err(err) => {
                    let _ = reset_device(mmio);
                    return Err(err);
                }
            }
        }
    }
    outcome.recovered = outcome.missing_mask != 0 && outcome.rx_ok > 0;
    if outcome.errors > 0 || outcome.missing_mask != 0 {
        let _ = reset_device(mmio);
    }
    Ok(outcome)
}

/// Seam between interrupt delivery and the IRQ-driven RX service loop
/// (S16 residual #128/#134).
///
/// The task loop calls [`take_irq`](Self::take_irq) at each wait step.
/// Returning `Some(icr)` models the CPU taking the NIC vector: the handler has
/// claimed that raw `ICR` value and hands it to the loop to record via
/// [`RxIrqCounter::record_isr`]. Returning `None` means no interrupt arrived at
/// this step. A device that fills `DD` without raising its line still times out
/// (fail-closed), which is what separates this loop from the descriptor-polling
/// [`run_loopback_burst`].
pub trait NicIrqSource {
    /// Raw `ICR` value delivered since the last call, if any.
    fn take_irq(&mut self) -> Option<u32>;
}

/// One wait step of the interrupt-driven RX loop (S16 #135).
///
/// Abstracts who owns the ISR-recorded completion counter:
/// - the host/in-memory side adapts a [`NicIrqSource`] + [`RxIrqCounter`] via
///   [`NicIrqSourceWait`] (record the delivered raw `ICR`, then drain);
/// - the live guest side ([`NicIrqLiveWait`]) drains the shared
///   [`NicIrqState`] the vector ISR already recorded into, masking interrupts
///   around the drain and re-enabling them for the next delivery.
///
/// `poll` returns `true` when it observes (and consumes) at least one pending
/// RX completion. The loop treats a full `poll_limit` of `false` as a lost
/// frame, so a missing interrupt line fails closed instead of hanging.
pub trait NicIrqWait {
    /// One bounded wait step; `true` when an RX completion was pending.
    fn poll(&mut self) -> bool;
    /// Total completions recorded so far.
    fn completions(&self) -> u32;
    /// Total non-RX causes claimed so far.
    fn spurious(&self) -> u32;
    /// Prepare one burst after bring-up: clear any stale pending completion
    /// (a leftover from an earlier burst in the same boot) without consuming a
    /// fresh interrupt source, then return the `(completions, spurious)`
    /// baseline the burst's reported counts are measured against (S16 #135,
    /// REVIEW #1401 F2). A bring-up-tail interrupt and a retry in the same
    /// boot are excluded from the delta instead of inflating it.
    fn begin_burst(&mut self) -> (u32, u32);
}

/// Host/in-memory [`NicIrqWait`] adapter (S16 #135): preserves the #134 model
/// where the source hands a raw `ICR` and the wait step records it under the
/// gate before draining the counter.
pub struct NicIrqSourceWait<'a, I: NicIrqSource> {
    counter: &'a RxIrqCounter,
    irq: &'a mut I,
}

impl<'a, I: NicIrqSource> NicIrqSourceWait<'a, I> {
    /// Pair the completion counter with the IRQ delivery source.
    pub fn new(counter: &'a RxIrqCounter, irq: &'a mut I) -> Self {
        Self { counter, irq }
    }
}

impl<I: NicIrqSource> NicIrqWait for NicIrqSourceWait<'_, I> {
    fn poll(&mut self) -> bool {
        if let Some(icr) = self.irq.take_irq() {
            let gate = unsafe { IrqGuard::enter() };
            self.counter.record_isr(&gate, icr);
        }
        let gate = unsafe { IrqGuard::enter() };
        self.counter.take_pending(&gate) > 0
    }

    fn completions(&self) -> u32 {
        self.counter.completions()
    }

    fn spurious(&self) -> u32 {
        self.counter.spurious()
    }

    fn begin_burst(&mut self) -> (u32, u32) {
        let gate = unsafe { IrqGuard::enter() };
        let _ = self.counter.take_pending(&gate);
        (self.counter.completions(), self.counter.spurious())
    }
}

/// Live guest [`NicIrqWait`] over the shared [`NicIrqState`] static (S16 #135).
///
/// The vector ISR body ([`nic_irq_rust`]) already claimed `ICR` and recorded
/// the completion, so a wait step only masks interrupts, drains the pending
/// count under the [`IrqGuard`], and re-enables interrupts for the next
/// delivery. The first `poll` is what raises IF (the caller prepares the
/// state/PIC with interrupts still masked); the caller must `cli` and
/// [`nic_irq_quiesce`] as soon as the burst returns.
#[cfg(not(test))]
#[derive(Debug, Default, Clone, Copy)]
pub struct NicIrqLiveWait;

#[cfg(not(test))]
impl NicIrqWait for NicIrqLiveWait {
    fn poll(&mut self) -> bool {
        // SAFETY: guest IRQ-enabled wait window only. Mask around the shared
        // drain so an ISR cannot interleave between reading and clearing
        // `pending`; end the gate scope BEFORE `sti` so no `IrqGuard` is alive
        // while interrupts are re-enabled (REVIEW #1401 F1), then re-enable so
        // the next frame's interrupt can be delivered.
        let pending = unsafe {
            crate::cpu::cli();
            let pending = {
                let gate = IrqGuard::enter();
                NIC_IRQ_STATE.take_pending(&gate)
            };
            crate::cpu::sti();
            pending
        };
        pending > 0
    }

    fn completions(&self) -> u32 {
        NIC_IRQ_STATE.completions()
    }

    fn spurious(&self) -> u32 {
        NIC_IRQ_STATE.spurious()
    }

    fn begin_burst(&mut self) -> (u32, u32) {
        // SAFETY: guest IRQ-enabled window; mask around the stale drain and
        // leave IF masked so the first `poll` owns the re-enable.
        unsafe {
            crate::cpu::cli();
            {
                let gate = IrqGuard::enter();
                let _ = NIC_IRQ_STATE.take_pending(&gate);
            }
        }
        (NIC_IRQ_STATE.completions(), NIC_IRQ_STATE.spurious())
    }
}

/// Counted result of one interrupt-driven loopback burst (S16 residual #134).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NicIrqBurstOutcome {
    /// Frames attempted.
    pub attempted: u32,
    /// Frames whose TX descriptor reported `DD`.
    pub tx_ok: u32,
    /// Frames received and validated cleanly.
    pub rx_ok: u32,
    /// Attempted frames lost (IRQ wait timeout, error, or content mismatch).
    pub lost: u32,
    /// Wait-loop iterations spent across all frames.
    pub wait_polls: u32,
    /// Completions the ISR recorded into the counter.
    pub irq_completions: u32,
    /// Interrupts claimed whose cause had no RX bit.
    pub spurious: u32,
    /// Device-written length of the most recent RX completion (0 if none).
    pub last_rx_len: u16,
}

/// Interrupt-driven loopback service: same bring-up order as
/// [`run_loopback_burst`], but each frame waits for an ISR-recorded completion
/// through `waiter` (a [`NicIrqWait`]) instead of polling the RX descriptor's
/// `DD` bit. `enable_rx_interrupts` arms the device side at the end of
/// bring-up.
///
/// The wait loop is bounded by `poll_limit`; if the waiter never observes a
/// completion the frame counts as lost and the device resets best-effort, so a
/// missing interrupt line fails closed rather than hanging. Once a completion
/// is drained the descriptor is read once (not spun on) and validated exactly
/// like the polling burst (DD, errors, length, magic, RDT roll).
#[allow(clippy::too_many_arguments)]
pub fn run_loopback_irq_burst<M, C, S, W>(
    mmio: &mut M,
    tx: NicRingSpec,
    tx_ring: &mut [u8],
    tx_frame: u64,
    tx_len: u16,
    rx: NicRingSpec,
    rx_ring: &mut [u8],
    rx_buffer: u64,
    rx_frame: &[u8],
    rx_len: u16,
    expected_magic: &[u8],
    frame_count: u32,
    clock: &mut C,
    settle: &mut S,
    poll_limit: u32,
    waiter: &mut W,
) -> Result<NicIrqBurstOutcome, NicBringupError>
where
    M: Mmio + MmioWrite,
    C: FnMut() -> u64,
    S: FnMut(),
    W: NicIrqWait,
{
    if poll_limit == 0 || frame_count == 0 {
        return Err(NicBringupError::BadSlot);
    }
    if expected_magic.is_empty()
        || (tx_len as usize) < 14 + expected_magic.len()
        || rx_len < tx_len
        || rx_frame.len() < (rx_len as usize)
    {
        return Err(NicBringupError::BadSlot);
    }
    if rx_frame.as_ptr() as u64 != rx_buffer {
        return Err(NicBringupError::RingBackingMismatch);
    }
    let tx_descriptors = tx.descriptors() as usize;
    let rx_descriptors = rx.descriptors() as usize;
    for slot in 0..(frame_count as usize).min(rx_descriptors) {
        store_rx_descriptor_in(
            rx,
            rx_ring,
            slot,
            RxDescriptor {
                buffer_addr: rx_buffer,
                length: rx_len,
                checksum: 0,
                status: 0,
                errors: 0,
                special: 0,
            },
        )?;
    }

    let bring_up = (|| {
        mask_nic_interrupts(mmio)?;
        set_tipg(mmio)?;
        set_link_up(mmio)?;
        wait_link_up(mmio, clock, NIC_LINK_TIMEOUT_NANOS)?;
        let initial_tail = (frame_count as usize).min(rx_descriptors - 1) as u32;
        program_rx_ring_with_tail(mmio, rx, initial_tail)?;
        program_tx_ring(mmio, tx)?;
        enable_receiver(mmio)?;
        settle();
        enable_phy_loopback(mmio)?;
        enable_transmitter(mmio)?;
        enable_rx_interrupts(mmio)
    })();
    if let Err(err) = bring_up {
        let _ = reset_device(mmio);
        return Err(err);
    }

    // S16 #135 (REVIEW #1401 F2): clear any stale pending completion and take
    // a per-burst baseline so a retry in one boot or a bring-up-tail interrupt
    // cannot inflate the counts or wake the first frame early.
    let (base_completions, base_spurious) = waiter.begin_burst();

    let mut outcome = NicIrqBurstOutcome {
        attempted: 0,
        tx_ok: 0,
        rx_ok: 0,
        lost: 0,
        wait_polls: 0,
        irq_completions: 0,
        spurious: 0,
        last_rx_len: 0,
    };
    for slot in 0..frame_count {
        outcome.attempted += 1;
        let index = slot as usize % tx_descriptors;
        let rx_index = slot as usize % rx_descriptors;
        if let Err(err) = store_rx_descriptor_in(
            rx,
            rx_ring,
            rx_index,
            RxDescriptor {
                buffer_addr: rx_buffer,
                length: rx_len,
                checksum: 0,
                status: 0,
                errors: 0,
                special: 0,
            },
        ) {
            let _ = reset_device(mmio);
            return Err(err);
        }
        let tx_descriptor = TxDescriptor {
            buffer_addr: tx_frame,
            length: tx_len,
            cso: 0,
            cmd: TX_DESC_CMD_EOP | TX_DESC_CMD_IFCS | TX_DESC_CMD_RS,
            status: 0,
            css: 0,
            special: 0,
        };
        if let Err(err) = store_tx_descriptor_in(tx, tx_ring, index, tx_descriptor) {
            let _ = reset_device(mmio);
            return Err(err);
        }
        let tx_tail = ((index + 1) % tx_descriptors) as u32;
        if !mmio.write_u32(E1000_REG_TDT, tx_tail) {
            let _ = reset_device(mmio);
            return Err(NicBringupError::WriteRefused);
        }
        let mut woke = false;
        for _ in 0..poll_limit {
            outcome.wait_polls += 1;
            if waiter.poll() {
                woke = true;
                break;
            }
            core::hint::spin_loop();
        }
        if !woke {
            outcome.lost += 1;
            break;
        }
        match load_tx_descriptor(tx_ring, index) {
            Ok(descriptor) if descriptor.status & TX_DESC_STATUS_DD != 0 => {
                outcome.tx_ok += 1;
            }
            Ok(_) => {
                outcome.lost += 1;
                break;
            }
            Err(err) => {
                let _ = reset_device(mmio);
                return Err(err);
            }
        }
        let completed = match load_rx_descriptor(rx_ring, rx_index) {
            Ok(descriptor) => descriptor,
            Err(err) => {
                let _ = reset_device(mmio);
                return Err(err);
            }
        };
        if completed.status & RX_DESC_STATUS_DD == 0 {
            outcome.lost += 1;
            break;
        }
        let rdt = rx_index;
        if !mmio.write_u32(E1000_REG_RDT, rdt as u32) {
            let _ = reset_device(mmio);
            return Err(NicBringupError::WriteRefused);
        }
        outcome.last_rx_len = completed.length;
        let magic_ok = completed.length as usize >= 14 + expected_magic.len()
            && rx_frame[14..14 + expected_magic.len()] == *expected_magic;
        if completed.errors != 0 {
            outcome.lost += 1;
            break;
        }
        if completed.length < tx_len || completed.length > rx_len || !magic_ok {
            outcome.lost += 1;
            break;
        }
        outcome.rx_ok += 1;
    }
    outcome.irq_completions = waiter.completions().saturating_sub(base_completions);
    outcome.spurious = waiter.spurious().saturating_sub(base_spurious);
    if outcome.lost > 0 {
        let _ = reset_device(mmio);
    }
    Ok(outcome)
}

/// Per-frame service-cost comparison between one standalone one-shot frame and
/// a shared-bring-up burst of `frames` frames (S16 residual, board #130).
///
/// Both inputs are **service-loop** measurements only (the TX doorbell plus the
/// descriptor polls); bring-up and the receiver settle are excluded from both,
/// so the comparison is per-frame CPU/service work and not a bring-up or settle
/// amortization. The burst now records the first frame (slot 0, cold) separately
/// from the steady frames (`slots 1..`), and the per-frame cost is derived only
/// from `steady_ticks / steady_frames`, excluding slot 0 (board #132). A zero
/// `steady_frames` (slot 0 lost, so there is no steady sample) fails closed:
/// `per_frame_ticks` is 0 and `ok` is false, never divided or claimed.
///
/// `ratio_milli = per_frame_ticks * 1000 / one_ticks` expresses the steady warm
/// per-frame cost relative to the standalone (cold) one-shot frame.
/// `cold_ratio_milli = first_frame_ticks * 1000 / per_frame_ticks` measures how
/// much the burst's cold first frame costs versus a steady frame;
/// `cold_start_dominates` is true when that exceeds
/// [`NIC_COLD_START_DOMINATES_MILLI`], so the caller relabels the per-frame CPU
/// claim instead of attributing a cold-start effect to steady service cost
/// (board #132). `ok` additionally requires a full steady sample
/// (`steady_frames == frames - 1`) and `ratio_milli <=
/// [`NIC_COST_MAX_RATIO_MILLI`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NicServiceCost {
    /// One-shot service-loop ticks for its single (cold) frame.
    pub one_ticks: u64,
    /// One-shot descriptor polls (TX + RX).
    pub one_polls: u32,
    /// Shared-bring-up burst service-loop ticks for all `frames` frames.
    pub shared_ticks: u64,
    /// Shared-bring-up burst descriptor polls for all `frames` frames.
    pub shared_polls: u32,
    /// Frames the shared burst attempted.
    pub frames: u32,
    /// Service ticks of the burst's first frame (slot 0, cold).
    pub first_frame_ticks: u64,
    /// Summed service ticks of the steady frames (slots `1..`).
    pub steady_ticks: u64,
    /// Number of steady frames sampled.
    pub steady_frames: u32,
    /// `steady_ticks / steady_frames` (slot 0 excluded, integer floored).
    pub per_frame_ticks: u64,
    /// `per_frame_ticks * 1000 / one_ticks` (integer per-mille; 1000 == equal).
    pub ratio_milli: u64,
    /// `first_frame_ticks * 1000 / per_frame_ticks` (cold vs steady per-mille).
    pub cold_ratio_milli: u64,
    /// True when the cold first frame costs more than
    /// [`NIC_COLD_START_DOMINATES_MILLI`] per-mille of a steady frame.
    pub cold_start_dominates: bool,
    /// Fail-closed verdict (see the struct docs).
    pub ok: bool,
}

/// Upper bound on `ratio_milli`: the shared path may cost at most twice the
/// one-shot frame per frame before the CPU-overhead claim fails closed.
pub const NIC_COST_MAX_RATIO_MILLI: u64 = 2_000;

/// Threshold on `cold_ratio_milli`: when the burst's cold first frame costs
/// more than twice a steady frame, cold-start dominates and the per-frame CPU
/// claim is relabeled instead of comparing cold against warm (board #132).
pub const NIC_COLD_START_DOMINATES_MILLI: u64 = 2_000;

/// Compute the [`NicServiceCost`] verdict from the service-loop arms. Pure and
/// saturating, so the live witness and its host negatives share one rule.
#[allow(clippy::too_many_arguments)]
pub fn measure_service_cost(
    one_ticks: u64,
    one_polls: u32,
    shared_ticks: u64,
    shared_polls: u32,
    frames: u32,
    first_frame_ticks: u64,
    steady_ticks: u64,
    steady_frames: u32,
) -> NicServiceCost {
    let per_frame_ticks = steady_ticks
        .checked_div(u64::from(steady_frames))
        .unwrap_or(0);
    let ratio_milli = per_frame_ticks
        .saturating_mul(1_000)
        .checked_div(one_ticks)
        .unwrap_or(0);
    let cold_ratio_milli = first_frame_ticks
        .saturating_mul(1_000)
        .checked_div(per_frame_ticks)
        .unwrap_or(0);
    let cold_start_dominates = first_frame_ticks > 0
        && per_frame_ticks > 0
        && cold_ratio_milli > NIC_COLD_START_DOMINATES_MILLI;
    let full_steady_sample = frames > 0 && steady_frames == frames.saturating_sub(1);
    let ok = one_ticks > 0
        && one_polls > 0
        && shared_ticks > 0
        && shared_polls > 0
        && frames > 0
        && first_frame_ticks > 0
        && steady_frames > 0
        && steady_ticks > 0
        && per_frame_ticks > 0
        && full_steady_sample
        && ratio_milli <= NIC_COST_MAX_RATIO_MILLI;
    NicServiceCost {
        one_ticks,
        one_polls,
        shared_ticks,
        shared_polls,
        frames,
        first_frame_ticks,
        steady_ticks,
        steady_frames,
        per_frame_ticks,
        ratio_milli,
        cold_ratio_milli,
        cold_start_dominates,
        ok,
    }
}

/// Counted result of the RX-disabled drop witness (S16 residual, board #129).
///
/// `rctl_en_before_disable` is the real MMIO readback of `RCTL.EN` right after
/// the receiver was enabled; `rctl_en_after_disable` is the real readback after
/// `RCTL.EN` was cleared. Both are measured, never intended values: a write
/// that did not stick shows up here instead of dressing a live receiver as a
/// drop. The negative frame's outcome is `tx_done` (the device consumed it) vs
/// `rx_dd`/`rx_accepted` (a disabled receiver never fills the armed
/// descriptor); the positive control is `positive_*`, the same frame sent
/// again after `RCTL.EN` is restored, which proves the loopback path itself was
/// alive throughout so the negative can be attributed to `EN=0` alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NicRxdDropOutcome {
    /// `RCTL.EN` read back after the enable write (expected `true`).
    pub rctl_en_before_disable: bool,
    /// `RCTL.EN` read back after the disable write (expected `false`).
    pub rctl_en_after_disable: bool,
    /// TX descriptor reported `DD` for the negative frame.
    pub tx_done: bool,
    /// The negative frame's RX descriptor had `DD` set.
    pub rx_dd: bool,
    /// The negative frame was received AND carried `expected_magic`.
    pub rx_accepted: bool,
    /// Device-written RX error bits for the negative frame (0 if no `DD`).
    pub rx_errors: u8,
    /// TX descriptor reported `DD` for the after-positive frame.
    pub positive_tx_done: bool,
    /// The after-positive frame's RX descriptor had `DD` set.
    pub positive_rx_done: bool,
    /// The after-positive frame was received AND carried `expected_magic`.
    pub positive_accepted: bool,
    /// Device-written length of the after-positive RX completion.
    pub positive_len: u16,
    /// Device-written RX error bits for the after-positive frame.
    pub positive_errors: u8,
}

impl NicRxdDropOutcome {
    /// The falsifiable pass line: the receiver was really enabled then really
    /// disabled, the device consumed the dropped frame's TX, the armed RX
    /// descriptor stayed untouched with no RX error bits, and the identical
    /// frame was received after re-enabling the receiver. Any deviation — a
    /// disable write that did not stick, an RX completion while disabled, a TX
    /// timeout, or a positive that never landed — fails.
    pub fn passed(&self) -> bool {
        self.rctl_en_before_disable
            && !self.rctl_en_after_disable
            && self.tx_done
            && !self.rx_dd
            && !self.rx_accepted
            && self.rx_errors == 0
            && self.positive_tx_done
            && self.positive_rx_done
            && self.positive_accepted
            && self.positive_errors == 0
    }
}

/// True-dropped-frame witness: prove that clearing `RCTL.EN` drops a frame the
/// device otherwise loops back, bracketed by a genuine enable/disable transition
/// and an after-positive.
///
/// This is the falsifiable replacement for inferring a drop from "no RX
/// completion" (an RX timeout leaves `err=0`, exactly like a real drop, so
/// absence alone is not evidence — REVIEW #1357). The sequence is:
///
/// 1. Bring the device up, arm the RX ring, enable TX and PHY loopback, and
///    enable the receiver as [`run_loopback_probe`] does.
/// 2. Read `RCTL.EN` back (must be set), then clear it and read it back again
///    (must be clear). This is an *enabled-then-disabled* receiver, not a
///    never-enabled one.
/// 3. After `settle`, send the identical broadcast frame and poll TX to `DD`;
///    the armed RX descriptor must stay `DD=0` with no RX error bits.
/// 4. After `settle`, restore `RCTL.EN` and re-send the identical frame; the
///    RX descriptor must now complete with `expected_magic`. Without this
///    after-positive the negative is not attributable to `EN=0`.
///
/// `settle` is called once after the disable write and once after the
/// re-enable write; both MUST block at least [`NIC_RX_FLUSH_SETTLE_MS`] of
/// `QEMU_CLOCK_VIRTUAL` time so QEMU's `RCTL`-armed flush timer is not itself
/// the reason a frame is dropped (REVIEW #1335 F4). `rx_frame` is the backing
/// slice of `rx_buffer` (same checked-backing rule as the rings) so the magic
/// check reads the bytes the device DMAs into. The device is reset before
/// returning, so it never points at caller frames after this function.
#[allow(clippy::too_many_arguments)]
pub fn run_rx_disabled_drop<M, C, S>(
    mmio: &mut M,
    tx: NicRingSpec,
    tx_ring: &mut [u8],
    tx_frame: u64,
    tx_len: u16,
    rx: NicRingSpec,
    rx_ring: &mut [u8],
    rx_buffer: u64,
    rx_frame: &[u8],
    rx_len: u16,
    expected_magic: &[u8],
    clock: &mut C,
    settle: &mut S,
    poll_limit: u32,
) -> Result<NicRxdDropOutcome, NicBringupError>
where
    M: Mmio + MmioWrite,
    C: FnMut() -> u64,
    S: FnMut(),
{
    if poll_limit == 0 || tx.descriptors() < 2 || rx.descriptors() < 2 {
        return Err(NicBringupError::BadSlot);
    }
    if expected_magic.is_empty()
        || (tx_len as usize) < 14 + expected_magic.len()
        || rx_len < tx_len
        || rx_frame.len() < (rx_len as usize)
    {
        return Err(NicBringupError::BadSlot);
    }
    if rx_frame.as_ptr() as u64 != rx_buffer {
        return Err(NicBringupError::RingBackingMismatch);
    }

    let tx_descriptor = TxDescriptor {
        buffer_addr: tx_frame,
        length: tx_len,
        cso: 0,
        cmd: TX_DESC_CMD_EOP | TX_DESC_CMD_IFCS | TX_DESC_CMD_RS,
        status: 0,
        css: 0,
        special: 0,
    };
    store_tx_descriptor_in(tx, tx_ring, 0, tx_descriptor)?;
    store_rx_descriptor_in(
        rx,
        rx_ring,
        0,
        RxDescriptor {
            buffer_addr: rx_buffer,
            length: rx_len,
            checksum: 0,
            status: 0,
            errors: 0,
            special: 0,
        },
    )?;

    let outcome = (|| -> Result<NicRxdDropOutcome, NicBringupError> {
        mask_nic_interrupts(mmio)?;
        set_tipg(mmio)?;
        set_link_up(mmio)?;
        wait_link_up(mmio, clock, NIC_LINK_TIMEOUT_NANOS)?;
        program_rx_ring_with_tail(mmio, rx, 1)?;
        program_tx_ring(mmio, tx)?;
        enable_transmitter(mmio)?;
        enable_phy_loopback(mmio)?;

        // Enabled-then-disabled: prove the enable stuck, then clear it. This
        // readback is deliberately un-settled (read immediately after the EN
        // write, before the flush timer is allowed to expire): it only proves
        // the RCTL.EN bit was written, not that the receiver is ready to DMA.
        // The settle below belongs to the *disable* transition.
        enable_receiver(mmio)?;
        let before = mmio
            .read_u32(E1000_REG_RCTL)
            .ok_or(NicBringupError::ReadRefused)?;
        let rctl_en_before_disable = before & E1000_RCTL_EN != 0;
        if !rctl_en_before_disable {
            // The enable write did not take: a later "no RX" is not a drop.
            return Err(NicBringupError::ReadRefused);
        }
        disable_receiver(mmio)?;
        // The disable RCTL write re-arms QEMU's flush timer; wait it out so the
        // only remaining reason the frame is not received is RCTL.EN=0.
        settle();
        let after = mmio
            .read_u32(E1000_REG_RCTL)
            .ok_or(NicBringupError::ReadRefused)?;
        let rctl_en_after_disable = after & E1000_RCTL_EN != 0;

        // Negative: the frame leaves the device, but a disabled receiver must
        // never fill the armed RX descriptor.
        if !mmio.write_u32(E1000_REG_TDT, 1) {
            return Err(NicBringupError::WriteRefused);
        }
        let tx_done = match poll_tx_slot(tx_ring, 0, poll_limit) {
            Ok(_) => true,
            Err(NicBringupError::TxTimeout) => false,
            Err(err) => return Err(err),
        };
        let negative = if tx_done {
            poll_rx_until_dd(rx_ring, 0, poll_limit)?
        } else {
            None
        };
        let (rx_dd, rx_errors, rx_accepted) = match negative {
            Some(descriptor) => {
                let magic_ok = descriptor.length as usize >= 14 + expected_magic.len()
                    && rx_frame[14..14 + expected_magic.len()] == *expected_magic;
                (true, descriptor.errors, descriptor.errors == 0 && magic_ok)
            }
            None => (false, 0, false),
        };

        // After-positive: restore the receiver, settle, and re-send the same
        // frame. Only when this lands can the negative be attributed to EN=0.
        // The RX ring head (descriptor slot 0) is reused as-is: the disabled
        // receiver left it unfilled (DD=0), so it is still armed for this
        // positive - no re-store is needed, only the TX tail is advanced past
        // the freshly re-armed TX slot 1.
        let mut positive_tx_done = false;
        let mut positive_rx_done = false;
        let mut positive_accepted = false;
        let mut positive_len = 0u16;
        let mut positive_errors = 0u8;
        if !rctl_en_after_disable {
            enable_receiver(mmio)?;
            settle();
            store_tx_descriptor_in(tx, tx_ring, 1, tx_descriptor)?;
            if !mmio.write_u32(E1000_REG_TDT, 2) {
                return Err(NicBringupError::WriteRefused);
            }
            positive_tx_done = match poll_tx_slot(tx_ring, 1, poll_limit) {
                Ok(_) => true,
                Err(NicBringupError::TxTimeout) => false,
                Err(err) => return Err(err),
            };
            if positive_tx_done {
                match poll_rx_slot(rx_ring, 0, poll_limit) {
                    Ok((descriptor, _)) => {
                        positive_rx_done = descriptor.status & RX_DESC_STATUS_DD != 0;
                        positive_len = descriptor.length;
                        positive_errors = descriptor.errors;
                        let magic_ok = descriptor.length as usize >= 14 + expected_magic.len()
                            && rx_frame[14..14 + expected_magic.len()] == *expected_magic;
                        positive_accepted = positive_rx_done && positive_errors == 0 && magic_ok;
                    }
                    Err(NicBringupError::RxTimeout) => {}
                    Err(err) => return Err(err),
                }
            }
        }

        Ok(NicRxdDropOutcome {
            rctl_en_before_disable,
            rctl_en_after_disable,
            tx_done,
            rx_dd,
            rx_accepted,
            rx_errors,
            positive_tx_done,
            positive_rx_done,
            positive_accepted,
            positive_len,
            positive_errors,
        })
    })();

    match outcome {
        Ok(outcome) => match reset_device(mmio) {
            Ok(()) => Ok(outcome),
            Err(err) => Err(err),
        },
        Err(err) => {
            let _ = reset_device(mmio);
            Err(err)
        }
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

    /// MMIO shim for the identity read: returns `status` at the status offset
    /// only, `None` everywhere else (and `None` for an absent status).
    struct NicRegShim {
        status: Option<u32>,
    }

    impl crate::nvme::provider_sealed::Sealed for NicRegShim {}

    impl crate::nvme::Mmio for NicRegShim {
        const SOURCE: crate::nvme::NvmeSource = crate::nvme::NvmeSource::Fixture;

        fn read_u32(&self, offset: u32) -> Option<u32> {
            if offset == NIC_STATUS_REG_OFFSET {
                self.status
            } else {
                None
            }
        }

        fn read_u64(&self, _offset: u32) -> Option<u64> {
            None
        }
    }

    /// Config dword for a matching network function: vendor 0x8086, device
    /// 0x100e, base class 0x02, revision 0x03, 64-bit BAR0 at 0xfe000000.
    fn nic_config() -> [u32; 6] {
        let mut config = [0u32; 6];
        config[0] = 0x100E_8086; // vendor | device << 16
        config[2] = 0x0200_0003; // class 0x02, subclass 0x00, revision 0x03
        config[4] = 0xFE00_0004; // BAR0 low: memory, 64-bit type
        config[5] = 0; // BAR0 high
        config
    }

    fn nic_ecam(config: [u32; 6]) -> crate::nvme::ConfigShim<6> {
        crate::nvme::ConfigShim::new(Bdf::new(0, 0, 0), config)
    }

    #[test]
    fn find_nic_locates_network_controller() {
        let found = find_nic(&nic_ecam(nic_config())).unwrap();
        assert_eq!(found.bdf, Bdf::new(0, 0, 0));
        assert_eq!(found.bar0, 0xFE00_0000);
        assert_eq!(found.vendor_id, 0x8086);
        assert_eq!(found.device_id, 0x100E);
        assert_eq!(found.class, 0x0200_0003);
    }

    #[test]
    fn find_nic_scans_past_non_network_class() {
        let mut config = nic_config();
        config[2] = 0x0108_0002; // mass-storage NVMe, not a network controller
        assert_eq!(
            find_nic(&nic_ecam(config)),
            Err(NicDiscoveryError::NoController)
        );
    }

    #[test]
    fn find_nic_accepts_32bit_memory_bar() {
        let mut config = nic_config();
        config[4] = 0xE000_0000; // 32-bit memory BAR (type bits 0), no high dword
        let found = find_nic(&nic_ecam(config)).unwrap();
        assert_eq!(found.bar0, 0xE000_0000);
    }

    #[test]
    fn find_nic_rejects_zero_bar() {
        let mut config = nic_config();
        config[4] = 0;
        config[5] = 0;
        assert_eq!(find_nic(&nic_ecam(config)), Err(NicDiscoveryError::BadBar));
    }

    #[test]
    fn find_nic_rejects_io_space_bar() {
        let mut config = nic_config();
        config[4] = 0x0000_E001; // bit 0 set: I/O space, not MMIO
        assert_eq!(find_nic(&nic_ecam(config)), Err(NicDiscoveryError::BadBar));
    }

    #[test]
    fn find_nic_rejects_reserved_bar_type() {
        let mut config = nic_config();
        config[4] = 0xFE00_0002; // 0b01 type: reserved
        assert_eq!(find_nic(&nic_ecam(config)), Err(NicDiscoveryError::BadBar));
    }

    #[test]
    fn find_nic_requires_high_dword_for_64bit_bar() {
        // 64-bit type but the high dword is outside the shim array: fail closed
        // rather than invent the upper address.
        let mut config = [0u32; 5];
        config[0] = 0x100E_8086;
        config[2] = 0x0200_0003;
        config[4] = 0xFE00_0004;
        let ecam = crate::nvme::ConfigShim::new(Bdf::new(0, 0, 0), config);
        assert_eq!(find_nic(&ecam), Err(NicDiscoveryError::EcamUnreadable));
    }

    #[test]
    fn read_nic_identity_reads_status_over_window() {
        let function = find_nic(&nic_ecam(nic_config())).unwrap();
        let identity = read_nic_identity(
            function,
            &NicRegShim {
                status: Some(0xABCD),
            },
        )
        .expect("status dword readable");
        assert_eq!(identity.function, function);
        assert_eq!(identity.status, 0xABCD);
    }

    #[test]
    fn read_nic_identity_fails_closed_when_status_unreadable() {
        let function = find_nic(&nic_ecam(nic_config())).unwrap();
        assert_eq!(
            read_nic_identity(function, &NicRegShim { status: None }),
            Err(NicDiscoveryError::UnreadableStatus)
        );
    }

    #[test]
    fn pci_interrupt_line_uses_only_the_low_byte() {
        // S16 #135: byte 1 is Interrupt Pin (1 for e1000) and must not bleed
        // into the line index; 0x0000_010B is pin 1, line 11.
        assert_eq!(pci_interrupt_line(0x0000_010B), 11);
        assert_eq!(pci_interrupt_line(0x0000_00FF), 0xFF);
        assert_eq!(pci_interrupt_line(0xFFFF_0000), 0);
        assert_eq!(pci_interrupt_pin(0x0000_010B), 1);
        assert_eq!(pci_interrupt_pin(0x0100_000B), 0);
        assert_eq!(pci_interrupt_pin(0x0000_040B), 4);
    }

    #[test]
    fn read_nic_interrupt_line_reads_config_0x3c() {
        let bdf = Bdf::new(0, 3, 0);
        let mut config = [0u32; 16];
        config[0] = 0x100E_8086;
        config[2] = 0x0200_0003;
        config[4] = 0xFE00_0004;
        config[15] = 0x0000_010B; // pin 1, line 11
        let ecam = crate::nvme::ConfigShim::new(bdf, config);
        assert_eq!(read_nic_interrupt_line(&ecam, bdf), Ok(11));
    }

    #[test]
    fn read_nic_interrupt_line_fails_closed_when_dword_missing() {
        let bdf = Bdf::new(0, 3, 0);
        let ecam = crate::nvme::ConfigShim::new(bdf, [0u32; 15]);
        assert_eq!(
            read_nic_interrupt_line(&ecam, bdf),
            Err(NicDiscoveryError::EcamUnreadable)
        );
    }

    #[test]
    fn nic_irq_target_maps_master_and_slave_lines_and_rejects_invalid() {
        assert_eq!(nic_irq_target(0), None, "line 0 collides with timer");
        assert_eq!(nic_irq_target(1), Some((0x21, false)));
        assert_eq!(nic_irq_target(7), Some((0x27, false)));
        assert_eq!(nic_irq_target(8), Some((0x28, true)));
        assert_eq!(nic_irq_target(11), Some((0x2B, true)));
        assert_eq!(nic_irq_target(15), Some((0x2F, true)));
        assert_eq!(nic_irq_target(16), None);
        assert_eq!(nic_irq_target(255), None);
    }

    #[test]
    fn nic_irq_error_tokens_are_stable() {
        assert_eq!(NicIrqError::InvalidLine.token(), "invalid-line");
        assert_eq!(NicIrqError::ZeroBase.token(), "zero-base");
        assert_eq!(NicIrqError::AlreadyInstalled.token(), "already-installed");
        assert_eq!(NicIrqError::Unwired.token(), "unwired");
    }

    fn collect_nic(result: Result<NicIdentity, NicDiscoveryError>) -> std::string::String {
        let mut out = std::string::String::new();
        write_nic_line::<core::convert::Infallible>(result, &mut |b| {
            out.push(b as char);
            Ok(())
        })
        .unwrap();
        out
    }

    #[test]
    fn write_nic_line_pins_every_field() {
        let function = find_nic(&nic_ecam(nic_config())).unwrap();
        let identity = NicIdentity {
            function,
            status: 0xABCD,
        };
        assert_eq!(
            collect_nic(Ok(identity)),
            "NIC-HW ok=1 bdf=0 bar0=0xfe000000 vid=0x8086 did=0x100e class=0x2000003 status=0xabcd\n"
        );
    }

    #[test]
    fn write_nic_line_fails_closed_on_error() {
        assert_eq!(
            collect_nic(Err(NicDiscoveryError::NoController)),
            "NIC-HW ok=0 reason=no-controller\n"
        );
        assert_eq!(
            collect_nic(Err(NicDiscoveryError::BadBar)),
            "NIC-HW ok=0 reason=bad-bar\n"
        );
        assert_eq!(
            collect_nic(Err(NicDiscoveryError::UnexpectedId)),
            "NIC-HW ok=0 reason=unexpected-id\n"
        );
        assert_eq!(
            collect_nic(Err(NicDiscoveryError::UnreadableStatus)),
            "NIC-HW ok=0 reason=status-unreadable\n"
        );
    }

    #[test]
    fn nic_function_pins_e1000_identity() {
        let e1000 = find_nic(&nic_ecam(nic_config())).unwrap();
        assert!(e1000.is_e1000());

        let mut other = nic_config();
        other[0] = 0x100F_8086; // e1000e device id, not the pinned 82540EM
        let not_pinned = find_nic(&nic_ecam(other)).unwrap();
        assert_eq!(not_pinned.vendor_id, NIC_E1000_VENDOR_ID);
        assert_eq!(not_pinned.device_id, 0x100F);
        assert!(!not_pinned.is_e1000());
    }

    #[test]
    fn find_nic_scans_sparse_buses_without_faulting() {
        // REVIEW #1300 risk 3: an ECAM window may cover many buses while the
        // enumeration walks the whole 0..=255 space; every absent/unreadable
        // BDF (here every bus before 200) must be treated as "no function"
        // rather than faulting, and a device on a non-zero bus still resolves.
        let ecam = crate::nvme::ConfigShim::new(Bdf::new(200, 3, 0), nic_config());
        let found = find_nic(&ecam).unwrap();
        assert_eq!(found.bdf, Bdf::new(200, 3, 0));
    }

    #[test]
    fn tx_descriptor_layout_is_little_endian_and_pinned() {
        let descriptor = TxDescriptor {
            buffer_addr: 0x1122_3344_5566_7788,
            length: 0x00AA,
            cso: 0x10,
            cmd: TX_DESC_CMD_EOP | TX_DESC_CMD_RS,
            status: TX_DESC_STATUS_DD,
            css: 0x20,
            special: 0xBBCC,
        };
        let bytes = descriptor.to_bytes();
        assert_eq!(
            &bytes[0..8],
            &[0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11],
            "buffer address is little-endian at offset 0"
        );
        assert_eq!(
            &bytes[8..10],
            &[0xAA, 0x00],
            "length little-endian at offset 8"
        );
        assert_eq!(bytes[10], 0x10, "cso at offset 10");
        assert_eq!(bytes[11], 0x09, "cmd at offset 11");
        assert_eq!(bytes[12], 0x01, "status at offset 12");
        assert_eq!(bytes[13], 0x20, "css at offset 13");
        assert_eq!(
            &bytes[14..16],
            &[0xCC, 0xBB],
            "special little-endian at offset 14"
        );
        assert_eq!(TxDescriptor::from_bytes(&bytes), descriptor);
    }

    #[test]
    fn rx_descriptor_layout_pins_checksum_and_errors_offsets() {
        // F2: the RX word at offset 10 is a 16-bit checksum and offset 13 is
        // `errors`, NOT TX's `cso`/`cmd`/`css`. This test fails if anyone folds
        // the two layouts back together.
        let descriptor = RxDescriptor {
            buffer_addr: 0x1122_3344_5566_7788,
            length: 0x00AA,
            checksum: 0xDDEE,
            status: RX_DESC_STATUS_DD | RX_DESC_STATUS_EOP,
            errors: 0x42,
            special: 0xBBCC,
        };
        let bytes = descriptor.to_bytes();
        assert_eq!(
            &bytes[0..8],
            &[0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11],
            "buffer address is little-endian at offset 0"
        );
        assert_eq!(
            &bytes[8..10],
            &[0xAA, 0x00],
            "length little-endian at offset 8"
        );
        assert_eq!(
            &bytes[10..12],
            &[0xEE, 0xDD],
            "checksum little-endian at offset 10"
        );
        assert_eq!(bytes[12], 0x03, "status at offset 12");
        assert_eq!(bytes[13], 0x42, "errors at offset 13");
        assert_eq!(
            &bytes[14..16],
            &[0xCC, 0xBB],
            "special little-endian at offset 14"
        );
        assert_eq!(RxDescriptor::from_bytes(&bytes), descriptor);
    }

    #[test]
    fn tx_ring_hands_ownership_to_device_until_complete() {
        let mut ring = TxDescriptorRing::<4>::new();
        let slot = ring.post(0x1000, 60).unwrap();
        assert_eq!(slot, 0);
        let owned = ring.descriptor(slot).unwrap();
        assert_eq!(
            owned.status & TX_DESC_STATUS_DD,
            0,
            "posted buffer must start device-owned"
        );
        assert_eq!(
            owned.cmd,
            TX_DESC_CMD_EOP | TX_DESC_CMD_IFCS | TX_DESC_CMD_RS
        );
        assert_eq!(ring.outstanding(), 1);
        assert_eq!(ring.reclaim(), None, "device has not completed it yet");

        ring.complete(slot).unwrap();
        assert_eq!(ring.reclaim(), Some((0x1000, 60)));
        assert_eq!(ring.descriptor(slot).unwrap(), TxDescriptor::ZERO);
        assert_eq!(ring.outstanding(), 0);
        assert_eq!(ring.reclaim(), None);
    }

    #[test]
    fn tx_ring_reclaims_in_fifo_order() {
        let mut ring = TxDescriptorRing::<4>::new();
        ring.post(0x10, 10).unwrap();
        ring.post(0x20, 20).unwrap();
        ring.complete(0).unwrap();
        ring.complete(1).unwrap();
        assert_eq!(ring.reclaim(), Some((0x10, 10)));
        assert_eq!(ring.reclaim(), Some((0x20, 20)));
        assert_eq!(ring.reclaim(), None);
    }

    #[test]
    fn tx_ring_full_refuses_without_side_effect() {
        let mut ring = TxDescriptorRing::<2>::new();
        ring.post(0x10, 10).unwrap();
        ring.post(0x20, 20).unwrap();
        assert!(ring.is_full());
        let before = ring.descriptor(0).unwrap();
        assert_eq!(ring.post(0x30, 30), Err(NicError::QueueFull));
        assert_eq!(ring.descriptor(0).unwrap(), before);
        assert_eq!(ring.outstanding(), 2);
    }

    #[test]
    fn tx_ring_complete_rejects_invalid_and_double_completion() {
        let mut ring = TxDescriptorRing::<2>::new();
        assert_eq!(ring.complete(5), Err(NicError::Device));
        assert_eq!(ring.complete(0), Err(NicError::Device), "unposted slot");
        let slot = ring.post(0x10, 10).unwrap();
        ring.complete(slot).unwrap();
        assert_eq!(
            ring.complete(slot),
            Err(NicError::Device),
            "double completion"
        );
    }

    #[test]
    fn rx_ring_device_fill_then_take_rearms_slot() {
        let mut ring = RxDescriptorRing::<4>::new([0x1000, 0x2000, 0x3000, 0x4000]);
        assert_eq!(ring.take(), None, "nothing filled yet");
        let slot = ring.device_fill(64).unwrap();
        assert_eq!(slot, 0);
        assert_eq!(ring.ready(), 1);
        let filled = ring.descriptor(0).unwrap();
        assert_eq!(filled.status, RX_DESC_STATUS_DD | RX_DESC_STATUS_EOP);
        assert_eq!(filled.length, 64);
        assert_eq!(ring.take(), Some((0x1000, 64)));
        assert_eq!(ring.ready(), 0);
        let rearmed = ring.descriptor(0).unwrap();
        assert_eq!(rearmed.buffer_addr, 0x1000, "address kept for reuse");
        assert_eq!(rearmed.status, 0, "re-armed as device-owned");
        assert_eq!(ring.device_fill(128).unwrap(), 1);
    }

    #[test]
    fn rx_ring_full_refuses_and_wraps_in_order() {
        let mut ring = RxDescriptorRing::<2>::new([0x10, 0x20]);
        ring.device_fill(10).unwrap();
        ring.device_fill(20).unwrap();
        assert_eq!(ring.device_fill(30), Err(NicError::QueueFull));
        assert_eq!(ring.take(), Some((0x10, 10)));
        assert_eq!(ring.take(), Some((0x20, 20)));
        assert_eq!(ring.device_fill(30).unwrap(), 0);
    }

    #[test]
    fn descriptor_rings_report_capacity_and_handle_zero_depth() {
        assert_eq!(TxDescriptorRing::<0>::new().capacity(), 0);
        assert_eq!(RxDescriptorRing::<0>::new([]).capacity(), 0);
        assert_eq!(TxDescriptorRing::<8>::new().capacity(), 8);
        assert_eq!(
            TxDescriptorRing::<0>::new().post(0, 1),
            Err(NicError::QueueFull)
        );
    }

    #[test]
    fn nic_ring_spec_rejects_bad_geometry() {
        // REVIEW #1311 risk 2: base must be 16-byte aligned and non-zero.
        assert_eq!(NicRingSpec::new(0, 128), Err(NicBringupError::BadRingBase));
        assert_eq!(
            NicRingSpec::new(0x1008, 128),
            Err(NicBringupError::BadRingBase)
        );
        // Length must be a non-zero multiple of 128, within the 82540EM bound.
        assert_eq!(
            NicRingSpec::new(0x1000, 0),
            Err(NicBringupError::BadRingLength)
        );
        assert_eq!(
            NicRingSpec::new(0x1000, 64),
            Err(NicBringupError::BadRingLength)
        );
        assert_eq!(
            NicRingSpec::new(0x1000, 0x1_0080),
            Err(NicBringupError::BadRingLength)
        );
    }

    #[test]
    fn nic_ring_spec_accepts_valid_and_reports_descriptors() {
        let spec = NicRingSpec::new(0x1_0000_2000, 128).unwrap();
        assert_eq!(spec.base(), 0x1_0000_2000);
        assert_eq!(spec.len(), 128);
        assert_eq!(spec.descriptors(), 8);
        assert_eq!(spec.base_low(), 0x2000);
        assert_eq!(spec.base_high(), 0x1);

        let wide = NicRingSpec::new(0x4000, 4096).unwrap();
        assert_eq!(wide.descriptors(), 256);
    }

    #[repr(align(16))]
    struct AlignedRing([u8; 128]);

    /// Mint an [`IdentityWindow`] covering every page that spans `buffer`, so a
    /// test stack buffer is treated as identity-mapped for the duration of the
    /// call (the same contract the live guest kernel root supplies).
    fn identity_window_for(buffer: &[u8]) -> IdentityWindow {
        use crate::page_table::{PageFlags, PageTable, PAGE_OFFSET_MASK, PAGE_SIZE};

        let start = (buffer.as_ptr() as u64) & !PAGE_OFFSET_MASK;
        let end =
            (buffer.as_ptr() as u64 + buffer.len() as u64 + PAGE_OFFSET_MASK) & !PAGE_OFFSET_MASK;
        let flags = PageFlags::PRESENT.union(PageFlags::WRITABLE);
        let mut pt = PageTable::new();
        let mut page = start;
        while page < end {
            pt.map(page, page, flags).unwrap();
            page += PAGE_SIZE;
        }
        IdentityWindow::from_page_table(&pt, start, end - start).unwrap()
    }

    #[test]
    fn ring_spec_from_buffer_requires_identity_window_witness() {
        // REVIEW #1323 risk c: a stack buffer outside every proven window must
        // not be mintable as a DMA ring spec (its VA is not a physical address).
        use crate::page_table::{PageFlags, PageTable, PAGE_SIZE};

        let mut pt = PageTable::new();
        pt.map(
            0x8000,
            0x8000,
            PageFlags::PRESENT.union(PageFlags::WRITABLE),
        )
        .unwrap();
        let window = IdentityWindow::from_page_table(&pt, 0x8000, PAGE_SIZE).unwrap();

        let ring = AlignedRing([0u8; 128]);
        assert_eq!(
            NicRingSpec::from_buffer(window, &ring.0),
            Err(NicBringupError::RingNotIdentityMapped),
            "a buffer outside the identity window must be refused"
        );
    }

    #[repr(align(4096))]
    struct PageFrame([u8; 4096]);

    #[test]
    fn ring_spec_from_frame_requires_the_windows_own_frame() {
        // REVIEW #1325 risk (d): the allocator hands out a physical frame base;
        // its proof must be that same frame (VA == PA == frame base), not a
        // window minted for some other frame.
        use crate::page_table::{PageFlags, PageTable, PAGE_SIZE};

        let frame = PageFrame([0u8; 4096]);
        let base = frame.0.as_ptr() as u64;
        let mut pt = PageTable::new();
        pt.map(base, base, PageFlags::PRESENT.union(PageFlags::WRITABLE))
            .unwrap();
        let window = IdentityWindow::from_page_table(&pt, base, PAGE_SIZE).unwrap();

        let spec = NicRingSpec::from_frame(window, base, PAGE_SIZE).unwrap();
        assert_eq!(spec.base(), base);
        assert_eq!(spec.len(), PAGE_SIZE);
        assert_eq!(spec.check_backing(&frame.0), Ok(()));

        // A window minted for a different frame cannot be paired with this base.
        let other = PageFrame([0u8; 4096]);
        let other_base = other.0.as_ptr() as u64;
        pt.map(
            other_base,
            other_base,
            PageFlags::PRESENT.union(PageFlags::WRITABLE),
        )
        .unwrap();
        let other_window = IdentityWindow::from_page_table(&pt, other_base, PAGE_SIZE).unwrap();
        assert_eq!(
            NicRingSpec::from_frame(other_window, base, PAGE_SIZE),
            Err(NicBringupError::RingFrameMismatch),
            "a proof for another frame must not mint this frame's spec"
        );

        // A length larger than the proven window is refused as not-identity.
        assert_eq!(
            NicRingSpec::from_frame(window, base, PAGE_SIZE * 2),
            Err(NicBringupError::RingNotIdentityMapped)
        );

        // REVIEW #1327 F2: a larger region window that *contains* the frame is
        // still refused because its base is not the frame base. This is the
        // fail-closed semantics the live path must account for (one window per
        // frame), pinned here so it is not discovered during QEMU bring-up.
        let region = [PageFrame([0u8; 4096]), PageFrame([0u8; 4096])];
        let region_base = region.as_ptr() as u64;
        let frame_base = region_base + PAGE_SIZE;
        for page in [region_base, frame_base] {
            pt.map(page, page, PageFlags::PRESENT.union(PageFlags::WRITABLE))
                .unwrap();
        }
        let region_window =
            IdentityWindow::from_page_table(&pt, region_base, PAGE_SIZE * 2).unwrap();
        assert!(
            region_window.contains_range(frame_base, PAGE_SIZE),
            "the region window must actually contain the frame to pin the footgun"
        );
        assert_eq!(
            NicRingSpec::from_frame(region_window, frame_base, PAGE_SIZE),
            Err(NicBringupError::RingFrameMismatch),
            "a containing region window must still be refused (mint one per frame)"
        );

        // REVIEW #1329 F3: a ring larger than one page is minted from a single
        // window whose base is the FIRST frame and whose length covers the whole
        // ring (here two contiguous frames). It is *not* a per-frame 4 KiB
        // window; that wording would fail live for any multi-page ring.
        let multi = NicRingSpec::from_frame(region_window, region_base, PAGE_SIZE * 2).unwrap();
        assert_eq!(multi.base(), region_base);
        assert_eq!(multi.len(), PAGE_SIZE * 2);
    }

    #[test]
    fn ring_spec_binds_backing_buffer_and_rejects_mismatch() {
        // REVIEW #1317 F5: a spec minted from the backing slice is bound to it,
        // so a shorter or foreign buffer can never be programmed as the ring the
        // device DMAs into.
        let mut ring = AlignedRing([0u8; 128]);
        let window = identity_window_for(&ring.0);
        let spec = NicRingSpec::from_buffer(window, &ring.0).unwrap();
        assert_eq!(spec.base(), ring.0.as_ptr() as u64);
        assert_eq!(spec.len(), 128);
        assert_eq!(spec.check_backing(&ring.0), Ok(()));

        assert_eq!(
            spec.check_backing(&ring.0[..64]),
            Err(NicBringupError::RingBackingMismatch),
            "a shorter backing slice is refused"
        );
        let mut other = AlignedRing([0u8; 128]);
        assert_eq!(
            spec.check_backing(&other.0),
            Err(NicBringupError::RingBackingMismatch),
            "a foreign buffer at a different address is refused"
        );

        assert_eq!(
            store_tx_descriptor_in(spec, &mut other.0, 0, TxDescriptor::ZERO),
            Err(NicBringupError::RingBackingMismatch),
            "the checked store refuses a non-matching ring"
        );
        assert_eq!(
            store_tx_descriptor_in(spec, &mut ring.0, 0, TxDescriptor::ZERO),
            Ok(()),
            "the checked store writes into the bound backing ring"
        );
    }

    #[test]
    fn store_load_tx_descriptor_pins_bytes_volatily() {
        let mut ring = [0u8; E1000_DESCRIPTOR_LEN * 2];
        let descriptor = TxDescriptor {
            buffer_addr: 0x1122_3344_5566_7788,
            length: 0x00AA,
            cso: 0x10,
            cmd: TX_DESC_CMD_EOP | TX_DESC_CMD_RS,
            status: TX_DESC_STATUS_DD,
            css: 0x20,
            special: 0xBBCC,
        };
        store_tx_descriptor(&mut ring, 1, descriptor).unwrap();
        // Slot 1 starts at offset 16; slot 0 stays untouched.
        assert_eq!(&ring[0..E1000_DESCRIPTOR_LEN], &[0u8; E1000_DESCRIPTOR_LEN]);
        assert_eq!(
            &ring[16..24],
            &[0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11],
            "buffer address little-endian at slot offset 0"
        );
        assert_eq!(&ring[24..26], &[0xAA, 0x00], "length at offset 8");
        assert_eq!(ring[26], 0x10, "cso at offset 10");
        assert_eq!(ring[27], 0x09, "cmd at offset 11");
        assert_eq!(ring[28], 0x01, "status at offset 12");
        assert_eq!(ring[29], 0x20, "css at offset 13");
        assert_eq!(&ring[30..32], &[0xCC, 0xBB], "special at offset 14");
        assert_eq!(load_tx_descriptor(&ring, 1).unwrap(), descriptor);
    }

    #[test]
    fn store_load_rx_descriptor_pins_checksum_offsets() {
        let mut ring = [0u8; E1000_DESCRIPTOR_LEN];
        let descriptor = RxDescriptor {
            buffer_addr: 0x1122_3344_5566_7788,
            length: 0x00AA,
            checksum: 0xDDEE,
            status: RX_DESC_STATUS_DD | RX_DESC_STATUS_EOP,
            errors: 0x42,
            special: 0xBBCC,
        };
        store_rx_descriptor(&mut ring, 0, descriptor).unwrap();
        assert_eq!(&ring[8..10], &[0xAA, 0x00], "length at offset 8");
        assert_eq!(&ring[10..12], &[0xEE, 0xDD], "checksum LE at offset 10");
        assert_eq!(ring[12], 0x03, "status at offset 12");
        assert_eq!(ring[13], 0x42, "errors at offset 13");
        assert_eq!(load_rx_descriptor(&ring, 0).unwrap(), descriptor);
    }

    #[test]
    fn ring_wrap_still_rejects_a_direct_descriptor_slot_equal_to_count() {
        let mut ring = AlignedRing([0u8; 128]);
        let spec = NicRingSpec::from_buffer(identity_window_for(&ring.0), &ring.0).unwrap();
        assert_eq!(spec.descriptors(), 8);
        assert_eq!(
            store_tx_descriptor_in(spec, &mut ring.0, 8, TxDescriptor::ZERO),
            Err(NicBringupError::BadSlot)
        );
        assert_eq!(
            store_rx_descriptor_in(spec, &mut ring.0, 8, RxDescriptor::ZERO),
            Err(NicBringupError::BadSlot)
        );
    }

    #[test]
    fn descriptor_store_rejects_out_of_range_slot() {
        let mut ring = [0u8; E1000_DESCRIPTOR_LEN];
        assert_eq!(
            store_tx_descriptor(&mut ring, 1, TxDescriptor::ZERO),
            Err(NicBringupError::BadSlot)
        );
        assert_eq!(
            store_rx_descriptor(&mut ring, 1, RxDescriptor::ZERO),
            Err(NicBringupError::BadSlot)
        );
        assert_eq!(
            load_tx_descriptor(&ring, usize::MAX),
            Err(NicBringupError::BadSlot)
        );
    }

    #[derive(Default)]
    struct Recorder {
        writes: std::vec::Vec<(u32, u32)>,
        refuse: Option<u32>,
    }

    impl crate::nvme::MmioWrite for Recorder {
        fn write_u32(&mut self, offset: u32, value: u32) -> bool {
            if self.refuse == Some(offset) {
                return false;
            }
            self.writes.push((offset, value));
            true
        }
    }

    #[test]
    fn bring_up_rings_writes_expected_register_sequence() {
        let tx = NicRingSpec::new(0x2000, 128).unwrap();
        let rx = NicRingSpec::new(0x3000, 256).unwrap();
        let mut mmio = Recorder::default();
        bring_up_rings(&mut mmio, tx, rx).unwrap();
        assert_eq!(
            mmio.writes,
            std::vec![
                (E1000_REG_IMC, u32::MAX),
                (E1000_REG_TIPG, E1000_TIPG_DEFAULT),
                (E1000_REG_RDBAL, 0x3000),
                (E1000_REG_RDBAH, 0),
                (E1000_REG_RDLEN, 256),
                (E1000_REG_RDH, 0),
                (E1000_REG_RDT, 15),
                (E1000_REG_TDBAL, 0x2000),
                (E1000_REG_TDBAH, 0),
                (E1000_REG_TDLEN, 128),
                (E1000_REG_TDH, 0),
                (E1000_REG_TDT, 0),
                (E1000_REG_RCTL, 0x8002),
                (E1000_REG_TCTL, 0x400FA),
            ]
        );
    }

    #[test]
    fn bring_up_rings_fails_closed_on_refused_write() {
        let tx = NicRingSpec::new(0x2000, 128).unwrap();
        let rx = NicRingSpec::new(0x3000, 128).unwrap();
        let mut mmio = Recorder {
            writes: std::vec::Vec::new(),
            refuse: Some(E1000_REG_TDBAL),
        };
        assert_eq!(
            bring_up_rings(&mut mmio, tx, rx),
            Err(NicBringupError::WriteRefused)
        );
    }

    #[test]
    fn program_rx_ring_with_tail_arms_only_the_filled_descriptors() {
        let rx = NicRingSpec::new(0x3000, 128).unwrap();
        let mut mmio = Recorder::default();
        program_rx_ring_with_tail(&mut mmio, rx, 1).unwrap();
        assert_eq!(
            mmio.writes,
            std::vec![
                (E1000_REG_RDBAL, 0x3000),
                (E1000_REG_RDBAH, 0),
                (E1000_REG_RDLEN, 128),
                (E1000_REG_RDH, 0),
                (E1000_REG_RDT, 1),
            ]
        );
        assert_eq!(
            program_rx_ring_with_tail(&mut Recorder::default(), rx, 0),
            Err(NicBringupError::BadSlot)
        );
        assert_eq!(
            program_rx_ring_with_tail(&mut Recorder::default(), rx, 8),
            Err(NicBringupError::BadSlot)
        );
    }

    #[test]
    fn phy_loopback_writes_bmcr_loopback_over_mdic() {
        let mut mmio = RegFile::new();
        enable_phy_loopback(&mut mmio).unwrap();
        let expected = (E1000_PHY_ADDR << 21)
            | (E1000_MII_BMCR << 16)
            | E1000_MII_BMCR_LOOPBACK
            | E1000_MDIC_OP_WRITE;
        assert_eq!(mmio.wrote(E1000_REG_MDIC), Some(expected));
        assert_eq!(
            mmio.wrote(E1000_REG_RCTL),
            None,
            "PHY loopback must not rely on the no-op RCTL.LBM bit (REVIEW #1333 F1)"
        );
    }

    #[test]
    fn phy_loopback_fails_closed_on_mdic_error() {
        let mut mmio = RegFile::new().with_mdic_failure();
        assert_eq!(
            enable_phy_loopback(&mut mmio),
            Err(NicBringupError::MdicError)
        );
    }

    #[test]
    fn phy_loopback_fails_closed_when_the_phy_never_answers() {
        let mut mmio = RegFile::new().with_mdic_stall();
        assert_eq!(
            enable_phy_loopback(&mut mmio),
            Err(NicBringupError::MdicTimeout)
        );
    }

    #[test]
    fn phy_loopback_fails_closed_on_refused_write() {
        let mut mmio = RegFile::new().refusing(E1000_REG_MDIC);
        assert_eq!(
            enable_phy_loopback(&mut mmio),
            Err(NicBringupError::WriteRefused)
        );
    }

    #[test]
    fn read_phy_loopback_reports_bmcr_loopback_and_fails_closed() {
        let mut mmio = RegFile::new();
        assert_eq!(read_phy_loopback(&mut mmio), Ok(false));
        assert_eq!(
            mmio.wrote(E1000_REG_MDIC),
            Some((E1000_PHY_ADDR << 21) | (E1000_MII_BMCR << 16) | (2 << 26)),
            "the read must send an MDIC READ of BMCR at the e1000 PHY address"
        );
        let mut loopback = RegFile::new().with_mdic_data(E1000_MII_BMCR_LOOPBACK);
        assert_eq!(read_phy_loopback(&mut loopback), Ok(true));
        let mut fail = RegFile::new().with_mdic_failure();
        assert_eq!(
            read_phy_loopback(&mut fail),
            Err(NicBringupError::MdicError)
        );
        let mut stall = RegFile::new().with_mdic_stall();
        assert_eq!(
            read_phy_loopback(&mut stall),
            Err(NicBringupError::MdicTimeout)
        );
        let mut refused = RegFile::new().refusing(E1000_REG_MDIC);
        assert_eq!(
            read_phy_loopback(&mut refused),
            Err(NicBringupError::WriteRefused)
        );
    }

    #[test]
    fn loopback_polls_fail_closed_when_the_device_never_completes() {
        let tx_ring = [0u8; E1000_DESCRIPTOR_LEN];
        let rx_ring = [0u8; E1000_DESCRIPTOR_LEN];
        assert_eq!(poll_tx_done(&tx_ring, 4), Err(NicBringupError::TxTimeout));
        assert_eq!(poll_rx_done(&rx_ring, 4), Err(NicBringupError::RxTimeout));
    }

    #[test]
    fn loopback_polls_accept_a_completed_descriptor() {
        let mut tx_ring = [0u8; E1000_DESCRIPTOR_LEN];
        let mut rx_ring = [0u8; E1000_DESCRIPTOR_LEN];
        store_tx_descriptor(
            &mut tx_ring,
            0,
            TxDescriptor {
                status: TX_DESC_STATUS_DD,
                ..TxDescriptor::ZERO
            },
        )
        .unwrap();
        store_rx_descriptor(
            &mut rx_ring,
            0,
            RxDescriptor {
                length: 64,
                status: RX_DESC_STATUS_DD | RX_DESC_STATUS_EOP,
                ..RxDescriptor::ZERO
            },
        )
        .unwrap();
        assert_eq!(poll_tx_done(&tx_ring, 4), Ok(true));
        let rx = poll_rx_done(&rx_ring, 4).unwrap();
        assert_eq!(rx.length, 64);
        assert_ne!(rx.status & RX_DESC_STATUS_DD, 0);
    }

    /// Test-only device that DMA-simulates on the `TDT` doorbell: marks the TX
    /// slot `DD`, copies the TX frame into the RX buffer, and completes the
    /// RX slot with length `tx_len + 4` (FCS, as QEMU reports). `drop_slot`
    /// leaves the RX slot incomplete; `corrupt_magic` flips the magic byte.
    ///
    /// The RX side models the e1000's device-owned `[RDH, RDT)` window: a
    /// received frame only fills the descriptor at `RDH` while the window is
    /// non-empty, and each completion advances `RDH`. Modelling the window is
    /// what lets the host suite falsify an RDT-roll regression: an `RDT` that
    /// collapses the window to `RDH == RDT` stalls the next completion instead
    /// of silently succeeding (board #133).
    struct BurstDevice {
        regs: std::collections::BTreeMap<u32, u32>,
        writes: std::vec::Vec<(u32, u32)>,
        tx_ring: *mut u8,
        rx_ring: *mut u8,
        tx_frame: *const u8,
        rx_frame: *mut u8,
        rdh: u32,
        drop_slot: Option<u32>,
        corrupt_magic: bool,
        tx_doorbell_started: bool,
    }

    impl BurstDevice {
        fn tdt_writes(&self) -> std::vec::Vec<u32> {
            self.writes
                .iter()
                .filter(|entry| entry.0 == E1000_REG_TDT)
                .map(|entry| entry.1)
                .collect()
        }

        fn rdt_writes(&self) -> std::vec::Vec<u32> {
            self.writes
                .iter()
                .filter(|entry| entry.0 == E1000_REG_RDT)
                .map(|entry| entry.1)
                .collect()
        }
    }

    impl crate::nvme::provider_sealed::Sealed for BurstDevice {}

    impl crate::nvme::Mmio for BurstDevice {
        const SOURCE: crate::nvme::NvmeSource = crate::nvme::NvmeSource::Fixture;

        fn read_u32(&self, offset: u32) -> Option<u32> {
            self.regs.get(&offset).copied()
        }

        fn read_u64(&self, _offset: u32) -> Option<u64> {
            None
        }
    }

    impl crate::nvme::MmioWrite for BurstDevice {
        fn write_u32(&mut self, offset: u32, value: u32) -> bool {
            self.writes.push((offset, value));
            if offset == E1000_REG_RDH {
                self.rdh = value;
                self.regs.insert(offset, value);
                return true;
            }
            if offset == E1000_REG_TDT {
                let count = (self.regs.get(&E1000_REG_TDLEN).copied().unwrap_or(0) as usize)
                    / E1000_DESCRIPTOR_LEN;
                if value != 0 {
                    self.tx_doorbell_started = true;
                }
                if count == 0 || (value == 0 && !self.tx_doorbell_started) {
                    self.regs.insert(offset, value);
                    return true;
                }
                let slot = ((value as usize) + count - 1) % count;
                let tx_off = slot * E1000_DESCRIPTOR_LEN;
                // The receiver fills the descriptor at its head (`RDH`) and only
                // while the software-armed `[RDH, RDT)` window is non-empty. When
                // the tail is rolled onto the head the window is empty, so no
                // completion is written and the driver's RX poll must time out.
                let rdh = (self.rdh as usize) % count;
                let rdt = (self.regs.get(&E1000_REG_RDT).copied().unwrap_or(0) as usize) % count;
                let window_open = rdh != rdt;
                // SAFETY: the test owns the rings/frames for the whole call
                // and publishes their raw pointers only to this shim.
                unsafe {
                    let tx_len = u16::from_le_bytes([
                        *self.tx_ring.add(tx_off + 8),
                        *self.tx_ring.add(tx_off + 9),
                    ]);
                    *self.tx_ring.add(tx_off + 12) |= TX_DESC_STATUS_DD;
                    if window_open && self.drop_slot != Some(rdh as u32) {
                        let rx_off = rdh * E1000_DESCRIPTOR_LEN;
                        core::ptr::copy_nonoverlapping(
                            self.tx_frame,
                            self.rx_frame,
                            tx_len as usize,
                        );
                        if self.corrupt_magic {
                            *self.rx_frame.add(14) ^= 0xFF;
                        }
                        let rx_len = tx_len + 4;
                        *self.rx_ring.add(rx_off + 8) = rx_len as u8;
                        *self.rx_ring.add(rx_off + 9) = (rx_len >> 8) as u8;
                        *self.rx_ring.add(rx_off + 12) = RX_DESC_STATUS_DD | RX_DESC_STATUS_EOP;
                        *self.rx_ring.add(rx_off + 13) = 0;
                    }
                }
                if window_open {
                    self.rdh = ((rdh + 1) % count) as u32;
                    self.regs.insert(E1000_REG_RDH, self.rdh);
                }
                self.regs.insert(offset, value);
                return true;
            }
            let stored = if offset == E1000_REG_CTRL {
                value & !E1000_CTRL_RST
            } else if offset == E1000_REG_MDIC {
                value | E1000_MDIC_READY
            } else {
                value
            };
            self.regs.insert(offset, stored);
            true
        }
    }

    struct BurstRig {
        tx_ring: Box<PageFrame>,
        rx_ring: Box<PageFrame>,
        tx_frame: Box<PageFrame>,
        rx_frame: Box<PageFrame>,
    }

    fn burst_rig() -> BurstRig {
        let mut rig = BurstRig {
            tx_ring: Box::new(PageFrame([0u8; 4096])),
            rx_ring: Box::new(PageFrame([0u8; 4096])),
            tx_frame: Box::new(PageFrame([0u8; 4096])),
            rx_frame: Box::new(PageFrame([0u8; 4096])),
        };
        rig.tx_frame.0[..6].copy_from_slice(&[0xFF; 6]);
        rig.tx_frame.0[6] = 0x02;
        rig.tx_frame.0[12] = 0x08;
        rig.tx_frame.0[14..30].copy_from_slice(b"BASEOS-NIC-RING!");
        rig
    }

    fn burst_device(
        rig: &mut BurstRig,
        drop_slot: Option<u32>,
        corrupt_magic: bool,
    ) -> BurstDevice {
        let mut regs = std::collections::BTreeMap::new();
        regs.insert(E1000_REG_STATUS, E1000_STATUS_LU);
        regs.insert(E1000_REG_CTRL, 0);
        BurstDevice {
            regs,
            writes: std::vec::Vec::new(),
            tx_ring: rig.tx_ring.0.as_mut_ptr(),
            rx_ring: rig.rx_ring.0.as_mut_ptr(),
            tx_frame: rig.tx_frame.0.as_ptr(),
            rx_frame: rig.rx_frame.0.as_mut_ptr(),
            rdh: 0,
            drop_slot,
            corrupt_magic,
            tx_doorbell_started: false,
        }
    }

    fn burst_specs(rig: &BurstRig) -> (NicRingSpec, NicRingSpec) {
        let tx =
            NicRingSpec::from_buffer(identity_window_for(&rig.tx_ring.0), &rig.tx_ring.0).unwrap();
        let rx =
            NicRingSpec::from_buffer(identity_window_for(&rig.rx_ring.0), &rig.rx_ring.0).unwrap();
        (tx, rx)
    }

    #[test]
    fn burst_services_every_frame_and_counts_polls_and_elapsed() {
        let mut rig = burst_rig();
        let (tx, rx) = burst_specs(&rig);
        let mut device = burst_device(&mut rig, None, false);
        let mut clock = stepped_clock(1_000);
        let mut settled = false;
        let mut settle = || settled = true;
        let outcome = run_loopback_burst(
            &mut device,
            tx,
            &mut rig.tx_ring.0,
            rig.tx_frame.0.as_ptr() as u64,
            64,
            rx,
            &mut rig.rx_ring.0,
            rig.rx_frame.0.as_ptr() as u64,
            &rig.rx_frame.0,
            2048,
            b"BASEOS-NIC-RING!",
            4,
            &mut clock,
            &mut settle,
            16,
        )
        .unwrap();
        assert!(settled, "the burst must settle the RCTL flush timer once");
        assert_eq!(
            outcome,
            NicBurstOutcome {
                attempted: 4,
                tx_ok: 4,
                rx_ok: 4,
                lost: 0,
                rx_errors: 0,
                polls: 8,
                elapsed: 9_000,
                first_frame_ticks: 1_000,
                steady_ticks: 3_000,
                steady_frames: 3,
                last_rx_len: 68,
            }
        );
        assert_eq!(device.tdt_writes(), std::vec![0, 1, 2, 3, 4]);
        assert_eq!(
            device.rdt_writes(),
            std::vec![4, 0, 1, 2, 3],
            "RDT returns each serviced slot by moving the tail to its own index"
        );
        assert_eq!(rig.rx_frame.0[14..30], *b"BASEOS-NIC-RING!");
    }

    #[test]
    fn burst_wraps_the_ring_and_advances_rdt_modulo_descriptors() {
        let mut rig = burst_rig();
        let ring_len = 128usize;
        let tx = NicRingSpec::from_buffer(
            identity_window_for(&rig.tx_ring.0[..ring_len]),
            &rig.tx_ring.0[..ring_len],
        )
        .unwrap();
        let rx = NicRingSpec::from_buffer(
            identity_window_for(&rig.rx_ring.0[..ring_len]),
            &rig.rx_ring.0[..ring_len],
        )
        .unwrap();
        assert_eq!(tx.descriptors(), 8);
        assert_eq!(rx.descriptors(), 8);
        let mut device = burst_device(&mut rig, None, false);
        let mut clock = stepped_clock(1_000);
        let mut settle = || {};
        let outcome = run_loopback_burst(
            &mut device,
            tx,
            &mut rig.tx_ring.0[..ring_len],
            rig.tx_frame.0.as_ptr() as u64,
            64,
            rx,
            &mut rig.rx_ring.0[..ring_len],
            rig.rx_frame.0.as_ptr() as u64,
            &rig.rx_frame.0,
            2048,
            b"BASEOS-NIC-RING!",
            9,
            &mut clock,
            &mut settle,
            16,
        )
        .unwrap();
        assert_eq!(outcome.attempted, 9);
        assert_eq!(outcome.tx_ok, 9);
        assert_eq!(outcome.rx_ok, 9);
        assert_eq!(outcome.lost, 0);
        assert_eq!(
            device.tdt_writes(),
            std::vec![0, 1, 2, 3, 4, 5, 6, 7, 0, 1],
            "the TX tail advances monotonically modulo the descriptor count"
        );
        assert_eq!(
            device.rdt_writes(),
            std::vec![7, 0, 1, 2, 3, 4, 5, 6, 7, 0],
            "RDT returns each serviced slot by moving the tail to its own index, wrapping 0..descriptors-1"
        );
        assert_eq!(rig.rx_frame.0[14..30], *b"BASEOS-NIC-RING!");
    }

    #[test]
    fn burst_device_withholds_rx_completion_when_the_window_is_empty() {
        let mut rig = burst_rig();
        let (tx, rx) = burst_specs(&rig);
        let mut device = burst_device(&mut rig, None, false);
        program_tx_ring(&mut device, tx).unwrap();
        // Arm exactly one RX descriptor: RDH=0, RDT=1 leaves the window `{0}`.
        program_rx_ring_with_tail(&mut device, rx, 1).unwrap();
        let descriptor = TxDescriptor {
            buffer_addr: rig.tx_frame.0.as_ptr() as u64,
            length: 64,
            cso: 0,
            cmd: TX_DESC_CMD_EOP | TX_DESC_CMD_IFCS | TX_DESC_CMD_RS,
            status: 0,
            css: 0,
            special: 0,
        };
        store_tx_descriptor_in(tx, &mut rig.tx_ring.0, 0, descriptor).unwrap();
        assert!(device.write_u32(E1000_REG_TDT, 1));
        assert_ne!(
            rig.rx_ring.0[12], 0,
            "the armed descriptor at RDH must complete"
        );
        // The first completion advanced RDH to 1, so RDH == RDT: the window is
        // empty and the next frame must be withheld until software re-arms it.
        store_tx_descriptor_in(tx, &mut rig.tx_ring.0, 1, descriptor).unwrap();
        assert!(device.write_u32(E1000_REG_TDT, 2));
        assert_eq!(
            rig.rx_ring.0[E1000_DESCRIPTOR_LEN + 12],
            0,
            "an empty [RDH, RDT) window must withhold the RX completion"
        );
    }

    #[test]
    fn burst_counts_a_dropped_frame_as_lost_and_stops() {
        let mut rig = burst_rig();
        let (tx, rx) = burst_specs(&rig);
        let mut device = burst_device(&mut rig, Some(1), false);
        let mut clock = stepped_clock(1_000);
        let mut settle = || {};
        let outcome = run_loopback_burst(
            &mut device,
            tx,
            &mut rig.tx_ring.0,
            rig.tx_frame.0.as_ptr() as u64,
            64,
            rx,
            &mut rig.rx_ring.0,
            rig.rx_frame.0.as_ptr() as u64,
            &rig.rx_frame.0,
            2048,
            b"BASEOS-NIC-RING!",
            4,
            &mut clock,
            &mut settle,
            3,
        )
        .unwrap();
        assert_eq!(outcome.attempted, 2);
        assert_eq!(outcome.tx_ok, 2);
        assert_eq!(outcome.rx_ok, 1);
        assert_eq!(outcome.lost, 1);
        assert_eq!(outcome.rx_errors, 0);
        assert_eq!(outcome.polls, 2 + 1 + 3);
        assert_eq!(device.tdt_writes(), std::vec![0, 1, 2]);
    }

    #[test]
    fn burst_counts_a_magic_mismatch_as_lost() {
        let mut rig = burst_rig();
        let (tx, rx) = burst_specs(&rig);
        let mut device = burst_device(&mut rig, None, true);
        let mut clock = stepped_clock(1_000);
        let mut settle = || {};
        let outcome = run_loopback_burst(
            &mut device,
            tx,
            &mut rig.tx_ring.0,
            rig.tx_frame.0.as_ptr() as u64,
            64,
            rx,
            &mut rig.rx_ring.0,
            rig.rx_frame.0.as_ptr() as u64,
            &rig.rx_frame.0,
            2048,
            b"BASEOS-NIC-RING!",
            4,
            &mut clock,
            &mut settle,
            16,
        )
        .unwrap();
        assert_eq!(outcome.attempted, 1);
        assert_eq!(outcome.rx_ok, 0);
        assert_eq!(outcome.lost, 1);
        assert_eq!(outcome.rx_errors, 1);
        assert_eq!(outcome.last_rx_len, 68);
    }

    #[test]
    fn burst_refuses_bad_geometry_without_ringing_the_tail() {
        let mut rig = burst_rig();
        let (tx, rx) = burst_specs(&rig);
        let mut device = burst_device(&mut rig, None, false);
        let mut clock = stepped_clock(1_000);
        let mut settle = || {};
        let tx_addr = rig.tx_frame.0.as_ptr() as u64;
        let rx_addr = rig.rx_frame.0.as_ptr() as u64;
        assert_eq!(
            run_loopback_burst(
                &mut device,
                tx,
                &mut rig.tx_ring.0,
                tx_addr,
                64,
                rx,
                &mut rig.rx_ring.0,
                rx_addr,
                &rig.rx_frame.0,
                2048,
                b"BASEOS-NIC-RING!",
                0,
                &mut clock,
                &mut settle,
                16,
            ),
            Err(NicBringupError::BadSlot)
        );
        assert_eq!(
            run_loopback_burst(
                &mut device,
                tx,
                &mut rig.tx_ring.0,
                tx_addr,
                64,
                rx,
                &mut rig.rx_ring.0,
                rx_addr,
                &rig.rx_frame.0,
                2048,
                b"BASEOS-NIC-RING!",
                4,
                &mut clock,
                &mut settle,
                0,
            ),
            Err(NicBringupError::BadSlot),
            "a zero poll limit must be refused"
        );
        assert_eq!(
            run_loopback_burst(
                &mut device,
                tx,
                &mut rig.tx_ring.0,
                tx_addr,
                20,
                rx,
                &mut rig.rx_ring.0,
                rx_addr,
                &rig.rx_frame.0,
                2048,
                b"BASEOS-NIC-RING!",
                4,
                &mut clock,
                &mut settle,
                16,
            ),
            Err(NicBringupError::BadSlot),
            "a frame too short for the magic must be refused"
        );
        let other = PageFrame([0u8; 4096]);
        assert_eq!(
            run_loopback_burst(
                &mut device,
                tx,
                &mut rig.tx_ring.0,
                tx_addr,
                64,
                rx,
                &mut rig.rx_ring.0,
                rx_addr,
                &other.0,
                2048,
                b"BASEOS-NIC-RING!",
                4,
                &mut clock,
                &mut settle,
                16,
            ),
            Err(NicBringupError::RingBackingMismatch),
            "an RX slice that is not the DMA buffer must be refused"
        );
        assert!(
            device.tdt_writes().is_empty(),
            "no refused burst may ring the TX tail"
        );
    }

    /// Test-only wire peer/device for [`run_wire_loss_probe`]: TX completes on
    /// the `TDT` doorbell and the simulated peer echoes the frame with the
    /// source/destination MACs swapped into the RX head, unless the frame's
    /// sequence byte is in `drop_mask`. A dropped frame consumes no RX slot
    /// (the RX head only advances on a real completion), modelling a wire loss.
    struct WireDevice {
        regs: std::collections::BTreeMap<u32, u32>,
        writes: std::vec::Vec<(u32, u32)>,
        tx_ring: *mut u8,
        rx_ring: *mut u8,
        tx_frame: *const u8,
        rx_frame: *mut u8,
        rdh: u32,
        drop_mask: u32,
        late_mask: u32,
        pending_late: Option<u8>,
        corrupt_seq: bool,
        seq_offset: usize,
    }

    impl WireDevice {
        fn tdt_writes(&self) -> std::vec::Vec<u32> {
            self.writes
                .iter()
                .filter(|entry| entry.0 == E1000_REG_TDT)
                .map(|entry| entry.1)
                .collect()
        }

        fn wrote(&self, offset: u32) -> Option<u32> {
            self.writes
                .iter()
                .rev()
                .find(|entry| entry.0 == offset)
                .map(|entry| entry.1)
        }
    }

    impl crate::nvme::provider_sealed::Sealed for WireDevice {}

    impl WireDevice {
        /// Deliver one echoed frame into the current RX head, optionally
        /// overriding the echoed sequence byte to model a late echo of an
        /// earlier frame. Returns false when the RX window is closed.
        ///
        /// SAFETY: the test owns the rings/frames for the whole call and
        /// publishes their raw pointers only to this shim.
        unsafe fn echo_frame(&mut self, count: usize, tx_len: u16, seq: Option<u8>) -> bool {
            let rdh = (self.rdh as usize) % count;
            let rdt = (self.regs.get(&E1000_REG_RDT).copied().unwrap_or(0) as usize) % count;
            if rdh == rdt {
                return false;
            }
            let rx_off = rdh * E1000_DESCRIPTOR_LEN;
            core::ptr::copy_nonoverlapping(self.tx_frame, self.rx_frame, tx_len as usize);
            let mut mac = [0u8; MAC_LEN];
            core::ptr::copy_nonoverlapping(self.rx_frame, mac.as_mut_ptr(), MAC_LEN);
            core::ptr::copy_nonoverlapping(self.rx_frame.add(MAC_LEN), self.rx_frame, MAC_LEN);
            core::ptr::copy_nonoverlapping(mac.as_ptr(), self.rx_frame.add(MAC_LEN), MAC_LEN);
            if let Some(seq) = seq {
                *self.rx_frame.add(self.seq_offset) = seq;
            }
            if self.corrupt_seq {
                *self.rx_frame.add(self.seq_offset) ^= 0xFF;
            }
            let rx_len = tx_len + 4;
            *self.rx_ring.add(rx_off + 8) = rx_len as u8;
            *self.rx_ring.add(rx_off + 9) = (rx_len >> 8) as u8;
            *self.rx_ring.add(rx_off + 12) = RX_DESC_STATUS_DD | RX_DESC_STATUS_EOP;
            *self.rx_ring.add(rx_off + 13) = 0;
            self.rdh = ((rdh + 1) % count) as u32;
            self.regs.insert(E1000_REG_RDH, self.rdh);
            true
        }
    }

    impl crate::nvme::Mmio for WireDevice {
        const SOURCE: crate::nvme::NvmeSource = crate::nvme::NvmeSource::Fixture;

        fn read_u32(&self, offset: u32) -> Option<u32> {
            self.regs.get(&offset).copied()
        }

        fn read_u64(&self, _offset: u32) -> Option<u64> {
            None
        }
    }

    impl crate::nvme::MmioWrite for WireDevice {
        fn write_u32(&mut self, offset: u32, value: u32) -> bool {
            self.writes.push((offset, value));
            if offset == E1000_REG_TDT {
                let count = (self.regs.get(&E1000_REG_TDLEN).copied().unwrap_or(0) as usize)
                    / E1000_DESCRIPTOR_LEN;
                if count == 0 || value == 0 {
                    self.regs.insert(offset, value);
                    return true;
                }
                let slot = ((value as usize) + count - 1) % count;
                let tx_off = slot * E1000_DESCRIPTOR_LEN;
                // SAFETY: the test owns rings/frames for the whole call and
                // publishes their raw pointers only to this shim.
                unsafe {
                    let tx_len = u16::from_le_bytes([
                        *self.tx_ring.add(tx_off + 8),
                        *self.tx_ring.add(tx_off + 9),
                    ]);
                    *self.tx_ring.add(tx_off + 12) |= TX_DESC_STATUS_DD;
                    let seq = *self.tx_frame.add(self.seq_offset);
                    let dropped = seq < 32 && (self.drop_mask >> seq) & 1 != 0;
                    let late = seq < 32 && (self.late_mask >> seq) & 1 != 0;
                    if let Some(prev) = self.pending_late {
                        if self.echo_frame(count, tx_len, Some(prev)) {
                            self.pending_late = None;
                        }
                    }
                    if !dropped {
                        if late {
                            self.pending_late = Some(seq);
                        } else {
                            let _ = self.echo_frame(count, tx_len, None);
                        }
                    }
                }
                self.regs.insert(offset, value);
                return true;
            }
            let stored = if offset == E1000_REG_CTRL {
                value & !E1000_CTRL_RST
            } else {
                value
            };
            self.regs.insert(offset, stored);
            true
        }
    }

    const WIRE_MAGIC: &[u8; 16] = b"BASEOS-NIC-WIRE!";
    const WIRE_MAC: MacAddress = MacAddress::new([0x52, 0x54, 0x00, 0x12, 0x34, 0x56]);

    fn wire_rig() -> BurstRig {
        let mut rig = BurstRig {
            tx_ring: Box::new(PageFrame([0u8; 4096])),
            rx_ring: Box::new(PageFrame([0u8; 4096])),
            tx_frame: Box::new(PageFrame([0u8; 4096])),
            rx_frame: Box::new(PageFrame([0u8; 4096])),
        };
        rig.tx_frame.0[..6].copy_from_slice(&[0xFF; 6]);
        rig.tx_frame.0[6..12].copy_from_slice(WIRE_MAC.as_bytes());
        rig.tx_frame.0[12] = 0x08;
        rig.tx_frame.0[14..30].copy_from_slice(WIRE_MAGIC);
        rig
    }

    fn wire_device(rig: &mut BurstRig, drop_mask: u32, corrupt_seq: bool) -> WireDevice {
        wire_device_full(rig, drop_mask, 0, corrupt_seq)
    }

    fn wire_device_full(
        rig: &mut BurstRig,
        drop_mask: u32,
        late_mask: u32,
        corrupt_seq: bool,
    ) -> WireDevice {
        let mut regs = std::collections::BTreeMap::new();
        regs.insert(E1000_REG_STATUS, E1000_STATUS_LU);
        regs.insert(E1000_REG_CTRL, 0);
        WireDevice {
            regs,
            writes: std::vec::Vec::new(),
            tx_ring: rig.tx_ring.0.as_mut_ptr(),
            rx_ring: rig.rx_ring.0.as_mut_ptr(),
            tx_frame: rig.tx_frame.0.as_ptr(),
            rx_frame: rig.rx_frame.0.as_mut_ptr(),
            rdh: 0,
            drop_mask,
            late_mask,
            pending_late: None,
            corrupt_seq,
            seq_offset: 14 + WIRE_MAGIC.len(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run_wire(
        rig: &mut BurstRig,
        device: &mut WireDevice,
        frame_count: u32,
        poll_limit: u32,
    ) -> Result<NicWireOutcome, NicBringupError> {
        let (tx, rx) = burst_specs(rig);
        let mut clock = stepped_clock(1_000_000);
        let mut settled = false;
        let mut settle = || settled = true;
        let outcome = run_wire_loss_probe(
            device,
            WIRE_MAC,
            tx,
            &mut rig.tx_ring.0,
            rig.tx_frame.0.as_ptr() as u64,
            &mut rig.tx_frame.0,
            64,
            rx,
            &mut rig.rx_ring.0,
            rig.rx_frame.0.as_ptr() as u64,
            &rig.rx_frame.0,
            2048,
            WIRE_MAGIC,
            frame_count,
            &mut clock,
            &mut settle,
            poll_limit,
        )?;
        assert!(settled, "the probe must settle the RCTL flush timer once");
        Ok(outcome)
    }

    #[test]
    fn wire_probe_records_only_injected_drops_and_recovers_after_them() {
        let mut rig = wire_rig();
        let mut device = wire_device(&mut rig, 0x24, false);
        let outcome = run_wire(&mut rig, &mut device, 8, 16).unwrap();
        assert_eq!(
            outcome,
            NicWireOutcome {
                attempted: 8,
                tx_ok: 8,
                rx_ok: 6,
                missing_mask: 0x24,
                errors: 0,
                recovered: true,
                rx_polls: 206,
                rx_wait_nanos: 206_000_000,
            }
        );
        let low = u32::from_le_bytes([0x52, 0x54, 0x00, 0x12]);
        let high = E1000_RAH_AV | 0x34 | (0x56 << 8);
        assert_eq!(device.wrote(E1000_REG_RAL0), Some(low));
        assert_eq!(device.wrote(E1000_REG_RAH0), Some(high));
        assert_eq!(
            device.wrote(E1000_REG_MDIC),
            None,
            "wire mode must not write BMCR loopback (it must reach the peer)"
        );
        assert_eq!(
            &rig.rx_frame.0[..12],
            &[0x52, 0x54, 0x00, 0x12, 0x34, 0x56, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF],
            "the echo must carry the peer-swapped MACs"
        );
    }

    #[test]
    fn wire_probe_echoing_everything_measures_zero_missing() {
        let mut rig = wire_rig();
        let mut device = wire_device(&mut rig, 0, false);
        let outcome = run_wire(&mut rig, &mut device, 8, 16).unwrap();
        assert_eq!(
            outcome,
            NicWireOutcome {
                attempted: 8,
                tx_ok: 8,
                rx_ok: 8,
                missing_mask: 0,
                errors: 0,
                recovered: false,
                rx_polls: 8,
                rx_wait_nanos: 8_000_000,
            },
            "an echo-all peer must not manufacture the expected drop mask"
        );
    }

    #[test]
    fn wire_probe_silent_peer_times_out_every_frame_without_stalling_loop() {
        let mut rig = wire_rig();
        let mut device = wire_device(&mut rig, 0xFFFF, false);
        let outcome = run_wire(&mut rig, &mut device, 8, 4).unwrap();
        assert_eq!(
            outcome,
            NicWireOutcome {
                attempted: 8,
                tx_ok: 8,
                rx_ok: 0,
                missing_mask: 0xFF,
                errors: 0,
                recovered: false,
                rx_polls: 800,
                rx_wait_nanos: 800_000_000,
            }
        );
    }

    #[test]
    fn wire_probe_fails_closed_on_a_sequence_mismatch() {
        let mut rig = wire_rig();
        let mut device = wire_device(&mut rig, 0x24, true);
        let outcome = run_wire(&mut rig, &mut device, 8, 16).unwrap();
        assert_eq!(outcome.attempted, 1);
        assert_eq!(outcome.rx_ok, 0);
        assert_eq!(outcome.errors, 1);
        assert_eq!(
            outcome.missing_mask, 0,
            "a malformed completion is an error, not a permitted drop"
        );
    }

    #[test]
    fn wire_probe_final_frame_drop_still_reports_recovered() {
        let mut rig = wire_rig();
        let mut device = wire_device(&mut rig, 0x80, false);
        let outcome = run_wire(&mut rig, &mut device, 8, 16).unwrap();
        assert_eq!(
            outcome,
            NicWireOutcome {
                attempted: 8,
                tx_ok: 8,
                rx_ok: 7,
                missing_mask: 0x80,
                errors: 0,
                recovered: true,
                rx_polls: 107,
                rx_wait_nanos: 107_000_000,
            },
            "only the final frame dropping still proves the receiver was alive"
        );
        assert_eq!(
            device.wrote(E1000_REG_CTRL).map(|v| v & E1000_CTRL_RST),
            Some(E1000_CTRL_RST),
            "a lossy probe must reset the device before returning"
        );
    }

    #[test]
    fn wire_probe_reconciles_a_late_echo_instead_of_failing() {
        let mut rig = wire_rig();
        // seq 0 is deferred until seq 1 is sent (so it times out first) and
        // seq 1 is dropped: the late seq 0 echo arrives while seq 1 is awaited.
        let mut device = wire_device_full(&mut rig, 0x02, 0x01, false);
        let outcome = run_wire(&mut rig, &mut device, 2, 16).unwrap();
        assert_eq!(
            outcome,
            NicWireOutcome {
                attempted: 2,
                tx_ok: 2,
                rx_ok: 1,
                missing_mask: 0x02,
                errors: 0,
                recovered: true,
                rx_polls: 201,
                rx_wait_nanos: 201_000_000,
            },
            "a late echo clears its missing bit instead of failing the probe"
        );
    }

    #[test]
    fn wire_probe_resets_on_errors_but_not_on_clean_echo() {
        let mut rig = wire_rig();
        let mut corrupt = wire_device(&mut rig, 0x24, true);
        let bad = run_wire(&mut rig, &mut corrupt, 8, 16).unwrap();
        assert!(bad.errors > 0);
        assert_eq!(
            corrupt.wrote(E1000_REG_CTRL).map(|v| v & E1000_CTRL_RST),
            Some(E1000_CTRL_RST),
            "a fail-closed probe must not leave the NIC enabled"
        );

        let mut rig2 = wire_rig();
        let mut clean = wire_device(&mut rig2, 0, false);
        let good = run_wire(&mut rig2, &mut clean, 8, 16).unwrap();
        assert_eq!(good.errors, 0);
        assert_eq!(good.missing_mask, 0);
        assert_eq!(
            clean.wrote(E1000_REG_CTRL).map(|v| v & E1000_CTRL_RST),
            Some(0),
            "a clean echo-all probe leaves the NIC enabled"
        );
    }

    #[test]
    fn timed_rx_poll_uses_wall_clock_not_spin_count() {
        let ring = [0u8; E1000_DESCRIPTOR_LEN];
        let mut clock_calls = 0u32;
        let mut clock = || {
            clock_calls += 1;
            (clock_calls as u64) * 1_000_000
        };
        let (result, stats) = poll_rx_slot_timed(
            &ring,
            0,
            &mut clock,
            NIC_WIRE_RX_TIMEOUT_NANOS,
            2,
            NIC_WIRE_RX_HARD_POLLS,
        );
        assert_eq!(result, Err(NicBringupError::RxTimeout));
        assert!(
            u64::from(clock_calls) >= NIC_WIRE_RX_TIMEOUT_NANOS / 1_000_000,
            "must keep polling for the whole time budget despite a spin guard of 2"
        );
        assert_eq!(stats.polls, 100, "the wall-clock budget drove the wait");
        assert_eq!(stats.wait_nanos, NIC_WIRE_RX_TIMEOUT_NANOS);

        let mut frozen_calls = 0u32;
        let mut frozen = || {
            frozen_calls += 1;
            0u64
        };
        let (result, stats) = poll_rx_slot_timed(
            &ring,
            0,
            &mut frozen,
            NIC_WIRE_RX_TIMEOUT_NANOS,
            2,
            NIC_WIRE_RX_HARD_POLLS,
        );
        assert_eq!(result, Err(NicBringupError::RxTimeout));
        assert!(
            frozen_calls <= 4,
            "a frozen clock must still terminate on the poll bound"
        );
        assert_eq!(stats.polls, 2, "the frozen-clock guard bounds the polls");
        assert_eq!(stats.wait_nanos, 0, "a frozen clock spans no nanos");

        // REVIEW #1415 nit 2: a slowly crawling clock (one tick per poll) is
        // neither frozen nor near the time budget, so only the hard poll cap
        // can terminate it.
        let mut crawling_calls = 0u64;
        let mut crawling = || {
            crawling_calls = crawling_calls.saturating_add(1);
            crawling_calls
        };
        let (result, stats) = poll_rx_slot_timed(
            &ring,
            0,
            &mut crawling,
            NIC_WIRE_RX_TIMEOUT_NANOS,
            NIC_WIRE_RX_HARD_POLLS,
            8,
        );
        assert_eq!(result, Err(NicBringupError::RxTimeout));
        assert!(
            crawling_calls <= 9,
            "a crawling clock must be bounded by the hard poll cap, not the time budget"
        );
        assert_eq!(stats.polls, 8, "the hard cap bounds the crawl polls");
        assert_eq!(stats.wait_nanos, 8, "the measured wait spans 8 ticks");
    }

    #[test]
    fn wire_probe_refuses_bad_geometry_without_ringing_the_tail() {
        let mut rig = wire_rig();
        let mut device = wire_device(&mut rig, 0, false);
        assert_eq!(
            run_wire(&mut rig, &mut device, 0, 16),
            Err(NicBringupError::BadSlot)
        );
        assert_eq!(
            run_wire(&mut rig, &mut device, 8, 0),
            Err(NicBringupError::BadSlot)
        );
        let (tx, rx) = burst_specs(&rig);
        let mut clock = stepped_clock(1_000);
        let mut settle = || {};
        let mut other = PageFrame([0u8; 4096]);
        assert_eq!(
            run_wire_loss_probe(
                &mut device,
                WIRE_MAC,
                tx,
                &mut rig.tx_ring.0,
                rig.tx_frame.0.as_ptr() as u64,
                &mut other.0,
                64,
                rx,
                &mut rig.rx_ring.0,
                rig.rx_frame.0.as_ptr() as u64,
                &rig.rx_frame.0,
                2048,
                WIRE_MAGIC,
                4,
                &mut clock,
                &mut settle,
                16,
            ),
            Err(NicBringupError::BadSlot),
            "a TX slice that is not the frame DMA buffer must be refused"
        );
        assert!(
            device.tdt_writes().is_empty(),
            "no refused wire probe may ring the TX tail"
        );
    }

    #[test]
    fn probe_records_service_ticks_and_polls_for_its_one_frame() {
        let mut rig = burst_rig();
        let (tx, rx) = burst_specs(&rig);
        let mut device = burst_device(&mut rig, None, false);
        let mut clock = stepped_clock(1_000);
        let mut settled = false;
        let mut settle = || settled = true;
        let outcome = run_loopback_probe(
            &mut device,
            tx,
            &mut rig.tx_ring.0,
            rig.tx_frame.0.as_ptr() as u64,
            64,
            rx,
            &mut rig.rx_ring.0,
            rig.rx_frame.0.as_ptr() as u64,
            2048,
            &mut clock,
            &mut settle,
            16,
        )
        .unwrap();
        assert!(settled, "the probe must settle the RCTL flush timer once");
        assert!(outcome.tx_done && outcome.rx_done);
        assert_eq!(
            outcome.service_polls, 2,
            "both completions land on the first spin, so one TX + one RX poll"
        );
        assert!(
            outcome.service_ticks > 0,
            "the service window must span the poll loop"
        );
    }

    #[test]
    fn service_cost_equal_frames_ratio_thousand_passes() {
        // 8-frame burst: slot 0 costs 1000 ticks, the 7 steady frames total
        // 7000 ticks, so the slot-0-excluded per-frame cost is 1000.
        let cost = measure_service_cost(1_000, 4, 8_000, 32, 8, 1_000, 7_000, 7);
        assert_eq!(cost.per_frame_ticks, 1_000);
        assert_eq!(cost.ratio_milli, 1_000);
        assert_eq!(cost.cold_ratio_milli, 1_000);
        assert!(!cost.cold_start_dominates);
        assert!(cost.ok);
    }

    #[test]
    fn service_cost_shared_cheaper_per_frame_still_passes() {
        let cost = measure_service_cost(1_000, 4, 4_000, 32, 8, 500, 3_500, 7);
        assert_eq!(cost.per_frame_ticks, 500);
        assert_eq!(cost.ratio_milli, 500);
        assert!(
            cost.ok,
            "sharing that costs less per frame is not a failure"
        );
    }

    #[test]
    fn service_cost_rejects_zero_and_degenerate_arms() {
        assert!(
            !measure_service_cost(0, 4, 8_000, 32, 8, 1_000, 7_000, 7).ok,
            "one=0"
        );
        assert!(
            !measure_service_cost(1_000, 4, 0, 0, 8, 1_000, 7_000, 7).ok,
            "shared=0"
        );
        assert!(
            !measure_service_cost(1_000, 0, 8_000, 32, 8, 1_000, 7_000, 7).ok,
            "polls1=0"
        );
        assert!(
            !measure_service_cost(1_000, 4, 8_000, 0, 8, 1_000, 7_000, 7).ok,
            "pollsN=0"
        );
        assert!(
            !measure_service_cost(1_000, 4, 8_000, 32, 0, 1_000, 7_000, 7).ok,
            "frames=0"
        );
        // A burst under one tick per steady frame floors per_frame_ticks to 0.
        assert!(!measure_service_cost(1_000, 4, 8_000, 32, 8, 1_000, 4, 7).ok);
        // No steady sample: slot 0 was the only serviced frame, so the burst
        // cannot supply a warm per-frame cost and must fail closed.
        assert!(
            !measure_service_cost(1_000, 4, 1_000, 32, 1, 1_000, 0, 0).ok,
            "steady_frames=0 must fail closed"
        );
        // A partial steady sample (not frames-1) must also fail closed rather
        // than divide a truncated burst into a per-frame claim.
        assert!(
            !measure_service_cost(1_000, 4, 8_000, 32, 8, 1_000, 5_000, 5).ok,
            "steady_frames != frames-1 must fail closed"
        );
    }

    #[test]
    fn service_cost_rejects_per_frame_cost_more_than_double() {
        let cost = measure_service_cost(1_000, 4, 24_000, 32, 8, 1_000, 21_000, 7);
        assert_eq!(cost.ratio_milli, 3_000);
        assert!(!cost.ok, "3x per-frame service cost must fail closed");
        assert!(
            measure_service_cost(1_000, 4, 16_000, 32, 8, 1_000, 14_000, 7).ok,
            "exactly 2x is the inclusive boundary"
        );
        assert!(
            !measure_service_cost(1_000, 4, 16_008, 32, 8, 1_000, 14_007, 7).ok,
            "2001 per-mille is over the boundary (14007/7 = 2001)"
        );
    }

    #[test]
    fn service_cost_flags_cold_start_dominance() {
        // Cold slot 0 costs 8x a steady frame: the burst cost is cold-dominated.
        let cold = measure_service_cost(1_000, 4, 15_000, 32, 8, 8_000, 7_000, 7);
        assert_eq!(cold.per_frame_ticks, 1_000);
        assert_eq!(cold.cold_ratio_milli, 8_000);
        assert!(cold.cold_start_dominates);
        assert!(
            cold.ok,
            "the steady arm is still within the cost gate; only the claim is relabeled"
        );
        // Exactly 2x cold/steady is the inclusive non-dominance boundary.
        let boundary = measure_service_cost(1_000, 4, 9_000, 32, 8, 2_000, 7_000, 7);
        assert_eq!(boundary.cold_ratio_milli, 2_000);
        assert!(!boundary.cold_start_dominates);
        // One per-mille over the boundary dominates.
        let over = measure_service_cost(1_000, 4, 9_001, 32, 8, 2_001, 7_000, 7);
        assert_eq!(over.cold_ratio_milli, 2_001);
        assert!(over.cold_start_dominates);
    }

    /// Read/write register-file shim implementing both `Mmio` and `MmioWrite`,
    /// so the link/address bring-up can be driven end-to-end on the host.
    /// `STATUS` reports link-up by default unless a test overrides it. A `CTRL`
    /// write's `RST` bit self-clears on store, modeling the hardware.
    struct RegFile {
        regs: std::collections::BTreeMap<u32, u32>,
        writes: std::vec::Vec<(u32, u32)>,
        refuse_write: Option<u32>,
        mdic_fail: bool,
        mdic_stall: bool,
        mdic_data: u32,
    }

    impl RegFile {
        fn new() -> Self {
            let mut regs = std::collections::BTreeMap::new();
            regs.insert(E1000_REG_STATUS, E1000_STATUS_LU);
            Self {
                regs,
                writes: std::vec::Vec::new(),
                refuse_write: None,
                mdic_fail: false,
                mdic_stall: false,
                mdic_data: 0,
            }
        }

        fn with_mdic_data(mut self, data: u32) -> Self {
            self.mdic_data = data;
            self
        }

        fn with(mut self, offset: u32, value: u32) -> Self {
            self.regs.insert(offset, value);
            self
        }

        fn refusing(mut self, offset: u32) -> Self {
            self.refuse_write = Some(offset);
            self
        }

        fn with_mdic_failure(mut self) -> Self {
            self.mdic_fail = true;
            self
        }

        fn with_mdic_stall(mut self) -> Self {
            self.mdic_stall = true;
            self
        }

        fn wrote(&self, offset: u32) -> Option<u32> {
            self.writes
                .iter()
                .rev()
                .find(|entry| entry.0 == offset)
                .map(|entry| entry.1)
        }

        fn position(&self, offset: u32) -> usize {
            self.writes
                .iter()
                .position(|entry| entry.0 == offset)
                .unwrap_or(usize::MAX)
        }

        fn wrote_reset(&self) -> bool {
            self.writes
                .iter()
                .any(|entry| entry.0 == E1000_REG_CTRL && entry.1 & E1000_CTRL_RST != 0)
        }
    }

    impl crate::nvme::provider_sealed::Sealed for RegFile {}

    impl crate::nvme::Mmio for RegFile {
        const SOURCE: crate::nvme::NvmeSource = crate::nvme::NvmeSource::Fixture;

        fn read_u32(&self, offset: u32) -> Option<u32> {
            self.regs.get(&offset).copied()
        }

        fn read_u64(&self, _offset: u32) -> Option<u64> {
            None
        }
    }

    impl crate::nvme::MmioWrite for RegFile {
        fn write_u32(&mut self, offset: u32, value: u32) -> bool {
            self.writes.push((offset, value));
            if self.refuse_write == Some(offset) {
                return false;
            }
            let stored = if offset == E1000_REG_CTRL {
                value & !E1000_CTRL_RST
            } else if offset == E1000_REG_MDIC {
                if self.mdic_fail {
                    value | E1000_MDIC_ERROR
                } else if self.mdic_stall {
                    value & !E1000_MDIC_READY
                } else {
                    (value & !0xFFFF) | self.mdic_data | E1000_MDIC_READY
                }
            } else {
                value
            };
            self.regs.insert(offset, stored);
            true
        }
    }

    /// A monotonic nanosecond clock that advances `step` on every read, so a
    /// time-bounded wait makes deterministic progress on the host.
    fn stepped_clock(step: u64) -> impl FnMut() -> u64 {
        let mut now = 0u64;
        move || {
            now += step;
            now
        }
    }

    #[test]
    fn link_is_up_reads_status_lu_and_treats_absent_as_down() {
        assert!(link_is_up(&RegFile::new()));
        assert!(!link_is_up(&RegFile::new().with(E1000_REG_STATUS, 0)));
        let absent = RegFile {
            regs: std::collections::BTreeMap::new(),
            writes: std::vec::Vec::new(),
            refuse_write: None,
            mdic_fail: false,
            mdic_stall: false,
            mdic_data: 0,
        };
        assert!(!link_is_up(&absent), "an unreadable STATUS is not link-up");
    }

    #[test]
    fn set_link_up_preserves_other_ctrl_bits() {
        let mut mmio = RegFile::new().with(E1000_REG_CTRL, 0x0000_0400);
        set_link_up(&mut mmio).unwrap();
        assert_eq!(mmio.wrote(E1000_REG_CTRL), Some(0x0000_0440));
    }

    #[test]
    fn set_link_up_fails_closed_when_ctrl_unreadable() {
        let mut mmio = RegFile {
            regs: std::collections::BTreeMap::new(),
            writes: std::vec::Vec::new(),
            refuse_write: None,
            mdic_fail: false,
            mdic_stall: false,
            mdic_data: 0,
        };
        assert_eq!(set_link_up(&mut mmio), Err(NicBringupError::ReadRefused));
        assert!(mmio.writes.is_empty(), "no write on a refused read");
    }

    #[test]
    fn wait_link_up_returns_immediately_when_up() {
        let mut clock = stepped_clock(1_000_000);
        assert_eq!(wait_link_up(&RegFile::new(), &mut clock, 0), Ok(()));
    }

    #[test]
    fn wait_link_up_is_time_bounded_and_fails_closed() {
        let mut clock = stepped_clock(1_000_000);
        assert_eq!(
            wait_link_up(
                &RegFile::new().with(E1000_REG_STATUS, 0),
                &mut clock,
                4_000_000
            ),
            Err(NicBringupError::LinkDown)
        );
    }

    #[test]
    fn wait_link_up_reports_read_refused_not_link_down() {
        let absent = RegFile {
            regs: std::collections::BTreeMap::new(),
            writes: std::vec::Vec::new(),
            refuse_write: None,
            mdic_fail: false,
            mdic_stall: false,
            mdic_data: 0,
        };
        let mut clock = stepped_clock(1_000_000);
        assert_eq!(
            wait_link_up(&absent, &mut clock, NIC_LINK_TIMEOUT_NANOS),
            Err(NicBringupError::ReadRefused),
            "a refused STATUS read must not be misreported as link-down"
        );
    }

    #[test]
    fn wait_link_up_terminates_on_a_frozen_clock() {
        // REVIEW #1317 F9: STATUS stays readable-but-not-up and the clock never
        // advances, so the wall-clock budget can never fire. The frozen-poll
        // bound must still terminate with LinkDown instead of hanging boot.
        let mut clock = || 0u64;
        assert_eq!(
            wait_link_up(
                &RegFile::new().with(E1000_REG_STATUS, 0),
                &mut clock,
                NIC_LINK_TIMEOUT_NANOS
            ),
            Err(NicBringupError::LinkDown),
            "a frozen clock must not spin the single-threaded boot path forever"
        );
    }

    #[test]
    fn program_receive_address_pins_slot0_and_valid_bit() {
        let mut mmio = RegFile::new();
        let mac = MacAddress::new([0x52, 0x54, 0x00, 0x12, 0x34, 0x56]);
        program_receive_address(&mut mmio, mac).unwrap();
        assert_eq!(mmio.wrote(E1000_REG_RAL0), Some(0x1200_5452));
        assert_eq!(mmio.wrote(E1000_REG_RAH0), Some(0x8000_5634));
    }

    #[test]
    fn bring_up_nic_programs_link_address_and_rings_in_order() {
        let mut mmio = RegFile::new().with(E1000_REG_CTRL, 0);
        let tx = NicRingSpec::new(0x2000, 128).unwrap();
        let rx = NicRingSpec::new(0x3000, 256).unwrap();
        let mac = MacAddress::new([0x52, 0x54, 0x00, 0x12, 0x34, 0x56]);
        let mut clock = stepped_clock(1_000_000);
        bring_up_nic(&mut mmio, mac, tx, rx, &mut clock).unwrap();

        assert_eq!(mmio.wrote(E1000_REG_CTRL), Some(E1000_CTRL_SLU));
        assert_eq!(mmio.wrote(E1000_REG_RAL0), Some(0x1200_5452));
        assert_eq!(mmio.wrote(E1000_REG_RAH0), Some(0x8000_5634));
        assert_eq!(mmio.wrote(E1000_REG_RDBAL), Some(0x3000));
        assert_eq!(mmio.wrote(E1000_REG_RDT), Some(15));
        assert_eq!(mmio.wrote(E1000_REG_TDBAL), Some(0x2000));
        assert_eq!(mmio.wrote(E1000_REG_RCTL), Some(E1000_RCTL_VALUE));
        assert_eq!(mmio.wrote(E1000_REG_TCTL), Some(E1000_TCTL_VALUE));
        assert!(!mmio.wrote_reset(), "a clean bring-up must not reset");

        let ctrl = mmio.position(E1000_REG_CTRL);
        let ral = mmio.position(E1000_REG_RAL0);
        let rdbal = mmio.position(E1000_REG_RDBAL);
        let rctl = mmio.position(E1000_REG_RCTL);
        assert!(
            ctrl < ral && ral < rdbal && rdbal < rctl,
            "link raise -> receive address -> rings -> enable order"
        );
    }

    #[test]
    fn bring_up_nic_fails_closed_on_link_down_without_arming_rings() {
        let mut mmio = RegFile::new()
            .with(E1000_REG_STATUS, 0)
            .with(E1000_REG_CTRL, 0);
        let tx = NicRingSpec::new(0x2000, 128).unwrap();
        let rx = NicRingSpec::new(0x3000, 128).unwrap();
        let mut clock = stepped_clock(1_000_000);
        assert_eq!(
            bring_up_nic(&mut mmio, MacAddress::BROADCAST, tx, rx, &mut clock),
            Err(NicBringupError::LinkDown)
        );
        for offset in [
            E1000_REG_RAL0,
            E1000_REG_RAH0,
            E1000_REG_RDBAL,
            E1000_REG_TDBAL,
            E1000_REG_RCTL,
            E1000_REG_TCTL,
        ] {
            assert_eq!(
                mmio.wrote(offset),
                None,
                "a down link must not touch the receive address, rings, or enables"
            );
        }
        assert!(
            mmio.wrote_reset(),
            "after a mid-sequence failure the device is reset (REVIEW #1315 F4)"
        );
    }

    #[test]
    fn bring_up_nic_resets_device_after_a_late_write_failure() {
        let mut mmio = RegFile::new()
            .with(E1000_REG_CTRL, 0)
            .refusing(E1000_REG_TCTL);
        let tx = NicRingSpec::new(0x2000, 128).unwrap();
        let rx = NicRingSpec::new(0x3000, 128).unwrap();
        let mut clock = stepped_clock(1_000_000);
        assert_eq!(
            bring_up_nic(&mut mmio, MacAddress::BROADCAST, tx, rx, &mut clock),
            Err(NicBringupError::WriteRefused),
            "the original error is returned, not the best-effort reset result"
        );
        assert!(
            mmio.wrote_reset(),
            "an enabled-RX/TX-off failure resets the device so retry is clean"
        );
        let reset_at = mmio
            .writes
            .iter()
            .position(|entry| entry.0 == E1000_REG_CTRL && entry.1 & E1000_CTRL_RST != 0)
            .unwrap();
        assert!(
            reset_at > mmio.position(E1000_REG_TCTL),
            "reset follows the failing write, not before it"
        );
    }

    #[test]
    fn reset_device_succeeds_when_ctrl_rst_self_clears() {
        let mut mmio = RegFile::new();
        assert_eq!(reset_device(&mut mmio), Ok(()));
        assert!(mmio.wrote_reset());
        assert_eq!(
            mmio.regs
                .get(&E1000_REG_CTRL)
                .copied()
                .map(|v| v & E1000_CTRL_RST),
            Some(0),
            "the modeled reset bit self-clears on store"
        );
    }

    /// REVIEW #1335 F4: the probe must let the `RCTL`-armed flush timer expire
    /// before it rings the TX tail. The live path cannot run on the host, so pin
    /// the order source-side: receiver enable -> settle -> PHY loopback ->
    /// transmitter -> `TDT`. Needles via `concat!` so this test's own source
    /// cannot self-match through `include_str!`.
    #[test]
    fn loopback_probe_settles_rx_flush_before_ringing_tail() {
        const SRC: &str = include_str!("net.rs");
        let func = SRC
            .find(concat!("pub fn run_", "loopback_probe<"))
            .expect("run_loopback_probe must exist");
        // Scope to the live build-up (up to the TDT doorbell) so the test
        // module's own needles cannot satisfy the ordering.
        let doorbell = SRC[func..]
            .find(concat!("E1000_REG_", "TDT, 1)"))
            .expect("the probe must ring the TX tail");
        let body = &SRC[func..func + doorbell];
        let recv = body
            .find(concat!("enable_", "receiver(mmio)?;"))
            .expect("the probe must enable the receiver");
        let settle = body
            .find(concat!("settle", "();"))
            .expect("the probe must settle the RCTL flush timer");
        let phy = body
            .find(concat!("enable_phy_", "loopback(mmio)?;"))
            .expect("the probe must enable PHY loopback");
        let tx = body
            .find(concat!("enable_", "transmitter(mmio)"))
            .expect("the probe must enable the transmitter");
        assert!(
            recv < settle && settle < phy && phy < tx,
            "receiver enable -> settle -> PHY loopback -> transmitter must run in order"
        );
    }

    /// Configurable fake e1000 that gates RX on the *stored* `RCTL.EN` bit, so
    /// the host test can independently flip each failure mode the drop witness
    /// must reject. TX/RX completions are written on the `TDT` doorbell exactly
    /// like [`BurstDevice`], except RX always targets the ring head (the
    /// negative frame leaves the head parked at slot 0 for the after-positive).
    struct DropDevice {
        regs: std::collections::BTreeMap<u32, u32>,
        writes: std::vec::Vec<(u32, u32)>,
        tx_ring: *mut u8,
        rx_ring: *mut u8,
        tx_frame: *const u8,
        rx_frame: *mut u8,
        rx_head: usize,
        /// `false` models a disable write that silently does not clear `EN`.
        disable_clears_en: bool,
        /// `true` models a broken drop that still completes RX with `EN=0`.
        rx_when_disabled: bool,
        /// `false` models a TX descriptor that never reports `DD`.
        tx_completes: bool,
        /// Device-written RX error bits for the negative frame.
        negative_errors: u8,
        /// `false` models the after-positive frame never being received.
        positive_completes: bool,
    }

    impl DropDevice {
        fn wrote(&self, offset: u32) -> Option<u32> {
            self.writes
                .iter()
                .rev()
                .find(|entry| entry.0 == offset)
                .map(|entry| entry.1)
        }
    }

    impl crate::nvme::provider_sealed::Sealed for DropDevice {}

    impl crate::nvme::Mmio for DropDevice {
        const SOURCE: crate::nvme::NvmeSource = crate::nvme::NvmeSource::Fixture;

        fn read_u32(&self, offset: u32) -> Option<u32> {
            self.regs.get(&offset).copied()
        }

        fn read_u64(&self, _offset: u32) -> Option<u64> {
            None
        }
    }

    impl crate::nvme::MmioWrite for DropDevice {
        fn write_u32(&mut self, offset: u32, value: u32) -> bool {
            self.writes.push((offset, value));
            if offset == E1000_REG_TDT && value > 0 {
                let slot = (value - 1) as usize;
                // SAFETY: the test owns the rings/frames for the whole call and
                // publishes their raw pointers only to this shim.
                unsafe {
                    let tx_off = slot * E1000_DESCRIPTOR_LEN;
                    let tx_len = u16::from_le_bytes([
                        *self.tx_ring.add(tx_off + 8),
                        *self.tx_ring.add(tx_off + 9),
                    ]);
                    if self.tx_completes {
                        *self.tx_ring.add(tx_off + 12) |= TX_DESC_STATUS_DD;
                    }
                    let enabled = self
                        .regs
                        .get(&E1000_REG_RCTL)
                        .is_some_and(|v| v & E1000_RCTL_EN != 0);
                    let want_rx = (enabled || self.rx_when_disabled)
                        && (value != 2 || self.positive_completes);
                    if want_rx {
                        core::ptr::copy_nonoverlapping(
                            self.tx_frame,
                            self.rx_frame,
                            tx_len as usize,
                        );
                        let rx_off = self.rx_head * E1000_DESCRIPTOR_LEN;
                        let rx_len = tx_len + 4;
                        *self.rx_ring.add(rx_off + 8) = rx_len as u8;
                        *self.rx_ring.add(rx_off + 9) = (rx_len >> 8) as u8;
                        *self.rx_ring.add(rx_off + 12) = RX_DESC_STATUS_DD | RX_DESC_STATUS_EOP;
                        *self.rx_ring.add(rx_off + 13) =
                            if value == 1 { self.negative_errors } else { 0 };
                        self.rx_head += 1;
                    }
                }
                self.regs.insert(offset, value);
                return true;
            }
            let stored = if offset == E1000_REG_CTRL {
                value & !E1000_CTRL_RST
            } else if offset == E1000_REG_MDIC {
                value | E1000_MDIC_READY
            } else if offset == E1000_REG_RCTL
                && value & E1000_RCTL_EN == 0
                && !self.disable_clears_en
            {
                value | E1000_RCTL_EN
            } else {
                value
            };
            self.regs.insert(offset, stored);
            true
        }
    }

    fn drop_device(rig: &mut BurstRig) -> DropDevice {
        let mut regs = std::collections::BTreeMap::new();
        regs.insert(E1000_REG_STATUS, E1000_STATUS_LU);
        regs.insert(E1000_REG_CTRL, 0);
        DropDevice {
            regs,
            writes: std::vec::Vec::new(),
            tx_ring: rig.tx_ring.0.as_mut_ptr(),
            rx_ring: rig.rx_ring.0.as_mut_ptr(),
            tx_frame: rig.tx_frame.0.as_ptr(),
            rx_frame: rig.rx_frame.0.as_mut_ptr(),
            rx_head: 0,
            disable_clears_en: true,
            rx_when_disabled: false,
            tx_completes: true,
            negative_errors: 0,
            positive_completes: true,
        }
    }

    /// Run the witness on `rig`/`device`, returning the outcome plus the number
    /// of times the settle closure ran (two on a real enable/disable/re-enable
    /// transition; one when the disable did not stick and the positive is
    /// skipped).
    fn run_drop(rig: &mut BurstRig, device: &mut DropDevice) -> (NicRxdDropOutcome, u32) {
        let (tx, rx) = burst_specs(rig);
        let mut clock = stepped_clock(1_000);
        let mut settles = 0u32;
        let mut settle = || settles += 1;
        let outcome = run_rx_disabled_drop(
            device,
            tx,
            &mut rig.tx_ring.0,
            rig.tx_frame.0.as_ptr() as u64,
            64,
            rx,
            &mut rig.rx_ring.0,
            rig.rx_frame.0.as_ptr() as u64,
            &rig.rx_frame.0,
            2048,
            b"BASEOS-NIC-RING!",
            &mut clock,
            &mut settle,
            16,
        )
        .unwrap();
        (outcome, settles)
    }

    #[test]
    fn rxd_drop_witness_proves_enabled_then_disabled_drop_with_after_positive() {
        let mut rig = burst_rig();
        let mut device = drop_device(&mut rig);
        let (outcome, settles) = run_drop(&mut rig, &mut device);
        assert_eq!(
            settles, 2,
            "the witness must settle after the disable and the re-enable"
        );
        assert!(outcome.rctl_en_before_disable);
        assert!(!outcome.rctl_en_after_disable);
        assert!(outcome.tx_done);
        assert!(
            !outcome.rx_dd,
            "a disabled receiver must leave the armed descriptor untouched"
        );
        assert!(!outcome.rx_accepted);
        assert_eq!(outcome.rx_errors, 0);
        assert!(outcome.positive_tx_done);
        assert!(outcome.positive_rx_done, "the after-positive must land");
        assert!(outcome.positive_accepted);
        assert_eq!(outcome.positive_len, 68);
        assert_eq!(outcome.positive_errors, 0);
        assert!(outcome.passed());
        assert_eq!(
            device.wrote(E1000_REG_RCTL),
            Some(E1000_RCTL_VALUE),
            "the device must be left re-enabled as the positive control set it"
        );
    }

    #[test]
    fn rxd_drop_witness_fails_when_disable_does_not_stick() {
        let mut rig = burst_rig();
        let mut device = drop_device(&mut rig);
        device.disable_clears_en = false;
        let (outcome, _) = run_drop(&mut rig, &mut device);
        assert!(
            outcome.rctl_en_after_disable,
            "the RCTL readback must expose the write that did not stick"
        );
        assert!(
            !outcome.passed(),
            "a still-enabled receiver must not be dressed as a drop"
        );
    }

    #[test]
    fn rxd_drop_witness_fails_when_disabled_receiver_still_completes() {
        let mut rig = burst_rig();
        let mut device = drop_device(&mut rig);
        device.rx_when_disabled = true;
        let (outcome, _) = run_drop(&mut rig, &mut device);
        assert!(!outcome.rctl_en_after_disable);
        assert!(outcome.rx_dd, "a completion while EN=0 is a failed drop");
        assert!(outcome.rx_accepted);
        assert!(!outcome.passed());
    }

    #[test]
    fn rxd_drop_witness_fails_on_negative_rx_error_bits() {
        let mut rig = burst_rig();
        let mut device = drop_device(&mut rig);
        device.rx_when_disabled = true;
        device.negative_errors = 0x20;
        let (outcome, _) = run_drop(&mut rig, &mut device);
        assert!(outcome.rx_dd);
        assert_eq!(outcome.rx_errors, 0x20);
        assert!(!outcome.passed());
    }

    #[test]
    fn rxd_drop_witness_fails_when_tx_never_completes() {
        let mut rig = burst_rig();
        let mut device = drop_device(&mut rig);
        device.tx_completes = false;
        let (outcome, _) = run_drop(&mut rig, &mut device);
        assert!(!outcome.tx_done);
        assert!(!outcome.passed());
    }

    #[test]
    fn rxd_drop_witness_fails_without_the_after_positive() {
        let mut rig = burst_rig();
        let mut device = drop_device(&mut rig);
        device.positive_completes = false;
        let (outcome, _) = run_drop(&mut rig, &mut device);
        assert!(!outcome.rctl_en_after_disable);
        assert!(!outcome.rx_dd);
        assert!(outcome.positive_tx_done);
        assert!(
            !outcome.positive_rx_done,
            "without the after-positive the drop is not attributable to EN=0"
        );
        assert!(!outcome.passed());
    }

    struct QueuedIrq(std::collections::VecDeque<u32>);

    impl QueuedIrq {
        fn new(values: &[u32]) -> Self {
            Self(values.iter().copied().collect())
        }
    }

    impl NicIrqSource for QueuedIrq {
        fn take_irq(&mut self) -> Option<u32> {
            self.0.pop_front()
        }
    }

    #[test]
    fn rx_irq_counter_records_only_rx_causes_and_drains() {
        let gate = unsafe { IrqGuard::enter() };
        let counter = RxIrqCounter::new();
        counter.record_isr(&gate, E1000_ICR_RXT0);
        assert_eq!(counter.pending(), 1);
        assert_eq!(counter.completions(), 1);
        counter.record_isr(&gate, 0);
        counter.record_isr(&gate, 1 << 2);
        assert_eq!(counter.spurious(), 2);
        assert_eq!(counter.pending(), 1, "spurious causes never add a wakeup");
        assert_eq!(counter.completions(), 1);
        assert_eq!(counter.take_pending(&gate), 1);
        assert_eq!(counter.take_pending(&gate), 0);
        assert_eq!(counter.completions(), 1, "drain does not erase history");
        counter.record_isr(&gate, E1000_ICR_RXDMT0 | E1000_ICR_RXO);
        assert_eq!(counter.pending(), 1, "one interrupt is one completion");
        assert_eq!(counter.completions(), 2);
        // The gate token is a type-level proof: the counter cannot be mutated
        // without `IrqGuard`. Spurious counter saturates rather than wraps.
        assert_eq!(counter.spurious(), 2);
    }

    #[test]
    fn enable_rx_interrupts_claims_and_services_the_irq_body() {
        let gate = unsafe { IrqGuard::enter() };
        let mut mmio = RegFile::new().with(E1000_REG_ICR, E1000_ICR_RXT0);
        let counter = RxIrqCounter::new();
        assert_eq!(service_nic_irq(&mmio, &counter, &gate), Ok(true));
        assert_eq!(counter.completions(), 1);
        assert_eq!(counter.pending(), 1);
        assert_eq!(
            claim_nic_interrupt(&RegFile::new()),
            Err(NicBringupError::ReadRefused),
            "absent ICR must fail closed"
        );
        enable_rx_interrupts(&mut mmio).unwrap();
        assert_eq!(mmio.wrote(E1000_REG_IMS), Some(E1000_IMS_RX));
        let spurious = RegFile::new().with(E1000_REG_ICR, 0);
        assert_eq!(service_nic_irq(&spurious, &counter, &gate), Ok(false));
        assert_eq!(counter.spurious(), 1);
        assert_eq!(counter.pending(), 1);
        assert_eq!(
            enable_rx_interrupts(&mut RegFile::new().refusing(E1000_REG_IMS)),
            Err(NicBringupError::WriteRefused)
        );
    }

    #[test]
    fn service_nic_irq_at_claims_raw_icr_and_state_drains() {
        let gate = unsafe { IrqGuard::enter() };
        // A real in-memory register page stands in for the identity-mapped BAR0
        // window, so the raw volatile `ICR` read is genuinely exercised.
        let mut regs = [0u32; 0x40];
        let base = regs.as_ptr() as u64;
        let icr_index = (E1000_REG_ICR / 4) as usize;
        let state = NicIrqState::new();
        assert!(!state.is_installed());
        assert_eq!(
            state.service(&gate),
            Err(NicBringupError::ReadRefused),
            "no installed base must fail closed"
        );
        // SAFETY: `base` addresses the local 4-aligned register page above.
        assert!(unsafe { state.install(base, 11) });
        assert!(state.is_installed());
        assert_eq!(state.line(), 11);
        // Interrupt side and task side hold shared references to the same
        // state; atomics make that interior mutability sound and un-cacheable
        // (REVIEW #1393 F1: no `&mut` alias and no cached `pending`).
        let isr = &state;
        let task = &state;
        // SAFETY: in-bounds slot of the local register page; volatile so the
        // compiler cannot elide the store the raw `ICR` read observes.
        unsafe { core::ptr::write_volatile(&mut regs[icr_index], E1000_ICR_RXT0) };
        assert_eq!(isr.service(&gate), Ok(true));
        assert_eq!(task.pending(), 1);
        assert_eq!(task.completions(), 1);
        // SAFETY: as above; a non-RX cause is still a real `ICR` value.
        unsafe { core::ptr::write_volatile(&mut regs[icr_index], 1 << 2) };
        assert_eq!(isr.service(&gate), Ok(false), "non-RX cause is spurious");
        assert_eq!(task.spurious(), 1);
        assert_eq!(task.pending(), 1, "spurious cause adds no wakeup");
        assert_eq!(task.take_pending(&gate), 1);
        assert_eq!(task.take_pending(&gate), 0);
        assert_eq!(task.completions(), 1, "drain does not erase history");
    }

    #[test]
    fn nic_irq_state_shared_refs_use_uncached_atomic_access() {
        let gate = unsafe { IrqGuard::enter() };
        let mut regs = [0u32; 0x40];
        let base = regs.as_ptr() as u64;
        let icr_index = (E1000_REG_ICR / 4) as usize;
        let state = NicIrqState::new();
        // SAFETY: `base` addresses the local 4-aligned register page above.
        assert!(unsafe { state.install(base, 11) });
        let isr = &state;
        let task = &state;
        // SAFETY: in-bounds slot of the local register page; volatile so the
        // store is visible to the raw `ICR` read.
        unsafe { core::ptr::write_volatile(&mut regs[icr_index], E1000_ICR_RXT0) };
        assert_eq!(isr.service(&gate), Ok(true));
        assert_eq!(task.pending(), 1, "task sees the ISR's pending write");
        assert_eq!(task.take_pending(&gate), 1);
        assert_eq!(isr.pending(), 0, "ISR sees the task's drain write");
        assert_eq!(task.completions(), 1, "completion history is shared");
    }

    #[test]
    fn service_nic_irq_at_and_install_reject_zero_base() {
        let gate = unsafe { IrqGuard::enter() };
        let counter = RxIrqCounter::new();
        assert_eq!(
            // SAFETY: base 0 is rejected before any dereference.
            unsafe { service_nic_irq_at(0, &counter, &gate) },
            Err(NicBringupError::ReadRefused)
        );
        assert_eq!(counter.completions(), 0);
        let state = NicIrqState::new();
        // SAFETY: base 0 is rejected without installing anything.
        assert!(!unsafe { state.install(0, 11) });
        assert!(!state.is_installed());
        assert_eq!(state.base(), 0);
        // Invalid routed lines are refused too: 0 is the timer's line and >15
        // has no PIC vector (S16 #135/#137).
        let regs = [0u32; 0x40];
        let base = regs.as_ptr() as u64;
        assert!(!unsafe { state.install(base, 0) });
        assert!(!unsafe { state.install(base, 16) });
        assert!(!state.is_installed());
        assert_eq!(state.line(), 0);
    }

    #[test]
    fn nic_isr_stub_saves_frame_and_calls_rust_body() {
        // S16 #135/#137: the EOI and spurious gate live in the host-tested
        // `deliver_nic_irq` dispatcher. The stub preserves the full interrupt
        // frame, calls the Rust body, and returns with `iretq`; it must NOT
        // keep an unconditional EOI (a spurious IRQ15 must not EOI the slave).
        let stub = nic_stub_text();
        assert!(stub.contains("baseos_isr_nic_master"));
        assert!(stub.contains("baseos_isr_nic_slave"));
        assert!(!stub.contains("and rsp"), "must not destroy the entry RSP");
        assert_eq!(stub.matches("call nic_irq_rust").count(), 2);
        assert_eq!(stub.matches("iretq").count(), 2, "each stub must return");
        assert!(
            !stub.contains("out 0x20, al") && !stub.contains("out 0xA0, al"),
            "conditional EOI must not remain an unconditional stub write: {stub}"
        );
        for reg in [
            "push rax", "push rcx", "push rdx", "push rsi", "push rdi", "push r8", "push r9",
            "push r10", "push r11", "pop r11", "pop r10", "pop r9", "pop r8", "pop rdi", "pop rsi",
            "pop rdx", "pop rcx", "pop rax",
        ] {
            assert!(stub.contains(reg), "stub must save/restore {reg}: {stub}");
        }
    }

    struct MockPic {
        master_isr: u8,
        slave_isr: u8,
        selected_isr: bool,
        writes: std::vec::Vec<(u16, u8)>,
    }

    impl MockPic {
        fn new(master_isr: u8, slave_isr: u8) -> Self {
            Self {
                master_isr,
                slave_isr,
                selected_isr: false,
                writes: std::vec::Vec::new(),
            }
        }

        fn eoi_writes(&self) -> std::vec::Vec<(u16, u8)> {
            self.writes
                .iter()
                .copied()
                .filter(|entry| entry.1 == crate::timer::PIC_EOI)
                .collect()
        }
    }

    impl NicPicPort for MockPic {
        fn write_port(&mut self, port: u16, value: u8) {
            if value == crate::timer::PIC_OCW3_READ_ISR {
                self.selected_isr = true;
            }
            self.writes.push((port, value));
        }

        fn read_port(&mut self, port: u16) -> u8 {
            if !self.selected_isr {
                // A read without the correct OCW3 select yields no ISR data,
                // so a wrong/lost OCW3 byte fails the real-interrupt tests.
                return 0;
            }
            self.selected_isr = false;
            match port {
                crate::timer::PICM_CMD => self.master_isr,
                crate::timer::PICS_CMD => self.slave_isr,
                _ => 0,
            }
        }
    }

    #[test]
    fn spurious_irq7_skips_service_and_eoi() {
        use crate::timer::{PICM_CMD, PIC_OCW3_READ_ISR};
        let mut pic = MockPic::new(0x00, 0xFF);
        let mut serviced = 0u32;
        let result = deliver_nic_irq(&mut pic, 7, || {
            serviced += 1;
            Ok(true)
        });
        assert_eq!(result, Ok(false));
        assert_eq!(serviced, 0, "spurious IRQ7 must not read ICR / record");
        assert!(pic.eoi_writes().is_empty(), "spurious IRQ7 must not EOI");
        assert_eq!(
            pic.writes,
            std::vec![(PICM_CMD, PIC_OCW3_READ_ISR)],
            "only the OCW3 ISR select is written"
        );
    }

    #[test]
    fn spurious_irq15_skips_service_and_sends_master_eoi_only() {
        use crate::timer::{PICM_CMD, PICS_CMD, PIC_EOI, PIC_OCW3_READ_ISR};
        let mut pic = MockPic::new(0xFF, 0x00);
        let mut serviced = 0u32;
        let result = deliver_nic_irq(&mut pic, 15, || {
            serviced += 1;
            Ok(true)
        });
        assert_eq!(result, Ok(false));
        assert_eq!(serviced, 0, "spurious IRQ15 must not read ICR / record");
        assert_eq!(
            pic.eoi_writes(),
            std::vec![(PICM_CMD, PIC_EOI)],
            "spurious IRQ15 EOIs only the master cascade, never the slave"
        );
        assert!(
            !pic.writes.contains(&(PICS_CMD, PIC_EOI)),
            "slave EOI on a spurious IRQ15 would clear an unrelated real line"
        );
        assert!(pic.writes.contains(&(PICS_CMD, PIC_OCW3_READ_ISR)));
    }

    #[test]
    fn real_irq7_and_irq15_service_then_eoi_their_halves() {
        use crate::timer::{PICM_CMD, PICS_CMD, PIC_EOI};
        // Real IRQ7: master ISR bit 7 set -> service once, one master EOI.
        let mut pic = MockPic::new(0x80, 0xFF);
        let mut serviced = 0u32;
        let result = deliver_nic_irq(&mut pic, 7, || {
            serviced += 1;
            Ok(true)
        });
        assert_eq!(result, Ok(true));
        assert_eq!(serviced, 1);
        assert_eq!(pic.eoi_writes(), std::vec![(PICM_CMD, PIC_EOI)]);
        // Real IRQ15: slave ISR bit 7 set -> service once, slave then master.
        let mut pic = MockPic::new(0xFF, 0x80);
        let mut serviced = 0u32;
        let result = deliver_nic_irq(&mut pic, 15, || {
            serviced += 1;
            Ok(true)
        });
        assert_eq!(result, Ok(true));
        assert_eq!(serviced, 1);
        assert_eq!(
            pic.eoi_writes(),
            std::vec![(PICS_CMD, PIC_EOI), (PICM_CMD, PIC_EOI)]
        );
    }

    #[test]
    fn non_edge_line_skips_isr_probe_and_eoi_error_still_runs() {
        use crate::timer::{PICM_CMD, PICS_CMD, PIC_EOI};
        // Line 11 cannot be spurious: no ISR read, just service + EOI.
        let mut pic = MockPic::new(0x00, 0x00);
        let mut serviced = 0u32;
        let result = deliver_nic_irq(&mut pic, 11, || {
            serviced += 1;
            Ok(false)
        });
        assert_eq!(result, Ok(false));
        assert_eq!(serviced, 1);
        assert!(
            !pic.writes
                .iter()
                .any(|entry| entry.1 == crate::timer::PIC_OCW3_READ_ISR),
            "non-spurious-capable line must not probe the ISR"
        );
        assert_eq!(
            pic.eoi_writes(),
            std::vec![(PICS_CMD, PIC_EOI), (PICM_CMD, PIC_EOI)]
        );
        // A refused ICR read on a real line still EOIs so the PIC cannot wedge.
        let mut pic = MockPic::new(0x80, 0xFF);
        let result = deliver_nic_irq(&mut pic, 7, || Err(NicBringupError::ReadRefused));
        assert_eq!(result, Err(NicBringupError::ReadRefused));
        assert_eq!(pic.eoi_writes(), std::vec![(PICM_CMD, PIC_EOI)]);
    }

    #[test]
    fn deliver_rejects_unroutable_lines_without_side_effects() {
        let mut pic = MockPic::new(0x80, 0x80);
        let mut serviced = 0u32;
        assert_eq!(
            deliver_nic_irq(&mut pic, 0, || {
                serviced += 1;
                Ok(true)
            }),
            Ok(false)
        );
        assert_eq!(
            deliver_nic_irq(&mut pic, 16, || {
                serviced += 1;
                Ok(true)
            }),
            Ok(false)
        );
        assert_eq!(serviced, 0);
        assert!(pic.writes.is_empty());
    }

    struct MockQuiesce {
        fail_mask: bool,
        fail_drain: bool,
        log: std::vec::Vec<&'static str>,
    }

    impl NicQuiesce for MockQuiesce {
        fn mask_nic(&mut self) -> Result<(), NicBringupError> {
            self.log.push("mask");
            if self.fail_mask {
                Err(NicBringupError::WriteRefused)
            } else {
                Ok(())
            }
        }

        fn drain_pending(&mut self) -> Result<(), NicBringupError> {
            self.log.push("drain");
            if self.fail_drain {
                Err(NicBringupError::ReadRefused)
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn quiesce_masks_drains_then_restores_pic() {
        let mut device = MockQuiesce {
            fail_mask: false,
            fail_drain: false,
            log: std::vec::Vec::new(),
        };
        let mut restore = 0u32;
        let result = quiesce_nic_irq(&mut device, || restore += 1);
        assert_eq!(result, Ok(()));
        assert_eq!(device.log, std::vec!["mask", "drain"]);
        assert_eq!(restore, 1);
    }

    #[test]
    fn quiesce_restores_pic_even_if_mask_or_drain_fails() {
        // Refused/zero-base IMC write: drain is skipped but PIC is restored.
        let mut device = MockQuiesce {
            fail_mask: true,
            fail_drain: false,
            log: std::vec::Vec::new(),
        };
        let mut restore = 0u32;
        let result = quiesce_nic_irq(&mut device, || restore += 1);
        assert_eq!(result, Err(NicBringupError::WriteRefused));
        assert_eq!(device.log, std::vec!["mask"]);
        assert_eq!(restore, 1, "PIC baseline restored on the mask-failure path");
        // ICR drain fails: PIC is still restored.
        let mut device = MockQuiesce {
            fail_mask: false,
            fail_drain: true,
            log: std::vec::Vec::new(),
        };
        let mut restore = 0u32;
        let result = quiesce_nic_irq(&mut device, || restore += 1);
        assert_eq!(result, Err(NicBringupError::ReadRefused));
        assert_eq!(device.log, std::vec!["mask", "drain"]);
        assert_eq!(
            restore, 1,
            "PIC baseline restored on the drain-failure path"
        );
    }

    fn run_irq_burst(
        rig: &mut BurstRig,
        device: &mut BurstDevice,
        irq: &mut QueuedIrq,
        counter: &RxIrqCounter,
        frames: u32,
        limit: u32,
    ) -> Result<NicIrqBurstOutcome, NicBringupError> {
        let (tx, rx) = burst_specs(rig);
        let mut clock = stepped_clock(1_000);
        let mut settled = false;
        let mut settle = || settled = true;
        let mut waiter = NicIrqSourceWait::new(counter, irq);
        let outcome = run_loopback_irq_burst(
            device,
            tx,
            &mut rig.tx_ring.0,
            rig.tx_frame.0.as_ptr() as u64,
            64,
            rx,
            &mut rig.rx_ring.0,
            rig.rx_frame.0.as_ptr() as u64,
            &rig.rx_frame.0,
            2048,
            b"BASEOS-NIC-RING!",
            frames,
            &mut clock,
            &mut settle,
            limit,
            &mut waiter,
        );
        assert!(settled, "bring-up must settle the RCTL flush timer once");
        outcome
    }

    #[test]
    fn irq_burst_services_frames_from_isr_completions() {
        let mut rig = burst_rig();
        let mut device = burst_device(&mut rig, None, false);
        let counter = RxIrqCounter::new();
        let mut irq = QueuedIrq::new(&[E1000_ICR_RXT0, E1000_ICR_RXT0]);
        let outcome =
            run_irq_burst(&mut rig, &mut device, &mut irq, &counter, 2, 64).expect("irq burst");
        assert_eq!(outcome.attempted, 2);
        assert_eq!(outcome.tx_ok, 2);
        assert_eq!(outcome.rx_ok, 2);
        assert_eq!(outcome.lost, 0);
        assert_eq!(outcome.irq_completions, 2);
        assert_eq!(outcome.spurious, 0);
        assert_eq!(outcome.last_rx_len, 68);
        assert_eq!(counter.completions(), 2);
        assert!(
            device
                .writes
                .iter()
                .any(|entry| entry.0 == E1000_REG_IMS && entry.1 == E1000_IMS_RX),
            "bring-up must unmask the device RX interrupt sources"
        );
    }

    #[test]
    fn irq_burst_fails_closed_without_interrupt_delivery() {
        let mut rig = burst_rig();
        let mut device = burst_device(&mut rig, None, false);
        let counter = RxIrqCounter::new();
        let mut irq = QueuedIrq::new(&[]);
        let outcome = run_irq_burst(&mut rig, &mut device, &mut irq, &counter, 1, 8)
            .expect("irq burst returns a counted loss, not a hang");
        assert_eq!(outcome.attempted, 1);
        assert_eq!(outcome.tx_ok, 0);
        assert_eq!(outcome.rx_ok, 0);
        assert_eq!(outcome.lost, 1);
        assert_eq!(
            outcome.wait_polls, 8,
            "no IRQ delivery means the full bound is waited; DD is not polled"
        );
        assert_eq!(outcome.irq_completions, 0);
    }

    #[test]
    fn irq_burst_ignores_non_rx_interrupt_causes() {
        let mut rig = burst_rig();
        let mut device = burst_device(&mut rig, None, false);
        let counter = RxIrqCounter::new();
        let lsc = 1 << 2;
        let mut irq = QueuedIrq::new(&[lsc, lsc, lsc, lsc]);
        let outcome = run_irq_burst(&mut rig, &mut device, &mut irq, &counter, 1, 4)
            .expect("spurious causes must not wake the service");
        assert_eq!(outcome.rx_ok, 0);
        assert_eq!(outcome.lost, 1);
        assert_eq!(outcome.spurious, 4);
        assert_eq!(outcome.irq_completions, 0);
        assert_eq!(counter.completions(), 0);
    }

    #[test]
    fn irq_burst_reports_delta_counts_after_prior_completions() {
        let mut rig = burst_rig();
        let mut device = burst_device(&mut rig, None, false);
        let counter = RxIrqCounter::new();
        let gate = unsafe { IrqGuard::enter() };
        counter.record_isr(&gate, E1000_ICR_RXT0);
        counter.record_isr(&gate, 1 << 2);
        counter.record_isr(&gate, 1 << 2);
        assert_eq!(counter.completions(), 1);
        assert_eq!(counter.spurious(), 2);
        let mut irq = QueuedIrq::new(&[E1000_ICR_RXT0, E1000_ICR_RXT0]);
        let outcome =
            run_irq_burst(&mut rig, &mut device, &mut irq, &counter, 2, 64).expect("irq burst");
        assert_eq!(outcome.rx_ok, 2);
        assert_eq!(
            outcome.irq_completions, 2,
            "delta excludes prior completions from an earlier burst"
        );
        assert_eq!(
            outcome.spurious, 0,
            "delta excludes prior spurious causes from an earlier burst"
        );
    }

    #[test]
    fn irq_burst_clears_stale_pending_before_first_frame() {
        let mut rig = burst_rig();
        let mut device = burst_device(&mut rig, None, false);
        let counter = RxIrqCounter::new();
        let gate = unsafe { IrqGuard::enter() };
        counter.record_isr(&gate, E1000_ICR_RXT0);
        assert_eq!(counter.pending(), 1);
        let mut irq = QueuedIrq::new(&[]);
        let outcome =
            run_irq_burst(&mut rig, &mut device, &mut irq, &counter, 1, 4).expect("irq burst");
        assert_eq!(
            outcome.rx_ok, 0,
            "a stale pending completion must not satisfy the first frame"
        );
        assert_eq!(outcome.lost, 1);
        assert_eq!(outcome.wait_polls, 4);
        assert_eq!(outcome.irq_completions, 0);
    }

    /// S16 #135 (REVIEW #1401 F1): the live wait must end the IrqGuard scope
    /// before `sti` — no guard token may be alive while interrupts are enabled.
    /// Source-locked because `NicIrqLiveWait` is guest-only (`cfg(not(test))`).
    #[test]
    fn nic_irq_live_wait_closes_gate_before_sti() {
        const SRC: &str = include_str!("net.rs");
        let poll_at = SRC
            .find(concat!("impl NicIrqWait for NicIrq", "LiveWait {"))
            .expect("the live waiter impl must exist");
        let poll_body = &SRC[poll_at..];
        let gate = poll_body
            .find(concat!("let gate = IrqGuard::", "enter();"))
            .expect("the live waiter must take an IrqGuard scope");
        let take = poll_body
            .find(concat!("NIC_IRQ_STATE.take_", "pending(&gate)"))
            .expect("the live waiter must drain under the gate");
        let scope_end = poll_body[take..]
            .find(concat!("};", "\n", "            crate::cpu::sti();"))
            .map(|offset| take + offset)
            .expect("the gate scope must close before sti");
        let sti = poll_body
            .find(concat!("crate::cpu::", "sti();"))
            .expect("the live waiter must re-enable interrupts");
        assert!(
            gate < take && take < scope_end && scope_end < sti,
            "drain under the gate, close the gate scope, then sti"
        );
    }
}
