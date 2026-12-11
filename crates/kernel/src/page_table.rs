//! S04 stage-1 page-table abstraction (host-testable software model).
//!
//! Safe wrapper around x86-64 paging semantics: 4 KiB pages, PRESENT /
//! WRITABLE / USER / NO-EXECUTE permission bits, plus a GUARD bit for
//! stack-guard pages. The rest of the kernel must go through this module
//! instead of manipulating entries directly (implementation-guide §7).
//!
//! Stage 1 is a fixed-capacity software model (`64` mappings, sorted
//! linear scan) so map/unmap/permission/guard behavior is fully
//! unit-testable on the host with no allocator and no `unsafe`. Hardware
//! PTE encode + index/`CR3` helpers below are the second half of the slice:
//! pure `core`-only functions the guest loader will call, with the `GUARD`
//! (bit 9) masking obligation pinned by tests. The permission-check contract
//! (`check`) already mirrors the fault kinds the guest stub will assert.
//!
//! Hardware scope (this slice is encode-only, no guest wiring yet):
//! sorted insert + linear scan is `O(n)`, fine for 64 software entries but
//! must not carry to a hardware walker; the guest walker indexes each level
//! directly via [`page_table_index`]. After loading a real PTE the guest must
//! `invlpg` the page (or reload `CR3`) — stale TLB entries are not modeled
//! here. `Accessed` (bit 5) / `Dirty` (bit 6) are set by hardware and load as
//! 0 from [`pte_encode`]; software must never branch on them. Guest `CR3`
//! load + QEMU boot with e2e fault-line asserts ride with the next
//! guest-touching slice (guest untouched here).
//!
//! `no_std`-clean (`core` only).

use baseos_boot_info::BootInfo;

use crate::frame_alloc::FrameAllocator;

/// Page shift for 4 KiB pages.
pub const PAGE_SHIFT: u32 = 12;
/// Page size in bytes.
pub const PAGE_SIZE: u64 = 1 << PAGE_SHIFT;
/// Page offset mask (`virt & PAGE_OFFSET_MASK`).
pub const PAGE_OFFSET_MASK: u64 = PAGE_SIZE - 1;

/// Page-table permission bits (x86-64 PTE semantics subset).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageFlags(u64);

impl PageFlags {
    /// No bits set.
    pub const NONE: Self = Self(0);
    /// Page is present (clear means `NotPresent` on access).
    pub const PRESENT: Self = Self(1 << 0);
    /// Writes allowed (clear means `ReadOnly` on write).
    pub const WRITABLE: Self = Self(1 << 1);
    /// User-accessible (clear means supervisor-only: `UserViolation`).
    pub const USER: Self = Self(1 << 2);
    /// No-execute (set means `NoExec` on instruction fetch).
    pub const NO_EXEC: Self = Self(1 << 63);
    /// Guard page: every access faults with [`Fault::Guard`], even reads.
    pub const GUARD: Self = Self(1 << 9);

    /// Empty flag set.
    #[must_use]
    pub const fn empty() -> Self {
        Self::NONE
    }

    /// Raw bits.
    #[must_use]
    pub const fn bits(self) -> u64 {
        self.0
    }

    /// Rebuild from raw bits (decode path; `GUARD` naturally absent when the
    /// bits came from [`pte_decoded_flags`]).
    ///
    /// Masked to [`TRUSTED_FLAGS_MASK`] (REVIEW #122 finding 1): raw `u64`
    /// callers cannot forge `Accessed`/`Dirty` or reserved bits; `GUARD`
    /// itself stays forgeable by construction (OS state), so treat it as
    /// trusted-only input.
    #[must_use]
    pub const fn from_bits(bits: u64) -> Self {
        Self(bits & TRUSTED_FLAGS_MASK)
    }

    /// True when all bits in `other` are set in `self`.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Bitwise union.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl core::ops::BitOr for PageFlags {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        self.union(rhs)
    }
}

/// `map` / `unmap` failure modes (all fail-closed: no table mutation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapError {
    /// `virt` or `phys` is not 4 KiB aligned.
    Misaligned,
    /// `virt` page already has a mapping.
    AlreadyMapped,
    /// `virt` page has no mapping.
    NotMapped,
    /// Fixed-capacity table is full.
    TableFull,
    /// Flags carry neither `PRESENT` nor `GUARD` (an unusable entry).
    InvalidFlags,
}

/// Page-fault kinds reported by [`PageTable::check`] (mirrors the guest
/// fault stub the e2e script will assert in a later slice).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// No mapping covers `virt` (or entry lacks `PRESENT`).
    NotPresent,
    /// Write to a read-only mapping.
    ReadOnly,
    /// Instruction fetch from a `NO_EXEC` mapping.
    NoExec,
    /// User access to a supervisor-only mapping.
    UserViolation,
    /// Any access to a `GUARD` page.
    Guard,
}

/// Access kind under test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessKind {
    /// Data read (always allowed when present and visible).
    Read,
    /// Data write (needs `WRITABLE`).
    Write,
    /// Instruction fetch (blocked by `NO_EXEC`).
    Execute,
}

/// Maximum mappings in the stage-1 model (static, no allocator).
pub const MAX_MAPPINGS: usize = 64;

/// One mapped 4 KiB page: aligned bases plus permission bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Mapping {
    virt_base: u64,
    phys_base: u64,
    flags: PageFlags,
}

/// Stage-1 page table: sorted fixed-capacity map of 4 KiB pages.
///
/// Sorted by `virt_base` so `translate`/`check` scan in address order and
/// tests can pin iteration-independent behavior. `count <= MAX_MAPPINGS`.
#[derive(Debug, Clone)]
pub struct PageTable {
    entries: [Option<Mapping>; MAX_MAPPINGS],
    count: usize,
}

impl PageTable {
    /// Empty table.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: [None; MAX_MAPPINGS],
            count: 0,
        }
    }

    /// Number of mapped pages.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.count
    }

    /// True when no pages are mapped.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Map one 4 KiB page: `virt -> phys` with `flags`.
    ///
    /// Requires 4 KiB alignment on both addresses and at least one of
    /// `PRESENT` / `GUARD` in `flags`. Duplicate `virt` pages and a full
    /// table fail closed with no mutation.
    ///
    /// Physical aliasing is intended: mapping the same `phys` at two
    /// different `virt` pages succeeds (shared / copy-on-write foundations).
    /// Only `virt` duplicates are rejected.
    pub fn map(&mut self, virt: u64, phys: u64, flags: PageFlags) -> Result<(), MapError> {
        if virt & PAGE_OFFSET_MASK != 0 || phys & PAGE_OFFSET_MASK != 0 {
            return Err(MapError::Misaligned);
        }
        if !flags.contains(PageFlags::PRESENT) && !flags.contains(PageFlags::GUARD) {
            return Err(MapError::InvalidFlags);
        }
        if self.find_index(virt).is_some() {
            return Err(MapError::AlreadyMapped);
        }
        if self.count >= MAX_MAPPINGS {
            return Err(MapError::TableFull);
        }
        let mapping = Mapping {
            virt_base: virt,
            phys_base: phys,
            flags,
        };
        // Sorted insert at the first entry with a larger base.
        let mut idx = 0;
        while idx < self.count {
            if let Some(e) = self.entries[idx] {
                if e.virt_base > virt {
                    break;
                }
            }
            idx += 1;
        }
        for k in (idx..self.count).rev() {
            self.entries[k + 1] = self.entries[k];
        }
        self.entries[idx] = Some(mapping);
        self.count += 1;
        Ok(())
    }

    /// Remove the mapping with `virt_base == virt`.
    ///
    /// `virt` must be the page-aligned base (intra-page offsets fail with
    /// `Misaligned` — this is unmap-of-exact-page, not unmap-of-containing-page);
    /// unmapped pages fail with `NotMapped`.
    pub fn unmap(&mut self, virt: u64) -> Result<(), MapError> {
        if virt & PAGE_OFFSET_MASK != 0 {
            return Err(MapError::Misaligned);
        }
        let Some(idx) = self.find_index(virt) else {
            return Err(MapError::NotMapped);
        };
        for k in idx..self.count - 1 {
            self.entries[k] = self.entries[k + 1];
        }
        self.entries[self.count - 1] = None;
        self.count -= 1;
        Ok(())
    }

    /// Translate `virt` to `(phys, flags)`; `None` when unmapped.
    ///
    /// Raw unchecked translation — does NOT enforce permissions, including
    /// `GUARD` (a guard page still returns `Some`; bit 9 is OS-available and
    /// ignored by hardware). Use [`PageTable::check`] as the access gate;
    /// the hardware-PTE slice must mask bit 9 before loading a real PTE
    /// (see [`pte_encode`]). Kernel code outside tests must go through
    /// `check`; today `translate` has no non-test kernel callers (verified
    /// by searching for `translate(` under `crates/`), so the bypass is
    /// documentation-only until the guest walker lands.
    /// The low 12 bits pass through (`phys_base + offset`).
    #[must_use]
    pub fn translate(&self, virt: u64) -> Option<(u64, PageFlags)> {
        let base = virt & !PAGE_OFFSET_MASK;
        let offset = virt & PAGE_OFFSET_MASK;
        for slot in self.entries[..self.count].iter().flatten() {
            if slot.virt_base == base {
                return Some((slot.phys_base + offset, slot.flags));
            }
        }
        None
    }

    /// Permission check mirroring hardware fault priority: `Guard` first,
    /// then `NotPresent`, then `UserViolation`, then `ReadOnly` / `NoExec`.
    /// Returns the translated physical address on success.
    ///
    /// Priority is a software contract for the guest fault stub — hardware
    /// `#PF` sets U/S + R/W + I/D bits together with no order. `GUARD`-only
    /// (no `PRESENT`) intentionally reports `Guard`, not `NotPresent`. The
    /// `!PRESENT -> NotPresent` branch is unreachable under today's `map()`
    /// invariant (`!PRESENT` implies `GUARD`, already returned) and is
    /// retained for hardware-PTE parity where cleared-`PRESENT` entries are
    /// loadable.
    pub fn check(&self, virt: u64, kind: AccessKind, is_user: bool) -> Result<u64, Fault> {
        let base = virt & !PAGE_OFFSET_MASK;
        let offset = virt & PAGE_OFFSET_MASK;
        let mut found: Option<Mapping> = None;
        for slot in self.entries[..self.count].iter().flatten() {
            if slot.virt_base == base {
                found = Some(*slot);
                break;
            }
        }
        let m = found.ok_or(Fault::NotPresent)?;
        if m.flags.contains(PageFlags::GUARD) {
            return Err(Fault::Guard);
        }
        if !m.flags.contains(PageFlags::PRESENT) {
            return Err(Fault::NotPresent);
        }
        if is_user && !m.flags.contains(PageFlags::USER) {
            return Err(Fault::UserViolation);
        }
        match kind {
            AccessKind::Read => Ok(m.phys_base + offset),
            AccessKind::Write if !m.flags.contains(PageFlags::WRITABLE) => Err(Fault::ReadOnly),
            AccessKind::Write => Ok(m.phys_base + offset),
            AccessKind::Execute if m.flags.contains(PageFlags::NO_EXEC) => Err(Fault::NoExec),
            AccessKind::Execute => Ok(m.phys_base + offset),
        }
    }

    /// Index of the entry with `virt_base == virt`, if any.
    fn find_index(&self, virt: u64) -> Option<usize> {
        for (i, slot) in self.entries[..self.count].iter().enumerate() {
            if let Some(e) = slot {
                if e.virt_base == virt {
                    return Some(i);
                }
            }
        }
        None
    }
}

impl Default for PageTable {
    fn default() -> Self {
        Self::new()
    }
}

/// Proof that a physical range is identity-mapped and writable in the kernel
/// address space named at construction time.
///
/// Paging owns construction. The public mint path is the **unsafe**
/// [`IdentityWindow::from_kernel_root`], which walks the **active kernel
/// root** through a table lookup. It validates every 4 KiB page in
/// `[base, base + len)` as `virt == phys` with `PRESENT | WRITABLE`, without
/// `GUARD`, and without `USER` (device windows are kernel-only). A consumer
/// such as [`crate::nvme::IdentityPhys`] cannot fabricate one in safe code, so
/// a physical dereference is bounded to a range the kernel actually mapped
/// (REVIEW #1116 F1). Accessors re-check bounds, so an address outside the
/// proven window is refused even though the backend dereferences raw physical
/// addresses.
///
/// The detached [`PageTable`] model helper is crate-internal, so external safe
/// code cannot forge a witness from a table it built itself (REVIEW #1120 F1):
///
/// ```compile_fail
/// use baseos_kernel::page_table::{IdentityWindow, PageFlags, PageTable};
///
/// let mut pt = PageTable::new();
/// pt.map(0, 0, PageFlags::PRESENT.union(PageFlags::WRITABLE))
///     .unwrap();
/// let _ = IdentityWindow::from_page_table(&pt, 0, 4096);
/// ```
///
/// The active-root mint is `unsafe` because its proof is only as honest as the
/// caller's `lookup`: a lying lookup can forge a witness for any address,
/// including physical zero (REVIEW #1125 F1). External *safe* code therefore
/// cannot forge one; the caller must uphold the lookup contract below:
///
/// ```compile_fail
/// use baseos_kernel::page_table::{IdentityWindow, KernelRoot};
///
/// static FAKE: [u64; 512] = [1 << 0; 512];
/// let root = KernelRoot::new(0);
/// let _ = IdentityWindow::from_kernel_root(&root, 0, 4096, |_| Some(&FAKE));
/// ```
///
/// # Staleness (REVIEW #1120 F2)
///
/// The window records no `CR3`: it proves a property of `root.root()` *at
/// construction time only*. A window held across a `CR3` switch is no longer a
/// proof about the new address space; rebuild it from the new root before use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdentityWindow {
    base: u64,
    size: u64,
}

impl IdentityWindow {
    /// Build the witness for `[base, base + len)` by walking the active kernel
    /// root through `lookup`.
    ///
    /// This is the public mint path. `lookup(phys_base)` resolves a physical
    /// table frame to its `[u64; 512]` contents (guest: `phys_to_table_ptr`;
    /// tests: backing arrays) and is anchored at [`KernelRoot::root`], not at a
    /// caller-supplied table model. Returns `None` unless `base` and `len` are
    /// 4 KiB aligned, `len` is non-zero, `base + len` does not overflow, and
    /// every page translates to itself with `PRESENT | WRITABLE`, without
    /// `GUARD`, and without `USER`. Any gap, non-identity page, or lookup miss
    /// fails the whole window closed.
    ///
    /// # Safety
    ///
    /// `lookup` must return the true contents of the physical frame it is
    /// given, exactly as the CPU's paging hardware would read them from
    /// `root.root()`. A lookup that fabricates entries (for example one that
    /// returns a caller-owned array) can mint a witness for an address that is
    /// not actually identity-mapped, and the resulting [`crate::nvme::IdentityPhys`]
    /// will dereference that raw physical address. Pass only the real guest
    /// page-table reader.
    #[must_use]
    pub unsafe fn from_kernel_root<'a, F>(
        root: &KernelRoot,
        base: u64,
        len: u64,
        lookup: F,
    ) -> Option<Self>
    where
        F: Fn(u64) -> Option<&'a [u64; 512]>,
    {
        Self::validate_range(base, len, |virt| {
            walk_full_leaf_flags(root.root(), virt, &lookup).ok()
        })
    }

    /// Crate-internal model helper: build the witness from a detached
    /// [`PageTable`] (tests only). Production code must use
    /// [`IdentityWindow::from_kernel_root`] so the proof is tied to the active
    /// root rather than a model any caller can construct (REVIEW #1120 F1).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn from_page_table(pt: &PageTable, base: u64, len: u64) -> Option<Self> {
        Self::validate_range(base, len, |virt| pt.translate(virt))
    }

    /// Shared range validation: every page must be identity, present,
    /// writable, kernel-only, and non-guard.
    fn validate_range<G>(base: u64, len: u64, translate: G) -> Option<Self>
    where
        G: Fn(u64) -> Option<(u64, PageFlags)>,
    {
        if len == 0 || base & PAGE_OFFSET_MASK != 0 || len & PAGE_OFFSET_MASK != 0 {
            return None;
        }
        let end = base.checked_add(len)?;
        let mut virt = base;
        while virt < end {
            let (phys, flags) = translate(virt)?;
            if phys != virt
                || !flags.contains(PageFlags::PRESENT)
                || !flags.contains(PageFlags::WRITABLE)
                || flags.contains(PageFlags::GUARD)
                || flags.contains(PageFlags::USER)
            {
                return None;
            }
            virt += PAGE_SIZE;
        }
        Some(Self { base, size: len })
    }

    /// Window base (4 KiB aligned).
    #[must_use]
    pub const fn base(&self) -> u64 {
        self.base
    }

    /// Window size in bytes (a non-zero multiple of 4 KiB).
    #[must_use]
    pub const fn size_bytes(&self) -> u64 {
        self.size
    }

    /// True when the 4-byte dword at `addr` lies entirely inside the window.
    ///
    /// Pure bounds arithmetic: no dereference, so this cannot fault.
    #[must_use]
    pub const fn contains_dword(&self, addr: u64) -> bool {
        // `size >= 4096` by construction, so `size - 4` cannot underflow.
        addr.wrapping_sub(self.base) <= self.size - 4
    }

    /// True when the whole byte range `[addr, addr + len)` lies inside the
    /// window.
    ///
    /// Pure bounds arithmetic: no dereference, so this cannot fault. An empty
    /// range at the window end is accepted (nothing is touched); a range that
    /// wraps past `u64::MAX` is rejected.
    #[must_use]
    pub const fn contains_range(&self, addr: u64, len: u64) -> bool {
        let end = addr.wrapping_add(len);
        // `base + size` was proven not to overflow at construction.
        end >= addr && addr >= self.base && end <= self.base + self.size
    }
}

/// Proof that a physical range is identity-mapped and **readable** in the
/// kernel address space named at construction time.
///
/// This is the read-only sibling of [`IdentityWindow`], for firmware tables
/// (ACPI RSDP/XSDT/RSDT/MCFG) that a platform may map read-only. It validates
/// every 4 KiB page in `[base, base + len)` as `virt == phys` with `PRESENT`,
/// without `GUARD`, and without `USER`. Unlike [`IdentityWindow`] it does **not**
/// require `WRITABLE`, so a genuinely read-only firmware mapping is accepted
/// for reads (REVIEW #1150 F2). Because it proves no write permission it is
/// consumed only by [`crate::nvme::IdentityReadPhys`], a
/// [`PhysRead`](crate::nvme::PhysRead)-only backend; there is no
/// [`PhysWrite`](crate::nvme::PhysWrite) implementation for it.
///
/// The active-root mint is `unsafe` for the same lookup-honesty reason as
/// [`IdentityWindow::from_kernel_root`], and the staleness rule is identical:
/// the window records no `CR3`, so rebuild it after any address-space switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdentityReadWindow {
    base: u64,
    size: u64,
}

impl IdentityReadWindow {
    /// Build the read-only witness for `[base, base + len)` by walking the
    /// active kernel root through `lookup`.
    ///
    /// Returns `None` unless `base` and `len` are 4 KiB aligned, `len` is
    /// non-zero, `base + len` does not overflow, and every page translates to
    /// itself with `PRESENT`, without `GUARD`, and without `USER`. Any gap,
    /// non-identity page, or lookup miss fails the whole window closed.
    /// Writability is deliberately not required.
    ///
    /// # Safety
    ///
    /// `lookup` must return the true contents of the physical frame it is
    /// given, exactly as the CPU's paging hardware would read them from
    /// `root.root()`. A lookup that fabricates entries can mint a witness for
    /// an address that is not actually identity-mapped, and the resulting
    /// [`crate::nvme::IdentityReadPhys`] will dereference that raw physical
    /// address. Pass only the real guest page-table reader.
    #[must_use]
    pub unsafe fn from_kernel_root<'a, F>(
        root: &KernelRoot,
        base: u64,
        len: u64,
        lookup: F,
    ) -> Option<Self>
    where
        F: Fn(u64) -> Option<&'a [u64; 512]>,
    {
        Self::validate_range(base, len, |virt| {
            walk_full_leaf_flags(root.root(), virt, &lookup).ok()
        })
    }

    /// Crate-internal model helper: build the witness from a detached
    /// [`PageTable`] (tests only). Production code must use
    /// [`IdentityReadWindow::from_kernel_root`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn from_page_table(pt: &PageTable, base: u64, len: u64) -> Option<Self> {
        Self::validate_range(base, len, |virt| pt.translate(virt))
    }

    /// Shared range validation: every page must be identity, present,
    /// kernel-only, and non-guard. Writability is not required.
    fn validate_range<G>(base: u64, len: u64, translate: G) -> Option<Self>
    where
        G: Fn(u64) -> Option<(u64, PageFlags)>,
    {
        if len == 0 || base & PAGE_OFFSET_MASK != 0 || len & PAGE_OFFSET_MASK != 0 {
            return None;
        }
        let end = base.checked_add(len)?;
        let mut virt = base;
        while virt < end {
            let (phys, flags) = translate(virt)?;
            if phys != virt
                || !flags.contains(PageFlags::PRESENT)
                || flags.contains(PageFlags::GUARD)
                || flags.contains(PageFlags::USER)
            {
                return None;
            }
            virt += PAGE_SIZE;
        }
        Some(Self { base, size: len })
    }

    /// Window base (4 KiB aligned).
    #[must_use]
    pub const fn base(&self) -> u64 {
        self.base
    }

    /// Window size in bytes (a non-zero multiple of 4 KiB).
    #[must_use]
    pub const fn size_bytes(&self) -> u64 {
        self.size
    }

    /// True when the 4-byte dword at `addr` lies entirely inside the window.
    ///
    /// Pure bounds arithmetic: no dereference, so this cannot fault.
    #[must_use]
    pub const fn contains_dword(&self, addr: u64) -> bool {
        // `size >= 4096` by construction, so `size - 4` cannot underflow.
        addr.wrapping_sub(self.base) <= self.size - 4
    }
}

/// Physical-address field of a 4 KiB PTE / `CR3`: bits 12..=51.
pub const PTE_ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;
/// Page-size bit in a paging-structure entry (bit 7): when set at PDPT
/// (level 2) the entry maps a 1 GiB page, at PD (level 1) a 2 MiB page.
/// Set at PML4 (level 3) or PT (level 0) it is reserved and fails closed.
pub const PTE_PS_BIT: u64 = 1 << 7;
/// Offset mask within a 1 GiB large page (low 30 bits of `virt`).
pub const LARGE_1G_OFFSET_MASK: u64 = (1 << 30) - 1;
/// Offset mask within a 2 MiB large page (low 21 bits of `virt`).
pub const LARGE_2M_OFFSET_MASK: u64 = (1 << 21) - 1;
/// Hardware PTE flag bits this slice loads: PRESENT(0) / WRITABLE(1) /
/// USER(2) / NO_EXEC(63). `GUARD` (bit 9, OS-available) is never loaded.
pub const PTE_HW_FLAGS_MASK: u64 = (1 << 0) | (1 << 1) | (1 << 2) | (1 << 63);
/// Trusted software flag bits: HW loadable bits plus `GUARD` (bit 9).
/// [`PageFlags::from_bits`] masks to exactly this set so callers cannot
/// forge `Accessed`/`Dirty` (bits 5/6), other status bits, or reserved bits.
pub const TRUSTED_FLAGS_MASK: u64 = PTE_HW_FLAGS_MASK | (1 << 9);

/// Encode a hardware PTE from a 4 KiB-aligned `phys` base and `flags`.
///
/// Maps `PRESENT -> bit0`, `WRITABLE -> bit1`, `USER -> bit2`,
/// `NO_EXEC -> bit63`. `GUARD` (bit 9) is always masked to 0: hardware
/// ignores bit 9, and a leaked 1 would survive into the real entry where a
/// future reader could mistake OS state for a hardware bit. `Accessed` /
/// `Dirty` (bits 5/6) load as 0; hardware sets them. Low 12 `phys` bits are
/// masked off (caller must pass an aligned base; `map` already enforces it;
/// the masking is load-compat, not a silent-accept contract; use
/// [`pte_encode_checked`] for a fail-closed caller).
#[must_use]
pub const fn pte_encode(phys_base: u64, flags: PageFlags) -> u64 {
    let mut pte = phys_base & PTE_ADDR_MASK;
    let bits = flags.bits();
    if bits & (1 << 0) != 0 {
        pte |= 1 << 0;
    }
    if bits & (1 << 1) != 0 {
        pte |= 1 << 1;
    }
    if bits & (1 << 2) != 0 {
        pte |= 1 << 2;
    }
    if bits & (1 << 63) != 0 {
        pte |= 1 << 63;
    }
    pte
}

/// Physical base decoded from a hardware PTE (low 12 bits cleared).
#[must_use]
pub const fn pte_decoded_phys(pte: u64) -> u64 {
    pte & PTE_ADDR_MASK
}

/// Fail-closed PTE encode (REVIEW #122 finding 2, REVIEW #679 risk 2):
/// `None` when `phys_base` is not 4 KiB aligned (mirroring [`cr3_encode`])
/// OR when it carries address bits above the PTE field (bits 52+, i.e.
/// `phys_base & !PTE_ADDR_MASK != 0` — aligned-but-unrepresentable would
/// otherwise truncate silently in [`pte_encode`]); `Some(pte)` otherwise.
/// Use this from the guest walker; [`pte_encode`] keeps its masking form
/// for load-compat and its test pins the truncation.
#[must_use]
pub const fn pte_encode_checked(phys_base: u64, flags: PageFlags) -> Option<u64> {
    if phys_base & PAGE_OFFSET_MASK != 0 {
        return None;
    }
    if phys_base & !PTE_ADDR_MASK != 0 {
        return None;
    }
    Some(pte_encode(phys_base, flags))
}

