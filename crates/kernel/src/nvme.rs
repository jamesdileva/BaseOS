//! S13 slice 1 - NVMe discovery skeleton (host-testable, `core`-only).
//!
//! The roadmap's NVMe driver starts with discovery, not I/O: find an NVMe
//! function on the PCIe bus, read its controller registers, and parse the
//! Identify Controller fixed fields. This slice keeps the hardware behind two
//! small traits ([`Ecam`] and [`Mmio`]) so the whole path runs on the host
//! against a fake shim. Queue setup and the real admin/submission/completion
//! path arrive in slice 2; nothing here submits a command.
//!
//! Failure model (fail-closed, never panics):
//! - no function whose class code is `0x0108` -> [`NvmeError::NoController`].
//!   An unreadable vendor/class dword on a sparse bus is treated as "no
//!   function here" (enumeration keeps scanning), not as an error.
//! - a matching function whose BAR0 (or BAR0-high) dword is unreadable ->
//!   [`NvmeError::EcamUnreadable`].
//! - a zero BAR, an I/O-space BAR, or a reserved BAR type -> [`NvmeError::BadBar`].
//! - a missing controller register -> [`NvmeError::UnreadableRegisters`].
//! - an Identify Controller buffer shorter than the fixed fields
//!   (`78` bytes) -> [`NvmeError::IdentifyTooShort`].
//! - non-printable ASCII in SN/MN -> [`NvmeError::IdentifyMalformed`].
//!
//! "Discovery" means registers are readable; it is not a claim that the
//! controller is enabled or that I/O works. `CSTS.RDY` is read and emitted
//! (`csts=0x..`) but not required, because slice 2 owns enable/disable
//! sequencing.
//!
//! Slice 2a adds the real-window half of that story, still host-testable:
//!
//! - [`parse_mcfg`] extracts the first ECAM window from an ACPI MCFG table.
//!   There is no fallback: a missing/truncated table or an invalid window
//!   returns [`McfgError`], so a caller can never silently probe a guessed
//!   physical address. This is the provenance rule (REVIEW #1055).
//! - [`EcamWindowReader`] turns a validated [`EcamWindow`] plus a
//!   [`PhysRead`] backend into an [`Ecam`]; any address outside the window
//!   (or an overflow) returns `None` (absent), matching the discovery
//!   contract. Its [`Ecam::SOURCE`] is `P::SOURCE`, so the backend (not the
//!   adapter) owns the hardware/fixture claim. The provenance-bearing reader
//!   traits ([`Ecam`], [`Mmio`], [`PhysRead`], [`PhysWrite`]) are sealed, so a
//!   backend compiled outside this crate cannot declare
//!   [`NvmeSource::Hardware`] (REVIEW #1098 F2).
//! - [`MmioWindowReader`] is the same adapter for the BAR0 register window,
//!   adding [`MmioWrite`] over a [`PhysWrite`] backend. Live bring-up reads
//!   and writes the controller registers through one bounded window rather
//!   than raw pointer access, so an unmapped/out-of-window register fails
//!   closed instead of scribbling on unrelated physical memory.
//! - [`enable_controller`] writes the caller-supplied `CC` value (which must
//!   already carry the admin queue entry sizes) with `CC.EN`, waits for
//!   `CSTS.RDY` with a bounded poll count, and fails closed on a fatal status,
//!   a missing queue configuration, or a timeout. The admin queue registers
//!   (`AQA`/`ASQ`/`ACQ`) must be programmed before this call because they are
//!   writable only while `CC.EN` is clear; enabling is the last bring-up step.
//!   The real Identify command remains for slice 2b.
//! - [`disable_controller`] clears `CC.EN` and waits for `CSTS.RDY` to drop
//!   (bounded), so a controller that firmware left enabled on cold boot can be
//!   reprogrammed instead of hitting [`NvmeError::ControllerEnabled`]. It is a
//!   no-op when `CC.EN` and `CSTS.RDY` are already clear, and fails closed on a
//!   fatal status, an unwritable `CC`, or a timeout.
//! - [`bring_up_admin`] is the production sequence live bring-up should call
//!   (no caller outside tests yet; wiring lands with the live half of #76):
//!   disable, program `AQA`/`ASQ`/`ACQ`, enable. It takes the `CC` from the queue geometry
//!   so the validated strides and the enabled configuration cannot disagree.
//!   Both `CC` writes are followed by a seq-cst compiler fence before the first
//!   `CSTS` poll (REVIEW #1073 F2: the UC-MMIO store->load ordering assumption).

use baseos_boot_info::{write_str, write_u64_dec, write_u64_hex};

use crate::page_table::{IdentityReadWindow, IdentityWindow};

/// PCI base class for mass-storage controllers.
pub const PCI_CLASS_MASS_STORAGE: u32 = 0x01;
/// PCI sub-class for NVM controllers.
pub const PCI_CLASS_NVM: u32 = 0x08;
/// The class + sub-class pair an NVMe function advertises (`0x0108`).
pub const NVME_CLASS_CODE: u32 = (PCI_CLASS_MASS_STORAGE << 8) | PCI_CLASS_NVM;
/// Shift from the class/sub-class dword down to the class code.
pub const PCI_CLASS_SHIFT: u32 = 16;

/// PCI config-space dword: vendor id (low 16) + device id.
pub const PCI_VENDOR_OFFSET: u16 = 0x00;
/// PCI config-space dword: revision + programming interface + class code.
pub const PCI_CLASS_OFFSET: u16 = 0x08;
/// PCI config-space dword: BAR0.
pub const PCI_BAR0_OFFSET: u16 = 0x10;

/// A PCI config read for an absent function reports an all-ones vendor id.
pub const PCI_NO_VENDOR: u32 = 0xFFFF;
/// Mask that extracts the vendor id from the [`PCI_VENDOR_OFFSET`] dword.
///
/// That dword packs vendor id in the low 16 bits and device id in the high 16,
/// so a raw read is `vendor | device << 16` (the q35 host bridge reads
/// `0x29c0_8086`). Discovery and the live host-bridge probe must mask before
/// comparing/printing a vendor id (REVIEW #1159 F1).
pub const PCI_VENDOR_ID_MASK: u32 = 0xFFFF;

/// Extract the 16-bit vendor id from a [`PCI_VENDOR_OFFSET`] dword.
#[must_use]
pub const fn pci_vendor_id(dword: u32) -> u32 {
    dword & PCI_VENDOR_ID_MASK
}

/// BAR bit 0 set means I/O space (not MMIO, so not an NVMe BAR).
pub const PCI_BAR_IO_SPACE: u64 = 0x1;
/// Low BAR bits that are flags, not address.
pub const PCI_BAR_FLAG_MASK: u64 = 0xF;
/// BAR type field (bits 2:1); `0b10` means a 64-bit memory BAR.
pub const PCI_BAR_TYPE_MASK: u64 = 0x6;
/// `BAR0..BAR0+4` address bits for a 64-bit memory BAR.
pub const PCI_BAR_TYPE_64: u64 = 0x4;

/// ACPI RSDP signature (first eight bytes of the Root System Description
/// Pointer).
pub const RSDP_SIGNATURE: &[u8; 8] = b"RSD PTR ";
/// ACPI 1.0 RSDP length (the 20-byte checksummed prefix).
pub const RSDP_V1_LEN: usize = 20;
/// ACPI 2.0+ RSDP length (the 36-byte structure with the XSDT pointer).
pub const RSDP_V2_LEN: usize = 36;
/// Offset of the RSDP revision byte.
pub const RSDP_REVISION_OFFSET: usize = 15;
/// Offset of the 32-bit RSDT physical address in a revision 0/1 RSDP.
pub const RSDP_RSDT_ADDR_OFFSET: usize = 16;
/// Offset of the 64-bit XSDT physical address in a revision >= 2 RSDP.
pub const RSDP_XSDT_ADDR_OFFSET: usize = 24;
/// Common ACPI table header length (signature, length, revision, checksum...).
pub const ACPI_TABLE_HEADER_LEN: usize = 36;
/// Offset of the 32-bit table length inside the common ACPI header.
pub const ACPI_TABLE_LENGTH_OFFSET: usize = 4;
/// XSDT signature (64-bit table pointers).
pub const XSDT_SIGNATURE: &[u8; 4] = b"XSDT";
/// RSDT signature (32-bit table pointers).
pub const RSDT_SIGNATURE: &[u8; 4] = b"RSDT";
/// Root-table size budget in 8-byte entries (guards a corrupt length). A
/// 4-byte RSDT fits up to twice as many entries under the same byte budget.
pub const MAX_ACPI_ROOT_ENTRIES: usize = 256;
/// Largest root table this walker will accept (header + entry budget).
pub const MAX_ACPI_ROOT_TABLE_LEN: usize = ACPI_TABLE_HEADER_LEN + MAX_ACPI_ROOT_ENTRIES * 8;
/// Largest MCFG table this walker will read (64 allocation structures).
pub const MAX_MCFG_TABLE_LEN: usize = 2048;

/// ACPI MCFG table signature (`"MCFG"`).
pub const MCFG_SIGNATURE: &[u8; 4] = b"MCFG";
/// MCFG header length; the first allocation structure starts here.
pub const MCFG_HEADER_LEN: usize = 44;
/// Size of one MCFG allocation structure.
pub const MCFG_ENTRY_LEN: usize = 16;
/// Offset of the table length field inside the MCFG header.
pub const MCFG_LENGTH_OFFSET: usize = 4;
/// ECAM bytes per bus (`1 << 20`, one 4 KiB config page per function).
pub const ECAM_BUS_STRIDE: u64 = 1 << 20;
/// ECAM bytes per function (the 4 KiB PCI config space).
pub const ECAM_FUNCTION_STRIDE: u64 = 1 << 12;

/// NVMe controller register: CAP (64-bit).
pub const NVME_REG_CAP: u32 = 0x00;
/// NVMe controller register: VS (version).
pub const NVME_REG_VS: u32 = 0x08;
/// NVMe controller register: CC (controller configuration).
pub const NVME_REG_CC: u32 = 0x14;
/// NVMe controller register: CSTS (controller status).
pub const NVME_REG_CSTS: u32 = 0x1C;

/// CAP bits 15:0: max queue entries supported (zero-based).
pub const NVME_CAP_MQES_MASK: u64 = 0xFFFF;

/// CC bit 0: controller enable.
pub const NVME_CC_EN: u32 = 1 << 0;
/// CC bits 19:16: admin submission queue entry size (log2 bytes).
pub const NVME_CC_IOSQES_SHIFT: u32 = 16;
/// Mask for [`NVME_CC_IOSQES_SHIFT`].
pub const NVME_CC_IOSQES_MASK: u32 = 0xF << NVME_CC_IOSQES_SHIFT;
/// CC bits 23:20: admin completion queue entry size (log2 bytes).
pub const NVME_CC_IOCQES_SHIFT: u32 = 20;
/// Mask for [`NVME_CC_IOCQES_SHIFT`].
pub const NVME_CC_IOCQES_MASK: u32 = 0xF << NVME_CC_IOCQES_SHIFT;
/// Required `CC.IOSQES`: log2 of the 64-byte submission-queue entry size.
pub const NVME_CC_IOSQES_6: u32 = 6 << NVME_CC_IOSQES_SHIFT;
/// Required `CC.IOCQES`: log2 of the 16-byte completion-queue entry size.
pub const NVME_CC_IOCQES_4: u32 = 4 << NVME_CC_IOCQES_SHIFT;
/// CC bits 10:7: host memory page size exponent (`MPS`): the host page is
/// `4 KiB << MPS`.
pub const NVME_CC_MPS_SHIFT: u32 = 7;
/// Mask for [`NVME_CC_MPS_SHIFT`].
pub const NVME_CC_MPS_MASK: u32 = 0xF << NVME_CC_MPS_SHIFT;
/// CSTS bit 0: controller ready.
pub const NVME_CSTS_RDY: u32 = 1 << 0;
/// CSTS bit 1: controller fatal status.
pub const NVME_CSTS_CFS: u32 = 1 << 1;
/// Default bound on `CSTS.RDY` polls in [`enable_controller`].
pub const NVME_ENABLE_POLLS: u32 = 1_000_000;

/// Admin submission-queue entry size in bytes (`CC.IOSQES=6` -> `1 << 6`).
pub const NVME_SQE_LEN: usize = 1 << 6;
/// Admin completion-queue entry size in bytes (`CC.IOCQES=4` -> `1 << 4`).
pub const NVME_CQE_LEN: usize = 1 << 4;

// Compile-time pin (REVIEW #1067): the byte strides the driver allocates must
// equal the encodings the controller is told about in `CC`. A silent mismatch
// makes the controller read past each entry.
const _: () =
    assert!(NVME_SQE_LEN == 1usize << ((NVME_CC_IOSQES_6 >> NVME_CC_IOSQES_SHIFT) as usize));
const _: () =
    assert!(NVME_CQE_LEN == 1usize << ((NVME_CC_IOCQES_4 >> NVME_CC_IOCQES_SHIFT) as usize));

/// `AQA.ASQS` shift (admin submission-queue size, zero-based, 12 bits).
pub const NVME_AQA_ASQS_SHIFT: u32 = 0;
/// `AQA.ACQS` shift (admin completion-queue size, zero-based, 12 bits).
pub const NVME_AQA_ACQS_SHIFT: u32 = 16;
/// `AQA` size field width (12 bits).
pub const NVME_AQA_SIZE_MASK: u32 = 0xFFF;

/// NVMe controller register: `AQA` (admin queue attributes).
pub const NVME_REG_AQA: u32 = 0x24;
/// NVMe controller register: `ASQ` (admin submission-queue base, 64-bit).
pub const NVME_REG_ASQ: u32 = 0x28;
/// NVMe controller register: `ACQ` (admin completion-queue base, 64-bit).
pub const NVME_REG_ACQ: u32 = 0x30;
/// First doorbell in the BAR0 doorbell region: admin SQ0 tail.
pub const NVME_SQ0_TAIL_DOORBELL: u32 = 0x1000;
/// `CAP.DSTRD` shift: the doorbell stride is `4 << DSTRD` bytes.
pub const NVME_CAP_DSTRD_SHIFT: u32 = 32;
/// `CAP.DSTRD` mask.
pub const NVME_CAP_DSTRD_MASK: u64 = 0xF << NVME_CAP_DSTRD_SHIFT;
/// `CAP.MPSMIN` shift: the minimum host memory page is `4 KiB << MPSMIN`.
///
/// NVMe base spec: `CAP.MPSMIN` is bits 51:48 (bits 47:46 are reserved, 45 is
/// `BPS`, 44:37 is `CSS`). An earlier value of 16 landed the mask on
/// `CQR`/`AMS`, so a real controller that sets `CQR` was misread as requiring
/// 8 KiB pages and live bring-up failed closed with `page-size` (#87).
pub const NVME_CAP_MPSMIN_SHIFT: u32 = 48;
/// `CAP.MPSMIN` mask.
pub const NVME_CAP_MPSMIN_MASK: u64 = 0xF << NVME_CAP_MPSMIN_SHIFT;
/// Queue base addresses the controller DMAs to must be 4 KiB aligned.
pub const NVME_QUEUE_ALIGN: u64 = 0x1000;

/// CQE dword 3: command identifier (bytes 12..14).
pub const NVME_CQE_CID_OFFSET: usize = 12;
/// CQE dword 3: status word (bytes 14..16).
pub const NVME_CQE_STATUS_OFFSET: usize = 14;
/// CQE status word: phase tag (bit 0).
pub const NVME_CQE_PHASE_BIT: u16 = 1 << 0;
/// CQE status word: the status field starts at bit 1.
pub const NVME_CQE_STATUS_SHIFT: u16 = 1;
/// CQE status word: 15-bit status field mask after the shift.
pub const NVME_CQE_STATUS_MASK: u16 = 0x7FFF;

/// Admin command opcode: Identify.
pub const NVME_ADMIN_OPC_IDENTIFY: u8 = 0x06;
/// I/O command opcode: Write (NVM command set).
pub const NVME_IO_OPC_WRITE: u8 = 0x01;
/// I/O command opcode: Read (NVM command set).
pub const NVME_IO_OPC_READ: u8 = 0x02;
/// Admin command opcode: Create I/O Submission Queue.
pub const NVME_ADMIN_OPC_CREATE_IO_SQ: u8 = 0x01;
/// Admin command opcode: Create I/O Completion Queue.
pub const NVME_ADMIN_OPC_CREATE_IO_CQ: u8 = 0x05;
/// Identify CNS value: Identify Controller (the admin identify this slice runs).
pub const NVME_ADMIN_IDENTIFY_CNS_CONTROLLER: u8 = 0x01;
/// Identify CNS value: Identify Namespace (CNS=0, S13 slice 3).
pub const NVME_ADMIN_IDENTIFY_CNS_NAMESPACE: u8 = 0x00;
/// SQE dword 0: command opcode (byte 0).
pub const NVME_SQE_OPC_OFFSET: usize = 0;
/// SQE dword 0: command id (bits 31:16).
pub const NVME_SQE_CID_OFFSET: usize = 2;
/// SQE dword 1: namespace id (bytes 4..8).
pub const NVME_SQE_NSID_OFFSET: usize = 4;
/// SQE PRP1 entry (bytes 24..32).
pub const NVME_SQE_PRP1_OFFSET: usize = 24;
/// SQE CDW10 (bytes 40..44); Identify carries CNS in its low byte.
pub const NVME_SQE_CDW10_OFFSET: usize = 40;
/// SQE CDW11 (bytes 44..48); Create I/O queue commands carry flags/peer id here.
pub const NVME_SQE_CDW11_OFFSET: usize = 44;
/// SQE CDW12 (bytes 48..52); Read carries the zero-based NLB here.
pub const NVME_SQE_CDW12_OFFSET: usize = 48;

/// Read CDW12 bits 15:0: zero-based number of logical blocks (0 means one).
pub const NVME_READ_NLB_MASK: u32 = 0xFFFF;

/// Create I/O CQ/SQ CDW11 bit 0: the queue memory is physically contiguous.
///
/// This driver allocates queue frames from the identity-mapped arena as whole
/// pages, so the two encoders here always set `PC`.
pub const NVME_CREATE_QUEUE_PC: u32 = 1 << 0;
/// Create I/O CQ CDW11 bit 1: enable interrupts for the completion queue.
pub const NVME_CREATE_CQ_IEN: u32 = 1 << 1;
/// Create I/O CQ CDW11 bits 31:16: interrupt vector.
pub const NVME_CREATE_CQ_IV_SHIFT: u32 = 16;
/// Create I/O SQ CDW11 bits 2:1: queue priority (two bits).
pub const NVME_CREATE_SQ_QPRIO_SHIFT: u32 = 1;
/// Create I/O SQ CDW11 bits 2:1 mask.
pub const NVME_CREATE_SQ_QPRIO_MASK: u32 = 0x3 << NVME_CREATE_SQ_QPRIO_SHIFT;
/// Create I/O SQ CDW11 bits 31:16: associated completion queue id.
pub const NVME_CREATE_SQ_CQID_SHIFT: u32 = 16;

/// Size of the full Identify Controller data structure (one 4 KiB page).
///
/// An Identify command DMAs exactly this many bytes to `PRP1`, so the payload
/// buffer must be a whole controller page, not just the fixed-field prefix
/// ([`IDENTIFY_FIXED_LEN`]) that [`parse_identify_controller`] reads.
pub const NVME_IDENTIFY_LEN: usize = 4096;
/// Shortest Identify Controller buffer that contains every fixed field here.
pub const IDENTIFY_FIXED_LEN: usize = 78;
/// Identify Controller offset: VID.
pub const IDENTIFY_VID_OFFSET: usize = 0;
/// Identify Controller offset: SSVID.
pub const IDENTIFY_SSVID_OFFSET: usize = 2;
/// Identify Controller offset: serial number.
pub const IDENTIFY_SN_OFFSET: usize = 4;
/// Identify Controller serial number length.
pub const IDENTIFY_SN_LEN: usize = 20;
/// Identify Controller offset: model number.
pub const IDENTIFY_MN_OFFSET: usize = 24;
/// Identify Controller model number length.
pub const IDENTIFY_MN_LEN: usize = 40;
/// Identify Controller offset: MDTS (max data transfer size exponent).
pub const IDENTIFY_MDTS_OFFSET: usize = 77;

/// Identify Namespace offset: NSZE (namespace size in logical blocks).
pub const IDENTIFY_NS_NSZE_OFFSET: usize = 0;
/// Identify Namespace offset: NCAP (namespace capacity in logical blocks).
pub const IDENTIFY_NS_NCAP_OFFSET: usize = 8;
/// Identify Namespace offset: NLBAF (number of LBA formats, zero-based).
pub const IDENTIFY_NS_NLBAF_OFFSET: usize = 25;
/// Shortest Identify Namespace buffer that contains every fixed field here.
pub const IDENTIFY_NS_FIXED_LEN: usize = IDENTIFY_NS_NLBAF_OFFSET + 1;

/// PCI bus/device/function address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Bdf {
    /// PCI bus number.
    pub bus: u8,
    /// PCI device number (`0..=31`).
    pub device: u8,
    /// PCI function number (`0..=7`).
    pub function: u8,
}

impl Bdf {
    /// Build a BDF address.
    #[must_use]
    pub const fn new(bus: u8, device: u8, function: u8) -> Self {
        Self {
            bus,
            device,
            function,
        }
    }

    /// Packed `bus << 8 | device << 3 | function` form.
    #[must_use]
    pub const fn raw(self) -> u32 {
        ((self.bus as u32) << 8) | ((self.device as u32) << 3) | (self.function as u32)
    }
}

/// ACPI MCFG parse failure (fail-closed: never a guessed window).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McfgError {
    /// The table's signature is not `"MCFG"`.
    Missing,
    /// The table is shorter than the header or than its declared length.
    TooShort,
    /// The table declares no usable allocation structure.
    NoAllocation,
    /// An allocation structure carries a zero base or `start > end`.
    BadWindow,
}

/// ACPI root-table walk failure (fail-closed: never a guessed table address).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpiError {
    /// The RSDP is shorter than the revision it declares.
    RsdpTooShort,
    /// The RSDP does not start with `"RSD PTR "`.
    RsdpSignature,
    /// The RSDP checksum (prefix or extended) does not sum to zero.
    RsdpChecksum,
    /// The RSDP carries a zero RSDT/XSDT address.
    RsdpAddress,
    /// The root table declares a length below the common header.
    RootTooShort,
    /// The root table is larger than [`MAX_ACPI_ROOT_TABLE_LEN`].
    RootTooLarge,
    /// The root table signature does not match the RSDP revision.
    RootSignature,
    /// The root table checksum does not sum to zero.
    RootChecksum,
    /// A table pointer or header could not be read by the caller's backend.
    Unreadable,
    /// No `MCFG` table is reachable from the RSDP.
    NoMcfg,
    /// The `MCFG` table exceeds [`MAX_MCFG_TABLE_LEN`].
    McfgTooLarge,
    /// The `MCFG` table checksum does not sum to zero.
    McfgChecksum,
    /// The `MCFG` table was structurally invalid (see [`McfgError`]).
    Mcfg(McfgError),
}

impl AcpiError {
    /// Stable fail-closed reason token for the `MCFG ok=0 reason=<token>` witness.
    ///
    /// These strings are a diagnostic contract: the QEMU gate and worklog use
    /// them to tell "no MCFG table" apart from a mapping/checksum rejection, so
    /// changing one is a witness-format change, not a refactor.
    #[must_use]
    pub const fn reason_token(self) -> &'static str {
        match self {
            Self::RsdpTooShort => "rsdp-too-short",
            Self::RsdpSignature => "rsdp-sig",
            Self::RsdpChecksum => "rsdp-csum",
            Self::RsdpAddress => "rsdp-addr",
            Self::RootTooShort => "root-too-short",
            Self::RootTooLarge => "root-too-large",
            Self::RootSignature => "root-sig",
            Self::RootChecksum => "root-csum",
            Self::Unreadable => "unreadable",
            Self::NoMcfg => "nomcfg",
            Self::McfgTooLarge => "mcfg-too-large",
            Self::McfgChecksum => "mcfg-csum",
            Self::Mcfg(McfgError::Missing) => "mcfg-missing",
            Self::Mcfg(McfgError::TooShort) => "mcfg-too-short",
            Self::Mcfg(McfgError::NoAllocation) => "mcfg-no-alloc",
            Self::Mcfg(McfgError::BadWindow) => "mcfg-bad-window",
        }
    }
}

/// One validated PCIe ECAM window from an MCFG allocation structure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EcamWindow {
    /// Physical base of the window (config space of `bus_start`, dev 0, fn 0).
    pub base: u64,
    /// First bus covered by the window.
    pub bus_start: u8,
    /// Last bus covered by the window (inclusive).
    pub bus_end: u8,
}

impl EcamWindow {
    /// Build a window, rejecting a zero base or an inverted bus range.
    #[must_use]
    pub const fn new(base: u64, bus_start: u8, bus_end: u8) -> Option<Self> {
        if base == 0 || bus_start > bus_end {
            return None;
        }
        Some(Self {
            base,
            bus_start,
            bus_end,
        })
    }

    /// Number of buses covered (at least one for a valid window).
    #[must_use]
    pub const fn bus_count(&self) -> u64 {
        (self.bus_end as u64 - self.bus_start as u64) + 1
    }

    /// Total MMIO span in bytes (saturating).
    #[must_use]
    pub const fn size_bytes(&self) -> u64 {
        self.bus_count().saturating_mul(ECAM_BUS_STRIDE)
    }
}

/// Seal for the provenance-bearing reader traits ([`Ecam`], [`Mmio`],
/// [`PhysRead`]).
///
/// The module is `pub(crate)`, so a crate outside `baseos-kernel` cannot name or
/// implement [`Sealed`]. That is what makes [`NvmeSource::Hardware`]
/// unreachable from a host-side backend: only readers compiled into this
/// crate can carry the hardware token, so a fixture buffer can never declare
/// itself hardware (REVIEW #1098 F2). Crate-internal visibility lets sibling
/// modules (e.g. `net`) add their own test shims without re-opening the seal
/// to external crates.
pub(crate) mod provider_sealed {
    /// Implemented by this crate's own reader types.
    pub trait Sealed {}
}

/// Physical dword reader backing a real ECAM window.
///
/// `None` means the address is unmapped/unreadable; discovery treats that as
/// an absent function rather than inventing a value.
///
/// # Sealing
///
/// The trait is sealed: only this crate can provide a backend, so an external
/// implementation cannot claim [`NvmeSource::Hardware`]. The `compile_fail`
/// doctest below locks that:
///
/// ```compile_fail
/// struct HostPhys;
///
/// impl baseos_kernel::nvme::PhysRead for HostPhys {
///     const SOURCE: baseos_kernel::nvme::NvmeSource =
///         baseos_kernel::nvme::NvmeSource::Hardware;
///
///     fn read_u32_phys(&self, _addr: u64) -> Option<u32> {
///         None
///     }
/// }
/// ```
#[allow(private_bounds)]
pub trait PhysRead: provider_sealed::Sealed {
    /// Provenance this backend vouches for. [`EcamWindowReader`] derives its
    /// [`Ecam::SOURCE`] from this, so a fixture-backed window (host buffer)
    /// cannot be labelled hardware by the adapter alone (REVIEW #1094).
    const SOURCE: NvmeSource;

    /// Read the dword at physical address `addr` (must be 4-byte aligned).
    fn read_u32_phys(&self, addr: u64) -> Option<u32>;
}

/// Physical dword writer backing a real MMIO window.
///
/// `false` means the address is unmapped/unwritable and the caller MUST fail
/// closed. Sealed like [`PhysRead`]: only this crate can provide a backend, so
/// an external writer cannot self-declare [`NvmeSource::Hardware`]. The
/// `compile_fail` doctest below mirrors [`PhysRead`] and locks that:
///
/// ```compile_fail
/// struct HostPhys;
///
/// impl baseos_kernel::nvme::PhysWrite for HostPhys {
///     const SOURCE: baseos_kernel::nvme::NvmeSource =
///         baseos_kernel::nvme::NvmeSource::Hardware;
///
///     fn write_u32_phys(&mut self, _addr: u64, _value: u32) -> bool {
///         false
///     }
/// }
/// ```
#[allow(private_bounds)]
pub trait PhysWrite: provider_sealed::Sealed {
    /// Provenance this backend vouches for. [`MmioWindowReader`] derives its
    /// [`Mmio::SOURCE`] from this.
    const SOURCE: NvmeSource;

    /// Write `value` to the dword at physical address `addr`.
    fn write_u32_phys(&mut self, addr: u64, value: u32) -> bool;
}

/// Identity-mapped physical read/write backend for post-`ExitBootServices`
/// kernel code.
///
/// This is the only production backend that vouches for
/// [`NvmeSource::Hardware`], but it cannot be created from nothing: it holds a
/// [`IdentityWindow`] — a paging-owned proof that the range it may touch is
/// actually identity-mapped and writable. Every access is bounds-checked
/// against that window **before** the raw dereference. The witness is only
/// mintable through paging's active-root walk
/// (unsafe [`IdentityWindow::from_kernel_root`], whose lookup contract the
/// caller upholds); a detached
/// [`crate::page_table::PageTable`] model cannot forge one from outside paging,
/// and safe code cannot call the unsafe mint (REVIEW #1116 F1, REVIEW #1120 F1,
/// REVIEW #1125 F1).
/// The window records no `CR3`, so it is a proof only for the root it was
/// built from — rebuild it after any address-space switch.
///
/// Discovery never uses the backend raw: the ECAM/BAR0 windows are wrapped in
/// [`EcamWindowReader`]/[`MmioWindowReader`], which add the per-register
/// bounds and alignment checks. Misaligned dword accesses are refused
/// (`None`/`false`) instead of being split or rounded, so a bad register
/// offset fails closed. Address `0` is not special-cased: it is a real
/// physical address and the window adapters reject it as a window base on
/// their own.
#[derive(Debug, Clone, Copy)]
pub struct IdentityPhys {
    window: IdentityWindow,
}

impl IdentityPhys {
    /// Wrap a paging-proven identity window.
    ///
    /// The witness is the only constructor gate: without an [`IdentityWindow`]
    /// there is no safe way to name an address this backend may dereference.
    #[must_use]
    pub const fn new(window: IdentityWindow) -> Self {
        Self { window }
    }

    /// The proven window this backend may touch.
    #[must_use]
    pub const fn window(&self) -> IdentityWindow {
        self.window
    }
}

impl provider_sealed::Sealed for IdentityPhys {}

impl PhysRead for IdentityPhys {
    const SOURCE: NvmeSource = NvmeSource::Hardware;

    fn read_u32_phys(&self, addr: u64) -> Option<u32> {
        if addr & 3 != 0 || !self.window.contains_dword(addr) {
            return None;
        }
        let ptr = addr as *const u32;
        // SAFETY: `addr` is dword-aligned and inside the `IdentityWindow`,
        // which paging only hands out after proving every page in the range is
        // identity-mapped, present, and writable. The read is volatile so the
        // compiler cannot elide or reorder an MMIO register access.
        Some(unsafe { core::ptr::read_volatile(ptr) })
    }
}

impl PhysWrite for IdentityPhys {
    const SOURCE: NvmeSource = NvmeSource::Hardware;

    fn write_u32_phys(&mut self, addr: u64, value: u32) -> bool {
        if addr & 3 != 0 || !self.window.contains_dword(addr) {
            return false;
        }
        let ptr = addr as *mut u32;
        // SAFETY: `addr` is dword-aligned and inside the `IdentityWindow`,
        // which paging only hands out after proving every page in the range is
        // identity-mapped, present, and writable. The write is volatile so an
        // MMIO doorbell is not elided.
        unsafe { core::ptr::write_volatile(ptr, value) };
        true
    }
}

/// Identity-mapped physical **read-only** backend for firmware tables that a
/// platform may map read-only (ACPI RSDP/XSDT/RSDT/MCFG).
///
/// This is the read-only sibling of [`IdentityPhys`]: it holds an
/// [`IdentityReadWindow`] — a paging-owned proof that the range is
/// identity-mapped and present but not necessarily writable — and implements
/// only [`PhysRead`]. There is deliberately no [`PhysWrite`] implementation, so
/// a firmware page that the platform maps read-only can be read without ever
/// being written. It carries [`NvmeSource::Hardware`] for the same provenance
/// reason as [`IdentityPhys`]: it dereferences real physical memory through a
/// paging-owned witness.
///
/// Every access is bounds-checked against the window before the raw
/// dereference, and the window records no `CR3`, so rebuild it after any
/// address-space switch.
#[derive(Debug, Clone, Copy)]
pub struct IdentityReadPhys {
    window: IdentityReadWindow,
}

impl IdentityReadPhys {
    /// Wrap a paging-proven read-only identity window.
    #[must_use]
    pub const fn new(window: IdentityReadWindow) -> Self {
        Self { window }
    }

    /// The proven window this backend may touch.
    #[must_use]
    pub const fn window(&self) -> IdentityReadWindow {
        self.window
    }
}

impl provider_sealed::Sealed for IdentityReadPhys {}

impl PhysRead for IdentityReadPhys {
    const SOURCE: NvmeSource = NvmeSource::Hardware;

    fn read_u32_phys(&self, addr: u64) -> Option<u32> {
        if addr & 3 != 0 || !self.window.contains_dword(addr) {
            return None;
        }
        let ptr = addr as *const u32;
        // SAFETY: `addr` is dword-aligned and inside the `IdentityReadWindow`,
        // which paging only hands out after proving every page in the range is
        // identity-mapped, present, and kernel-only. The read is volatile so the
        // compiler cannot elide or reorder a firmware-table access.
        Some(unsafe { core::ptr::read_volatile(ptr) })
    }
}

/// [`Ecam`] adapter over a validated [`EcamWindow`] and a [`PhysRead`] backend.
///
/// Provenance is inherited from the backend ([`Ecam::SOURCE`] = `P::SOURCE`):
/// the window only proves address translation, so it must not upgrade a
/// fixture-backed read to a hardware claim.
#[derive(Debug, Clone, Copy)]
pub struct EcamWindowReader<P: PhysRead> {
    window: EcamWindow,
    phys: P,
}

impl<P: PhysRead> EcamWindowReader<P> {
    /// Pair a validated window with a physical-read backend.
    #[must_use]
    pub const fn new(window: EcamWindow, phys: P) -> Self {
        Self { window, phys }
    }

    /// The wrapped window.
    #[must_use]
    pub const fn window(&self) -> EcamWindow {
        self.window
    }
}

impl<P: PhysRead> provider_sealed::Sealed for EcamWindowReader<P> {}

impl<P: PhysRead> Ecam for EcamWindowReader<P> {
    const SOURCE: NvmeSource = P::SOURCE;

    fn read_u32(&self, bdf: Bdf, offset: u16) -> Option<u32> {
        if bdf.bus < self.window.bus_start
            || bdf.bus > self.window.bus_end
            || bdf.device >= 32
            || bdf.function >= 8
            || offset & 3 != 0
            || u64::from(offset) >= ECAM_FUNCTION_STRIDE
        {
            return None;
        }
        let rel = ((u64::from(bdf.bus) - u64::from(self.window.bus_start)) << 20)
            | (u64::from(bdf.device) << 15)
            | (u64::from(bdf.function) << 12)
            | u64::from(offset);
        let addr = self.window.base.checked_add(rel)?;
        let end = self.window.base.checked_add(self.window.size_bytes())?;
        if addr >= end {
            return None;
        }
        self.phys.read_u32_phys(addr)
    }
}

