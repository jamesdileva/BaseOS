#![cfg_attr(not(test), no_std)]

//! S01 boot-info handoff: kernel-neutral boot description passed from UEFI loader to kernel.
//!
//! no_std-clean (core only) so both crates/boot-uefi (UEFI guest) and the
//! future kernel crate can depend on it without pulling in std or allocator.
//! The UEFI guest fills a BootInfo (memory regions plus optional framebuffer)
//! and the kernel validates it via BootInfo::is_valid. Wire-up to real
//! UEFI GetMemoryMap ([`BootInfo::fill_from_raw_descriptors`]) and GOP mode
//! info ([`BootInfo::fill_from_gop_mode`]) is host-unit-tested here and
//! driven by the UEFI guest end-to-end.
#[cfg(test)]
extern crate std;

use core::fmt;

/// Magic identifying a valid BootInfo (BOOTINFO ASCII, big-endian read).
pub const BOOTINFO_MAGIC: u64 = 0x424F_4F54_494E_464F;
/// Current handoff version; bump on any layout change.
pub const BOOTINFO_VERSION: u16 = 2;
/// `EFI_CONFIGURATION_TABLE` entry size: 16-byte GUID + 8-byte pointer.
pub const CONFIG_TABLE_ENTRY_SIZE: usize = 24;
/// ACPI 2.0 (RSDP revision >= 2) configuration-table GUID bytes.
///
/// `8868e871-e4f1-11d3-bc22-0080c73c8881` in `EFI_GUID` mixed-endian layout.
pub const ACPI_20_TABLE_GUID: [u8; 16] = [
    0x71, 0xE8, 0x68, 0x88, 0xF1, 0xE4, 0xD3, 0x11, 0xBC, 0x22, 0x00, 0x80, 0xC7, 0x3C, 0x88, 0x81,
];
/// ACPI 1.0 configuration-table GUID bytes.
///
/// `eb9d2d30-2d88-11d3-9a16-0090273fc14d` in `EFI_GUID` mixed-endian layout.
pub const ACPI_10_TABLE_GUID: [u8; 16] = [
    0x30, 0x2D, 0x9D, 0xEB, 0x88, 0x2D, 0xD3, 0x11, 0x9A, 0x16, 0x00, 0x90, 0x27, 0x3F, 0xC1, 0x4D,
];

/// Select the ACPI RSDP pointer from a raw `EFI_CONFIGURATION_TABLE` array.
///
/// `raw` must hold `entry_count` consecutive 24-byte entries (GUID + pointer).
/// Prefers the ACPI 2.0 GUID (RSDP rev >= 2 with an XSDT) and falls back to
/// the ACPI 1.0 GUID. Returns `None` when neither GUID is present, when the
/// matching pointer is zero, or when an entry would run past `raw` (fail
/// closed instead of reading out of bounds).
///
/// `no_std`-clean byte loads so the UEFI guest calls this directly on the
/// firmware table array and the layout stays host-unit-testable.
pub fn rsdp_from_config_tables(raw: &[u8], entry_count: usize) -> Option<u64> {
    let mut acpi10 = None;
    for i in 0..entry_count {
        let off = i.checked_mul(CONFIG_TABLE_ENTRY_SIZE)?;
        let end = off.checked_add(CONFIG_TABLE_ENTRY_SIZE)?;
        if end > raw.len() {
            return None;
        }
        let guid = &raw[off..off + 16];
        let ptr = u64::from_le_bytes([
            raw[off + 16],
            raw[off + 17],
            raw[off + 18],
            raw[off + 19],
            raw[off + 20],
            raw[off + 21],
            raw[off + 22],
            raw[off + 23],
        ]);
        if ptr == 0 {
            continue;
        }
        if guid == ACPI_20_TABLE_GUID {
            return Some(ptr);
        }
        if guid == ACPI_10_TABLE_GUID && acpi10.is_none() {
            acpi10 = Some(ptr);
        }
    }
    acpi10
}
/// Inline capacity: no allocator in early boot, so regions live in the struct.
pub const MAX_MEM_REGIONS: usize = 128;
/// Page size all page_count fields are measured in.
pub const PAGE_SIZE: u64 = 4096;

/// Simplified memory kind for the handoff (UEFI types collapse to these).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum MemoryKind {
    /// Unusable or unknown; never allocate from these.
    Reserved = 0,
    /// Free RAM the kernel may allocate.
    Usable = 1,
    /// Boot-services reclaimable (free after ExitBootServices).
    Reclaimable = 2,
    /// ACPI tables and NVS the kernel must preserve.
    Acpi = 3,
    /// Firmware and MMIO that must never be touched.
    Firmware = 4,
}

/// One contiguous physical region: start to start plus page_count times PAGE_SIZE.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct MemoryRegion {
    /// Physical base address, inclusive.
    pub start: u64,
    /// Length in PAGE_SIZE pages.
    pub page_count: u64,
    /// Region classification.
    pub kind: MemoryKind,
    /// Reserved for future flags; must be zero.
    pub _reserved: u32,
}

/// Optional GOP framebuffer description (zeroed when absent).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Framebuffer {
    /// Physical base address of the linear framebuffer.
    pub base: u64,
    /// Total mapping size in bytes.
    pub size: u64,
    /// Visible width in pixels.
    pub width: u32,
    /// Visible height in pixels.
    pub height: u32,
    /// Bytes per scanline.
    pub pitch: u32,
    /// Bits per pixel.
    pub bpp: u32,
}