/// Permission flags decoded from a hardware PTE. `GUARD` is never
/// reconstructed: it is OS state, masked out at encode time.
#[must_use]
pub const fn pte_decoded_flags(pte: u64) -> PageFlags {
    let mut bits: u64 = 0;
    if pte & (1 << 0) != 0 {
        bits |= 1 << 0;
    }
    if pte & (1 << 1) != 0 {
        bits |= 1 << 1;
    }
    if pte & (1 << 2) != 0 {
        bits |= 1 << 2;
    }
    if pte & (1 << 63) != 0 {
        bits |= 1 << 63;
    }
    PageFlags::from_bits(bits)
}

/// 9-bit page-table index for `virt` at `level`: 3 = PML4 (shift 39),
/// 2 = PDPT (30), 1 = PD (21), 0 = PT (12). `None` for `level > 3`.
#[must_use]
pub const fn page_table_index(virt: u64, level: u8) -> Option<u16> {
    let shift = match level {
        3 => 39,
        2 => 30,
        1 => 21,
        0 => 12,
        _ => return None,
    };
    Some(((virt >> shift) & 0x1FF) as u16)
}

/// Encode a `CR3` value from a 4 KiB-aligned PML4 base. `None` when
/// misaligned. PCID / PWT / PCD low-12 controls are out of scope this slice
/// (load as 0).
#[must_use]
pub const fn cr3_encode(pml4_base: u64) -> Option<u64> {
    if pml4_base & PAGE_OFFSET_MASK != 0 {
        return None;
    }
    Some(pml4_base & PTE_ADDR_MASK)
}

/// Decode the PML4 base from a `CR3` value (low 12 bits cleared).
#[must_use]
pub const fn cr3_decode(cr3: u64) -> u64 {
    cr3 & PTE_ADDR_MASK
}

/// Mode pins for the full reserved/MBZ audit (S09 #31d / #36, #139 note 1).
///
/// `max_phyaddr` is the CPUID-reported physical-address width (address bits
/// at or above it are MBZ); `nx_enabled` is `EFER.NXE` (bit 63 is MBZ while
/// clear); `pk_enabled` is `CR4.PKE` (the protection-key field 62:59 is MBZ
/// while clear, matching the documented PK reserved class per REVIEW #767).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReservedMode {
    /// CPUID `MAXPHYADDR` in bits (e.g. 36/39/52).
    pub max_phyaddr: u8,
    /// `EFER.NXE`.
    pub nx_enabled: bool,
    /// `CR4.PKE`.
    pub pk_enabled: bool,
}

impl ReservedMode {
    /// Build a mode from live pins.
    #[must_use]
    pub const fn new(max_phyaddr: u8, nx_enabled: bool, pk_enabled: bool) -> Self {
        Self {
            max_phyaddr,
            nx_enabled,
            pk_enabled,
        }
    }

    /// No reserved check can fire (used by host fixtures that exercise
    /// address/permission behaviour only): all 52 address bits allowed,
    /// NX and PK enabled.
    pub const PERMISSIVE: Self = Self::new(52, true, true);
}

/// Protection-key field (bits 62:59) in a leaf PTE.
pub const PTE_PK_MASK: u64 = 0xF << 59;
/// Widest physical-address field the 4-level PTE format can carry.
pub const MAX_PHYADDR_LIMIT: u8 = 52;

/// Full reserved/MBZ audit for one raw PTE (S09 #31d, #139 note 1).
///
/// Returns true when `pte` carries a reserved bit that faults:
/// `PS` (bit 7) at PML4 (level 3) or PT (level 0); `NO_EXEC` (bit 63) while
/// `mode.nx_enabled` is false (EFER.NXE=0 makes bit 63 MBZ); any physical
/// address bit at or above `mode.max_phyaddr` (bits 51:MAXPHYADDR are MBZ);
/// or any protection-key bit (62:59) while `mode.pk_enabled` is false.
/// `level > 3` counts as a violation (no such paging level). A
/// cleared-`PRESENT` entry never counts: hardware ignores reserved bits on
/// not-present entries.
///
/// Out of scope: `CR3` low-12 controls and large-page PAT/MBZ combos (walk
/// structures already reject `PS` at 3/0; PAT is a valid large-page bit).
#[must_use]
pub const fn pte_reserved_violation(pte: u64, level: u8, mode: ReservedMode) -> bool {
    if level > 3 {
        return true;
    }
    if pte & 1 == 0 {
        return false;
    }
    if pte & PTE_PS_BIT != 0 && (level == 3 || level == 0) {
        return true;
    }
    if !mode.nx_enabled && pte & (1 << 63) != 0 {
        return true;
    }
    if !mode.pk_enabled && pte & PTE_PK_MASK != 0 {
        return true;
    }
    if mode.max_phyaddr < MAX_PHYADDR_LIMIT {
        let allowed = (1u64 << mode.max_phyaddr) - 1;
        if pte & PTE_ADDR_MASK & !allowed != 0 {
            return true;
        }
    }
    false
}

/// Decode CPUID `8000_0008H` `EAX[7:0]` into `MAXPHYADDR`.
///
/// The architectural encoding is 36 bits when the field reads zero; values
/// above the 4-level PTE field clamp to [`MAX_PHYADDR_LIMIT`] so the audit
/// never ignores address bits the hardware can represent.
#[must_use]
pub const fn max_phyaddr_from_cpuid(eax: u32) -> u8 {
    let bits = (eax & 0xff) as u8;
    if bits == 0 {
        36
    } else if bits > MAX_PHYADDR_LIMIT {
        MAX_PHYADDR_LIMIT
    } else {
        bits
    }
}

/// True when `virt` is canonical: bits 48..=63 sign-extend bit 47
/// (Intel SDM Vol. 3: non-canonical linear addresses raise `#GP(0)`,
/// not `#PF`). `const`-compatible so the guest walker can gate on it
/// before touching any table.
#[must_use]
pub const fn is_canonical(virt: u64) -> bool {
    if (virt >> 47) & 1 == 0 {
        virt >> 48 == 0
    } else {
        virt >> 48 == 0xFFFF
    }
}

/// CPU fault classification for a linear-address access: `#GP` for
/// non-canonical addresses, `#PF` kinds otherwise. Mirrors hardware
/// priority (canonical check first, then the [`PageTable::check`] order)
/// so the guest fault stub can assert one line per probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuFault {
    /// Non-canonical address (`#GP(0)`; error code 0).
    GeneralProtection,
    /// Canonical-address page fault (`#PF` with U/S+R/W+I/D bits).
    PageFault(Fault),
}

/// Classify one access: `Err(CpuFault::GeneralProtection)` when `virt`
/// is non-canonical, else the [`PageTable::check`] verdict mapped into
/// `CpuFault::PageFault`. Pure/host-testable; the guest stub calls this
/// shape before asserting its fault-line output.
pub fn classify_access(
    pt: &PageTable,
    virt: u64,
    kind: AccessKind,
    is_user: bool,
) -> Result<u64, CpuFault> {
    if !is_canonical(virt) {
        return Err(CpuFault::GeneralProtection);
    }
    pt.check(virt, kind, is_user).map_err(CpuFault::PageFault)
}

/// Hardware-walker failure modes (fail-closed: no table mutated, no
/// TLB touched). `MisalignedPhys` is the [`pte_encode_checked`] `None`
/// case surfaced as a `Result` (misaligned OR above-`PTE_ADDR_MASK` range);
/// the walker path must use
/// [`encode_table_entry`] (checked), never unchecked [`pte_encode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalkerError {
    /// `phys_base` not 4 KiB aligned or above the PTE address field
    /// (checked-encode rejection).
    MisalignedPhys,
    /// `virt` is non-canonical (hardware raises `#GP`, not `#PF`).
    NonCanonical,
    /// Table entry not present at this level.
    NotPresent,
    /// Next-table lookup missed: `lookup(base)` returned `None`
    /// (unmapped table base; the guest `phys_to_table_ptr` maps this to
    /// out-of-bounds / OOM). Distinct from cleared-`PRESENT` (`NotPresent`)
    /// so e2e fault asserts can tell a missing table from a present-but-
    /// empty entry (REVIEW #131 risk 1).
    MissingTable,
    /// `level > 3` (no such paging level).
    InvalidLevel,
}

/// Walker-only PTE encode: fail-closed wrapper over [`pte_encode_checked`].
///
/// This is the single entry point the guest walker uses to build table
/// entries, closing REVIEW #124 risk 1 (checked form with zero callers).
/// Unchecked [`pte_encode`] stays for load-compat only (its truncation is
/// pinned by test); new walker code must call this, verifiable by
/// `grep walker.*pte_encode_checked` / no `pte_encode(` in walker code.
pub const fn encode_table_entry(phys_base: u64, flags: PageFlags) -> Result<u64, WalkerError> {
    match pte_encode_checked(phys_base, flags) {
        Some(pte) => Ok(pte),
        None => Err(WalkerError::MisalignedPhys),
    }
}

/// Extra leaf status bits preserved across a 2M->4K split (REVIEW #738
/// risk 1): `PCD`(4)/`PWT`(3) caching, `G`(8) global, `A`(5)/`D`(6)
/// accessed/dirty. The live OVMF leaf `0xde000e3` carries `A+D` alongside
/// `PRESENT+WRITABLE+PS`; dropping them would silently clear
/// caching/global/history semantics. `PS`(7) is dropped (4K entries never
/// carry it), bit 9 (OS-available) stays masked to 0, and 2M `PAT` (bit 12)
/// is NOT preserved: it aliases address bit 12, so a `PAT=1` leaf refuses
/// (`None`) via the 2M-misalignment gate instead of mis-fanning out
/// (PAT relocation deferred, fail-closed).
pub const SPLIT_PRESERVED_STATUS_MASK: u64 = (1 << 3) | (1 << 4) | (1 << 5) | (1 << 6) | (1 << 8);
/// Full flag word a split may carry: HW loadable bits plus the preserved
/// status bits above (`PS` always dropped). The fill path masks this down to
/// [`SPLIT_FILL_FLAGS_MASK`] so `USER` is never inherited.
pub const SPLIT_FLAGS_MASK: u64 = PTE_HW_FLAGS_MASK | SPLIT_PRESERVED_STATUS_MASK;
/// Flags the split fan-out actually copies: [`SPLIT_FLAGS_MASK`] minus
/// `USER` (S11 REVIEW #988 finding 1).
///
/// A split must never grant CPL3 access by inheritance. If the 2 MiB leaf
/// is `USER` (OVMF's BSS leaf is supervisor on the current boots, but that
/// is not guaranteed by contract), copying the bit verbatim would hand
/// U/S=1 to all 512 aliases and silently widen the user window past the
/// four stack pages and one code page the install paths grant explicitly.
/// Callers that want a user page OR `USER` onto exactly that slot after the
/// split (the stack install and `map_user_code_beside_stack` already do), so
/// the live user scope is 5 pages by construction.
pub const SPLIT_FILL_FLAGS_MASK: u64 = SPLIT_FLAGS_MASK & !PageFlags::USER.bits();

/// Split a 2 MiB `PS` leaf PD PTE into 512 4 KiB PT entries (S09 slice2bg,
/// #30 remainder): pure host-testable half of the 2M-leaf unblock (slice2bf
/// proved `pd=...e3` PRESENT+W+PS=1 at the stack range). `None` on
/// cleared-PRESENT, `PS=0` (already a table pointer), or a 2M-misaligned
/// base (low 21 address bits nonzero — would silently truncate the fan-out;
/// this also gates 2M `PAT=1` at bit 12, which refuses fail-closed).
/// On success returns `(pt_entries, leaf_2m_base)`: each entry maps
/// `base + i*4096` with the leaf flags (`PRESENT`/`WRITABLE`/
/// `NO_EXEC` plus preserved `PCD`/`PWT`/`G`/`A`/`D` via
/// [`SPLIT_FILL_FLAGS_MASK`]: `PS` and `USER` dropped), so the split is
/// caching-preserving but grants no CPL3 access by inheritance (S11 REVIEW
/// #988 finding 1); the caller ORs `USER` onto exactly the 4 stack slots and
/// the code slot it means to expose.
/// Stack note (REVIEW #738 risk 2): returns ~4 KiB by value — host tests
/// only; guest wiring must call [`split_2m_leaf_fill`] with a
/// caller-provided buffer. No guest wiring this slice (guest untouched,
/// e2e stays on the `ok=0` baseline).
#[must_use]
pub fn split_2m_leaf_to_pt(pd_pte: u64) -> Option<([u64; 512], u64)> {
    let mut pt = [0u64; 512];
    let base = split_2m_leaf_fill(pd_pte, &mut pt)?;
    Some((pt, base))
}

/// Caller-provided-buffer split (REVIEW #738 risk 2 guest path): same
/// contract as [`split_2m_leaf_to_pt`] but fills `out` in place and returns
/// only the 2M base, so the guest pays no ~4 KiB by-value return on its
/// kernel stack. `None` leaves `out` untouched.
pub fn split_2m_leaf_fill(pd_pte: u64, out: &mut [u64; 512]) -> Option<u64> {
    if pd_pte & 1 == 0 {
        return None;
    }
    if pd_pte & PTE_PS_BIT == 0 {
        return None;
    }
    if (pd_pte & PTE_ADDR_MASK) & LARGE_2M_OFFSET_MASK != 0 {
        return None;
    }
    let base = (pd_pte & PTE_ADDR_MASK) & !LARGE_2M_OFFSET_MASK;
    let flags = pd_pte & SPLIT_FILL_FLAGS_MASK;
    let mut i = 0usize;
    while i < 512 {
        out[i] = (base + (i as u64) * PAGE_SIZE) | flags;
        i += 1;
    }
    Some(base)
}

/// One hardware walk step: read the `level` table entry for `virt`.
///
/// 4 KiB-only step: `PS` (bit 7) set on the entry is NOT followed as a
/// next-table pointer — it fails closed with `NotPresent`. Large-page
/// leaves (1 GiB at level 2, 2 MiB at level 1) are resolved only by
/// [`walk_full`], which reads the entry directly and stops at the leaf.
/// This pins the deliberate divergence: chaining `walk_step` over firmware
/// tables that contain `PS` leaves mis-walks silently without this gate,
/// so `walk_step` refuses instead. `PS` at level 3/0 is likewise
/// `NotPresent` (reserved), matching `walk_full`.
///
/// Validates canonical first (`NonCanonical`), then the level
/// (`InvalidLevel`), then `PRESENT` (`NotPresent`), then `PS`
/// (`NotPresent`); returns the next-level table base (`pte_decoded_phys`)
/// on success. Full 4-level walks chain four calls (PML4 -> PDPT -> PD ->
/// PT); the leaf PT step returns the 4 KiB page base and callers add
/// `virt & PAGE_OFFSET_MASK`.
/// `GUARD` never appears here: entries were built by
/// [`encode_table_entry`], which masks bit 9 to 0.
///
/// Reserved / MBZ-bit validation is out of scope this slice: only `PRESENT`
/// is checked (matches the S04 software-model parity goal). A future
/// guest-hardening slice may reject reserved bits (e.g. low-12 `CR3`
/// controls, `NX`-disabled bit 63, large-page PAT/MBZ combos) once the
/// guest `CR3` mode (PAE/NX/1 GiB pages) is pinned.
///
/// Next-level lookup contract (for the guest-`CR3` slice): the returned
/// base is a *physical* address. The guest maps it to the next
/// `&[u64; 512]` via its identity/offset mapping of physical memory
/// (`phys_to_table_ptr`, unsafe, guest-only) and calls `walk_step` again;
/// see the `walk_chain_four_levels_*` test for the host-side chaining
/// shape with plain arrays. [`walk_full`] below locks that chaining shape
/// behind a lookup closure so the guest `CR3` slice reuses it directly.
pub fn walk_step(table: &[u64; 512], virt: u64, level: u8) -> Result<u64, WalkerError> {
    if !is_canonical(virt) {
        return Err(WalkerError::NonCanonical);
    }
    let Some(idx) = page_table_index(virt, level) else {
        return Err(WalkerError::InvalidLevel);
    };
    let pte = table[idx as usize];
    if pte & 1 == 0 {
        return Err(WalkerError::NotPresent);
    }
    if pte & PTE_PS_BIT != 0 {
        // 4 KiB-only gate: never follow a PS leaf as a table pointer.
        return Err(WalkerError::NotPresent);
    }
    Ok(pte_decoded_phys(pte))
}

/// Guest `phys_to_table_ptr` bounds gate (S04 slice 13): true only when
/// `phys` is a 4 KiB-aligned, non-zero base whose whole 4 KiB table frame
/// lies inside one [`BootInfo`] region (any kind — firmware page tables may
/// live in reserved/firmware regions, not just usable ones).
///
/// Pure / `no_std`-clean so both host tests and the guest lookup share it:
/// the guest maps `false` to `None` -> [`WalkerError::MissingTable`]
/// (out-of-bounds / OOM), distinct from cleared-`PRESENT`
/// ([`WalkerError::NotPresent`]). `memory_map()` is empty on an invalid
/// header, so a corrupt handoff fails closed here too.
#[must_use]
pub fn table_base_in_boot_map(info: &BootInfo, phys: u64) -> bool {
    if phys == 0 || phys & PAGE_OFFSET_MASK != 0 {
        return false;
    }
    let Some(end) = phys.checked_add(PAGE_SIZE) else {
        return false;
    };
    info.memory_map()
        .iter()
        .any(|r| r.page_count > 0 && phys >= r.start && end <= r.end())
}

/// Full 4-level walk from a `CR3` base through a next-table lookup.
///
/// `lookup(phys_base)` maps a *physical* table base (as returned by the
/// previous [`walk_step`]) to the next `&[u64; 512]` — the host passes a
/// closure over plain arrays, the guest passes its identity/offset-mapped
/// `phys_to_table_ptr` (unsafe, guest-only). `cr3_base` is the PML4 table
/// base (low 12 bits must be clear, mirroring [`cr3_encode`]); the initial
/// PML4 itself is resolved through `lookup` so both host and guest share
/// one chaining shape.
///
/// Fail-closed: misaligned `cr3_base` -> `MisalignedPhys`, non-canonical
/// `virt` -> `NonCanonical` (via the first step), a lookup miss
/// (unmapped table base) -> `MissingTable`, cleared-`PRESENT` mid-level ->
/// `NotPresent`. Returns the 4 KiB page base plus `virt & PAGE_OFFSET_MASK`,
/// or the large-page base plus the in-page offset when a `PS` leaf is hit
/// (1 GiB at level 2, 2 MiB at level 1; `PS` at level 3/0 is reserved ->
/// `NotPresent`).
///
/// Large-page (`PS`, bit 7) policy (S04 slice 10): firmware (OVMF) identity
/// maps RAM with 1 GiB / 2 MiB pages, so a guest `CR3` walk must stop at a
/// `PS` leaf instead of treating it as a table pointer. Other reserved /
/// MBZ bits stay out of scope (only `PRESENT` + `PS`-at-level are checked;
/// `NX`-disabled bit-63 and PAT/MBZ combos ride with the guest `CR3` mode
/// pin, as before).
///
/// `lookup` is generic (`F: Fn(u64) -> Option<&[u64; 512]>`) so the guest
/// fault path inlines instead of dynamically dispatching per level.
///
/// `lookup` is taken by value: pass a `Copy`/cheap callable (a `fn` pointer
/// or a non-capturing closure, both `Copy`; existing host tests move a
/// non-capturing closure). The guest `CR3` slice reuses this shape with its
/// `phys_to_table_ptr` fn pointer, keeping the per-level call a direct
/// inlined call with no dynamic dispatch (REVIEW #133 caveat 2).
/// Single inner 4-level walk shared by [`walk_full`],
/// [`walk_full_leaf_flags`] and [`walk_full_leaf_raw`] (S04 slice 35:
/// de-duplicates the triplicated canonical -> PRESENT -> PS-at-level loop).
/// Returns `(phys, raw_pte, level)` at the leaf; thin wrappers project out
/// the shape they need so address, flags and audit reads can never drift.
fn walk_full_inner<'a, F>(
    cr3_base: u64,
    virt: u64,
    lookup: F,
) -> Result<(u64, u64, u8), WalkerError>
where
    F: Fn(u64) -> Option<&'a [u64; 512]>,
{
    if cr3_base & PAGE_OFFSET_MASK != 0 {
        return Err(WalkerError::MisalignedPhys);
    }
    let mut base = cr3_base;
    for level in [3u8, 2, 1, 0] {
        let table = lookup(base).ok_or(WalkerError::MissingTable)?;
        // Read the entry directly so a `PS` large-page leaf stops the walk
        // instead of being misread as a next-table pointer. Order matches
        // `walk_step`: canonical -> level -> PRESENT -> PS-at-level.
        if !is_canonical(virt) {
            return Err(WalkerError::NonCanonical);
        }
        let Some(idx) = page_table_index(virt, level) else {
            return Err(WalkerError::InvalidLevel);
        };
        let pte = table[idx as usize];
        if pte & 1 == 0 {
            return Err(WalkerError::NotPresent);
        }
        if pte & PTE_PS_BIT != 0 {
            match level {
                2 => {
                    let leaf = pte & PTE_ADDR_MASK & !LARGE_1G_OFFSET_MASK;
                    return Ok((leaf + (virt & LARGE_1G_OFFSET_MASK), pte, level));
                }
                1 => {
                    let leaf = pte & PTE_ADDR_MASK & !LARGE_2M_OFFSET_MASK;
                    return Ok((leaf + (virt & LARGE_2M_OFFSET_MASK), pte, level));
                }
                // PML4 (3) / PT (0) never carry PS: reserved -> fail closed.
                _ => return Err(WalkerError::NotPresent),
            }
        }
        if level == 0 {
            return Ok((
                pte_decoded_phys(pte) + (virt & PAGE_OFFSET_MASK),
                pte,
                level,
            ));
        }
        base = pte_decoded_phys(pte);
    }
    // Unreachable: the level-0 arm above always returns.
    Err(WalkerError::InvalidLevel)
}

/// Full 4-level walk from a `CR3` base through a next-table lookup.
///
/// Thin wrapper over [`walk_full_inner`]: returns the 4 KiB page base plus
/// `virt & PAGE_OFFSET_MASK`, or the large-page base plus offset at a `PS`
/// leaf (see inner for fail-closed errors and large-page policy).
pub fn walk_full<'a, F>(cr3_base: u64, virt: u64, lookup: F) -> Result<u64, WalkerError>
where
    F: Fn(u64) -> Option<&'a [u64; 512]>,
{
    walk_full_inner(cr3_base, virt, lookup).map(|(phys, _, _)| phys)
}

/// Full 4-level walk returning the leaf permission flags alongside the
/// physical address: `Ok((phys, flags))` where `flags` is
/// [`pte_decoded_flags`] of the leaf entry (4 KiB PTE at level 0, or the
/// `PS` leaf at level 2/1 for 1 GiB / 2 MiB pages). Mirrors [`walk_full`]
/// level-for-level (misaligned `CR3` -> `MisalignedPhys`, non-canonical ->
/// `NonCanonical`, lookup miss -> `MissingTable`, cleared-`PRESENT` ->
/// `NotPresent`, `PS` at 3/0 -> `NotPresent`) so the guest live-flag audit
/// reads exactly the bits the address walk used — no second walk, no drift.
///
/// `GUARD` never appears: firmware entries were not built by
/// [`encode_table_entry`] and bit 9 is OS-available, but the decoder only
/// reconstructs `PRESENT/WRITABLE/USER/NO_EXEC` (see [`pte_decoded_flags`]).
/// Reserved / MBZ bits stay out of scope like [`walk_full`] (#139 note 1).
pub fn walk_full_leaf_flags<'a, F>(
    cr3_base: u64,
    virt: u64,
    lookup: F,
) -> Result<(u64, PageFlags), WalkerError>
where
    F: Fn(u64) -> Option<&'a [u64; 512]>,
{
    walk_full_inner(cr3_base, virt, lookup).map(|(phys, raw, _)| (phys, pte_decoded_flags(raw)))
}