/// [`Mmio`] + [`MmioWrite`] adapter over a validated BAR0 window.
///
/// `base`/`len` are the controller's register window (BAR0 and its decoded
/// size). Every access is bounds-checked against `[base, base + len)` and must
/// be dword aligned, so a register offset that falls outside the mapped window
/// returns `None`/`false` instead of touching unrelated physical memory.
///
/// Provenance is inherited from the backend ([`Mmio::SOURCE`] = `P::SOURCE`):
/// the window only proves address translation, so it must not upgrade a
/// fixture-backed access to a hardware claim.
#[derive(Debug, Clone, Copy)]
pub struct MmioWindowReader<P: PhysRead + PhysWrite> {
    base: u64,
    len: u64,
    phys: P,
}

impl<P: PhysRead + PhysWrite> MmioWindowReader<P> {
    /// Pair a non-empty window with a physical read/write backend.
    ///
    /// Rejects a zero base, a zero length, and a base/length pair whose end
    /// overflows `u64`; the caller gets an error (`None`) instead of a window
    /// whose bounds check can wrap.
    #[must_use]
    pub fn new(base: u64, len: u64, phys: P) -> Option<Self> {
        if base == 0 || len == 0 || base.checked_add(len).is_none() {
            return None;
        }
        Some(Self { base, len, phys })
    }

    /// Window base physical address.
    #[must_use]
    pub const fn base(&self) -> u64 {
        self.base
    }

    /// Window length in bytes.
    #[must_use]
    pub const fn len(&self) -> u64 {
        self.len
    }

    /// Whether the window covers no bytes (always false for a constructed one).
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn addr(&self, offset: u32, width: u64) -> Option<u64> {
        if offset & 3 != 0 {
            return None;
        }
        let end = u64::from(offset).checked_add(width)?;
        if end > self.len {
            return None;
        }
        self.base.checked_add(u64::from(offset))
    }
}

impl<P: PhysRead + PhysWrite> provider_sealed::Sealed for MmioWindowReader<P> {}

impl<P: PhysRead + PhysWrite> Mmio for MmioWindowReader<P> {
    const SOURCE: NvmeSource = <P as PhysRead>::SOURCE;

    fn read_u32(&self, offset: u32) -> Option<u32> {
        let addr = self.addr(offset, 4)?;
        self.phys.read_u32_phys(addr)
    }

    fn read_u64(&self, offset: u32) -> Option<u64> {
        let lo_addr = self.addr(offset, 8)?;
        let hi_addr = lo_addr.checked_add(4)?;
        let lo = u64::from(self.phys.read_u32_phys(lo_addr)?);
        let hi = u64::from(self.phys.read_u32_phys(hi_addr)?);
        Some((hi << 32) | lo)
    }
}

impl<P: PhysRead + PhysWrite> MmioWrite for MmioWindowReader<P> {
    fn write_u32(&mut self, offset: u32, value: u32) -> bool {
        let Some(addr) = self.addr(offset, 4) else {
            return false;
        };
        self.phys.write_u32_phys(addr, value)
    }
}

/// Extract the first ECAM window from an ACPI MCFG table.
///
/// The `sig` header, the declared table length, and the first allocation
/// structure are bounds-checked. There is deliberately no fallback address:
/// absent provenance is an error, not a different code path. The first
/// allocation structure is authoritative: a malformed first entry (zero base,
/// inverted bus range, or a non-zero PCI segment group that this code does not
/// address) is [`McfgError::BadWindow`], never a reason to silently fall through
/// to a later window. [`McfgError::NoAllocation`] means the table declares no
/// allocation structure at all.
pub fn parse_mcfg(table: &[u8]) -> Result<EcamWindow, McfgError> {
    if table.len() < MCFG_HEADER_LEN {
        return Err(McfgError::TooShort);
    }
    if &table[0..4] != MCFG_SIGNATURE {
        return Err(McfgError::Missing);
    }
    let declared = u32::from_le_bytes([
        table[MCFG_LENGTH_OFFSET],
        table[MCFG_LENGTH_OFFSET + 1],
        table[MCFG_LENGTH_OFFSET + 2],
        table[MCFG_LENGTH_OFFSET + 3],
    ]) as usize;
    if declared < MCFG_HEADER_LEN || declared > table.len() {
        return Err(McfgError::TooShort);
    }
    if MCFG_HEADER_LEN + MCFG_ENTRY_LEN > declared {
        return Err(McfgError::NoAllocation);
    }
    let e = &table[MCFG_HEADER_LEN..MCFG_HEADER_LEN + MCFG_ENTRY_LEN];
    let base = u64::from_le_bytes([e[0], e[1], e[2], e[3], e[4], e[5], e[6], e[7]]);
    let segment = u16::from_le_bytes([e[8], e[9]]);
    if segment != 0 {
        return Err(McfgError::BadWindow);
    }
    let bus_start = e[10];
    let bus_end = e[11];
    EcamWindow::new(base, bus_start, bus_end).ok_or(McfgError::BadWindow)
}

/// True when every byte of `bytes` sums to zero modulo 256 (the ACPI checksum
/// invariant). An empty slice sums to zero; callers bound the length first.
#[must_use]
pub const fn acpi_checksum_ok(bytes: &[u8]) -> bool {
    let mut sum: u8 = 0;
    let mut i = 0;
    while i < bytes.len() {
        sum = sum.wrapping_add(bytes[i]);
        i += 1;
    }
    sum == 0
}

/// Validate an RSDP and return the physical address of its root table.
///
/// Revision 0/1 yields the 32-bit RSDT address; revision 2+ verifies the
/// extended checksum and yields the 64-bit XSDT address. A zero address is
/// [`AcpiError::RsdpAddress`], never a reason to probe physical address zero.
pub fn parse_rsdp(rsdp: &[u8]) -> Result<u64, AcpiError> {
    if rsdp.len() < RSDP_V1_LEN {
        return Err(AcpiError::RsdpTooShort);
    }
    if &rsdp[0..8] != RSDP_SIGNATURE {
        return Err(AcpiError::RsdpSignature);
    }
    if !acpi_checksum_ok(&rsdp[..RSDP_V1_LEN]) {
        return Err(AcpiError::RsdpChecksum);
    }
    if rsdp[RSDP_REVISION_OFFSET] < 2 {
        let addr = u32::from_le_bytes([
            rsdp[RSDP_RSDT_ADDR_OFFSET],
            rsdp[RSDP_RSDT_ADDR_OFFSET + 1],
            rsdp[RSDP_RSDT_ADDR_OFFSET + 2],
            rsdp[RSDP_RSDT_ADDR_OFFSET + 3],
        ]);
        if addr == 0 {
            return Err(AcpiError::RsdpAddress);
        }
        return Ok(u64::from(addr));
    }
    if rsdp.len() < RSDP_V2_LEN {
        return Err(AcpiError::RsdpTooShort);
    }
    if !acpi_checksum_ok(&rsdp[..RSDP_V2_LEN]) {
        return Err(AcpiError::RsdpChecksum);
    }
    let addr = u64::from_le_bytes([
        rsdp[RSDP_XSDT_ADDR_OFFSET],
        rsdp[RSDP_XSDT_ADDR_OFFSET + 1],
        rsdp[RSDP_XSDT_ADDR_OFFSET + 2],
        rsdp[RSDP_XSDT_ADDR_OFFSET + 3],
        rsdp[RSDP_XSDT_ADDR_OFFSET + 4],
        rsdp[RSDP_XSDT_ADDR_OFFSET + 5],
        rsdp[RSDP_XSDT_ADDR_OFFSET + 6],
        rsdp[RSDP_XSDT_ADDR_OFFSET + 7],
    ]);
    if addr == 0 {
        return Err(AcpiError::RsdpAddress);
    }
    Ok(addr)
}

/// Walk RSDP -> RSDT/XSDT -> `MCFG` and return its validated ECAM window.
///
/// `read_phys(addr, out)` must fill all of `out` from physical memory and
/// return `true`, or leave it untouched and return `false`. The walker never
/// guesses an address: every pointer comes from the previous table, every
/// table is checksum-verified, and every read is bounded by
/// [`MAX_ACPI_ROOT_TABLE_LEN`] / [`MAX_MCFG_TABLE_LEN`]. A corrupt table fails
/// closed instead of falling through to a later window.
///
/// Every root entry that fits within [`MAX_ACPI_ROOT_TABLE_LEN`] is scanned: a
/// 4-byte RSDT can carry ~512 entries, so clamping to
/// [`MAX_ACPI_ROOT_ENTRIES`] would silently hide an `MCFG` near the end.
/// The root table is checksummed in fixed-size chunks and entries are re-read
/// one at a time, so the root and MCFG buffers are never resident together
/// (REVIEW #1126 F2).
pub fn find_mcfg<F>(rsdp: &[u8], mut read_phys: F) -> Result<EcamWindow, AcpiError>
where
    F: FnMut(u64, &mut [u8]) -> bool,
{
    const ROOT_CHUNK: usize = 64;

    let revision = if rsdp.len() > RSDP_REVISION_OFFSET {
        rsdp[RSDP_REVISION_OFFSET]
    } else {
        0
    };
    let root_addr = parse_rsdp(rsdp)?;
    let xsdt = revision >= 2;
    let expected = if xsdt { XSDT_SIGNATURE } else { RSDT_SIGNATURE };

    let mut header = [0u8; ACPI_TABLE_HEADER_LEN];
    if !read_phys(root_addr, &mut header) {
        return Err(AcpiError::Unreadable);
    }
    if &header[0..4] != expected {
        return Err(AcpiError::RootSignature);
    }
    let root_len = u32::from_le_bytes([
        header[ACPI_TABLE_LENGTH_OFFSET],
        header[ACPI_TABLE_LENGTH_OFFSET + 1],
        header[ACPI_TABLE_LENGTH_OFFSET + 2],
        header[ACPI_TABLE_LENGTH_OFFSET + 3],
    ]) as usize;
    if root_len < ACPI_TABLE_HEADER_LEN {
        return Err(AcpiError::RootTooShort);
    }
    if root_len > MAX_ACPI_ROOT_TABLE_LEN {
        return Err(AcpiError::RootTooLarge);
    }

    let mut sum = header.iter().fold(0u8, |a, &b| a.wrapping_add(b));
    let mut consumed = ACPI_TABLE_HEADER_LEN;
    let mut chunk = [0u8; ROOT_CHUNK];
    while consumed < root_len {
        let n = (root_len - consumed).min(ROOT_CHUNK);
        if !read_phys(root_addr + consumed as u64, &mut chunk[..n]) {
            return Err(AcpiError::Unreadable);
        }
        for &byte in &chunk[..n] {
            sum = sum.wrapping_add(byte);
        }
        consumed += n;
    }
    if sum != 0 {
        return Err(AcpiError::RootChecksum);
    }

    let entry_size = if xsdt { 8 } else { 4 };
    let count = (root_len - ACPI_TABLE_HEADER_LEN) / entry_size;
    let mut entry = [0u8; 8];
    for index in 0..count {
        let offset = ACPI_TABLE_HEADER_LEN + index * entry_size;
        if !read_phys(root_addr + offset as u64, &mut entry[..entry_size]) {
            return Err(AcpiError::Unreadable);
        }
        let addr = if xsdt {
            u64::from_le_bytes(entry)
        } else {
            u64::from(u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]))
        };
        if addr == 0 {
            continue;
        }
        let mut table_header = [0u8; ACPI_TABLE_HEADER_LEN];
        if !read_phys(addr, &mut table_header) {
            return Err(AcpiError::Unreadable);
        }
        if &table_header[0..4] != MCFG_SIGNATURE {
            continue;
        }
        let len = u32::from_le_bytes([
            table_header[ACPI_TABLE_LENGTH_OFFSET],
            table_header[ACPI_TABLE_LENGTH_OFFSET + 1],
            table_header[ACPI_TABLE_LENGTH_OFFSET + 2],
            table_header[ACPI_TABLE_LENGTH_OFFSET + 3],
        ]) as usize;
        if len < ACPI_TABLE_HEADER_LEN {
            return Err(AcpiError::Mcfg(McfgError::TooShort));
        }
        if len > MAX_MCFG_TABLE_LEN {
            return Err(AcpiError::McfgTooLarge);
        }
        let mut table = [0u8; MAX_MCFG_TABLE_LEN];
        if !read_phys(addr, &mut table[..len]) {
            return Err(AcpiError::Unreadable);
        }
        if !acpi_checksum_ok(&table[..len]) {
            return Err(AcpiError::McfgChecksum);
        }
        return parse_mcfg(&table[..len]).map_err(AcpiError::Mcfg);
    }
    Err(AcpiError::NoMcfg)
}

/// Adapt a dword-only [`PhysRead`] backend to [`find_mcfg`]'s byte-granular
/// `read_phys(addr, out)` contract.
///
/// The ACPI walker requests arbitrary byte ranges: a root table whose declared
/// length is not a multiple of four leaves a trailing partial dword, and the
/// 64-byte checksum chunks need not land on dword boundaries. This adapter
/// fills exactly `out.len()` bytes starting at an arbitrary address, taking
/// each byte from the dword that contains it. It never rounds the request up or
/// down, so it cannot over-read past `out.len()` or checksum the wrong bytes.
///
/// On any unreadable covering dword (or an `addr + out.len()` overflow) it
/// returns `false` with `out` left untouched, matching the walker's contract.
pub fn byte_phys_reader<P: PhysRead>(phys: &P) -> impl FnMut(u64, &mut [u8]) -> bool + '_ {
    move |addr, out| {
        // Validate every covering dword before writing anything, so a failure
        // leaves `out` untouched as the `find_mcfg` contract promises.
        let mut checked = 0usize;
        while checked < out.len() {
            let Some(cur) = addr.checked_add(checked as u64) else {
                return false;
            };
            if phys.read_u32_phys(cur & !3).is_none() {
                return false;
            }
            checked += (4 - (cur & 3) as usize).min(out.len() - checked);
        }

        let mut done = 0usize;
        while done < out.len() {
            let Some(cur) = addr.checked_add(done as u64) else {
                return false;
            };
            let Some(word) = phys.read_u32_phys(cur & !3) else {
                return false;
            };
            let bytes = word.to_le_bytes();
            let start = (cur & 3) as usize;
            let n = (4 - start).min(out.len() - done);
            out[done..done + n].copy_from_slice(&bytes[start..start + n]);
            done += n;
        }
        true
    }
}

/// One readable dword of a PCIe configuration space.
///
/// The real implementation (slice 2) maps the ECAM window and reads
/// `ecam_base + (bdf << 12) + offset`; host tests and the guest proof use a
/// small fake. Returning `None` means the address is outside the shim, which
/// discovery treats as absent rather than guessing.
///
/// Sealed like [`PhysRead`]: an external reader cannot self-declare
/// [`NvmeSource::Hardware`].
#[allow(private_bounds)]
pub trait Ecam: provider_sealed::Sealed {
    /// Provenance this reader vouches for. [`discover`] derives the emitted
    /// `src=` token from this, so provenance travels with the data instead of
    /// being a free argument at the call site (REVIEW #1092).
    const SOURCE: NvmeSource;

    /// Read the config dword at `offset` for `bdf` (`offset` is dword-aligned).
    fn read_u32(&self, bdf: Bdf, offset: u16) -> Option<u32>;
}

/// Read access to one NVMe controller register window (BAR0).
///
/// Same contract as [`Ecam`]: `None` means the offset is absent/unreadable.
///
/// Sealed like [`PhysRead`]: an external reader cannot self-declare
/// [`NvmeSource::Hardware`].
#[allow(private_bounds)]
pub trait Mmio: provider_sealed::Sealed {
    /// Provenance this reader vouches for. Must match [`Ecam::SOURCE`] or
    /// [`discover`] fails closed with [`NvmeError::MixedSource`].
    const SOURCE: NvmeSource;

    /// Read a 32-bit register at `offset` (BAR-relative).
    fn read_u32(&self, offset: u32) -> Option<u32>;

    /// Read a 64-bit register at `offset` (BAR-relative).
    fn read_u64(&self, offset: u32) -> Option<u64>;
}

/// Write access to a controller register window.
///
/// Kept separate from [`Mmio`] so read-only discovery shims stay unchanged.
/// Returning `false` means the offset is absent/unwritable and the caller
/// MUST fail closed.
pub trait MmioWrite {
    /// Write a 32-bit register at `offset` (BAR-relative).
    fn write_u32(&mut self, offset: u32, value: u32) -> bool;
}

/// Fixed configuration-space shim backed by a dword array.
///
/// Index is `offset / 4`. Used by host tests and the guest discovery proof;
/// reads for any other BDF or an out-of-array offset return `None`.
#[derive(Debug, Clone, Copy)]
pub struct ConfigShim<const N: usize> {
    bdf: Bdf,
    config: [u32; N],
}

impl<const N: usize> ConfigShim<N> {
    /// Shim exposing `config` at `bdf`.
    #[must_use]
    pub const fn new(bdf: Bdf, config: [u32; N]) -> Self {
        Self { bdf, config }
    }

    /// Raw dword array (index = offset / 4).
    #[must_use]
    pub const fn config(&self) -> &[u32; N] {
        &self.config
    }
}

impl<const N: usize> provider_sealed::Sealed for ConfigShim<N> {}

impl<const N: usize> Ecam for ConfigShim<N> {
    const SOURCE: NvmeSource = NvmeSource::Fixture;

    fn read_u32(&self, bdf: Bdf, offset: u16) -> Option<u32> {
        if bdf != self.bdf || offset & 3 != 0 {
            return None;
        }
        self.config.get(usize::from(offset) / 4).copied()
    }
}

/// Fixed controller-register shim for host tests and the guest proof.
#[derive(Debug, Clone, Copy)]
pub struct RegisterShim {
    /// CAP value.
    pub cap: u64,
    /// VS value.
    pub version: u32,
    /// CC value.
    pub cc: u32,
    /// CSTS value.
    pub csts: u32,
}

impl RegisterShim {
    /// Shim with the four register values discovery reads.
    #[must_use]
    pub const fn new(cap: u64, version: u32, cc: u32, csts: u32) -> Self {
        Self {
            cap,
            version,
            cc,
            csts,
        }
    }
}

impl provider_sealed::Sealed for RegisterShim {}

impl Mmio for RegisterShim {
    const SOURCE: NvmeSource = NvmeSource::Fixture;

    fn read_u32(&self, offset: u32) -> Option<u32> {
        match offset {
            NVME_REG_VS => Some(self.version),
            NVME_REG_CC => Some(self.cc),
            NVME_REG_CSTS => Some(self.csts),
            _ => None,
        }
    }

    fn read_u64(&self, offset: u32) -> Option<u64> {
        match offset {
            NVME_REG_CAP => Some(self.cap),
            _ => None,
        }
    }
}

/// Discovery failure (never panics; no device state is touched).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvmeError {
    /// No function on the bus advertises class code `0x0108`.
    NoController,
    /// A PCI config-space dword could not be read from the ECAM shim.
    EcamUnreadable,
    /// BAR0 is zero or is an I/O-space BAR (NVMe needs 64-bit MMIO).
    BadBar,
    /// One of CAP/VS/CC/CSTS could not be read from the MMIO shim.
    UnreadableRegisters,
    /// The Identify Controller buffer is shorter than [`IDENTIFY_FIXED_LEN`].
    IdentifyTooShort,
    /// SN/MN contains bytes outside printable ASCII (garbage identify data).
    IdentifyMalformed,
    /// `CSTS.CFS` was set: the controller reported a fatal status.
    ControllerFatal,
    /// `CC.EN` could not be written to the register window.
    UnwritableRegisters,
    /// The `CC` value to enable carries the wrong `IOSQES`/`IOCQES`: the admin
    /// queue entry sizes must be programmed before the controller is enabled.
    QueueNotConfigured,
    /// A requested admin queue depth is zero or exceeds `CAP.MQES + 1`.
    BadQueueDepth,
    /// The admin queue registers were touched while `CC.EN=1` (forbidden).
    ControllerEnabled,
    /// A queue base address is zero or not 4 KiB aligned.
    BadQueueAddress,
    /// The driver's 4 KiB host-page assumption is violated: either
    /// `CAP.MPSMIN != 0` (the controller requires a larger minimum page) or a
    /// prepared `CC.MPS != 0` (the caller selected larger host pages).
    /// [`NVME_QUEUE_ALIGN`] and the queue page counts all assume 4 KiB pages,
    /// so both fail closed instead of programming a geometry the allocated
    /// frames cannot back.
    UnsupportedPageSize,
    /// An ASQ/ACQ backing frame is shorter than the programmed geometry.
    QueueFrameTooSmall,
    /// A doorbell tail index is outside `0..depth`.
    BadDoorbell,
    /// A completion queue entry was shorter than [`NVME_CQE_LEN`].
    CompletionMalformed,
    /// `CSTS.RDY` never asserted (enable) or never cleared (disable) within the
    /// caller-supplied poll bound.
    EnableTimeout,
    /// The ECAM reader and the register reader disagree about provenance, so no
    /// honest `src=` token exists. Fails closed rather than pick one.
    MixedSource,
    /// The Identify DMA target is shorter than [`NVME_IDENTIFY_LEN`]: the
    /// controller would write a whole 4 KiB page past the buffer.
    IdentifyBufferTooSmall,
    /// No completion for the submitted command arrived within the poll bound.
    CompletionTimeout,
    /// The controller completed the command with a non-zero status field.
    CompletionStatus,
    /// The reusable [`AdminQueue`] failed after a command was rung and may have
    /// an in-flight or unconsumed completion, so its SQ-tail/CQ-head/phase state
    /// can no longer be trusted. Every later [`AdminQueue::submit`] fails closed
    /// with this; recovering requires disabling and re-bringing-up the
    /// controller (a fresh [`AdminQueue`] over re-zeroed frames).
    QueuePoisoned,
}

/// PCI function located by [`find_nvme`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NvmeFunction {
    /// Bus/device/function address.
    pub bdf: Bdf,
    /// Base address of the controller register window (BAR0, flags masked).
    pub bar0: u64,
}

/// Controller status/version registers read during discovery.
///
/// Deliberately carries **no `CAP`**: `CAP` is read only by
/// [`read_controller_cap`], which returns the queue-depth, doorbell-stride and
/// minimum-page-size fields from that one read. Keeping `CAP` out of this type
/// means a caller cannot read it a second time here and diverge from the
/// geometry fields (REVIEW #1088).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NvmeRegisters {
    /// VS: NVM Express version.
    pub version: u32,
    /// CC: controller configuration.
    pub cc: u32,
    /// CSTS: controller status.
    pub csts: u32,
}

/// The `CAP` fields admin bring-up needs, decoded from a single read.
///
/// `CAP.MQES` (queue depth), `CAP.DSTRD` (doorbell stride), and `CAP.MPSMIN`
/// (minimum host page size) must come from the same `CAP` value: reading `CAP`
/// twice lets a live controller that changes between reads produce geometry
/// that disagrees. [`read_controller_cap`] performs exactly one `CAP` read and
/// returns this, so a caller cannot create that divergence (REVIEW #1086).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControllerCapabilities {
    /// Max queue entries supported, zero-based (`CAP.MQES`).
    pub mqes: u16,
    /// Doorbell stride in bytes (`4 << CAP.DSTRD`).
    pub doorbell_stride: u32,
    /// Minimum host page size exponent (`CAP.MPSMIN`): the minimum page the
    /// controller supports is `4 KiB << mpsmin`. This driver only supports `0`.
    pub mpsmin: u8,
}

impl ControllerCapabilities {
    /// Decode the admin bring-up fields from one `CAP` value.
    #[must_use]
    pub const fn from_cap(cap: u64) -> Self {
        Self {
            mqes: (cap & NVME_CAP_MQES_MASK) as u16,
            doorbell_stride: 4u32 << ((cap & NVME_CAP_DSTRD_MASK) >> NVME_CAP_DSTRD_SHIFT),
            mpsmin: ((cap & NVME_CAP_MPSMIN_MASK) >> NVME_CAP_MPSMIN_SHIFT) as u8,
        }
    }

    /// Offset of the admin submission-queue tail doorbell (`SQ0TDBL`).
    #[must_use]
    pub const fn admin_sq_tail_doorbell(&self) -> u32 {
        NVME_SQ0_TAIL_DOORBELL
    }

    /// Offset of the admin completion-queue head doorbell (`CQ0HDBL`).
    #[must_use]
    pub const fn admin_cq_head_doorbell(&self) -> u32 {
        NVME_SQ0_TAIL_DOORBELL + self.doorbell_stride
    }

    /// Offset of I/O submission queue `qid`'s tail doorbell.
    ///
    /// Doorbells are `(2*qid)` for a submission queue and `(2*qid + 1)` for the
    /// matching completion queue, each scaled by the controller's `CAP.DSTRD`
    /// stride. `qid` is the validated raw value from [`IoQueueId`], so callers
    /// never compute the offset from an unvalidated id.
    #[must_use]
    pub const fn io_sq_tail_doorbell(&self, qid: IoQueueId) -> u32 {
        NVME_SQ0_TAIL_DOORBELL + self.doorbell_stride * (2 * qid.get() as u32)
    }

    /// Offset of I/O completion queue `qid`'s head doorbell.
    #[must_use]
    pub const fn io_cq_head_doorbell(&self, qid: IoQueueId) -> u32 {
        NVME_SQ0_TAIL_DOORBELL + self.doorbell_stride * (2 * qid.get() as u32 + 1)
    }
}

/// Read `CAP` exactly once and decode the admin bring-up fields.
///
/// This is the single-read helper live bring-up must use: it returns `MQES`,
/// the doorbell stride and `MPSMIN` so the caller never issues a second `CAP`
/// read that could observe a different value and diverge (REVIEW #1086). A
/// missing `CAP` is [`NvmeError::UnreadableRegisters`].
///
/// Fails closed with [`NvmeError::UnsupportedPageSize`] when `CAP.MPSMIN != 0`:
/// this driver's [`NVME_QUEUE_ALIGN`], [`AdminQueueGeometry::sq_pages`] and
/// [`AdminQueueGeometry::cq_pages`] all assume 4 KiB host pages, which is only
/// valid when `MPSMIN == 0`. Rejecting here (rather than carrying `mpsmin` into
/// live bring-up) keeps a 4 KiB-only assumption from silently enabling a
/// controller that would never reach `CSTS.RDY`.
pub fn read_controller_cap<M: Mmio>(mmio: &M) -> Result<ControllerCapabilities, NvmeError> {
    let cap = mmio
        .read_u64(NVME_REG_CAP)
        .ok_or(NvmeError::UnreadableRegisters)?;
    let caps = ControllerCapabilities::from_cap(cap);
    if caps.mpsmin != 0 {
        return Err(NvmeError::UnsupportedPageSize);
    }
    Ok(caps)
}

/// Identify Controller fixed fields used by discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdentifyController {
    /// PCI vendor id.
    pub vid: u16,
    /// PCI subsystem vendor id.
    pub ssvid: u16,
    /// Serial number, space/NUL padded.
    pub serial: [u8; IDENTIFY_SN_LEN],
    /// Model number, space/NUL padded.
    pub model: [u8; IDENTIFY_MN_LEN],
    /// Max queue entries supported (from CAP, carried here for one report).
    pub mqes: u16,
    /// Max data transfer size exponent.
    pub mdts: u8,
}

impl IdentifyController {
    /// Serial number with trailing NUL/space removed (printable ASCII).
    #[must_use]
    pub fn serial_str(&self) -> &str {
        trim_ascii(&self.serial)
    }

    /// Model number with trailing NUL/space removed (printable ASCII).
    #[must_use]
    pub fn model_str(&self) -> &str {
        trim_ascii(&self.model)
    }
}

/// Successful discovery: the function, its registers, and its identity.
///
/// # Provenance
///
/// [`source`](NvmeDiscovery::source) is readable but not externally writable:
/// the field stays crate-private and callers use the accessor. Otherwise an
/// external crate could take a fixture result and relabel it `src=hw` before
/// handing it to [`write_nvme_line`], defeating the provider seal one layer up
/// (REVIEW #1103 F1). This fence does not compile from outside the crate:
///
/// ```compile_fail
/// use baseos_kernel::nvme::{NvmeDiscovery, NvmeSource};
///
/// fn relabel(found: &mut NvmeDiscovery) {
///     found.source = NvmeSource::Hardware;
/// }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NvmeDiscovery {
    /// Provenance derived from the providers that produced this result.
    pub(crate) source: NvmeSource,
    /// Located PCI function.
    pub function: NvmeFunction,
    /// Registers read from BAR0.
    pub registers: NvmeRegisters,
    /// Parsed Identify Controller fixed fields.
    pub identify: IdentifyController,
}

impl NvmeDiscovery {
    /// Provenance derived from the providers that produced this result.
    #[must_use]
    pub const fn source(&self) -> NvmeSource {
        self.source
    }
}

/// Find the first function advertising the NVMe class code.
///
/// Scans all buses/devices/functions in ascending order. A config dword that
/// the shim cannot read is treated as "no function here" (enumeration is
/// sparse), but a matching function whose BAR0 is missing or malformed fails
/// closed with [`NvmeError::BadBar`] / [`NvmeError::EcamUnreadable`].
pub fn find_nvme<E: Ecam>(ecam: &E) -> Result<NvmeFunction, NvmeError> {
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
                if (class >> PCI_CLASS_SHIFT) & 0xFFFF != NVME_CLASS_CODE {
                    continue;
                }
                return read_function(ecam, bdf);
            }
        }
    }
    Err(NvmeError::NoController)
}

fn read_function<E: Ecam>(ecam: &E, bdf: Bdf) -> Result<NvmeFunction, NvmeError> {
    let bar0_low = u64::from(
        ecam.read_u32(bdf, PCI_BAR0_OFFSET)
            .ok_or(NvmeError::EcamUnreadable)?,
    );
    if bar0_low & PCI_BAR_IO_SPACE != 0 {
        return Err(NvmeError::BadBar);
    }
    let bar0 = if bar0_low & PCI_BAR_TYPE_MASK == PCI_BAR_TYPE_64 {
        let high = u64::from(
            ecam.read_u32(bdf, PCI_BAR0_OFFSET + 4)
                .ok_or(NvmeError::EcamUnreadable)?,
        );
        (high << 32) | (bar0_low & !PCI_BAR_FLAG_MASK)
    } else if bar0_low & PCI_BAR_TYPE_MASK == 0 {
        bar0_low & !PCI_BAR_FLAG_MASK
    } else {
        return Err(NvmeError::BadBar);
    };
    if bar0 == 0 {
        return Err(NvmeError::BadBar);
    }
    Ok(NvmeFunction { bdf, bar0 })
}

/// Read `VS`/`CC`/`CSTS` from the controller register window.
///
/// This helper never reads `CAP`; capabilities come exclusively from
/// [`read_controller_cap`] so live bring-up cannot observe two different `CAP`
/// values (REVIEW #1088). Use [`read_controller_cap`] for queue geometry.
pub fn read_registers<M: Mmio>(mmio: &M) -> Result<NvmeRegisters, NvmeError> {
    Ok(NvmeRegisters {
        version: mmio
            .read_u32(NVME_REG_VS)
            .ok_or(NvmeError::UnreadableRegisters)?,
        cc: mmio
            .read_u32(NVME_REG_CC)
            .ok_or(NvmeError::UnreadableRegisters)?,
        csts: mmio
            .read_u32(NVME_REG_CSTS)
            .ok_or(NvmeError::UnreadableRegisters)?,
    })
}

/// Reject a prepared `CC` that selects host pages larger than 4 KiB.
///
/// `CAP.MPSMIN` only constrains the controller's *minimum* host page; the page
/// size the host actually uses is `CC.MPS`. This driver allocates admin queue
/// frames and aligns their bases for 4 KiB pages ([`NVME_QUEUE_ALIGN`]), so a
/// nonzero `CC.MPS` (8 KiB or larger pages) is spec-legal yet would have the
/// controller DMA across pages the frames do not cover. Fail closed with
/// [`NvmeError::UnsupportedPageSize`] rather than enable such a configuration
/// (REVIEW #1112 F1).
fn check_host_page_size(cc: u32) -> Result<(), NvmeError> {
    if cc & NVME_CC_MPS_MASK != 0 {
        return Err(NvmeError::UnsupportedPageSize);
    }
    Ok(())
}

/// Validated admin queue geometry for one controller configuration.
///
/// The entry strides are taken from `CC.IOSQES`/`CC.IOCQES` (not assumed), so
/// the allocation and the value written to `CC` can never disagree: a caller
/// that allocates `sq_bytes`/`cq_bytes` and programs `aqa` from this struct
/// matches exactly what the controller will read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdminQueueGeometry {
    /// Entries per queue (1-based).
    pub depth: u16,
    /// Submission-queue entry stride in bytes (`1 << IOSQES`).
    pub sq_entry_len: usize,
    /// Completion-queue entry stride in bytes (`1 << IOCQES`).
    pub cq_entry_len: usize,
    /// Bytes to allocate for the admin submission queue.
    ///
    /// Not necessarily a multiple of [`NVME_QUEUE_ALIGN`]; use
    /// [`AdminQueueGeometry::sq_pages`] when allocating whole frames.
    pub sq_bytes: usize,
    /// Bytes to allocate for the admin completion queue.
    ///
    /// Not necessarily a multiple of [`NVME_QUEUE_ALIGN`]; use
    /// [`AdminQueueGeometry::cq_pages`] when allocating whole frames.
    pub cq_bytes: usize,
    /// `AQA` value (both queue sizes, zero-based) to program while `CC.EN=0`.
    pub aqa: u32,
    /// The prepared `CC` with `CC.EN` forced clear.
    ///
    /// This is the same value the entry strides were derived from, so
    /// [`bring_up_admin`] can enable the controller with exactly the queue
    /// configuration whose buffers it validated; a caller cannot program one
    /// geometry and enable a different one.
    pub cc: u32,
}

impl AdminQueueGeometry {
    /// Derive the geometry from a prepared `CC` and a 1-based `depth`.
    ///
    /// `cap_mqes` is `CAP.MQES` (zero-based), so the controller's maximum depth
    /// is `cap_mqes + 1`. The depth is further capped at
    /// [`NVME_AQA_SIZE_MASK`]`+ 1` (4096), the largest value `AQA.ASQS`/`ACQS`
    /// can encode, so the programmed queue size and the allocated `sq_bytes`/
    /// `cq_bytes` can never disagree (a large `CAP.MQES` must not silently
    /// truncate a deeper request). Both queue entry sizes must be the standard
    /// encodings ([`NVME_CC_IOSQES_6`]/[`NVME_CC_IOCQES_4`]); anything else is
    /// [`NvmeError::QueueNotConfigured`], never a silently different stride.
    /// `CC.MPS` must be zero (4 KiB host pages): a nonzero value is
    /// [`NvmeError::UnsupportedPageSize`] because the allocation is 4 KiB-only
    /// (REVIEW #1112 F1).
    pub fn new(depth: u16, cc: u32, cap_mqes: u16) -> Result<Self, NvmeError> {
        if cc & NVME_CC_IOSQES_MASK != NVME_CC_IOSQES_6
            || cc & NVME_CC_IOCQES_MASK != NVME_CC_IOCQES_4
        {
            return Err(NvmeError::QueueNotConfigured);
        }
        check_host_page_size(cc)?;
        if depth == 0
            || depth > cap_mqes.saturating_add(1)
            || u32::from(depth) > NVME_AQA_SIZE_MASK + 1
        {
            return Err(NvmeError::BadQueueDepth);
        }
        let sq_entry_len = 1usize << ((cc & NVME_CC_IOSQES_MASK) >> NVME_CC_IOSQES_SHIFT);
        let cq_entry_len = 1usize << ((cc & NVME_CC_IOCQES_MASK) >> NVME_CC_IOCQES_SHIFT);
        let zero_based = u32::from(depth - 1);
        Ok(Self {
            depth,
            sq_entry_len,
            cq_entry_len,
            sq_bytes: usize::from(depth) * sq_entry_len,
            cq_bytes: usize::from(depth) * cq_entry_len,
            aqa: (zero_based << NVME_AQA_ASQS_SHIFT) | (zero_based << NVME_AQA_ACQS_SHIFT),
            cc: cc & !NVME_CC_EN,
        })
    }

