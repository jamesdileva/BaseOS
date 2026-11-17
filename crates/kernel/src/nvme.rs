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

use baseos_boot_info::{write_str, write_u64_dec, write_u64_hex};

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
/// BAR bit 0 set means I/O space (not MMIO, so not an NVMe BAR).
pub const PCI_BAR_IO_SPACE: u64 = 0x1;
/// Low BAR bits that are flags, not address.
pub const PCI_BAR_FLAG_MASK: u64 = 0xF;
/// BAR type field (bits 2:1); `0b10` means a 64-bit memory BAR.
pub const PCI_BAR_TYPE_MASK: u64 = 0x6;
/// `BAR0..BAR0+4` address bits for a 64-bit memory BAR.
pub const PCI_BAR_TYPE_64: u64 = 0x4;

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

/// One readable dword of a PCIe configuration space.
///
/// The real implementation (slice 2) maps the ECAM window and reads
/// `ecam_base + (bdf << 12) + offset`; host tests and the guest proof use a
/// small fake. Returning `None` means the address is outside the shim, which
/// discovery treats as absent rather than guessing.
pub trait Ecam {
    /// Read the config dword at `offset` for `bdf` (`offset` is dword-aligned).
    fn read_u32(&self, bdf: Bdf, offset: u16) -> Option<u32>;
}

/// Read access to one NVMe controller register window (BAR0).
///
/// Same contract as [`Ecam`]: `None` means the offset is absent/unreadable.
pub trait Mmio {
    /// Read a 32-bit register at `offset` (BAR-relative).
    fn read_u32(&self, offset: u32) -> Option<u32>;

    /// Read a 64-bit register at `offset` (BAR-relative).
    fn read_u64(&self, offset: u32) -> Option<u64>;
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

impl<const N: usize> Ecam for ConfigShim<N> {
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

impl Mmio for RegisterShim {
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
}

/// PCI function located by [`find_nvme`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NvmeFunction {
    /// Bus/device/function address.
    pub bdf: Bdf,
    /// Base address of the controller register window (BAR0, flags masked).
    pub bar0: u64,
}

/// Controller registers read during discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NvmeRegisters {
    /// CAP: controller capabilities (MQES lives in bits 15:0).
    pub cap: u64,
    /// VS: NVM Express version.
    pub version: u32,
    /// CC: controller configuration.
    pub cc: u32,
    /// CSTS: controller status.
    pub csts: u32,
}

impl NvmeRegisters {
    /// Max queue entries supported (zero-based, from CAP bits 15:0).
    #[must_use]
    pub const fn mqes(&self) -> u16 {
        (self.cap & NVME_CAP_MQES_MASK) as u16
    }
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NvmeDiscovery {
    /// Located PCI function.
    pub function: NvmeFunction,
    /// Registers read from BAR0.
    pub registers: NvmeRegisters,
    /// Parsed Identify Controller fixed fields.
    pub identify: IdentifyController,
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
                if vendor & 0xFFFF == PCI_NO_VENDOR {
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

/// Read CAP/VS/CC/CSTS from the controller register window.
pub fn read_registers<M: Mmio>(mmio: &M) -> Result<NvmeRegisters, NvmeError> {
    Ok(NvmeRegisters {
        cap: mmio
            .read_u64(NVME_REG_CAP)
            .ok_or(NvmeError::UnreadableRegisters)?,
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

/// Parse the Identify Controller fixed fields from `buf`.
///
/// `cap` supplies MQES (the register, not the identify payload, owns it).
/// A buffer shorter than [`IDENTIFY_FIXED_LEN`] or SN/MN bytes outside
/// printable ASCII fail closed; trailing NUL/space padding is accepted.
pub fn parse_identify_controller(cap: u64, buf: &[u8]) -> Result<IdentifyController, NvmeError> {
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
        mqes: (cap & NVME_CAP_MQES_MASK) as u16,
        mdts: buf[IDENTIFY_MDTS_OFFSET],
    })
}

/// Full discovery: locate the controller, read registers, parse identity.
pub fn discover<E: Ecam, M: Mmio>(
    ecam: &E,
    mmio: &M,
    identify: &[u8],
) -> Result<NvmeDiscovery, NvmeError> {
    let function = find_nvme(ecam)?;
    let registers = read_registers(mmio)?;
    let identify = parse_identify_controller(registers.cap, identify)?;
    Ok(NvmeDiscovery {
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

/// Emit `NVME ok=<0|1> ...` for a discovery attempt (S13 slice1 guest proof).
///
/// On success the line carries every parsed field so a gate can pin them:
/// `NVME ok=1 bdf=<raw> vs=0x<..> cc=0x<..> csts=0x<..> vid=0x<..>
/// ssvid=0x<..> mqes=<n> mdts=<n> sn=<ascii> mn=<ascii>`. On any fail-closed
/// error it emits `NVME ok=0` (the specific error is available to the caller,
/// not printed, so the line stays a stable gate shape).
pub fn write_nvme_line<E>(
    result: Result<NvmeDiscovery, NvmeError>,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    let Ok(discovery) = result else {
        return write_str(emit, "NVME ok=0\n");
    };
    write_str(emit, "NVME ok=1 bdf=")?;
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
    fn read_registers_reports_cap_version_cc_csts() {
        let regs = read_registers(&good_regs()).unwrap();
        assert_eq!(regs.mqes(), 1023);
        assert_eq!(regs.version, 0x0001_0300);
        assert_eq!(regs.cc, 0x0046_0000);
        assert_eq!(regs.csts, 0x1);
    }

    #[test]
    fn read_registers_fails_closed_on_missing_cap() {
        struct Bare;
        impl Mmio for Bare {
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

    fn collect(result: Result<NvmeDiscovery, NvmeError>) -> std::string::String {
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
            collect(Ok(found)),
            "NVME ok=1 bdf=24 vs=0x10300 cc=0x460000 csts=0x1 vid=0x1b36 \
             ssvid=0x1b36 mqes=1023 mdts=5 \
             sn=BASEOFAKE12345678901 mn=BASEO-NVME-FAKE-CONTROLLER-0123456789XYZ\n"
        );
    }

    #[test]
    fn write_nvme_line_fails_closed_on_error() {
        assert_eq!(collect(Err(NvmeError::NoController)), "NVME ok=0\n");
        assert_eq!(collect(Err(NvmeError::BadBar)), "NVME ok=0\n");
    }
}