/// Full 4-level walk returning the leaf address plus the flags that are
/// common to **every** paging-structure entry on the path, not just the leaf.
///
/// Hardware requires `USER` in every entry for a CPL3 access and ANDs the
/// effective rights (`WRITABLE`, `USER`, …) across the whole path. The other
/// walkers report only the leaf, which is the correct gate for the fault path
/// because the kernel's own builder chain is the trusted producer. The
/// kernel-mediated user copy is a different trust boundary: a CPL3 caller
/// names the address, so [`copy_from_user`](crate::syscall::copy_from_user)
/// must enforce the same all-level gate the MMU would apply instead of
/// assuming a builder invariant that a future change could drop.
///
/// Address translation and `PS`-at-level policy mirror [`walk_full_inner`]
/// entry-for-entry (same fail-closed errors, same large-page offsets). For a
/// `PS` leaf the chain ends there, so only the levels actually traversed are
/// ANDed — exactly what hardware sees.
pub fn walk_full_user_flags<'a, F>(
    cr3_base: u64,
    virt: u64,
    lookup: F,
) -> Result<(u64, PageFlags), WalkerError>
where
    F: Fn(u64) -> Option<&'a [u64; 512]>,
{
    if cr3_base & PAGE_OFFSET_MASK != 0 {
        return Err(WalkerError::MisalignedPhys);
    }
    let mut base = cr3_base;
    let mut combined = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    for level in [3u8, 2, 1, 0] {
        let table = lookup(base).ok_or(WalkerError::MissingTable)?;
        if !is_canonical(virt) {
            return Err(WalkerError::NonCanonical);
        }
        let Some(idx) = page_table_index(virt, level) else {
            return Err(WalkerError::InvalidLevel);
        };
        let pte = table[idx as usize];
        if pte & 1 == 0 {
            return Err(WalkerError::NotPresent);
        }
        combined = PageFlags::from_bits(combined.bits() & pte_decoded_flags(pte).bits());
        if pte & PTE_PS_BIT != 0 {
            match level {
                2 => {
                    let leaf = pte & PTE_ADDR_MASK & !LARGE_1G_OFFSET_MASK;
                    return Ok((leaf + (virt & LARGE_1G_OFFSET_MASK), combined));
                }
                1 => {
                    let leaf = pte & PTE_ADDR_MASK & !LARGE_2M_OFFSET_MASK;
                    return Ok((leaf + (virt & LARGE_2M_OFFSET_MASK), combined));
                }
                _ => return Err(WalkerError::NotPresent),
            }
        }
        if level == 0 {
            return Ok((pte_decoded_phys(pte) + (virt & PAGE_OFFSET_MASK), combined));
        }
        base = pte_decoded_phys(pte);
    }
    Err(WalkerError::InvalidLevel)
}

/// Full 4-level walk returning the raw leaf PTE and its level alongside
/// the physical address: `Ok((phys, raw_pte, level))` where `level` is
/// 2/1 for `PS` large-page leaves (1 GiB / 2 MiB) and 0 for a 4 KiB PTE.
/// Mirrors [`walk_full_leaf_flags`] entry-for-entry (same fail-closed
/// errors) so the guest `RMBZ` audit reads exactly the bits the address
/// walk used — the caller feeds `(raw_pte, level)` into
/// [`pte_reserved_violation`] with the live `EFER.NXE` pin.
///
/// Pure / `no_std`-clean; host tests and the post-EBS guest share it.
pub fn walk_full_leaf_raw<'a, F>(
    cr3_base: u64,
    virt: u64,
    lookup: F,
) -> Result<(u64, u64, u8), WalkerError>
where
    F: Fn(u64) -> Option<&'a [u64; 512]>,
{
    walk_full_inner(cr3_base, virt, lookup)
}

/// EFER MSR number (AMD64 `EFER`, `0xC000_0080`): the guest reads this
/// live post-EBS so the `RMBZ` audit uses the real `NXE` pin, not an
/// assumed value (#139 note 1: `NO_EXEC`/bit 63 is MBZ while `NXE=0`).
pub const EFER_MSR: u32 = 0xC000_0080;
/// `NXE` (No-Execute Enable) bit in `EFER` (bit 11).
pub const EFER_NXE_BIT: u64 = 1 << 11;

/// True when `EFER.NXE` is set in a raw `EFER` value read via `rdmsr`.
///
/// Pure / `const`-compatible so host tests and the guest share the exact
/// decode rule; the guest feeds the live `read_efer()` value, host tests
/// feed synthetic values.
#[must_use]
pub const fn efer_nxe_enabled(efer: u64) -> bool {
    efer & EFER_NXE_BIT != 0
}

/// Count mode-independent reserved/MBZ violations over walked leaves
/// (#139 note 1, guest `RMBZ` audit shape).
///
/// `leaves` holds one `(raw_pte, level)` per successfully walked probe
/// (see [`walk_full_leaf_raw`]); `mode` carries the live `MAXPHYADDR`,
/// `EFER.NXE` and `CR4.PKE` pins. Returns the number of entries where
/// [`pte_reserved_violation`] is true. Pure / `const`-compatible so host
/// tests and the guest share the exact counting rule; walk failures
/// contribute no leaf (the guest reports the walk `ok` separately, never a
/// silent zero).
#[must_use]
pub const fn rmbz_count_violations(leaves: &[(u64, u8)], mode: ReservedMode) -> usize {
    let mut n = 0usize;
    let mut i = 0usize;
    while i < leaves.len() {
        let (pte, level) = leaves[i];
        if pte_reserved_violation(pte, level, mode) {
            n += 1;
        }
        i += 1;
    }
    n
}

/// Number of reserved classes the RMBZ audit claims to cover.
pub const RMBZ_CLASS_COUNT: usize = 3;

/// Boot-time self-test of the three reserved classes (#36): feed one
/// synthetic violating PTE per class through [`pte_reserved_violation`] and
/// return how many fire. The guest folds `== RMBZ_CLASS_COUNT` into
/// `RMBZ ok=`, so a regression that drops PS-at-L0, MBZ-high or PK detection
/// fails the live `RMBZ ok=1` gate instead of passing silently.
#[must_use]
pub const fn rmbz_class_selftest() -> usize {
    let ps = pte_reserved_violation(1 | PTE_PS_BIT, 0, ReservedMode::new(52, true, true)) as usize;
    let high = pte_reserved_violation(1 | (1 << 51), 0, ReservedMode::new(36, true, true)) as usize;
    let pk = pte_reserved_violation(1 | (1 << 59), 0, ReservedMode::new(52, true, false)) as usize;
    ps + high + pk
}

/// Fail-closed `RMBZ` audit verdict (S04 slice 36 viol-enforcement policy).
///
/// `true` only when every probe walked (`walks_ok == walks_total > 0`) AND
/// the violation count is zero. Any `viol > 0` forces `false`, so the guest
/// `RMBZ ok=` line and the `boot-uefi.ps1` `ok=1` + `viol=0` gates fail
/// loudly instead of reporting a nonzero count as success.
///
/// Pure / `const`-compatible so host tests and the guest share the exact
/// enforcement rule; the guest [`probe_rmbz`](../../boot-uefi/src/main.rs)
/// path calls this (it cannot construct `ok` inline anymore).
#[must_use]
pub const fn rmbz_audit_ok(walks_ok: usize, walks_total: usize, violations: usize) -> bool {
    walks_ok == walks_total && walks_total > 0 && violations == 0
}

/// Entries per paging-structure table (one 4 KiB frame of 8-byte entries).
pub const TABLE_ENTRIES: usize = 512;

/// Kernel-owned shadow chain produced by [`KernelRoot::extend`] (S09 #42
/// slice 1).
///
/// The three tables on one probe VA's path — PML4, PDPT and PD — are copied
/// into caller-supplied frames and re-linked, so the PD frame becomes
/// kernel-owned and writable. The rest of the copied PML4 keeps its
/// firmware pointers, so loading the returned `pml4_base` as `CR3` changes
/// only the probe path's upper levels; every other translation is
/// byte-identical to the firmware tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShadowChain {
    /// Physical base of the copied (kernel-owned) PML4 frame.
    pub pml4_base: u64,
    /// Physical base of the copied (kernel-owned) PDPT frame.
    pub pdpt_base: u64,
    /// Physical base of the copied (kernel-owned) PD frame.
    pub pd_base: u64,
    /// Level-1 (PD) index of the probe VA in the copied PD.
    pub pd_index: usize,
    /// The probe VA's PD entry before any split: the original leaf PTE
    /// (a 2 MiB `PS` leaf, a 4 KiB table pointer, or `0`). Preserved so the
    /// caller can split or roll back without re-walking the firmware table.
    pub pd_leaf_before: u64,
}

/// Verbatim copy of one paging-structure table (S09 #42 slice 1).
///
/// Copies [`TABLE_ENTRIES`] entries from `src` to `out` unchanged and returns
/// the number of present entries (bit 0 set) for diagnostics. The copy is
/// total (no entry is filtered), so every mapping, flag, and
/// caching/global/accessed/dirty status bit plus `PS` survives — the
/// kernel-owned frame is translation-identical to the source.
#[must_use]
pub fn clone_table(src: &[u64; TABLE_ENTRIES], out: &mut [u64; TABLE_ENTRIES]) -> usize {
    let mut present = 0usize;
    for (dst, &entry) in out.iter_mut().zip(src.iter()) {
        *dst = entry;
        if entry & 1 != 0 {
            present += 1;
        }
    }
    present
}

/// Retarget a present table-pointer entry to a new child frame (S09 #42
/// slice 1).
///
/// Replaces the physical-address field (bits 12..=51) of `pte` with
/// `new_child_phys` while preserving every non-address bit (`PRESENT`,
/// `WRITABLE`, `USER`, `PWT`/`PCD`, `A`/`G`, `NX`, and the ignored low
/// bits). Fail closed (`None`) when:
/// - `pte` has `PRESENT` clear (a non-present entry is not a pointer),
/// - `pte` has `PS` (bit 7) set (a large-page leaf, never a table pointer),
/// - `new_child_phys` is not 4 KiB aligned, or carries address bits above
///   [`PTE_ADDR_MASK`] (aligned-but-unrepresentable would truncate silently
///   in an unchecked OR — mirrors the [`pte_encode_checked`] contract).
#[must_use]
pub fn retarget_table_entry(pte: u64, new_child_phys: u64) -> Option<u64> {
    if pte & 1 == 0 {
        return None;
    }
    if pte & PTE_PS_BIT != 0 {
        return None;
    }
    if new_child_phys & PAGE_OFFSET_MASK != 0 {
        return None;
    }
    if new_child_phys & !PTE_ADDR_MASK != 0 {
        return None;
    }
    Some((pte & !PTE_ADDR_MASK) | (new_child_phys & PTE_ADDR_MASK))
}

/// A caller-owned output frame for [`KernelRoot::extend`]: a 4 KiB table
/// buffer plus the physical base it will be reachable at after the `CR3`
/// swap.
#[derive(Debug)]
pub struct OwnedFrame<'a> {
    /// Physical base of `table` (must be 4 KiB aligned; the guest passes a
    /// frame from its allocator, host tests a synthetic base).
    pub base: u64,
    /// The table buffer to fill (copied verbatim from the firmware table).
    pub table: &'a mut [u64; TABLE_ENTRIES],
}

/// Failure modes of [`KernelRoot::extend_alloc`] (S09 #42 slice3, board #43).
///
/// Distinct from [`WalkerError`] so an allocator/resolver refusal cannot be
/// confused with a paging-walk refusal; the walker case preserves the
/// underlying error for callers that want the fine-grained reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnedExtendError {
    /// The [`FrameAllocator`] could not hand out a PML4/PDPT/PD frame (map
    /// exhausted). Any frames already allocated for this call were returned.
    FrameAlloc,
    /// The resolver could not map an allocated frame base to a writable
    /// table buffer (guest: out-of-bounds `phys_to_table_ptr_mut`; host
    /// test: unknown base). Any frames already allocated were returned.
    UnmappableFrame,
    /// The underlying firmware-copy / re-link failed ([`build_shadow_chain`]);
    /// all three allocated frames were returned before this is produced.
    Walk(WalkerError),
}

/// Build a kernel-owned shadow chain for one probe VA (S09 #42 slice 1).
///
/// Private on purpose (S09 #42 slice 2, REVIEW #871 Risk 1): callers must go
/// through [`KernelRoot::extend`] so the root can only ever be *extended*,
/// never re-seeded from firmware. That makes the REVIEW #868 regression
/// unrepresentable instead of merely documented.
///
/// Copies the firmware PML4 (rooted at `cr3_base`), then the PDPT and PD on
/// `probe_va`'s path, into the caller-supplied frames (`pml4` / `pdpt` /
/// `pd`), and re-links the two upper pointers:
/// `pml4.table[idx3] -> pdpt.base`, `pdpt.table[idx2] -> pd.base`. Loading
/// the returned `pml4_base` as `CR3` therefore swaps only those two
/// pointers; every other PML4/PDPT/PD entry still points at firmware frames,
/// so all other translations are unchanged and the PD frame is now
/// kernel-owned and writable — the structural fix for the `CR0.WP`-off
/// window (board #42).
///
/// The PML4, PDPT and PD *frames* are copied in full ([`clone_table`]), so all
/// [`TABLE_ENTRIES`] slots of each are kernel-owned. Only the probe VA's path
/// is re-linked, though: the other PML4/PDPT entries in the copied frames are
/// still firmware pointers, so entries covering the rest of the 1 GiB region
/// remain firmware-backed until a later chain extends them (REVIEW #871 nit).
///
/// # Composition (persistent kernel root)
///
/// Chains compose by forward-chaining the root: the function copies from
/// `cr3_base` — firmware `CR3` for the first chain, the previous chain's
/// [`ShadowChain::pml4_base`] for every later one; [`KernelRoot::extend`]
/// supplies that base for you so the rule cannot be broken by a caller.
/// Because the copy
/// is total, cloning a kernel-owned root preserves every earlier retarget, so
/// each new chain accumulates ownership instead of reverting the prior one.
/// Re-cloning the firmware root for each chain (rather than the live kernel
/// root) would silently drop earlier splits — the regression called out in
/// REVIEW #868. [`KernelRoot`] wraps this rule as a type so a caller cannot
/// supply firmware `CR3` more than once (REVIEW #871 Risk 1).
///
/// `lookup` maps a physical table base to the next `&[u64; 512]` exactly like
/// [`walk_full`] (host: plain arrays; guest: its identity-mapped
/// `phys_to_table_ptr`). On success the returned [`ShadowChain`] carries the
/// output bases, the PD index, and the pre-split PD leaf.
///
/// Fail closed with no output-frame rollback contract (the caller owns the
/// output frames and must discard them on `Err`): `MisalignedPhys`
/// (misaligned `cr3_base` or any output base), `NonCanonical`
/// (non-canonical `probe_va`), `MissingTable` (a lookup miss),
/// `NotPresent` (a cleared-`PRESENT` or `PS` leaf on the path — a 1 GiB
/// PDPT leaf has no PD to copy). `InvalidLevel` is unreachable (levels
/// 3/2/1 are always valid).
fn build_shadow_chain<'a, F>(
    cr3_base: u64,
    probe_va: u64,
    promote_user: bool,
    lookup: F,
    pml4: OwnedFrame<'_>,
    pdpt: OwnedFrame<'_>,
    pd: OwnedFrame<'_>,
) -> Result<ShadowChain, WalkerError>
where
    F: Fn(u64) -> Option<&'a [u64; 512]>,
{
    if cr3_base & PAGE_OFFSET_MASK != 0
        || pml4.base & PAGE_OFFSET_MASK != 0
        || pdpt.base & PAGE_OFFSET_MASK != 0
        || pd.base & PAGE_OFFSET_MASK != 0
    {
        return Err(WalkerError::MisalignedPhys);
    }
    if !is_canonical(probe_va) {
        return Err(WalkerError::NonCanonical);
    }
    // Level 3 (PML4): copy the firmware root, then resolve its probe entry.
    let src_pml4 = lookup(cr3_base).ok_or(WalkerError::MissingTable)?;
    let _ = clone_table(src_pml4, pml4.table);
    let idx3 = page_table_index(probe_va, 3).ok_or(WalkerError::InvalidLevel)? as usize;
    let pml4_pte = pml4.table[idx3];
    if pml4_pte & 1 == 0 {
        return Err(WalkerError::NotPresent);
    }
    if pml4_pte & PTE_PS_BIT != 0 {
        return Err(WalkerError::NotPresent);
    }
    // Level 2 (PDPT): copy the firmware child, resolve its probe entry.
    let src_pdpt = lookup(pte_decoded_phys(pml4_pte)).ok_or(WalkerError::MissingTable)?;
    let _ = clone_table(src_pdpt, pdpt.table);
    let idx2 = page_table_index(probe_va, 2).ok_or(WalkerError::InvalidLevel)? as usize;
    let pdpt_pte = pdpt.table[idx2];
    if pdpt_pte & 1 == 0 {
        return Err(WalkerError::NotPresent);
    }
    if pdpt_pte & PTE_PS_BIT != 0 {
        // 1 GiB leaf: no PD table to copy (fail closed, split is out of scope).
        return Err(WalkerError::NotPresent);
    }
    // Level 1 (PD): copy the firmware grandchild; preserve the leaf verbatim.
    let src_pd = lookup(pte_decoded_phys(pdpt_pte)).ok_or(WalkerError::MissingTable)?;
    let _ = clone_table(src_pd, pd.table);
    let idx1 = page_table_index(probe_va, 1).ok_or(WalkerError::InvalidLevel)? as usize;
    let pd_leaf_before = pd.table[idx1];
    // Re-link the two upper pointers; every other entry stays firmware-backed.
    // `promote_user` is explicit (S11 slice3s, REVIEW #988 finding 2): a CPL3
    // window needs U/S=1 at *every* level (x86 masks USER leaves under a
    // supervisor upper entry), so the CPL3 caller asks for it. A
    // supervisor/kernel chain passes `false` and keeps the firmware U/S=0
    // flags verbatim - the leaf still decides access, and this primitive no
    // longer bakes a CPL3 policy into every caller. Decoys and non-probe
    // entries always keep the firmware flags untouched.
    let mut pml4_entry =
        retarget_table_entry(pml4_pte, pdpt.base).ok_or(WalkerError::MisalignedPhys)?;
    let mut pdpt_entry =
        retarget_table_entry(pdpt_pte, pd.base).ok_or(WalkerError::MisalignedPhys)?;
    if promote_user {
        pml4_entry |= PageFlags::USER.bits();
        pdpt_entry |= PageFlags::USER.bits();
    }
    pml4.table[idx3] = pml4_entry;
    pdpt.table[idx2] = pdpt_entry;
    Ok(ShadowChain {
        pml4_base: pml4.base,
        pdpt_base: pdpt.base,
        pd_base: pd.base,
        pd_index: idx1,
        pd_leaf_before,
    })
}

/// The single, persistent kernel page-table root (S09 #42 slice 2).
///
/// REVIEW #871 Risk 1: the "keep exactly one kernel root and always extend
/// it" rule used to be doc-only. `KernelRoot` makes it a type invariant.
/// [`KernelRoot::extend`] is the only way to build a [`ShadowChain`]: it
/// always builds on the current root, then advances the root to the new
/// chain's PML4. There is no accessor that lets a caller set the root back to
/// firmware.
///
/// REVIEW #872/#873 Finding 1 closed the two holes that made the earlier
/// "unrepresentable" wording overstated:
/// - The struct is **not** `Copy`/`Clone`, so a live (already-extended) root
///   cannot be duplicated and then re-extended from a stale base.
/// - [`KernelRoot::new`] was `pub(crate)` through slice3; S09 #42 slice3b
///   (board #44) makes it `pub` because the UEFI guest (`boot-uefi`, a
///   separate crate) must seed the root from firmware `CR3` at bring-up. The
///   "call `new` exactly once at bring-up" discipline is now a documented
///   contract instead of a visibility wall; the no-`Copy`/`Clone` invariant
///   still makes the REVIEW #868 regression ("re-clone firmware, silently drop
///   earlier splits") impossible to reach through the normal extend path.
///
/// Load [`KernelRoot::root`] as `CR3` after extending.
#[derive(Debug, PartialEq, Eq)]
pub struct KernelRoot {
    pml4_base: u64,
    /// Current chain's (PDPT base, PD base), or `None` before any `extend`
    /// (S09 #42 slice3, REVIEW #873 Finding 2 interim). Widens the aliasing
    /// tripwire from the current root frame alone to *every* frame the most
    /// recent `extend` returned, so reusing one of those as an output frame
    /// panics instead of silently corrupting the live chain.
    chain: Option<(u64, u64)>,
}

impl KernelRoot {
    /// Seed the one kernel root from the firmware (pre-EBS) `CR3` base.
    ///
    /// Bring-up contract (S09 #42 slice3b, board #44): call exactly once per
    /// boot, before the first [`KernelRoot::extend`]/[`KernelRoot::extend_alloc`],
    /// and load [`KernelRoot::root`] only after an extend succeeds. The type
    /// is not `Copy`/`Clone`, so a seeded root cannot be duplicated; the
    /// remaining discipline (never re-seed a live root from firmware) is
    /// documented, because the guest lives in another crate. Alignment is
    /// validated when the root is used by [`KernelRoot::extend`], not here.
    #[must_use]
    pub const fn new(firmware_cr3_base: u64) -> Self {
        Self {
            pml4_base: firmware_cr3_base,
            chain: None,
        }
    }

    /// The current kernel root's physical PML4 base (load this as `CR3`).
    #[must_use]
    pub const fn root(&self) -> u64 {
        self.pml4_base
    }

    /// Extend the single kernel root with a new owned chain for `probe_va`.
    ///
    /// Builds on the *current* root (never firmware), so every earlier
    /// retarget accumulates. On success the root advances to the new chain's
    /// PML4 and the [`ShadowChain`] is returned for the caller to split or
    /// roll back. Errors are [`build_shadow_chain`]'s (fail closed; the caller
    /// owns and must discard the output frames on `Err`).
    ///
    /// Aliasing tripwire (REVIEW #871 Risk 2; scope widened by REVIEW #873
    /// Finding 2 interim fix): output frames must not alias a frame still
    /// reachable from the live root, or the copy reads a source it is
    /// corrupting. `extend` now asserts *every* output base differs from both
    /// the current root frame (`self.pml4_base`) and the current chain's PDPT/PD
    /// bases — i.e. every frame the previous `extend` returned. Reusing one of
    /// those as an output frame panics instead of corrupting the live chain.
    ///
    /// Residual: chains *older than one* own frames no longer tracked here
    /// (e.g. an `extend` two calls ago), because accumulating history needs an
    /// allocator. Full allocator-owned frame discipline (frames handed out
    /// exactly once, never re-issued) is owed before the guest `CR3` swap
    /// (board #43); until then callers must keep every live chain frame out of
    /// the output frames.
    ///
    /// # Panics
    ///
    /// Debug builds panic if any output base aliases the current root frame or
    /// the current chain's PDPT/PD frames.
    pub fn extend<'a, F>(
        &mut self,
        probe_va: u64,
        promote_user: bool,
        lookup: F,
        pml4: OwnedFrame<'_>,
        pdpt: OwnedFrame<'_>,
        pd: OwnedFrame<'_>,
    ) -> Result<ShadowChain, WalkerError>
    where
        F: Fn(u64) -> Option<&'a [u64; 512]>,
    {
        self.assert_not_live_chain_frame(pml4.base);
        self.assert_not_live_chain_frame(pdpt.base);
        self.assert_not_live_chain_frame(pd.base);
        let chain = build_shadow_chain(
            self.pml4_base,
            probe_va,
            promote_user,
            lookup,
            pml4,
            pdpt,
            pd,
        )?;
        self.pml4_base = chain.pml4_base;
        self.chain = Some((chain.pdpt_base, chain.pd_base));
        Ok(chain)
    }

    /// Extend the root using three frames taken from `alloc` (S09 #42
    /// slice3, board #43): the structural "handed out exactly once" fix for
    /// the [`KernelRoot::extend`] aliasing residual.
    ///
    /// [`KernelRoot::extend`] takes caller-supplied output frames, so its
    /// tripwire can only remember the *most recent* chain's PDPT/PD — a frame
    /// from an older chain is no longer checked (REVIEW #878). This entry
    /// closes that hole structurally: the three output frames come from the
    /// [`FrameAllocator`], which hands each frame out at most once while it
    /// stays allocated (a frame is re-issuable only after an explicit `free`).
    /// On success the frames stay allocated — they are the live chain's
    /// frames — so no later `extend_alloc` (or raw `alloc`) can ever receive
    /// one of them again, regardless of how many chains deep the root is. No
    /// growing tripwire history is needed.
    ///
    /// `resolve` maps an allocator-returned physical frame base to a writable
    /// `[u64; 512]` table buffer (guest: [`phys_to_table_ptr_mut`]; tests: a
    /// backing array). It is only called on the three fresh frames, whose
    /// distinctness the allocator guarantees, so the `&mut` buffers never
    /// alias.
    ///
    /// Fail closed: on [`OwnedExtendError::FrameAlloc`],
    /// [`OwnedExtendError::UnmappableFrame`], or [`OwnedExtendError::Walk`]
    /// every frame already allocated for this call is returned to `alloc`, and
    /// the root (and its chain) is left exactly as it was — a failed extend
    /// never leaks a frame or advances the root.
    ///
    /// Call after the successful `CR3` swap: the frames returned in the
    /// [`ShadowChain`] are the ones to split/roll back.
    ///
    /// [`phys_to_table_ptr_mut`]: ../../boot_uefi/fn.phys_to_table_ptr_mut.html
    pub fn extend_alloc<'a, F, G>(
        &mut self,
        probe_va: u64,
        promote_user: bool,
        lookup: F,
        alloc: &mut FrameAllocator,
        mut resolve: G,
    ) -> Result<ShadowChain, OwnedExtendError>
    where
        F: Fn(u64) -> Option<&'a [u64; 512]>,
        G: FnMut(u64) -> Option<*mut [u64; TABLE_ENTRIES]>,
    {
        // Pull three frames. Each already-taken frame is returned before any
        // failure return, so a partial allocation never leaks.
        let Some(pml4_base) = alloc.alloc(1) else {
            return Err(OwnedExtendError::FrameAlloc);
        };
        let Some(pdpt_base) = alloc.alloc(1) else {
            let _ = alloc.free(pml4_base, 1);
            return Err(OwnedExtendError::FrameAlloc);
        };
        let Some(pd_base) = alloc.alloc(1) else {
            let _ = alloc.free(pml4_base, 1);
            let _ = alloc.free(pdpt_base, 1);
            return Err(OwnedExtendError::FrameAlloc);
        };
        let (Some(pml4_ptr), Some(pdpt_ptr), Some(pd_ptr)) =
            (resolve(pml4_base), resolve(pdpt_base), resolve(pd_base))
        else {
            let _ = alloc.free(pml4_base, 1);
            let _ = alloc.free(pdpt_base, 1);
            let _ = alloc.free(pd_base, 1);
            return Err(OwnedExtendError::UnmappableFrame);
        };
        // SAFETY: `resolve` contract — each base maps to a distinct, writable,
        // 4 KiB-aligned `[u64; 512]` buffer that outlives this call. The
        // allocator handed out three distinct frames, so the three `&mut` do
        // not alias. Same debug tripwire as `extend` for defense-in-depth.
        self.assert_not_live_chain_frame(pml4_base);
        self.assert_not_live_chain_frame(pdpt_base);
        self.assert_not_live_chain_frame(pd_base);
        let built = build_shadow_chain(
            self.pml4_base,
            probe_va,
            promote_user,
            lookup,
            OwnedFrame {
                base: pml4_base,
                table: unsafe { &mut *pml4_ptr },
            },
            OwnedFrame {
                base: pdpt_base,
                table: unsafe { &mut *pdpt_ptr },
            },
            OwnedFrame {
                base: pd_base,
                table: unsafe { &mut *pd_ptr },
            },
        );
        match built {
            Ok(chain) => {
                // Frames stay allocated: they are now the live chain's frames.
                self.pml4_base = chain.pml4_base;
                self.chain = Some((chain.pdpt_base, chain.pd_base));
                Ok(chain)
            }
            Err(e) => {
                // Fail closed: return the frames; root/chain untouched.
                let _ = alloc.free(pml4_base, 1);
                let _ = alloc.free(pdpt_base, 1);
                let _ = alloc.free(pd_base, 1);
                Err(OwnedExtendError::Walk(e))
            }
        }
    }

    /// Tripwire helper for [`KernelRoot::extend`] (REVIEW #873 Finding 2).
    ///
    /// Panics in debug builds when `base` aliases the current root or the
    /// current chain's PDPT/PD frame. Release builds compile the checks out
    /// (`debug_assert`), matching the rest of the tripwire.
    fn assert_not_live_chain_frame(&self, base: u64) {
        debug_assert_ne!(
            base, self.pml4_base,
            "extend must not reuse the live root frame as an output frame"
        );
        if let Some((pdpt_base, pd_base)) = self.chain {
            debug_assert_ne!(
                base, pdpt_base,
                "extend must not reuse the live chain PDPT frame as an output frame"
            );
            debug_assert_ne!(
                base, pd_base,
                "extend must not reuse the live chain PD frame as an output frame"
            );
        }
    }
}