    /// Whole controller pages needed for the admin submission queue.
    ///
    /// `sq_bytes` is `depth * sq_entry_len`, which is *not* a page multiple for
    /// most depths (e.g. depth 1023 -> 65_472 bytes). [`crate::frame_alloc`]'s
    /// `alloc` takes pages, so a caller that divides `sq_bytes` by the page
    /// size truncates and maps a frame shorter than `sq_bytes`, which
    /// [`zero_admin_queue_frames`] then rejects at the worst moment. This is
    /// the ceiling: `sq_pages() * NVME_QUEUE_ALIGN >= sq_bytes`, and the
    /// allocator's page-aligned base is therefore [`NVME_QUEUE_ALIGN`]-aligned
    /// as the controller requires.
    #[must_use]
    pub fn sq_pages(&self) -> u64 {
        let page = NVME_QUEUE_ALIGN as usize;
        self.sq_bytes.div_ceil(page) as u64
    }

    /// Whole controller pages needed for the admin completion queue.
    ///
    /// Ceiling of `cq_bytes` over [`NVME_QUEUE_ALIGN`]; see
    /// [`AdminQueueGeometry::sq_pages`] for why truncation is wrong.
    #[must_use]
    pub fn cq_pages(&self) -> u64 {
        let page = NVME_QUEUE_ALIGN as usize;
        self.cq_bytes.div_ceil(page) as u64
    }
}

/// Validated I/O queue geometry for one controller configuration.
///
/// The I/O path needs the same guarantees as [`AdminQueueGeometry`]: the entry
/// strides come from `CC.IOSQES`/`CC.IOCQES`, the depth is bounded by the
/// controller's `CAP.MQES + 1`, and `sq_bytes`/`cq_bytes` are derived from that
/// same depth so the value programmed into `QSIZE` can never disagree with the
/// backing allocation (REVIEW #1196). Unlike the admin queues, the I/O queue
/// size is encoded in the Create I/O SQ/CQ commands (`QSIZE`, 16 bits), not in
/// `AQA`, so a depth up to [`u16::MAX`] entries is expressible and the 4096-entry
/// `AQA` cap does not apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoQueueGeometry {
    /// Entries per queue (1-based).
    pub depth: u16,
    /// Submission-queue entry stride in bytes (`1 << IOSQES`).
    pub sq_entry_len: usize,
    /// Completion-queue entry stride in bytes (`1 << IOCQES`).
    pub cq_entry_len: usize,
    /// Bytes to allocate for the I/O submission queue.
    pub sq_bytes: usize,
    /// Bytes to allocate for the I/O completion queue.
    pub cq_bytes: usize,
    /// `QSIZE` value (depth minus one) for both Create I/O commands.
    pub qsize_zero_based: u16,
}

impl IoQueueGeometry {
    /// Derive the geometry from a prepared `CC` and a 1-based `depth`.
    ///
    /// `cap_mqes` is `CAP.MQES` (zero-based), so the controller's maximum depth
    /// is `cap_mqes + 1`; a deeper request is [`NvmeError::BadQueueDepth`]. Both
    /// entry sizes must be the standard encodings
    /// ([`NVME_CC_IOSQES_6`]/[`NVME_CC_IOCQES_4`]), and `CC.MPS` must be zero
    /// (4 KiB host pages), so the allocated frames match the strides the
    /// controller will use. This is the I/O counterpart of
    /// [`AdminQueueGeometry::new`], closing the "raw qsize" gap called out in
    /// REVIEW #1196 before any Create I/O command is rung.
    pub fn new(depth: u16, cc: u32, cap_mqes: u16) -> Result<Self, NvmeError> {
        if cc & NVME_CC_IOSQES_MASK != NVME_CC_IOSQES_6
            || cc & NVME_CC_IOCQES_MASK != NVME_CC_IOCQES_4
        {
            return Err(NvmeError::QueueNotConfigured);
        }
        check_host_page_size(cc)?;
        if depth == 0 || depth > cap_mqes.saturating_add(1) {
            return Err(NvmeError::BadQueueDepth);
        }
        let sq_entry_len = 1usize << ((cc & NVME_CC_IOSQES_MASK) >> NVME_CC_IOSQES_SHIFT);
        let cq_entry_len = 1usize << ((cc & NVME_CC_IOCQES_MASK) >> NVME_CC_IOCQES_SHIFT);
        Ok(Self {
            depth,
            sq_entry_len,
            cq_entry_len,
            sq_bytes: usize::from(depth) * sq_entry_len,
            cq_bytes: usize::from(depth) * cq_entry_len,
            qsize_zero_based: depth - 1,
        })
    }

    /// Whole controller pages needed for the I/O submission queue.
    #[must_use]
    pub fn sq_pages(&self) -> u64 {
        let page = NVME_QUEUE_ALIGN as usize;
        self.sq_bytes.div_ceil(page) as u64
    }

    /// Whole controller pages needed for the I/O completion queue.
    #[must_use]
    pub fn cq_pages(&self) -> u64 {
        let page = NVME_QUEUE_ALIGN as usize;
        self.cq_bytes.div_ceil(page) as u64
    }

    /// Whether `sq`/`cq` (the actual backing slices) are at least as large as
    /// the geometry requires.
    ///
    /// A caller must assert this before encoding a Create I/O command with
    /// `PC=1`: otherwise the controller DMAs past the frame (REVIEW #1196).
    #[must_use]
    pub fn fits(&self, sq: &[u8], cq: &[u8]) -> bool {
        sq.len() >= self.sq_bytes && cq.len() >= self.cq_bytes
    }
}

/// Build a 64-byte Identify Controller command SQE for `cid`/`prp1`.///
/// The returned buffer is exactly [`NVME_SQE_LEN`] bytes; reserved bytes stay
/// zero so the SQE is a well-formed admin command (opcode, CID, payload PRP1,
/// and CDW10 CNS = controller).
#[must_use]
pub fn identify_controller_sqe(cid: u16, prp1: u64) -> [u8; NVME_SQE_LEN] {
    let mut sqe = [0u8; NVME_SQE_LEN];
    sqe[NVME_SQE_OPC_OFFSET] = NVME_ADMIN_OPC_IDENTIFY;
    sqe[NVME_SQE_CID_OFFSET..NVME_SQE_CID_OFFSET + 2].copy_from_slice(&cid.to_le_bytes());
    sqe[NVME_SQE_PRP1_OFFSET..NVME_SQE_PRP1_OFFSET + 8].copy_from_slice(&prp1.to_le_bytes());
    sqe[NVME_SQE_CDW10_OFFSET] = NVME_ADMIN_IDENTIFY_CNS_CONTROLLER;
    sqe
}

/// A namespace identifier valid for Identify Namespace (CNS = namespace).
///
/// NSID `0` (`Unallocated`) and `0xFFFF_FFFF` (`Broadcast`, all namespaces) do
/// not name a single namespace, so [`Self::new`] rejects both. Carrying the
/// validated value keeps [`identify_namespace_sqe`] from emitting a
/// spec-invalid request for a namespace that only fails later as a
/// `CompletionStatus` after a roundtrip (REVIEW #1182 nit).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NamespaceId(u32);

impl NamespaceId {
    /// NSID `1`, the namespace a freshly formatted controller exposes first.
    pub const FIRST: Self = Self(1);

    /// Raw `Broadcast` NSID value (`0xFFFF_FFFF`), which selects every namespace
    /// and is therefore not a valid Identify Namespace target.
    pub const BROADCAST: u32 = 0xFFFF_FFFF;

    /// Validate `nsid`, rejecting `0` and [`Self::BROADCAST`].
    #[must_use]
    pub const fn new(nsid: u32) -> Option<Self> {
        if nsid == 0 || nsid == Self::BROADCAST {
            None
        } else {
            Some(Self(nsid))
        }
    }

    /// The validated raw NSID value.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

/// Build a 64-byte Identify Namespace command SQE for `cid`/`prp1`/`nsid`.
///
/// `nsid` is a [`NamespaceId`], so a `0`/broadcast namespace can never reach the
/// wire. The returned buffer is exactly [`NVME_SQE_LEN`] bytes; reserved bytes
/// stay zero so the SQE is a well-formed admin command (opcode, CID, NSID in
/// dword 1, payload PRP1, and CDW10 CNS = namespace).
#[must_use]
pub fn identify_namespace_sqe(cid: u16, prp1: u64, nsid: NamespaceId) -> [u8; NVME_SQE_LEN] {
    let mut sqe = [0u8; NVME_SQE_LEN];
    sqe[NVME_SQE_OPC_OFFSET] = NVME_ADMIN_OPC_IDENTIFY;
    sqe[NVME_SQE_CID_OFFSET..NVME_SQE_CID_OFFSET + 2].copy_from_slice(&cid.to_le_bytes());
    sqe[NVME_SQE_NSID_OFFSET..NVME_SQE_NSID_OFFSET + 4].copy_from_slice(&nsid.get().to_le_bytes());
    sqe[NVME_SQE_PRP1_OFFSET..NVME_SQE_PRP1_OFFSET + 8].copy_from_slice(&prp1.to_le_bytes());
    sqe[NVME_SQE_CDW10_OFFSET] = NVME_ADMIN_IDENTIFY_CNS_NAMESPACE;
    sqe
}

/// An I/O queue identifier valid for a Create I/O SQ/CQ command.
///
/// QID `0` names the admin queues, which already exist and cannot be created
/// again, and QID `0xFFFF` is reserved, so [`Self::new`] rejects both. Carrying
/// the validated value stops the two encoders below from emitting a
/// spec-invalid queue-creation command for a queue that only fails later as a
/// `CompletionStatus` after a roundtrip (the same defence as [`NamespaceId`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct IoQueueId(u16);

impl IoQueueId {
    /// QID `1`, the first I/O queue a freshly enabled controller can create.
    pub const FIRST: Self = Self(1);

    /// Reserved QID value (`0xFFFF`): "no queue" for several commands, never a
    /// valid Create I/O SQ/CQ target.
    pub const RESERVED: u16 = 0xFFFF;

    /// Validate `qid`, rejecting the admin QID `0` and [`Self::RESERVED`].
    #[must_use]
    pub const fn new(qid: u16) -> Option<Self> {
        if qid == 0 || qid == Self::RESERVED {
            None
        } else {
            Some(Self(qid))
        }
    }

    /// The validated raw QID value.
    #[must_use]
    pub const fn get(self) -> u16 {
        self.0
    }
}

/// Build a 64-byte Create I/O Completion Queue command SQE.
///
/// `geometry` supplies the `QSIZE` field (`qsize_zero_based`, depth minus one),
/// so the value programmed into `CDW10` cannot diverge from the depth the
/// backing frame was sized for (REVIEW #1196). `prp1` is the physical address
/// of the contiguous completion queue frame, `iv` selects the interrupt vector,
/// and `ien` sets interrupt enable. `CDW10` carries `QID` (bits 31:16) and
/// `QSIZE` (bits 15:0); `CDW11` carries `IV` (bits 31:16), `IEN` (bit 1) and the
/// always-set `PC` (bit 0). Reserved bytes stay zero so the SQE is a well-formed
/// admin command.
///
/// Private on purpose (REVIEW #1203 residual 1): this encoder cannot see the
/// frame length, so callers must go through [`create_io_commands`], which runs
/// [`IoQueueGeometry::fits`] first.
#[must_use]
fn create_io_cq_sqe(
    cid: u16,
    prp1: u64,
    qid: IoQueueId,
    geometry: &IoQueueGeometry,
    iv: u16,
    ien: bool,
) -> [u8; NVME_SQE_LEN] {
    let mut sqe = [0u8; NVME_SQE_LEN];
    sqe[NVME_SQE_OPC_OFFSET] = NVME_ADMIN_OPC_CREATE_IO_CQ;
    sqe[NVME_SQE_CID_OFFSET..NVME_SQE_CID_OFFSET + 2].copy_from_slice(&cid.to_le_bytes());
    sqe[NVME_SQE_PRP1_OFFSET..NVME_SQE_PRP1_OFFSET + 8].copy_from_slice(&prp1.to_le_bytes());
    let cdw10 = (u32::from(qid.get()) << 16) | u32::from(geometry.qsize_zero_based);
    sqe[NVME_SQE_CDW10_OFFSET..NVME_SQE_CDW10_OFFSET + 4].copy_from_slice(&cdw10.to_le_bytes());
    let mut cdw11 = NVME_CREATE_QUEUE_PC | (u32::from(iv) << NVME_CREATE_CQ_IV_SHIFT);
    if ien {
        cdw11 |= NVME_CREATE_CQ_IEN;
    }
    sqe[NVME_SQE_CDW11_OFFSET..NVME_SQE_CDW11_OFFSET + 4].copy_from_slice(&cdw11.to_le_bytes());
    sqe
}

/// Build a 64-byte Create I/O Submission Queue command SQE.
///
/// `geometry` supplies the `QSIZE` field (`qsize_zero_based`, depth minus one),
/// so the value programmed into `CDW10` cannot diverge from the depth the
/// backing frame was sized for (REVIEW #1196). `prp1` is the physical address
/// of the contiguous submission queue frame, `cqid` is the completion queue
/// this SQ completes into, and `qprio` is the 2-bit priority
/// (urgent/high/medium/low). `CDW10` carries `QID` (bits 31:16) and `QSIZE`
/// (bits 15:0); `CDW11` carries `CQID` (bits 31:16), `QPRIO` (bits 2:1, masked
/// to two bits) and the always-set `PC` (bit 0). Reserved bytes stay zero.
///
/// Private on purpose (REVIEW #1203 residual 1): this encoder cannot see the
/// frame length, so callers must go through [`create_io_commands`], which runs
/// [`IoQueueGeometry::fits`] first.
#[must_use]
fn create_io_sq_sqe(
    cid: u16,
    prp1: u64,
    qid: IoQueueId,
    geometry: &IoQueueGeometry,
    cqid: IoQueueId,
    qprio: u8,
) -> [u8; NVME_SQE_LEN] {
    let mut sqe = [0u8; NVME_SQE_LEN];
    sqe[NVME_SQE_OPC_OFFSET] = NVME_ADMIN_OPC_CREATE_IO_SQ;
    sqe[NVME_SQE_CID_OFFSET..NVME_SQE_CID_OFFSET + 2].copy_from_slice(&cid.to_le_bytes());
    sqe[NVME_SQE_PRP1_OFFSET..NVME_SQE_PRP1_OFFSET + 8].copy_from_slice(&prp1.to_le_bytes());
    let cdw10 = (u32::from(qid.get()) << 16) | u32::from(geometry.qsize_zero_based);
    sqe[NVME_SQE_CDW10_OFFSET..NVME_SQE_CDW10_OFFSET + 4].copy_from_slice(&cdw10.to_le_bytes());
    let cdw11 = NVME_CREATE_QUEUE_PC
        | ((u32::from(qprio) << NVME_CREATE_SQ_QPRIO_SHIFT) & NVME_CREATE_SQ_QPRIO_MASK)
        | (u32::from(cqid.get()) << NVME_CREATE_SQ_CQID_SHIFT);
    sqe[NVME_SQE_CDW11_OFFSET..NVME_SQE_CDW11_OFFSET + 4].copy_from_slice(&cdw11.to_le_bytes());
    sqe
}

/// The Create I/O CQ/SQ command pair, encoded only after the backing frames
/// are proven large enough for the geometry.
///
/// The individual encoders take `prp1` as a raw address, so on their own they
/// cannot see whether the frame it names is at least `geometry.sq_bytes`/
/// `cq_bytes`. Programming `PC=1` against a shorter frame would let the
/// controller DMA past it (REVIEW #1201 F3). This wrapper is the safe entry
/// point: it checks [`IoQueueGeometry::fits`] before encoding either command,
/// so an undersized frame is [`NvmeError::QueueFrameTooSmall`] and no Create
/// command is produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateIoCommands {
    /// Create I/O Completion Queue. Submit this before [`Self::sq`].
    pub cq: [u8; NVME_SQE_LEN],
    /// Create I/O Submission Queue.
    pub sq: [u8; NVME_SQE_LEN],
}

/// Encode the Create I/O CQ/SQ pair after asserting `sq`/`cq` fit `geometry`.
///
/// `qid` names both the new completion and submission queue; `cqid` is the CQ
/// the SQ completes into (usually the same `qid`). `iv`/`ien` configure CQ
/// interrupts and `qprio` the SQ priority. The returned commands are inert
/// until submitted on the admin queue; an undersized frame fails here, before
/// any `PC=1` command can be rung.
///
/// `PRP1` for each command is derived from the backing slice pointer, not taken
/// as a caller-supplied address, so the length check and the DMA target are
/// coupled by construction (REVIEW #1206). This makes the identity-mapping
/// requirement explicit: the frames must be mapped `VA == PA` (the
/// `IdentityWindow` contract), so `as_ptr()` is also the frame's physical
/// address. A caller can no longer pair a correctly-sized slice with a `PRP1`
/// that names a different, shorter frame.
#[allow(clippy::too_many_arguments)]
pub fn create_io_commands(
    cid_cq: u16,
    cid_sq: u16,
    qid: IoQueueId,
    cqid: IoQueueId,
    geometry: &IoQueueGeometry,
    sq: &[u8],
    cq: &[u8],
    iv: u16,
    ien: bool,
    qprio: u8,
) -> Result<CreateIoCommands, NvmeError> {
    if !geometry.fits(sq, cq) {
        return Err(NvmeError::QueueFrameTooSmall);
    }
    Ok(CreateIoCommands {
        cq: create_io_cq_sqe(cid_cq, cq.as_ptr() as u64, qid, geometry, iv, ien),
        sq: create_io_sq_sqe(cid_sq, sq.as_ptr() as u64, qid, geometry, cqid, qprio),
    })
}

/// Build a 64-byte NVM Read command SQE.
///
/// `slba` is the starting logical block address, `nlb_zero_based` the number of
/// logical blocks minus one (`0` reads one block), `prp1` the physical address
/// of the data buffer, and `nsid` the validated namespace. `CDW10`/`CDW11`
/// carry the 64-bit SLBA, `CDW12[15:0]` carries the zero-based NLB. Reserved
/// bytes and the flag/PRP-list fields stay zero so the SQE is a well-formed
/// Read with `PRP1` as the only data pointer.
#[must_use]
pub fn read_sqe(
    cid: u16,
    nsid: NamespaceId,
    slba: u64,
    nlb_zero_based: u16,
    prp1: u64,
) -> [u8; NVME_SQE_LEN] {
    let mut sqe = [0u8; NVME_SQE_LEN];
    sqe[NVME_SQE_OPC_OFFSET] = NVME_IO_OPC_READ;
    sqe[NVME_SQE_CID_OFFSET..NVME_SQE_CID_OFFSET + 2].copy_from_slice(&cid.to_le_bytes());
    sqe[NVME_SQE_NSID_OFFSET..NVME_SQE_NSID_OFFSET + 4].copy_from_slice(&nsid.get().to_le_bytes());
    sqe[NVME_SQE_PRP1_OFFSET..NVME_SQE_PRP1_OFFSET + 8].copy_from_slice(&prp1.to_le_bytes());
    let slba_low = (slba & 0xFFFF_FFFF) as u32;
    let slba_high = (slba >> 32) as u32;
    sqe[NVME_SQE_CDW10_OFFSET..NVME_SQE_CDW10_OFFSET + 4].copy_from_slice(&slba_low.to_le_bytes());
    sqe[NVME_SQE_CDW11_OFFSET..NVME_SQE_CDW11_OFFSET + 4].copy_from_slice(&slba_high.to_le_bytes());
    let cdw12 = u32::from(nlb_zero_based) & NVME_READ_NLB_MASK;
    sqe[NVME_SQE_CDW12_OFFSET..NVME_SQE_CDW12_OFFSET + 4].copy_from_slice(&cdw12.to_le_bytes());
    sqe
}

/// Build a 64-byte NVM Write command SQE.
///
/// The Write counterpart of [`read_sqe`]: identical field layout (opcode
/// [`NVME_IO_OPC_WRITE`], CID, validated NSID, `PRP1` data pointer, 64-bit
/// `SLBA` in `CDW10`/`CDW11`, zero-based `NLB` in `CDW12[15:0]`). Reserved
/// bytes and the flag/PRP-list fields stay zero so the SQE is a well-formed
/// Write with `PRP1` as the only data pointer.
#[must_use]
pub fn write_sqe(
    cid: u16,
    nsid: NamespaceId,
    slba: u64,
    nlb_zero_based: u16,
    prp1: u64,
) -> [u8; NVME_SQE_LEN] {
    let mut sqe = [0u8; NVME_SQE_LEN];
    sqe[NVME_SQE_OPC_OFFSET] = NVME_IO_OPC_WRITE;
    sqe[NVME_SQE_CID_OFFSET..NVME_SQE_CID_OFFSET + 2].copy_from_slice(&cid.to_le_bytes());
    sqe[NVME_SQE_NSID_OFFSET..NVME_SQE_NSID_OFFSET + 4].copy_from_slice(&nsid.get().to_le_bytes());
    sqe[NVME_SQE_PRP1_OFFSET..NVME_SQE_PRP1_OFFSET + 8].copy_from_slice(&prp1.to_le_bytes());
    let slba_low = (slba & 0xFFFF_FFFF) as u32;
    let slba_high = (slba >> 32) as u32;
    sqe[NVME_SQE_CDW10_OFFSET..NVME_SQE_CDW10_OFFSET + 4].copy_from_slice(&slba_low.to_le_bytes());
    sqe[NVME_SQE_CDW11_OFFSET..NVME_SQE_CDW11_OFFSET + 4].copy_from_slice(&slba_high.to_le_bytes());
    let cdw12 = u32::from(nlb_zero_based) & NVME_READ_NLB_MASK;
    sqe[NVME_SQE_CDW12_OFFSET..NVME_SQE_CDW12_OFFSET + 4].copy_from_slice(&cdw12.to_le_bytes());
    sqe
}