/// Kernel handoff header: validate with BootInfo::is_valid before use.
///
/// ~3 KB inline map: pass by reference (`&BootInfo`) — never by value —
/// per the perf-first rule (review #19: `Copy` on this size risks
/// stack/memcpy cost on every handoff call).
#[derive(Clone, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct BootInfo {
    /// Must equal BOOTINFO_MAGIC.
    pub magic: u64,
    /// Must equal BOOTINFO_VERSION.
    pub version: u16,
    /// Number of valid entries in regions.
    pub region_count: u16,
    /// Padding to keep regions 8-byte aligned.
    pub _pad: u32,
    /// Inline map; only the first region_count entries are valid.
    pub regions: [MemoryRegion; MAX_MEM_REGIONS],
    /// Non-zero when framebuffer is valid.
    pub has_framebuffer: u32,
    /// Framebuffer description (meaningful only when has_framebuffer is non-zero).
    pub framebuffer: Framebuffer,
    /// Physical address of the ACPI RSDP (0 = absent/unknown).
    ///
    /// Selected by the loader from the UEFI configuration table (ACPI 2.0
    /// GUID preferred, ACPI 1.0 fallback) via
    /// [`rsdp_from_config_tables`]. The firmware pointer is stored verbatim:
    /// pre-`ExitBootServices` OVMF identity-maps its tables, so the pointer
    /// value is the physical address. The kernel-side ACPI walker
    /// (`baseos_kernel::nvme::find_mcfg`) re-validates the RSDP signature and
    /// checksum before trusting it; this field is only a provenance pointer.
    pub rsdp_phys: u64,
}

impl MemoryKind {
    /// Classify a UEFI memory type (`EFI_MEMORY_DESCRIPTOR.Type`) into the
    /// handoff [`MemoryKind`].
    ///
    /// Mapping (pre-`ExitBootServices` view):
    /// - `7` (`EfiConventionalMemory`) → [`MemoryKind::Usable`]
    /// - `1..=4` (loader + boot-services code/data) → `Reclaimable` (free
    ///   after `ExitBootServices`)
    /// - `9..=10` (ACPI reclaim + NVS) → [`MemoryKind::Acpi`] (preserve)
    /// - `5..=6` (runtime services) and `11..=13` (MMIO/port/PalCode) →
    ///   [`MemoryKind::Firmware`] (never touch)
    /// - everything else (`0`, `8`, `14`, future values) → `Reserved`.
    ///
    /// Unknown/future types map to `Reserved` so the kernel never allocates
    /// from a region it does not understand.
    pub const fn from_uefi_type(efi_type: u32) -> Self {
        match efi_type {
            7 => Self::Usable,
            1..=4 => Self::Reclaimable,
            9..=10 => Self::Acpi,
            5..=6 | 11..=13 => Self::Firmware,
            _ => Self::Reserved,
        }
    }
}

impl MemoryRegion {
    /// Create a region descriptor.
    pub const fn new(start: u64, page_count: u64, kind: MemoryKind) -> Self {
        Self {
            start,
            page_count,
            kind,
            _reserved: 0,
        }
    }

    /// End address (exclusive); saturates instead of wrapping.
    pub const fn end(&self) -> u64 {
        self.start
            .saturating_add(self.page_count.saturating_mul(PAGE_SIZE))
    }

    /// Size in bytes; saturates instead of wrapping.
    pub const fn size_bytes(&self) -> u64 {
        self.page_count.saturating_mul(PAGE_SIZE)
    }
}

impl Framebuffer {
    /// Empty (absent) framebuffer descriptor.
    pub const fn empty() -> Self {
        Self {
            base: 0,
            size: 0,
            width: 0,
            height: 0,
            pitch: 0,
            bpp: 0,
        }
    }
}

impl BootInfo {
    /// Empty handoff with valid magic and version and zero regions.
    pub const fn new() -> Self {
        Self {
            magic: BOOTINFO_MAGIC,
            version: BOOTINFO_VERSION,
            region_count: 0,
            _pad: 0,
            regions: [MemoryRegion::new(0, 0, MemoryKind::Reserved); MAX_MEM_REGIONS],
            has_framebuffer: 0,
            framebuffer: Framebuffer::empty(),
            rsdp_phys: 0,
        }
    }

    /// True when magic, version, and region count are sane.
    pub fn is_valid(&self) -> bool {
        self.magic == BOOTINFO_MAGIC
            && self.version == BOOTINFO_VERSION
            && (self.region_count as usize) <= MAX_MEM_REGIONS
    }

    /// Valid regions slice.
    ///
    /// Returns empty when the header itself is invalid — callers MUST check
    /// [`BootInfo::is_valid`] first: an empty slice alone cannot distinguish
    /// "zero regions" from "corrupt header" (review #19 finding 3).
    pub fn memory_map(&self) -> &[MemoryRegion] {
        if self.is_valid() {
            &self.regions[..self.region_count as usize]
        } else {
            &[]
        }
    }

    /// Append a region; returns false (no mutation) when full.
    pub fn push_region(&mut self, region: MemoryRegion) -> bool {
        let n = self.region_count as usize;
        if n >= MAX_MEM_REGIONS {
            return false;
        }
        self.regions[n] = region;
        self.region_count = (n + 1) as u16;
        true
    }

    /// Append one UEFI descriptor as a region; returns false when full.
    ///
    /// Thin wrapper over [`BootInfo::push_region`] using
    /// [`MemoryKind::from_uefi_type`], so the guest's `GetMemoryMap` loop
    /// stays trivial and the mapping is host-unit-testable.
    pub fn push_efi_descriptor(&mut self, efi_type: u32, phys_start: u64, page_count: u64) -> bool {
        self.push_region(MemoryRegion::new(
            phys_start,
            page_count,
            MemoryKind::from_uefi_type(efi_type),
        ))
    }