/// Synthetic permission-fault self-test for the guest `PERM` e2e line.
///
/// Builds a fixed 5-entry [`PageTable`] (kernel RO at `0x1000`, kernel RW
/// at `0x2000`, user RW at `0x3000`, user NX at `0x4000`, guard at
/// `0x5000`) and runs 9 [`classify_access`] probes covering the S04
/// verification kinds: read/write/execute, user-vs-supervisor, guard,
/// unmapped, and non-canonical. Pure / `no_std`-clean so host tests and
/// the post-EBS guest share it; the guest maps `ok` to `PERM ok=1`
/// (hard-required by `boot-uefi.ps1`). Returns `(ok, passed, total)`.
#[must_use]
pub fn perm_selftest() -> (bool, u32, u32) {
    let mut pt = PageTable::new();
    let k_ro = PageFlags::PRESENT;
    let k_rw = PageFlags::PRESENT.union(PageFlags::WRITABLE);
    let u_rw = k_rw.union(PageFlags::USER);
    let u_nx = PageFlags::PRESENT
        .union(PageFlags::USER)
        .union(PageFlags::NO_EXEC);
    let guard = PageFlags::PRESENT.union(PageFlags::GUARD);
    // Fixed map; `map` cannot fail here (aligned, distinct, PRESENT/GUARD).
    let _ = pt.map(0x1000, 0xA000, k_ro);
    let _ = pt.map(0x2000, 0xB000, k_rw);
    let _ = pt.map(0x3000, 0xC000, u_rw);
    let _ = pt.map(0x4000, 0xD000, u_nx);
    let _ = pt.map(0x5000, 0xE000, guard);
    let cases: [(u64, AccessKind, bool, bool); 9] = [
        // (virt, kind, is_user, expect_ok)
        (0x1000, AccessKind::Read, false, true), // kernel RO supervisor read
        (0x1000, AccessKind::Write, false, false), // kernel RO supervisor write
        (0x2000, AccessKind::Read, true, false), // kernel RW user read
        (0x3000, AccessKind::Write, true, true), // user RW user write
        (0x3000, AccessKind::Write, false, true), // supervisor may access user
        (0x4000, AccessKind::Execute, true, false), // user NX fetch
        (0x5000, AccessKind::Read, false, false), // guard faults
        (0x6000, AccessKind::Read, false, false), // unmapped
        (0x8000_0000_0000, AccessKind::Read, false, false), // non-canonical
    ];
    let mut passed: u32 = 0;
    for (virt, kind, is_user, expect_ok) in cases {
        if classify_access(&pt, virt, kind, is_user).is_ok() == expect_ok {
            passed += 1;
        }
    }
    let total = cases.len() as u32;
    (passed == total, passed, total)
}

/// Synthetic guard-page self-test for the guest `GUARD` e2e line.
///
/// Builds a fixed 3-entry [`PageTable`] (mapped RW at `0x1000`, guard at
/// `0x2000`, mapped RW at `0x3000`) and runs 7 [`PageTable::check`]
/// probes: adjacent mapped pages pass on touch, every guard touch faults
/// with exactly [`Fault::Guard`] (read/write/execute plus an intra-page
/// offset), and the next unmapped page faults with exactly
/// [`Fault::NotPresent`] (guard vs unmapped distinction). Pure /
/// `no_std`-clean so host tests and the post-EBS guest share it; the
/// guest maps `ok` to `GUARD ok=1` (hard-required by `boot-uefi.ps1`).
/// Returns `(ok, passed, total)`.
#[must_use]
pub fn guard_selftest() -> (bool, u32, u32) {
    let mut pt = PageTable::new();
    let rw = PageFlags::PRESENT.union(PageFlags::WRITABLE);
    let guard = PageFlags::PRESENT.union(PageFlags::GUARD);
    // Fixed map; `map` cannot fail here (aligned, distinct, PRESENT/GUARD).
    let _ = pt.map(0x1000, 0xA000, rw);
    let _ = pt.map(0x2000, 0xB000, guard);
    let _ = pt.map(0x3000, 0xC000, rw);
    let mut passed: u32 = 0;
    let total: u32 = 7;
    // Adjacent mapped pages pass (guard does not leak to neighbours).
    if pt.check(0x1000, AccessKind::Read, false).is_ok() {
        passed += 1;
    }
    if pt.check(0x3000, AccessKind::Write, false).is_ok() {
        passed += 1;
    }
    // Every guard touch faults with exactly Guard (all kinds + offset).
    if pt.check(0x2000, AccessKind::Read, false) == Err(Fault::Guard) {
        passed += 1;
    }
    if pt.check(0x2000, AccessKind::Write, false) == Err(Fault::Guard) {
        passed += 1;
    }
    if pt.check(0x2000, AccessKind::Execute, false) == Err(Fault::Guard) {
        passed += 1;
    }
    if pt.check(0x2ABC, AccessKind::Read, false) == Err(Fault::Guard) {
        passed += 1;
    }
    // Next unmapped page is NotPresent, not Guard.
    if pt.check(0x4000, AccessKind::Read, false) == Err(Fault::NotPresent) {
        passed += 1;
    }
    (passed == total, passed, total)
}

/// Synthetic user-isolation self-test for the S09 guest `USER` e2e line.
///
/// Builds a fixed 5-entry [`PageTable`] (kernel RO at `0x1000` with
/// `U/S=0`, kernel RW at `0x2000` with `U/S=0`, user RO at `0x3000` with
/// `U/S=1`, user RW at `0x4000` with `U/S=1`, user NX at `0x5000` with
/// `U/S=1` plus `NO_EXEC`) and runs 9 [`classify_access`] probes covering
/// the S09 slice-1 verification cut plus REVIEW #622 risk 1: user
/// executes/reads/writes its own range, user NX page stays readable but
/// refuses fetch with exactly [`Fault::NoExec`] (non-vacuous execute pin),
/// user access to either kernel page is contained with exactly
/// [`Fault::UserViolation`] (the `#PF` `U/S=1` case), and invalid ranges
/// are contained (`NotPresent` for unmapped, `GeneralProtection` for
/// non-canonical). CPL3 entry/return and user stacks ride with a later
/// slice — this slice pins the `U/S`-bit policy plus fail-closed
/// containment only.
///
/// Threat model (REVIEW #622 risk 2): supervisor may access user pages by
/// design — no SMAP/SMEP enforcement in this slice. SMAP/SMEP (CR4 + EFER.NXE
/// gating) is deferred to S29 Security Baseline, not S09. Pure /
/// `no_std`-clean so host tests and the post-EBS guest share it; the guest
/// maps `ok` to `USER ok=1` (hard-required by `boot-uefi.ps1`).
/// Returns `(ok, passed, total)`.
#[must_use]
pub fn user_isolation_selftest() -> (bool, u32, u32) {
    let mut pt = PageTable::new();
    let k_ro = PageFlags::PRESENT;
    let k_rw = PageFlags::PRESENT.union(PageFlags::WRITABLE);
    let u_ro = PageFlags::PRESENT.union(PageFlags::USER);
    let u_rw = u_ro.union(PageFlags::WRITABLE);
    let u_nx = PageFlags::PRESENT
        .union(PageFlags::USER)
        .union(PageFlags::NO_EXEC);
    // Fixed map; `map` cannot fail here (aligned, distinct, PRESENT).
    let _ = pt.map(0x1000, 0xA000, k_ro);
    let _ = pt.map(0x2000, 0xB000, k_rw);
    let _ = pt.map(0x3000, 0xC000, u_ro);
    let _ = pt.map(0x4000, 0xD000, u_rw);
    let _ = pt.map(0x5000, 0xE000, u_nx);
    let cases: [(u64, AccessKind, bool, bool); 9] = [
        // (virt, kind, is_user, expect_ok)
        (0x3000, AccessKind::Read, true, true), // user reads own range
        (0x4000, AccessKind::Write, true, true), // user writes own range
        (0x4000, AccessKind::Execute, true, true), // user executes (no NO_EXEC)
        (0x5000, AccessKind::Read, true, true), // NX page stays readable
        (0x5000, AccessKind::Execute, true, false), // NX fetch refused (NoExec)
        (0x1000, AccessKind::Read, true, false), // user touches kernel RO
        (0x2000, AccessKind::Write, true, false), // user touches kernel RW
        (0x6000, AccessKind::Read, true, false), // unmapped contained
        (0x8000_0000_0000, AccessKind::Read, true, false), // non-canonical contained
    ];
    let mut passed: u32 = 0;
    for (virt, kind, is_user, expect_ok) in cases {
        if classify_access(&pt, virt, kind, is_user).is_ok() == expect_ok {
            passed += 1;
        }
    }
    let total = cases.len() as u32;
    (passed == total, passed, total)
}

#[cfg(test)]
mod tests {
    use super::*;

    const K_RW: PageFlags = PageFlags::PRESENT.union(PageFlags::WRITABLE);

    #[test]
    fn map_translate_unmap_roundtrip_with_offset() {
        let mut pt = PageTable::new();
        assert!(pt.is_empty());
        pt.map(0x1000, 0xA000, K_RW).unwrap();
        assert_eq!(pt.len(), 1);
        // Base and intra-page offset both translate.
        assert_eq!(pt.translate(0x1000), Some((0xA000, K_RW)));
        assert_eq!(pt.translate(0x1ABC), Some((0xAABC, K_RW)));
        // Permission check passes the translated address through.
        assert_eq!(pt.check(0x1ABC, AccessKind::Read, false), Ok(0xAABC));
        assert_eq!(pt.check(0x1ABC, AccessKind::Write, false), Ok(0xAABC));
        pt.unmap(0x1000).unwrap();
        assert!(pt.is_empty());
        assert_eq!(pt.translate(0x1000), None);
        assert_eq!(
            pt.check(0x1000, AccessKind::Read, false),
            Err(Fault::NotPresent)
        );
    }

    #[test]
    fn identity_window_requires_identity_present_writable_pages() {
        let mut pt = PageTable::new();
        pt.map(0x8000, 0x8000, K_RW).unwrap();
        let w = IdentityWindow::from_page_table(&pt, 0x8000, PAGE_SIZE).unwrap();
        assert_eq!(w.base(), 0x8000);
        assert_eq!(w.size_bytes(), PAGE_SIZE);
        assert!(w.contains_dword(0x8000));
        assert!(w.contains_dword(0x8FFC));
        assert!(!w.contains_dword(0x8FFE), "dword spills past window end");
        assert!(!w.contains_dword(0x9000), "next page is outside the window");
        assert!(!w.contains_dword(0x7FFC), "below window must not wrap in");

        // Non-identity (virt != phys) fails closed.
        let mut aliased = PageTable::new();
        aliased.map(0x8000, 0x9000, K_RW).unwrap();
        assert_eq!(
            IdentityWindow::from_page_table(&aliased, 0x8000, PAGE_SIZE),
            None
        );
        // Read-only fails closed: the backend writes controller registers.
        let mut ro = PageTable::new();
        ro.map(0x8000, 0x8000, PageFlags::PRESENT).unwrap();
        assert_eq!(
            IdentityWindow::from_page_table(&ro, 0x8000, PAGE_SIZE),
            None
        );
        // USER fails closed: device windows are kernel-only (REVIEW #1120 F3).
        let mut user = PageTable::new();
        user.map(
            0x8000,
            0x8000,
            PageFlags::PRESENT
                .union(PageFlags::WRITABLE)
                .union(PageFlags::USER),
        )
        .unwrap();
        assert_eq!(
            IdentityWindow::from_page_table(&user, 0x8000, PAGE_SIZE),
            None
        );
        // A gap in the requested range fails the whole window closed.
        assert_eq!(
            IdentityWindow::from_page_table(&pt, 0x8000, PAGE_SIZE * 2),
            None
        );
        // Unaligned base/len, zero length, and overflow all fail closed.
        assert_eq!(
            IdentityWindow::from_page_table(&pt, 0x8001, PAGE_SIZE),
            None
        );
        assert_eq!(IdentityWindow::from_page_table(&pt, 0x8000, 0), None);
        assert_eq!(
            IdentityWindow::from_page_table(&pt, u64::MAX - PAGE_OFFSET_MASK, PAGE_SIZE),
            None
        );
    }