/// Enable the controller: write `cc | CC.EN` and wait for `CSTS.RDY`.
///
/// `cc` is the controller configuration the caller has already prepared. The
/// admin queue entry sizes (`CC.IOSQES`/`CC.IOCQES`) are required to be exactly
/// the standard encoding ([`NVME_CC_IOSQES_6`] for 64-byte SQEs /
/// [`NVME_CC_IOCQES_4`] for 16-byte CQEs); any other value is
/// [`NvmeError::QueueNotConfigured`], so the controller can never
/// be enabled with an unconfigured or spec-invalid queue. The admin queue
/// registers (`AQA`/`ASQ`/`ACQ`) must be programmed before this call because
/// they are writable only while `CC.EN` is clear; enabling is the last step of
/// bring-up. `CC.MPS` must be zero (4 KiB host pages): a nonzero value is
/// [`NvmeError::UnsupportedPageSize`], because the queue frames are allocated
/// and aligned for 4 KiB pages (REVIEW #1112 F1).
///
/// Ordering (REVIEW #1073 F2): the `CC` store is followed by a seq-cst compiler
/// fence before the first `CSTS` poll, so the compiler cannot hoist the poll
/// above the configuration write. The device observes the write before it can
/// report `RDY` because both registers are uncacheable MMIO on x86 (stores are
/// not buffered across UC accesses); the fence is the portable half, the UC
/// memory type the hardware half. A caller that supplies cached registers is
/// outside this contract.
///
/// Fails closed: a `CSTS.CFS` before or during the wait is
/// [`NvmeError::ControllerFatal`], an unwritable `CC` is
/// [`NvmeError::UnwritableRegisters`], and a `CSTS.RDY` that never asserts
/// within `max_polls` reads is [`NvmeError::EnableTimeout`]. A controller that
/// is already enabled (`CC.EN`) and ready (`CSTS.RDY`) is returned without a
/// write; a stale `RDY` with `CC.EN` clear is not trusted and the controller is
/// enabled normally. When `CC.EN` is already set but `CSTS.RDY` is not, the
/// controller is mid-enable: `CC` MUST NOT be rewritten (the spec forbids
/// modifying `CC` while `CC.EN=1`), so this only polls `CSTS.RDY`. The returned
/// registers are the post-enable values (`csts` carries `RDY`).
pub fn enable_controller<M: Mmio + MmioWrite>(
    mmio: &mut M,
    cc: u32,
    max_polls: u32,
) -> Result<NvmeRegisters, NvmeError> {
    if cc & NVME_CC_IOSQES_MASK != NVME_CC_IOSQES_6 || cc & NVME_CC_IOCQES_MASK != NVME_CC_IOCQES_4
    {
        return Err(NvmeError::QueueNotConfigured);
    }
    check_host_page_size(cc)?;
    let before = read_registers(mmio)?;
    if before.csts & NVME_CSTS_CFS != 0 {
        return Err(NvmeError::ControllerFatal);
    }
    if before.cc & NVME_CC_EN != 0 {
        if before.csts & NVME_CSTS_RDY != 0 {
            return Ok(before);
        }
        return wait_ready(mmio, max_polls);
    }
    if !mmio.write_u32(NVME_REG_CC, (cc & !NVME_CC_EN) | NVME_CC_EN) {
        return Err(NvmeError::UnwritableRegisters);
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    wait_ready(mmio, max_polls)
}

/// Poll `CSTS` until `RDY` asserts, `CFS` is seen, or `max_polls` is exhausted.
fn wait_ready<M: Mmio>(mmio: &M, max_polls: u32) -> Result<NvmeRegisters, NvmeError> {
    let mut polls = 0u32;
    loop {
        let csts = mmio
            .read_u32(NVME_REG_CSTS)
            .ok_or(NvmeError::UnreadableRegisters)?;
        if csts & NVME_CSTS_CFS != 0 {
            return Err(NvmeError::ControllerFatal);
        }
        if csts & NVME_CSTS_RDY != 0 {
            return read_registers(mmio);
        }
        if polls >= max_polls {
            return Err(NvmeError::EnableTimeout);
        }
        polls = polls.saturating_add(1);
        core::hint::spin_loop();
    }
}

/// Disable the controller: clear `CC.EN` and wait for `CSTS.RDY` to clear.
///
/// Cold-boot firmware frequently hands over an enabled, ready controller
/// (`CC.EN=1`, `CSTS.RDY=1`). The admin queue registers (`AQA`/`ASQ`/`ACQ`) are
/// writable only while `CC.EN` is clear, so the bring-up flow MUST call this
/// before [`program_admin_queues`]; without it a real controller fails closed
/// with [`NvmeError::ControllerEnabled`].
///
/// The other `CC` bits are preserved (`CC.EN` is the only bit cleared). Fails
/// closed: `CSTS.CFS` before or during the wait is
/// [`NvmeError::ControllerFatal`], an unwritable `CC` is
/// [`NvmeError::UnwritableRegisters`], and a `CSTS.RDY` that never clears
/// within `max_polls` reads is [`NvmeError::EnableTimeout`]. A controller whose
/// `CC.EN` and `CSTS.RDY` are both clear is already disabled and returned
/// without a write. When `CC.EN` is already clear but `CSTS.RDY` is still set,
/// the controller is mid-disable: `CC` is not rewritten, only `CSTS.RDY` is
/// polled. The returned registers are the post-disable values.
///
/// Ordering: the `CC` store is followed by a seq-cst compiler fence before the
/// first `CSTS` poll (same UC-MMIO contract as [`enable_controller`]), so a
/// following [`program_admin_queues`] can never be reordered ahead of the
/// disable the device actually observed.
pub fn disable_controller<M: Mmio + MmioWrite>(
    mmio: &mut M,
    max_polls: u32,
) -> Result<NvmeRegisters, NvmeError> {
    let before = read_registers(mmio)?;
    if before.csts & NVME_CSTS_CFS != 0 {
        return Err(NvmeError::ControllerFatal);
    }
    if before.cc & NVME_CC_EN == 0 {
        if before.csts & NVME_CSTS_RDY == 0 {
            return Ok(before);
        }
        return wait_disabled(mmio, max_polls);
    }
    if !mmio.write_u32(NVME_REG_CC, before.cc & !NVME_CC_EN) {
        return Err(NvmeError::UnwritableRegisters);
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    wait_disabled(mmio, max_polls)
}

/// Poll `CSTS` until `RDY` clears, `CFS` is seen, or `max_polls` is exhausted.
fn wait_disabled<M: Mmio>(mmio: &M, max_polls: u32) -> Result<NvmeRegisters, NvmeError> {
    let mut polls = 0u32;
    loop {
        let csts = mmio
            .read_u32(NVME_REG_CSTS)
            .ok_or(NvmeError::UnreadableRegisters)?;
        if csts & NVME_CSTS_CFS != 0 {
            return Err(NvmeError::ControllerFatal);
        }
        if csts & NVME_CSTS_RDY == 0 {
            return read_registers(mmio);
        }
        if polls >= max_polls {
            return Err(NvmeError::EnableTimeout);
        }
        polls = polls.saturating_add(1);
        core::hint::spin_loop();
    }
}

/// Program the admin queue registers (`AQA`, `ASQ`, `ACQ`) while `CC.EN=0`.
///
/// `asq_phys`/`acq_phys` are the controller-visible physical (identity-mapped)
/// base addresses of the queue allocations: both must be non-zero and 4 KiB
/// aligned, because the controller DMA engine never sees a virtual or stack
/// address (REVIEW #1071). Writes go out in spec order (`AQA`, then `ASQ`, then
/// `ACQ`); a controller that is already enabled is refused rather than having
/// its queue registers silently ignored.
pub fn program_admin_queues<M: Mmio + MmioWrite>(
    mmio: &mut M,
    geometry: &AdminQueueGeometry,
    asq_phys: u64,
    acq_phys: u64,
) -> Result<(), NvmeError> {
    if asq_phys == 0
        || acq_phys == 0
        || asq_phys & (NVME_QUEUE_ALIGN - 1) != 0
        || acq_phys & (NVME_QUEUE_ALIGN - 1) != 0
    {
        return Err(NvmeError::BadQueueAddress);
    }
    let cc = mmio
        .read_u32(NVME_REG_CC)
        .ok_or(NvmeError::UnreadableRegisters)?;
    if cc & NVME_CC_EN != 0 {
        return Err(NvmeError::ControllerEnabled);
    }
    if !mmio.write_u32(NVME_REG_AQA, geometry.aqa) {
        return Err(NvmeError::UnwritableRegisters);
    }
    if !mmio.write_u32(NVME_REG_ASQ, asq_phys as u32)
        || !mmio.write_u32(NVME_REG_ASQ + 4, (asq_phys >> 32) as u32)
        || !mmio.write_u32(NVME_REG_ACQ, acq_phys as u32)
        || !mmio.write_u32(NVME_REG_ACQ + 4, (acq_phys >> 32) as u32)
    {
        return Err(NvmeError::UnwritableRegisters);
    }
    Ok(())
}

/// Bring the admin queues up in the one order real hardware accepts.
///
/// This is the production sequence live bring-up should call (nothing outside
/// tests drives it yet; the live half of #76 wires it in). The individual steps
/// stay public for tests and diagnostics, but a caller that hand-rolls them can
/// get the order wrong. It performs exactly:
///
/// 1. [`disable_controller`] - clear `CC.EN` and wait for `CSTS.RDY` to drop,
///    so firmware-left-enabled controllers can be reprogrammed and the queue
///    registers are writable.
/// 2. [`program_admin_queues`] - write `AQA`, `ASQ`, `ACQ` while `CC.EN=0`.
/// 3. [`enable_controller`] - write the geometry's prepared `CC` with `CC.EN`
///    set and wait for `CSTS.RDY`.
///
/// `geometry` owns the `CC` value (with `CC.EN` already forced clear), so the
/// entry sizes used to derive the allocation sizes and the value written on
/// enable are the same bits. `asq_phys`/`acq_phys` are identity-mapped physical
/// base addresses of zeroed 4 KiB-aligned frames (controller DMA never sees a
/// virtual address). Every step fails closed with its own [`NvmeError`]; a
/// failure stops the sequence so a later step never runs on a half-configured
/// controller. On success the returned registers are the post-enable values.
pub fn bring_up_admin<M: Mmio + MmioWrite>(
    mmio: &mut M,
    geometry: &AdminQueueGeometry,
    asq_phys: u64,
    acq_phys: u64,
    max_polls: u32,
) -> Result<NvmeRegisters, NvmeError> {
    disable_controller(mmio, max_polls)?;
    program_admin_queues(mmio, geometry, asq_phys, acq_phys)?;
    enable_controller(mmio, geometry.cc, max_polls)
}

/// Zero the full ASQ and ACQ backing frames before they are programmed.
///
/// [`crate::frame_alloc`]'s `alloc` hands out a base address and does *not*
/// zero it, so a recycled frame can contain stale bytes that the controller
/// would later read as a valid submission/completion entry. This helper zeroes
/// each entire slice with volatile stores (defeating any dead-store
/// elimination) and follows them with a seq-cst compiler fence, so the zeroed
/// bytes are observable before the first doorbell. It is a hard requirement
/// that the slices cover at least the geometry's `sq_bytes`/`cq_bytes`; a
/// short slice is [`NvmeError::QueueFrameTooSmall`] and nothing is written.
///
/// The whole slice is zeroed, not only the bytes the geometry currently needs:
/// the frame is the controller-visible unit, and leaving tail bytes stale would
/// re-expose them on a later larger geometry.
pub fn zero_admin_queue_frames(
    asq: &mut [u8],
    acq: &mut [u8],
    geometry: &AdminQueueGeometry,
) -> Result<(), NvmeError> {
    if asq.len() < geometry.sq_bytes || acq.len() < geometry.cq_bytes {
        return Err(NvmeError::QueueFrameTooSmall);
    }
    for byte in asq.iter_mut() {
        // SAFETY: `byte` is a valid, aligned, exclusive `&mut u8`; volatile
        // keeps the zeroing observable to the controller's DMA view.
        unsafe { core::ptr::write_volatile(byte, 0u8) };
    }
    for byte in acq.iter_mut() {
        // SAFETY: as above for the completion queue frame.
        unsafe { core::ptr::write_volatile(byte, 0u8) };
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    Ok(())
}

/// Ring the admin submission-queue tail doorbell with `tail`.
///
/// Refuses a `tail` outside `0..depth`. A seq-cst compiler fence precedes the
/// doorbell store so the caller's SQE bytes cannot be reordered after the
/// notification (REVIEW #1071); the caller still owns the volatile SQE write.
pub fn ring_admin_sq<W: MmioWrite>(mmio: &mut W, tail: u16, depth: u16) -> Result<(), NvmeError> {
    ring_sq_tail(mmio, tail, depth, NVME_SQ0_TAIL_DOORBELL)
}

/// Ring an arbitrary submission-queue tail doorbell with `tail`.
///
/// `doorbell` is the queue's tail-doorbell offset (admin `SQ0TDBL` or an I/O
/// queue offset from [`ControllerCapabilities::io_sq_tail_doorbell`]). Refuses
/// a `tail` outside `0..depth` and fences the caller's SQE writes before the
/// notification. This is the shared implementation [`ring_admin_sq`] uses.
pub fn ring_sq_tail<W: MmioWrite>(
    mmio: &mut W,
    tail: u16,
    depth: u16,
    doorbell: u32,
) -> Result<(), NvmeError> {
    if depth == 0 || tail >= depth {
        return Err(NvmeError::BadDoorbell);
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    if !mmio.write_u32(doorbell, u32::from(tail)) {
        return Err(NvmeError::UnwritableRegisters);
    }
    Ok(())
}

/// Ring an arbitrary completion-queue head doorbell with `head`.
///
/// `doorbell` is the `CQxHDBL` offset: `SQ0TDBL + (4 << CAP.DSTRD)` for the
/// admin queue or [`ControllerCapabilities::io_cq_head_doorbell`] for an I/O
/// queue. It is a parameter rather than a constant so a non-zero `CAP.DSTRD` is
/// honoured instead of silently writing `SQ0TDBL + 4`. Refuses a `head` outside
/// `0..depth`. A seq-cst compiler fence precedes the store so the completion
/// entry can never be recycled by the controller before the caller's read of it
/// is ordered.
pub fn ring_cq_head<W: MmioWrite>(
    mmio: &mut W,
    head: u16,
    depth: u16,
    doorbell: u32,
) -> Result<(), NvmeError> {
    if depth == 0 || head >= depth {
        return Err(NvmeError::BadDoorbell);
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    if !mmio.write_u32(doorbell, u32::from(head)) {
        return Err(NvmeError::UnwritableRegisters);
    }
    Ok(())
}

/// Raw 16-bit status word from a 16-byte completion queue entry.
#[must_use]
pub fn cqe_status_word(cqe: &[u8]) -> Option<u16> {
    if cqe.len() < NVME_CQE_LEN {
        return None;
    }
    Some(u16::from_le_bytes([
        cqe[NVME_CQE_STATUS_OFFSET],
        cqe[NVME_CQE_STATUS_OFFSET + 1],
    ]))
}

/// Phase tag carried by a completion queue entry.
#[must_use]
pub fn cqe_phase(cqe: &[u8]) -> Option<bool> {
    Some(cqe_status_word(cqe)? & NVME_CQE_PHASE_BIT != 0)
}

/// Command identifier carried by a completion queue entry.
#[must_use]
pub fn cqe_command_id(cqe: &[u8]) -> Option<u16> {
    if cqe.len() < NVME_CQE_LEN {
        return None;
    }
    Some(u16::from_le_bytes([
        cqe[NVME_CQE_CID_OFFSET],
        cqe[NVME_CQE_CID_OFFSET + 1],
    ]))
}

/// One parsed admin completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdminCompletion {
    /// Command identifier the submission carried.
    pub command_id: u16,
    /// Phase tag the controller set.
    pub phase: bool,
    /// Raw 16-bit status word (phase tag in bit 0, status field above it).
    pub status: u16,
}

impl AdminCompletion {
    /// Status field with the phase bit removed (`0` means success).
    #[must_use]
    pub const fn status_code(&self) -> u16 {
        (self.status >> NVME_CQE_STATUS_SHIFT) & NVME_CQE_STATUS_MASK
    }

    /// Whether the controller reported success (status field zero).
    #[must_use]
    pub const fn succeeded(&self) -> bool {
        self.status_code() == 0
    }
}

/// Phase-tracking admin completion-queue consumer.
///
/// The first pass expects phase `1`; [`Self::take`] flips the phase every time
/// the head wraps, so an entry left over from the previous pass is never
/// accepted as a fresh completion (REVIEW #1071 risk 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdminCompletionQueue {
    head: u16,
    depth: u16,
    phase: bool,
}

impl AdminCompletionQueue {
    /// New consumer for a `depth`-entry completion queue (phase starts at `1`).
    pub fn new(depth: u16) -> Result<Self, NvmeError> {
        if depth == 0 {
            return Err(NvmeError::BadQueueDepth);
        }
        Ok(Self {
            head: 0,
            depth,
            phase: true,
        })
    }

    /// Next entry index the consumer will read.
    #[must_use]
    pub const fn head(&self) -> u16 {
        self.head
    }

    /// Current expected phase tag (`true` on the first pass).
    #[must_use]
    pub const fn phase(&self) -> bool {
        self.phase
    }

    /// Parse the CQE at the head if it belongs to the current pass.
    ///
    /// `Ok(None)` means the entry still carries the previous phase (not yet
    /// produced); a short buffer is [`NvmeError::CompletionMalformed`].
    pub fn take(&mut self, cqe: &[u8]) -> Result<Option<AdminCompletion>, NvmeError> {
        let phase = cqe_phase(cqe).ok_or(NvmeError::CompletionMalformed)?;
        if phase != self.phase {
            return Ok(None);
        }
        let command_id = cqe_command_id(cqe).ok_or(NvmeError::CompletionMalformed)?;
        let status = cqe_status_word(cqe).ok_or(NvmeError::CompletionMalformed)?;
        self.head = (self.head + 1) % self.depth;
        if self.head == 0 {
            self.phase = !self.phase;
        }
        Ok(Some(AdminCompletion {
            command_id,
            phase,
            status,
        }))
    }
}

/// Parse the Identify Controller fixed fields from `buf`.
///
/// `mqes` is the already-decoded `CAP.MQES` (the register, not the identify
/// payload, owns it). Taking the decoded value (rather than a raw `cap`) keeps
/// this parser from becoming a second `CAP` consumer. A buffer shorter than
/// [`IDENTIFY_FIXED_LEN`] or SN/MN bytes outside printable ASCII fail closed;
/// trailing NUL/space padding is accepted.
pub fn parse_identify_controller(mqes: u16, buf: &[u8]) -> Result<IdentifyController, NvmeError> {
    if buf.len() < IDENTIFY_FIXED_LEN {
        return Err(NvmeError::IdentifyTooShort);
    }
    let mut serial = [0u8; IDENTIFY_SN_LEN];
    serial.copy_from_slice(&buf[IDENTIFY_SN_OFFSET..IDENTIFY_SN_OFFSET + IDENTIFY_SN_LEN]);
    let mut model = [0u8; IDENTIFY_MN_LEN];
    model.copy_from_slice(&buf[IDENTIFY_MN_OFFSET..IDENTIFY_MN_OFFSET + IDENTIFY_MN_LEN]);
    if !ascii_field(&serial) || !ascii_field(&model) {
        return Err(NvmeError::IdentifyMalformed);
    }
    Ok(IdentifyController {
        vid: u16::from_le_bytes([buf[IDENTIFY_VID_OFFSET], buf[IDENTIFY_VID_OFFSET + 1]]),
        ssvid: u16::from_le_bytes([buf[IDENTIFY_SSVID_OFFSET], buf[IDENTIFY_SSVID_OFFSET + 1]]),
        serial,
        model,
        mqes,
        mdts: buf[IDENTIFY_MDTS_OFFSET],
    })
}

/// Identify Namespace fixed fields used by the S13 slice 3 live proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdentifyNamespace {
    /// Namespace size in logical blocks (NSZE).
    pub nsze: u64,
    /// Namespace capacity in logical blocks (NCAP).
    pub ncap: u64,
    /// Number of LBA formats, zero-based (NLBAF).
    pub nlbaf: u8,
}

/// Parse the Identify Namespace fixed fields from `buf`.
///
/// A buffer shorter than [`IDENTIFY_NS_FIXED_LEN`] is
/// [`NvmeError::IdentifyTooShort`]. Unlike Identify Controller there is no
/// printable-ASCII field to validate, so any fixed-length payload parses.
pub fn parse_identify_namespace(buf: &[u8]) -> Result<IdentifyNamespace, NvmeError> {
    if buf.len() < IDENTIFY_NS_FIXED_LEN {
        return Err(NvmeError::IdentifyTooShort);
    }
    let mut nsze = [0u8; 8];
    nsze.copy_from_slice(&buf[IDENTIFY_NS_NSZE_OFFSET..IDENTIFY_NS_NSZE_OFFSET + 8]);
    let mut ncap = [0u8; 8];
    ncap.copy_from_slice(&buf[IDENTIFY_NS_NCAP_OFFSET..IDENTIFY_NS_NCAP_OFFSET + 8]);
    Ok(IdentifyNamespace {
        nsze: u64::from_le_bytes(nsze),
        ncap: u64::from_le_bytes(ncap),
        nlbaf: buf[IDENTIFY_NS_NLBAF_OFFSET],
    })
}

/// Submit one Identify Controller admin command and return the parsed payload.
///
/// This is the command half of live admin bring-up: the controller must already
/// be enabled with `ASQ`/`ACQ` pointing at `asq`/`acq` (for example via
/// [`bring_up_admin`]). It performs exactly one submission:
///
/// 1. Zero the full ASQ/ACQ frames and the [`NVME_IDENTIFY_LEN`] payload buffer.
/// 2. Write an [`identify_controller_sqe`] for `cid`/`prp1` into slot 0 of the
///    ASQ, then ring the SQ tail doorbell.
/// 3. Poll the ACQ head for a phase-matching completion with command id `cid`.
/// 4. Parse the identify payload with `mqes` from the controller's `CAP`.
///
/// `asq`, `acq` and `identify` must be identity-mapped physical buffers the
/// controller can DMA to: `identify`'s address is handed to the device as
/// `PRP1`, so it is used as a physical address. Because PRP1 is a page address,
/// `identify` must also be 4 KiB aligned. The caller owns bringing the
/// controller up and keeping the frames alive until this returns. Slice 2 must
/// mint the identify buffer through [`IdentityWindow`] and assert
/// `window.base() == identify.as_ptr() as u64` (VA == PA) before calling; this
/// engine trusts that precondition rather than re-deriving it (REVIEW #1164 F2).
///
/// # Single-shot
///
/// This engine submits exactly one command into **SQ slot 0** and consumes
/// **CQ slot 0** through a fresh [`AdminCompletionQueue`] (head 0, phase 1). It
/// deliberately does **not** advance the admin CQ head doorbell, and it carries
/// no SQ-tail/CQ-head state across calls, so it is only valid for the first
/// command after [`bring_up_admin`]. A second submission on the same live
/// controller would stall: the controller's SQ tail is already at slot 1 while
/// this engine rewrites slot 0, and the controller writes its completion to slot
/// 1 while the fresh consumer still reads slot 0 (`CompletionTimeout`). Making
/// it reusable (persist the SQ tail and CQ consumer, ring `CQ0HDBL` scaled by
/// `CAP.DSTRD`) is slice 3 (Identify Namespace) work (REVIEW #1164 F1).
///
/// Fails closed: a short payload buffer is [`NvmeError::IdentifyBufferTooSmall`],
/// an unwritable doorbell is [`NvmeError::UnwritableRegisters`], no completion
/// within `max_polls` is [`NvmeError::CompletionTimeout`], and a non-zero
/// completion status is [`NvmeError::CompletionStatus`].
pub fn admin_identify_controller<M>(
    mmio: &mut M,
    buffers: AdminQueueBuffers<'_>,
    geometry: &AdminQueueGeometry,
    mqes: u16,
    cid: u16,
    max_polls: u32,
) -> Result<IdentifyController, NvmeError>
where
    M: Mmio + MmioWrite,
{
    let AdminQueueBuffers { asq, acq, identify } = buffers;
    if identify.len() < NVME_IDENTIFY_LEN {
        return Err(NvmeError::IdentifyBufferTooSmall);
    }
    zero_admin_queue_frames(asq, acq, geometry)?;
    for byte in identify[..NVME_IDENTIFY_LEN].iter_mut() {
        // SAFETY: `byte` is a valid, aligned, exclusive `&mut u8`; volatile
        // keeps the zeroing observable to the controller's DMA view.
        unsafe { core::ptr::write_volatile(byte, 0u8) };
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);

    let prp1 = identify.as_ptr() as u64;
    let sqe = identify_controller_sqe(cid, prp1);
    for (dst, src) in asq[..NVME_SQE_LEN].iter_mut().zip(sqe.iter()) {
        // SAFETY: `dst` is a valid, aligned, exclusive `&mut u8`; volatile so
        // the SQE bytes are visible before the doorbell below.
        unsafe { core::ptr::write_volatile(dst, *src) };
    }
    ring_admin_sq(mmio, 1, geometry.depth)?;

    let mut cq = AdminCompletionQueue::new(geometry.depth)?;
    let mut polls = 0u32;
    loop {
        if let Some(done) = cq.take(&acq[..NVME_CQE_LEN])? {
            if done.command_id != cid {
                return Err(NvmeError::CompletionMalformed);
            }
            if !done.succeeded() {
                return Err(NvmeError::CompletionStatus);
            }
            break;
        }
        if polls >= max_polls {
            return Err(NvmeError::CompletionTimeout);
        }
        polls = polls.saturating_add(1);
        core::hint::spin_loop();
    }
    parse_identify_controller(mqes, identify)
}

/// Caller-owned DMA buffers for one admin command.
///
/// All three must be identity-mapped physical memory the controller can DMA
/// to: the identify buffer's address is handed to the device as `PRP1`, so it
/// is used as a physical address. The caller keeps the frames alive until
/// [`admin_identify_controller`] returns.
pub struct AdminQueueBuffers<'a> {
    /// Admin submission-queue frame (at least `geometry.sq_bytes`).
    pub asq: &'a mut [u8],
    /// Admin completion-queue frame (at least `geometry.cq_bytes`).
    pub acq: &'a mut [u8],
    /// Identify Controller payload target (at least [`NVME_IDENTIFY_LEN`]).
    pub identify: &'a mut [u8],
}

/// Reusable admin submission/completion queue (S13 slice 3).
///
/// Unlike [`admin_identify_controller`], which is deliberately single-shot and
/// rewrites slot 0, this type persists the queue frames **and** the moving state
/// a live controller needs across commands:
///
/// * the next admin submission slot (`SQ tail`), advanced one entry per command;
/// * the completion consumer (`head` + expected `phase`), advanced one entry per
///   consumed completion;
/// * the `CQ0HDBL` offset derived from `CAP.DSTRD`, rung with the new head after
///   every completion so the controller may reuse that slot.
///
/// The ASQ/ACQ frames are borrowed for the queue's lifetime, so they cannot be
/// freed while the controller still has their physical addresses programmed as
/// `ASQ`/`ACQ`. The caller creates the queue only after [`bring_up_admin`]
/// succeeded and must keep it alive until the controller is disabled.
pub struct AdminQueue<'a> {
    asq: &'a mut [u8],
    acq: &'a mut [u8],
    depth: u16,
    sq_entry_len: usize,
    cq_entry_len: usize,
    sq_tail: u16,
    cq: AdminCompletionQueue,
    cq_head_doorbell: u32,
    poisoned: bool,
}

impl<'a> AdminQueue<'a> {
    /// Bind a queue to its identity-mapped frames and controller geometry.
    ///
    /// `caps` supplies [`ControllerCapabilities::admin_cq_head_doorbell`] so the
    /// completion head doorbell is scaled by the controller's real `CAP.DSTRD`.
    /// A frame shorter than the geometry is [`NvmeError::QueueFrameTooSmall`];
    /// a zero depth is [`NvmeError::BadQueueDepth`].
    pub fn new(
        asq: &'a mut [u8],
        acq: &'a mut [u8],
        geometry: &AdminQueueGeometry,
        caps: &ControllerCapabilities,
    ) -> Result<Self, NvmeError> {
        if asq.len() < geometry.sq_bytes || acq.len() < geometry.cq_bytes {
            return Err(NvmeError::QueueFrameTooSmall);
        }
        Ok(Self {
            asq,
            acq,
            depth: geometry.depth,
            sq_entry_len: geometry.sq_entry_len,
            cq_entry_len: geometry.cq_entry_len,
            sq_tail: 0,
            cq: AdminCompletionQueue::new(geometry.depth)?,
            cq_head_doorbell: caps.admin_cq_head_doorbell(),
            poisoned: false,
        })
    }

    /// Next admin submission slot that [`Self::submit`] will write.
    #[must_use]
    pub const fn next_slot(&self) -> u16 {
        self.sq_tail
    }

    /// Current completion consumer head.
    #[must_use]
    pub const fn completion_head(&self) -> u16 {
        self.cq.head()
    }

    /// Whether a previous [`Self::submit`] poisoned this queue.
    ///
    /// A poisoned queue rejects every further submission with
    /// [`NvmeError::QueuePoisoned`]; recovery is a full controller
    /// re-bring-up (disable, re-zero the frames, new [`AdminQueue`]).
    #[must_use]
    pub const fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// Submit one admin command and wait for its completion.
    ///
    /// `sqe` is a full 64-byte submission entry (for example from
    /// [`identify_controller_sqe`] or [`identify_namespace_sqe`]) and `cid` is
    /// the command id the completion must echo. The SQE is written to the
    /// current SQ tail slot, the tail doorbell is rung with the advanced tail,
    /// and the completion consumer polls its current head until the expected
    /// phase arrives. Every consumed completion advances `CQ0HDBL` (scaled by
    /// `CAP.DSTRD`); the controller may then reuse the slot for the next
    /// command.
    ///
    /// # Poisoning
    ///
    /// The local tail only advances after the tail doorbell is accepted, so a
    /// failed *ring* ([`NvmeError::UnwritableRegisters`]) leaves the queue
    /// reusable at the same slot. But once the tail is rung the command is in
    /// flight, and a later failure can leave an unconsumed or late completion
    /// in the CQ. A timeout, a short/malformed completion, a failed CQ-head
    /// doorbell, or a mismatched command id therefore **poisons** the queue:
    /// every later [`Self::submit`] returns [`NvmeError::QueuePoisoned`] rather
    /// than advance the tail past a completion it cannot account for. Only a
    /// coherently consumed completion — success or a non-zero
    /// [`NvmeError::CompletionStatus`] — leaves the queue reusable. Recovering
    /// from a poisoned queue requires a full controller re-bring-up.
    ///
    /// Fails closed: a short frame is [`NvmeError::QueueFrameTooSmall`], an
    /// unwritable doorbell is [`NvmeError::UnwritableRegisters`], no matching
    /// completion within `max_polls` is [`NvmeError::CompletionTimeout`], a
    /// completion with a different command id is
    /// [`NvmeError::CompletionMalformed`], a non-zero completion status is
    /// [`NvmeError::CompletionStatus`], and a poisoned queue is
    /// [`NvmeError::QueuePoisoned`].
    pub fn submit<M>(
        &mut self,
        mmio: &mut M,
        sqe: &[u8; NVME_SQE_LEN],
        cid: u16,
        max_polls: u32,
    ) -> Result<AdminCompletion, NvmeError>
    where
        M: Mmio + MmioWrite,
    {
        if self.poisoned {
            return Err(NvmeError::QueuePoisoned);
        }
        let slot = usize::from(self.sq_tail) * self.sq_entry_len;
        let end = slot + NVME_SQE_LEN;
        if end > self.asq.len() {
            return Err(NvmeError::QueueFrameTooSmall);
        }
        for (dst, src) in self.asq[slot..end].iter_mut().zip(sqe.iter()) {
            // SAFETY: `dst` is a valid, aligned, exclusive `&mut u8`; volatile so
            // the SQE bytes are visible before the tail doorbell below.
            unsafe { core::ptr::write_volatile(dst, *src) };
        }
        let next_tail = (self.sq_tail + 1) % self.depth;
        ring_admin_sq(mmio, next_tail, self.depth)?;
        self.sq_tail = next_tail;

        // The command is now in flight. Every error below except a coherently
        // consumed non-zero status leaves a completion this queue cannot account
        // for, so poison rather than corrupt the SQ-tail/CQ-head/phase state.
        match self.poll_completion(mmio, cid, max_polls) {
            Ok(done) => Ok(done),
            Err(NvmeError::CompletionStatus) => Err(NvmeError::CompletionStatus),
            Err(err) => {
                self.poisoned = true;
                Err(err)
            }
        }
    }

    /// Poll the completion queue for the entry that ends the in-flight command.
    ///
    /// Split out so [`Self::submit`] can poison the queue on any error returned
    /// here (all of which follow a successful tail ring).
    fn poll_completion<M>(
        &mut self,
        mmio: &mut M,
        cid: u16,
        max_polls: u32,
    ) -> Result<AdminCompletion, NvmeError>
    where
        M: Mmio + MmioWrite,
    {
        let mut polls = 0u32;
        loop {
            let head = usize::from(self.cq.head()) * self.cq_entry_len;
            let end = head + NVME_CQE_LEN;
            if end > self.acq.len() {
                return Err(NvmeError::QueueFrameTooSmall);
            }
            if let Some(done) = self.cq.take(&self.acq[head..end])? {
                ring_cq_head(mmio, self.cq.head(), self.depth, self.cq_head_doorbell)?;
                if done.command_id != cid {
                    return Err(NvmeError::CompletionMalformed);
                }
                if !done.succeeded() {
                    return Err(NvmeError::CompletionStatus);
                }
                return Ok(done);
            }
            if polls >= max_polls {
                return Err(NvmeError::CompletionTimeout);
            }
            polls = polls.saturating_add(1);
            core::hint::spin_loop();
        }
    }
}

/// Reusable I/O submission/completion queue (S13 slice 5).
///
/// The I/O counterpart of [`AdminQueue`]: it binds the identity-mapped SQ/CQ
/// frames of an already-created I/O queue (Create I/O CQ/SQ are admin commands
/// submitted on [`AdminQueue`]) and persists the moving tail/head/phase state
/// across commands. [`Self::new`] refuses frames shorter than the validated
/// [`IoQueueGeometry`], so a `PC=1` Create I/O command can never point the
/// controller at a frame it would DMA past (REVIEW #1196). The frames are
/// borrowed for the queue's lifetime and must outlive the controller's use of
/// them.
pub struct IoQueue<'a> {
    sq: &'a mut [u8],
    cq: &'a mut [u8],
    geometry: IoQueueGeometry,
    qid: IoQueueId,
    sq_tail: u16,
    completion: AdminCompletionQueue,
    sq_doorbell: u32,
    cq_doorbell: u32,
    poisoned: bool,
}

impl<'a> IoQueue<'a> {
    /// Bind an I/O queue to its identity-mapped frames and controller geometry.
    ///
    /// `caps` supplies the real `CAP.DSTRD`-scaled doorbell offsets for `qid`.
    /// Frames shorter than `geometry` are [`NvmeError::QueueFrameTooSmall`].
    pub fn new(
        sq: &'a mut [u8],
        cq: &'a mut [u8],
        geometry: IoQueueGeometry,
        caps: &ControllerCapabilities,
        qid: IoQueueId,
    ) -> Result<Self, NvmeError> {
        if !geometry.fits(sq, cq) {
            return Err(NvmeError::QueueFrameTooSmall);
        }
        Ok(Self {
            sq_tail: 0,
            completion: AdminCompletionQueue::new(geometry.depth)?,
            sq_doorbell: caps.io_sq_tail_doorbell(qid),
            cq_doorbell: caps.io_cq_head_doorbell(qid),
            geometry,
            qid,
            sq,
            cq,
            poisoned: false,
        })
    }

    /// The queue id this queue was bound to.
    #[must_use]
    pub const fn qid(&self) -> IoQueueId {
        self.qid
    }

    /// Submit one I/O command and wait for its completion.
    ///
    /// The SQE is written to the current SQ tail slot, the tail doorbell is
    /// rung, and the CQ head is polled until the entry with `cid` and the
    /// expected phase arrives. On a coherent completion (success or a non-zero
    /// status) the CQ head doorbell is rung and the completion returned. Any
    /// other error after the tail ring leaves an unaccounted completion, so the
    /// queue is marked unusable and every later submit returns
    /// [`NvmeError::QueuePoisoned`] — the same recovery contract as
    /// [`AdminQueue::submit`].
    pub fn submit<M>(
        &mut self,
        mmio: &mut M,
        sqe: &[u8; NVME_SQE_LEN],
        cid: u16,
        max_polls: u32,
    ) -> Result<AdminCompletion, NvmeError>
    where
        M: Mmio + MmioWrite,
    {
        if self.geometry.depth == 0 {
            return Err(NvmeError::BadQueueDepth);
        }
        if self.poisoned {
            return Err(NvmeError::QueuePoisoned);
        }
        let slot = usize::from(self.sq_tail) * self.geometry.sq_entry_len;
        let end = slot + NVME_SQE_LEN;
        if end > self.sq.len() {
            return Err(NvmeError::QueueFrameTooSmall);
        }
        for (dst, src) in self.sq[slot..end].iter_mut().zip(sqe.iter()) {
            // SAFETY: `dst` is a valid, aligned, exclusive `&mut u8`; volatile so
            // the SQE bytes are visible before the tail doorbell below.
            unsafe { core::ptr::write_volatile(dst, *src) };
        }
        let next_tail = (self.sq_tail + 1) % self.geometry.depth;
        ring_sq_tail(mmio, next_tail, self.geometry.depth, self.sq_doorbell)?;
        self.sq_tail = next_tail;

        // The command is now in flight. Every error below except a coherently
        // consumed non-zero status leaves a completion this queue cannot account
        // for, so poison rather than corrupt the SQ-tail/CQ-head/phase state.
        match self.poll_completion(mmio, cid, max_polls) {
            Ok(done) => Ok(done),
            Err(NvmeError::CompletionStatus) => Err(NvmeError::CompletionStatus),
            Err(err) => {
                self.poisoned = true;
                Err(err)
            }
        }
    }

    /// Poll the completion queue for the entry that ends the in-flight command.
    fn poll_completion<M>(
        &mut self,
        mmio: &mut M,
        cid: u16,
        max_polls: u32,
    ) -> Result<AdminCompletion, NvmeError>
    where
        M: Mmio + MmioWrite,
    {
        let mut polls = 0u32;
        loop {
            let head = usize::from(self.completion.head()) * self.geometry.cq_entry_len;
            let end = head + NVME_CQE_LEN;
            if end > self.cq.len() {
                return Err(NvmeError::QueueFrameTooSmall);
            }
            if let Some(done) = self.completion.take(&self.cq[head..end])? {
                ring_cq_head(
                    mmio,
                    self.completion.head(),
                    self.geometry.depth,
                    self.cq_doorbell,
                )?;
                if done.command_id != cid {
                    return Err(NvmeError::CompletionMalformed);
                }
                if !done.succeeded() {
                    return Err(NvmeError::CompletionStatus);
                }
                return Ok(done);
            }
            if polls >= max_polls {
                return Err(NvmeError::CompletionTimeout);
            }
            polls = polls.saturating_add(1);
            core::hint::spin_loop();
        }
    }
}

/// Result of a timed burst of I/O submissions (S13 slice 6).
///
/// `elapsed` is in whatever monotonic ticks the caller's `clock` returns
/// (`rdtsc` in the guest, a counter on the host), so this is a harness
/// measurement, not a device-peak claim. It mirrors the block layer's
/// [`crate::block::BenchResult`] shape narrowly: only whole-run throughput is
/// needed to prove the live queue sustains repeated commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoBench {
    /// Commands submitted and completed.
    pub iterations: u64,
    /// Bytes transferred across the run.
    pub bytes: u64,
    /// Clock ticks elapsed across the whole run.
    pub elapsed: u64,
}

impl IoBench {
    /// Throughput scaled by 1000 (`bytes * 1000 / elapsed`), or `0` when
    /// `elapsed == 0`. Scaling keeps a sub-byte-per-tick result visible instead
    /// of truncating to zero; a zero-tick run is undefined rather than
    /// fabricated.
    #[must_use]
    pub fn rate_per_1000_ticks(&self) -> u64 {
        (u128::from(self.bytes) * 1000)
            .checked_div(u128::from(self.elapsed))
            .unwrap_or(0) as u64
    }
}

/// Time `iterations` sequential I/O submissions and reduce them to an
/// [`IoBench`].
///
/// `submit` performs exactly one command and returns its fail-closed result; it
/// is called `iterations` times and the first error aborts the run (harness
/// integrity over a partial measurement). `clock` is any monotonic tick source
/// (`rdtsc` in the guest, a counter on the host). `bytes_per_command` is the
/// payload of one command (for one 512-byte block, `512`).
///
/// This is deliberately decoupled from [`IoQueue`] so the arithmetic and the
/// abort-on-error contract are host-testable without a controller. The live
/// caller builds the SQEs (`read_sqe`/`write_sqe`) and supplies its queue.
pub fn measure_io_submits<F, C>(
    iterations: u32,
    bytes_per_command: u64,
    mut submit: F,
    mut clock: C,
) -> Result<IoBench, NvmeError>
where
    F: FnMut(u32) -> Result<(), NvmeError>,
    C: FnMut() -> u64,
{
    let start = clock();
    let mut i = 0u32;
    while i < iterations {
        submit(i)?;
        i += 1;
    }
    let elapsed = clock().saturating_sub(start);
    let iterations = u64::from(iterations);
    Ok(IoBench {
        iterations,
        bytes: iterations.saturating_mul(bytes_per_command),
        elapsed,
    })
}

/// Full discovery: locate the controller, read capability geometry exactly
/// once, read status registers, parse identity.
///
/// `CAP` is read once by [`read_controller_cap`]; [`read_registers`] never
/// touches it, so MQES and the doorbell stride always come from the same `CAP`
/// value (REVIEW #1088).
pub fn discover<E: Ecam, M: Mmio>(
    ecam: &E,
    mmio: &M,
    identify: &[u8],
) -> Result<NvmeDiscovery, NvmeError> {
    if E::SOURCE != M::SOURCE {
        return Err(NvmeError::MixedSource);
    }
    let source = E::SOURCE;
    let function = find_nvme(ecam)?;
    let caps = read_controller_cap(mmio)?;
    let registers = read_registers(mmio)?;
    let identify = parse_identify_controller(caps.mqes, identify)?;
    Ok(NvmeDiscovery {
        source,
        function,
        registers,
        identify,
    })
}

/// Trim trailing NUL/space padding from an Identify string field.
fn trim_ascii(field: &[u8]) -> &str {
    let mut end = field.len();
    while end > 0 && (field[end - 1] == 0 || field[end - 1] == b' ') {
        end -= 1;
    }
    core::str::from_utf8(&field[..end]).unwrap_or("")
}

fn ascii_field(field: &[u8]) -> bool {
    let mut end = field.len();
    while end > 0 && (field[end - 1] == 0 || field[end - 1] == b' ') {
        end -= 1;
    }
    field[..end].iter().all(|&b| (0x20..=0x7E).contains(&b))
}

/// Provenance of a discovery result, pinned into the emitted line so a green
/// `NVME ok=1` can never be misread as "real hardware shipped" (board #76).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NvmeSource {
    /// Compiled fixture ECAM/register/Identify shims (S13 slice1 host proof).
    Fixture,
    /// Real PCIe ECAM window + controller enable + admin Identify (S13 slice2).
    Hardware,
}

impl NvmeSource {
    const fn token(self) -> &'static str {
        match self {
            NvmeSource::Fixture => "fixture",
            NvmeSource::Hardware => "hw",
        }
    }
}

/// Emit `NVME ok=<0|1> ...` for a discovery attempt (S13 guest proof).
///
/// On success the line carries its provenance (`src=fixture` vs `src=hw`) plus
/// every parsed field so a gate can pin them: `NVME ok=1 src=<..> bdf=<raw>
/// vs=0x<..> cc=0x<..> csts=0x<..> vid=0x<..> ssvid=0x<..> mqes=<n> mdts=<n>
/// sn=<ascii> mn=<ascii>`. On any fail-closed error it emits `NVME ok=0` (the
/// specific error is available to the caller, not printed, so the line stays a
/// stable gate shape).
pub fn write_nvme_line<E>(
    result: Result<NvmeDiscovery, NvmeError>,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    let Ok(discovery) = result else {
        return write_str(emit, "NVME ok=0\n");
    };
    write_str(emit, "NVME ok=1 src=")?;
    write_str(emit, discovery.source.token())?;
    write_str(emit, " bdf=")?;
    write_u64_dec(emit, u64::from(discovery.function.bdf.raw()))?;
    write_str(emit, " vs=")?;
    write_u64_hex(emit, u64::from(discovery.registers.version))?;
    write_str(emit, " cc=")?;
    write_u64_hex(emit, u64::from(discovery.registers.cc))?;
    write_str(emit, " csts=")?;
    write_u64_hex(emit, u64::from(discovery.registers.csts))?;
    write_str(emit, " vid=")?;
    write_u64_hex(emit, u64::from(discovery.identify.vid))?;
    write_str(emit, " ssvid=")?;
    write_u64_hex(emit, u64::from(discovery.identify.ssvid))?;
    write_str(emit, " mqes=")?;
    write_u64_dec(emit, u64::from(discovery.identify.mqes))?;
    write_str(emit, " mdts=")?;
    write_u64_dec(emit, u64::from(discovery.identify.mdts))?;
    write_str(emit, " sn=")?;
    write_str(emit, discovery.identify.serial_str())?;
    write_str(emit, " mn=")?;
    write_str(emit, discovery.identify.model_str())?;
    write_str(emit, "\n")
}

/// Emit `MCFG ok=<0|1> ...` for an ACPI `MCFG` walk (S13 #76(b) guest proof).
///
/// On success the line carries the selected ECAM window so the QEMU gate can
/// prove the kernel read the firmware tables: `MCFG ok=1 base=0x... seg=0
/// bus=<start>-<end>`. `seg` is always 0 because [`parse_mcfg`] rejects any
/// other PCI segment group. On a fail-closed walk error it emits
/// `MCFG ok=0 reason=<token>` using [`AcpiError::reason_token`], so the gate can
/// distinguish `nomcfg` (no table, e.g. i440fx) from `unreadable` (a real
/// mapping/witness bug) or a checksum/signature rejection without re-adding
/// temporary debug. The `ok=1` shape is unchanged.
pub fn write_mcfg_line<E>(
    result: Result<EcamWindow, AcpiError>,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    let window = match result {
        Ok(window) => window,
        Err(err) => {
            write_str(emit, "MCFG ok=0 reason=")?;
            write_str(emit, err.reason_token())?;
            return write_str(emit, "\n");
        }
    };
    write_str(emit, "MCFG ok=1 base=")?;
    write_u64_hex(emit, window.base)?;
    write_str(emit, " seg=0 bus=")?;
    write_u64_dec(emit, u64::from(window.bus_start))?;
    write_str(emit, "-")?;
    write_u64_dec(emit, u64::from(window.bus_end))?;
    write_str(emit, "\n")
}