    /// Fill the map from a raw UEFI `GetMemoryMap` byte buffer.
    ///
    /// Parses `raw` in `desc_size`-byte strides (the firmware's descriptor
    /// size, `>= 40`): each stride contributes `Type` (u32 at +0),
    /// `PhysicalStart` (u64 at +8), `NumberOfPages` (u64 at +24) via
    /// [`MemoryKind::from_uefi_type`]. Stops when the inline map is full.
    /// Returns the number of regions pushed. `no_std`-clean (byte loads,
    /// no alignment assumptions) so the UEFI guest calls this directly on
    /// its `GetMemoryMap` buffer and the layout is host-unit-testable.
    ///
    /// Truncation contract (review #29 risk 1): when the firmware reports
    /// more descriptors than [`MAX_MEM_REGIONS`], only the first 128 are
    /// stored and the excess is silently dropped by this helper — the
    /// caller MUST compare the return against `raw.len() / desc_size`
    /// (total descriptors) to detect truncation. The UEFI guest reports
    /// both as `MEMMAP entries=<pushed>/<total> truncated=<0|1>` so the
    /// e2e script fails loudly instead of passing truncated.
    pub fn fill_from_raw_descriptors(&mut self, raw: &[u8], desc_size: usize) -> usize {
        if desc_size < 40 {
            return 0;
        }
        let mut pushed = 0usize;
        let mut off = 0usize;
        while off.saturating_add(desc_size) <= raw.len() {
            let d = &raw[off..off + desc_size];
            let ty = u32::from_le_bytes([d[0], d[1], d[2], d[3]]);
            let phys = u64::from_le_bytes([d[8], d[9], d[10], d[11], d[12], d[13], d[14], d[15]]);
            let pages =
                u64::from_le_bytes([d[24], d[25], d[26], d[27], d[28], d[29], d[30], d[31]]);
            if !self.push_efi_descriptor(ty, phys, pages) {
                break;
            }
            pushed += 1;
            off += desc_size;
        }
        pushed
    }

    /// Fill the framebuffer from a raw `EFI_GRAPHICS_OUTPUT_MODE_INFORMATION`
    /// plus the GOP `Mode` fields; returns false (no mutation) when there is
    /// nothing to hand the kernel.
    ///
    /// Parses `info` (must be >= 36 bytes: `Version`+0, `HorizontalResolution`
    /// +4, `VerticalResolution` +8, `PixelFormat` +12, `PixelInformation`
    /// bitmask +16, `PixelsPerScanLine` +32): pixel formats 0/1
    /// (8-bits-per-color) yield 32 bpp, format 2 (`PixelBitMask`) yields the
    /// popcount of the four channel masks, anything else (incl. 3 =
    /// `PixelBltOnly`, no linear framebuffer) fails closed. `fb_base`/
    /// `fb_size` come from `EFI_GRAPHICS_OUTPUT_PROTOCOL_MODE` and must be
    /// non-zero. On success stores the descriptor, sets `has_framebuffer`,
    /// and returns true; final geometry still gates via
    /// [`BootInfo::framebuffer_opt`] so a bad descriptor reports
    /// `FB present=0` with raw fields on serial instead of passing e2e.
    ///
    /// `no_std`-clean (byte loads, no alignment assumptions) so the UEFI
    /// guest calls this directly and the layout is host-unit-testable.
    pub fn fill_from_gop_mode(&mut self, fb_base: u64, fb_size: u64, info: &[u8]) -> bool {
        if info.len() < 36 || fb_base == 0 || fb_size == 0 {
            return false;
        }
        let hres = u32::from_le_bytes([info[4], info[5], info[6], info[7]]);
        let vres = u32::from_le_bytes([info[8], info[9], info[10], info[11]]);
        let format = u32::from_le_bytes([info[12], info[13], info[14], info[15]]);
        let ppsl = u32::from_le_bytes([info[32], info[33], info[34], info[35]]);
        let bpp = match format {
            0 | 1 => 32u32,
            2 => {
                let mut masks = 0u32;
                for off in (16..32).step_by(4) {
                    masks |= u32::from_le_bytes([
                        info[off],
                        info[off + 1],
                        info[off + 2],
                        info[off + 3],
                    ]);
                }
                masks.count_ones()
            }
            _ => return false,
        };
        if hres == 0 || vres == 0 || ppsl == 0 || bpp == 0 {
            return false;
        }
        let bytes_per_pixel = bpp.div_ceil(8);
        self.framebuffer = Framebuffer {
            base: fb_base,
            size: fb_size,
            width: hres,
            height: vres,
            pitch: ppsl.saturating_mul(bytes_per_pixel),
            bpp,
        };
        self.has_framebuffer = 1;
        true
    }

    /// Total usable bytes across Usable regions (saturating).
    ///
    /// Returns 0 for an invalid header (via [`BootInfo::memory_map`]) exactly
    /// like a valid-but-empty map — callers MUST check [`BootInfo::is_valid`]
    /// first or use [`BootInfo::try_usable_bytes`]; a bare
    /// `usable_bytes() == 0` check cannot distinguish "zero usable RAM" from
    /// "corrupt header" (review #21 residual b, review #23).
    pub fn usable_bytes(&self) -> u64 {
        self.try_usable_bytes().unwrap_or(0)
    }

    /// Total usable bytes, or `None` when the header is invalid.
    ///
    /// Prefer this over [`BootInfo::usable_bytes`] in new code: `Some(0)`
    /// means "valid header, zero usable RAM" while `None` means "corrupt
    /// header" (review #23 — closes the doc-only caveat on `usable_bytes`).
    pub fn try_usable_bytes(&self) -> Option<u64> {
        if !self.is_valid() {
            return None;
        }
        Some(
            self.memory_map()
                .iter()
                .filter(|r| r.kind == MemoryKind::Usable)
                .fold(0u64, |acc, r| acc.saturating_add(r.size_bytes())),
        )
    }