    #[test]
    fn identity_window_from_kernel_root_walks_the_active_root() {
        // Identity 4 KiB mapping at 0x5000 -> 0x5000 reachable from CR3=0x1000.
        let (pml4_base, pdpt_base, pd_base, pt_base, virt) =
            (0x1000, 0x2000, 0x3000, 0x4000, 0x5000);
        let mut pml4 = [0u64; 512];
        let mut pdpt = [0u64; 512];
        let mut pd = [0u64; 512];
        let mut pt = [0u64; 512];
        pml4[page_table_index(virt, 3).unwrap() as usize] =
            encode_table_entry(pdpt_base, K_RW).unwrap();
        pdpt[page_table_index(virt, 2).unwrap() as usize] =
            encode_table_entry(pd_base, K_RW).unwrap();
        pd[page_table_index(virt, 1).unwrap() as usize] =
            encode_table_entry(pt_base, K_RW).unwrap();
        pt[page_table_index(virt, 0).unwrap() as usize] = encode_table_entry(virt, K_RW).unwrap();
        let lookup = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(&pml4),
                0x2000 => Some(&pdpt),
                0x3000 => Some(&pd),
                0x4000 => Some(&pt),
                _ => None,
            }
        };
        let root = KernelRoot::new(pml4_base);
        let w =
            unsafe { IdentityWindow::from_kernel_root(&root, virt, PAGE_SIZE, lookup) }.unwrap();
        assert_eq!(w.base(), virt);
        assert_eq!(w.size_bytes(), PAGE_SIZE);
        assert!(w.contains_dword(virt));

        // A different root base cannot resolve the chain: fail closed.
        let detached = KernelRoot::new(0x7000);
        assert_eq!(
            unsafe { IdentityWindow::from_kernel_root(&detached, virt, PAGE_SIZE, lookup) },
            None
        );

        // USER at the leaf fails closed even though it is identity+RW.
        let mut user_pt = pt;
        user_pt[page_table_index(virt, 0).unwrap() as usize] =
            encode_table_entry(virt, K_RW.union(PageFlags::USER)).unwrap();
        let lookup_user = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(&pml4),
                0x2000 => Some(&pdpt),
                0x3000 => Some(&pd),
                0x4000 => Some(&user_pt),
                _ => None,
            }
        };
        assert_eq!(
            unsafe { IdentityWindow::from_kernel_root(&root, virt, PAGE_SIZE, lookup_user) },
            None
        );
    }

    #[test]
    fn identity_read_window_accepts_read_only_identity_pages() {
        // Read-only identity page: accepted by the read witness, rejected by
        // the read/write witness (REVIEW #1150 F2).
        let mut ro = PageTable::new();
        ro.map(0x8000, 0x8000, PageFlags::PRESENT).unwrap();
        let w = IdentityReadWindow::from_page_table(&ro, 0x8000, PAGE_SIZE).unwrap();
        assert_eq!(w.base(), 0x8000);
        assert_eq!(w.size_bytes(), PAGE_SIZE);
        assert!(w.contains_dword(0x8000));
        assert!(w.contains_dword(0x8FFC));
        assert!(!w.contains_dword(0x8FFE), "dword spills past window end");
        assert!(!w.contains_dword(0x9000), "next page is outside the window");
        assert_eq!(
            IdentityWindow::from_page_table(&ro, 0x8000, PAGE_SIZE),
            None,
            "the writable witness must still reject a read-only page"
        );

        // A writable identity page is also readable.
        let mut rw = PageTable::new();
        rw.map(0x8000, 0x8000, K_RW).unwrap();
        assert!(IdentityReadWindow::from_page_table(&rw, 0x8000, PAGE_SIZE).is_some());

        // Non-identity (virt != phys) fails closed.
        let mut aliased = PageTable::new();
        aliased.map(0x8000, 0x9000, K_RW).unwrap();
        assert_eq!(
            IdentityReadWindow::from_page_table(&aliased, 0x8000, PAGE_SIZE),
            None
        );

        // USER fails closed: firmware tables are kernel-only.
        let mut user = PageTable::new();
        user.map(0x8000, 0x8000, PageFlags::PRESENT.union(PageFlags::USER))
            .unwrap();
        assert_eq!(
            IdentityReadWindow::from_page_table(&user, 0x8000, PAGE_SIZE),
            None
        );

        // A gap in the requested range fails the whole window closed.
        assert_eq!(
            IdentityReadWindow::from_page_table(&ro, 0x8000, PAGE_SIZE * 2),
            None
        );

        // Unaligned base/len, zero length, and overflow all fail closed.
        assert_eq!(
            IdentityReadWindow::from_page_table(&ro, 0x8001, PAGE_SIZE),
            None
        );
        assert_eq!(IdentityReadWindow::from_page_table(&ro, 0x8000, 0), None);
        assert_eq!(
            IdentityReadWindow::from_page_table(&ro, u64::MAX - PAGE_OFFSET_MASK, PAGE_SIZE),
            None
        );
    }

    #[test]
    fn identity_read_window_from_kernel_root_accepts_ro_mapping() {
        // Identity 4 KiB mapping at 0x5000 -> 0x5000 reachable from CR3=0x1000,
        // leaf read-only. The read witness accepts it; the read/write witness
        // must not (REVIEW #1150 F2).
        let (pml4_base, pdpt_base, pd_base, pt_base, virt) =
            (0x1000, 0x2000, 0x3000, 0x4000, 0x5000);
        let mut pml4 = [0u64; 512];
        let mut pdpt = [0u64; 512];
        let mut pd = [0u64; 512];
        let mut pt = [0u64; 512];
        pml4[page_table_index(virt, 3).unwrap() as usize] =
            encode_table_entry(pdpt_base, K_RW).unwrap();
        pdpt[page_table_index(virt, 2).unwrap() as usize] =
            encode_table_entry(pd_base, K_RW).unwrap();
        pd[page_table_index(virt, 1).unwrap() as usize] =
            encode_table_entry(pt_base, K_RW).unwrap();
        pt[page_table_index(virt, 0).unwrap() as usize] =
            encode_table_entry(virt, PageFlags::PRESENT).unwrap();
        let lookup = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(&pml4),
                0x2000 => Some(&pdpt),
                0x3000 => Some(&pd),
                0x4000 => Some(&pt),
                _ => None,
            }
        };
        let root = KernelRoot::new(pml4_base);
        let w = unsafe { IdentityReadWindow::from_kernel_root(&root, virt, PAGE_SIZE, lookup) }
            .unwrap();
        assert_eq!(w.base(), virt);
        assert_eq!(w.size_bytes(), PAGE_SIZE);
        assert_eq!(
            unsafe { IdentityWindow::from_kernel_root(&root, virt, PAGE_SIZE, lookup) },
            None,
            "read-only page must not mint a writable witness"
        );
    }

    #[test]
    fn double_map_misaligned_and_bad_flags_fail_closed() {
        let mut pt = PageTable::new();
        pt.map(0x2000, 0xB000, K_RW).unwrap();
        let before = pt.len();
        assert_eq!(pt.map(0x2000, 0xC000, K_RW), Err(MapError::AlreadyMapped));
        assert_eq!(pt.map(0x2001, 0xC000, K_RW), Err(MapError::Misaligned));
        assert_eq!(pt.map(0x3000, 0xC001, K_RW), Err(MapError::Misaligned));
        assert_eq!(
            pt.map(0x3000, 0xC000, PageFlags::NONE),
            Err(MapError::InvalidFlags)
        );
        assert_eq!(pt.len(), before, "failed maps must not mutate");
        assert_eq!(pt.translate(0x2000), Some((0xB000, K_RW)));
        assert_eq!(pt.unmap(0x9000), Err(MapError::NotMapped));
        assert_eq!(pt.unmap(0x2001), Err(MapError::Misaligned));
    }

    #[test]
    fn table_full_rejects_and_drains() {
        let mut pt = PageTable::new();
        for i in 0..MAX_MAPPINGS as u64 {
            pt.map(0x1000 + i * PAGE_SIZE, 0x100_0000 + i * PAGE_SIZE, K_RW)
                .unwrap();
        }
        assert_eq!(pt.len(), MAX_MAPPINGS);
        assert_eq!(
            pt.map(0xDEAD_0000, 0xBEEF_0000, K_RW),
            Err(MapError::TableFull)
        );
        assert_eq!(pt.len(), MAX_MAPPINGS);
        for i in 0..MAX_MAPPINGS as u64 {
            pt.unmap(0x1000 + i * PAGE_SIZE).unwrap();
        }
        assert!(pt.is_empty());
    }

    #[test]
    fn permission_matrix_enforced() {
        let mut pt = PageTable::new();
        let ro = PageFlags::PRESENT;
        let rw = PageFlags::PRESENT.union(PageFlags::WRITABLE);
        let rw_user = rw.union(PageFlags::USER);
        let ro_user_nx = PageFlags::PRESENT
            .union(PageFlags::USER)
            .union(PageFlags::NO_EXEC);
        pt.map(0x1000, 0xA000, ro).unwrap();
        pt.map(0x2000, 0xB000, rw).unwrap();
        pt.map(0x3000, 0xC000, rw_user).unwrap();
        pt.map(0x4000, 0xD000, ro_user_nx).unwrap();
        // Read-only: read ok, write faults.
        assert!(pt.check(0x1000, AccessKind::Read, false).is_ok());
        assert_eq!(
            pt.check(0x1000, AccessKind::Write, false),
            Err(Fault::ReadOnly)
        );
        // Supervisor-only touched from user faults.
        assert_eq!(
            pt.check(0x2000, AccessKind::Read, true),
            Err(Fault::UserViolation)
        );
        // User page works from both rings (supervisor may access user).
        assert!(pt.check(0x3000, AccessKind::Write, true).is_ok());
        assert!(pt.check(0x3000, AccessKind::Write, false).is_ok());
        // NO_EXEC blocks fetch only.
        assert!(pt.check(0x4000, AccessKind::Read, true).is_ok());
        assert_eq!(
            pt.check(0x4000, AccessKind::Execute, true),
            Err(Fault::NoExec)
        );
        // Executable supervisor page still faults user access first.
        pt.map(0x5000, 0xE000, PageFlags::PRESENT).unwrap();
        assert_eq!(
            pt.check(0x5000, AccessKind::Execute, true),
            Err(Fault::UserViolation)
        );
        assert!(pt.check(0x5000, AccessKind::Execute, false).is_ok());
    }

    #[test]
    fn guard_page_faults_on_every_access() {
        let mut pt = PageTable::new();
        let guard = PageFlags::PRESENT.union(PageFlags::GUARD);
        pt.map(0x8000, 0x9000, guard).unwrap();
        for kind in [AccessKind::Read, AccessKind::Write, AccessKind::Execute] {
            assert_eq!(pt.check(0x8000, kind, false), Err(Fault::Guard));
            assert_eq!(pt.check(0x8000, kind, true), Err(Fault::Guard));
        }
        // Guard occupies the slot: double-map rejects, unmap restores.
        assert_eq!(pt.map(0x8000, 0x9000, K_RW), Err(MapError::AlreadyMapped));
        pt.unmap(0x8000).unwrap();
        assert_eq!(
            pt.check(0x8000, AccessKind::Read, false),
            Err(Fault::NotPresent)
        );
    }

    /// REVIEW #118 edge contract: `translate` is raw (guard still `Some`),
    /// `check` is the gate (`GUARD`-only with no `PRESENT` reports `Guard`),
    /// and `unmap` requires the aligned base (intra-page offset is
    /// `Misaligned`, not unmap-of-containing-page).
    #[test]
    fn review_118_translate_raw_guard_only_unmap_aligned_contract() {
        let mut pt = PageTable::new();
        // GUARD-only (no PRESENT) is mappable and reports Guard, not NotPresent.
        pt.map(0x8000, 0x9000, PageFlags::GUARD).unwrap();
        assert_eq!(pt.check(0x8000, AccessKind::Read, false), Err(Fault::Guard));
        // translate is raw: guard pages still translate; check is the gate.
        let (phys, flags) = pt
            .translate(0x8000)
            .expect("raw translate passes guard through");
        assert_eq!(phys, 0x9000);
        assert!(flags.contains(PageFlags::GUARD));
        // unmap requires the aligned base.
        assert_eq!(pt.unmap(0x8ABC), Err(MapError::Misaligned));
        pt.unmap(0x8000).unwrap();
        assert_eq!(pt.translate(0x8000), None);
    }

    #[test]
    fn pte_encode_masks_guard_bit() {
        // REVIEW #120 risk 2: HW ignores bit 9, so the loader must clear it.
        let guard_rw = PageFlags::PRESENT
            .union(PageFlags::WRITABLE)
            .union(PageFlags::GUARD);
        let pte = pte_encode(0xA000, guard_rw);
        assert_eq!(pte & (1 << 9), 0, "GUARD must never reach hardware");
        assert_eq!(pte, pte_encode(0xA000, K_RW));
        // Only HW flag bits survive alongside the address.
        assert_eq!(pte & !PTE_ADDR_MASK & !PTE_HW_FLAGS_MASK, 0);
        assert_eq!(pte_decoded_flags(pte), K_RW);
    }

    #[test]
    fn pte_roundtrip_preserves_addr_and_perms() {
        let flags = PageFlags::PRESENT
            .union(PageFlags::WRITABLE)
            .union(PageFlags::USER)
            .union(PageFlags::NO_EXEC);
        let pte = pte_encode(0x1234_5000, flags);
        assert_eq!(pte_decoded_phys(pte), 0x1234_5000);
        assert_eq!(pte_decoded_flags(pte), flags);
        // Misaligned low-12 phys bits are masked off, Accessed/Dirty load 0.
        let sloppy = pte_encode(0x1234_5ABC, flags);
        assert_eq!(pte_decoded_phys(sloppy), 0x1234_5000);
        assert_eq!(sloppy & ((1 << 5) | (1 << 6)), 0);
    }

    #[test]
    fn page_index_extracts_four_levels() {
        // Spot-check with hand-verified 9-bit fields.
        let virt: u64 = 0x00FF_8765_4321_ABCD;
        assert_eq!(page_table_index(virt, 3), Some(0x10E));
        assert_eq!(page_table_index(virt, 2), Some(0x195));
        assert_eq!(page_table_index(virt, 1), Some(0x19));
        assert_eq!(page_table_index(virt, 0), Some(0x1A));
        // REVIEW #122 minor: every out-of-range level rejects, not just 4.
        for level in [4u8, 5, 100, 255] {
            assert_eq!(page_table_index(virt, level), None);
        }
    }

    #[test]
    fn review_122_from_bits_masks_untrusted_bits() {
        // Cheapest disconfirm from REVIEW #122 finding 1: raw MAX still
        // carries GUARD (OS state is forgeable by construction) but every
        // untrusted bit is cleared.
        let forged = PageFlags::from_bits(u64::MAX);
        assert!(forged.contains(PageFlags::GUARD));
        assert_eq!(forged.bits() & !TRUSTED_FLAGS_MASK, 0);
        assert_eq!(forged.bits(), TRUSTED_FLAGS_MASK);
        // Accessed/Dirty + a reserved bit never survive.
        let ad = PageFlags::from_bits((1 << 5) | (1 << 6) | (1 << 7));
        assert_eq!(ad.bits(), 0);
        // A raw PTE with bit 9 set still decodes without GUARD.
        let with_guard_bit = pte_encode(0xA000, K_RW) | (1 << 9);
        assert_eq!(pte_decoded_flags(with_guard_bit), K_RW);
    }

    #[test]
    fn review_122_pte_encode_checked_fails_closed_on_misalign() {
        // REVIEW #122 finding 2: checked form mirrors cr3_encode.
        assert_eq!(pte_encode_checked(0x1001, K_RW), None);
        assert_eq!(
            pte_encode_checked(0xA000, K_RW),
            Some(pte_encode(0xA000, K_RW))
        );
        // REVIEW #679 risk 2: aligned-but-above-PTE_ADDR_MASK refuses
        // instead of truncating (unchecked form still truncates, pinned).
        assert_eq!(pte_encode_checked(1 << 52, K_RW), None);
        assert_eq!(pte_encode_checked(0xFFFF_FFFF_FFFF_F000, K_RW), None);
        assert_eq!(
            pte_encode_checked(PTE_ADDR_MASK, K_RW),
            Some(pte_encode(PTE_ADDR_MASK, K_RW))
        );
        // Unchecked form keeps its pinned truncation (load-compat).
        assert_eq!(pte_decoded_phys(pte_encode(0x1234_5ABC, K_RW)), 0x1234_5000);
    }

    #[test]
    fn cr3_encode_roundtrips_aligned_base() {
        assert_eq!(cr3_encode(0x1000), Some(0x1000));
        assert_eq!(cr3_decode(cr3_encode(0x7F00_1000).unwrap()), 0x7F00_1000);
        assert_eq!(cr3_encode(0x1001), None);
        assert_eq!(cr3_decode(0xFFFF_FFFF_FFFF_FFFF), PTE_ADDR_MASK);
    }

    #[test]
    fn phys_aliasing_is_shared_mapping() {
        // REVIEW #120 risk 3: same phys at two virts is intended sharing.
        let mut pt = PageTable::new();
        pt.map(0x1000, 0xA000, K_RW).unwrap();
        pt.map(0x2000, 0xA000, K_RW).unwrap();
        assert_eq!(pt.translate(0x1000), Some((0xA000, K_RW)));
        assert_eq!(pt.translate(0x2000), Some((0xA000, K_RW)));
    }

    #[test]
    fn walker_entry_wires_checked_form() {
        // REVIEW #124 risk 1: the walker path must call the checked form.
        // encode_table_entry is that path (wraps pte_encode_checked).
        assert_eq!(
            encode_table_entry(0x1001, K_RW),
            Err(WalkerError::MisalignedPhys)
        );
        assert_eq!(
            encode_table_entry(0xA000, K_RW),
            Ok(pte_encode(0xA000, K_RW))
        );
        // GUARD still masked on the walker path.
        let guard_rw = PageFlags::PRESENT
            .union(PageFlags::WRITABLE)
            .union(PageFlags::GUARD);
        let pte = encode_table_entry(0xA000, guard_rw).unwrap();
        assert_eq!(pte & (1 << 9), 0);
        assert_eq!(pte, pte_encode(0xA000, K_RW));
    }

    #[test]
    fn walk_step_reads_indexed_pte() {
        // One present entry at the PML4 index of 0x1000 (index 0).
        let mut table = [0u64; 512];
        table[0] = encode_table_entry(0xB000, K_RW).unwrap();
        assert_eq!(walk_step(&table, 0x1000, 3), Ok(0xB000));
        // Clear PRESENT -> NotPresent.
        table[0] &= !1;
        assert_eq!(walk_step(&table, 0x1000, 3), Err(WalkerError::NotPresent));
        // Bad level rejects before touching the table.
        assert_eq!(walk_step(&table, 0x1000, 4), Err(WalkerError::InvalidLevel));
        // Non-canonical gates first (0x8000_0000_0000 has bit 47 set
        // with zero upper bits).
        assert_eq!(
            walk_step(&table, 0x8000_0000_0000, 3),
            Err(WalkerError::NonCanonical)
        );
        // Canonical-high (sign-extended) passes the gate: index of
        // 0xFFFF_8000_0000_1000 at level 3 is 0x100, wire it present.
        let mut hi = [0u64; 512];
        hi[0x100] = encode_table_entry(0xC000, K_RW).unwrap();
        assert_eq!(walk_step(&hi, 0xFFFF_8000_0000_1000, 3), Ok(0xC000));
    }

    #[test]
    fn walk_step_ps_is_4k_only_fail_closed() {
        // REVIEW #137 risk 1: walk_step no longer follows a PS leaf as a
        // table pointer. walk_full stops at the same leaf (divergence is
        // deliberate and pinned here).
        let virt_2m: u64 = 0x21_3456;
        let mut pd = [0u64; 512];
        pd[page_table_index(virt_2m, 1).unwrap() as usize] =
            encode_table_entry(0x20_0000, K_RW).unwrap() | PTE_PS_BIT;
        assert_eq!(walk_step(&pd, virt_2m, 1), Err(WalkerError::NotPresent));
        // PS + !PRESENT still reports NotPresent (PRESENT checked first).
        pd[page_table_index(virt_2m, 1).unwrap() as usize] &= !1;
        assert_eq!(walk_step(&pd, virt_2m, 1), Err(WalkerError::NotPresent));
        // PS at PT (level 0) is reserved -> NotPresent (was untested).
        // REVIEW #139 note 2: PS@L3 was only covered via walk_full, so pin
        // walk_step fail-closed at L3/L2 here too (reserved/leaf-as-pointer).
        let virt_l3: u64 = 0x4001_2345;
        let mut pml4_ps = [0u64; 512];
        pml4_ps[page_table_index(virt_l3, 3).unwrap() as usize] =
            encode_table_entry(0x2000, K_RW).unwrap() | PTE_PS_BIT;
        assert_eq!(
            walk_step(&pml4_ps, virt_l3, 3),
            Err(WalkerError::NotPresent)
        );
        let mut pdpt_ps = [0u64; 512];
        pdpt_ps[page_table_index(virt_l3, 2).unwrap() as usize] =
            encode_table_entry(0x4000_0000, K_RW).unwrap() | PTE_PS_BIT;
        assert_eq!(
            walk_step(&pdpt_ps, virt_l3, 2),
            Err(WalkerError::NotPresent)
        );
        let virt_4k: u64 = 0x1000;
        let mut pt = [0u64; 512];
        pt[page_table_index(virt_4k, 0).unwrap() as usize] =
            encode_table_entry(0xB000, K_RW).unwrap() | PTE_PS_BIT;
        assert_eq!(walk_step(&pt, virt_4k, 0), Err(WalkerError::NotPresent));
        // Same 2 MiB leaf through walk_full resolves (stops at leaf).
        let mut pdpt = [0u64; 512];
        let mut pml4 = [0u64; 512];
        let mut pd_ok = [0u64; 512];
        pd_ok[page_table_index(virt_2m, 1).unwrap() as usize] =
            encode_table_entry(0x20_0000, K_RW).unwrap() | PTE_PS_BIT;
        pml4[page_table_index(virt_2m, 3).unwrap() as usize] =
            encode_table_entry(0x2000, K_RW).unwrap();
        pdpt[page_table_index(virt_2m, 2).unwrap() as usize] =
            encode_table_entry(0x3000, K_RW).unwrap();
        let lookup = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(&pml4),
                0x2000 => Some(&pdpt),
                0x3000 => Some(&pd_ok),
                _ => None,
            }
        };
        assert_eq!(walk_full(0x1000, virt_2m, lookup), Ok(0x21_3456));
    }

    #[test]
    fn split_2m_leaf_preserves_flags_and_fanout() {
        // S09 slice2bg (#30): the live OVMF `pd=0xde000e3` case (PRESENT+W+PS).
        let leaf = encode_table_entry(0xde00000, K_RW).unwrap() | PTE_PS_BIT;
        let (pt, base) = split_2m_leaf_to_pt(leaf).expect("valid 2M leaf must split");
        assert_eq!(base, 0xde00000);
        assert_eq!(pt.len(), 512);
        assert_eq!(pte_decoded_phys(pt[0]), 0xde00000);
        assert_eq!(pte_decoded_phys(pt[511]), 0xde00000 + 511 * PAGE_SIZE);
        // Flags preserved, PS dropped on every entry.
        for entry in pt.iter() {
            assert_eq!(entry & PTE_PS_BIT, 0);
            assert_eq!(pte_decoded_flags(*entry), K_RW);
        }
        // Refusals: cleared-PRESENT, PS=0 table pointer, 2M-misaligned base.
        assert_eq!(split_2m_leaf_to_pt(leaf & !1), None);
        assert_eq!(
            split_2m_leaf_to_pt(encode_table_entry(0xB000, K_RW).unwrap()),
            None
        );
        assert_eq!(split_2m_leaf_to_pt(0x00DE_1000 | 0x83), None);
        // NX leaf stays NX after the split (permission-preserving).
        let nx_leaf =
            encode_table_entry(0xde00000, K_RW.union(PageFlags::NO_EXEC)).unwrap() | PTE_PS_BIT;
        let (nx_pt, _) = split_2m_leaf_to_pt(nx_leaf).expect("NX leaf must split");
        assert!(pte_decoded_flags(nx_pt[0]).contains(PageFlags::NO_EXEC));
    }

    #[test]
    fn split_2m_leaf_fill_preserves_status_and_avoids_by_value_return() {
        // REVIEW #738 risks 1+2: live `0xde000e3` carries A+D; the fill
        // variant preserves them (+PCD/PWT/G), refuses PAT=1 fail-closed,
        // and agrees with the owned variant without a 4K return.
        let live: u64 = 0xde000e3;
        let sentinel = [0xA5u64; 512];
        let mut buf = sentinel;
        // Refusals leave the caller buffer untouched.
        assert_eq!(split_2m_leaf_fill(live & !1, &mut buf), None);
        assert_eq!(buf, sentinel);
        assert_eq!(
            split_2m_leaf_fill(encode_table_entry(0xB000, K_RW).unwrap(), &mut buf),
            None
        );
        assert_eq!(buf, sentinel);
        // Live leaf splits: A+D preserved on every entry, PS dropped.
        let base = split_2m_leaf_fill(live, &mut buf).expect("live leaf must split");
        assert_eq!(base, 0xde00000);
        for entry in buf.iter() {
            assert_eq!(entry & PTE_PS_BIT, 0);
            assert_eq!(entry & 0x60, 0x60, "A+D must survive the split");
        }
        assert_eq!(pte_decoded_phys(buf[0]), 0xde00000);
        assert_eq!(pte_decoded_phys(buf[511]), 0xde00000 + 511 * PAGE_SIZE);
        assert_eq!(pte_decoded_flags(buf[0]), K_RW);
        // Owned wrapper agrees with the fill path entry-for-entry.
        let (owned, owned_base) = split_2m_leaf_to_pt(live).expect("owned must split");
        assert_eq!(owned_base, base);
        assert_eq!(owned, buf);
        // PCD/PWT/G preserved when set (caching/global semantics).
        let cached: u64 = live | (1 << 3) | (1 << 4) | (1 << 8);
        let mut cbuf = [0u64; 512];
        split_2m_leaf_fill(cached, &mut cbuf).expect("cached leaf must split");
        for entry in cbuf.iter() {
            assert_eq!(entry & 0x118, 0x118);
        }
        // 2M PAT (bit 12) aliases address bit 12: refuses fail-closed.
        assert_eq!(split_2m_leaf_to_pt(live | (1 << 12)), None);
        let mut pbuf = sentinel;
        assert_eq!(split_2m_leaf_fill(live | (1 << 12), &mut pbuf), None);
        assert_eq!(pbuf, sentinel);
    }

    #[test]
    fn split_2m_leaf_fill_never_inherits_user() {
        // S11 REVIEW #988 finding 1: a USER 2M leaf must not fan U/S=1 out to
        // all 512 aliases. The fill drops the inherited bit; only the slots
        // the install/map paths explicitly OR become user, so the 4 stack + 1
        // code scope is true by construction rather than by firmware grace.
        let user_leaf = 0xde000e3 | PageFlags::USER.bits();
        let mut buf = [0u64; 512];
        split_2m_leaf_fill(user_leaf, &mut buf).expect("user leaf must split");
        for entry in buf.iter() {
            assert_eq!(entry & PageFlags::USER.bits(), 0);
            assert_eq!(entry & 0x60, 0x60, "A+D must still survive the split");
            assert_eq!(entry & PTE_PS_BIT, 0);
        }
        // Only USER is dropped; the other leaf permissions still decode.
        assert_eq!(pte_decoded_flags(buf[0]), K_RW);
        // The owned wrapper agrees entry-for-entry.
        let (owned, _) = split_2m_leaf_to_pt(user_leaf).expect("owned split");
        assert_eq!(owned, buf);
    }

    #[test]
    fn classify_canonical_gp_vs_pf() {
        let mut pt = PageTable::new();
        pt.map(0x1000, 0xA000, K_RW).unwrap();
        pt.map(0x8000, 0x9000, PageFlags::PRESENT.union(PageFlags::GUARD))
            .unwrap();
        // Canonical hit passes through.
        assert_eq!(
            classify_access(&pt, 0x1000, AccessKind::Read, false),
            Ok(0xA000)
        );
        // Canonical miss is #PF NotPresent.
        assert_eq!(
            classify_access(&pt, 0x2000, AccessKind::Read, false),
            Err(CpuFault::PageFault(Fault::NotPresent))
        );
        // Guard reports #PF Guard (not NotPresent, not #GP).
        assert_eq!(
            classify_access(&pt, 0x8000, AccessKind::Read, false),
            Err(CpuFault::PageFault(Fault::Guard))
        );
        // Non-canonical is #GP even where nothing is mapped (and would
        // otherwise be NotPresent).
        assert_eq!(
            classify_access(&pt, 0x8000_0000_0000, AccessKind::Read, false),
            Err(CpuFault::GeneralProtection)
        );
        // Boundary pins: last low-canonical, first non-canonical,
        // first high-canonical.
        assert!(is_canonical(0x0000_7FFF_FFFF_FFFF));
        assert!(!is_canonical(0x0000_8000_0000_0000));
        assert!(is_canonical(0xFFFF_8000_0000_0000));
        assert!(!is_canonical(0xFFFF_7FFF_FFFF_FFFF));
    }

    #[test]
    fn walk_chain_four_levels_with_offset_and_mid_notpresent() {
        // Cheapest disconfirm for the guest-CR3 slice (REVIEW #126 risk 2):
        // four chained walk_step calls resolve a 4 KiB page base, and the
        // caller adds the page offset; a cleared mid-level entry fails
        // closed with NotPresent before deeper levels are touched.
        let virt: u64 = 0x0000_1234_5678_9ABC;
        let offset = virt & PAGE_OFFSET_MASK;
        assert_eq!(offset, 0xABC);
        // Distinct table bases per level (all 4 KiB aligned; the PML4
        // itself lives at the CR3 base, so only the three child bases
        // plus the leaf page base are wired as entries).
        let (pdpt_base, pd_base, pt_base, page_base) = (0x2000, 0x3000, 0x4000, 0x5000);
        let mut pml4 = [0u64; 512];
        let mut pdpt = [0u64; 512];
        let mut pd = [0u64; 512];
        let mut pt = [0u64; 512];
        pml4[page_table_index(virt, 3).unwrap() as usize] =
            encode_table_entry(pdpt_base, K_RW).unwrap();
        pdpt[page_table_index(virt, 2).unwrap() as usize] =
            encode_table_entry(pd_base, K_RW).unwrap();
        pd[page_table_index(virt, 1).unwrap() as usize] =
            encode_table_entry(pt_base, K_RW).unwrap();
        pt[page_table_index(virt, 0).unwrap() as usize] =
            encode_table_entry(page_base, K_RW).unwrap();
        // Happy path: chain the decoded base of each level into the next.
        assert_eq!(walk_step(&pml4, virt, 3), Ok(pdpt_base));
        assert_eq!(walk_step(&pdpt, virt, 2), Ok(pd_base));
        assert_eq!(walk_step(&pd, virt, 1), Ok(pt_base));
        assert_eq!(walk_step(&pt, virt, 0), Ok(page_base));
        assert_eq!(walk_step(&pt, virt, 0).unwrap() + offset, 0x5ABC);
        // Mid-level NotPresent: clear the PDPT entry; the PDPT step fails
        // even though PD/PT below are still present.
        pdpt[page_table_index(virt, 2).unwrap() as usize] &= !1;
        assert_eq!(walk_step(&pdpt, virt, 2), Err(WalkerError::NotPresent));
        // PML4 itself still resolves (failure is local to the cleared level).
        assert_eq!(walk_step(&pml4, virt, 3), Ok(pdpt_base));
    }

    #[test]
    fn kernel_vs_user_boundary_enforced() {
        // Kernel-vs-user split the guest-CR3 slice will load: supervisor
        // page (no USER) vs user page (USER), both rings, all access kinds.
        let mut pt = PageTable::new();
        let k_rw = PageFlags::PRESENT.union(PageFlags::WRITABLE);
        let u_rw = k_rw.union(PageFlags::USER);
        pt.map(0x1000, 0xA000, k_rw).unwrap();
        pt.map(0x2000, 0xB000, u_rw).unwrap();
        // Supervisor page: supervisor full access, user fully denied.
        assert_eq!(pt.check(0x1000, AccessKind::Read, false), Ok(0xA000));
        assert_eq!(pt.check(0x1000, AccessKind::Write, false), Ok(0xA000));
        assert_eq!(
            pt.check(0x1000, AccessKind::Read, true),
            Err(Fault::UserViolation)
        );
        assert_eq!(
            pt.check(0x1000, AccessKind::Write, true),
            Err(Fault::UserViolation)
        );
        assert_eq!(
            pt.check(0x1000, AccessKind::Execute, true),
            Err(Fault::UserViolation)
        );
        // User page: both rings pass (supervisor may access user).
        assert_eq!(pt.check(0x2000, AccessKind::Read, true), Ok(0xB000));
        assert_eq!(pt.check(0x2000, AccessKind::Write, true), Ok(0xB000));
        assert_eq!(pt.check(0x2000, AccessKind::Read, false), Ok(0xB000));
        assert_eq!(pt.check(0x2000, AccessKind::Write, false), Ok(0xB000));
        // Same split through the canonical gate: user ring on the kernel
        // page is #PF UserViolation, non-canonical stays #GP either way.
        assert_eq!(
            classify_access(&pt, 0x1000, AccessKind::Read, true),
            Err(CpuFault::PageFault(Fault::UserViolation))
        );
        assert_eq!(
            classify_access(&pt, 0x2000, AccessKind::Read, true),
            Ok(0xB000)
        );
        assert_eq!(
            classify_access(&pt, 0x8000_0000_0000, AccessKind::Read, true),
            Err(CpuFault::GeneralProtection)
        );
    }

    fn walk_four_levels_fixture(
        virt: u64,
    ) -> ([u64; 512], [u64; 512], [u64; 512], [u64; 512], u64) {
        let (pdpt_base, pd_base, pt_base, page_base) = (0x2000, 0x3000, 0x4000, 0x5000);
        let mut pml4 = [0u64; 512];
        let mut pdpt = [0u64; 512];
        let mut pd = [0u64; 512];
        let mut pt = [0u64; 512];
        pml4[page_table_index(virt, 3).unwrap() as usize] =
            encode_table_entry(pdpt_base, K_RW).unwrap();
        pdpt[page_table_index(virt, 2).unwrap() as usize] =
            encode_table_entry(pd_base, K_RW).unwrap();
        pd[page_table_index(virt, 1).unwrap() as usize] =
            encode_table_entry(pt_base, K_RW).unwrap();
        pt[page_table_index(virt, 0).unwrap() as usize] =
            encode_table_entry(page_base, K_RW).unwrap();
        (pml4, pdpt, pd, pt, page_base)
    }

    #[test]
    fn walk_full_happy_path_adds_offset() {
        // Shared walk_full helper the guest CR3 slice reuses: the lookup
        // closure plays the role of guest phys_to_table_ptr.
        let virt: u64 = 0x0000_1234_5678_9ABC;
        let pml4_base = 0x1000;
        let (pml4, pdpt, pd, pt, _) = walk_four_levels_fixture(virt);
        let lookup = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(&pml4),
                0x2000 => Some(&pdpt),
                0x3000 => Some(&pd),
                0x4000 => Some(&pt),
                _ => None,
            }
        };
        assert_eq!(walk_full(pml4_base, virt, lookup), Ok(0x5ABC));
    }

    #[test]
    fn walk_full_mid_level_notpresent_propagates() {
        let virt: u64 = 0x0000_1234_5678_9ABC;
        let pml4_base = 0x1000;
        let (pml4, mut pdpt, pd, pt, _) = walk_four_levels_fixture(virt);
        pdpt[page_table_index(virt, 2).unwrap() as usize] &= !1;
        let lookup = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(&pml4),
                0x2000 => Some(&pdpt),
                0x3000 => Some(&pd),
                0x4000 => Some(&pt),
                _ => None,
            }
        };
        assert_eq!(
            walk_full(pml4_base, virt, lookup),
            Err(WalkerError::NotPresent)
        );
    }

    #[test]
    fn walk_full_missing_table_base_is_missing_table() {
        // Lookup miss (unmapped table base) is MissingTable, distinct from
        // cleared-PRESENT NotPresent: the guest phys_to_table_ptr maps this
        // to out-of-bounds / OOM (REVIEW #131 risk 1, closes #130 note 3).
        let virt: u64 = 0x0000_1234_5678_9ABC;
        let pml4_base = 0x1000;
        let (pml4, _, _, _, _) = walk_four_levels_fixture(virt);
        let missing = |base: u64| -> Option<&[u64; 512]> {
            if base == pml4_base {
                Some(&pml4)
            } else {
                None
            }
        };
        assert_eq!(
            walk_full(pml4_base, virt, missing),
            Err(WalkerError::MissingTable)
        );
        // And the distinction is load-bearing: cleared-PRESENT stays
        // NotPresent (see walk_full_mid_level_notpresent_propagates).
    }

    #[test]
    fn walk_full_misaligned_cr3_fails_closed() {
        let virt: u64 = 0x0000_1234_5678_9ABC;
        let (pml4, pdpt, pd, pt, _) = walk_four_levels_fixture(virt);
        let lookup = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(&pml4),
                0x2000 => Some(&pdpt),
                0x3000 => Some(&pd),
                0x4000 => Some(&pt),
                _ => None,
            }
        };
        assert_eq!(
            walk_full(0x1001, virt, lookup),
            Err(WalkerError::MisalignedPhys)
        );
    }

    #[test]
    fn walk_full_noncanonical_fails_closed() {
        let virt: u64 = 0x0000_1234_5678_9ABC;
        let pml4_base = 0x1000;
        let (pml4, pdpt, pd, pt, _) = walk_four_levels_fixture(virt);
        let lookup = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(&pml4),
                0x2000 => Some(&pdpt),
                0x3000 => Some(&pd),
                0x4000 => Some(&pt),
                _ => None,
            }
        };
        assert_eq!(
            walk_full(pml4_base, 0x8000_0000_0000, lookup),
            Err(WalkerError::NonCanonical)
        );
    }

    #[test]
    fn walk_full_large_pages_stop_at_ps_leaf() {
        // OVMF identity-maps RAM with 1 GiB / 2 MiB PS leaves: walk_full
        // must stop there instead of following the leaf as a table base.
        // virt 0x4001_2345: PML4 idx 0, PDPT idx 1 (1 GiB leaf at
        // 0x4000_0000), low-30 offset 0x12_345.
        let virt_1g: u64 = 0x4001_2345;
        let pml4_base = 0x1000;
        let mut pml4 = [0u64; 512];
        let mut pdpt = [0u64; 512];
        pml4[page_table_index(virt_1g, 3).unwrap() as usize] =
            encode_table_entry(0x2000, K_RW).unwrap();
        pdpt[page_table_index(virt_1g, 2).unwrap() as usize] =
            encode_table_entry(0x4000_0000, K_RW).unwrap() | PTE_PS_BIT;
        let lookup_1g = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(&pml4),
                0x2000 => Some(&pdpt),
                _ => None,
            }
        };
        // Leaf base 0x4000_0000 + offset (virt & 30-bit mask) = 0x4001_2345.
        assert_eq!(walk_full(pml4_base, virt_1g, lookup_1g), Ok(0x4001_2345));

        // 2 MiB leaf at PD (level 1): virt 0x21_3456 -> PD entry with PS,
        // leaf base 0x200_000 + low-21 offset 0x1_3456 = 0x213_456.
        let virt_2m: u64 = 0x21_3456;
        let mut pd = [0u64; 512];
        let mut pdpt2 = [0u64; 512];
        let mut pml4_2 = [0u64; 512];
        pml4_2[page_table_index(virt_2m, 3).unwrap() as usize] =
            encode_table_entry(0x2000, K_RW).unwrap();
        pdpt2[page_table_index(virt_2m, 2).unwrap() as usize] =
            encode_table_entry(0x3000, K_RW).unwrap();
        pd[page_table_index(virt_2m, 1).unwrap() as usize] =
            encode_table_entry(0x20_0000, K_RW).unwrap() | PTE_PS_BIT;
        let lookup_2m = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(&pml4_2),
                0x2000 => Some(&pdpt2),
                0x3000 => Some(&pd),
                _ => None,
            }
        };
        assert_eq!(walk_full(pml4_base, virt_2m, lookup_2m), Ok(0x21_3456));

        // PS at PML4 (3) / PT (0) is reserved -> NotPresent, not a leaf.
        let mut pml4_bad = [0u64; 512];
        pml4_bad[page_table_index(virt_1g, 3).unwrap() as usize] =
            encode_table_entry(0x2000, K_RW).unwrap() | PTE_PS_BIT;
        let lookup_bad = |base: u64| -> Option<&[u64; 512]> {
            if base == pml4_base {
                Some(&pml4_bad)
            } else {
                None
            }
        };
        assert_eq!(
            walk_full(pml4_base, virt_1g, lookup_bad),
            Err(WalkerError::NotPresent)
        );
    }

    #[test]
    fn table_base_in_boot_map_bounds_gate() {
        use baseos_boot_info::{BootInfo, MemoryKind, MemoryRegion};
        let mut info = BootInfo::new();
        assert!(info.push_region(MemoryRegion::new(0x1000, 4, MemoryKind::Usable)));
        assert!(info.push_region(MemoryRegion::new(0x8000_0000, 256, MemoryKind::Firmware)));
        // Aligned bases fully inside a region pass (any kind).
        assert!(table_base_in_boot_map(&info, 0x1000));
        assert!(table_base_in_boot_map(&info, 0x8000_0000));
        // Zero / misaligned / outside / straddling fail closed.
        assert!(!table_base_in_boot_map(&info, 0));
        assert!(!table_base_in_boot_map(&info, 0x1001));
        assert!(!table_base_in_boot_map(&info, 0x5000));
        assert!(!table_base_in_boot_map(&info, 0x0FFF_0000));
        // Wrap-around addition fails closed instead of landing in-map.
        assert!(!table_base_in_boot_map(&info, u64::MAX - PAGE_OFFSET_MASK));
        // Corrupt handoff (invalid magic) has an empty map -> false.
        let mut bad = BootInfo::new();
        bad.magic = 0xDEAD;
        assert!(!table_base_in_boot_map(&bad, 0x1000));
    }

    #[test]
    fn churn_fill_half_drain_remap_restores() {
        let mut pt = PageTable::new();
        for i in 0..MAX_MAPPINGS as u64 {
            pt.map(0x1000 + i * PAGE_SIZE, 0x200_0000 + i * PAGE_SIZE, K_RW)
                .unwrap();
        }
        // Unmap evens, remap odds-adjacent guard-free, drain the rest.
        for i in (0..MAX_MAPPINGS as u64).step_by(2) {
            pt.unmap(0x1000 + i * PAGE_SIZE).unwrap();
        }
        assert_eq!(pt.len(), MAX_MAPPINGS / 2);
        for i in (0..MAX_MAPPINGS as u64).step_by(2) {
            pt.map(0x1000 + i * PAGE_SIZE, 0x300_0000 + i * PAGE_SIZE, K_RW)
                .unwrap();
        }
        assert_eq!(pt.len(), MAX_MAPPINGS);
        for i in 0..MAX_MAPPINGS as u64 {
            pt.unmap(0x1000 + i * PAGE_SIZE).unwrap();
        }
        assert!(pt.is_empty());
    }

    #[test]
    fn perm_selftest_all_nine_probes_pass() {
        let (ok, passed, total) = perm_selftest();
        assert_eq!((passed, total), (9, 9));
        assert!(ok);
    }

    #[test]
    fn guard_selftest_adjacent_pass_guard_faults() {
        let (ok, passed, total) = guard_selftest();
        assert_eq!((passed, total), (7, 7));
        assert!(ok);
    }

    #[test]
    fn user_isolation_selftest_passes_seven_probes() {
        // S09 slice1 (+slice2a NX pin): the shared U/S-isolation pin the
        // guest USER line reuses.
        let (ok, passed, total) = user_isolation_selftest();
        assert_eq!((passed, total), (9, 9));
        assert!(ok);
    }

    #[test]
    fn user_isolation_pins_us_bit_and_contained_faults() {
        // Cheapest disconfirm per REVIEW #620: U/S=0 kernel vs U/S=1 user
        // plus exact fault-classifier verdicts, before any QEMU run.
        // REVIEW #622 risk 1: NX refusal is pinned non-vacuous (NoExec).
        // REVIEW #622 risk 2: supervisor-may-access-user is by design
        // (no SMAP/SMEP this slice; deferred to S29).
        let mut pt = PageTable::new();
        let k_rw = PageFlags::PRESENT.union(PageFlags::WRITABLE);
        let u_rw = k_rw.union(PageFlags::USER);
        let u_nx = PageFlags::PRESENT
            .union(PageFlags::USER)
            .union(PageFlags::NO_EXEC);
        pt.map(0x2000, 0xB000, k_rw).unwrap();
        pt.map(0x4000, 0xD000, u_rw).unwrap();
        pt.map(0x5000, 0xE000, u_nx).unwrap();
        // U/S bit: kernel entry lacks USER, user entry carries it, and the
        // hardware PTE round-trips the bit.
        let (_, k_flags) = pt.translate(0x2000).unwrap();
        let (_, u_flags) = pt.translate(0x4000).unwrap();
        assert!(!k_flags.contains(PageFlags::USER));
        assert!(u_flags.contains(PageFlags::USER));
        assert_eq!(pte_encode(0xB000, k_rw) & (1 << 2), 0);
        assert_ne!(pte_encode(0xD000, u_rw) & (1 << 2), 0);
        // User-ok: user range passes for its own accesses.
        assert!(classify_access(&pt, 0x4000, AccessKind::Read, true).is_ok());
        assert!(classify_access(&pt, 0x4000, AccessKind::Write, true).is_ok());
        // Kernel-refuse: user access to the U/S=0 page is exactly
        // UserViolation (the #PF U/S=1 case), never a silent pass.
        assert_eq!(
            classify_access(&pt, 0x2000, AccessKind::Read, true),
            Err(CpuFault::PageFault(Fault::UserViolation))
        );
        assert_eq!(
            classify_access(&pt, 0x2000, AccessKind::Write, true),
            Err(CpuFault::PageFault(Fault::UserViolation))
        );
        // Supervisor may still access both (no inverted isolation).
        // No SMAP/SMEP: supervisor access to user pages is allowed by
        // design this slice (REVIEW #622 risk 2, S29 defers enforcement).
        assert!(classify_access(&pt, 0x2000, AccessKind::Read, false).is_ok());
        assert!(classify_access(&pt, 0x4000, AccessKind::Read, false).is_ok());
        // NX enforcement is non-vacuous: the U/S=1 NX page stays readable
        // but refuses fetch with exactly NoExec (never a silent pass).
        assert!(classify_access(&pt, 0x5000, AccessKind::Read, true).is_ok());
        assert_eq!(
            classify_access(&pt, 0x5000, AccessKind::Execute, true),
            Err(CpuFault::PageFault(Fault::NoExec))
        );
        // Invalid-range fail-closed: unmapped is NotPresent, non-canonical
        // is GeneralProtection — both contained, never a panic.
        assert_eq!(
            classify_access(&pt, 0x6000, AccessKind::Read, true),
            Err(CpuFault::PageFault(Fault::NotPresent))
        );
        assert_eq!(
            classify_access(&pt, 0x8000_0000_0000, AccessKind::Read, true),
            Err(CpuFault::GeneralProtection)
        );
    }

    #[test]
    fn walk_full_leaf_flags_reports_live_user_nx_bits() {
        // 4 KiB leaf preserves USER + NO_EXEC alongside the address.
        let virt: u64 = 0x0000_1234_5678_9ABC;
        let pml4_base = 0x1000;
        let (pml4, pdpt, pd, pt, _) = walk_four_levels_fixture(virt);
        // Fixture leaves are K_RW (PRESENT+WRITABLE, no USER, no NX).
        let lookup = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(&pml4),
                0x2000 => Some(&pdpt),
                0x3000 => Some(&pd),
                0x4000 => Some(&pt),
                _ => None,
            }
        };
        let (phys, flags) = walk_full_leaf_flags(pml4_base, virt, lookup).unwrap();
        assert_eq!(phys, walk_full(pml4_base, virt, lookup).unwrap());
        assert!(flags.contains(PageFlags::PRESENT));
        assert!(flags.contains(PageFlags::WRITABLE));
        assert!(!flags.contains(PageFlags::USER));
        assert!(!flags.contains(PageFlags::NO_EXEC));

        // USER + NX leaf decodes through the same path.
        let user_nx = PageFlags::PRESENT
            .union(PageFlags::WRITABLE)
            .union(PageFlags::USER)
            .union(PageFlags::NO_EXEC);
        let mut pt_nx = [0u64; 512];
        let mut pd_nx = [0u64; 512];
        let mut pdpt_nx = [0u64; 512];
        let mut pml4_nx = [0u64; 512];
        pml4_nx[page_table_index(virt, 3).unwrap() as usize] =
            encode_table_entry(0x2000, K_RW).unwrap();
        pdpt_nx[page_table_index(virt, 2).unwrap() as usize] =
            encode_table_entry(0x3000, K_RW).unwrap();
        pd_nx[page_table_index(virt, 1).unwrap() as usize] =
            encode_table_entry(0x4000, K_RW).unwrap();
        pt_nx[page_table_index(virt, 0).unwrap() as usize] =
            encode_table_entry(0x5000, user_nx).unwrap();
        let lookup_nx = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(&pml4_nx),
                0x2000 => Some(&pdpt_nx),
                0x3000 => Some(&pd_nx),
                0x4000 => Some(&pt_nx),
                _ => None,
            }
        };
        let (phys_nx, flags_nx) = walk_full_leaf_flags(pml4_base, virt, lookup_nx).unwrap();
        assert_eq!(phys_nx, 0x5000 + (virt & PAGE_OFFSET_MASK));
        assert!(flags_nx.contains(PageFlags::USER));
        assert!(flags_nx.contains(PageFlags::NO_EXEC));

        // 2 MiB PS leaf flags come from the leaf entry itself.
        let virt_2m: u64 = 0x21_3456;
        let mut pd_ps = [0u64; 512];
        let mut pdpt2 = [0u64; 512];
        let mut pml4_2 = [0u64; 512];
        pml4_2[page_table_index(virt_2m, 3).unwrap() as usize] =
            encode_table_entry(0x2000, K_RW).unwrap();
        pdpt2[page_table_index(virt_2m, 2).unwrap() as usize] =
            encode_table_entry(0x3000, K_RW).unwrap();
        pd_ps[page_table_index(virt_2m, 1).unwrap() as usize] =
            encode_table_entry(0x20_0000, user_nx).unwrap() | PTE_PS_BIT;
        let lookup_2m = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(&pml4_2),
                0x2000 => Some(&pdpt2),
                0x3000 => Some(&pd_ps),
                _ => None,
            }
        };
        let (phys_2m, flags_2m) = walk_full_leaf_flags(pml4_base, virt_2m, lookup_2m).unwrap();
        assert_eq!(phys_2m, walk_full(pml4_base, virt_2m, lookup_2m).unwrap());
        assert!(flags_2m.contains(PageFlags::USER));
        assert!(flags_2m.contains(PageFlags::NO_EXEC));

        // 1 GiB PS leaf likewise.
        let virt_1g: u64 = 0x4001_2345;
        let mut pml4_1g = [0u64; 512];
        let mut pdpt_1g = [0u64; 512];
        pml4_1g[page_table_index(virt_1g, 3).unwrap() as usize] =
            encode_table_entry(0x2000, K_RW).unwrap();
        pdpt_1g[page_table_index(virt_1g, 2).unwrap() as usize] =
            encode_table_entry(0x4000_0000, K_RW).unwrap() | PTE_PS_BIT;
        let lookup_1g = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(&pml4_1g),
                0x2000 => Some(&pdpt_1g),
                _ => None,
            }
        };
        let (phys_1g, flags_1g) = walk_full_leaf_flags(pml4_base, virt_1g, lookup_1g).unwrap();
        assert_eq!(phys_1g, 0x4001_2345);
        assert!(!flags_1g.contains(PageFlags::USER));

        // Error parity with walk_full: missing table, non-canonical,
        // misaligned CR3 propagate identically (reserved-PS + cleared
        // PRESENT parity lives in walk_full_leaf_flags_err_parity_* below).
        let missing = |base: u64| -> Option<&[u64; 512]> {
            if base == pml4_base {
                Some(&pml4)
            } else {
                None
            }
        };
        assert_eq!(
            walk_full_leaf_flags(pml4_base, virt, missing),
            Err(WalkerError::MissingTable)
        );
        assert_eq!(
            walk_full_leaf_flags(pml4_base, 0x8000_0000_0000, lookup),
            Err(WalkerError::NonCanonical)
        );
        assert_eq!(
            walk_full_leaf_flags(0x1001, virt, lookup),
            Err(WalkerError::MisalignedPhys)
        );
    }

    /// REVIEW #147 risk 3: `walk_full` vs `walk_full_leaf_flags` error parity
    /// for the reserved-PS + cleared-PRESENT cases the prior test's comment
    /// claimed but never exercised. Both walkers share the same
    /// canonical -> PRESENT -> PS-at-level order, so every failure maps to
    /// the identical [`WalkerError`]; phys agrees on every success.
    #[test]
    fn walk_full_leaf_flags_err_parity_matches_walk_full() {
        let virt: u64 = 0x0000_1234_5678_9ABC;
        let pml4_base = 0x1000;
        // Cleared-PRESENT mid-level: both fail closed with NotPresent.
        let (pml4c, mut pdptc, pdc, ptc, _) = walk_four_levels_fixture(virt);
        pdptc[page_table_index(virt, 2).unwrap() as usize] &= !1;
        let lookup_c = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(&pml4c),
                0x2000 => Some(&pdptc),
                0x3000 => Some(&pdc),
                0x4000 => Some(&ptc),
                _ => None,
            }
        };
        assert_eq!(
            walk_full(pml4_base, virt, lookup_c),
            Err(WalkerError::NotPresent)
        );
        assert_eq!(
            walk_full_leaf_flags(pml4_base, virt, lookup_c),
            Err(WalkerError::NotPresent)
        );
        // Reserved PS at PML4 (level 3): both reject, never a leaf.
        let mut pml4_ps3 = [0u64; 512];
        pml4_ps3[page_table_index(virt, 3).unwrap() as usize] =
            encode_table_entry(0x2000, K_RW).unwrap() | PTE_PS_BIT;
        let lookup_ps3 = |base: u64| -> Option<&[u64; 512]> {
            if base == pml4_base {
                Some(&pml4_ps3)
            } else {
                None
            }
        };
        assert_eq!(
            walk_full(pml4_base, virt, lookup_ps3),
            Err(WalkerError::NotPresent)
        );
        assert_eq!(
            walk_full_leaf_flags(pml4_base, virt, lookup_ps3),
            Err(WalkerError::NotPresent)
        );
        // Reserved PS at PT (level 0): both reject, never a leaf.
        let (pml4z, pdptz, pdz, mut ptz, _) = walk_four_levels_fixture(virt);
        ptz[page_table_index(virt, 0).unwrap() as usize] |= PTE_PS_BIT;
        let lookup_ps0 = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(&pml4z),
                0x2000 => Some(&pdptz),
                0x3000 => Some(&pdz),
                0x4000 => Some(&ptz),
                _ => None,
            }
        };
        assert_eq!(
            walk_full(pml4_base, virt, lookup_ps0),
            Err(WalkerError::NotPresent)
        );
        assert_eq!(
            walk_full_leaf_flags(pml4_base, virt, lookup_ps0),
            Err(WalkerError::NotPresent)
        );
        // Success parity: leaf_flags phys equals walk_full phys.
        let (pml4s, pdpts, pds, pts, _) = walk_four_levels_fixture(virt);
        let lookup_s = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(&pml4s),
                0x2000 => Some(&pdpts),
                0x3000 => Some(&pds),
                0x4000 => Some(&pts),
                _ => None,
            }
        };
        let (phys_flags, _) = walk_full_leaf_flags(pml4_base, virt, lookup_s).unwrap();
        assert_eq!(phys_flags, walk_full(pml4_base, virt, lookup_s).unwrap());
    }

    /// REVIEW #149 minor gap: success parity between `walk_full` and
    /// `walk_full_leaf_flags` was pinned only for the 4 KiB chain, so the
    /// `PS` arms (1 GiB at level 2, 2 MiB at level 1) could drift in
    /// phys computation or flag decode without a test noticing. Pins
    /// phys parity plus exact flag decode for both leaf sizes across
    /// WRITABLE/USER/NO_EXEC variants (also a first W-bit pin on the
    /// leaf_flags path toward #147 risk 2).
    #[test]
    fn walk_full_leaf_flags_large_page_phys_flags_parity() {
        let pml4_base = 0x1000;
        let flag_sets: [(PageFlags, bool, bool, bool); 4] = [
            (K_RW, true, false, false),
            (K_RW.union(PageFlags::USER), true, true, false),
            (
                K_RW.union(PageFlags::USER).union(PageFlags::NO_EXEC),
                true,
                true,
                true,
            ),
            (
                PageFlags::PRESENT.union(PageFlags::NO_EXEC),
                false,
                false,
                true,
            ),
        ];
        for (leaf_flags, want_w, want_u, want_nx) in flag_sets {
            // 1 GiB leaf at level 2.
            let virt_1g: u64 = 0x4001_2345;
            let mut pml4 = [0u64; 512];
            let mut pdpt = [0u64; 512];
            pml4[page_table_index(virt_1g, 3).unwrap() as usize] =
                encode_table_entry(0x2000, K_RW).unwrap();
            pdpt[page_table_index(virt_1g, 2).unwrap() as usize] =
                encode_table_entry(0x4000_0000, leaf_flags).unwrap() | PTE_PS_BIT;
            let lookup_1g = |base: u64| -> Option<&[u64; 512]> {
                match base {
                    0x1000 => Some(&pml4),
                    0x2000 => Some(&pdpt),
                    _ => None,
                }
            };
            let expect_1g =
                (0x4000_0000 & !LARGE_1G_OFFSET_MASK) + (virt_1g & LARGE_1G_OFFSET_MASK);
            assert_eq!(walk_full(pml4_base, virt_1g, lookup_1g), Ok(expect_1g));
            let (phys_1g, flags_1g) = walk_full_leaf_flags(pml4_base, virt_1g, lookup_1g).unwrap();
            assert_eq!(phys_1g, expect_1g);
            assert_eq!(phys_1g, walk_full(pml4_base, virt_1g, lookup_1g).unwrap());
            assert_eq!(
                flags_1g,
                pte_decoded_flags(pdpt[page_table_index(virt_1g, 2).unwrap() as usize])
            );
            assert!(flags_1g.contains(PageFlags::PRESENT));
            assert_eq!(flags_1g.contains(PageFlags::WRITABLE), want_w);
            assert_eq!(flags_1g.contains(PageFlags::USER), want_u);
            assert_eq!(flags_1g.contains(PageFlags::NO_EXEC), want_nx);

            // 2 MiB leaf at level 1.
            let virt_2m: u64 = 0x21_3456;
            let mut pml4_2 = [0u64; 512];
            let mut pdpt2 = [0u64; 512];
            let mut pd = [0u64; 512];
            pml4_2[page_table_index(virt_2m, 3).unwrap() as usize] =
                encode_table_entry(0x2000, K_RW).unwrap();
            pdpt2[page_table_index(virt_2m, 2).unwrap() as usize] =
                encode_table_entry(0x3000, K_RW).unwrap();
            pd[page_table_index(virt_2m, 1).unwrap() as usize] =
                encode_table_entry(0x20_0000, leaf_flags).unwrap() | PTE_PS_BIT;
            let lookup_2m = |base: u64| -> Option<&[u64; 512]> {
                match base {
                    0x1000 => Some(&pml4_2),
                    0x2000 => Some(&pdpt2),
                    0x3000 => Some(&pd),
                    _ => None,
                }
            };
            let expect_2m = (0x20_0000 & !LARGE_2M_OFFSET_MASK) + (virt_2m & LARGE_2M_OFFSET_MASK);
            assert_eq!(walk_full(pml4_base, virt_2m, lookup_2m), Ok(expect_2m));
            let (phys_2m, flags_2m) = walk_full_leaf_flags(pml4_base, virt_2m, lookup_2m).unwrap();
            assert_eq!(phys_2m, expect_2m);
            assert_eq!(phys_2m, walk_full(pml4_base, virt_2m, lookup_2m).unwrap());
            assert_eq!(
                flags_2m,
                pte_decoded_flags(pd[page_table_index(virt_2m, 1).unwrap() as usize])
            );
            assert!(flags_2m.contains(PageFlags::PRESENT));
            assert_eq!(flags_2m.contains(PageFlags::WRITABLE), want_w);
            assert_eq!(flags_2m.contains(PageFlags::USER), want_u);
            assert_eq!(flags_2m.contains(PageFlags::NO_EXEC), want_nx);
        }
    }

    #[test]
    fn pte_reserved_violation_pins_ps_mbz_high_pk_and_nx() {
        // S09 #31d (#36): full reserved-class audit. Each class gets a
        // positive and a negative case so dropping any one turns this red.
        let present_rw = pte_encode(0xA000, K_RW);
        let nx_on = ReservedMode::new(52, true, true);
        let nx_off = ReservedMode::new(52, false, true);
        let present_nx = present_rw | (1 << 63);
        // NX class: bit 63 legal with NXE=1, MBZ with NXE=0.
        assert!(!pte_reserved_violation(present_nx, 0, nx_on));
        assert!(pte_reserved_violation(present_nx, 0, nx_off));
        assert!(!pte_reserved_violation(present_rw, 0, nx_off));
        assert!(!pte_reserved_violation(present_rw, 1, nx_on));
        // PS-at-L0/L3 class; valid leaves at L1/L2 stay clean.
        let ps = present_rw | PTE_PS_BIT;
        assert!(pte_reserved_violation(ps, 3, nx_on));
        assert!(pte_reserved_violation(ps, 0, nx_on));
        assert!(!pte_reserved_violation(ps, 2, nx_on));
        assert!(!pte_reserved_violation(ps, 1, nx_on));
        // MBZ-high class: bits 51:MAXPHYADDR are reserved.
        let max36 = ReservedMode::new(36, true, true);
        assert!(!pte_reserved_violation(present_rw, 0, max36));
        assert!(pte_reserved_violation(present_rw | (1 << 36), 0, max36));
        assert!(pte_reserved_violation(present_rw | (1 << 51), 0, max36));
        assert!(!pte_reserved_violation(present_rw | (1 << 51), 0, nx_on));
        // PK class: bits 62:59 are MBZ while CR4.PKE=0.
        let pke_off = ReservedMode::new(52, true, false);
        assert!(!pte_reserved_violation(present_rw | (1 << 59), 0, nx_on));
        assert!(pte_reserved_violation(present_rw | (1 << 59), 0, pke_off));
        assert!(pte_reserved_violation(present_rw | (1 << 62), 0, pke_off));
        assert!(!pte_reserved_violation(present_rw | (1 << 62), 0, nx_on));
        // Not-present entries never count (reserved bits ignored).
        assert!(!pte_reserved_violation(ps & !1, 3, nx_off));
        assert!(!pte_reserved_violation(present_nx & !1, 0, nx_off));
        // No such paging level counts as a violation.
        assert!(pte_reserved_violation(present_rw, 4, nx_on));
    }

    #[test]
    fn rmbz_class_selftest_covers_all_three_classes() {
        // #36: the live `RMBZ ok=` gate folds this in, so a dropped class
        // (PS-at-L0 / MBZ-high / PK) fails e2e instead of passing silently.
        assert_eq!(RMBZ_CLASS_COUNT, 3);
        assert_eq!(rmbz_class_selftest(), RMBZ_CLASS_COUNT);
    }

    #[test]
    fn max_phyaddr_cpuid_decode_zero_is_36_and_clamps() {
        assert_eq!(max_phyaddr_from_cpuid(0), 36);
        assert_eq!(max_phyaddr_from_cpuid(36), 36);
        assert_eq!(max_phyaddr_from_cpuid(39), 39);
        assert_eq!(max_phyaddr_from_cpuid(52), 52);
        assert_eq!(max_phyaddr_from_cpuid(60), MAX_PHYADDR_LIMIT);
        assert_eq!(max_phyaddr_from_cpuid(0xffff_ff00), 36);
    }

    #[test]
    fn efer_nxe_decode_pins_live_bit() {
        // #139 note 1 (slice 34): the guest RMBZ line feeds live EFER
        // through this decode — pin the bit position host-side.
        assert!(efer_nxe_enabled(EFER_NXE_BIT));
        assert!(!efer_nxe_enabled(0));
        assert!(!efer_nxe_enabled(!EFER_NXE_BIT));
        assert!(efer_nxe_enabled(u64::MAX));
        assert_eq!(EFER_MSR, 0xC000_0080);
    }

    #[test]
    fn walk_full_leaf_raw_matches_flags_walk_and_feeds_rmbz() {
        // Slice 32 (guest RMBZ audit shape): raw walker returns the exact
        // leaf bits the flags walk decoded, plus the level the reserved
        // audit needs. Walk failures surface the same errors (no leaf).
        let virt: u64 = 0x1234;
        let mut pml4 = [0u64; 512];
        let mut pdpt = [0u64; 512];
        let mut pd = [0u64; 512];
        let mut pt = [0u64; 512];
        pml4[page_table_index(virt, 3).unwrap() as usize] =
            encode_table_entry(0x2000, K_RW).unwrap();
        pdpt[page_table_index(virt, 2).unwrap() as usize] =
            encode_table_entry(0x3000, K_RW).unwrap();
        pd[page_table_index(virt, 1).unwrap() as usize] = encode_table_entry(0x4000, K_RW).unwrap();
        let leaf = pte_encode(0x5000, K_RW) | (1 << 63);
        pt[page_table_index(virt, 0).unwrap() as usize] = leaf;
        let lookup = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(&pml4),
                0x2000 => Some(&pdpt),
                0x3000 => Some(&pd),
                0x4000 => Some(&pt),
                _ => None,
            }
        };
        let (phys_raw, raw, level) = walk_full_leaf_raw(0x1000, virt, lookup).unwrap();
        assert_eq!(level, 0);
        assert_eq!(raw, leaf);
        let (phys_flags, flags) = walk_full_leaf_flags(0x1000, virt, lookup).unwrap();
        assert_eq!(phys_raw, phys_flags);
        assert_eq!(flags, pte_decoded_flags(raw));
        // NX-enabled: legal leaf, zero violations; NX-disabled: one.
        assert_eq!(
            rmbz_count_violations(&[(raw, level)], ReservedMode::new(52, true, true)),
            0
        );
        assert_eq!(
            rmbz_count_violations(&[(raw, level)], ReservedMode::new(52, false, true)),
            1
        );
        // Large-page leaf reports its level (2) with the same phys.
        let virt_1g: u64 = 0x4000_1234;
        let mut pml4_1g = [0u64; 512];
        let mut pdpt_1g = [0u64; 512];
        pml4_1g[page_table_index(virt_1g, 3).unwrap() as usize] =
            encode_table_entry(0x2000, K_RW).unwrap();
        pdpt_1g[page_table_index(virt_1g, 2).unwrap() as usize] =
            encode_table_entry(0x4000_0000, K_RW).unwrap() | PTE_PS_BIT;
        let lookup_1g = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(&pml4_1g),
                0x2000 => Some(&pdpt_1g),
                _ => None,
            }
        };
        let (phys_1g, raw_1g, level_1g) = walk_full_leaf_raw(0x1000, virt_1g, lookup_1g).unwrap();
        assert_eq!(level_1g, 2);
        assert_eq!(phys_1g, walk_full(0x1000, virt_1g, lookup_1g).unwrap());
        assert_eq!(
            rmbz_count_violations(&[(raw_1g, level_1g)], ReservedMode::new(52, true, true)),
            0
        );
        // Two-leaf audit: clean + NX-disabled-violating = 1.
        assert_eq!(
            rmbz_count_violations(
                &[(raw_1g, level_1g), (raw, level)],
                ReservedMode::new(52, false, true)
            ),
            1
        );
        // Level-1 2M PS leaf reports level 1 with matching phys/flags.
        let virt_2m: u64 = 0x20_1234;
        let mut pml4_2m = [0u64; 512];
        let mut pdpt_2m = [0u64; 512];
        let mut pd_2m = [0u64; 512];
        pml4_2m[page_table_index(virt_2m, 3).unwrap() as usize] =
            encode_table_entry(0x2000, K_RW).unwrap();
        pdpt_2m[page_table_index(virt_2m, 2).unwrap() as usize] =
            encode_table_entry(0x3000, K_RW).unwrap();
        pd_2m[page_table_index(virt_2m, 1).unwrap() as usize] =
            encode_table_entry(0x20_0000, K_RW).unwrap() | PTE_PS_BIT;
        let lookup_2m = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(&pml4_2m),
                0x2000 => Some(&pdpt_2m),
                0x3000 => Some(&pd_2m),
                _ => None,
            }
        };
        let (phys_2m, raw_2m, level_2m) = walk_full_leaf_raw(0x1000, virt_2m, lookup_2m).unwrap();
        assert_eq!(level_2m, 1);
        assert_eq!(phys_2m, walk_full(0x1000, virt_2m, lookup_2m).unwrap());
        let (_, flags_2m) = walk_full_leaf_flags(0x1000, virt_2m, lookup_2m).unwrap();
        assert_eq!(flags_2m, pte_decoded_flags(raw_2m));
        assert_eq!(
            rmbz_count_violations(&[(raw_2m, level_2m)], ReservedMode::new(52, true, true)),
            0
        );
        // Reserved PS at PML4 (3) / PT (0) fails closed on both walkers.
        let mut pml4_ps = [0u64; 512];
        pml4_ps[page_table_index(virt, 3).unwrap() as usize] =
            encode_table_entry(0x2000, K_RW).unwrap() | PTE_PS_BIT;
        let lookup_ps3 = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(&pml4_ps),
                _ => None,
            }
        };
        assert_eq!(
            walk_full_leaf_raw(0x1000, virt, lookup_ps3),
            Err(WalkerError::NotPresent)
        );
        assert_eq!(
            walk_full_leaf_flags(0x1000, virt, lookup_ps3),
            Err(WalkerError::NotPresent)
        );
        let mut pml4_l0 = [0u64; 512];
        let mut pdpt_l0 = [0u64; 512];
        let mut pd_l0 = [0u64; 512];
        let mut pt_ps = [0u64; 512];
        pml4_l0[page_table_index(virt, 3).unwrap() as usize] =
            encode_table_entry(0x2000, K_RW).unwrap();
        pdpt_l0[page_table_index(virt, 2).unwrap() as usize] =
            encode_table_entry(0x3000, K_RW).unwrap();
        pd_l0[page_table_index(virt, 1).unwrap() as usize] =
            encode_table_entry(0x4000, K_RW).unwrap();
        pt_ps[page_table_index(virt, 0).unwrap() as usize] =
            encode_table_entry(0x5000, K_RW).unwrap() | PTE_PS_BIT;
        let lookup_ps0 = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(&pml4_l0),
                0x2000 => Some(&pdpt_l0),
                0x3000 => Some(&pd_l0),
                0x4000 => Some(&pt_ps),
                _ => None,
            }
        };
        assert_eq!(
            walk_full_leaf_raw(0x1000, virt, lookup_ps0),
            Err(WalkerError::NotPresent)
        );
        assert_eq!(
            walk_full_leaf_flags(0x1000, virt, lookup_ps0),
            Err(WalkerError::NotPresent)
        );
        // Not-present raw entries never count toward the violation total.
        assert_eq!(
            rmbz_count_violations(&[(raw & !1, level)], ReservedMode::new(52, false, true)),
            0
        );
        assert_eq!(
            rmbz_count_violations(&[], ReservedMode::new(52, true, true)),
            0
        );
        // Walk failure parity: unmapped virt fails on both walkers.
        assert!(walk_full_leaf_raw(0x1000, 0x9999_0000, lookup).is_err());
        assert!(walk_full_leaf_flags(0x1000, 0x9999_0000, lookup).is_err());
    }

    #[test]
    fn rmbz_audit_ok_fails_closed_on_viol_or_short_walks() {
        // Slice 36 viol-enforcement policy: ok only on full walks + viol=0.
        assert!(rmbz_audit_ok(2, 2, 0));
        assert!(rmbz_audit_ok(1, 1, 0));
        // Any violation fails closed even with full walks (enforced path).
        assert!(!rmbz_audit_ok(2, 2, 1));
        assert!(!rmbz_audit_ok(2, 2, 10));
        assert!(!rmbz_audit_ok(1, 1, 1));
        // Short walks fail closed even with viol=0 (existing walk rule).
        assert!(!rmbz_audit_ok(1, 2, 0));
        assert!(!rmbz_audit_ok(0, 2, 0));
        // Degenerate empty audit never reports ok.
        assert!(!rmbz_audit_ok(0, 0, 0));
    }

    #[test]
    fn clone_table_copies_verbatim_and_counts_present() {
        // S09 #42 slice 1: the copy is total — every status bit (A/D/G/PAT
        // alias) and PS survives so the owned frame is translation-identical.
        let mut src = [0u64; TABLE_ENTRIES];
        src[0] = pte_encode(0xA000, K_RW);
        src[7] = pte_encode(0xB000, K_RW) | (1 << 5) | (1 << 6) | (1 << 8);
        src[511] = pte_encode(0xC000, K_RW) | PTE_PS_BIT;
        let mut out = [0xDEAD_u64; TABLE_ENTRIES];
        assert_eq!(clone_table(&src, &mut out), 3);
        assert_eq!(out, src, "clone must be verbatim, status bits included");
        // Empty source copies zeros and reports none present.
        let empty = [0u64; TABLE_ENTRIES];
        let mut out2 = [0xCAFE_u64; TABLE_ENTRIES];
        assert_eq!(clone_table(&empty, &mut out2), 0);
        assert!(out2.iter().all(|&e| e == 0));
    }

    #[test]
    fn retarget_table_entry_preserves_flags_and_fails_closed() {
        // Present table pointer with W/U/PWT/A/NX status bits set.
        let pte =
            pte_encode(0x1234_5000, K_RW.union(PageFlags::USER)) | (1 << 4) | (1 << 5) | (1 << 63);
        let out = retarget_table_entry(pte, 0x9A000).unwrap();
        assert_eq!(pte_decoded_phys(out), 0x9A000);
        // Every non-address bit (PRESENT/W/U/PWT/A/NX, ignored lows) survives.
        assert_eq!(out & !PTE_ADDR_MASK, pte & !PTE_ADDR_MASK);
        assert_eq!(out & 1, 1);
        // Non-present entry is not a pointer.
        assert_eq!(retarget_table_entry(pte & !1, 0x9A000), None);
        // PS large-page leaves are never retargeted.
        assert_eq!(retarget_table_entry(pte | PTE_PS_BIT, 0x9A000), None);
        // Misaligned / above-PTE_ADDR_MASK child refuses (no silent truncate).
        assert_eq!(retarget_table_entry(pte, 0x9A001), None);
        assert_eq!(retarget_table_entry(pte, 1 << 52), None);
    }

    #[test]
    fn build_shadow_chain_relinks_one_path_preserving_translation() {
        let virt: u64 = 0x1234_5678_9000;
        assert!(is_canonical(virt));
        let mut pml4 = [0u64; TABLE_ENTRIES];
        let mut pdpt = [0u64; TABLE_ENTRIES];
        let mut pd = [0u64; TABLE_ENTRIES];
        let i3 = page_table_index(virt, 3).unwrap() as usize;
        let i2 = page_table_index(virt, 2).unwrap() as usize;
        let i1 = page_table_index(virt, 1).unwrap() as usize;
        pml4[i3] = encode_table_entry(0x2000, K_RW).unwrap();
        pdpt[i2] = encode_table_entry(0x3000, K_RW).unwrap();
        // 2 MiB PS leaf for the probe region (the USTACK case).
        pd[i1] = pte_encode(0x20_0000, K_RW.union(PageFlags::USER)) | PTE_PS_BIT;
        // Decoys in each source table must survive into the copies.
        pml4[5] = encode_table_entry(0x5000, K_RW).unwrap();
        pdpt[9] = encode_table_entry(0x6000, K_RW).unwrap();

        let lookup = |base: u64| -> Option<&[u64; TABLE_ENTRIES]> {
            match base {
                0x1000 => Some(&pml4),
                0x2000 => Some(&pdpt),
                0x3000 => Some(&pd),
                _ => None,
            }
        };

        let mut new_pml4 = [0u64; TABLE_ENTRIES];
        let mut new_pdpt = [0u64; TABLE_ENTRIES];
        let mut new_pd = [0u64; TABLE_ENTRIES];
        let chain = build_shadow_chain(
            0x1000,
            virt,
            true,
            lookup,
            OwnedFrame {
                base: 0x8000,
                table: &mut new_pml4,
            },
            OwnedFrame {
                base: 0x9000,
                table: &mut new_pdpt,
            },
            OwnedFrame {
                base: 0xA000,
                table: &mut new_pd,
            },
        )
        .unwrap();
        assert_eq!(chain.pml4_base, 0x8000);
        assert_eq!(chain.pdpt_base, 0x9000);
        assert_eq!(chain.pd_base, 0xA000);
        assert_eq!(chain.pd_index, i1);
        assert_eq!(chain.pd_leaf_before, pd[i1]);

        // The probe path now resolves through the kernel-owned frames with
        // identical flags (only the address field changed).
        assert_eq!(pte_decoded_phys(new_pml4[i3]), 0x9000);
        assert_eq!(pte_decoded_phys(new_pdpt[i2]), 0xA000);
        // S11 #57: the probe path promotes both table pointers to USER so a
        // CPL3 access to the USER leaves below is not masked at an upper
        // level. Every other flag is preserved verbatim.
        assert_eq!(
            new_pml4[i3] & !PTE_ADDR_MASK,
            (pml4[i3] & !PTE_ADDR_MASK) | PageFlags::USER.bits()
        );
        assert_eq!(
            new_pdpt[i2] & !PTE_ADDR_MASK,
            (pdpt[i2] & !PTE_ADDR_MASK) | PageFlags::USER.bits()
        );
        assert_ne!(new_pml4[i3] & PageFlags::USER.bits(), 0);
        assert_ne!(new_pdpt[i2] & PageFlags::USER.bits(), 0);
        // The PD leaf (2 MiB PS + USER) is preserved verbatim; decoys too.
        assert_eq!(new_pd[i1], pd[i1]);
        assert_eq!(new_pml4[5], pml4[5]);
        assert_eq!(new_pdpt[9], pdpt[9]);

        // Walking the shadow CR3 resolves the same physical address as firmware.
        let shadow_lookup = |base: u64| -> Option<&[u64; TABLE_ENTRIES]> {
            match base {
                0x8000 => Some(&new_pml4),
                0x9000 => Some(&new_pdpt),
                0xA000 => Some(&new_pd),
                _ => None,
            }
        };
        assert_eq!(
            walk_full(0x8000, virt, shadow_lookup).unwrap(),
            walk_full(0x1000, virt, lookup).unwrap()
        );
    }

    #[test]
    fn build_shadow_chain_fails_closed_on_bad_inputs() {
        let virt: u64 = 0x1234_5678_9000;
        let i3 = page_table_index(virt, 3).unwrap() as usize;
        let i2 = page_table_index(virt, 2).unwrap() as usize;
        let mut pml4 = [0u64; TABLE_ENTRIES];
        let mut pdpt = [0u64; TABLE_ENTRIES];
        let pd = [0u64; TABLE_ENTRIES];
        pml4[i3] = encode_table_entry(0x2000, K_RW).unwrap();
        pdpt[i2] = encode_table_entry(0x3000, K_RW).unwrap();
        let lookup = |base: u64| -> Option<&[u64; TABLE_ENTRIES]> {
            match base {
                0x1000 => Some(&pml4),
                0x2000 => Some(&pdpt),
                0x3000 => Some(&pd),
                _ => None,
            }
        };
        // Misaligned CR3 and misaligned output base both refuse first.
        assert_eq!(
            build_shadow_chain(
                0x1001,
                virt,
                false,
                lookup,
                OwnedFrame {
                    base: 0x8000,
                    table: &mut [0u64; TABLE_ENTRIES]
                },
                OwnedFrame {
                    base: 0x9000,
                    table: &mut [0u64; TABLE_ENTRIES]
                },
                OwnedFrame {
                    base: 0xA000,
                    table: &mut [0u64; TABLE_ENTRIES]
                },
            ),
            Err(WalkerError::MisalignedPhys)
        );
        // Non-canonical probe VA.
        assert_eq!(
            build_shadow_chain(
                0x1000,
                0x8000_0000_0000,
                false,
                lookup,
                OwnedFrame {
                    base: 0x8000,
                    table: &mut [0u64; TABLE_ENTRIES]
                },
                OwnedFrame {
                    base: 0x9000,
                    table: &mut [0u64; TABLE_ENTRIES]
                },
                OwnedFrame {
                    base: 0xA000,
                    table: &mut [0u64; TABLE_ENTRIES]
                },
            ),
            Err(WalkerError::NonCanonical)
        );
        // Missing PML4 (lookup miss).
        let none_lookup = |_base: u64| -> Option<&[u64; TABLE_ENTRIES]> { None };
        assert_eq!(
            build_shadow_chain(
                0x1000,
                virt,
                false,
                none_lookup,
                OwnedFrame {
                    base: 0x8000,
                    table: &mut [0u64; TABLE_ENTRIES]
                },
                OwnedFrame {
                    base: 0x9000,
                    table: &mut [0u64; TABLE_ENTRIES]
                },
                OwnedFrame {
                    base: 0xA000,
                    table: &mut [0u64; TABLE_ENTRIES]
                },
            ),
            Err(WalkerError::MissingTable)
        );
        // Cleared-PRESENT probe entry in the PML4.
        let mut pml4_bad = pml4;
        pml4_bad[i3] &= !1;
        let lookup_bad = |base: u64| -> Option<&[u64; TABLE_ENTRIES]> {
            match base {
                0x1000 => Some(&pml4_bad),
                0x2000 => Some(&pdpt),
                0x3000 => Some(&pd),
                _ => None,
            }
        };
        assert_eq!(
            build_shadow_chain(
                0x1000,
                virt,
                false,
                lookup_bad,
                OwnedFrame {
                    base: 0x8000,
                    table: &mut [0u64; TABLE_ENTRIES]
                },
                OwnedFrame {
                    base: 0x9000,
                    table: &mut [0u64; TABLE_ENTRIES]
                },
                OwnedFrame {
                    base: 0xA000,
                    table: &mut [0u64; TABLE_ENTRIES]
                },
            ),
            Err(WalkerError::NotPresent)
        );
        // PS leaf at the PDPT (1 GiB): no PD to copy.
        let mut pdpt_ps = pdpt;
        pdpt_ps[i2] |= PTE_PS_BIT;
        let lookup_ps = |base: u64| -> Option<&[u64; TABLE_ENTRIES]> {
            match base {
                0x1000 => Some(&pml4),
                0x2000 => Some(&pdpt_ps),
                0x3000 => Some(&pd),
                _ => None,
            }
        };
        assert_eq!(
            build_shadow_chain(
                0x1000,
                virt,
                false,
                lookup_ps,
                OwnedFrame {
                    base: 0x8000,
                    table: &mut [0u64; TABLE_ENTRIES]
                },
                OwnedFrame {
                    base: 0x9000,
                    table: &mut [0u64; TABLE_ENTRIES]
                },
                OwnedFrame {
                    base: 0xA000,
                    table: &mut [0u64; TABLE_ENTRIES]
                },
            ),
            Err(WalkerError::NotPresent)
        );
    }

    #[test]
    fn build_shadow_chain_composes_from_live_kernel_root() {
        // S09 #42 (REVIEW #868 Q2): a second chain built from the *live kernel
        // root* (the previous chain's PML4) must accumulate ownership and not
        // revert the first chain the way re-cloning firmware CR3 would.
        let va_a: u64 = (1 << 39) | (2 << 30) | (3 << 21) | 0x100;
        let va_b: u64 = (6 << 39) | (7 << 30) | (8 << 21) | 0x200;
        assert!(is_canonical(va_a) && is_canonical(va_b));
        let a3 = page_table_index(va_a, 3).unwrap() as usize;
        let a2 = page_table_index(va_a, 2).unwrap() as usize;
        let a1 = page_table_index(va_a, 1).unwrap() as usize;
        let b3 = page_table_index(va_b, 3).unwrap() as usize;
        let b2 = page_table_index(va_b, 2).unwrap() as usize;
        let b1 = page_table_index(va_b, 1).unwrap() as usize;
        assert_ne!(a3, b3, "composition case uses distinct top-level slots");

        // Firmware tables: two independent regions plus an untouched decoy.
        let mut pml4_fw = [0u64; TABLE_ENTRIES];
        let mut pdpt_a_fw = [0u64; TABLE_ENTRIES];
        let mut pd_a_fw = [0u64; TABLE_ENTRIES];
        let mut pdpt_b_fw = [0u64; TABLE_ENTRIES];
        let mut pd_b_fw = [0u64; TABLE_ENTRIES];
        pml4_fw[a3] = encode_table_entry(0x2000, K_RW).unwrap();
        pml4_fw[b3] = encode_table_entry(0x4000, K_RW).unwrap();
        pml4_fw[9] = encode_table_entry(0x6000, K_RW).unwrap();
        pdpt_a_fw[a2] = encode_table_entry(0x3000, K_RW).unwrap();
        pdpt_b_fw[b2] = encode_table_entry(0x5000, K_RW).unwrap();
        pd_a_fw[a1] = pte_encode(0x20_0000, K_RW.union(PageFlags::USER)) | PTE_PS_BIT;
        pd_b_fw[b1] = pte_encode(0x40_0000, K_RW.union(PageFlags::USER)) | PTE_PS_BIT;

        let lookup_fw = |base: u64| -> Option<&[u64; TABLE_ENTRIES]> {
            match base {
                0x1000 => Some(&pml4_fw),
                0x2000 => Some(&pdpt_a_fw),
                0x3000 => Some(&pd_a_fw),
                0x4000 => Some(&pdpt_b_fw),
                0x5000 => Some(&pd_b_fw),
                _ => None,
            }
        };

        // Chain A: firmware root -> owned region A.
        let mut pml4_a = [0u64; TABLE_ENTRIES];
        let mut pdpt_a = [0u64; TABLE_ENTRIES];
        let mut pd_a = [0u64; TABLE_ENTRIES];
        let chain_a = build_shadow_chain(
            0x1000,
            va_a,
            true,
            lookup_fw,
            OwnedFrame {
                base: 0x8000,
                table: &mut pml4_a,
            },
            OwnedFrame {
                base: 0x9000,
                table: &mut pdpt_a,
            },
            OwnedFrame {
                base: 0xA000,
                table: &mut pd_a,
            },
        )
        .unwrap();
        assert_eq!(pte_decoded_phys(pml4_a[a3]), 0x9000);
        assert_eq!(pte_decoded_phys(pdpt_a[a2]), 0xA000);

        // Chain B is built from A's root, not firmware: it must keep A's
        // ownership and add B's.
        let lookup_ab = |base: u64| -> Option<&[u64; TABLE_ENTRIES]> {
            match base {
                0x1000 => Some(&pml4_fw),
                0x2000 => Some(&pdpt_a_fw),
                0x3000 => Some(&pd_a_fw),
                0x4000 => Some(&pdpt_b_fw),
                0x5000 => Some(&pd_b_fw),
                0x8000 => Some(&pml4_a),
                0x9000 => Some(&pdpt_a),
                0xA000 => Some(&pd_a),
                _ => None,
            }
        };
        let mut pml4_b = [0u64; TABLE_ENTRIES];
        let mut pdpt_b = [0u64; TABLE_ENTRIES];
        let mut pd_b = [0u64; TABLE_ENTRIES];
        let chain_b = build_shadow_chain(
            chain_a.pml4_base,
            va_b,
            false,
            lookup_ab,
            OwnedFrame {
                base: 0xB000,
                table: &mut pml4_b,
            },
            OwnedFrame {
                base: 0xC000,
                table: &mut pdpt_b,
            },
            OwnedFrame {
                base: 0xD000,
                table: &mut pd_b,
            },
        )
        .unwrap();

        // A's top-level retarget survives verbatim (not reverted to firmware).
        assert_eq!(pml4_b[a3], pml4_a[a3]);
        assert_eq!(pte_decoded_phys(pml4_b[a3]), 0x9000);
        assert_ne!(pte_decoded_phys(pml4_b[a3]), 0x2000);
        // B's own path is newly owned.
        assert_eq!(pte_decoded_phys(pml4_b[b3]), 0xC000);
        assert_eq!(pte_decoded_phys(pdpt_b[b2]), 0xD000);

        // Both regions resolve identically through B's root: A via its owned
        // frames, B matching firmware. (lookup_all adds B's frames now that
        // the output borrows have ended.)
        let lookup_all = |base: u64| -> Option<&[u64; TABLE_ENTRIES]> {
            match base {
                0xB000 => Some(&pml4_b),
                0xC000 => Some(&pdpt_b),
                0xD000 => Some(&pd_b),
                _ => lookup_ab(base),
            }
        };
        assert_eq!(chain_b.pml4_base, 0xB000);
        assert_eq!(
            walk_full(0xB000, va_a, lookup_all).unwrap(),
            walk_full(0x8000, va_a, lookup_all).unwrap()
        );
        assert_eq!(
            walk_full(0xB000, va_b, lookup_all).unwrap(),
            walk_full(0x1000, va_b, lookup_all).unwrap()
        );
        // A's translation is unchanged from firmware under the extended root.
        assert_eq!(
            walk_full(0xB000, va_a, lookup_all).unwrap(),
            walk_full(0x1000, va_a, lookup_all).unwrap()
        );
    }

    #[test]
    fn build_shadow_chain_keeps_supervisor_upper_entries_when_not_promoted() {
        // S11 slice3s (REVIEW #997): the false path must not silently regress to
        // the old unconditional USER promotion. A supervisor/firmware chain
        // passes `false`, so the PML4+PDPT table-pointer entries keep U/S=0
        // (bit 2 clear) while a USER leaf and an unrelated decoy stay verbatim.
        let va: u64 = (1 << 39) | (2 << 30) | (3 << 21) | 0x100;
        assert!(is_canonical(va));
        let idx3 = page_table_index(va, 3).unwrap() as usize;
        let idx2 = page_table_index(va, 2).unwrap() as usize;
        let idx1 = page_table_index(va, 1).unwrap() as usize;

        let mut pml4_fw = [0u64; TABLE_ENTRIES];
        let mut pdpt_fw = [0u64; TABLE_ENTRIES];
        let mut pd_fw = [0u64; TABLE_ENTRIES];
        pml4_fw[idx3] = encode_table_entry(0x2000, K_RW).unwrap();
        // Decoy at a different top-level slot, untouched by the probe path.
        let decoy_pml4 = encode_table_entry(0x6000, K_RW).unwrap();
        pml4_fw[9] = decoy_pml4;
        pdpt_fw[idx2] = encode_table_entry(0x3000, K_RW).unwrap();
        // USER-leaf decoy: a USER 2MiB leaf that the promotion must not disturb.
        pd_fw[idx1] = pte_encode(0x20_0000, K_RW.union(PageFlags::USER)) | PTE_PS_BIT;

        let lookup = |base: u64| -> Option<&[u64; TABLE_ENTRIES]> {
            match base {
                0x1000 => Some(&pml4_fw),
                0x2000 => Some(&pdpt_fw),
                0x3000 => Some(&pd_fw),
                _ => None,
            }
        };

        let mut pml4 = [0u64; TABLE_ENTRIES];
        let mut pdpt = [0u64; TABLE_ENTRIES];
        let mut pd = [0u64; TABLE_ENTRIES];
        build_shadow_chain(
            0x1000,
            va,
            false,
            lookup,
            OwnedFrame {
                base: 0x8000,
                table: &mut pml4,
            },
            OwnedFrame {
                base: 0x9000,
                table: &mut pdpt,
            },
            OwnedFrame {
                base: 0xA000,
                table: &mut pd,
            },
        )
        .unwrap();

        // Retargeted upper entries are present and point at the owned frames,
        // but keep the supervisor U/S=0 flag (bit 2 clear, no USER bits).
        assert_eq!(pte_decoded_phys(pml4[idx3]), 0x9000);
        assert_eq!(pte_decoded_phys(pdpt[idx2]), 0xA000);
        for (name, entry) in [("PML4", pml4[idx3]), ("PDPT", pdpt[idx2])] {
            assert_eq!(
                entry & PageFlags::USER.bits(),
                0,
                "{name} table-pointer entry must stay U/S=0 on the false path"
            );
            assert_eq!(
                entry & 0x4,
                0,
                "{name} entry bit 2 (U/S) must be clear on the false path"
            );
        }
        // Decoys are copied verbatim; the USER-leaf still has USER set.
        assert_eq!(pml4[9], decoy_pml4, "unrelated PML4 decoy untouched");
        assert_eq!(pd[idx1], pd_fw[idx1], "USER-leaf decoy untouched");
        assert_ne!(pd[idx1] & PageFlags::USER.bits(), 0);
    }

    #[test]
    fn kernel_root_extend_accumulates_ownership() {
        // S09 #42 slice 2 (REVIEW #871 Risk 1): KernelRoot is the only way to
        // build a shadow chain, so the root can only be *extended* — never
        // re-seeded from firmware — and earlier retargets accumulate.
        let va_a: u64 = (1 << 39) | (2 << 30) | (3 << 21) | 0x100;
        let va_b: u64 = (6 << 39) | (7 << 30) | (8 << 21) | 0x200;
        assert!(is_canonical(va_a) && is_canonical(va_b));
        let a3 = page_table_index(va_a, 3).unwrap() as usize;
        let a2 = page_table_index(va_a, 2).unwrap() as usize;
        let a1 = page_table_index(va_a, 1).unwrap() as usize;
        let b3 = page_table_index(va_b, 3).unwrap() as usize;
        let b2 = page_table_index(va_b, 2).unwrap() as usize;
        let b1 = page_table_index(va_b, 1).unwrap() as usize;

        let mut pml4_fw = [0u64; TABLE_ENTRIES];
        let mut pdpt_a_fw = [0u64; TABLE_ENTRIES];
        let mut pd_a_fw = [0u64; TABLE_ENTRIES];
        let mut pdpt_b_fw = [0u64; TABLE_ENTRIES];
        let mut pd_b_fw = [0u64; TABLE_ENTRIES];
        pml4_fw[a3] = encode_table_entry(0x2000, K_RW).unwrap();
        pml4_fw[b3] = encode_table_entry(0x4000, K_RW).unwrap();
        pdpt_a_fw[a2] = encode_table_entry(0x3000, K_RW).unwrap();
        pdpt_b_fw[b2] = encode_table_entry(0x5000, K_RW).unwrap();
        pd_a_fw[a1] = pte_encode(0x20_0000, K_RW.union(PageFlags::USER)) | PTE_PS_BIT;
        pd_b_fw[b1] = pte_encode(0x40_0000, K_RW.union(PageFlags::USER)) | PTE_PS_BIT;

        let lookup_fw = |base: u64| -> Option<&[u64; TABLE_ENTRIES]> {
            match base {
                0x1000 => Some(&pml4_fw),
                0x2000 => Some(&pdpt_a_fw),
                0x3000 => Some(&pd_a_fw),
                0x4000 => Some(&pdpt_b_fw),
                0x5000 => Some(&pd_b_fw),
                _ => None,
            }
        };

        let mut root = KernelRoot::new(0x1000);
        assert_eq!(root.root(), 0x1000, "seeded from firmware CR3 exactly once");

        let mut pml4_a = [0u64; TABLE_ENTRIES];
        let mut pdpt_a = [0u64; TABLE_ENTRIES];
        let mut pd_a = [0u64; TABLE_ENTRIES];
        let chain_a = root
            .extend(
                va_a,
                false,
                lookup_fw,
                OwnedFrame {
                    base: 0x8000,
                    table: &mut pml4_a,
                },
                OwnedFrame {
                    base: 0x9000,
                    table: &mut pdpt_a,
                },
                OwnedFrame {
                    base: 0xA000,
                    table: &mut pd_a,
                },
            )
            .unwrap();
        assert_eq!(root.root(), 0x8000, "root advances to chain A");
        assert_eq!(chain_a.pml4_base, 0x8000);

        let lookup_ab = |base: u64| -> Option<&[u64; TABLE_ENTRIES]> {
            match base {
                0x1000 => Some(&pml4_fw),
                0x2000 => Some(&pdpt_a_fw),
                0x3000 => Some(&pd_a_fw),
                0x4000 => Some(&pdpt_b_fw),
                0x5000 => Some(&pd_b_fw),
                0x8000 => Some(&pml4_a),
                0x9000 => Some(&pdpt_a),
                0xA000 => Some(&pd_a),
                _ => None,
            }
        };
        let mut pml4_b = [0u64; TABLE_ENTRIES];
        let mut pdpt_b = [0u64; TABLE_ENTRIES];
        let mut pd_b = [0u64; TABLE_ENTRIES];
        let chain_b = root
            .extend(
                va_b,
                false,
                lookup_ab,
                OwnedFrame {
                    base: 0xB000,
                    table: &mut pml4_b,
                },
                OwnedFrame {
                    base: 0xC000,
                    table: &mut pdpt_b,
                },
                OwnedFrame {
                    base: 0xD000,
                    table: &mut pd_b,
                },
            )
            .unwrap();
        assert_eq!(root.root(), 0xB000, "root advances to chain B");
        assert_eq!(chain_b.pml4_base, 0xB000);

        // extend() always rebuilds from the live root, so A's retarget
        // survives instead of being reverted to firmware.
        assert_eq!(pml4_b[a3], pml4_a[a3]);
        assert_eq!(pte_decoded_phys(pml4_b[a3]), 0x9000);
        assert_ne!(pte_decoded_phys(pml4_b[a3]), 0x2000);
        // B's own path is newly owned.
        assert_eq!(pte_decoded_phys(pml4_b[b3]), 0xC000);
        assert_eq!(pte_decoded_phys(pdpt_b[b2]), 0xD000);
    }

    #[test]
    #[should_panic(expected = "live chain PDPT frame")]
    fn kernel_root_extend_tripwire_fires_on_live_chain_frame_reuse() {
        // S09 #42 slice3 (REVIEW #873 Finding 2 interim): reusing a frame the
        // immediately-previous extend returned as an output frame must trip the
        // tripwire instead of silently corrupting the live chain.
        let va_a: u64 = (1 << 39) | (2 << 30) | (3 << 21) | 0x100;
        let va_b: u64 = (6 << 39) | (7 << 30) | (8 << 21) | 0x200;
        let a3 = page_table_index(va_a, 3).unwrap() as usize;
        let a2 = page_table_index(va_a, 2).unwrap() as usize;
        let a1 = page_table_index(va_a, 1).unwrap() as usize;

        let mut pml4_fw = [0u64; TABLE_ENTRIES];
        let mut pdpt_fw = [0u64; TABLE_ENTRIES];
        let mut pd_fw = [0u64; TABLE_ENTRIES];
        pml4_fw[a3] = encode_table_entry(0x2000, K_RW).unwrap();
        pdpt_fw[a2] = encode_table_entry(0x3000, K_RW).unwrap();
        pd_fw[a1] = pte_encode(0x20_0000, K_RW.union(PageFlags::USER)) | PTE_PS_BIT;

        let mut root = KernelRoot::new(0x1000);

        let mut pml4_a = [0u64; TABLE_ENTRIES];
        let mut pdpt_a = [0u64; TABLE_ENTRIES];
        let mut pd_a = [0u64; TABLE_ENTRIES];
        let lookup_fw = |base: u64| -> Option<&[u64; TABLE_ENTRIES]> {
            match base {
                0x1000 => Some(&pml4_fw),
                0x2000 => Some(&pdpt_fw),
                0x3000 => Some(&pd_fw),
                _ => None,
            }
        };
        let chain_a = root
            .extend(
                va_a,
                false,
                lookup_fw,
                OwnedFrame {
                    base: 0x8000,
                    table: &mut pml4_a,
                },
                OwnedFrame {
                    base: 0x9000,
                    table: &mut pdpt_a,
                },
                OwnedFrame {
                    base: 0xA000,
                    table: &mut pd_a,
                },
            )
            .unwrap();
        assert_eq!(root.root(), 0x8000);
        assert_eq!(chain_a.pdpt_base, 0x9000);

        // Second extend reuses chain A's PDPT frame (0x9000) as an output; the
        // tripwire must fire before any table is written.
        let mut pml4_b = [0u64; TABLE_ENTRIES];
        let mut pdpt_b = [0u64; TABLE_ENTRIES];
        let mut pd_b = [0u64; TABLE_ENTRIES];
        let lookup_ab = |base: u64| -> Option<&[u64; TABLE_ENTRIES]> {
            match base {
                0x1000 => Some(&pml4_fw),
                0x2000 => Some(&pdpt_fw),
                0x3000 => Some(&pd_fw),
                0x8000 => Some(&pml4_a),
                0x9000 => Some(&pdpt_a),
                0xA000 => Some(&pd_a),
                _ => None,
            }
        };
        let _ = root.extend(
            va_b,
            false,
            lookup_ab,
            OwnedFrame {
                base: 0xB000,
                table: &mut pml4_b,
            },
            OwnedFrame {
                base: 0x9000,
                table: &mut pdpt_b,
            },
            OwnedFrame {
                base: 0xD000,
                table: &mut pd_b,
            },
        );
    }

    /// S09 #42 slice3 (board #43): `extend_alloc` pulls all six output frames
    /// for two successive chains from one `FrameAllocator` and they are all
    /// distinct — the allocator hands a frame out exactly once while it stays
    /// live, so an older chain's frames can never be reissued as a newer
    /// chain's output (the residual REVIEW #878 named). Both translations
    /// still resolve through the final root.
    #[test]
    fn kernel_root_extend_alloc_hands_out_disjoint_frames() {
        use baseos_boot_info::{MemoryKind, MemoryRegion};

        let va_a: u64 = (1 << 39) | (2 << 30) | (3 << 21) | 0x100;
        let va_b: u64 = (6 << 39) | (7 << 30) | (8 << 21) | 0x200;
        assert!(is_canonical(va_a) && is_canonical(va_b));
        let a2 = page_table_index(va_a, 2).unwrap() as usize;
        let b2 = page_table_index(va_b, 2).unwrap() as usize;
        let a3 = page_table_index(va_a, 3).unwrap() as usize;
        let b3 = page_table_index(va_b, 3).unwrap() as usize;

        // Firmware tables in low memory (kept out of the allocator's range).
        let mut fw_pml4 = [0u64; TABLE_ENTRIES];
        let mut fw_pdpt_a = [0u64; TABLE_ENTRIES];
        let mut fw_pd_a = [0u64; TABLE_ENTRIES];
        let mut fw_pdpt_b = [0u64; TABLE_ENTRIES];
        let mut fw_pd_b = [0u64; TABLE_ENTRIES];
        fw_pml4[page_table_index(va_a, 3).unwrap() as usize] =
            encode_table_entry(0x2000, K_RW).unwrap();
        fw_pml4[page_table_index(va_b, 3).unwrap() as usize] =
            encode_table_entry(0x4000, K_RW).unwrap();
        fw_pdpt_a[a2] = encode_table_entry(0x3000, K_RW).unwrap();
        fw_pdpt_b[b2] = encode_table_entry(0x5000, K_RW).unwrap();
        fw_pd_a[page_table_index(va_a, 1).unwrap() as usize] =
            pte_encode(0x20_0000, K_RW.union(PageFlags::USER)) | PTE_PS_BIT;
        fw_pd_b[page_table_index(va_b, 1).unwrap() as usize] =
            pte_encode(0x40_0000, K_RW.union(PageFlags::USER)) | PTE_PS_BIT;

        // Allocator over 8 high frames; output frames land at ALLOC_START + n*PAGE.
        const ALLOC_START: u64 = 0x10_0000;
        let mut boot = BootInfo::new();
        assert!(boot.push_region(MemoryRegion::new(ALLOC_START, 8, MemoryKind::Usable)));
        let mut fa = FrameAllocator::from_boot_info(&boot);
        assert_eq!(fa.free_pages(), 8);

        // Pre-size backing buffers so the resolver never resizes mid-call.
        let buffers: std::vec::Vec<Box<[u64; TABLE_ENTRIES]>> =
            (0..8).map(|_| Box::new([0u64; TABLE_ENTRIES])).collect();
        let idx_of = |base: u64| -> Option<usize> {
            if base < ALLOC_START || !(base - ALLOC_START).is_multiple_of(PAGE_SIZE) {
                return None;
            }
            let i = ((base - ALLOC_START) / PAGE_SIZE) as usize;
            (i < buffers.len()).then_some(i)
        };
        // Shared lookup reads firmware tables and (after A) A's owned frames.
        // resolve writes only the three fresh frames; the disjoint indices make
        // the shared immutable capture sound.
        let lookup = |base: u64| -> Option<&[u64; TABLE_ENTRIES]> {
            match base {
                0x1000 => Some(&fw_pml4),
                0x2000 => Some(&fw_pdpt_a),
                0x3000 => Some(&fw_pd_a),
                0x4000 => Some(&fw_pdpt_b),
                0x5000 => Some(&fw_pd_b),
                b => idx_of(b).map(|i| &*buffers[i]),
            }
        };
        let resolve = |base: u64| -> Option<*mut [u64; TABLE_ENTRIES]> {
            idx_of(base).map(|i| &*buffers[i] as *const [u64; TABLE_ENTRIES] as *mut _)
        };

        let mut root = KernelRoot::new(0x1000);
        let chain_a = root
            .extend_alloc(va_a, false, lookup, &mut fa, resolve)
            .expect("chain A from allocator frames");
        assert_eq!(fa.free_pages(), 5, "chain A consumed exactly 3 frames");
        let chain_b = root
            .extend_alloc(va_b, false, lookup, &mut fa, resolve)
            .expect("chain B from allocator frames");
        assert_eq!(fa.free_pages(), 2, "chain B consumed exactly 3 frames");
        assert_eq!(root.root(), chain_b.pml4_base);

        let frames = [
            chain_a.pml4_base,
            chain_a.pdpt_base,
            chain_a.pd_base,
            chain_b.pml4_base,
            chain_b.pdpt_base,
            chain_b.pd_base,
        ];
        for i in 0..frames.len() {
            for j in (i + 1)..frames.len() {
                assert_ne!(frames[i], frames[j], "allocator frames must be disjoint");
            }
        }

        // A's retarget survives through B's root; B's path is newly owned.
        assert_eq!(
            pte_decoded_phys(lookup(chain_b.pml4_base).unwrap()[a3]),
            chain_a.pdpt_base
        );
        assert_eq!(
            pte_decoded_phys(lookup(chain_b.pml4_base).unwrap()[b3]),
            chain_b.pdpt_base
        );

        // Both translations resolve identically through the extended root.
        assert_eq!(
            walk_full(root.root(), va_a, lookup).unwrap(),
            walk_full(0x1000, va_a, lookup).unwrap()
        );
        assert_eq!(
            walk_full(root.root(), va_b, lookup).unwrap(),
            walk_full(0x1000, va_b, lookup).unwrap()
        );

        // The allocator must never re-issue a live chain frame.
        while let Some(base) = fa.alloc(1) {
            assert!(
                !frames.contains(&base),
                "live chain frame re-issued: {base:#x}"
            );
        }
    }

    /// S09 #42 slice3 (board #43) fail-closed: every `extend_alloc` failure
    /// returns the frames it took and leaves the root untouched — an allocator
    /// refusal, an unmappable frame, and a walker refusal all restore the free
    /// count exactly.
    #[test]
    fn kernel_root_extend_alloc_fails_closed_and_returns_frames() {
        use baseos_boot_info::{MemoryKind, MemoryRegion};

        let va_a: u64 = (1 << 39) | (2 << 30) | (3 << 21) | 0x100;
        let mut fw_pml4 = [0u64; TABLE_ENTRIES];
        let mut fw_pdpt = [0u64; TABLE_ENTRIES];
        let mut fw_pd = [0u64; TABLE_ENTRIES];
        fw_pml4[page_table_index(va_a, 3).unwrap() as usize] =
            encode_table_entry(0x2000, K_RW).unwrap();
        fw_pdpt[page_table_index(va_a, 2).unwrap() as usize] =
            encode_table_entry(0x3000, K_RW).unwrap();
        fw_pd[page_table_index(va_a, 1).unwrap() as usize] =
            pte_encode(0x20_0000, K_RW.union(PageFlags::USER)) | PTE_PS_BIT;
        let lookup = |base: u64| -> Option<&[u64; TABLE_ENTRIES]> {
            match base {
                0x1000 => Some(&fw_pml4),
                0x2000 => Some(&fw_pdpt),
                0x3000 => Some(&fw_pd),
                _ => None,
            }
        };

        const ALLOC_START: u64 = 0x10_0000;

        // (a) Too few frames: the third alloc fails; the first two are returned.
        let mut boot2 = BootInfo::new();
        assert!(boot2.push_region(MemoryRegion::new(ALLOC_START, 2, MemoryKind::Usable)));
        let mut fa2 = FrameAllocator::from_boot_info(&boot2);
        let mut root = KernelRoot::new(0x1000);
        assert_eq!(
            root.extend_alloc(va_a, false, lookup, &mut fa2, |_| None),
            Err(OwnedExtendError::FrameAlloc)
        );
        assert_eq!(fa2.free_pages(), 2, "partial FrameAlloc frames returned");
        assert_eq!(root.root(), 0x1000, "failed extend must not advance root");

        // (b) Resolver cannot map a frame: all three allocated frames returned.
        let mut boot8 = BootInfo::new();
        assert!(boot8.push_region(MemoryRegion::new(ALLOC_START, 8, MemoryKind::Usable)));
        let mut fa8 = FrameAllocator::from_boot_info(&boot8);
        assert_eq!(
            root.extend_alloc(va_a, false, lookup, &mut fa8, |_| None),
            Err(OwnedExtendError::UnmappableFrame)
        );
        assert_eq!(fa8.free_pages(), 8, "unmappable frames returned");
        assert_eq!(root.root(), 0x1000);

        // (c) Walker refusal after a successful alloc/resolve: frames returned.
        let mut buf0 = [0u64; TABLE_ENTRIES];
        let mut buf1 = [0u64; TABLE_ENTRIES];
        let mut buf2 = [0u64; TABLE_ENTRIES];
        let mut n = 0u8;
        let resolve_ok = |_: u64| -> Option<*mut [u64; TABLE_ENTRIES]> {
            let p = match n {
                0 => &mut buf0 as *mut [u64; TABLE_ENTRIES],
                1 => &mut buf1 as *mut [u64; TABLE_ENTRIES],
                _ => &mut buf2 as *mut [u64; TABLE_ENTRIES],
            };
            n += 1;
            Some(p)
        };
        assert_eq!(
            root.extend_alloc(va_a, false, |_| None, &mut fa8, resolve_ok),
            Err(OwnedExtendError::Walk(WalkerError::MissingTable))
        );
        assert_eq!(fa8.free_pages(), 8, "walk-refused frames returned");
        assert_eq!(root.root(), 0x1000);
    }
}