/// Build a zeroed 4096-byte Identify Controller buffer with the fixed fields
/// filled in (host tests and the guest proof share one fixture).
#[must_use]
pub const fn identify_fixture(
    vid: u16,
    ssvid: u16,
    serial: &[u8],
    model: &[u8],
    mdts: u8,
) -> [u8; 4096] {
    let mut buf = [0u8; 4096];
    buf[IDENTIFY_VID_OFFSET] = vid as u8;
    buf[IDENTIFY_VID_OFFSET + 1] = (vid >> 8) as u8;
    buf[IDENTIFY_SSVID_OFFSET] = ssvid as u8;
    buf[IDENTIFY_SSVID_OFFSET + 1] = (ssvid >> 8) as u8;
    let mut i = 0;
    while i < serial.len() && i < IDENTIFY_SN_LEN {
        buf[IDENTIFY_SN_OFFSET + i] = serial[i];
        i += 1;
    }
    i = 0;
    while i < model.len() && i < IDENTIFY_MN_LEN {
        buf[IDENTIFY_MN_OFFSET + i] = model[i];
        i += 1;
    }
    buf[IDENTIFY_MDTS_OFFSET] = mdts;
    buf
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page_table::PageTable;

    const TEST_BDF: Bdf = Bdf::new(0, 3, 0);
    const TEST_SN: &[u8; 20] = b"BASEOFAKE12345678901";
    const TEST_MN: &[u8; 40] = b"BASEO-NVME-FAKE-CONTROLLER-0123456789XYZ";

    fn good_ecam() -> ConfigShim<8> {
        let mut config = [0u32; 8];
        config[0] = 0x0010_1B36;
        config[PCI_CLASS_OFFSET as usize / 4] = 0x0108_0200;
        config[PCI_BAR0_OFFSET as usize / 4] = 0xFE00_0004;
        ConfigShim::new(TEST_BDF, config)
    }

    fn good_regs() -> RegisterShim {
        RegisterShim::new(0x03FF, 0x0001_0300, 0x0046_0000, 0x1)
    }

    fn good_identify() -> [u8; 4096] {
        identify_fixture(0x1B36, 0x1B36, TEST_SN, TEST_MN, 5)
    }

    #[test]
    fn bdf_raw_packs_bus_device_function() {
        assert_eq!(TEST_BDF.raw(), 24);
        assert_eq!(Bdf::new(0xFF, 31, 7).raw(), 0xFFFF);
    }

    #[test]
    fn pci_vendor_id_masks_device_bits() {
        // REVIEW #1159 F1: the offset-0 dword is vendor | device << 16, so a
        // q35 host bridge read of 0x29c0_8086 must yield vendor 0x8086.
        assert_eq!(pci_vendor_id(0x29C0_8086), 0x8086);
        assert_eq!(pci_vendor_id(0x8086), 0x8086);
        assert_eq!(pci_vendor_id(0xFFFF_FFFF), PCI_NO_VENDOR);
        assert_eq!(pci_vendor_id(0x0000_0000), 0);
    }

    #[test]
    fn find_nvme_locates_matching_class_code() {
        let found = find_nvme(&good_ecam()).unwrap();
        assert_eq!(found.bdf, TEST_BDF);
        assert_eq!(found.bar0, 0xFE00_0000);
    }

    #[test]
    fn find_nvme_scans_past_non_nvme_functions() {
        let mut config = *good_ecam().config();
        config[PCI_CLASS_OFFSET as usize / 4] = 0x0106_0200;
        let non_nvme = ConfigShim::new(Bdf::new(2, 1, 0), config);
        assert_eq!(find_nvme(&non_nvme), Err(NvmeError::NoController));
    }

    #[test]
    fn find_nvme_rejects_absent_function_without_guessing() {
        let mut config = [0u32; 8];
        config[PCI_VENDOR_OFFSET as usize / 4] = 0xFFFF_FFFF;
        let absent = ConfigShim::new(TEST_BDF, config);
        assert_eq!(find_nvme(&absent), Err(NvmeError::NoController));
    }

    #[test]
    fn find_nvme_rejects_zero_bar() {
        let mut config = *good_ecam().config();
        config[PCI_BAR0_OFFSET as usize / 4] = 0;
        let ecam = ConfigShim::new(TEST_BDF, config);
        assert_eq!(find_nvme(&ecam), Err(NvmeError::BadBar));
    }

    #[test]
    fn find_nvme_rejects_io_space_bar() {
        let mut config = *good_ecam().config();
        config[PCI_BAR0_OFFSET as usize / 4] = 0x0000_E001;
        let ecam = ConfigShim::new(TEST_BDF, config);
        assert_eq!(find_nvme(&ecam), Err(NvmeError::BadBar));
    }

    #[test]
    fn find_nvme_handles_32bit_memory_bar() {
        let mut config = *good_ecam().config();
        config[PCI_BAR0_OFFSET as usize / 4] = 0xE000_0000;
        let ecam = ConfigShim::new(TEST_BDF, config);
        assert_eq!(find_nvme(&ecam).unwrap().bar0, 0xE000_0000);
    }

    #[test]
    fn find_nvme_rejects_reserved_bar_type() {
        let mut config = *good_ecam().config();
        config[PCI_BAR0_OFFSET as usize / 4] = 0xFE00_0002;
        let ecam = ConfigShim::new(TEST_BDF, config);
        assert_eq!(find_nvme(&ecam), Err(NvmeError::BadBar));
    }

    #[test]
    fn find_nvme_requires_high_dword_for_64bit_bar() {
        let mut config = [0u32; 5];
        config[0] = 0x0010_1B36;
        config[PCI_CLASS_OFFSET as usize / 4] = 0x0108_0200;
        config[PCI_BAR0_OFFSET as usize / 4] = 0xFE00_0004;
        let ecam = ConfigShim::new(TEST_BDF, config);
        assert_eq!(find_nvme(&ecam), Err(NvmeError::EcamUnreadable));
    }

    #[test]
    fn read_registers_reports_version_cc_csts() {
        let regs = read_registers(&good_regs()).unwrap();
        assert_eq!(regs.version, 0x0001_0300);
        assert_eq!(regs.cc, 0x0046_0000);
        assert_eq!(regs.csts, 0x1);
    }

    #[test]
    fn read_registers_never_reads_cap() {
        // A CAP-only shim: if the status reader touched CAP it would observe a
        // read here, and it must instead fail closed on the missing status regs.
        let mmio = CapCounter::new(0x03FF);
        assert_eq!(read_registers(&mmio), Err(NvmeError::UnreadableRegisters));
        assert_eq!(mmio.reads.get(), 0, "status reader must not read CAP");
    }

    #[test]
    fn read_registers_fails_closed_on_missing_status() {
        struct Bare;
        impl provider_sealed::Sealed for Bare {}
        impl Mmio for Bare {
            const SOURCE: NvmeSource = NvmeSource::Fixture;

            fn read_u32(&self, _: u32) -> Option<u32> {
                None
            }
            fn read_u64(&self, _: u32) -> Option<u64> {
                None
            }
        }
        assert_eq!(read_registers(&Bare), Err(NvmeError::UnreadableRegisters));
    }

    #[test]
    fn parse_identify_extracts_fixed_fields() {
        let id = parse_identify_controller(0x03FF, &good_identify()).unwrap();
        assert_eq!(id.vid, 0x1B36);
        assert_eq!(id.ssvid, 0x1B36);
        assert_eq!(id.serial_str(), "BASEOFAKE12345678901");
        assert_eq!(id.model_str(), "BASEO-NVME-FAKE-CONTROLLER-0123456789XYZ");
        assert_eq!(id.mqes, 1023);
        assert_eq!(id.mdts, 5);
    }

    #[test]
    fn parse_identify_trims_space_and_nul_padding() {
        let buf = identify_fixture(1, 2, b"SN", b"MN", 7);
        let id = parse_identify_controller(0, &buf).unwrap();
        assert_eq!(id.serial_str(), "SN");
        assert_eq!(id.model_str(), "MN");
    }

    #[test]
    fn parse_identify_rejects_short_buffer() {
        let buf = good_identify();
        assert_eq!(
            parse_identify_controller(0, &buf[..IDENTIFY_FIXED_LEN - 1]),
            Err(NvmeError::IdentifyTooShort)
        );
    }

    #[test]
    fn parse_identify_rejects_non_printable_ascii() {
        let mut buf = good_identify();
        buf[IDENTIFY_SN_OFFSET] = 0xFF;
        assert_eq!(
            parse_identify_controller(0, &buf),
            Err(NvmeError::IdentifyMalformed)
        );
    }

    #[test]
    fn discover_combines_enumeration_registers_and_identity() {
        let id = good_identify();
        let found = discover(&good_ecam(), &good_regs(), &id).unwrap();
        assert_eq!(found.function.bdf, TEST_BDF);
        assert_eq!(found.function.bar0, 0xFE00_0000);
        assert_eq!(found.registers.csts, 0x1);
        assert_eq!(found.identify.serial_str(), "BASEOFAKE12345678901");
    }

    #[test]
    fn discover_propagates_no_controller() {
        let empty = ConfigShim::new(TEST_BDF, [0u32; 8]);
        let id = good_identify();
        assert_eq!(
            discover(&empty, &good_regs(), &id),
            Err(NvmeError::NoController)
        );
    }

    #[test]
    fn discover_binds_source_from_providers() {
        let id = good_identify();
        let found = discover(&good_ecam(), &good_regs(), &id).unwrap();
        assert_eq!(found.source(), NvmeSource::Fixture);
    }

    #[test]
    fn discover_fails_closed_when_providers_disagree() {
        let base = 0xE000_0000u64;
        let hw_ecam = EcamWindowReader::new(
            EcamWindow::new(base, 0, 0xFF).unwrap(),
            HardwarePhys(FlatPhys {
                base,
                words: std::vec![0u32; 8],
            }),
        );
        let id = good_identify();
        assert_eq!(
            discover(&hw_ecam, &good_regs(), &id),
            Err(NvmeError::MixedSource)
        );
    }

    #[test]
    fn ecam_window_reader_source_follows_phys_backend() {
        assert_eq!(
            <EcamWindowReader<FlatPhys> as Ecam>::SOURCE,
            NvmeSource::Fixture
        );
        assert_eq!(
            <EcamWindowReader<HardwarePhys> as Ecam>::SOURCE,
            NvmeSource::Hardware
        );

        let base = 0xE000_0000u64;
        let dev_offset = (u64::from(TEST_BDF.device) << 15) as usize / 4;
        let mut words = std::vec![0u32; dev_offset + 8];
        words[dev_offset..dev_offset + 8].copy_from_slice(good_ecam().config());
        let reader = EcamWindowReader::new(
            EcamWindow::new(base, 0, 0xFF).unwrap(),
            FlatPhys { base, words },
        );
        let id = good_identify();
        assert_eq!(
            discover(&reader, &good_regs(), &id).unwrap().source(),
            NvmeSource::Fixture
        );
    }

    fn collect(
        source: NvmeSource,
        result: Result<NvmeDiscovery, NvmeError>,
    ) -> std::string::String {
        let result = result.map(|mut found| {
            found.source = source;
            found
        });
        let mut out = std::vec::Vec::new();
        write_nvme_line::<core::convert::Infallible>(result, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        std::string::String::from_utf8(out).unwrap()
    }

    #[test]
    fn write_nvme_line_pins_every_field() {
        let id = good_identify();
        let found = discover(&good_ecam(), &good_regs(), &id).unwrap();
        assert_eq!(
            collect(NvmeSource::Fixture, Ok(found)),
            "NVME ok=1 src=fixture bdf=24 vs=0x10300 cc=0x460000 csts=0x1 vid=0x1b36 \
             ssvid=0x1b36 mqes=1023 mdts=5 \
             sn=BASEOFAKE12345678901 mn=BASEO-NVME-FAKE-CONTROLLER-0123456789XYZ\n"
        );
    }

    #[test]
    fn write_nvme_line_pins_provenance_token() {
        let id = good_identify();
        let found = discover(&good_ecam(), &good_regs(), &id).unwrap();
        assert!(collect(NvmeSource::Fixture, Ok(found)).contains(" src=fixture "));
        assert!(collect(NvmeSource::Hardware, Ok(found)).contains(" src=hw "));
    }

    #[test]
    fn write_nvme_line_fails_closed_on_error() {
        assert_eq!(
            collect(NvmeSource::Fixture, Err(NvmeError::NoController)),
            "NVME ok=0\n"
        );
        assert_eq!(
            collect(NvmeSource::Hardware, Err(NvmeError::BadBar)),
            "NVME ok=0\n"
        );
    }

    fn collect_mcfg(result: Result<EcamWindow, AcpiError>) -> std::string::String {
        let mut out = std::vec::Vec::new();
        write_mcfg_line::<core::convert::Infallible>(result, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        std::string::String::from_utf8(out).unwrap()
    }

    #[test]
    fn write_mcfg_line_pins_selected_window() {
        assert_eq!(
            collect_mcfg(Ok(EcamWindow::new(0xE000_0000, 0, 0xFF).unwrap())),
            "MCFG ok=1 base=0xe0000000 seg=0 bus=0-255\n"
        );
        assert_eq!(
            collect_mcfg(Ok(EcamWindow::new(0x8000_0000, 2, 5).unwrap())),
            "MCFG ok=1 base=0x80000000 seg=0 bus=2-5\n"
        );
    }

    #[test]
    fn write_mcfg_line_fails_closed_with_reason() {
        assert_eq!(
            collect_mcfg(Err(AcpiError::NoMcfg)),
            "MCFG ok=0 reason=nomcfg\n"
        );
        assert_eq!(
            collect_mcfg(Err(AcpiError::Unreadable)),
            "MCFG ok=0 reason=unreadable\n"
        );
        assert_eq!(
            collect_mcfg(Err(AcpiError::RsdpSignature)),
            "MCFG ok=0 reason=rsdp-sig\n"
        );
        assert_eq!(
            collect_mcfg(Err(AcpiError::Mcfg(McfgError::BadWindow))),
            "MCFG ok=0 reason=mcfg-bad-window\n"
        );
    }

    #[test]
    fn acpi_error_reason_tokens_are_stable() {
        let cases = [
            (AcpiError::RsdpTooShort, "rsdp-too-short"),
            (AcpiError::RsdpSignature, "rsdp-sig"),
            (AcpiError::RsdpChecksum, "rsdp-csum"),
            (AcpiError::RsdpAddress, "rsdp-addr"),
            (AcpiError::RootTooShort, "root-too-short"),
            (AcpiError::RootTooLarge, "root-too-large"),
            (AcpiError::RootSignature, "root-sig"),
            (AcpiError::RootChecksum, "root-csum"),
            (AcpiError::Unreadable, "unreadable"),
            (AcpiError::NoMcfg, "nomcfg"),
            (AcpiError::McfgTooLarge, "mcfg-too-large"),
            (AcpiError::McfgChecksum, "mcfg-csum"),
            (AcpiError::Mcfg(McfgError::Missing), "mcfg-missing"),
            (AcpiError::Mcfg(McfgError::TooShort), "mcfg-too-short"),
            (AcpiError::Mcfg(McfgError::NoAllocation), "mcfg-no-alloc"),
            (AcpiError::Mcfg(McfgError::BadWindow), "mcfg-bad-window"),
        ];
        for (err, token) in cases {
            assert_eq!(err.reason_token(), token);
        }
    }

    fn mcfg_table(base: u64, bus_start: u8, bus_end: u8) -> std::vec::Vec<u8> {
        let mut t = std::vec![0u8; MCFG_HEADER_LEN + MCFG_ENTRY_LEN];
        t[0..4].copy_from_slice(MCFG_SIGNATURE);
        let len = t.len() as u32;
        t[MCFG_LENGTH_OFFSET..MCFG_LENGTH_OFFSET + 4].copy_from_slice(&len.to_le_bytes());
        let off = MCFG_HEADER_LEN;
        t[off..off + 8].copy_from_slice(&base.to_le_bytes());
        t[off + 10] = bus_start;
        t[off + 11] = bus_end;
        let sum = t.iter().fold(0u8, |a, &b| a.wrapping_add(b));
        t[9] = 0u8.wrapping_sub(sum);
        t
    }

    fn acpi_table(sig: &[u8; 4], body: &[u8]) -> std::vec::Vec<u8> {
        let len = ACPI_TABLE_HEADER_LEN + body.len();
        let mut t = std::vec![0u8; len];
        t[0..4].copy_from_slice(sig);
        t[ACPI_TABLE_LENGTH_OFFSET..ACPI_TABLE_LENGTH_OFFSET + 4]
            .copy_from_slice(&(len as u32).to_le_bytes());
        t[ACPI_TABLE_HEADER_LEN..].copy_from_slice(body);
        let sum = t.iter().fold(0u8, |a, &b| a.wrapping_add(b));
        t[9] = 0u8.wrapping_sub(sum);
        t
    }

    fn xsdt_with(entries: &[u64]) -> std::vec::Vec<u8> {
        let mut body = std::vec::Vec::new();
        for entry in entries {
            body.extend_from_slice(&entry.to_le_bytes());
        }
        acpi_table(XSDT_SIGNATURE, &body)
    }

    fn rsdp_rev2(xsdt: u64) -> std::vec::Vec<u8> {
        let mut r = std::vec![0u8; RSDP_V2_LEN];
        r[0..8].copy_from_slice(RSDP_SIGNATURE);
        r[RSDP_REVISION_OFFSET] = 2;
        r[RSDP_XSDT_ADDR_OFFSET..RSDP_XSDT_ADDR_OFFSET + 8].copy_from_slice(&xsdt.to_le_bytes());
        let sum = r[..RSDP_V1_LEN].iter().fold(0u8, |a, &b| a.wrapping_add(b));
        r[8] = 0u8.wrapping_sub(sum);
        let ext = r.iter().fold(0u8, |a, &b| a.wrapping_add(b));
        r[32] = 0u8.wrapping_sub(ext);
        r
    }

    fn rsdp_rev0(rsdt: u32) -> std::vec::Vec<u8> {
        let mut r = std::vec![0u8; RSDP_V1_LEN];
        r[0..8].copy_from_slice(RSDP_SIGNATURE);
        r[RSDP_RSDT_ADDR_OFFSET..RSDP_RSDT_ADDR_OFFSET + 4].copy_from_slice(&rsdt.to_le_bytes());
        let sum = r.iter().fold(0u8, |a, &b| a.wrapping_add(b));
        r[8] = 0u8.wrapping_sub(sum);
        r
    }

    fn memory_reader<'a>(
        tables: &'a [(u64, std::vec::Vec<u8>)],
    ) -> impl FnMut(u64, &mut [u8]) -> bool + 'a {
        move |addr, out| {
            for (base, data) in tables {
                let start = *base as usize;
                let at = addr as usize;
                if at >= start && at + out.len() <= start + data.len() {
                    out.copy_from_slice(&data[at - start..at - start + out.len()]);
                    return true;
                }
            }
            false
        }
    }

    #[test]
    fn acpi_checksum_accepts_only_zero_sum() {
        assert!(acpi_checksum_ok(&[]));
        assert!(acpi_checksum_ok(&[1, 2, 253]));
        assert!(!acpi_checksum_ok(&[1]));
    }

    #[test]
    fn parse_rsdp_validates_signature_length_and_checksum() {
        assert_eq!(parse_rsdp(&rsdp_rev2(0x4000)), Ok(0x4000));
        assert_eq!(parse_rsdp(&[]), Err(AcpiError::RsdpTooShort));
        let mut short = rsdp_rev2(0x4000);
        short.truncate(RSDP_V1_LEN);
        assert_eq!(parse_rsdp(&short), Err(AcpiError::RsdpTooShort));
        let mut sig = rsdp_rev2(0x4000);
        sig[0] = b'X';
        assert_eq!(parse_rsdp(&sig), Err(AcpiError::RsdpSignature));
        let mut sum = rsdp_rev2(0x4000);
        sum[9] ^= 0x01;
        assert_eq!(parse_rsdp(&sum), Err(AcpiError::RsdpChecksum));
        assert_eq!(parse_rsdp(&rsdp_rev2(0)), Err(AcpiError::RsdpAddress));
    }

    #[test]
    fn parse_rsdp_rev0_returns_rsdt_address() {
        assert_eq!(parse_rsdp(&rsdp_rev0(0x4000)), Ok(0x4000));
        assert_eq!(parse_rsdp(&rsdp_rev0(0)), Err(AcpiError::RsdpAddress));
    }

    #[test]
    fn find_mcfg_walks_rsdp_xsdt_to_window() {
        let mcfg = mcfg_table(0xE000_0000, 0, 0xFF);
        let tables = std::vec![(0x4000u64, xsdt_with(&[0x5000])), (0x5000u64, mcfg)];
        let win = find_mcfg(&rsdp_rev2(0x4000), memory_reader(&tables)).unwrap();
        assert_eq!(win.base, 0xE000_0000);
        assert_eq!(win.bus_start, 0);
        assert_eq!(win.bus_end, 0xFF);
    }

    #[test]
    fn find_mcfg_walks_rev0_rsdt() {
        let mcfg = mcfg_table(0xE000_0000, 0, 0xFF);
        let rsdt = acpi_table(RSDT_SIGNATURE, &0x5000u32.to_le_bytes());
        let tables = std::vec![(0x4000u64, rsdt), (0x5000u64, mcfg)];
        let win = find_mcfg(&rsdp_rev0(0x4000), memory_reader(&tables)).unwrap();
        assert_eq!(win.base, 0xE000_0000);
    }

    #[test]
    fn find_mcfg_skips_non_mcfg_tables() {
        let other = acpi_table(b"FACP", &[]);
        let mcfg = mcfg_table(0xE000_0000, 0, 0xFF);
        let tables = std::vec![
            (0x4000u64, xsdt_with(&[0x5000, 0x6000])),
            (0x5000u64, other),
            (0x6000u64, mcfg),
        ];
        assert!(find_mcfg(&rsdp_rev2(0x4000), memory_reader(&tables)).is_ok());
    }

    #[test]
    fn find_mcfg_fails_closed_on_missing_or_unreadable() {
        let empty = std::vec![(0x4000u64, xsdt_with(&[]))];
        assert_eq!(
            find_mcfg(&rsdp_rev2(0x4000), memory_reader(&empty)),
            Err(AcpiError::NoMcfg)
        );
        let none: std::vec::Vec<(u64, std::vec::Vec<u8>)> = std::vec::Vec::new();
        assert_eq!(
            find_mcfg(&rsdp_rev2(0x4000), memory_reader(&none)),
            Err(AcpiError::Unreadable)
        );
    }

    #[test]
    fn find_mcfg_rejects_wrong_root_signature() {
        let rsdt = acpi_table(RSDT_SIGNATURE, &[]);
        let tables = std::vec![(0x4000u64, rsdt)];
        assert_eq!(
            find_mcfg(&rsdp_rev2(0x4000), memory_reader(&tables)),
            Err(AcpiError::RootSignature)
        );
    }

    #[test]
    fn find_mcfg_rejects_corrupt_mcfg_checksum() {
        let mut mcfg = mcfg_table(0xE000_0000, 0, 0xFF);
        mcfg[MCFG_HEADER_LEN] ^= 0xFF;
        let tables = std::vec![(0x4000u64, xsdt_with(&[0x5000])), (0x5000u64, mcfg)];
        assert_eq!(
            find_mcfg(&rsdp_rev2(0x4000), memory_reader(&tables)),
            Err(AcpiError::McfgChecksum)
        );
    }

    #[test]
    fn find_mcfg_rejects_oversized_mcfg() {
        let mut oversized = std::vec![0u8; MAX_MCFG_TABLE_LEN + 1];
        oversized[0..4].copy_from_slice(MCFG_SIGNATURE);
        oversized[ACPI_TABLE_LENGTH_OFFSET..ACPI_TABLE_LENGTH_OFFSET + 4]
            .copy_from_slice(&((MAX_MCFG_TABLE_LEN + 1) as u32).to_le_bytes());
        let tables = std::vec![(0x4000u64, xsdt_with(&[0x5000])), (0x5000u64, oversized)];
        assert_eq!(
            find_mcfg(&rsdp_rev2(0x4000), memory_reader(&tables)),
            Err(AcpiError::McfgTooLarge)
        );
    }

    #[test]
    fn find_mcfg_scans_rsdt_entries_past_256() {
        let mcfg = mcfg_table(0xE000_0000, 0, 0xFF);
        let mut body = std::vec![0u8; 300 * 4];
        let last = 299 * 4;
        body[last..last + 4].copy_from_slice(&0x5000u32.to_le_bytes());
        let rsdt = acpi_table(RSDT_SIGNATURE, &body);
        let tables = std::vec![(0x4000u64, rsdt), (0x5000u64, mcfg)];
        let win = find_mcfg(&rsdp_rev0(0x4000), memory_reader(&tables)).unwrap();
        assert_eq!(win.base, 0xE000_0000);
    }

    #[test]
    fn find_mcfg_rejects_oversized_root() {
        let mut oversized = std::vec![0u8; MAX_ACPI_ROOT_TABLE_LEN + 1];
        oversized[0..4].copy_from_slice(XSDT_SIGNATURE);
        oversized[ACPI_TABLE_LENGTH_OFFSET..ACPI_TABLE_LENGTH_OFFSET + 4]
            .copy_from_slice(&((MAX_ACPI_ROOT_TABLE_LEN + 1) as u32).to_le_bytes());
        let tables = std::vec![(0x4000u64, oversized)];
        assert_eq!(
            find_mcfg(&rsdp_rev2(0x4000), memory_reader(&tables)),
            Err(AcpiError::RootTooLarge)
        );
    }

    #[test]
    fn find_mcfg_rejects_corrupt_root_checksum() {
        let mut rsdt = acpi_table(RSDT_SIGNATURE, &0x5000u32.to_le_bytes());
        rsdt[ACPI_TABLE_HEADER_LEN] ^= 0xFF;
        let tables = std::vec![(0x4000u64, rsdt)];
        assert_eq!(
            find_mcfg(&rsdp_rev0(0x4000), memory_reader(&tables)),
            Err(AcpiError::RootChecksum)
        );
    }

    #[test]
    fn find_mcfg_reports_unreadable_root_body() {
        let rsdt = acpi_table(RSDT_SIGNATURE, &0x5000u32.to_le_bytes());
        let header = rsdt[..ACPI_TABLE_HEADER_LEN].to_vec();
        let reader = move |addr: u64, out: &mut [u8]| {
            if addr == 0x4000 && out.len() == ACPI_TABLE_HEADER_LEN {
                out.copy_from_slice(&header);
                true
            } else {
                false
            }
        };
        assert_eq!(
            find_mcfg(&rsdp_rev0(0x4000), reader),
            Err(AcpiError::Unreadable)
        );
    }

    #[test]
    fn parse_mcfg_extracts_first_window() {
        let win = parse_mcfg(&mcfg_table(0xE000_0000, 0, 0xFF)).unwrap();
        assert_eq!(win.base, 0xE000_0000);
        assert_eq!(win.bus_start, 0);
        assert_eq!(win.bus_end, 0xFF);
        assert_eq!(win.bus_count(), 256);
        assert_eq!(win.size_bytes(), 256 * ECAM_BUS_STRIDE);
    }

    #[test]
    fn parse_mcfg_requires_signature_and_length() {
        assert_eq!(parse_mcfg(&[]), Err(McfgError::TooShort));
        let mut t = mcfg_table(0xE000_0000, 0, 0);
        t[0] = b'X';
        assert_eq!(parse_mcfg(&t), Err(McfgError::Missing));
        let mut t = mcfg_table(0xE000_0000, 0, 0);
        t[MCFG_LENGTH_OFFSET..MCFG_LENGTH_OFFSET + 4].copy_from_slice(&999u32.to_le_bytes());
        assert_eq!(parse_mcfg(&t), Err(McfgError::TooShort));
        let mut t = mcfg_table(0xE000_0000, 0, 0);
        t[MCFG_LENGTH_OFFSET..MCFG_LENGTH_OFFSET + 4]
            .copy_from_slice(&(MCFG_HEADER_LEN as u32).to_le_bytes());
        assert_eq!(parse_mcfg(&t), Err(McfgError::NoAllocation));
    }

    #[test]
    fn parse_mcfg_fails_closed_on_invalid_first_entry() {
        let mut t = std::vec![0u8; MCFG_HEADER_LEN + 2 * MCFG_ENTRY_LEN];
        t[0..4].copy_from_slice(MCFG_SIGNATURE);
        let len = t.len() as u32;
        t[MCFG_LENGTH_OFFSET..MCFG_LENGTH_OFFSET + 4].copy_from_slice(&len.to_le_bytes());
        let second = MCFG_HEADER_LEN + MCFG_ENTRY_LEN;
        t[second..second + 8].copy_from_slice(&0xE000_0000u64.to_le_bytes());
        t[second + 10] = 3;
        t[second + 11] = 4;
        assert_eq!(parse_mcfg(&t), Err(McfgError::BadWindow));
    }

    #[test]
    fn parse_mcfg_uses_first_entry_even_if_later_is_malformed() {
        let mut t = std::vec![0u8; MCFG_HEADER_LEN + 2 * MCFG_ENTRY_LEN];
        t[0..4].copy_from_slice(MCFG_SIGNATURE);
        let len = t.len() as u32;
        t[MCFG_LENGTH_OFFSET..MCFG_LENGTH_OFFSET + 4].copy_from_slice(&len.to_le_bytes());
        let first = MCFG_HEADER_LEN;
        t[first..first + 8].copy_from_slice(&0xD000_0000u64.to_le_bytes());
        t[first + 10] = 0;
        t[first + 11] = 0xFF;
        let second = MCFG_HEADER_LEN + MCFG_ENTRY_LEN;
        t[second + 11] = 0xFF;
        let win = parse_mcfg(&t).unwrap();
        assert_eq!(win.base, 0xD000_0000);
        assert_eq!(win.bus_start, 0);
        assert_eq!(win.bus_end, 0xFF);
    }

    #[test]
    fn parse_mcfg_rejects_nonzero_segment_group() {
        let mut t = mcfg_table(0xE000_0000, 0, 0xFF);
        t[MCFG_HEADER_LEN + 8..MCFG_HEADER_LEN + 10].copy_from_slice(&1u16.to_le_bytes());
        assert_eq!(parse_mcfg(&t), Err(McfgError::BadWindow));
    }

    struct FlatPhys {
        base: u64,
        words: std::vec::Vec<u32>,
    }

    impl provider_sealed::Sealed for FlatPhys {}
    impl PhysRead for FlatPhys {
        const SOURCE: NvmeSource = NvmeSource::Fixture;

        fn read_u32_phys(&self, addr: u64) -> Option<u32> {
            let rel = addr.checked_sub(self.base)?;
            let idx = usize::try_from(rel / 4).ok()?;
            self.words.get(idx).copied()
        }
    }

    /// Fixture bytes that vouch for hardware provenance, used only to prove a
    /// window adapter cannot invent a token mismatched to its registers.
    struct HardwarePhys(FlatPhys);

    impl provider_sealed::Sealed for HardwarePhys {}
    impl PhysRead for HardwarePhys {
        const SOURCE: NvmeSource = NvmeSource::Hardware;

        fn read_u32_phys(&self, addr: u64) -> Option<u32> {
            self.0.read_u32_phys(addr)
        }
    }

    struct FlatMem {
        base: u64,
        words: std::vec::Vec<u32>,
    }

    impl provider_sealed::Sealed for FlatMem {}
    impl PhysRead for FlatMem {
        const SOURCE: NvmeSource = NvmeSource::Fixture;

        fn read_u32_phys(&self, addr: u64) -> Option<u32> {
            let rel = addr.checked_sub(self.base)?;
            let idx = usize::try_from(rel / 4).ok()?;
            self.words.get(idx).copied()
        }
    }
    impl PhysWrite for FlatMem {
        const SOURCE: NvmeSource = NvmeSource::Fixture;

        fn write_u32_phys(&mut self, addr: u64, value: u32) -> bool {
            let Some(rel) = addr.checked_sub(self.base) else {
                return false;
            };
            let Ok(idx) = usize::try_from(rel / 4) else {
                return false;
            };
            let Some(slot) = self.words.get_mut(idx) else {
                return false;
            };
            *slot = value;
            true
        }
    }

    struct HardwareMem(FlatMem);

    impl provider_sealed::Sealed for HardwareMem {}
    impl PhysRead for HardwareMem {
        const SOURCE: NvmeSource = NvmeSource::Hardware;

        fn read_u32_phys(&self, addr: u64) -> Option<u32> {
            self.0.read_u32_phys(addr)
        }
    }
    impl PhysWrite for HardwareMem {
        const SOURCE: NvmeSource = NvmeSource::Hardware;

        fn write_u32_phys(&mut self, addr: u64, value: u32) -> bool {
            self.0.write_u32_phys(addr, value)
        }
    }

    fn flat_phys_from_bytes(base: u64, bytes: &[u8]) -> FlatPhys {
        let mut words = std::vec![0u32; bytes.len().div_ceil(4)];
        for (i, &byte) in bytes.iter().enumerate() {
            words[i / 4] |= u32::from(byte) << ((i % 4) * 8);
        }
        FlatPhys { base, words }
    }

    #[test]
    fn byte_phys_reader_is_byte_granular_and_refuses_unreadable() {
        let phys = flat_phys_from_bytes(0x1000, &[0x11, 0x22, 0x33, 0x44, 0x55, 0x66]);
        let mut reader = byte_phys_reader(&phys);
        let mut out = [0u8; 3];
        assert!(reader(0x1001, &mut out));
        assert_eq!(out, [0x22, 0x33, 0x44]);
        let mut partial = [0u8; 2];
        assert!(reader(0x1004, &mut partial));
        assert_eq!(partial, [0x55, 0x66]);
        let mut untouched = [0xAAu8; 4];
        assert!(!reader(0x1006, &mut untouched));
        assert_eq!(untouched, [0xAA; 4]);
    }

    #[test]
    fn find_mcfg_byte_reader_handles_non_dword_aligned_root_len() {
        let mcfg = mcfg_table(0xE000_0000, 0, 0xFF);
        // Three 4-byte entries (zero, zero, MCFG pointer) plus two trailing
        // bytes: root_len = 36 + 12 + 2 = 50, so the final checksum chunk is 14
        // bytes and the last dword is only partially requested.
        let mut body = std::vec::Vec::new();
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&0x5000u32.to_le_bytes());
        body.extend_from_slice(&[0xA5, 0x5A]);
        let rsdt = acpi_table(RSDT_SIGNATURE, &body);
        assert_eq!(rsdt.len() % 4, 2);

        let mut image = std::vec![0u8; 0x2000];
        image[..rsdt.len()].copy_from_slice(&rsdt);
        image[0x1000..0x1000 + mcfg.len()].copy_from_slice(&mcfg);
        let phys = flat_phys_from_bytes(0x4000, &image);

        let win = find_mcfg(&rsdp_rev0(0x4000), byte_phys_reader(&phys)).unwrap();
        assert_eq!(win.base, 0xE000_0000);
        assert_eq!(win.bus_start, 0);
        assert_eq!(win.bus_end, 0xFF);
    }

    #[test]
    fn ecam_window_reader_maps_bus_relative_addresses() {
        let base = 0xE000_0000u64;
        let mut words = std::vec![0u32; (1usize << 15) / 4 + 1];
        words[(1usize << 15) / 4] = 0xDEAD_BEEF;
        let reader = EcamWindowReader::new(
            EcamWindow::new(base, 2, 2).unwrap(),
            FlatPhys { base, words },
        );
        assert_eq!(reader.read_u32(Bdf::new(2, 1, 0), 0), Some(0xDEAD_BEEF));
        assert_eq!(reader.read_u32(Bdf::new(1, 1, 0), 0), None);
        assert_eq!(reader.read_u32(Bdf::new(3, 1, 0), 0), None);
        assert_eq!(reader.read_u32(Bdf::new(2, 1, 0), 0x1000), None);
        assert_eq!(reader.read_u32(Bdf::new(2, 1, 0), 2), None);
    }

    #[test]
    fn ecam_window_reader_is_absent_when_phys_has_no_mapping() {
        let base = 0xE000_0000u64;
        let reader = EcamWindowReader::new(
            EcamWindow::new(base, 0, 0).unwrap(),
            FlatPhys {
                base,
                words: std::vec![0u32; 1],
            },
        );
        assert_eq!(reader.read_u32(Bdf::new(0, 1, 0), 0), None);
    }

    #[test]
    fn ecam_window_rejects_zero_base_and_inverted_range() {
        assert!(EcamWindow::new(0, 0, 0).is_none());
        assert!(EcamWindow::new(0xE000_0000, 4, 3).is_none());
    }

    fn good_mmio_mem() -> MmioWindowReader<FlatMem> {
        let base = 0xB000_0000u64;
        let mut words = std::vec![0u32; 0x2000 / 4];
        words[NVME_REG_CAP as usize / 4] = 0x03FF;
        words[NVME_REG_CAP as usize / 4 + 1] = 0;
        words[NVME_REG_VS as usize / 4] = 0x0001_0300;
        words[NVME_REG_CC as usize / 4] = 0x0046_0000;
        words[NVME_REG_CSTS as usize / 4] = NVME_CSTS_RDY;
        MmioWindowReader::new(base, 0x2000, FlatMem { base, words }).unwrap()
    }

    #[test]
    fn mmio_window_reader_maps_register_reads_and_writes() {
        let mut reader = good_mmio_mem();
        assert_eq!(reader.read_u64(NVME_REG_CAP), Some(0x03FF));
        assert_eq!(reader.read_u32(NVME_REG_VS), Some(0x0001_0300));
        assert_eq!(reader.read_u32(NVME_REG_CSTS), Some(NVME_CSTS_RDY));
        assert!(reader.write_u32(NVME_REG_CC, NVME_CC_EN));
        assert_eq!(reader.read_u32(NVME_REG_CC), Some(NVME_CC_EN));
        assert!(reader.write_u32(NVME_REG_AQA, 0x00FF_00FF));
        assert_eq!(reader.read_u32(NVME_REG_AQA), Some(0x00FF_00FF));
    }

    #[test]
    fn mmio_window_reader_fails_closed_outside_window_or_misaligned() {
        let mut reader = good_mmio_mem();
        let past_end = 0x2000;
        assert_eq!(reader.read_u32(past_end), None);
        assert_eq!(reader.read_u32(0x1FFC), Some(0));
        assert_eq!(reader.read_u64(0x1FFC), None);
        assert_eq!(reader.read_u32(2), None);
        assert!(!reader.write_u32(past_end, 1));
        assert!(!reader.write_u32(2, 1));
        assert_eq!(reader.read_u32(past_end), None);
    }

    #[test]
    fn mmio_window_reader_rejects_bad_windows() {
        let mem = || FlatMem {
            base: 0x1000,
            words: std::vec![0u32; 1],
        };
        assert!(MmioWindowReader::new(0, 0x1000, mem()).is_none());
        assert!(MmioWindowReader::new(0x1000, 0, mem()).is_none());
        assert!(MmioWindowReader::new(u64::MAX - 3, 8, mem()).is_none());
        let reader = MmioWindowReader::new(0x1000, 8, mem()).unwrap();
        assert_eq!(reader.base(), 0x1000);
        assert_eq!(reader.len(), 8);
        assert!(!reader.is_empty());
    }

    #[test]
    fn mmio_window_reader_source_follows_phys_backend() {
        assert_eq!(
            <MmioWindowReader<FlatMem> as Mmio>::SOURCE,
            NvmeSource::Fixture
        );
        assert_eq!(
            <MmioWindowReader<HardwareMem> as Mmio>::SOURCE,
            NvmeSource::Hardware
        );
        let base = 0xB000_0000u64;
        let mut words = std::vec![0u32; 0x2000 / 4];
        words[NVME_REG_CAP as usize / 4] = 0x03FF;
        let mem = FlatMem {
            base,
            words: words.clone(),
        };
        let fixture = MmioWindowReader::new(base, 0x2000, mem).unwrap();
        let hardware =
            MmioWindowReader::new(base, 0x2000, HardwareMem(FlatMem { base, words })).unwrap();
        assert_eq!(read_controller_cap(&fixture).unwrap().mqes, 0x03FF);
        assert_eq!(read_controller_cap(&hardware).unwrap().mqes, 0x03FF);
    }

    struct ScriptedController {
        cap: u64,
        version: u32,
        cc: core::cell::Cell<u32>,
        csts_base: u32,
        ready_after: u32,
        rdy_clear_after: u32,
        polls: core::cell::Cell<u32>,
        enable_started: core::cell::Cell<bool>,
        disable_started: core::cell::Cell<bool>,
        cc_writes: core::cell::Cell<u32>,
        write_cc_ok: bool,
        fatal_after: Option<u32>,
    }

    impl ScriptedController {
        fn new(csts_base: u32, ready_after: u32) -> Self {
            Self {
                cap: 0x03FF,
                version: 0x0001_0300,
                cc: core::cell::Cell::new(0x0046_0000),
                csts_base,
                ready_after,
                rdy_clear_after: 0,
                polls: core::cell::Cell::new(0),
                enable_started: core::cell::Cell::new(false),
                disable_started: core::cell::Cell::new(false),
                cc_writes: core::cell::Cell::new(0),
                write_cc_ok: true,
                fatal_after: None,
            }
        }

        fn csts(&self) -> u32 {
            if self.csts_base & NVME_CSTS_CFS != 0 {
                return self.csts_base;
            }
            if self.disable_started.get() {
                let polls = self.polls.get();
                if let Some(limit) = self.fatal_after {
                    if polls >= limit {
                        return self.csts_base | NVME_CSTS_CFS;
                    }
                }
                self.polls.set(polls.saturating_add(1));
                if polls >= self.rdy_clear_after {
                    return self.csts_base & !NVME_CSTS_RDY;
                }
                return self.csts_base | NVME_CSTS_RDY;
            }
            if !self.enable_started.get() {
                return self.csts_base;
            }
            let polls = self.polls.get();
            if let Some(limit) = self.fatal_after {
                if polls >= limit {
                    return self.csts_base | NVME_CSTS_CFS;
                }
            }
            self.polls.set(polls.saturating_add(1));
            if polls >= self.ready_after {
                self.csts_base | NVME_CSTS_RDY
            } else {
                self.csts_base
            }
        }
    }

    impl provider_sealed::Sealed for ScriptedController {}
    impl Mmio for ScriptedController {
        const SOURCE: NvmeSource = NvmeSource::Fixture;

        fn read_u32(&self, offset: u32) -> Option<u32> {
            match offset {
                NVME_REG_VS => Some(self.version),
                NVME_REG_CC => Some(self.cc.get()),
                NVME_REG_CSTS => Some(self.csts()),
                _ => None,
            }
        }

        fn read_u64(&self, offset: u32) -> Option<u64> {
            match offset {
                NVME_REG_CAP => Some(self.cap),
                _ => None,
            }
        }
    }

    impl MmioWrite for ScriptedController {
        fn write_u32(&mut self, offset: u32, value: u32) -> bool {
            if offset != NVME_REG_CC || !self.write_cc_ok {
                return false;
            }
            self.cc.set(value);
            self.cc_writes.set(self.cc_writes.get().saturating_add(1));
            if value & NVME_CC_EN != 0 {
                self.enable_started.set(true);
            } else {
                self.disable_started.set(true);
            }
            true
        }
    }

    #[test]
    fn enable_controller_sets_cc_en_and_waits_for_rdy() {
        let mut c = ScriptedController::new(0, 2);
        let regs = enable_controller(&mut c, 0x0046_0000, 16).unwrap();
        assert_ne!(c.cc.get() & NVME_CC_EN, 0);
        assert_eq!(c.cc.get() & !NVME_CC_EN, 0x0046_0000);
        assert_ne!(regs.csts & NVME_CSTS_RDY, 0);
        assert_eq!(regs.cc & !NVME_CC_EN, 0x0046_0000);
    }

    #[test]
    fn enable_controller_returns_immediately_when_already_enabled_and_ready() {
        let mut c = ScriptedController::new(NVME_CSTS_RDY, 0);
        c.cc.set(0x0046_0000 | NVME_CC_EN);
        let regs = enable_controller(&mut c, 0x0046_0000, 0).unwrap();
        assert_eq!(regs.csts & NVME_CSTS_RDY, NVME_CSTS_RDY);
        assert!(!c.enable_started.get());
    }

    #[test]
    fn enable_controller_re_enables_when_rdy_set_but_en_clear() {
        let mut c = ScriptedController::new(NVME_CSTS_RDY, 0);
        assert_eq!(c.cc.get() & NVME_CC_EN, 0);
        let regs = enable_controller(&mut c, 0x0046_0000, 0).unwrap();
        assert_ne!(c.cc.get() & NVME_CC_EN, 0);
        assert!(c.enable_started.get());
        assert_ne!(regs.csts & NVME_CSTS_RDY, 0);
    }

    #[test]
    fn enable_controller_fails_closed_when_queue_not_configured() {
        let mut c = ScriptedController::new(0, 0);
        assert_eq!(
            enable_controller(&mut c, 0, 4),
            Err(NvmeError::QueueNotConfigured)
        );
        let mut c = ScriptedController::new(0, 0);
        assert_eq!(
            enable_controller(&mut c, NVME_CC_IOSQES_MASK, 4),
            Err(NvmeError::QueueNotConfigured)
        );
        let mut c = ScriptedController::new(0, 0);
        assert_eq!(
            enable_controller(&mut c, 0x0044_0000, 4),
            Err(NvmeError::QueueNotConfigured)
        );
        let mut c = ScriptedController::new(0, 0);
        assert_eq!(
            enable_controller(&mut c, 0x0046_0000 & !NVME_CC_IOCQES_MASK, 4),
            Err(NvmeError::QueueNotConfigured)
        );
        let mut c = ScriptedController::new(0, 0);
        assert_eq!(
            enable_controller(&mut c, 0x0046_0000 & !NVME_CC_IOSQES_MASK, 4),
            Err(NvmeError::QueueNotConfigured)
        );
    }

    #[test]
    fn enable_controller_fails_closed_on_nonzero_cc_mps() {
        // CC.MPS=1 selects 8 KiB host pages (bits 10:7): spec-legal when
        // CAP.MPSMIN=0, but the admin queue frames are 4 KiB-only
        // (REVIEW #1112 F1).
        assert_eq!(NVME_CC_MPS_MASK, 0x780);
        let mut c = ScriptedController::new(0, 0);
        assert_eq!(
            enable_controller(&mut c, 0x0046_0000 | (1 << NVME_CC_MPS_SHIFT), 4),
            Err(NvmeError::UnsupportedPageSize)
        );
        assert_eq!(c.cc_writes.get(), 0);
        let mut c = ScriptedController::new(0, 0);
        assert_eq!(
            enable_controller(&mut c, 0x0046_0000 | NVME_CC_MPS_MASK, 4),
            Err(NvmeError::UnsupportedPageSize)
        );
        assert_eq!(c.cc_writes.get(), 0);
    }

    #[test]
    fn enable_controller_accepts_spec_queue_entry_sizes() {
        let mut c = ScriptedController::new(0, 1);
        let regs = enable_controller(&mut c, NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4, 8).unwrap();
        assert_eq!(NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4, 0x0046_0000);
        assert_ne!(c.cc.get() & NVME_CC_EN, 0);
        assert_ne!(regs.csts & NVME_CSTS_RDY, 0);
    }

    #[test]
    fn enable_controller_does_not_rewrite_cc_while_en_is_set() {
        let mut c = ScriptedController::new(0, 1);
        c.cc.set(0x0046_0000 | NVME_CC_EN);
        c.enable_started.set(true);
        let regs = enable_controller(&mut c, 0x0046_0000, 16).unwrap();
        assert_eq!(c.cc_writes.get(), 0);
        assert_ne!(regs.csts & NVME_CSTS_RDY, 0);
    }

    #[test]
    fn enable_controller_fails_closed_on_timeout() {
        let mut c = ScriptedController::new(0, u32::MAX);
        assert_eq!(
            enable_controller(&mut c, 0x0046_0000, 4),
            Err(NvmeError::EnableTimeout)
        );
    }

    #[test]
    fn enable_controller_fails_closed_on_fatal_status() {
        let mut c = ScriptedController::new(NVME_CSTS_CFS, 0);
        assert_eq!(
            enable_controller(&mut c, 0x0046_0000, 4),
            Err(NvmeError::ControllerFatal)
        );
        let mut c = ScriptedController::new(0, u32::MAX);
        c.fatal_after = Some(2);
        assert_eq!(
            enable_controller(&mut c, 0x0046_0000, 100),
            Err(NvmeError::ControllerFatal)
        );
    }

    #[test]
    fn enable_controller_fails_closed_when_cc_is_unwritable() {
        let mut c = ScriptedController::new(0, 0);
        c.write_cc_ok = false;
        assert_eq!(
            enable_controller(&mut c, 0x0046_0000, 4),
            Err(NvmeError::UnwritableRegisters)
        );
    }

    #[test]
    fn disable_controller_clears_en_and_waits_for_rdy_to_clear() {
        let mut c = ScriptedController::new(NVME_CSTS_RDY, 0);
        c.cc.set(0x0046_0000 | NVME_CC_EN);
        c.rdy_clear_after = 2;
        let regs = disable_controller(&mut c, 16).unwrap();
        assert_eq!(c.cc.get() & NVME_CC_EN, 0);
        assert_eq!(c.cc.get() & !NVME_CC_EN, 0x0046_0000);
        assert_eq!(c.cc_writes.get(), 1);
        assert_eq!(regs.csts & NVME_CSTS_RDY, 0);
    }

    #[test]
    fn disable_controller_returns_immediately_when_already_disabled() {
        let mut c = ScriptedController::new(0, 0);
        assert_eq!(c.cc.get() & NVME_CC_EN, 0);
        let regs = disable_controller(&mut c, 0).unwrap();
        assert_eq!(c.cc_writes.get(), 0);
        assert_eq!(regs.csts & NVME_CSTS_RDY, 0);
    }

    #[test]
    fn disable_controller_polls_when_en_clear_but_rdy_still_set() {
        let mut c = ScriptedController::new(NVME_CSTS_RDY, 0);
        c.disable_started.set(true);
        c.rdy_clear_after = 1;
        let regs = disable_controller(&mut c, 8).unwrap();
        assert_eq!(c.cc_writes.get(), 0);
        assert_eq!(regs.csts & NVME_CSTS_RDY, 0);
    }

    #[test]
    fn disable_controller_fails_closed_on_timeout() {
        let mut c = ScriptedController::new(NVME_CSTS_RDY, 0);
        c.cc.set(0x0046_0000 | NVME_CC_EN);
        c.rdy_clear_after = u32::MAX;
        assert_eq!(disable_controller(&mut c, 4), Err(NvmeError::EnableTimeout));
    }

    #[test]
    fn disable_controller_fails_closed_on_fatal_status() {
        let mut c = ScriptedController::new(NVME_CSTS_RDY, 0);
        c.cc.set(0x0046_0000 | NVME_CC_EN);
        c.csts_base = NVME_CSTS_CFS;
        assert_eq!(
            disable_controller(&mut c, 4),
            Err(NvmeError::ControllerFatal)
        );
        assert_eq!(c.cc_writes.get(), 0);

        let mut c = ScriptedController::new(NVME_CSTS_RDY, 0);
        c.cc.set(0x0046_0000 | NVME_CC_EN);
        c.rdy_clear_after = u32::MAX;
        c.fatal_after = Some(2);
        assert_eq!(
            disable_controller(&mut c, 100),
            Err(NvmeError::ControllerFatal)
        );
    }

    #[test]
    fn disable_controller_fails_closed_when_cc_is_unwritable() {
        let mut c = ScriptedController::new(NVME_CSTS_RDY, 0);
        c.cc.set(0x0046_0000 | NVME_CC_EN);
        c.write_cc_ok = false;
        assert_eq!(
            disable_controller(&mut c, 4),
            Err(NvmeError::UnwritableRegisters)
        );
    }

    #[test]
    fn admin_queue_geometry_pins_entry_strides_and_sizes() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let g = AdminQueueGeometry::new(16, cc, 0x03FF).unwrap();
        assert_eq!(g.sq_entry_len, 64);
        assert_eq!(g.cq_entry_len, 16);
        assert_eq!(g.sq_entry_len, NVME_SQE_LEN);
        assert_eq!(g.cq_entry_len, NVME_CQE_LEN);
        assert_eq!(g.sq_bytes, 16 * 64);
        assert_eq!(g.cq_bytes, 16 * 16);
        assert_eq!(g.sq_bytes, usize::from(g.depth) * NVME_SQE_LEN);
        assert_eq!(g.cq_bytes, usize::from(g.depth) * NVME_CQE_LEN);
    }

    #[test]
    fn admin_queue_geometry_ceil_pages_always_cover_bytes_and_stay_aligned() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let page = NVME_QUEUE_ALIGN as usize;
        // Depth 1023 is the review's truncation trap: 65_472 Sq bytes is
        // 15.98 pages, so `sq_bytes / 4096` (15) would map a short frame.
        for depth in [1u16, 3, 16, 255, 256, 1000, 1023, 4096] {
            let g = AdminQueueGeometry::new(depth, cc, 0xFFFF).unwrap();
            for (bytes, pages) in [(g.sq_bytes, g.sq_pages()), (g.cq_bytes, g.cq_pages())] {
                let covered = pages as usize * page;
                assert!(pages >= 1, "depth {depth}: zero pages");
                assert!(
                    covered >= bytes,
                    "depth {depth}: {pages} pages = {covered} B < {bytes} B"
                );
                assert!(
                    covered - bytes < page,
                    "depth {depth}: {pages} pages overshoot ceil by >= one page"
                );
                assert_eq!(covered % page, 0, "depth {depth}: base not page-aligned");
            }
        }
        let trap = AdminQueueGeometry::new(1023, cc, 0xFFFF).unwrap();
        assert_eq!(trap.sq_bytes, 65_472);
        assert_eq!(trap.sq_pages(), 16);
        assert_eq!(trap.cq_bytes, 16_368);
        assert_eq!(trap.cq_pages(), 4);
        let max = AdminQueueGeometry::new(4096, cc, 0xFFFF).unwrap();
        assert_eq!(max.sq_pages(), 64);
        assert_eq!(max.cq_pages(), 16);
    }

    #[test]
    fn admin_queue_geometry_encodes_zero_based_depths_in_aqa() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        assert_eq!(AdminQueueGeometry::new(1, cc, 0x03FF).unwrap().aqa, 0);
        assert_eq!(
            AdminQueueGeometry::new(16, cc, 0x03FF).unwrap().aqa,
            0x000F_000F
        );
        assert_eq!(
            AdminQueueGeometry::new(0x1000, cc, 0x0FFF).unwrap().aqa,
            0x0FFF_0FFF
        );
    }

    #[test]
    fn admin_queue_geometry_rejects_unconfigured_cc() {
        assert_eq!(
            AdminQueueGeometry::new(16, 0, 0x03FF),
            Err(NvmeError::QueueNotConfigured)
        );
        assert_eq!(
            AdminQueueGeometry::new(16, 0x0044_0000, 0x03FF),
            Err(NvmeError::QueueNotConfigured)
        );
        assert_eq!(
            AdminQueueGeometry::new(16, NVME_CC_IOSQES_6, 0x03FF),
            Err(NvmeError::QueueNotConfigured)
        );
    }

    #[test]
    fn admin_queue_geometry_rejects_nonzero_cc_mps() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        assert_eq!(
            AdminQueueGeometry::new(16, cc | (1 << NVME_CC_MPS_SHIFT), 0x03FF),
            Err(NvmeError::UnsupportedPageSize)
        );
        assert_eq!(
            AdminQueueGeometry::new(16, cc | NVME_CC_MPS_MASK, 0x03FF),
            Err(NvmeError::UnsupportedPageSize)
        );
        assert!(AdminQueueGeometry::new(16, cc, 0x03FF).is_ok());
    }

    #[test]
    fn admin_queue_geometry_rejects_zero_and_over_max_depth() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        assert_eq!(
            AdminQueueGeometry::new(0, cc, 0x03FF),
            Err(NvmeError::BadQueueDepth)
        );
        assert_eq!(
            AdminQueueGeometry::new(4, cc, 2),
            Err(NvmeError::BadQueueDepth)
        );
        assert!(AdminQueueGeometry::new(3, cc, 2).is_ok());
    }

    #[test]
    fn admin_queue_geometry_rejects_depth_beyond_aqa_encoding() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        assert_eq!(
            AdminQueueGeometry::new(4097, cc, 0xFFFF),
            Err(NvmeError::BadQueueDepth)
        );
        let max = AdminQueueGeometry::new(4096, cc, 0xFFFF).expect("4096 fits AQA");
        assert_eq!(max.aqa, 0x0FFF_0FFF);
        assert_eq!(max.sq_bytes, 4096 * 64);
        assert_eq!(max.cq_bytes, 4096 * 16);
    }

    #[test]
    fn identify_controller_sqe_is_64_bytes_with_expected_fields() {
        let sqe = identify_controller_sqe(0x1234, 0xDEAD_BEEF_0000_1000);
        assert_eq!(sqe.len(), NVME_SQE_LEN);
        assert_eq!(sqe[NVME_SQE_OPC_OFFSET], NVME_ADMIN_OPC_IDENTIFY);
        assert_eq!(
            u16::from_le_bytes([sqe[NVME_SQE_CID_OFFSET], sqe[NVME_SQE_CID_OFFSET + 1]]),
            0x1234
        );
        let mut prp1 = [0u8; 8];
        prp1.copy_from_slice(&sqe[NVME_SQE_PRP1_OFFSET..NVME_SQE_PRP1_OFFSET + 8]);
        assert_eq!(u64::from_le_bytes(prp1), 0xDEAD_BEEF_0000_1000);
        assert_eq!(
            sqe[NVME_SQE_CDW10_OFFSET],
            NVME_ADMIN_IDENTIFY_CNS_CONTROLLER
        );
        let reserved: usize = sqe
            .iter()
            .enumerate()
            .filter(|(i, &b)| b != 0 && !matches!(*i, 0 | 2 | 3 | 24..=31 | 40))
            .count();
        assert_eq!(reserved, 0);
    }

    #[test]
    fn io_queue_id_rejects_admin_and_reserved_values() {
        assert_eq!(IoQueueId::new(0), None);
        assert_eq!(IoQueueId::new(IoQueueId::RESERVED), None);
        assert_eq!(IoQueueId::new(1).map(IoQueueId::get), Some(1));
        assert_eq!(IoQueueId::new(0xFFFE).map(IoQueueId::get), Some(0xFFFE));
    }

    #[test]
    fn create_io_cq_sqe_encodes_qid_qsize_iv_ien_and_pc() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = IoQueueGeometry::new(64, cc, 0x3FF).expect("geometry depth 64");
        let qid = IoQueueId::new(1).expect("qid 1 valid");
        let sqe = create_io_cq_sqe(0x0021, 0x0000_0000_1234_5000, qid, &geometry, 0x0007, true);
        assert_eq!(sqe.len(), NVME_SQE_LEN);
        assert_eq!(sqe[NVME_SQE_OPC_OFFSET], NVME_ADMIN_OPC_CREATE_IO_CQ);
        assert_eq!(
            u16::from_le_bytes([sqe[NVME_SQE_CID_OFFSET], sqe[NVME_SQE_CID_OFFSET + 1]]),
            0x0021
        );
        let mut prp1 = [0u8; 8];
        prp1.copy_from_slice(&sqe[NVME_SQE_PRP1_OFFSET..NVME_SQE_PRP1_OFFSET + 8]);
        assert_eq!(u64::from_le_bytes(prp1), 0x0000_0000_1234_5000);
        let cdw10 = u32::from_le_bytes(
            sqe[NVME_SQE_CDW10_OFFSET..NVME_SQE_CDW10_OFFSET + 4]
                .try_into()
                .unwrap(),
        );
        assert_eq!(cdw10, (1 << 16) | 63);
        let cdw11 = u32::from_le_bytes(
            sqe[NVME_SQE_CDW11_OFFSET..NVME_SQE_CDW11_OFFSET + 4]
                .try_into()
                .unwrap(),
        );
        assert_eq!(
            cdw11,
            NVME_CREATE_QUEUE_PC | (0x0007 << NVME_CREATE_CQ_IV_SHIFT) | NVME_CREATE_CQ_IEN
        );
        let reserved: usize = sqe
            .iter()
            .enumerate()
            .filter(|(i, &b)| b != 0 && !matches!(*i, 0 | 2 | 3 | 24..=31 | 40..=47))
            .count();
        assert_eq!(reserved, 0);

        let no_int = create_io_cq_sqe(0, 0, qid, &geometry, 0, false);
        assert_eq!(
            u32::from_le_bytes(
                no_int[NVME_SQE_CDW11_OFFSET..NVME_SQE_CDW11_OFFSET + 4]
                    .try_into()
                    .unwrap()
            ),
            NVME_CREATE_QUEUE_PC
        );
    }

    #[test]
    fn create_io_sq_sqe_encodes_qid_qsize_cqid_qprio_and_pc() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = IoQueueGeometry::new(128, cc, 0x3FF).expect("geometry depth 128");
        let qid = IoQueueId::new(2).expect("qid 2 valid");
        let cqid = IoQueueId::new(1).expect("cqid 1 valid");
        let sqe = create_io_sq_sqe(0x0031, 0x0000_0000_ABCD_E000, qid, &geometry, cqid, 0x3);
        assert_eq!(sqe.len(), NVME_SQE_LEN);
        assert_eq!(sqe[NVME_SQE_OPC_OFFSET], NVME_ADMIN_OPC_CREATE_IO_SQ);
        assert_eq!(
            u16::from_le_bytes([sqe[NVME_SQE_CID_OFFSET], sqe[NVME_SQE_CID_OFFSET + 1]]),
            0x0031
        );
        let mut prp1 = [0u8; 8];
        prp1.copy_from_slice(&sqe[NVME_SQE_PRP1_OFFSET..NVME_SQE_PRP1_OFFSET + 8]);
        assert_eq!(u64::from_le_bytes(prp1), 0x0000_0000_ABCD_E000);
        let cdw10 = u32::from_le_bytes(
            sqe[NVME_SQE_CDW10_OFFSET..NVME_SQE_CDW10_OFFSET + 4]
                .try_into()
                .unwrap(),
        );
        assert_eq!(cdw10, (2 << 16) | 127);
        let cdw11 = u32::from_le_bytes(
            sqe[NVME_SQE_CDW11_OFFSET..NVME_SQE_CDW11_OFFSET + 4]
                .try_into()
                .unwrap(),
        );
        assert_eq!(
            cdw11,
            NVME_CREATE_QUEUE_PC
                | (0x3 << NVME_CREATE_SQ_QPRIO_SHIFT)
                | (1 << NVME_CREATE_SQ_CQID_SHIFT)
        );
        let reserved: usize = sqe
            .iter()
            .enumerate()
            .filter(|(i, &b)| b != 0 && !matches!(*i, 0 | 2 | 3 | 24..=31 | 40..=47))
            .count();
        assert_eq!(reserved, 0);

        let clamped = create_io_sq_sqe(0, 0, qid, &geometry, cqid, 0xFF);
        let cdw11 = u32::from_le_bytes(
            clamped[NVME_SQE_CDW11_OFFSET..NVME_SQE_CDW11_OFFSET + 4]
                .try_into()
                .unwrap(),
        );
        assert_eq!(
            cdw11 & NVME_CREATE_SQ_QPRIO_MASK,
            NVME_CREATE_SQ_QPRIO_MASK,
            "qprio is masked to two bits"
        );
    }

    #[test]
    fn create_io_commands_refuse_short_backing_frames_before_encoding() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = IoQueueGeometry::new(8, cc, 0x3FF).unwrap();
        let qid = IoQueueId::new(1).expect("qid 1 valid");
        let sq = [0u8; 8 * NVME_SQE_LEN];
        let cq = [0u8; 8 * NVME_CQE_LEN];
        let ok = create_io_commands(2, 3, qid, qid, &geometry, &sq, &cq, 0, false, 0)
            .expect("exact-size frames fit");
        assert_eq!(ok.cq[NVME_SQE_OPC_OFFSET], NVME_ADMIN_OPC_CREATE_IO_CQ);
        assert_eq!(ok.sq[NVME_SQE_OPC_OFFSET], NVME_ADMIN_OPC_CREATE_IO_SQ);
        assert_eq!(
            u64::from_le_bytes(
                ok.cq[NVME_SQE_PRP1_OFFSET..NVME_SQE_PRP1_OFFSET + 8]
                    .try_into()
                    .unwrap()
            ),
            cq.as_ptr() as u64,
            "CQ PRP1 is derived from the backing slice pointer"
        );
        assert_eq!(
            u64::from_le_bytes(
                ok.sq[NVME_SQE_PRP1_OFFSET..NVME_SQE_PRP1_OFFSET + 8]
                    .try_into()
                    .unwrap()
            ),
            sq.as_ptr() as u64,
            "SQ PRP1 is derived from the backing slice pointer"
        );

        assert_eq!(
            create_io_commands(
                2,
                3,
                qid,
                qid,
                &geometry,
                &sq[..sq.len() - 1],
                &cq,
                0,
                false,
                0
            )
            .err(),
            Some(NvmeError::QueueFrameTooSmall),
            "one byte short of the SQ requirement is refused"
        );
        assert_eq!(
            create_io_commands(
                2,
                3,
                qid,
                qid,
                &geometry,
                &sq,
                &cq[..cq.len() - 1],
                0,
                false,
                0
            )
            .err(),
            Some(NvmeError::QueueFrameTooSmall),
            "one byte short of the CQ requirement is refused"
        );
    }

    #[test]
    fn create_io_commands_bind_qsize_to_geometry_in_both_commands() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        for depth in [1u16, 2, 64, 128] {
            let geometry = IoQueueGeometry::new(depth, cc, 0xFFFF).unwrap();
            let qid = IoQueueId::new(1).expect("qid 1 valid");
            let sq = [0u8; 128 * NVME_SQE_LEN];
            let cq = [0u8; 128 * NVME_CQE_LEN];
            let cmds = create_io_commands(1, 2, qid, qid, &geometry, &sq, &cq, 0, false, 0)
                .expect("frames fit");
            let want_qsize = u32::from(geometry.qsize_zero_based);
            for sqe in [cmds.cq, cmds.sq] {
                let cdw10 = u32::from_le_bytes(
                    sqe[NVME_SQE_CDW10_OFFSET..NVME_SQE_CDW10_OFFSET + 4]
                        .try_into()
                        .unwrap(),
                );
                assert_eq!(cdw10 & 0xFFFF, want_qsize);
                assert_eq!(cdw10 >> 16, 1);
            }
        }
    }

    #[test]
    fn io_queue_geometry_derives_sizes_and_bounds_depth_by_mqes() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let g = IoQueueGeometry::new(128, cc, 0x3FF).unwrap();
        assert_eq!(g.sq_entry_len, NVME_SQE_LEN);
        assert_eq!(g.cq_entry_len, NVME_CQE_LEN);
        assert_eq!(g.sq_bytes, 128 * NVME_SQE_LEN);
        assert_eq!(g.cq_bytes, 128 * NVME_CQE_LEN);
        assert_eq!(g.qsize_zero_based, 127);
        assert_eq!(
            g.sq_pages(),
            g.sq_bytes.div_ceil(NVME_QUEUE_ALIGN as usize) as u64
        );
        assert_eq!(g.cq_pages(), 1);
        assert!(g.fits(&[0u8; 8192], &[0u8; 2048]));
        assert!(!g.fits(&[0u8; 8191], &[0u8; 2048]));
        assert!(!g.fits(&[0u8; 8192], &[0u8; 2047]));
    }

    #[test]
    fn io_queue_geometry_rejects_zero_over_mqes_and_unconfigured_cc() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        assert_eq!(
            IoQueueGeometry::new(0, cc, 0x3FF),
            Err(NvmeError::BadQueueDepth)
        );
        assert_eq!(
            IoQueueGeometry::new(4, cc, 2),
            Err(NvmeError::BadQueueDepth)
        );
        assert!(IoQueueGeometry::new(3, cc, 2).is_ok());
        assert_eq!(
            IoQueueGeometry::new(2, 0, 0x3FF),
            Err(NvmeError::QueueNotConfigured)
        );
        assert_eq!(
            IoQueueGeometry::new(2, cc | (1 << NVME_CC_MPS_SHIFT), 0x3FF),
            Err(NvmeError::UnsupportedPageSize)
        );
    }

    #[test]
    fn read_sqe_encodes_opcode_nsid_slba_nlb_and_prp1() {
        let nsid = NamespaceId::FIRST;
        let sqe = read_sqe(
            0x0042,
            nsid,
            0x0000_0001_2345_6000,
            7,
            0x0000_0000_DEAD_8000,
        );
        assert_eq!(sqe.len(), NVME_SQE_LEN);
        assert_eq!(sqe[NVME_SQE_OPC_OFFSET], NVME_IO_OPC_READ);
        assert_eq!(
            u16::from_le_bytes([sqe[NVME_SQE_CID_OFFSET], sqe[NVME_SQE_CID_OFFSET + 1]]),
            0x0042
        );
        assert_eq!(
            u32::from_le_bytes(
                sqe[NVME_SQE_NSID_OFFSET..NVME_SQE_NSID_OFFSET + 4]
                    .try_into()
                    .unwrap()
            ),
            1
        );
        let cdw10 = u32::from_le_bytes(
            sqe[NVME_SQE_CDW10_OFFSET..NVME_SQE_CDW10_OFFSET + 4]
                .try_into()
                .unwrap(),
        );
        let cdw11 = u32::from_le_bytes(
            sqe[NVME_SQE_CDW11_OFFSET..NVME_SQE_CDW11_OFFSET + 4]
                .try_into()
                .unwrap(),
        );
        assert_eq!(cdw10, 0x2345_6000);
        assert_eq!(cdw11, 0x0000_0001);
        let cdw12 = u32::from_le_bytes(
            sqe[NVME_SQE_CDW12_OFFSET..NVME_SQE_CDW12_OFFSET + 4]
                .try_into()
                .unwrap(),
        );
        assert_eq!(cdw12, 7);
        let mut prp1 = [0u8; 8];
        prp1.copy_from_slice(&sqe[NVME_SQE_PRP1_OFFSET..NVME_SQE_PRP1_OFFSET + 8]);
        assert_eq!(u64::from_le_bytes(prp1), 0x0000_0000_DEAD_8000);
        let reserved: usize = sqe
            .iter()
            .enumerate()
            .filter(|(i, &b)| b != 0 && !matches!(*i, 0 | 2 | 3 | 4..=7 | 24..=31 | 40..=51))
            .count();
        assert_eq!(reserved, 0);
    }

    #[test]
    fn write_sqe_encodes_opcode_nsid_slba_nlb_and_prp1() {
        // S13 slice 6: the Write encoder must carry the NVM Write opcode and the
        // same data-pointer/address fields as Read, so a round-trip uses one
        // geometry. Reserved bytes stay zero.
        let sqe = write_sqe(
            0x0043,
            NamespaceId::FIRST,
            0x0000_0001_2345_6000,
            7,
            0x0000_0000_DEAD_9000,
        );
        assert_eq!(sqe.len(), NVME_SQE_LEN);
        assert_eq!(sqe[NVME_SQE_OPC_OFFSET], NVME_IO_OPC_WRITE);
        assert_eq!(
            u16::from_le_bytes([sqe[NVME_SQE_CID_OFFSET], sqe[NVME_SQE_CID_OFFSET + 1]]),
            0x0043
        );
        assert_eq!(
            u32::from_le_bytes(
                sqe[NVME_SQE_NSID_OFFSET..NVME_SQE_NSID_OFFSET + 4]
                    .try_into()
                    .unwrap()
            ),
            1
        );
        let cdw10 = u32::from_le_bytes(
            sqe[NVME_SQE_CDW10_OFFSET..NVME_SQE_CDW10_OFFSET + 4]
                .try_into()
                .unwrap(),
        );
        let cdw11 = u32::from_le_bytes(
            sqe[NVME_SQE_CDW11_OFFSET..NVME_SQE_CDW11_OFFSET + 4]
                .try_into()
                .unwrap(),
        );
        assert_eq!(cdw10, 0x2345_6000);
        assert_eq!(cdw11, 0x0000_0001);
        let cdw12 = u32::from_le_bytes(
            sqe[NVME_SQE_CDW12_OFFSET..NVME_SQE_CDW12_OFFSET + 4]
                .try_into()
                .unwrap(),
        );
        assert_eq!(cdw12, 7);
        let mut prp1 = [0u8; 8];
        prp1.copy_from_slice(&sqe[NVME_SQE_PRP1_OFFSET..NVME_SQE_PRP1_OFFSET + 8]);
        assert_eq!(u64::from_le_bytes(prp1), 0x0000_0000_DEAD_9000);
        let reserved: usize = sqe
            .iter()
            .enumerate()
            .filter(|(i, &b)| b != 0 && !matches!(*i, 0 | 2 | 3 | 4..=7 | 24..=31 | 40..=51))
            .count();
        assert_eq!(reserved, 0);
    }

    #[test]
    fn measure_io_submits_counts_bytes_and_ticks() {
        // S13 slice 6: the timed-burst helper submits exactly `iterations`
        // times, reports `iterations * bytes_per_command`, and uses the clock
        // delta as `elapsed`.
        let mut submitted = std::vec::Vec::new();
        let mut ticks = 100u64;
        let mut clock = || {
            let now = ticks;
            ticks += 7;
            now
        };
        let bench = measure_io_submits(
            4,
            512,
            |i| {
                submitted.push(i);
                Ok(())
            },
            &mut clock,
        )
        .unwrap();
        assert_eq!(submitted, std::vec![0, 1, 2, 3]);
        assert_eq!(bench.iterations, 4);
        assert_eq!(bench.bytes, 2048);
        // Two clock reads only: start returns 100, end returns 107.
        assert_eq!(bench.elapsed, 7);
        assert_eq!(bench.rate_per_1000_ticks(), 2048 * 1000 / 7);
    }

    #[test]
    fn measure_io_submits_aborts_on_first_error_and_zero_run_is_empty() {
        let mut calls = 0u32;
        let err = measure_io_submits(
            5,
            512,
            |_| {
                calls += 1;
                if calls == 2 {
                    Err(NvmeError::CompletionStatus)
                } else {
                    Ok(())
                }
            },
            || 1,
        );
        assert_eq!(err, Err(NvmeError::CompletionStatus));
        assert_eq!(calls, 2);

        let empty = measure_io_submits(0, 512, |_| Ok(()), || 1).unwrap();
        assert_eq!(empty.iterations, 0);
        assert_eq!(empty.bytes, 0);
        assert_eq!(empty.elapsed, 0);
        assert_eq!(empty.rate_per_1000_ticks(), 0);
    }

    #[test]
    fn io_queue_doorbells_scale_by_qid_and_stride() {
        let caps = ControllerCapabilities {
            mqes: 0x3FF,
            doorbell_stride: 4,
            mpsmin: 0,
        };
        let qid = IoQueueId::new(1).expect("qid 1 valid");
        assert_eq!(caps.io_sq_tail_doorbell(qid), 0x1000 + 8);
        assert_eq!(caps.io_cq_head_doorbell(qid), 0x1000 + 12);
        let qid3 = IoQueueId::new(3).expect("qid 3 valid");
        assert_eq!(caps.io_sq_tail_doorbell(qid3), 0x1000 + 24);
        assert_eq!(caps.io_cq_head_doorbell(qid3), 0x1000 + 28);
        let wide = ControllerCapabilities {
            mqes: 0x3FF,
            doorbell_stride: 8,
            mpsmin: 0,
        };
        assert_eq!(wide.io_sq_tail_doorbell(qid), 0x1000 + 16);
        assert_eq!(wide.io_cq_head_doorbell(qid), 0x1000 + 24);
    }

    #[test]
    fn io_queue_new_rejects_frames_shorter_than_geometry() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = IoQueueGeometry::new(8, cc, 0x3FF).unwrap();
        let caps = ControllerCapabilities {
            mqes: 0x3FF,
            doorbell_stride: 4,
            mpsmin: 0,
        };
        let qid = IoQueueId::new(1).expect("qid 1 valid");
        let mut short_sq = [0u8; 8 * NVME_SQE_LEN - 1];
        let mut cq = [0u8; 8 * NVME_CQE_LEN];
        assert_eq!(
            IoQueue::new(&mut short_sq, &mut cq, geometry, &caps, qid).err(),
            Some(NvmeError::QueueFrameTooSmall)
        );
        let mut sq = [0u8; 8 * NVME_SQE_LEN];
        let mut short_cq = [0u8; 8 * NVME_CQE_LEN - 1];
        assert_eq!(
            IoQueue::new(&mut sq, &mut short_cq, geometry, &caps, qid).err(),
            Some(NvmeError::QueueFrameTooSmall)
        );
        let mut sq = [0u8; 8 * NVME_SQE_LEN];
        let mut cq = [0u8; 8 * NVME_CQE_LEN];
        let queue = IoQueue::new(&mut sq, &mut cq, geometry, &caps, qid).unwrap();
        assert_eq!(queue.qid(), qid);
    }

    #[test]
    fn create_io_commands_program_geometry_qsize_into_cdw10() {
        // REVIEW #1196 F1: the encoders consume the validated geometry, so the
        // QSIZE that reaches the wire is exactly the depth the frame was sized
        // for and a caller cannot supply a mismatched raw value.
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let qid = IoQueueId::new(1).expect("qid 1 valid");
        let cqid = IoQueueId::new(1).expect("cqid 1 valid");
        for depth in [2u16, 64, 256] {
            let geometry = IoQueueGeometry::new(depth, cc, 0x3FF).expect("geometry");
            let cq = create_io_cq_sqe(0, 0, qid, &geometry, 0, false);
            let cq_qsize = u32::from_le_bytes(
                cq[NVME_SQE_CDW10_OFFSET..NVME_SQE_CDW10_OFFSET + 4]
                    .try_into()
                    .unwrap(),
            ) & 0xFFFF;
            assert_eq!(cq_qsize, u32::from(geometry.qsize_zero_based));
            assert_eq!(geometry.qsize_zero_based, depth - 1);

            let sq = create_io_sq_sqe(0, 0, qid, &geometry, cqid, 0);
            let sq_qsize = u32::from_le_bytes(
                sq[NVME_SQE_CDW10_OFFSET..NVME_SQE_CDW10_OFFSET + 4]
                    .try_into()
                    .unwrap(),
            ) & 0xFFFF;
            assert_eq!(sq_qsize, u32::from(geometry.qsize_zero_based));
        }
    }

    /// Controller that "DMAs" a canned completion into the caller's CQ when the
    /// I/O SQ-tail doorbell is rung, and records every I/O doorbell value.
    struct IoController {
        cap: u64,
        cq: *mut u8,
        qid: IoQueueId,
        status_field: u16,
        cid_echo: u16,
        phase: bool,
        depth: u16,
        cq_slot: u16,
        complete: bool,
        fail_sq_doorbell: bool,
        fail_cq_doorbell: bool,
        sq_tail_writes: std::vec::Vec<(u32, u16)>,
        cq_head_writes: std::vec::Vec<(u32, u16)>,
    }

    impl IoController {
        fn new(cq: *mut u8, qid: IoQueueId) -> Self {
            Self {
                cap: 0x03FF,
                cq,
                qid,
                status_field: 0,
                cid_echo: 1,
                phase: true,
                depth: 16,
                cq_slot: 0,
                complete: true,
                fail_sq_doorbell: false,
                fail_cq_doorbell: false,
                sq_tail_writes: std::vec::Vec::new(),
                cq_head_writes: std::vec::Vec::new(),
            }
        }

        fn sq_doorbell(&self) -> u32 {
            ControllerCapabilities::from_cap(self.cap).io_sq_tail_doorbell(self.qid)
        }

        fn cq_doorbell(&self) -> u32 {
            ControllerCapabilities::from_cap(self.cap).io_cq_head_doorbell(self.qid)
        }
    }

    impl provider_sealed::Sealed for IoController {}

    impl Mmio for IoController {
        const SOURCE: NvmeSource = NvmeSource::Fixture;

        fn read_u32(&self, _offset: u32) -> Option<u32> {
            None
        }

        fn read_u64(&self, offset: u32) -> Option<u64> {
            match offset {
                NVME_REG_CAP => Some(self.cap),
                _ => None,
            }
        }
    }

    impl MmioWrite for IoController {
        fn write_u32(&mut self, offset: u32, value: u32) -> bool {
            if offset == self.sq_doorbell() {
                if self.fail_sq_doorbell {
                    return false;
                }
                self.sq_tail_writes.push((offset, value as u16));
                if self.complete {
                    let entry = cqe(self.cid_echo, self.status_field, self.phase);
                    // SAFETY: test-only; `cq` was captured from a buffer that
                    // outlives the queue and is not reallocated during the call.
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            entry.as_ptr(),
                            self.cq.add(usize::from(self.cq_slot) * NVME_CQE_LEN),
                            NVME_CQE_LEN,
                        );
                    }
                    self.cq_slot = (self.cq_slot + 1) % self.depth;
                    if self.cq_slot == 0 {
                        self.phase = !self.phase;
                    }
                }
                true
            } else if offset == self.cq_doorbell() {
                if self.fail_cq_doorbell {
                    return false;
                }
                self.cq_head_writes.push((offset, value as u16));
                true
            } else {
                false
            }
        }
    }

    fn io_queue_fixture(
        depth: u16,
        sq: &mut [u8],
        cq: &mut [u8],
    ) -> (IoQueueGeometry, ControllerCapabilities, IoQueueId) {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = IoQueueGeometry::new(depth, cc, 0x3FF).expect("geometry");
        let caps = ControllerCapabilities::from_cap(0x03FF);
        let qid = IoQueueId::new(1).expect("qid 1 valid");
        // Enforce that the fixture arrays match the geometry.
        assert!(geometry.fits(sq, cq));
        (geometry, caps, qid)
    }

    #[test]
    fn io_queue_submit_writes_slot_rings_tail_and_consumes_completion() {
        let mut sq = [0u8; 4 * NVME_SQE_LEN];
        let mut cq = [0u8; 4 * NVME_CQE_LEN];
        let (geometry, caps, qid) = io_queue_fixture(4, &mut sq, &mut cq);
        let mut c = IoController::new(cq.as_mut_ptr(), qid);
        c.depth = 4;

        {
            let mut queue = IoQueue::new(&mut sq, &mut cq, geometry, &caps, qid).unwrap();

            c.cid_echo = 7;
            let done = queue
                .submit(&mut c, &read_sqe(7, NamespaceId::FIRST, 0, 0, 0x2000), 7, 8)
                .unwrap();
            assert_eq!(done.command_id, 7);
            assert!(done.succeeded());

            c.cid_echo = 8;
            queue
                .submit(&mut c, &read_sqe(8, NamespaceId::FIRST, 1, 0, 0x3000), 8, 8)
                .unwrap();
        }

        let cid_at = |slot: usize| {
            u16::from_le_bytes([
                sq[slot * NVME_SQE_LEN + NVME_SQE_CID_OFFSET],
                sq[slot * NVME_SQE_LEN + NVME_SQE_CID_OFFSET + 1],
            ])
        };
        assert_eq!(cid_at(0), 7);
        assert_eq!(cid_at(1), 8);
        assert_eq!(sq[0], NVME_IO_OPC_READ);
        assert_eq!(
            c.sq_tail_writes,
            std::vec![(c.sq_doorbell(), 1), (c.sq_doorbell(), 2)]
        );
        assert_eq!(
            c.cq_head_writes,
            std::vec![(c.cq_doorbell(), 1), (c.cq_doorbell(), 2)]
        );
    }

    #[test]
    fn io_queue_wraps_tail_phase_and_reuses_slot_zero() {
        let mut sq = [0u8; 2 * NVME_SQE_LEN];
        let mut cq = [0u8; 2 * NVME_CQE_LEN];
        let (geometry, caps, qid) = io_queue_fixture(2, &mut sq, &mut cq);
        let mut c = IoController::new(cq.as_mut_ptr(), qid);
        c.depth = 2;

        {
            let mut queue = IoQueue::new(&mut sq, &mut cq, geometry, &caps, qid).unwrap();
            for cid in [1u16, 2, 3] {
                c.cid_echo = cid;
                queue
                    .submit(
                        &mut c,
                        &read_sqe(cid, NamespaceId::FIRST, 0, 0, 0x2000),
                        cid,
                        8,
                    )
                    .unwrap();
            }
        }

        // Tail and CQ head both wrap 0 -> 1 -> 0 -> 1 and the third command
        // recycles SQ slot 0, proving the consumer phase flipped.
        assert_eq!(
            c.sq_tail_writes
                .iter()
                .map(|(_, v)| *v)
                .collect::<std::vec::Vec<_>>(),
            std::vec![1, 0, 1]
        );
        assert_eq!(
            c.cq_head_writes
                .iter()
                .map(|(_, v)| *v)
                .collect::<std::vec::Vec<_>>(),
            std::vec![1, 0, 1]
        );
        assert_eq!(
            u16::from_le_bytes([sq[NVME_SQE_CID_OFFSET], sq[NVME_SQE_CID_OFFSET + 1]]),
            3
        );
    }

    #[test]
    fn io_queue_timeout_poisons_and_rejects_further_submits() {
        let mut sq = [0u8; 4 * NVME_SQE_LEN];
        let mut cq = [0u8; 4 * NVME_CQE_LEN];
        let (geometry, caps, qid) = io_queue_fixture(4, &mut sq, &mut cq);
        let mut c = IoController::new(cq.as_mut_ptr(), qid);
        c.complete = false;

        let mut queue = IoQueue::new(&mut sq, &mut cq, geometry, &caps, qid).unwrap();
        assert_eq!(
            queue.submit(&mut c, &read_sqe(1, NamespaceId::FIRST, 0, 0, 0x2000), 1, 4),
            Err(NvmeError::CompletionTimeout)
        );
        assert_eq!(
            queue.submit(&mut c, &read_sqe(2, NamespaceId::FIRST, 0, 0, 0x2000), 2, 4),
            Err(NvmeError::QueuePoisoned)
        );
        // The poison short-circuits before ringing a second tail doorbell.
        assert_eq!(c.sq_tail_writes.len(), 1);
    }

    #[test]
    fn io_queue_wrong_cid_is_malformed_and_poisons() {
        let mut sq = [0u8; 4 * NVME_SQE_LEN];
        let mut cq = [0u8; 4 * NVME_CQE_LEN];
        let (geometry, caps, qid) = io_queue_fixture(4, &mut sq, &mut cq);
        let mut c = IoController::new(cq.as_mut_ptr(), qid);
        c.cid_echo = 9;

        let mut queue = IoQueue::new(&mut sq, &mut cq, geometry, &caps, qid).unwrap();
        assert_eq!(
            queue.submit(&mut c, &read_sqe(1, NamespaceId::FIRST, 0, 0, 0x2000), 1, 8),
            Err(NvmeError::CompletionMalformed)
        );
        assert_eq!(
            queue.submit(&mut c, &read_sqe(2, NamespaceId::FIRST, 0, 0, 0x2000), 2, 8),
            Err(NvmeError::QueuePoisoned)
        );
    }

    #[test]
    fn io_queue_nonzero_status_returns_status_but_stays_reusable() {
        let mut sq = [0u8; 4 * NVME_SQE_LEN];
        let mut cq = [0u8; 4 * NVME_CQE_LEN];
        let (geometry, caps, qid) = io_queue_fixture(4, &mut sq, &mut cq);
        let mut c = IoController::new(cq.as_mut_ptr(), qid);

        let mut queue = IoQueue::new(&mut sq, &mut cq, geometry, &caps, qid).unwrap();
        c.cid_echo = 1;
        c.status_field = 0x2;
        assert_eq!(
            queue.submit(&mut c, &read_sqe(1, NamespaceId::FIRST, 0, 0, 0x2000), 1, 8),
            Err(NvmeError::CompletionStatus)
        );

        // A coherently consumed non-zero status does not poison: the next
        // command reuses the next slot and completes normally.
        c.cid_echo = 2;
        c.status_field = 0;
        let done = queue
            .submit(&mut c, &read_sqe(2, NamespaceId::FIRST, 1, 0, 0x3000), 2, 8)
            .unwrap();
        assert_eq!(done.command_id, 2);
        assert_eq!(c.sq_tail_writes.len(), 2);
    }

    #[test]
    fn io_queue_unwritable_tail_doorbell_is_reusable_but_cq_failure_poisons() {
        let mut sq = [0u8; 4 * NVME_SQE_LEN];
        let mut cq = [0u8; 4 * NVME_CQE_LEN];
        let (geometry, caps, qid) = io_queue_fixture(4, &mut sq, &mut cq);
        let mut c = IoController::new(cq.as_mut_ptr(), qid);
        c.fail_sq_doorbell = true;

        let mut queue = IoQueue::new(&mut sq, &mut cq, geometry, &caps, qid).unwrap();
        assert_eq!(
            queue.submit(&mut c, &read_sqe(1, NamespaceId::FIRST, 0, 0, 0x2000), 1, 8),
            Err(NvmeError::UnwritableRegisters)
        );
        // The tail never advanced, so the queue is still usable at slot 0.
        c.fail_sq_doorbell = false;
        c.cid_echo = 1;
        queue
            .submit(&mut c, &read_sqe(1, NamespaceId::FIRST, 0, 0, 0x2000), 1, 8)
            .unwrap();

        // A failed CQ-head doorbell comes after a consumed completion, so it
        // poisons rather than silently lose the acknowledgement.
        c.fail_cq_doorbell = true;
        c.cid_echo = 2;
        assert_eq!(
            queue.submit(&mut c, &read_sqe(2, NamespaceId::FIRST, 0, 0, 0x2000), 2, 8),
            Err(NvmeError::UnwritableRegisters)
        );
        assert_eq!(
            queue.submit(&mut c, &read_sqe(3, NamespaceId::FIRST, 0, 0, 0x2000), 3, 8),
            Err(NvmeError::QueuePoisoned)
        );
    }

    struct QueueController {
        cc: u32,
        aqa_ok: bool,
        writes: std::vec::Vec<(u32, u32)>,
    }

    impl QueueController {
        fn new(cc: u32) -> Self {
            Self {
                cc,
                aqa_ok: true,
                writes: std::vec::Vec::new(),
            }
        }
    }

    impl provider_sealed::Sealed for QueueController {}
    impl Mmio for QueueController {
        const SOURCE: NvmeSource = NvmeSource::Fixture;

        fn read_u32(&self, offset: u32) -> Option<u32> {
            match offset {
                NVME_REG_CC => Some(self.cc),
                NVME_REG_CSTS => Some(0),
                _ => None,
            }
        }

        fn read_u64(&self, offset: u32) -> Option<u64> {
            match offset {
                NVME_REG_CAP => Some(0x03FF),
                _ => None,
            }
        }
    }

    impl MmioWrite for QueueController {
        fn write_u32(&mut self, offset: u32, value: u32) -> bool {
            if offset == NVME_REG_AQA && !self.aqa_ok {
                return false;
            }
            self.writes.push((offset, value));
            true
        }
    }

    fn cqe(cid: u16, status_field: u16, phase: bool) -> [u8; NVME_CQE_LEN] {
        let mut entry = [0u8; NVME_CQE_LEN];
        entry[NVME_CQE_CID_OFFSET..NVME_CQE_CID_OFFSET + 2].copy_from_slice(&cid.to_le_bytes());
        let phase_bit = if phase { NVME_CQE_PHASE_BIT } else { 0 };
        let status = (status_field << NVME_CQE_STATUS_SHIFT) | phase_bit;
        entry[NVME_CQE_STATUS_OFFSET..NVME_CQE_STATUS_OFFSET + 2]
            .copy_from_slice(&status.to_le_bytes());
        entry
    }

    #[test]
    fn completion_queue_starts_at_phase_one() {
        let cq = AdminCompletionQueue::new(4).unwrap();
        assert!(cq.phase());
        assert_eq!(cq.head(), 0);
    }

    #[test]
    fn completion_queue_rejects_previous_phase_entry() {
        let mut cq = AdminCompletionQueue::new(4).unwrap();
        assert_eq!(cq.take(&cqe(7, 0, false)).unwrap(), None);
        let done = cq.take(&cqe(7, 0, true)).unwrap().unwrap();
        assert_eq!(done.command_id, 7);
        assert!(done.succeeded());
        assert!(done.phase);
        assert_eq!(cq.head(), 1);
    }

    #[test]
    fn completion_queue_flips_phase_when_head_wraps() {
        let mut cq = AdminCompletionQueue::new(2).unwrap();
        assert!(cq.take(&cqe(1, 0, true)).unwrap().is_some());
        assert!(cq.take(&cqe(2, 0, true)).unwrap().is_some());
        assert_eq!(cq.head(), 0);
        assert!(!cq.phase());
        assert_eq!(cq.take(&cqe(3, 0, true)).unwrap(), None);
        assert_eq!(cq.take(&cqe(3, 0, false)).unwrap().unwrap().command_id, 3);
    }

    #[test]
    fn completion_queue_rejects_zero_depth_and_short_entry() {
        assert_eq!(AdminCompletionQueue::new(0), Err(NvmeError::BadQueueDepth));
        let mut cq = AdminCompletionQueue::new(4).unwrap();
        assert_eq!(
            cq.take(&[0u8; NVME_CQE_LEN - 1]),
            Err(NvmeError::CompletionMalformed)
        );
    }

    #[test]
    fn completion_status_code_ignores_phase_bit() {
        let ok = AdminCompletionQueue::new(4)
            .unwrap()
            .take(&cqe(1, 0, true))
            .unwrap()
            .unwrap();
        assert!(ok.succeeded());
        assert_eq!(ok.status_code(), 0);
        let bad = AdminCompletionQueue::new(4)
            .unwrap()
            .take(&cqe(1, 0x123, true))
            .unwrap()
            .unwrap();
        assert!(!bad.succeeded());
        assert_eq!(bad.status_code(), 0x123);
    }

    #[test]
    fn program_admin_queues_writes_registers_in_spec_order() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = AdminQueueGeometry::new(16, cc, 0x03FF).unwrap();
        let mut c = QueueController::new(cc);
        program_admin_queues(
            &mut c,
            &geometry,
            0x0000_0001_2345_6000,
            0x0000_0002_3456_7000,
        )
        .unwrap();
        assert_eq!(
            c.writes,
            std::vec![
                (NVME_REG_AQA, 0x000F_000F),
                (NVME_REG_ASQ, 0x2345_6000),
                (NVME_REG_ASQ + 4, 0x0000_0001),
                (NVME_REG_ACQ, 0x3456_7000),
                (NVME_REG_ACQ + 4, 0x0000_0002),
            ]
        );
    }

    #[test]
    fn program_admin_queues_refuses_enabled_controller_without_writing() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = AdminQueueGeometry::new(16, cc, 0x03FF).unwrap();
        let mut c = QueueController::new(cc | NVME_CC_EN);
        assert_eq!(
            program_admin_queues(&mut c, &geometry, 0x1000, 0x2000),
            Err(NvmeError::ControllerEnabled)
        );
        assert!(c.writes.is_empty());
    }

    #[test]
    fn program_admin_queues_requires_page_aligned_nonzero_bases() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = AdminQueueGeometry::new(16, cc, 0x03FF).unwrap();
        let mut c = QueueController::new(cc);
        assert_eq!(
            program_admin_queues(&mut c, &geometry, 0, 0x2000),
            Err(NvmeError::BadQueueAddress)
        );
        assert_eq!(
            program_admin_queues(&mut c, &geometry, 0x1000, 0x2001),
            Err(NvmeError::BadQueueAddress)
        );
        assert!(c.writes.is_empty());
    }

    #[test]
    fn program_admin_queues_fails_closed_when_aqa_unwritable() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = AdminQueueGeometry::new(16, cc, 0x03FF).unwrap();
        let mut c = QueueController::new(cc);
        c.aqa_ok = false;
        assert_eq!(
            program_admin_queues(&mut c, &geometry, 0x1000, 0x2000),
            Err(NvmeError::UnwritableRegisters)
        );
        assert!(c.writes.is_empty());
    }

    /// A controller that behaves like real hardware for the enable sequence:
    /// `CSTS.RDY` follows `CC.EN`, and the queue registers are writable only
    /// while `CC.EN` is clear. Every write is recorded in order so the live
    /// bring-up sequence (`disable -> program -> enable`) is observable.
    struct LiveOrderController {
        cc: u32,
        csts: u32,
        refuse: Option<u32>,
        writes: std::vec::Vec<(u32, u32)>,
    }

    impl LiveOrderController {
        fn new(enabled: bool) -> Self {
            let en = if enabled { NVME_CC_EN } else { 0 };
            let rdy = if enabled { NVME_CSTS_RDY } else { 0 };
            Self {
                cc: 0x0046_0000 | en,
                csts: rdy,
                refuse: None,
                writes: std::vec::Vec::new(),
            }
        }

        fn refusing(offset: u32) -> Self {
            let mut c = Self::new(true);
            c.refuse = Some(offset);
            c
        }
    }

    impl provider_sealed::Sealed for LiveOrderController {}
    impl Mmio for LiveOrderController {
        const SOURCE: NvmeSource = NvmeSource::Fixture;

        fn read_u32(&self, offset: u32) -> Option<u32> {
            match offset {
                NVME_REG_VS => Some(0x0001_0300),
                NVME_REG_CC => Some(self.cc),
                NVME_REG_CSTS => Some(self.csts),
                _ => None,
            }
        }

        fn read_u64(&self, offset: u32) -> Option<u64> {
            match offset {
                NVME_REG_CAP => Some(0x03FF),
                _ => None,
            }
        }
    }

    impl MmioWrite for LiveOrderController {
        fn write_u32(&mut self, offset: u32, value: u32) -> bool {
            if self.refuse == Some(offset) {
                return false;
            }
            if offset == NVME_REG_CC {
                if value & NVME_CC_EN != 0 {
                    self.csts |= NVME_CSTS_RDY;
                } else {
                    self.csts &= !NVME_CSTS_RDY;
                }
                self.cc = value;
            } else if matches!(offset, NVME_REG_AQA | NVME_REG_ASQ | NVME_REG_ACQ)
                || offset == NVME_REG_ASQ + 4
                || offset == NVME_REG_ACQ + 4
            {
                if self.cc & NVME_CC_EN != 0 {
                    return false;
                }
            } else {
                return false;
            }
            self.writes.push((offset, value));
            true
        }
    }

    #[test]
    fn live_bringup_disable_program_enable_orders_stages() {
        let cc_template = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = AdminQueueGeometry::new(16, cc_template, 0x03FF).unwrap();
        assert_eq!(geometry.cc, cc_template);
        let mut c = LiveOrderController::new(true);

        let after_enable = bring_up_admin(&mut c, &geometry, 0x1000, 0x2000, 8).unwrap();
        assert_ne!(after_enable.cc & NVME_CC_EN, 0);
        assert_ne!(after_enable.csts & NVME_CSTS_RDY, 0);

        assert_eq!(
            c.writes,
            std::vec![
                (NVME_REG_CC, cc_template),
                (NVME_REG_AQA, 0x000F_000F),
                (NVME_REG_ASQ, 0x1000),
                (NVME_REG_ASQ + 4, 0),
                (NVME_REG_ACQ, 0x2000),
                (NVME_REG_ACQ + 4, 0),
                (NVME_REG_CC, geometry.cc | NVME_CC_EN),
            ]
        );
    }

    #[test]
    fn bring_up_admin_fails_closed_before_programming_when_disable_fails() {
        let cc_template = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = AdminQueueGeometry::new(16, cc_template, 0x03FF).unwrap();
        let mut c = LiveOrderController::new(true);
        c.csts |= NVME_CSTS_CFS;

        assert_eq!(
            bring_up_admin(&mut c, &geometry, 0x1000, 0x2000, 8),
            Err(NvmeError::ControllerFatal)
        );
        assert!(c.writes.is_empty());
    }

    #[test]
    fn bring_up_admin_fails_closed_before_enable_when_queue_programming_fails() {
        let cc_template = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = AdminQueueGeometry::new(16, cc_template, 0x03FF).unwrap();
        let mut c = LiveOrderController::refusing(NVME_REG_AQA);

        assert_eq!(
            bring_up_admin(&mut c, &geometry, 0x1000, 0x2000, 8),
            Err(NvmeError::UnwritableRegisters)
        );
        assert_eq!(c.writes, std::vec![(NVME_REG_CC, cc_template)]);
        assert_eq!(c.cc & NVME_CC_EN, 0);
    }

    #[test]
    fn bring_up_admin_fails_closed_on_mid_queue_register_refusal() {
        let cc_template = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = AdminQueueGeometry::new(16, cc_template, 0x03FF).unwrap();

        // ASQ high half refuses after AQA + ASQ low landed: ACQ is never
        // attempted, so a partial ASQ program cannot leave a half-set pointer
        // that a later enable would latch.
        let mut c = LiveOrderController::refusing(NVME_REG_ASQ + 4);
        assert_eq!(
            bring_up_admin(&mut c, &geometry, 0x1000, 0x2000, 8),
            Err(NvmeError::UnwritableRegisters)
        );
        assert_eq!(
            c.writes,
            std::vec![
                (NVME_REG_CC, cc_template),
                (NVME_REG_AQA, 0x000F_000F),
                (NVME_REG_ASQ, 0x1000),
            ]
        );
        assert_eq!(c.cc & NVME_CC_EN, 0);

        // ACQ low refuses after both ASQ halves landed: ACQ high is never
        // attempted.
        let mut c = LiveOrderController::refusing(NVME_REG_ACQ);
        assert_eq!(
            bring_up_admin(&mut c, &geometry, 0x1000, 0x2000, 8),
            Err(NvmeError::UnwritableRegisters)
        );
        assert_eq!(
            c.writes,
            std::vec![
                (NVME_REG_CC, cc_template),
                (NVME_REG_AQA, 0x000F_000F),
                (NVME_REG_ASQ, 0x1000),
                (NVME_REG_ASQ + 4, 0),
            ]
        );
        assert_eq!(c.cc & NVME_CC_EN, 0);
    }

    #[test]
    fn bring_up_admin_from_disabled_controller_skips_leading_cc_write() {
        let cc_template = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = AdminQueueGeometry::new(16, cc_template, 0x03FF).unwrap();
        let mut c = LiveOrderController::new(false);

        let after_enable = bring_up_admin(&mut c, &geometry, 0x1000, 0x2000, 8).unwrap();
        assert_ne!(after_enable.cc & NVME_CC_EN, 0);
        assert_ne!(after_enable.csts & NVME_CSTS_RDY, 0);

        assert_eq!(
            c.writes,
            std::vec![
                (NVME_REG_AQA, 0x000F_000F),
                (NVME_REG_ASQ, 0x1000),
                (NVME_REG_ASQ + 4, 0),
                (NVME_REG_ACQ, 0x2000),
                (NVME_REG_ACQ + 4, 0),
                (NVME_REG_CC, geometry.cc | NVME_CC_EN),
            ]
        );
    }

    /// MMIO shim that counts `CAP` reads so the single-read contract is pinned.
    struct CapCounter {
        cap: u64,
        reads: std::cell::Cell<u32>,
    }

    impl CapCounter {
        fn new(cap: u64) -> Self {
            Self {
                cap,
                reads: std::cell::Cell::new(0),
            }
        }
    }

    impl provider_sealed::Sealed for CapCounter {}
    impl Mmio for CapCounter {
        const SOURCE: NvmeSource = NvmeSource::Fixture;

        fn read_u32(&self, _offset: u32) -> Option<u32> {
            None
        }

        fn read_u64(&self, offset: u32) -> Option<u64> {
            if offset == NVME_REG_CAP {
                self.reads.set(self.reads.get() + 1);
                Some(self.cap)
            } else {
                None
            }
        }
    }

    /// MMIO shim that serves valid `VS`/`CC`/`CSTS` while counting `CAP` reads,
    /// so the single-read contract can be pinned through the real `discover`
    /// call site (REVIEW #1088).
    struct CountingController {
        cap: u64,
        reads: std::cell::Cell<u32>,
    }

    impl CountingController {
        fn new(cap: u64) -> Self {
            Self {
                cap,
                reads: std::cell::Cell::new(0),
            }
        }
    }

    impl provider_sealed::Sealed for CountingController {}
    impl Mmio for CountingController {
        const SOURCE: NvmeSource = NvmeSource::Fixture;

        fn read_u32(&self, offset: u32) -> Option<u32> {
            match offset {
                NVME_REG_VS => Some(0x0001_0300),
                NVME_REG_CC => Some(0x0046_0000),
                NVME_REG_CSTS => Some(0x1),
                _ => None,
            }
        }

        fn read_u64(&self, offset: u32) -> Option<u64> {
            if offset == NVME_REG_CAP {
                self.reads.set(self.reads.get() + 1);
                Some(self.cap)
            } else {
                None
            }
        }
    }

    #[test]
    fn discover_reads_cap_exactly_once() {
        let mmio = CountingController::new(0x03FF | (2u64 << NVME_CAP_DSTRD_SHIFT));
        let found = discover(&good_ecam(), &mmio, &good_identify()).unwrap();
        assert_eq!(
            mmio.reads.get(),
            1,
            "discover must read CAP exactly once (single-read geometry)"
        );
        assert_eq!(found.identify.mqes, 0x03FF);
    }

    #[test]
    fn read_controller_cap_reads_cap_once_and_derives_stride() {
        let cap = 0x03FF | (2u64 << NVME_CAP_DSTRD_SHIFT);
        let mmio = CapCounter::new(cap);
        let caps = read_controller_cap(&mmio).unwrap();
        assert_eq!(mmio.reads.get(), 1, "CAP must be read exactly once");
        assert_eq!(caps.mqes, 0x03FF);
        assert_eq!(caps.doorbell_stride, 4 << 2);
        assert_eq!(caps.admin_sq_tail_doorbell(), NVME_SQ0_TAIL_DOORBELL);
        assert_eq!(
            caps.admin_cq_head_doorbell(),
            NVME_SQ0_TAIL_DOORBELL + (4 << 2)
        );
    }

    #[test]
    fn read_controller_cap_fails_closed_when_cap_unreadable() {
        struct NoCap;
        impl provider_sealed::Sealed for NoCap {}
        impl Mmio for NoCap {
            const SOURCE: NvmeSource = NvmeSource::Fixture;

            fn read_u32(&self, _offset: u32) -> Option<u32> {
                None
            }
            fn read_u64(&self, _offset: u32) -> Option<u64> {
                None
            }
        }
        assert_eq!(
            read_controller_cap(&NoCap),
            Err(NvmeError::UnreadableRegisters)
        );
    }

    #[test]
    fn read_controller_cap_decodes_mpsmin() {
        // NVMe spec: MPSMIN is CAP bits 51:48. Use the literal bit so a wrong
        // shift constant cannot hide behind the decoder (#87 live regression).
        assert_eq!(NVME_CAP_MPSMIN_SHIFT, 48);
        let cap = 0x03FF | (1u64 << 48);
        assert_eq!(ControllerCapabilities::from_cap(cap).mpsmin, 1);
        assert_eq!(
            ControllerCapabilities::from_cap(0x03FF).mpsmin,
            0,
            "MPSMIN=0 is the only supported minimum page size"
        );
        assert_eq!(
            ControllerCapabilities::from_cap(0x03FF | (1u64 << 16)).mpsmin,
            0,
            "CQR (bit 16) must not be misread as MPSMIN"
        );
    }

    #[test]
    fn read_controller_cap_rejects_nonzero_mpsmin() {
        // MPSMIN=1 means the controller's minimum host page is 8 KiB, so the
        // driver's 4 KiB queue alignment/paging would be wrong. Fail closed.
        let mmio = CapCounter::new(0x03FF | (1u64 << 48));
        assert_eq!(
            read_controller_cap(&mmio),
            Err(NvmeError::UnsupportedPageSize)
        );
        assert_eq!(mmio.reads.get(), 1, "CAP must be read exactly once");
    }

    #[test]
    fn discover_fails_closed_on_nonzero_mpsmin() {
        // The single-CAP decode/discover path must reject MPSMIN>0 rather than
        // return geometry built on a 4 KiB-only assumption.
        let mmio = CountingController::new(0x03FF | (1u64 << 48));
        assert_eq!(
            discover(&good_ecam(), &mmio, &good_identify()),
            Err(NvmeError::UnsupportedPageSize)
        );
        assert_eq!(
            mmio.reads.get(),
            1,
            "discover must read CAP exactly once before failing"
        );
    }

    #[test]
    fn zero_admin_queue_frames_zeroes_full_recycled_frames() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = AdminQueueGeometry::new(16, cc, 0x03FF).unwrap();
        assert_eq!(geometry.sq_bytes, 16 * NVME_SQE_LEN);
        assert_eq!(geometry.cq_bytes, 16 * NVME_CQE_LEN);

        // Frames as `FrameAllocator::alloc` leaves them on recycle: stale bytes.
        let mut asq = std::vec![0xA5u8; 4096];
        let mut acq = std::vec![0x5Au8; 4096];
        zero_admin_queue_frames(&mut asq, &mut acq, &geometry).unwrap();

        assert!(asq.iter().all(|&b| b == 0));
        assert!(acq.iter().all(|&b| b == 0));
        // The whole frame is cleared, not just the geometry's current bytes.
        assert!(asq[geometry.sq_bytes..].iter().all(|&b| b == 0));
        assert!(acq[geometry.cq_bytes..].iter().all(|&b| b == 0));
    }

    #[test]
    fn zero_admin_queue_frames_refuses_short_frame_without_writing() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = AdminQueueGeometry::new(16, cc, 0x03FF).unwrap();

        let mut asq = std::vec![0xA5u8; geometry.sq_bytes - 1];
        let mut acq = std::vec![0x5Au8; 4096];
        assert_eq!(
            zero_admin_queue_frames(&mut asq, &mut acq, &geometry),
            Err(NvmeError::QueueFrameTooSmall)
        );
        assert!(
            asq.iter().all(|&b| b == 0xA5),
            "short ASQ must be untouched"
        );
        assert!(
            acq.iter().all(|&b| b == 0x5A),
            "a refusal must not touch the ACQ"
        );
    }

    #[test]
    fn ring_admin_sq_writes_tail_and_rejects_out_of_range() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let mut c = QueueController::new(cc);
        ring_admin_sq(&mut c, 3, 16).unwrap();
        assert_eq!(c.writes, std::vec![(NVME_SQ0_TAIL_DOORBELL, 3)]);
        let mut c = QueueController::new(cc);
        assert_eq!(ring_admin_sq(&mut c, 16, 16), Err(NvmeError::BadDoorbell));
        assert_eq!(ring_admin_sq(&mut c, 0, 0), Err(NvmeError::BadDoorbell));
        assert!(c.writes.is_empty());
    }

    /// Controller that "DMAs" a canned completion + identify payload into the
    /// caller-owned buffers when the SQ tail doorbell is rung.
    struct DmaController {
        cc: u32,
        csts: u32,
        cap: u64,
        acq: *mut u8,
        identify: *mut u8,
        payload: [u8; NVME_IDENTIFY_LEN],
        status_field: u16,
        cid_echo: u16,
        phase: bool,
        depth: u16,
        cq_slot: u16,
        complete: bool,
        fail_doorbell: bool,
        doorbell_writes: u32,
        cq_doorbell_writes: u32,
        sq_tail_values: std::vec::Vec<u16>,
        cq_head_values: std::vec::Vec<u16>,
    }

    impl DmaController {
        fn new(acq: *mut u8, identify: *mut u8, payload: [u8; NVME_IDENTIFY_LEN]) -> Self {
            Self {
                cc: NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4 | NVME_CC_EN,
                csts: NVME_CSTS_RDY,
                cap: 0x03FF,
                acq,
                identify,
                payload,
                status_field: 0,
                cid_echo: 1,
                phase: true,
                depth: 16,
                cq_slot: 0,
                complete: true,
                fail_doorbell: false,
                doorbell_writes: 0,
                cq_doorbell_writes: 0,
                sq_tail_values: std::vec::Vec::new(),
                cq_head_values: std::vec::Vec::new(),
            }
        }

        fn cq_head_doorbell(&self) -> u32 {
            NVME_SQ0_TAIL_DOORBELL
                + (4u32 << ((self.cap & NVME_CAP_DSTRD_MASK) >> NVME_CAP_DSTRD_SHIFT))
        }
    }

    impl provider_sealed::Sealed for DmaController {}

    impl Mmio for DmaController {
        const SOURCE: NvmeSource = NvmeSource::Fixture;

        fn read_u32(&self, offset: u32) -> Option<u32> {
            match offset {
                NVME_REG_VS => Some(0x0001_0300),
                NVME_REG_CC => Some(self.cc),
                NVME_REG_CSTS => Some(self.csts),
                _ => None,
            }
        }

        fn read_u64(&self, offset: u32) -> Option<u64> {
            match offset {
                NVME_REG_CAP => Some(self.cap),
                _ => None,
            }
        }
    }

    impl MmioWrite for DmaController {
        fn write_u32(&mut self, offset: u32, value: u32) -> bool {
            match offset {
                NVME_REG_CC => {
                    self.cc = value;
                    if value & NVME_CC_EN != 0 {
                        self.csts |= NVME_CSTS_RDY;
                    } else {
                        self.csts &= !NVME_CSTS_RDY;
                    }
                    true
                }
                NVME_REG_AQA | NVME_REG_ASQ | NVME_REG_ACQ => true,
                offset if offset == NVME_REG_ASQ + 4 || offset == NVME_REG_ACQ + 4 => true,
                NVME_SQ0_TAIL_DOORBELL => {
                    if self.fail_doorbell {
                        return false;
                    }
                    self.doorbell_writes += 1;
                    self.sq_tail_values.push(value as u16);
                    if self.complete {
                        let entry = cqe(self.cid_echo, self.status_field, self.phase);
                        // Slot-indexed completion, as a real controller posts to
                        // its own advancing CQ write pointer (S13 slice 3).
                        let dst = unsafe { self.acq.add(usize::from(self.cq_slot) * NVME_CQE_LEN) };
                        // SAFETY: test-only; `acq`/`identify` were captured from
                        // buffers that outlive this call and are not reallocated.
                        unsafe {
                            core::ptr::copy_nonoverlapping(entry.as_ptr(), dst, NVME_CQE_LEN);
                            core::ptr::copy_nonoverlapping(
                                self.payload.as_ptr(),
                                self.identify,
                                NVME_IDENTIFY_LEN,
                            );
                        }
                        self.cq_slot = (self.cq_slot + 1) % self.depth;
                        if self.cq_slot == 0 {
                            self.phase = !self.phase;
                        }
                    }
                    true
                }
                offset if offset == self.cq_head_doorbell() => {
                    self.cq_doorbell_writes += 1;
                    self.cq_head_values.push(value as u16);
                    true
                }
                _ => false,
            }
        }
    }

    #[test]
    fn admin_identify_controller_submits_and_parses_payload() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = AdminQueueGeometry::new(16, cc, 0x03FF).unwrap();
        let mut asq = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut acq = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut identify = std::vec![0u8; NVME_IDENTIFY_LEN];
        let identify_ptr = identify.as_ptr() as u64;
        let mut c = DmaController::new(acq.as_mut_ptr(), identify.as_mut_ptr(), good_identify());
        let found = admin_identify_controller(
            &mut c,
            AdminQueueBuffers {
                asq: &mut asq,
                acq: &mut acq,
                identify: &mut identify,
            },
            &geometry,
            0x03FF,
            1,
            8,
        )
        .unwrap();
        assert_eq!(found.serial_str(), "BASEOFAKE12345678901");
        assert_eq!(
            found.model_str(),
            "BASEO-NVME-FAKE-CONTROLLER-0123456789XYZ"
        );
        assert_eq!(found.vid, 0x1B36);
        assert_eq!(found.ssvid, 0x1B36);
        assert_eq!(found.mqes, 0x03FF);
        assert_eq!(found.mdts, 5);
        assert_eq!(c.doorbell_writes, 1);
        assert_eq!(asq[NVME_SQE_OPC_OFFSET], NVME_ADMIN_OPC_IDENTIFY);
        assert_eq!(
            u16::from_le_bytes([asq[NVME_SQE_CID_OFFSET], asq[NVME_SQE_CID_OFFSET + 1]]),
            1
        );
        let mut prp1 = [0u8; 8];
        prp1.copy_from_slice(&asq[NVME_SQE_PRP1_OFFSET..NVME_SQE_PRP1_OFFSET + 8]);
        assert_eq!(u64::from_le_bytes(prp1), identify_ptr);
    }

    #[test]
    fn admin_identify_controller_is_single_shot_slot_zero() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = AdminQueueGeometry::new(16, cc, 0x03FF).unwrap();
        let mut asq = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut acq = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut identify = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut c = DmaController::new(acq.as_mut_ptr(), identify.as_mut_ptr(), good_identify());
        admin_identify_controller(
            &mut c,
            AdminQueueBuffers {
                asq: &mut asq,
                acq: &mut acq,
                identify: &mut identify,
            },
            &geometry,
            0x03FF,
            1,
            8,
        )
        .unwrap();
        // Single-shot contract (REVIEW #1164 F1): exactly one SQ tail ring and
        // the CQ head doorbell is never advanced. If this ever flips, the
        // "Single-shot" docs and the slice-3 reusable-consumer work must land
        // together.
        assert_eq!(c.doorbell_writes, 1);
        assert_eq!(c.cq_doorbell_writes, 0);
        assert_eq!(asq[NVME_SQE_OPC_OFFSET], NVME_ADMIN_OPC_IDENTIFY);
    }

    #[test]
    fn live_sequence_disables_controller_before_admin_frames_go_out_of_scope() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = AdminQueueGeometry::new(16, cc, 0x03FF).unwrap();
        let mut asq = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut acq = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut identify = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut c = DmaController::new(acq.as_mut_ptr(), identify.as_mut_ptr(), good_identify());

        let after_enable = bring_up_admin(&mut c, &geometry, 0x1000, 0x2000, 8).unwrap();
        assert_ne!(after_enable.cc & NVME_CC_EN, 0, "bring-up must enable");
        admin_identify_controller(
            &mut c,
            AdminQueueBuffers {
                asq: &mut asq,
                acq: &mut acq,
                identify: &mut identify,
            },
            &geometry,
            0x03FF,
            1,
            8,
        )
        .unwrap();
        let after_disable = disable_controller(&mut c, 8).unwrap();

        // Board #93 invariant: after the single admin command, the controller
        // is disabled, so no enabled controller's `ASQ`/`ACQ` can point at
        // frames whose only owner was the (now returned) stack frame. If this
        // ever flips to "leave enabled", the reusable queue (persisted bases +
        // SQ-tail/CQ-consumer + CQ0HDBL) must land in the same change.
        assert_eq!(after_disable.cc & NVME_CC_EN, 0);
        assert_eq!(after_disable.csts & NVME_CSTS_RDY, 0);
    }

    #[test]
    fn admin_identify_controller_rejects_short_payload_buffer() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = AdminQueueGeometry::new(16, cc, 0x03FF).unwrap();
        let mut asq = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut acq = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut identify = std::vec![0u8; NVME_IDENTIFY_LEN - 1];
        let mut c = DmaController::new(acq.as_mut_ptr(), identify.as_mut_ptr(), good_identify());
        assert_eq!(
            admin_identify_controller(
                &mut c,
                AdminQueueBuffers {
                    asq: &mut asq,
                    acq: &mut acq,
                    identify: &mut identify,
                },
                &geometry,
                0x03FF,
                1,
                8,
            ),
            Err(NvmeError::IdentifyBufferTooSmall)
        );
        assert_eq!(c.doorbell_writes, 0);
    }

    #[test]
    fn admin_identify_controller_fails_closed_without_completion() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = AdminQueueGeometry::new(16, cc, 0x03FF).unwrap();
        let mut asq = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut acq = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut identify = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut c = DmaController::new(acq.as_mut_ptr(), identify.as_mut_ptr(), good_identify());
        c.complete = false;
        assert_eq!(
            admin_identify_controller(
                &mut c,
                AdminQueueBuffers {
                    asq: &mut asq,
                    acq: &mut acq,
                    identify: &mut identify,
                },
                &geometry,
                0x03FF,
                1,
                4,
            ),
            Err(NvmeError::CompletionTimeout)
        );
        assert_eq!(c.doorbell_writes, 1);
    }

    #[test]
    fn admin_identify_controller_fails_closed_on_error_status() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = AdminQueueGeometry::new(16, cc, 0x03FF).unwrap();
        let mut asq = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut acq = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut identify = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut c = DmaController::new(acq.as_mut_ptr(), identify.as_mut_ptr(), good_identify());
        c.status_field = 0x2;
        assert_eq!(
            admin_identify_controller(
                &mut c,
                AdminQueueBuffers {
                    asq: &mut asq,
                    acq: &mut acq,
                    identify: &mut identify,
                },
                &geometry,
                0x03FF,
                1,
                8,
            ),
            Err(NvmeError::CompletionStatus)
        );
    }

    #[test]
    fn admin_identify_controller_rejects_mismatched_completion_cid() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = AdminQueueGeometry::new(16, cc, 0x03FF).unwrap();
        let mut asq = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut acq = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut identify = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut c = DmaController::new(acq.as_mut_ptr(), identify.as_mut_ptr(), good_identify());
        c.cid_echo = 2;
        assert_eq!(
            admin_identify_controller(
                &mut c,
                AdminQueueBuffers {
                    asq: &mut asq,
                    acq: &mut acq,
                    identify: &mut identify,
                },
                &geometry,
                0x03FF,
                1,
                8,
            ),
            Err(NvmeError::CompletionMalformed)
        );
    }

    #[test]
    fn admin_identify_controller_fails_closed_when_doorbell_unwritable() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = AdminQueueGeometry::new(16, cc, 0x03FF).unwrap();
        let mut asq = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut acq = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut identify = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut c = DmaController::new(acq.as_mut_ptr(), identify.as_mut_ptr(), good_identify());
        c.fail_doorbell = true;
        assert_eq!(
            admin_identify_controller(
                &mut c,
                AdminQueueBuffers {
                    asq: &mut asq,
                    acq: &mut acq,
                    identify: &mut identify,
                },
                &geometry,
                0x03FF,
                1,
                8,
            ),
            Err(NvmeError::UnwritableRegisters)
        );
    }

    #[test]
    fn completion_head_doorbell_respects_cap_dstrd() {
        assert_eq!(
            ControllerCapabilities::from_cap(0).admin_cq_head_doorbell(),
            0x1004
        );
        assert_eq!(
            ControllerCapabilities::from_cap(2u64 << NVME_CAP_DSTRD_SHIFT).admin_cq_head_doorbell(),
            NVME_SQ0_TAIL_DOORBELL + (4 << 2)
        );
    }

    fn namespace_fixture(nsze: u64, ncap: u64, nlbaf: u8) -> [u8; NVME_IDENTIFY_LEN] {
        let mut buf = [0u8; NVME_IDENTIFY_LEN];
        buf[IDENTIFY_NS_NSZE_OFFSET..IDENTIFY_NS_NSZE_OFFSET + 8]
            .copy_from_slice(&nsze.to_le_bytes());
        buf[IDENTIFY_NS_NCAP_OFFSET..IDENTIFY_NS_NCAP_OFFSET + 8]
            .copy_from_slice(&ncap.to_le_bytes());
        buf[IDENTIFY_NS_NLBAF_OFFSET] = nlbaf;
        buf
    }

    #[test]
    fn identify_namespace_sqe_carries_cns_nsid_and_prp1() {
        let sqe = identify_namespace_sqe(0x0042, 0xDEAD_BEEF_0000_2000, NamespaceId::FIRST);
        assert_eq!(sqe[NVME_SQE_OPC_OFFSET], NVME_ADMIN_OPC_IDENTIFY);
        assert_eq!(
            u16::from_le_bytes([sqe[NVME_SQE_CID_OFFSET], sqe[NVME_SQE_CID_OFFSET + 1]]),
            0x0042
        );
        assert_eq!(
            u32::from_le_bytes([
                sqe[NVME_SQE_NSID_OFFSET],
                sqe[NVME_SQE_NSID_OFFSET + 1],
                sqe[NVME_SQE_NSID_OFFSET + 2],
                sqe[NVME_SQE_NSID_OFFSET + 3],
            ]),
            1
        );
        let mut prp1 = [0u8; 8];
        prp1.copy_from_slice(&sqe[NVME_SQE_PRP1_OFFSET..NVME_SQE_PRP1_OFFSET + 8]);
        assert_eq!(u64::from_le_bytes(prp1), 0xDEAD_BEEF_0000_2000);
        assert_eq!(
            sqe[NVME_SQE_CDW10_OFFSET],
            NVME_ADMIN_IDENTIFY_CNS_NAMESPACE
        );
    }

    #[test]
    fn namespace_id_rejects_zero_and_broadcast() {
        // REVIEW #1182 nit: NSID 0 and 0xFFFF_FFFF cannot name one namespace,
        // so they cannot be represented as a `NamespaceId`.
        assert_eq!(NamespaceId::new(0), None);
        assert_eq!(NamespaceId::new(NamespaceId::BROADCAST), None);
        assert_eq!(NamespaceId::new(1), Some(NamespaceId::FIRST));
        assert_eq!(
            NamespaceId::new(0xFFFF_FFFE).map(NamespaceId::get),
            Some(0xFFFF_FFFE)
        );
    }

    #[test]
    fn parse_identify_namespace_reads_fixed_fields() {
        let buf = namespace_fixture(0x0020_0000, 0x0010_0000, 4);
        let ns = parse_identify_namespace(&buf).unwrap();
        assert_eq!(ns.nsze, 0x0020_0000);
        assert_eq!(ns.ncap, 0x0010_0000);
        assert_eq!(ns.nlbaf, 4);
        assert_eq!(
            parse_identify_namespace(&buf[..IDENTIFY_NS_FIXED_LEN - 1]),
            Err(NvmeError::IdentifyTooShort)
        );
    }

    #[test]
    fn admin_queue_reuses_slots_across_two_commands() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = AdminQueueGeometry::new(16, cc, 0x03FF).unwrap();
        let caps = ControllerCapabilities::from_cap(0x03FF);
        let mut asq = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut acq = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut identify = std::vec![0u8; NVME_IDENTIFY_LEN];
        let identify_ptr = identify.as_ptr() as u64;
        let mut c = DmaController::new(acq.as_mut_ptr(), identify.as_mut_ptr(), good_identify());

        let mut queue =
            AdminQueue::new(&mut asq, &mut acq, &geometry, &caps).expect("queue binds frames");
        assert_eq!(queue.next_slot(), 0);
        assert_eq!(queue.completion_head(), 0);

        // First command: Identify Controller into SQ slot 0 / CQ slot 0.
        let sqe1 = identify_controller_sqe(1, identify_ptr);
        c.cid_echo = 1;
        queue.submit(&mut c, &sqe1, 1, 8).unwrap();
        let ctl = parse_identify_controller(0x03FF, &identify).unwrap();
        assert_eq!(ctl.serial_str(), "BASEOFAKE12345678901");
        assert_eq!(queue.next_slot(), 1);
        assert_eq!(queue.completion_head(), 1);

        // Second command: Identify Namespace reuses the *next* slots (1/1).
        c.payload = namespace_fixture(0x0020_0000, 0x0010_0000, 4);
        c.cid_echo = 2;
        let sqe2 = identify_namespace_sqe(2, identify_ptr, NamespaceId::FIRST);
        queue.submit(&mut c, &sqe2, 2, 8).unwrap();
        let ns = parse_identify_namespace(&identify).unwrap();
        assert_eq!(ns.nsze, 0x0020_0000);
        assert_eq!(queue.next_slot(), 2);
        assert_eq!(queue.completion_head(), 2);

        // The second SQE really landed in slot 1, not slot 0.
        let cid_at = |slot: usize| {
            u16::from_le_bytes([
                asq[slot * NVME_SQE_LEN + NVME_SQE_CID_OFFSET],
                asq[slot * NVME_SQE_LEN + NVME_SQE_CID_OFFSET + 1],
            ])
        };
        assert_eq!(cid_at(0), 1);
        assert_eq!(cid_at(1), 2);
        // Tail advanced 1 -> 2 and the CQ head was acknowledged 1 -> 2.
        assert_eq!(c.sq_tail_values, std::vec![1, 2]);
        assert_eq!(c.cq_head_values, std::vec![1, 2]);
    }

    #[test]
    fn admin_queue_cq_head_doorbell_scales_with_dstrd() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = AdminQueueGeometry::new(16, cc, 0x03FF).unwrap();
        // CAP.DSTRD = 2 -> doorbell stride 16 bytes -> CQ0HDBL = 0x1010.
        let cap = 0x03FF | (2u64 << NVME_CAP_DSTRD_SHIFT);
        let caps = ControllerCapabilities::from_cap(cap);
        assert_eq!(caps.admin_cq_head_doorbell(), 0x1010);
        let mut asq = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut acq = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut identify = std::vec![0u8; NVME_IDENTIFY_LEN];
        let identify_ptr = identify.as_ptr() as u64;
        let mut c = DmaController::new(acq.as_mut_ptr(), identify.as_mut_ptr(), good_identify());
        c.cap = cap;

        let mut queue =
            AdminQueue::new(&mut asq, &mut acq, &geometry, &caps).expect("queue binds frames");
        let sqe = identify_controller_sqe(1, identify_ptr);
        queue.submit(&mut c, &sqe, 1, 8).unwrap();
        // The head doorbell landed at the *scaled* offset, not SQ0TDBL+4.
        assert_eq!(c.cq_doorbell_writes, 1);
        assert_eq!(c.cq_head_values, std::vec![1]);
    }

    #[test]
    fn admin_queue_wraps_and_reuses_slot_zero_after_ring_fill() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        // Depth 2 so the third command recycles SQ slot 0 and CQ slot 0 after
        // the consumer phase flips (REVIEW #1180 F2).
        let geometry = AdminQueueGeometry::new(2, cc, 0x03FF).unwrap();
        let caps = ControllerCapabilities::from_cap(0x03FF);
        let mut asq = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut acq = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut identify = std::vec![0u8; NVME_IDENTIFY_LEN];
        let identify_ptr = identify.as_ptr() as u64;
        let mut c = DmaController::new(acq.as_mut_ptr(), identify.as_mut_ptr(), good_identify());
        c.depth = 2;

        let mut queue =
            AdminQueue::new(&mut asq, &mut acq, &geometry, &caps).expect("queue binds frames");

        // cmd1 -> SQ slot 0 / CQ slot 0.
        c.cid_echo = 1;
        queue
            .submit(&mut c, &identify_controller_sqe(1, identify_ptr), 1, 8)
            .unwrap();
        assert_eq!(queue.next_slot(), 1);
        assert_eq!(queue.completion_head(), 1);

        // cmd2 -> SQ slot 1 / CQ slot 1 fills the depth-2 ring: the SQ tail wraps
        // to 0 and the CQ head wraps to 0, flipping the consumer phase.
        c.cid_echo = 2;
        queue
            .submit(
                &mut c,
                &identify_namespace_sqe(2, identify_ptr, NamespaceId::FIRST),
                2,
                8,
            )
            .unwrap();
        assert_eq!(queue.next_slot(), 0);
        assert_eq!(queue.completion_head(), 0);

        // cmd3 recycles SQ slot 0 in the flipped phase and completes at CQ slot 0.
        c.cid_echo = 3;
        queue
            .submit(&mut c, &identify_controller_sqe(3, identify_ptr), 3, 8)
            .unwrap();
        assert_eq!(queue.next_slot(), 1);
        assert_eq!(queue.completion_head(), 1);
        assert!(!queue.is_poisoned());

        // SQ slot 0 really was overwritten by cmd3, proving the tail wrapped.
        let cid_at = |slot: usize| {
            u16::from_le_bytes([
                asq[slot * NVME_SQE_LEN + NVME_SQE_CID_OFFSET],
                asq[slot * NVME_SQE_LEN + NVME_SQE_CID_OFFSET + 1],
            ])
        };
        assert_eq!(cid_at(0), 3);
        assert_eq!(cid_at(1), 2);
        // Doorbells show the wrap and the phase flip, not a stalled monotonic run.
        assert_eq!(c.sq_tail_values, std::vec![1, 0, 1]);
        assert_eq!(c.cq_head_values, std::vec![1, 0, 1]);
    }

    #[test]
    fn admin_queue_poisoned_after_completion_timeout() {
        let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
        let geometry = AdminQueueGeometry::new(16, cc, 0x03FF).unwrap();
        let caps = ControllerCapabilities::from_cap(0x03FF);
        let mut asq = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut acq = std::vec![0u8; NVME_IDENTIFY_LEN];
        let mut identify = std::vec![0u8; NVME_IDENTIFY_LEN];
        let identify_ptr = identify.as_ptr() as u64;
        let mut c = DmaController::new(acq.as_mut_ptr(), identify.as_mut_ptr(), good_identify());

        let mut queue =
            AdminQueue::new(&mut asq, &mut acq, &geometry, &caps).expect("queue binds frames");

        // The controller never posts a completion, so the first command times
        // out after its tail was already rung (it may still be in flight).
        c.complete = false;
        assert_eq!(
            queue.submit(&mut c, &identify_controller_sqe(1, identify_ptr), 1, 4),
            Err(NvmeError::CompletionTimeout)
        );
        assert!(queue.is_poisoned());
        let doorbells_after_timeout = c.doorbell_writes;

        // A second submit fails closed instead of advancing past the completion
        // it cannot account for (REVIEW #1180 F1).
        c.complete = true;
        assert_eq!(
            queue.submit(&mut c, &identify_controller_sqe(2, identify_ptr), 2, 4),
            Err(NvmeError::QueuePoisoned)
        );
        // The poisoned submit never touched the hardware.
        assert_eq!(c.doorbell_writes, doorbells_after_timeout);
    }

    /// Page-aligned scratch "physical memory" for the identity backend tests.
    ///
    /// Page alignment guarantees the whole buffer sits inside the single
    /// identity page the window covers, so `addr + 4` can never spill into an
    /// adjacent (unproven) page (REVIEW #1120 F4).
    #[repr(align(4096))]
    struct Scratch([u32; 8]);

    /// Identity page table for the page holding `addr` (test-only model).
    fn identity_page_table(addr: u64) -> PageTable {
        use crate::page_table::PageFlags;
        let base = addr & !crate::page_table::PAGE_OFFSET_MASK;
        let mut pt = PageTable::new();
        pt.map(base, base, PageFlags::PRESENT.union(PageFlags::WRITABLE))
            .unwrap();
        pt
    }

    /// Paging-proven window covering the page that holds `addr`.
    fn window_for(addr: u64) -> IdentityWindow {
        let pt = identity_page_table(addr);
        let base = addr & !crate::page_table::PAGE_OFFSET_MASK;
        IdentityWindow::from_page_table(&pt, base, crate::page_table::PAGE_SIZE)
            .expect("scratch page is identity-mapped RW")
    }

    #[test]
    fn identity_phys_is_the_hardware_backend() {
        assert_eq!(<IdentityPhys as PhysRead>::SOURCE, NvmeSource::Hardware);
        assert_eq!(<IdentityPhys as PhysWrite>::SOURCE, NvmeSource::Hardware);
    }

    #[test]
    fn identity_phys_round_trips_dwords() {
        let mut scratch = Scratch([0; 8]);
        let addr = scratch.0.as_mut_ptr() as u64;
        let mut phys = IdentityPhys::new(window_for(addr));
        assert!(phys.write_u32_phys(addr + 4, 0xDEAD_BEEF));
        assert_eq!(phys.read_u32_phys(addr + 4), Some(0xDEAD_BEEF));
        assert_eq!(phys.read_u32_phys(addr), Some(0));
    }

    #[test]
    fn identity_phys_refuses_misaligned_dwords() {
        let mut scratch = Scratch([0; 8]);
        let addr = scratch.0.as_mut_ptr() as u64;
        let mut phys = IdentityPhys::new(window_for(addr));
        assert_eq!(phys.read_u32_phys(addr + 1), None);
        assert_eq!(phys.read_u32_phys(addr + 2), None);
        assert!(!phys.write_u32_phys(addr + 3, 1));
        assert!(scratch.0.iter().all(|&w| w == 0), "refusal must not write");
    }

    /// REVIEW #1116 F1: an address the kernel has not identity-mapped cannot be
    /// read or written through the safe backend. A high, certainly-unmapped
    /// address must return `None`/`false` without ever being dereferenced.
    #[test]
    fn identity_phys_refuses_unmapped_addresses() {
        let mut scratch = Scratch([0; 8]);
        let addr = scratch.0.as_mut_ptr() as u64;
        let mut phys = IdentityPhys::new(window_for(addr));
        let unmapped = 0x0000_7FFF_FFFF_F000;
        assert_eq!(
            phys.window().base(),
            addr & !crate::page_table::PAGE_OFFSET_MASK
        );
        assert_eq!(phys.read_u32_phys(unmapped), None);
        assert!(!phys.write_u32_phys(unmapped, 0xDEAD_BEEF));
        // An immediately adjacent page is outside the proven window even if it
        // happens to be mapped: the witness bounds the backend, not the walk.
        let adjacent = phys.window().base() + crate::page_table::PAGE_SIZE;
        assert_eq!(phys.read_u32_phys(adjacent), None);
        assert!(!phys.write_u32_phys(adjacent, 1));
    }

    /// A window built from a non-identity or read-only page is refused, so the
    /// backend can never be handed a range it is not allowed to touch.
    #[test]
    fn identity_phys_window_requires_writable_identity_pages() {
        use crate::page_table::PageFlags;
        let mut ro = PageTable::new();
        ro.map(0x8000, 0x8000, PageFlags::PRESENT).unwrap();
        assert_eq!(
            IdentityWindow::from_page_table(&ro, 0x8000, crate::page_table::PAGE_SIZE),
            None
        );
        let mut aliased = PageTable::new();
        aliased
            .map(
                0x8000,
                0x9000,
                PageFlags::PRESENT.union(PageFlags::WRITABLE),
            )
            .unwrap();
        assert_eq!(
            IdentityWindow::from_page_table(&aliased, 0x8000, crate::page_table::PAGE_SIZE),
            None
        );
    }

    #[test]
    fn identity_read_phys_reads_through_a_read_only_window() {
        use crate::page_table::PageFlags;
        let mut scratch = Scratch([0x1122_3344, 0x5566_7788, 0, 0, 0, 0, 0, 0]);
        let addr = scratch.0.as_mut_ptr() as u64;
        let base = addr & !crate::page_table::PAGE_OFFSET_MASK;
        let mut pt = PageTable::new();
        pt.map(base, base, PageFlags::PRESENT).unwrap();
        let window = IdentityReadWindow::from_page_table(&pt, base, crate::page_table::PAGE_SIZE)
            .expect("scratch page is identity-mapped RO");
        let phys = IdentityReadPhys::new(window);
        assert_eq!(<IdentityReadPhys as PhysRead>::SOURCE, NvmeSource::Hardware);
        assert_eq!(phys.read_u32_phys(addr), Some(0x1122_3344));
        assert_eq!(phys.read_u32_phys(addr + 4), Some(0x5566_7788));
        // Misaligned and out-of-window reads fail closed without dereferencing.
        assert_eq!(phys.read_u32_phys(addr + 1), None);
        assert_eq!(
            phys.read_u32_phys(base + crate::page_table::PAGE_SIZE),
            None
        );
    }

    #[test]
    fn identity_read_window_rejects_non_identity_and_user_pages() {
        use crate::page_table::PageFlags;
        let mut aliased = PageTable::new();
        aliased
            .map(
                0x8000,
                0x9000,
                PageFlags::PRESENT.union(PageFlags::WRITABLE),
            )
            .unwrap();
        assert_eq!(
            IdentityReadWindow::from_page_table(&aliased, 0x8000, crate::page_table::PAGE_SIZE),
            None
        );
        let mut user = PageTable::new();
        user.map(0x8000, 0x8000, PageFlags::PRESENT.union(PageFlags::USER))
            .unwrap();
        assert_eq!(
            IdentityReadWindow::from_page_table(&user, 0x8000, crate::page_table::PAGE_SIZE),
            None
        );
    }

    #[test]
    fn identity_phys_window_inherits_hardware_source() {
        let mut scratch = Scratch([0; 8]);
        scratch.0[0] = 0x0000_03FF;
        scratch.0[1] = 0x0001_0300;
        let base = scratch.0.as_mut_ptr() as u64;
        let mut window =
            MmioWindowReader::new(base, 32, IdentityPhys::new(window_for(base))).unwrap();
        assert_eq!(
            <MmioWindowReader<IdentityPhys> as Mmio>::SOURCE,
            NvmeSource::Hardware
        );
        assert_eq!(window.read_u64(0), Some(0x0001_0300_0000_03FF));
        assert!(window.write_u32(8, 0x0046_0000));
        assert_eq!(window.read_u32(8), Some(0x0046_0000));
        assert!(!window.write_u32(32, 1), "out-of-window write must fail");
        assert_eq!(window.read_u32(36), None);
    }
}