    /// Framebuffer when present and sane.
    ///
    /// A non-zero flag alone is not enough (review #19 finding 2, review #21
    /// residual a): the descriptor must also carry a non-zero base, size,
    /// dimensions, pitch, and bpp, otherwise `None` (absent/invalid) is
    /// returned. A zero base or zero pitch/bpp with nonzero size+dims would
    /// hand the kernel an unmappable descriptor. Geometry must also be
    /// self-consistent (review #23): `pitch` must cover `width * bpp` and
    /// `size` must cover `pitch * height`, else `None`.
    pub fn framebuffer_opt(&self) -> Option<Framebuffer> {
        let fb = self.framebuffer;
        if !(self.is_valid()
            && self.has_framebuffer != 0
            && fb.base != 0
            && fb.size != 0
            && fb.width != 0
            && fb.height != 0
            && fb.pitch != 0
            && fb.bpp != 0)
        {
            return None;
        }
        let bytes_per_pixel = u64::from(fb.bpp).div_ceil(8);
        let min_pitch = u64::from(fb.width).saturating_mul(bytes_per_pixel);
        let min_size = u64::from(fb.pitch).saturating_mul(u64::from(fb.height));
        if u64::from(fb.pitch) < min_pitch || fb.size < min_size {
            return None;
        }
        Some(fb)
    }

    /// Store the ACPI RSDP physical address; `0` is rejected (no mutation).
    ///
    /// The loader calls this only after the configuration-table selector
    /// returned a non-zero pointer; a zero address is "absent", never a
    /// valid table.
    pub fn set_rsdp(&mut self, phys: u64) -> bool {
        if phys == 0 {
            return false;
        }
        self.rsdp_phys = phys;
        true
    }

    /// RSDP physical address, or `None` when absent (`0`).
    pub fn rsdp_phys_opt(&self) -> Option<u64> {
        if self.rsdp_phys == 0 {
            None
        } else {
            Some(self.rsdp_phys)
        }
    }
}

// Compile-time guards (review #23): BootInfo is Clone-only by perf-first
// rule. Re-adding `Copy` trips E0119 here (verified: !Copy compiles, Copy
// conflicts), so the regression cannot slip in silently.
trait _BootInfoMustNotBeCopy {}
impl _BootInfoMustNotBeCopy for BootInfo {}
impl<T: Copy> _BootInfoMustNotBeCopy for T {}

// Exact layout guard: 16 header + 128*24 regions + 4 flag + 32 fb + 8 rsdp =
// 3136 payload (8-byte aligned). Tightens the old `> 2048` check so
// accidental field growth/shrinkage fails fast (bump the literal +
// BOOTINFO_VERSION on intentional change).
const _: () = assert!(core::mem::size_of::<BootInfo>() == 3136);

impl Default for BootInfo {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for MemoryKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            MemoryKind::Reserved => "reserved",
            MemoryKind::Usable => "usable",
            MemoryKind::Reclaimable => "reclaimable",
            MemoryKind::Acpi => "acpi",
            MemoryKind::Firmware => "firmware",
        };
        f.write_str(s)
    }
}

/// Write an ASCII string through a byte callback (serial/COM1 writer pattern).
///
/// Same sink style as `baseos-serial-marker::write_marker`: the UEFI guest
/// passes a COM1 byte writer, host tests pass a `Vec` collector.
pub fn write_str<E>(emit: &mut impl FnMut(u8) -> Result<(), E>, s: &str) -> Result<(), E> {
    for &b in s.as_bytes() {
        emit(b)?;
    }
    Ok(())
}

/// Write a `u64` as lowercase `0x...` hex (no leading-zero padding).
pub fn write_u64_hex<E>(emit: &mut impl FnMut(u8) -> Result<(), E>, v: u64) -> Result<(), E> {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    write_str(emit, "0x")?;
    if v == 0 {
        return write_str(emit, "0");
    }
    let mut buf = [0u8; 16];
    let mut n = 0usize;
    let mut x = v;
    while x > 0 {
        buf[n] = DIGITS[(x & 0xF) as usize];
        n += 1;
        x >>= 4;
    }
    while n > 0 {
        n -= 1;
        emit(buf[n])?;
    }
    Ok(())
}

/// Write a `u64` as decimal (no padding).
pub fn write_u64_dec<E>(emit: &mut impl FnMut(u8) -> Result<(), E>, v: u64) -> Result<(), E> {
    if v == 0 {
        return write_str(emit, "0");
    }
    let mut buf = [0u8; 20];
    let mut n = 0usize;
    let mut x = v;
    while x > 0 {
        buf[n] = b'0' + (x % 10) as u8;
        n += 1;
        x /= 10;
    }
    while n > 0 {
        n -= 1;
        emit(buf[n])?;
    }
    Ok(())
}

/// Emit a two-line `BootInfo` serial summary through a byte callback.
///
/// Line 1: `BOOTINFO valid=<0|1> regions=<n> usable=<0x...>` — `usable` is
/// `usable_bytes()` (0 on corrupt header, same mask as documented there).
/// Line 2: raw framebuffer geometry plus the gated verdict, so a `None`
/// verdict stays diagnosable on serial (review #25 suggestion):
/// `FB present=<0|1> base=<0x...> size=<0x...> <WxH> pitch=<n> bpp=<n>`.
///
/// `no_std`-clean (core only); the UEFI guest reuses this for its COM1
/// debug print once `GetMemoryMap`/GOP fill the struct.
pub fn write_boot_summary<E>(
    info: &BootInfo,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "BOOTINFO valid=")?;
    write_u64_dec(emit, u64::from(info.is_valid()))?;
    write_str(emit, " regions=")?;
    write_u64_dec(emit, u64::from(info.region_count))?;
    write_str(emit, " usable=")?;
    write_u64_hex(emit, info.usable_bytes())?;
    write_str(emit, "\n")?;
    write_str(emit, "FB present=")?;
    write_u64_dec(emit, u64::from(info.framebuffer_opt().is_some()))?;
    write_str(emit, " base=")?;
    write_u64_hex(emit, info.framebuffer.base)?;
    write_str(emit, " size=")?;
    write_u64_hex(emit, info.framebuffer.size)?;
    write_str(emit, " ")?;
    write_u64_dec(emit, u64::from(info.framebuffer.width))?;
    write_str(emit, "x")?;
    write_u64_dec(emit, u64::from(info.framebuffer.height))?;
    write_str(emit, " pitch=")?;
    write_u64_dec(emit, u64::from(info.framebuffer.pitch))?;
    write_str(emit, " bpp=")?;
    write_u64_dec(emit, u64::from(info.framebuffer.bpp))?;
    write_str(emit, "\n")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_handoff_is_valid_and_empty() {
        let info = BootInfo::new();
        assert!(info.is_valid());
        assert_eq!(info.memory_map().len(), 0);
        assert_eq!(info.usable_bytes(), 0);
        assert_eq!(info.framebuffer_opt(), None);
    }

    #[test]
    fn bad_magic_or_version_fails_validation() {
        let mut info = BootInfo::new();
        info.magic = 0;
        assert!(!info.is_valid());
        assert_eq!(info.memory_map().len(), 0);
        let mut info = BootInfo::new();
        info.version = BOOTINFO_VERSION + 1;
        assert!(!info.is_valid());
    }

    #[test]
    fn push_and_sum_usable_ignores_reserved() {
        let mut info = BootInfo::new();
        assert!(info.push_region(MemoryRegion::new(0x1000, 4, MemoryKind::Usable)));
        assert!(info.push_region(MemoryRegion::new(0x5000, 1, MemoryKind::Reserved)));
        assert!(info.push_region(MemoryRegion::new(0x9000, 2, MemoryKind::Usable)));
        assert_eq!(info.memory_map().len(), 3);
        assert_eq!(info.usable_bytes(), 6 * PAGE_SIZE);
    }

    #[test]
    fn full_map_rejects_extra_region() {
        let mut info = BootInfo::new();
        for i in 0..MAX_MEM_REGIONS {
            assert!(info.push_region(MemoryRegion::new(i as u64 * 0x1000, 1, MemoryKind::Usable)));
        }
        assert!(!info.push_region(MemoryRegion::new(0xFFFF_0000, 1, MemoryKind::Usable)));
        assert_eq!(info.memory_map().len(), MAX_MEM_REGIONS);
        assert_eq!(info.usable_bytes(), MAX_MEM_REGIONS as u64 * PAGE_SIZE);
    }

    #[test]
    fn framebuffer_present_only_with_flag() {
        let mut info = BootInfo::new();
        info.framebuffer = Framebuffer {
            base: 0x8000_0000,
            size: 8 * 1024 * 1024,
            width: 1024,
            height: 768,
            pitch: 4096,
            bpp: 32,
        };
        assert_eq!(info.framebuffer_opt(), None);
        info.has_framebuffer = 1;
        assert_eq!(info.framebuffer_opt(), Some(info.framebuffer));
    }

    #[test]
    fn framebuffer_flag_with_empty_or_degenerate_descriptor_is_none() {
        // Flag set but descriptor empty (review #19 finding 2).
        let mut info = BootInfo::new();
        info.has_framebuffer = 1;
        assert_eq!(info.framebuffer_opt(), None);
        // Size present but zero dimensions still absent.
        info.framebuffer = Framebuffer {
            base: 0x8000_0000,
            size: 8 * 1024 * 1024,
            width: 0,
            height: 768,
            pitch: 4096,
            bpp: 32,
        };
        assert_eq!(info.framebuffer_opt(), None);
        // Fully populated descriptor is present.
        info.framebuffer.width = 1024;
        assert_eq!(info.framebuffer_opt(), Some(info.framebuffer));
    }

    #[test]
    fn framebuffer_zero_base_pitch_or_bpp_is_none() {
        // Review #21 residual (a): size+dims nonzero is not enough — a
        // zero base or zero pitch/bpp would hand the kernel a bad descriptor.
        let mut info = BootInfo::new();
        info.has_framebuffer = 1;
        let good = Framebuffer {
            base: 0x8000_0000,
            size: 8 * 1024 * 1024,
            width: 1024,
            height: 768,
            pitch: 4096,
            bpp: 32,
        };
        info.framebuffer = good;
        assert_eq!(info.framebuffer_opt(), Some(good));
        info.framebuffer.base = 0;
        assert_eq!(info.framebuffer_opt(), None);
        info.framebuffer = good;
        info.framebuffer.pitch = 0;
        assert_eq!(info.framebuffer_opt(), None);
        info.framebuffer = good;
        info.framebuffer.bpp = 0;
        assert_eq!(info.framebuffer_opt(), None);
    }

    #[test]
    fn corrupt_header_masks_usable_bytes_to_zero() {
        // Review #21 residual (b): invalid header reports 0, same as
        // valid-empty — locks the mask behavior so callers remember to
        // check is_valid() instead of relying on usable_bytes() alone.
        // Review #23 adds try_usable_bytes(): None on corrupt, Some on valid.
        let mut info = BootInfo::new();
        assert!(info.push_region(MemoryRegion::new(0x1000, 4, MemoryKind::Usable)));
        assert_eq!(info.usable_bytes(), 4 * PAGE_SIZE);
        assert_eq!(info.try_usable_bytes(), Some(4 * PAGE_SIZE));
        info.magic = 0;
        assert!(!info.is_valid());
        assert_eq!(info.memory_map().len(), 0);
        assert_eq!(info.usable_bytes(), 0);
        assert_eq!(info.try_usable_bytes(), None);
        // Valid-but-empty stays Some(0): distinct from corrupt None.
        let empty = BootInfo::new();
        assert_eq!(empty.try_usable_bytes(), Some(0));
    }

    #[test]
    fn framebuffer_inconsistent_geometry_is_none() {
        // Review #23: pitch must cover width*bpp, size must cover pitch*height.
        let mut info = BootInfo::new();
        info.has_framebuffer = 1;
        let good = Framebuffer {
            base: 0x8000_0000,
            size: 8 * 1024 * 1024,
            width: 1024,
            height: 768,
            pitch: 4096,
            bpp: 32,
        };
        info.framebuffer = good;
        assert_eq!(info.framebuffer_opt(), Some(good));
        // Undersized: size smaller than pitch*height.
        info.framebuffer.size = 4096 * 100;
        assert_eq!(info.framebuffer_opt(), None);
        // Narrow pitch: pitch smaller than width * bytes_per_pixel.
        info.framebuffer = good;
        info.framebuffer.pitch = 1000;
        assert_eq!(info.framebuffer_opt(), None);
    }

    #[test]
    fn handoff_passes_by_reference_and_clones() {
        // BootInfo is Clone-only (no Copy): ~3 KB must not move by value.
        // Regression guards (review #21 residual c, tightened review #23):
        // exact size_of == 3136 plus a compile-time E0119 conflict guard at
        // module scope (re-adding `Copy` fails the build, verified).
        assert_eq!(core::mem::size_of::<BootInfo>(), 3136);
        fn accepts_ref(info: &BootInfo) -> bool {
            info.is_valid()
        }
        let info = BootInfo::new();
        assert!(accepts_ref(&info));
        let dup = info.clone();
        assert_eq!(dup, info);
    }

    #[test]
    fn region_end_math_saturates() {
        let r = MemoryRegion::new(u64::MAX - 0x1000, 4, MemoryKind::Usable);
        assert_eq!(r.size_bytes(), 4 * PAGE_SIZE);
        assert_eq!(r.end(), u64::MAX);
    }

    fn emit_to_vec(write: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
        let mut out = Vec::new();
        write(&mut out);
        out
    }

    #[test]
    fn hex_and_dec_helpers_emit_expected_text() {
        let hex = emit_to_vec(|out: &mut Vec<u8>| {
            write_u64_hex::<core::convert::Infallible>(
                &mut |b| {
                    out.push(b);
                    Ok(())
                },
                0,
            )
            .unwrap()
        });
        assert_eq!(hex, b"0x0");
        let hex = emit_to_vec(|out: &mut Vec<u8>| {
            write_u64_hex::<core::convert::Infallible>(
                &mut |b| {
                    out.push(b);
                    Ok(())
                },
                0x8000_0000,
            )
            .unwrap()
        });
        assert_eq!(hex, b"0x80000000");
        let hex = emit_to_vec(|out: &mut Vec<u8>| {
            write_u64_hex::<core::convert::Infallible>(
                &mut |b| {
                    out.push(b);
                    Ok(())
                },
                u64::MAX,
            )
            .unwrap()
        });
        assert_eq!(hex, b"0xffffffffffffffff");
        let dec = emit_to_vec(|out: &mut Vec<u8>| {
            write_u64_dec::<core::convert::Infallible>(
                &mut |b| {
                    out.push(b);
                    Ok(())
                },
                0,
            )
            .unwrap()
        });
        assert_eq!(dec, b"0");
        let dec = emit_to_vec(|out: &mut Vec<u8>| {
            write_u64_dec::<core::convert::Infallible>(
                &mut |b| {
                    out.push(b);
                    Ok(())
                },
                1024,
            )
            .unwrap()
        });
        assert_eq!(dec, b"1024");
    }

    #[test]
    fn boot_summary_reports_valid_map_and_fb_geometry() {
        // Valid map + good FB: both verdicts 1 and raw geometry visible.
        let mut info = BootInfo::new();
        assert!(info.push_region(MemoryRegion::new(0x1000, 4, MemoryKind::Usable)));
        info.has_framebuffer = 1;
        info.framebuffer = Framebuffer {
            base: 0x8000_0000,
            size: 8 * 1024 * 1024,
            width: 1024,
            height: 768,
            pitch: 4096,
            bpp: 32,
        };
        let mut out = Vec::new();
        write_boot_summary::<core::convert::Infallible>(&info, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        let text = std::string::String::from_utf8(out).unwrap();
        assert!(
            text.contains("BOOTINFO valid=1 regions=1 usable=0x4000"),
            "{text}"
        );
        assert!(
            text.contains("FB present=1 base=0x80000000 size=0x800000 1024x768 pitch=4096 bpp=32"),
            "{text}"
        );
    }

    #[test]
    fn boot_summary_stays_diagnosable_when_fb_gated_to_none() {
        // Review #25: corrupt geometry must still print raw fields so the
        // serial capture shows WHY framebuffer_opt() is None.
        let mut info = BootInfo::new();
        info.has_framebuffer = 1;
        info.framebuffer = Framebuffer {
            base: 0x8000_0000,
            size: 4096 * 100, // undersized vs pitch*height -> None
            width: 1024,
            height: 768,
            pitch: 4096,
            bpp: 32,
        };
        assert_eq!(info.framebuffer_opt(), None);
        let mut out = Vec::new();
        write_boot_summary::<core::convert::Infallible>(&info, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        let text = std::string::String::from_utf8(out).unwrap();
        assert!(text.contains("FB present=0"), "{text}");
        assert!(text.contains("1024x768 pitch=4096 bpp=32"), "{text}");
    }

    #[test]
    fn uefi_type_mapping_covers_arch_kinds() {
        // Guest GetMemoryMap loop depends on this; unknown types must be Reserved.
        assert_eq!(MemoryKind::from_uefi_type(7), MemoryKind::Usable);
        for t in [1u32, 2, 3, 4] {
            assert_eq!(
                MemoryKind::from_uefi_type(t),
                MemoryKind::Reclaimable,
                "{t}"
            );
        }
        for t in [9u32, 10] {
            assert_eq!(MemoryKind::from_uefi_type(t), MemoryKind::Acpi, "{t}");
        }
        for t in [5u32, 6, 11, 12, 13] {
            assert_eq!(MemoryKind::from_uefi_type(t), MemoryKind::Firmware, "{t}");
        }
        for t in [0u32, 8, 14, 15, u32::MAX] {
            assert_eq!(MemoryKind::from_uefi_type(t), MemoryKind::Reserved, "{t}");
        }
        // End-to-end through push_efi_descriptor.
        let mut info = BootInfo::new();
        assert!(info.push_efi_descriptor(7, 0x1000, 1));
        assert!(info.push_efi_descriptor(99, 0x5000, 2));
        assert_eq!(info.memory_map()[0].kind, MemoryKind::Usable);
        assert_eq!(info.memory_map()[1].kind, MemoryKind::Reserved);
        assert_eq!(info.usable_bytes(), PAGE_SIZE);
    }

    #[test]
    fn boot_summary_locks_corrupt_header_output() {
        // Review #27 nit 1 (cheapest disconfirm): corrupt header prints
        // valid=0 with usable=0x0 (same mask as valid-empty); the valid=
        // flag is the disambiguator, locked here so any format change fails.
        let mut info = BootInfo::new();
        assert!(info.push_region(MemoryRegion::new(0x1000, 4, MemoryKind::Usable)));
        info.magic = 0;
        assert!(!info.is_valid());
        let mut out = Vec::new();
        write_boot_summary::<core::convert::Infallible>(&info, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        let text = std::string::String::from_utf8(out).unwrap();
        assert!(text.contains("BOOTINFO valid=0"), "{text}");
        assert!(text.contains("usable=0x0"), "{text}");
        // Contrast: valid-empty prints the same usable but valid=1.
        let empty = BootInfo::new();
        let mut out = Vec::new();
        write_boot_summary::<core::convert::Infallible>(&empty, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        let text = std::string::String::from_utf8(out).unwrap();
        assert!(
            text.contains("BOOTINFO valid=1 regions=0 usable=0x0"),
            "{text}"
        );
    }

    #[test]
    fn boot_summary_covers_valid_zero_region_path() {
        // Review #27 nit 2: the valid=0 (corrupt) path had no summary test
        // with the guest slice; pin the full two-line shape here.
        let mut info = BootInfo::new();
        info.version = BOOTINFO_VERSION + 1;
        assert!(!info.is_valid());
        assert_eq!(info.framebuffer_opt(), None);
        let mut out = Vec::new();
        write_boot_summary::<core::convert::Infallible>(&info, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        let text = std::string::String::from_utf8(out).unwrap();
        let mut lines = text.lines();
        let l1 = lines.next().unwrap();
        let l2 = lines.next().unwrap();
        assert!(l1.starts_with("BOOTINFO valid=0 regions="), "{text}");
        assert!(l2.starts_with("FB present=0 base="), "{text}");
        assert!(lines.next().is_none(), "{text}");
    }

    #[test]
    fn fill_from_gop_mode_parses_rgb_format_and_gates_geometry() {
        // Format 0 (RGB 8-bit-per-color): 32 bpp, pitch = ppsl * 4.
        let mut info_bytes = vec![0u8; 36];
        info_bytes[4..8].copy_from_slice(&1024u32.to_le_bytes());
        info_bytes[8..12].copy_from_slice(&768u32.to_le_bytes());
        info_bytes[12..16].copy_from_slice(&0u32.to_le_bytes());
        info_bytes[32..36].copy_from_slice(&1024u32.to_le_bytes());
        let mut info = BootInfo::new();
        assert!(info.fill_from_gop_mode(0x8000_0000, 8 * 1024 * 1024, &info_bytes));
        assert_eq!(info.has_framebuffer, 1);
        assert_eq!(
            info.framebuffer_opt(),
            Some(Framebuffer {
                base: 0x8000_0000,
                size: 8 * 1024 * 1024,
                width: 1024,
                height: 768,
                pitch: 4096,
                bpp: 32,
            })
        );
        // Zero base or size fails closed (no mutation of the flag).
        let mut info = BootInfo::new();
        assert!(!info.fill_from_gop_mode(0, 8 * 1024 * 1024, &info_bytes));
        assert!(!info.fill_from_gop_mode(0x8000_0000, 0, &info_bytes));
        assert_eq!(info.has_framebuffer, 0);
        // Undersized info buffer fails closed.
        assert!(!info.fill_from_gop_mode(0x8000_0000, 4096, &info_bytes[..35]));
    }

    #[test]
    fn fill_from_gop_mode_bitmask_bpp_and_blt_only_fails() {
        // Format 2 (PixelBitMask): bpp = popcount of the four channel masks.
        let mut info_bytes = vec![0u8; 36];
        info_bytes[4..8].copy_from_slice(&800u32.to_le_bytes());
        info_bytes[8..12].copy_from_slice(&600u32.to_le_bytes());
        info_bytes[12..16].copy_from_slice(&2u32.to_le_bytes());
        // Red/green/blue 8-bit masks + no reserved bits -> 24 bpp.
        info_bytes[16..20].copy_from_slice(&0x00FF_0000u32.to_le_bytes());
        info_bytes[20..24].copy_from_slice(&0x0000_FF00u32.to_le_bytes());
        info_bytes[24..28].copy_from_slice(&0x0000_00FFu32.to_le_bytes());
        info_bytes[28..32].copy_from_slice(&0u32.to_le_bytes());
        info_bytes[32..36].copy_from_slice(&800u32.to_le_bytes());
        let mut info = BootInfo::new();
        assert!(info.fill_from_gop_mode(0x8000_0000, 800 * 600 * 3, &info_bytes));
        assert_eq!(info.framebuffer.bpp, 24);
        assert_eq!(info.framebuffer.pitch, 2400);
        assert!(info.framebuffer_opt().is_some());
        // Format 3 (PixelBltOnly): no linear framebuffer -> fail closed.
        info_bytes[12..16].copy_from_slice(&3u32.to_le_bytes());
        let mut info = BootInfo::new();
        assert!(!info.fill_from_gop_mode(0x8000_0000, 4096, &info_bytes));
        assert_eq!(info.has_framebuffer, 0);
        // Format 4+ (PixelFormatMax / unknown) -> fail closed.
        info_bytes[12..16].copy_from_slice(&4u32.to_le_bytes());
        assert!(!info.fill_from_gop_mode(0x8000_0000, 4096, &info_bytes));
        // Zero resolution or ppsl -> fail closed.
        info_bytes[12..16].copy_from_slice(&0u32.to_le_bytes());
        info_bytes[4..8].copy_from_slice(&0u32.to_le_bytes());
        assert!(!info.fill_from_gop_mode(0x8000_0000, 4096, &info_bytes));
    }

    fn fake_efi_desc(ty: u32, phys: u64, pages: u64, stride: usize) -> Vec<u8> {
        // Minimal EFI_MEMORY_DESCRIPTOR bytes: Type@0, PhysicalStart@8,
        // NumberOfPages@24; rest zero. Stride may exceed 40 (firmware pad).
        let mut d = vec![0u8; stride];
        d[0..4].copy_from_slice(&ty.to_le_bytes());
        d[8..16].copy_from_slice(&phys.to_le_bytes());
        d[24..32].copy_from_slice(&pages.to_le_bytes());
        d
    }

    #[test]
    fn fill_from_raw_descriptors_parses_firmware_stride() {
        // Two descriptors with a 48-byte firmware stride (40 + 8 pad).
        let mut raw = Vec::new();
        raw.extend(fake_efi_desc(7, 0x1000, 4, 48));
        raw.extend(fake_efi_desc(4, 0x5000, 2, 48));
        let mut info = BootInfo::new();
        assert_eq!(info.fill_from_raw_descriptors(&raw, 48), 2);
        assert_eq!(info.memory_map().len(), 2);
        assert_eq!(info.memory_map()[0].kind, MemoryKind::Usable);
        assert_eq!(info.memory_map()[1].kind, MemoryKind::Reclaimable);
        assert_eq!(info.usable_bytes(), 4 * PAGE_SIZE);
        // Undersized stride parses nothing; trailing partial stride ignored.
        let mut info = BootInfo::new();
        assert_eq!(info.fill_from_raw_descriptors(&raw, 16), 0);
        let mut cut = raw.clone();
        cut.push(0xAA);
        let mut info = BootInfo::new();
        assert_eq!(info.fill_from_raw_descriptors(&cut, 48), 2);
    }

    #[test]
    fn fill_from_raw_descriptors_truncates_at_inline_cap() {
        // Review #29 risk 1: 130 firmware descriptors exceed the 128-entry
        // inline map. Only the first 128 are stored; the caller detects the
        // loss via pushed (128) vs total (raw.len() / desc_size = 130).
        let mut raw = Vec::new();
        for i in 0..130u64 {
            raw.extend(fake_efi_desc(7, 0x1000 + i * 0x1000, 1, 48));
        }
        let total = raw.len() / 48;
        assert_eq!(total, 130);
        let mut info = BootInfo::new();
        let pushed = info.fill_from_raw_descriptors(&raw, 48);
        assert_eq!(pushed, MAX_MEM_REGIONS);
        assert_eq!(pushed, 128);
        assert_eq!(info.memory_map().len(), MAX_MEM_REGIONS);
        assert_eq!(info.region_count as usize, MAX_MEM_REGIONS);
        assert!(
            pushed < total,
            "truncation must be detectable: {pushed}/{total}"
        );
    }

    fn config_entry(guid: [u8; 16], ptr: u64) -> Vec<u8> {
        let mut e = Vec::with_capacity(CONFIG_TABLE_ENTRY_SIZE);
        e.extend_from_slice(&guid);
        e.extend_from_slice(&ptr.to_le_bytes());
        e
    }

    #[test]
    fn rsdp_selector_prefers_acpi20_and_falls_back_to_acpi10() {
        // ACPI 1.0 present alone -> selected.
        let raw = config_entry(ACPI_10_TABLE_GUID, 0x7F00_0000);
        assert_eq!(rsdp_from_config_tables(&raw, 1), Some(0x7F00_0000));
        // ACPI 2.0 later in the array wins over an earlier ACPI 1.0 entry.
        let mut raw = config_entry(ACPI_10_TABLE_GUID, 0x7F00_0000);
        raw.extend(config_entry([0xAA; 16], 0x1234));
        raw.extend(config_entry(ACPI_20_TABLE_GUID, 0x7F00_1000));
        assert_eq!(rsdp_from_config_tables(&raw, 3), Some(0x7F00_1000));
        // No ACPI entry -> None.
        let raw = config_entry([0xBB; 16], 0x4000);
        assert_eq!(rsdp_from_config_tables(&raw, 1), None);
        // Zero pointer is skipped, not returned.
        let raw = config_entry(ACPI_20_TABLE_GUID, 0);
        assert_eq!(rsdp_from_config_tables(&raw, 1), None);
        // Entry count past the buffer fails closed instead of reading OOB
        // (first entry does not match, so the scan reaches the missing one).
        let raw = config_entry([0xCC; 16], 0x4000);
        assert_eq!(rsdp_from_config_tables(&raw, 2), None);
        // Zero entries never scan.
        assert_eq!(rsdp_from_config_tables(&raw, 0), None);
    }

    #[test]
    fn set_rsdp_rejects_zero_and_reports_opt() {
        let mut info = BootInfo::new();
        assert_eq!(info.rsdp_phys_opt(), None);
        assert!(!info.set_rsdp(0));
        assert_eq!(info.rsdp_phys, 0);
        assert!(info.set_rsdp(0x7F00_0000));
        assert_eq!(info.rsdp_phys_opt(), Some(0x7F00_0000));
        assert!(info.is_valid());
    }
}
