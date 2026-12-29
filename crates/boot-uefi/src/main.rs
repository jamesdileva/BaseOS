//! S01 UEFI guest: emits the serial-marker contract on COM1, fills a
//! [`baseos_boot_info::BootInfo`] from UEFI `GetMemoryMap` plus the GOP
//! framebuffer, prints the [`baseos_boot_info::write_boot_summary`] debug
//! summary, crosses `ExitBootServices`, then transfers the handoff to
//! [`baseos_kernel::kernel_entry`] and the S02 GDT/IDT/`#DE` bring-up.
//!
//! Minimal `no_std` UEFI application (`efi_main`): it parses the raw
//! `EFI_SYSTEM_TABLE`/`EFI_BOOT_SERVICES` tables with fixed byte offsets
//! (no `uefi` crate — dependency-free slice), calls `GetMemoryMap` into a
//! static 16 KiB buffer (retrying through an `AllocatePool` overflow buffer
//! on `EFI_BUFFER_TOO_SMALL`), locates the Graphics Output Protocol via
//! `LocateProtocol`, fills `BootInfo` via
//! [`baseos_boot_info::BootInfo::fill_from_raw_descriptors`] /
//! [`baseos_boot_info::BootInfo::fill_from_gop_mode`], reports the result
//! on COM1, exits boot services (map-key retry on `EFI_INVALID_PARAMETER`),
//! and enters the kernel. `tools/qemu/boot-uefi.ps1` builds this for
//! `x86_64-unknown-uefi`, boots OVMF, and asserts the marker plus the
//! `BOOTINFO valid=1`, `MEMMAP ok=1`, `FB present=1`, `GOP ok=1`,
//! `EBS ok=1`, `KERNEL ok=1`, `FRAMEALLOC ok=1`, `PAGING ok=1`, `PERM ok=1`,
//! `PERMAUDIT ok=1`, `PERMAUDIT2 ok=1`, `RMBZ ok=1`, `USER ok=1`, `PFUS ok=1`,
//! summary lines in the serial capture. The `MEMMAP` line also carries
//! `map_size`/`desc_size` for the 16 KiB + 4 KiB budget baseline (#59a).

#![cfg_attr(not(test), no_main)]
#![cfg_attr(not(test), no_std)]
// SAFETY (unsafe boundary, per `docs/coding-conventions.md`): `hlt` and raw
// UEFI table/service-pointer dereference have no safe equivalent in a
// `no_std` guest, so they live in this smallest possible hardware boundary
// behind the safe wrappers below (`fill_boot_info`, `com1_emit`). Port I/O
// (`in`/`out`) lives only in `kernel::uart` (S05 slice 8 unify): the guest
// calls `kernel::uart::{uart_init, com1_write_byte}` (safe wrappers over
// private `outb`/`inb` bodies). Tested end-to-end by
// `tools/qemu/boot-uefi.ps1` (OVMF boot asserts the marker and the BOOTINFO
// summary in the QEMU serial capture).
#![allow(unsafe_code)]

use baseos_boot_info::{
    rsdp_from_config_tables, write_boot_summary, write_str, write_u64_dec, write_u64_hex, BootInfo,
    CONFIG_TABLE_ENTRY_SIZE,
};
#[cfg(not(test))]
use baseos_kernel::block::{
    bench_random_reads_with, run_block_proof, run_block_proof_with, write_block_lat_line,
    write_block_line, write_block_thru_line, BlockError, RamDisk, RequestOp, BLOCK_SIZE,
    PROOF_BLOCKS, RANDOM_BENCH_READS, RANDOM_LBA_SEED,
};
use baseos_kernel::block::{BlockProof, RandomReadBench};
#[cfg(not(test))]
use baseos_kernel::cpu::{
    cli, empty_tsc_pair, read_tsc_fenced, switch_sample_delta, tsc_delta, tsc_ticks_to_nanos,
    warm_tsc,
};
use baseos_kernel::cpu::{
    cr3_pml4_base, cr4_la57_enabled, cr4_pke_enabled, efer_nxe_enabled, read_cr3, read_cr4,
    read_efer, tsc_per_ms_from_window, write_cr3, IrqGuard,
};
use baseos_kernel::cpu::{
    install_user_code_program, map_user_code_beside_stack_from_root, user_stack_alloc_frames,
    user_stack_install_store_flush, UserCodeEntryError, USER_STACK_MAP_FLAGS, USER_STACK_PAGES,
};
use baseos_kernel::cpu::{
    user_code_base, user_stack_base, user_stack_walk_report, UserStackWalkOutcome,
};
use baseos_kernel::frame_alloc::FrameAllocator;
use baseos_kernel::kernel_entry;
use baseos_kernel::latency::{LatencySamples, LatencyStats};
#[cfg(not(test))]
use baseos_kernel::net::{
    find_nic, measure_service_cost, nic_irq_prepare, nic_irq_quiesce, nic_irq_target,
    pci_interrupt_line, pci_interrupt_pin, read_nic_identity, reset_device, run_loopback_burst,
    run_loopback_irq_burst, run_loopback_probe, run_rx_disabled_drop, run_wire_loss_probe,
    write_nic_line, MacAddress, NicBringupError, NicDiscoveryError, NicIdentity, NicIrqError,
    NicIrqLiveWait, NicRingSpec, LOOPBACK_FRAME_DST, NIC_RX_FLUSH_SETTLE_MS,
    NIC_WIRE_RX_HARD_POLLS, PCI_INTERRUPT_LINE_OFFSET,
};
#[cfg(not(test))]
use baseos_kernel::nvme::{
    bring_up_admin, byte_phys_reader, create_io_commands, disable_controller, discover, find_mcfg,
    find_nvme, identify_controller_sqe, identify_fixture, identify_namespace_sqe,
    measure_io_submits, parse_identify_controller, parse_identify_namespace, pci_vendor_id,
    read_controller_cap, read_sqe, write_mcfg_line, write_nvme_line, write_sqe,
    zero_admin_queue_frames, AcpiError, AdminQueue, AdminQueueGeometry, Bdf, ConfigShim, Ecam,
    EcamWindow, EcamWindowReader, IdentityPhys, IdentityReadPhys, IoQueue, IoQueueGeometry,
    IoQueueId, MmioWindowReader, NamespaceId, RegisterShim, ECAM_BUS_STRIDE, NVME_CC_IOCQES_4,
    NVME_CC_IOSQES_6, NVME_ENABLE_POLLS, PCI_BAR0_OFFSET, PCI_CLASS_OFFSET, PCI_VENDOR_OFFSET,
    RSDP_V2_LEN,
};
use baseos_kernel::nvme::{
    IdentifyController, IdentifyNamespace, IoBench, NvmeError, NvmeFunction,
};
use baseos_kernel::page_table::{
    guard_selftest, max_phyaddr_from_cpuid, page_table_index, perm_selftest,
    pte_reserved_violation, rmbz_audit_ok, rmbz_class_selftest, rmbz_count_violations,
    split_2m_leaf_fill, table_base_in_boot_map, user_isolation_selftest, walk_full,
    walk_full_leaf_flags, walk_full_leaf_raw, walk_step, KernelRoot, ReservedMode, WalkerError,
    PAGE_OFFSET_MASK, PAGE_SIZE, PTE_ADDR_MASK, PTE_PS_BIT, RMBZ_CLASS_COUNT,
};
#[cfg(not(test))]
use baseos_kernel::page_table::{IdentityReadWindow, IdentityWindow};
use baseos_kernel::process::{
    IpcError, ProcessState, ProcessTable, Resource, ResourceKind, MAX_MESSAGES,
};
use baseos_kernel::sched::{Scheduler, QUANTUM_TICKS};
use baseos_kernel::thread::check_jump_entry;
use baseos_kernel::thread::entry_as_func;
use baseos_kernel::thread::jump_rsp_refuses;
#[cfg(not(test))]
use baseos_kernel::thread::jump_to_thread_stack;
#[cfg(not(test))]
use baseos_kernel::thread::swap_stacks_via_slots;
#[cfg(not(test))]
use baseos_kernel::thread::{callee_saved_survives, rbp_preserved, run_on_thread_stack_with_save};
#[cfg(not(test))]
use baseos_kernel::thread::{
    callee_saved_survives_via_slots, callee_saved_survives_with_save, rbp_preserved_via_slots,
    rbp_preserved_with_save,
};
use baseos_kernel::thread::{run_on_thread_stack, swap_target, Thread, ThreadState};
#[cfg(not(test))]
use baseos_kernel::timer::wait_pit_ms;
use baseos_kernel::uart::{com1_write_byte, uart_init, write_ustack_report};
use baseos_kernel::user_supervisor_fetch_target;
use baseos_serial_marker::write_marker;
#[cfg(not(test))]
use core::panic::PanicInfo;
#[cfg(not(test))]
use core::sync::atomic::{AtomicBool, Ordering};
use core::{arch::asm, convert::Infallible};

/// Byte offset of `BootServices` in `EFI_SYSTEM_TABLE` on x86-64
/// (header 24 + vendor 8 + revision 4 + pad 4 + six handles/pointers 48 +
/// `RuntimeServices` 8 = 96).
const SYSTEM_TABLE_BOOT_SERVICES_OFF: usize = 96;
/// Byte offset of `NumberOfTableEntries` in `EFI_SYSTEM_TABLE` (after the
/// `BootServices` pointer at +96, 8 bytes = 104).
const SYSTEM_TABLE_NUM_TABLES_OFF: usize = 104;
/// Byte offset of the `ConfigurationTable` array pointer in
/// `EFI_SYSTEM_TABLE` (after `NumberOfTableEntries` = 112).
const SYSTEM_TABLE_CONFIG_TABLE_OFF: usize = 112;
/// Upper bound on configuration-table entries we will scan. The firmware
/// table is small (a handful of entries); the cap keeps a corrupt count from
/// turning into a huge `from_raw_parts` slice pre-EBS.
const MAX_CONFIG_TABLES: usize = 1024;
/// Expected `EFI_TABLE_HEADER.Signature` for the system table (`"IBI SYST"`
/// little-endian: 0x5453595320494249). Checked before any offset deref so a
/// stale/non-UEFI pointer fails closed instead of mis-parsing (review #29
/// risk 3).
const SYSTEM_TABLE_SIGNATURE: u64 = 0x5453_5953_2049_4249;
/// Byte offset of `GetMemoryMap` in `EFI_BOOT_SERVICES`
/// (header 24 + `RaiseTPL`/`RestoreTPL`/`AllocatePages`/`FreePages` 32 = 56).
const BOOT_SERVICES_GET_MEMORY_MAP_OFF: usize = 56;
/// Byte offset of `AllocatePool` in `EFI_BOOT_SERVICES` (header 24 +
/// `RaiseTPL`/`RestoreTPL`/`AllocatePages`/`FreePages`/`GetMemoryMap`
/// 40 = 64). Used only by the `EFI_BUFFER_TOO_SMALL` map-retry dance.
const BOOT_SERVICES_ALLOCATE_POOL_OFF: usize = 64;
/// Byte offset of `LocateProtocol` in `EFI_BOOT_SERVICES` (header 24 + the
/// 37 preceding function pointers/reserved slots through
/// `LocateHandleBuffer`, 8 bytes each = 320).
const BOOT_SERVICES_LOCATE_PROTOCOL_OFF: usize = 320;
/// Byte offset of `ExitBootServices` in `EFI_BOOT_SERVICES` (header 24 +
/// the 25 preceding function pointers/reserved slots through
/// `UnloadImage`, 8 bytes each = 232). Verified against the UEFI spec table
/// layout (RaiseTPL at 24 … ExitBootServices after UnloadImage).
const BOOT_SERVICES_EXIT_BOOT_SERVICES_OFF: usize = 232;
/// `EFI_INVALID_PARAMETER` (bit 63 set + code 2): the map key from the last
/// `GetMemoryMap` is stale — the UEFI-mandated signal to refresh the key
/// and retry `ExitBootServices` once before failing closed.
const EFI_INVALID_PARAMETER: usize = 0x8000_0000_0000_0002;
/// `EFI_BUFFER_TOO_SMALL` (bit 63 set + code 5): `GetMemoryMap`'s signal
/// that the caller buffer is undersized — `MemoryMapSize` then holds the
/// required size (the input to the pool-retry dance).
const EFI_BUFFER_TOO_SMALL: usize = 0x8000_0000_0000_0005;
/// `EfiLoaderData` (type 2): pool type for the map overflow buffer —
/// reclaimable after `ExitBootServices`, never freed before it (FreePool
/// would invalidate the map key).
const EFI_LOADER_DATA: u32 = 2;
/// Bounded `GetMemoryMap` attempts in the buffer-too-small dance (initial
/// static call + pool retries). Each `AllocatePool` perturbs the map, so the
/// next call may report `EFI_BUFFER_TOO_SMALL` again — give up with the
/// raw status after this many calls instead of looping forever.
const GET_MAP_MAX_ATTEMPTS: usize = 4;
/// Slack appended to the `EFI_BUFFER_TOO_SMALL` required size when sizing
/// the `AllocatePool` overflow buffer: the allocation itself perturbs the
/// map (a free region may split and add a descriptor), so a buffer sized at
/// exactly `MemoryMapSize` can undershoot on the very next call. 4 KiB
/// covers ~85 extra 48-byte descriptors of headroom; the bounded
/// [`GET_MAP_MAX_ATTEMPTS`] loop still fails closed if firmware outgrows it.
const GET_MAP_POOL_SLACK: usize = 4096;
/// Synthetic failure `status` for structural/internal errors that have no
/// raw `EFI_STATUS` (slot load failed, GOP located but `Mode`/`Info` unusable,
/// `fill_from_gop_mode` rejected, descriptor layout invalid). Printed as
/// `0xffffffffffffffff` so serial never shows the contradictory
/// `ok=0 status=0x0` pair (agent-b #5 nit): any other status is a genuine
/// firmware `EFI_STATUS` and `0x0` only ever accompanies `ok=1`.
const STRUCTURAL_FAIL: usize = usize::MAX;
/// `EFI_GRAPHICS_OUTPUT_PROTOCOL_GUID` (`9042a9de-23dc-4a38-96fb-7aded080516a`)
/// as a raw `EFI_GUID` (mixed-endian: `Data1`/`Data2`/`Data3` little-endian,
/// `Data4` byte array).
const GOP_GUID: [u8; 16] = [
    0xDE, 0xA9, 0x42, 0x90, 0xDC, 0x23, 0x38, 0x4A, 0x96, 0xFB, 0x7A, 0xDE, 0xD0, 0x80, 0x51, 0x6A,
];
/// Byte offset of `Mode` in `EFI_GRAPHICS_OUTPUT_PROTOCOL`
/// (`QueryMode`/`SetMode`/`Blt` 24 = 24).
const GOP_MODE_OFF: usize = 24;
/// Byte offset of `Info` in `EFI_GRAPHICS_OUTPUT_PROTOCOL_MODE`
/// (`MaxMode`/`Mode` 8).
const GOP_MODE_INFO_OFF: usize = 8;
/// Byte offset of `SizeOfInfo` in `EFI_GRAPHICS_OUTPUT_PROTOCOL_MODE`
/// (after `Info` pointer, 8-aligned).
const GOP_MODE_SIZE_OF_INFO_OFF: usize = 16;
/// Byte offset of `FrameBufferBase` in `EFI_GRAPHICS_OUTPUT_PROTOCOL_MODE`
/// (after `SizeOfInfo`).
const GOP_MODE_FB_BASE_OFF: usize = 24;
/// Byte offset of `FrameBufferSize` in `EFI_GRAPHICS_OUTPUT_PROTOCOL_MODE`
/// (after `FrameBufferBase`).
const GOP_MODE_FB_SIZE_OFF: usize = 32;
/// Minimum `EFI_GRAPHICS_OUTPUT_MODE_INFORMATION` size we parse
/// (through `PixelsPerScanLine` at +32, 4 bytes = 36).
const GOP_INFO_MIN: usize = 36;

/// Capacity of [`MEMMAP_BUF`].
const MEMMAP_BUF_LEN: usize = 16384;

/// Raw `GetMemoryMap` scratch: 16 KiB holds ~340 descriptors at the usual
/// 48-byte stride; QEMU/OVMF reports far fewer. Static (not stack) so the
/// boot stack stays small; local-only to the single-threaded boot path.
/// On `EFI_BUFFER_TOO_SMALL` the dance retries into an `AllocatePool`
/// overflow buffer instead of growing this static.
static mut MEMMAP_BUF: [u8; MEMMAP_BUF_LEN] = [0; MEMMAP_BUF_LEN];

/// COM1 byte sink matching the `write_marker` / `write_boot_summary`
/// callback style (infallible: UART polling cannot fail).
///
/// S05 slice 8 UART unify: safe delegation to `kernel::uart::com1_write_byte`
/// (raw `in`/`out` lives only in `kernel::uart::outb`/`inb` now; the guest
/// holds no port-I/O `unsafe`). COM1 was initialized via `kernel::uart::uart_init`
/// once in `efi_main` before any emission; single-threaded boot owns the UART.
fn com1_emit(byte: u8) -> Result<(), Infallible> {
    com1_write_byte(byte);
    Ok(())
}

/// Raw `ExitBootServices` signature (x86-64 UEFI = `efiapi` calling
/// convention): `(ImageHandle, MapKey) -> EFI_STATUS`.
type ExitBootServicesFn = unsafe extern "efiapi" fn(*const (), usize) -> usize;

/// Load the `ExitBootServices` entry point from the raw system table.
///
/// # Safety
/// Same contract as [`load_get_memory_map`]: live `EFI_SYSTEM_TABLE`,
/// signature-gated via [`load_boot_services`], null-slot fails closed.
unsafe fn load_exit_boot_services(system_table: *const u8) -> Option<ExitBootServicesFn> {
    let boot_services = load_boot_services(system_table)?;
    let slot = (boot_services.add(BOOT_SERVICES_EXIT_BOOT_SERVICES_OFF) as *const *const ())
        .read_unaligned();
    if slot.is_null() {
        return None;
    }
    Some(core::mem::transmute::<*const (), ExitBootServicesFn>(slot))
}

/// Raw `GetMemoryMap` signature (x86-64 UEFI = `efiapi` calling convention).
type GetMemoryMapFn = unsafe extern "efiapi" fn(
    *mut usize, // MemoryMapSize (in/out bytes)
    *mut u8,    // Buffer
    *mut usize, // MapKey (out)
    *mut usize, // DescriptorSize (out)
    *mut u32,   // DescriptorVersion (out)
) -> usize;

/// Load the `EFI_BOOT_SERVICES` pointer from the raw system table.
///
/// # Safety
/// `system_table` must point to a live `EFI_SYSTEM_TABLE` or be null;
/// validates the header signature before reading `BootServices` at the
/// fixed x86-64 offset. Returns `None` on null input, a signature
/// mismatch, or a null `BootServices` pointer instead of dereferencing
/// them (shared fail-loud gate for `GetMemoryMap` and `LocateProtocol`).
unsafe fn load_boot_services(system_table: *const u8) -> Option<*const u8> {
    if system_table.is_null() {
        return None;
    }
    let sig = (system_table as *const u64).read_unaligned();
    if sig != SYSTEM_TABLE_SIGNATURE {
        return None;
    }
    let boot_services = (system_table.add(SYSTEM_TABLE_BOOT_SERVICES_OFF) as *const *const u8)
        .read_unaligned()
        .cast::<u8>();
    if boot_services.is_null() {
        return None;
    }
    Some(boot_services)
}

/// Load the `GetMemoryMap` entry point from the raw system table.
///
/// # Safety
/// `system_table` must point to a live `EFI_SYSTEM_TABLE`; validates the
/// header signature (via [`load_boot_services`]), then reads the
/// `GetMemoryMap` slot at its fixed offset. Returns `None` on null links
/// or a signature mismatch instead of dereferencing them.
unsafe fn load_get_memory_map(system_table: *const u8) -> Option<GetMemoryMapFn> {
    let boot_services = load_boot_services(system_table)?;
    let slot =
        (boot_services.add(BOOT_SERVICES_GET_MEMORY_MAP_OFF) as *const *const ()).read_unaligned();
    if slot.is_null() {
        return None;
    }
    Some(core::mem::transmute::<*const (), GetMemoryMapFn>(slot))
}

/// Raw `AllocatePool` signature (x86-64 UEFI = `efiapi` calling convention):
/// `(PoolType, Size, Buffer) -> EFI_STATUS`.
type AllocatePoolFn = unsafe extern "efiapi" fn(u32, usize, *mut *mut u8) -> usize;

/// Load the `AllocatePool` entry point from the raw system table.
///
/// # Safety
/// Same contract as [`load_get_memory_map`]: live `EFI_SYSTEM_TABLE`,
/// signature-gated, null-slot fails closed. Only loaded once the
/// `EFI_BUFFER_TOO_SMALL` dance needs it, so boot-services fakes sized for
/// `GetMemoryMap` alone (all pre-dance host tests) never reach this slot.
unsafe fn load_allocate_pool(system_table: *const u8) -> Option<AllocatePoolFn> {
    let boot_services = load_boot_services(system_table)?;
    let slot =
        (boot_services.add(BOOT_SERVICES_ALLOCATE_POOL_OFF) as *const *const ()).read_unaligned();
    if slot.is_null() {
        return None;
    }
    Some(core::mem::transmute::<*const (), AllocatePoolFn>(slot))
}

/// Raw `LocateProtocol` signature (x86-64 UEFI = `efiapi` calling convention).
type LocateProtocolFn = unsafe extern "efiapi" fn(
    *const u8,    // Protocol (EFI_GUID*)
    *const u8,    // Registration (VOID*, always null here)
    *mut *mut u8, // Interface (VOID**)
) -> usize;

/// Load the `LocateProtocol` entry point from the raw system table.
///
/// # Safety
/// Same contract as [`load_get_memory_map`]: live `EFI_SYSTEM_TABLE`,
/// signature-gated, null-slot fails closed.
unsafe fn load_locate_protocol(system_table: *const u8) -> Option<LocateProtocolFn> {
    let boot_services = load_boot_services(system_table)?;
    let slot =
        (boot_services.add(BOOT_SERVICES_LOCATE_PROTOCOL_OFF) as *const *const ()).read_unaligned();
    if slot.is_null() {
        return None;
    }
    Some(core::mem::transmute::<*const (), LocateProtocolFn>(slot))
}

/// Call `GetMemoryMap` and fill `info`, escalating through an
/// `AllocatePool` overflow buffer on `EFI_BUFFER_TOO_SMALL`.
///
/// Returns `(ok, status, pushed, total, map_key, map_size, desc_size)`:
/// `ok` is true only when the firmware call succeeded; `status` is the raw
/// `EFI_STATUS`; `pushed` is the number of regions stored (0 on failure);
/// `total` is the firmware descriptor count (`map_size / desc_size`, 0 on
/// failure); `map_key` is the opaque key [`ExitBootServices`] will validate
/// (0 on failure — never pass a zero key to EBS); `map_size`/`desc_size` are
/// the raw byte size and descriptor stride from the last `GetMemoryMap`
/// call (0/0 when no call ran) so serial can baseline them against the
/// 16 KiB + 4 KiB budget (#59a/#7). `pushed < total` means the 128-entry
/// inline map truncated the firmware map — reported on serial as
/// `truncated=1` so e2e fails loudly (review #29 risk 1). Never panics; a
/// failure still leaves `info` valid-but-empty so the serial summary stays
/// diagnosable. Structural failures (slot load, `desc_size < 40`, oversized
/// map) report `status = `[`STRUCTURAL_FAIL`] instead of a misleading `0x0`
/// (agent-b #5 nit: `ok=0 status=0x0` reads as "status succeeded, result
/// failed").
///
/// Buffer-too-small dance (review #29 risk 2, closed this slice): the first
/// call targets the static 16 KiB; on [`EFI_BUFFER_TOO_SMALL`] the firmware
/// reports the required size and the loop escalates to an `AllocatePool`
/// overflow buffer of `required + GET_MAP_POOL_SLACK`, bounded by
/// [`GET_MAP_MAX_ATTEMPTS`] (each allocation perturbs the map, so the next
/// call may overflow again — exhaustion returns the last raw status).
/// Agent-b #51 invariants: (1) every `AllocatePool` happens BEFORE the final
/// successful `GetMemoryMap`, and `efi_main` runs GOP `LocateProtocol`
/// before this function, so nothing allocates between the call that produced
/// `map_key` and `ExitBootServices`; (2) the retained overflow buffer is
/// never `FreePool`'d pre-EBS (freeing would invalidate the key) and
/// `fill_from_raw_descriptors` reads exactly the buffer that produced it —
/// one pointer threads through the whole dance; (3) both halves are host
/// tested through scripted boot-services stands (BTS->SUCCESS sequence;
/// refresh-failure fail-closed asserts live on `exit_boot_services`).
///
/// # Safety
/// Must run pre-`ExitBootServices` on the boot thread with `system_table`
/// live. Exclusively owns the static buffer; any pool buffer obtained here
/// is retained (not aliased, not freed) until EBS.
unsafe fn fill_boot_info(
    system_table: *const u8,
    info: &mut BootInfo,
) -> (bool, usize, usize, usize, usize, usize, usize) {
    let mut map_size = 0usize;
    let mut map_key: usize = 0;
    let mut desc_size: usize = 0;
    let mut desc_version: u32 = 0;
    let Some(get_map) = load_get_memory_map(system_table) else {
        return (false, STRUCTURAL_FAIL, 0, 0, 0, map_size, desc_size);
    };
    // Single pointer threaded through the dance: the final successful call
    // and the fill below always refer to the same buffer (invariant 2).
    let mut buf = core::ptr::addr_of_mut!(MEMMAP_BUF).cast::<u8>();
    let mut cap = MEMMAP_BUF_LEN;
    let mut status;
    let mut attempts_left = GET_MAP_MAX_ATTEMPTS;
    loop {
        attempts_left -= 1;
        map_size = cap;
        status = get_map(
            &mut map_size,
            buf,
            &mut map_key,
            &mut desc_size,
            &mut desc_version,
        );
        if status != EFI_BUFFER_TOO_SMALL || attempts_left == 0 {
            break;
        }
        let Some(allocate_pool) = load_allocate_pool(system_table) else {
            return (false, STRUCTURAL_FAIL, 0, 0, 0, map_size, desc_size);
        };
        let required = map_size.saturating_add(GET_MAP_POOL_SLACK);
        let mut pool_buf = core::ptr::null_mut::<u8>();
        let alloc_status = allocate_pool(EFI_LOADER_DATA, required, &mut pool_buf);
        if alloc_status != 0 {
            return (false, alloc_status, 0, 0, 0, map_size, desc_size);
        }
        if pool_buf.is_null() {
            return (false, STRUCTURAL_FAIL, 0, 0, 0, map_size, desc_size);
        }
        // Pre-final-success allocation (invariant 1); retained through EBS.
        buf = pool_buf;
        cap = required;
    }
    if status != 0 {
        return (false, status, 0, 0, 0, map_size, desc_size);
    }
    if desc_size < 40 || map_size > cap {
        return (false, STRUCTURAL_FAIL, 0, 0, 0, map_size, desc_size);
    }
    let total = map_size / desc_size;
    // Invariant 2: read the exact buffer whose call produced `map_key`.
    let pushed =
        info.fill_from_raw_descriptors(core::slice::from_raw_parts(buf, map_size), desc_size);
    (true, status, pushed, total, map_key, map_size, desc_size)
}

/// Refresh only the map key (ignore descriptor contents) for an EBS retry.
///
/// Returns `(ok, map_key)`: `ok` is true only when `GetMemoryMap` succeeded
/// and returned a non-zero key; the caller must not use `info` from this
/// call (this is key-refresh only after a stale-key `EFI_INVALID_PARAMETER`).
/// Single-shot into the static buffer (no overflow dance): if the map has
/// outgrown 16 KiB the refresh fails closed and `exit_boot_services` reports
/// the original stale-key status — fail-loud over silent key fabrication.
///
/// # Safety
/// Pre-`ExitBootServices` only; same static-buffer exclusivity contract as
/// [`fill_boot_info`].
unsafe fn refresh_map_key(system_table: *const u8) -> (bool, usize) {
    let Some(get_map) = load_get_memory_map(system_table) else {
        return (false, 0);
    };
    let buf = &mut *core::ptr::addr_of_mut!(MEMMAP_BUF);
    let mut map_size = buf.len();
    let mut map_key: usize = 0;
    let mut desc_size: usize = 0;
    let mut desc_version: u32 = 0;
    let status = get_map(
        &mut map_size,
        buf.as_mut_ptr(),
        &mut map_key,
        &mut desc_size,
        &mut desc_version,
    );
    if status != 0 || map_key == 0 {
        return (false, 0);
    }
    (true, map_key)
}

/// Cross `ExitBootServices`: validate the map key and hand the CPU to the
/// kernel world (no more boot-service calls after success).
///
/// Returns `(ok, status)`: `ok` is true only when EBS returned 0; `status`
/// is the raw `EFI_STATUS` of the *last* attempt. On
/// `EFI_INVALID_PARAMETER` (stale key — GOP/summary activity may have
/// allocated) the map key is refreshed once and EBS retried, per the UEFI
/// spec; a second failure fails closed (no infinite retry, no silent
/// success). Never panics.
///
/// # Safety
/// Must run on the boot thread with `system_table` live and `image_handle`
/// from `efi_main`. On success the caller must not invoke any boot-service
/// function again (the firmware tables are invalid); on failure the caller
/// still owns boot services and may park.
unsafe fn exit_boot_services(
    image_handle: *const (),
    system_table: *const u8,
    map_key: usize,
) -> (bool, usize) {
    let Some(ebs) = load_exit_boot_services(system_table) else {
        return (false, STRUCTURAL_FAIL);
    };
    if map_key == 0 {
        return (false, STRUCTURAL_FAIL);
    }
    let status = ebs(image_handle, map_key);
    if status == 0 {
        return (true, 0);
    }
    if status != EFI_INVALID_PARAMETER {
        return (false, status);
    }
    let (refreshed, new_key) = refresh_map_key(system_table);
    if !refreshed {
        return (false, status);
    }
    let status2 = ebs(image_handle, new_key);
    (status2 == 0, status2)
}

/// Emit the one-line `MEMMAP` diagnostic after the two-line boot summary:
/// `MEMMAP ok=<0|1> status=<0x...> entries=<pushed>/<total> truncated=<0|1>
/// map_size=<dec> desc_size=<dec>`.
/// `status` is the raw `GetMemoryMap` `EFI_STATUS`, or `0xffffffffffffffff`
/// ([`STRUCTURAL_FAIL`]) for structural failures (never `ok=0 status=0x0`).
/// `map_size`/`desc_size` baseline the firmware map against the 16 KiB
/// static + 4 KiB pool-slack budget (#59a/#7; zero-risk serial fields —
/// `MEMMAP ok=1` / `truncated=0` e2e substrings stay byte-identical).
fn write_memmap_line<E>(
    ok: bool,
    status: usize,
    pushed: usize,
    total: usize,
    map_size: usize,
    desc_size: usize,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "MEMMAP ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " status=")?;
    write_u64_hex(emit, status as u64)?;
    write_str(emit, " entries=")?;
    write_u64_dec(emit, pushed as u64)?;
    write_str(emit, "/")?;
    write_u64_dec(emit, total as u64)?;
    write_str(emit, " truncated=")?;
    write_u64_dec(emit, u64::from(pushed < total))?;
    write_str(emit, " map_size=")?;
    write_u64_dec(emit, map_size as u64)?;
    write_str(emit, " desc_size=")?;
    write_u64_dec(emit, desc_size as u64)?;
    write_str(emit, "\n")
}

/// Locate the GOP instance and fill `info.framebuffer` from its active mode.
///
/// Returns `(ok, status)`: `ok` is true only when `LocateProtocol` succeeded
/// and [`BootInfo::fill_from_gop_mode`] accepted the mode info; `status` is
/// the raw `EFI_STATUS` of `LocateProtocol` on firmware failures, or
/// [`STRUCTURAL_FAIL`] when a later structural step fails (null protocol /
/// `Mode` / `Info`, undersized info, rejected mode info) so serial never
/// prints `GOP ok=0 status=0x0` (agent-b #5 nit). Never panics; a failure
/// leaves the framebuffer unset so `framebuffer_opt()` reports
/// `FB present=0` and the e2e script fails loudly (review #33/#35 fail-loud
/// gate requirement).
///
/// # Safety
/// Must run pre-`ExitBootServices` on the boot thread with `system_table`
/// live; dereferences firmware-owned GOP `Mode`/`Info` pointers for the
/// duration of the call only.
unsafe fn fill_framebuffer(system_table: *const u8, info: &mut BootInfo) -> (bool, usize) {
    let Some(locate) = load_locate_protocol(system_table) else {
        return (false, STRUCTURAL_FAIL);
    };
    let mut gop: *mut u8 = core::ptr::null_mut();
    let status = locate(GOP_GUID.as_ptr(), core::ptr::null(), &mut gop);
    if status != 0 {
        return (false, status);
    }
    if gop.is_null() {
        return (false, STRUCTURAL_FAIL);
    }
    let mode = (gop.add(GOP_MODE_OFF) as *const *const u8).read_unaligned();
    if mode.is_null() {
        return (false, STRUCTURAL_FAIL);
    }
    let info_ptr = (mode.add(GOP_MODE_INFO_OFF) as *const *const u8).read_unaligned();
    let size_of_info = (mode.add(GOP_MODE_SIZE_OF_INFO_OFF) as *const usize).read_unaligned();
    let fb_base = (mode.add(GOP_MODE_FB_BASE_OFF) as *const u64).read_unaligned();
    let fb_size = (mode.add(GOP_MODE_FB_SIZE_OFF) as *const usize).read_unaligned();
    if info_ptr.is_null() || size_of_info < GOP_INFO_MIN {
        return (false, STRUCTURAL_FAIL);
    }
    let mode_info = core::slice::from_raw_parts(info_ptr, GOP_INFO_MIN);
    if !info.fill_from_gop_mode(fb_base, fb_size as u64, mode_info) {
        return (false, STRUCTURAL_FAIL);
    }
    (true, status)
}

/// Emit the one-line `GOP` diagnostic after the `MEMMAP` line:
/// `GOP ok=<0|1> status=<0x...>` — `ok` covers locate + mode-info parse;
/// `status` is the raw `LocateProtocol` `EFI_STATUS`, or
/// `0xffffffffffffffff` ([`STRUCTURAL_FAIL`]) for structural failures.
fn write_gop_line(ok: bool, status: usize) {
    let mut emit = com1_emit;
    let _ = write_str(&mut emit, "GOP ok=");
    let _ = write_u64_dec(&mut emit, u64::from(ok));
    let _ = write_str(&mut emit, " status=");
    let _ = write_u64_hex(&mut emit, status as u64);
    let _ = write_str(&mut emit, "\n");
}

/// Emit the one-line `EBS` diagnostic after the GOP line:
/// `EBS ok=<0|1> status=<0x...>` — `ok` is 1 only when `ExitBootServices`
/// returned success (hard-require in `boot-uefi.ps1`); `status` is the raw
/// `EFI_STATUS` of the last attempt (includes any stale-key retry).
fn write_ebs_line(ok: bool, status: usize) {
    let mut emit = com1_emit;
    let _ = write_str(&mut emit, "EBS ok=");
    let _ = write_u64_dec(&mut emit, u64::from(ok));
    let _ = write_str(&mut emit, " status=");
    let _ = write_u64_hex(&mut emit, status as u64);
    let _ = write_str(&mut emit, "\n");
}

/// Read the ACPI RSDP physical address from the UEFI configuration table.
///
/// Returns `(ok, phys, revision)`: `ok` is true only when the system-table
/// signature is valid, an ACPI 2.0/1.0 configuration-table entry is present,
/// the RSDP signature `"RSD PTR "` matches at that pointer, and the address
/// was stored into `info`. `phys` is the selected pointer (even when a later
/// signature check fails) and `revision` is the RSDP revision byte, so a
/// failed witness still prints a diagnosable line instead of a bare `ok=0`.
///
/// Pre-`ExitBootServices` OVMF identity-maps its tables, so the firmware
/// pointer value is the physical address the kernel later consumes.
///
/// # Safety
/// `system_table` must point to a live `EFI_SYSTEM_TABLE`; the firmware
/// config-table pointers are trusted (read-only, firmware-owned) memory.
unsafe fn fill_rsdp(system_table: *const u8, info: &mut BootInfo) -> (bool, u64, u8) {
    if system_table.is_null() {
        return (false, 0, 0);
    }
    let sig = (system_table as *const u64).read_unaligned();
    if sig != SYSTEM_TABLE_SIGNATURE {
        return (false, 0, 0);
    }
    let count = (system_table.add(SYSTEM_TABLE_NUM_TABLES_OFF) as *const usize).read_unaligned();
    let table_ptr =
        (system_table.add(SYSTEM_TABLE_CONFIG_TABLE_OFF) as *const *const u8).read_unaligned();
    if table_ptr.is_null() || count == 0 {
        return (false, 0, 0);
    }
    let count = count.min(MAX_CONFIG_TABLES);
    let raw = core::slice::from_raw_parts(table_ptr, count * CONFIG_TABLE_ENTRY_SIZE);
    let Some(phys) = rsdp_from_config_tables(raw, count) else {
        return (false, 0, 0);
    };
    // The RSDP starts with "RSD PTR " and carries its revision at offset 15;
    // reading only those bytes keeps the witness cheap.
    let rsdp = phys as *const u8;
    let signature = core::slice::from_raw_parts(rsdp, 8);
    if signature != b"RSD PTR ".as_slice() {
        return (false, phys, 0);
    }
    let revision = *rsdp.add(15);
    if !info.set_rsdp(phys) {
        return (false, phys, revision);
    }
    (true, phys, revision)
}

/// Emit the one-line `RSDP` witness after the GOP line:
/// `RSDP ok=<0|1> phys=<0x...> rev=<dec>`.
fn write_rsdp_line(ok: bool, phys: u64, revision: u8) {
    let mut emit = com1_emit;
    let _ = write_str(&mut emit, "RSDP ok=");
    let _ = write_u64_dec(&mut emit, u64::from(ok));
    let _ = write_str(&mut emit, " phys=");
    let _ = write_u64_hex(&mut emit, phys);
    let _ = write_str(&mut emit, " rev=");
    let _ = write_u64_dec(&mut emit, u64::from(revision));
    let _ = write_str(&mut emit, "\n");
}

/// Map a physical table base to the next `&[u64; 512]` via the OVMF
/// identity map (firmware identity-maps RAM, so phys == virt here).
///
/// Identity-map assumption (REVIEW #763): the `phys as *const` cast below
/// is correct ONLY while low-RAM firmware tables live identity-mapped
/// (OVMF post-EBS). A future high-frame allocator emitting non-identity
/// table phys must NOT reuse this helper — the [`table_base_in_boot_map`]
/// bounds gate would pass a valid-but-unmapped phys and the cast would
/// read the wrong VA (fail loudly there, not silent-empty here).
///
/// Fail-closed (`None` -> `walk_full` [`MissingTable`](baseos_kernel::page_table::WalkerError::MissingTable)):
/// misaligned / zero / outside every [`BootInfo`] region (OOM) via
/// [`table_base_in_boot_map`]. Callers must only pass bases produced by
/// the walker, never attacker-controlled values.
///
/// # Safety
/// `phys` must be a live firmware page-table frame (bounds-checked above);
/// the returned reference borrows firmware-owned memory for the call only.
unsafe fn phys_to_table_ptr(info: &BootInfo, phys: u64) -> Option<&[u64; 512]> {
    if !table_base_in_boot_map(info, phys) {
        return None;
    }
    Some(&*(phys as *const [u64; 512]))
}

/// Mutable twin of [`phys_to_table_ptr`] (S09 slice2ax, #30 remainder): maps a
/// live firmware PT frame to `*mut [u64; 512]` for the future 4-page U-map
/// install stub (the bound `user_stack_install_store_flush` writes through
/// the live PT, then `invlpg`s). Same fail-closed bounds gate
/// ([`table_base_in_boot_map`]); uncalled this slice, so boot-neutral. The
/// wiring slice must resolve `phys` via [`live_pt_phys_for_va`] (never a
/// caller-supplied literal) and pass the live PT (see the PT-liveness
/// contract on `user_stack_install_store_flush`).
///
/// # Safety
/// Post-EBS only, on the boot thread: `phys` must be a live firmware
/// page-table frame (bounds-checked above); caller owns exclusive access
/// (single-threaded boot, `cli` in effect — same contract as `invlpg_page`).
#[allow(dead_code)]
unsafe fn phys_to_table_ptr_mut(info: &BootInfo, phys: u64) -> Option<*mut [u64; 512]> {
    if !table_base_in_boot_map(info, phys) {
        return None;
    }
    Some(phys as *mut [u64; 512])
}

/// Resolve the live PT frame backing `va` (S09 slice2ax, #30 remainder):
/// chains three [`walk_step`]s (PML4 level 3 -> PDPT level 2 -> PD level 1)
/// from `pml4_base` through `lookup` and returns the PT table base (the
/// table whose level-0 slot holds `va`'s leaf PTE). Fail-closed `None` on ANY
/// refusal: lookup miss (`MissingTable`), cleared-`PRESENT` or `PS` mid-level
/// (`NotPresent`), non-canonical `va`, or misaligned `pml4_base`
/// (`pml4_base & PAGE_OFFSET_MASK != 0` checked explicitly, lookup-independent
/// — a host/plain-array lookup ignores alignment, so the guard lives here,
/// mirroring `walk_full`'s `MisalignedPhys`). Pure over `lookup`
/// so host tests and the guest stub share one rule; the guest passes
/// [`phys_to_table_ptr`] as `lookup` and writes through
/// [`phys_to_table_ptr_mut`]. Uncalled this slice (no guest PTE written yet),
/// so boot-neutral by construction. CPL3 entry + ok=1 flip ride next.
#[allow(dead_code)]
fn live_pt_phys_for_va<'a, F>(pml4_base: u64, va: u64, lookup: F) -> Option<u64>
where
    F: Fn(u64) -> Option<&'a [u64; 512]>,
{
    live_pt_resolve_detail(pml4_base, va, lookup).0
}

/// Stage-2 reason split for the `UMAP rsn=` field (S09 slice2be, #30):
/// same three-step chain as [`live_pt_phys_for_va`] but returns
/// `(pt_or_none, rsn)`. `rsn` 0=resolved, 1=misaligned-PML4,
/// 2=PML4-lookup-miss (bounds gate), 3=PML4-step (cleared PRESENT/PS),
/// 4=PDPT-lookup-miss, 5=PDPT-step, 6=PD-lookup-miss, 7=PD-step
/// (includes the 2 MiB PS-leaf suspect), 8=non-canonical VA,
/// 9=invalid level (unreachable). Pure over `lookup`, shared by the
/// guest diag and host tests.
fn live_pt_resolve_detail<'a, F>(pml4_base: u64, va: u64, lookup: F) -> (Option<u64>, u8)
where
    F: Fn(u64) -> Option<&'a [u64; 512]>,
{
    if pml4_base & PAGE_OFFSET_MASK != 0 {
        return (None, 1);
    }
    let Some(pml4) = lookup(pml4_base) else {
        return (None, 2);
    };
    let pdpt_base = match walk_step(pml4, va, 3) {
        Ok(b) => b,
        Err(WalkerError::NonCanonical) => return (None, 8),
        Err(WalkerError::InvalidLevel) => return (None, 9),
        Err(_) => return (None, 3),
    };
    let Some(pdpt) = lookup(pdpt_base) else {
        return (None, 4);
    };
    let pd_base = match walk_step(pdpt, va, 2) {
        Ok(b) => b,
        Err(WalkerError::NonCanonical) => return (None, 8),
        Err(WalkerError::InvalidLevel) => return (None, 9),
        Err(_) => return (None, 5),
    };
    let Some(pd) = lookup(pd_base) else {
        return (None, 6);
    };
    let pt_base = match walk_step(pd, va, 1) {
        Ok(b) => b,
        Err(WalkerError::NonCanonical) => return (None, 8),
        Err(WalkerError::InvalidLevel) => return (None, 9),
        Err(_) => return (None, 7),
    };
    (Some(pt_base), 0)
}

/// Raw PD PTE reader for the `UMAP pd=` field (S09 slice2bf, #30):
/// walks PML4->PDPT->PD via [`walk_step`] and returns the raw PD entry
/// for `va` (`Some(pte)`), or `None` when any upper level misses. Pure
/// over `lookup`, shared by the guest diag and host tests. Splits the
/// slice2be `rsn=7` bucket: `PRESENT=0` (cleared) vs `PS=1` (2 MiB leaf)
/// vs `PRESENT=1 PS=0` (table pointer that `walk_step` still refused).
fn live_pd_pte_for_va<'a, F>(pml4_base: u64, va: u64, lookup: F) -> Option<u64>
where
    F: Fn(u64) -> Option<&'a [u64; 512]>,
{
    if pml4_base & PAGE_OFFSET_MASK != 0 {
        return None;
    }
    let pml4 = lookup(pml4_base)?;
    let pdpt_base = walk_step(pml4, va, 3).ok()?;
    let pdpt = lookup(pdpt_base)?;
    let pd_base = walk_step(pdpt, va, 2).ok()?;
    let pd = lookup(pd_base)?;
    let idx = page_table_index(va, 1)?;
    Some(pd[idx as usize])
}

/// PD table location for the 2M-leaf split (S09 slice2bi, #30, REVIEW #743
/// risk 2): same upper walk as [`live_pd_pte_for_va`] but returns
/// `(pd_table_phys, pd_idx)` so the guest can swap the PD slot to the new
/// PT frame. `None` on any upper miss. Pure over `lookup`, host-testable.
fn live_pd_table_for_va<'a, F>(pml4_base: u64, va: u64, lookup: F) -> Option<(u64, usize)>
where
    F: Fn(u64) -> Option<&'a [u64; 512]>,
{
    if pml4_base & PAGE_OFFSET_MASK != 0 {
        return None;
    }
    let pml4 = lookup(pml4_base)?;
    let pdpt_base = walk_step(pml4, va, 3).ok()?;
    let pdpt = lookup(pdpt_base)?;
    let pd_base = walk_step(pdpt, va, 2).ok()?;
    let idx = page_table_index(va, 1)? as usize;
    Some((pd_base, idx))
}

/// PD table-pointer encoder for the split swap (S09 slice2bi, #30,
/// REVIEW #743 risks 3+5; REVIEW #745 risk 3 fix; S11 #57 permission fix):
/// `(pt_phys & ADDR) | PRESENT | WRITABLE | USER | (leaf PCD/PWT) |
/// (leaf NX)`. Drops `PS` (table pointer never carries it), `G/A/D` (leaf
/// history; A+D fan-out over-mark is safe-conservative, recorded in
/// worklog), and bit 9.
///
/// `USER` is set on the table pointer (not left to the leaves) because x86
/// requires U/S=1 at *every* level for a CPL3 access. OVMF maps the kernel
/// BSS 2 MiB leaf supervisor-only, so dropping `USER` here masked the four
/// U+W stack PTEs and the U+X code PTE installed below: the first CPL3 fetch
/// faulted with `ec=0x15` at the present, USER code page (S11 #57 live
/// evidence). The leaf entries still decide final access, so the 508
/// untouched slots stay supervisor (their PTEs are U/S=0).
///
/// Preserves leaf NX so an NX=1 2M leaf never becomes executable during the
/// swap window (the later install sets NX via USER_STACK_MAP_FLAGS on the 4
/// slots; the other 508 inherit the leaf NX through this pointer). `None` on
/// misaligned/unrepresentable `pt_phys`.
fn encode_pd_table_entry(pt_phys: u64, leaf_pte: u64) -> Option<u64> {
    if pt_phys & PAGE_OFFSET_MASK != 0 {
        return None;
    }
    if pt_phys & !PTE_ADDR_MASK != 0 {
        return None;
    }
    let mut pte = (pt_phys & PTE_ADDR_MASK) | 0x7;
    pte |= leaf_pte & ((1 << 3) | (1 << 4));
    pte |= leaf_pte & (1 << 63);
    Some(pte)
}

/// Guest `invlpg` for one VA after the PD swap (S09 slice2bi, #30,
/// REVIEW #743 risk 2: swap-then-flush before re-walk). Guest-only asm;
/// host `cargo test` is a no-op stub so the ordering is unit-testable
/// without privileged instructions.
#[cfg(not(test))]
unsafe fn invlpg_split_page(va: u64) {
    unsafe {
        core::arch::asm!("invlpg [{0}]", in(reg) va, options(nostack, preserves_flags));
    }
}

/// Host-test stub: no-op.
#[cfg(test)]
unsafe fn invlpg_split_page(_va: u64) {}

/// Emit the one-line `PAGING` diagnostic after the frame-allocator proof:
/// `PAGING ok=<0|1> cr3=0x... phys=0x...` — `ok` is 1 only when a full
/// [`walk_full`] from the live `CR3` resolved the probe address; `phys` is
/// the resolved physical address, or `0xffffffffffffffff`
/// ([`STRUCTURAL_FAIL`]) when the walk failed so serial never shows a
/// bare `phys=0x0` success/failure ambiguity.
fn write_paging_line<E>(
    ok: bool,
    cr3: u64,
    phys: u64,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "PAGING ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " cr3=")?;
    write_u64_hex(emit, cr3)?;
    write_str(emit, " phys=")?;
    write_u64_hex(emit, phys)?;
    write_str(emit, "\n")
}

/// Probe live paging post-`ExitBootServices`: read `CR3`, resolve one
/// known-mapped address (framebuffer base when GOP filled it, else low
/// `0x1000`) through [`walk_full`] with the identity-map lookup.
///
/// Returns `(ok, cr3, phys_or_sentinel)`: `phys` is the walked address on
/// success, [`STRUCTURAL_FAIL`] as `u64` on failure. Never panics.
///
/// # Safety
/// Post-EBS only, on the boot thread: reads `CR3` and dereferences
/// firmware page tables through [`phys_to_table_ptr`] (identity-mapped).
unsafe fn probe_paging(info: &BootInfo) -> (bool, u64, u64) {
    let cr3 = read_cr3();
    let probe_virt = info.framebuffer_opt().map(|fb| fb.base).unwrap_or(0x1000);
    let ok_phys = walk_full(cr3_pml4_base(cr3), probe_virt, |base| {
        phys_to_table_ptr(info, base)
    });
    match ok_phys {
        Ok(phys) => (true, cr3, phys),
        Err(_) => (false, cr3, STRUCTURAL_FAIL as u64),
    }
}

/// Emit the one-line `PERM` diagnostic after the `PAGING` line:
/// `PERM ok=<0|1> passed=<n>/<total>` — `ok` is 1 only when the synthetic
/// [`perm_selftest`] permission matrix (kernel RO/RW, user RW/NX, guard,
/// unmapped, non-canonical) passes all 9 probes. Pure software model, no
/// live-table mutation, so it runs deterministically post-EBS on any
/// firmware map; the live-table USER/NX-bit audit rides with a later
/// guest-hardening slice (reserved/MBZ open, #139 note 1).
fn write_perm_line<E>(
    ok: bool,
    passed: u32,
    total: u32,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "PERM ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " passed=")?;
    write_u64_dec(emit, u64::from(passed))?;
    write_str(emit, "/")?;
    write_u64_dec(emit, u64::from(total))?;
    write_str(emit, "\n")
}

/// Emit the one-line `GUARD` diagnostic after the `PERM` line:
/// `GUARD ok=<0|1> passed=<n>/<total>` — `ok` is 1 only when the synthetic
/// [`guard_selftest`] guard contract passes all 7 probes (adjacent mapped
/// pages pass, every guard touch faults `Guard`, next unmapped page is
/// `NotPresent`). Pure software model, no live-table mutation, so it runs
/// deterministically post-EBS on any firmware map. Hard-required by
/// `boot-uefi.ps1` (`GUARD ok=1`).
fn write_guard_line<E>(
    ok: bool,
    passed: u32,
    total: u32,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "GUARD ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " passed=")?;
    write_u64_dec(emit, u64::from(passed))?;
    write_str(emit, "/")?;
    write_u64_dec(emit, u64::from(total))?;
    write_str(emit, "\n")
}

/// Emit the one-line `USER` diagnostic after the `GUARD` line:
/// `USER ok=<0|1> passed=<n>/<total>` — `ok` is 1 only when the synthetic
/// [`user_isolation_selftest`] U/S-isolation contract passes all 9 probes
/// (user executes/reads/writes its own `U/S=1` range, NX page readable but
/// fetch-refused as `NoExec`, user access to either `U/S=0` kernel page is
/// contained as `UserViolation`, invalid ranges are contained as
/// `NotPresent`/`GeneralProtection`). Pure software model, no live-table
/// mutation and no CPL3 entry yet (entry/return + user stacks ride with a
/// later S09 slice; live-#PF U/S path is slice2b per REVIEW #622 risk 3),
/// so it runs deterministically post-EBS on any firmware map.
/// Threat model: supervisor-may-access-user by design (no SMAP/SMEP;
/// deferred to S29 per REVIEW #622 risk 2). Hard-required by
/// `boot-uefi.ps1` (`USER ok=1`).
fn write_user_line<E>(
    ok: bool,
    passed: u32,
    total: u32,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "USER ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " passed=")?;
    write_u64_dec(emit, u64::from(passed))?;
    write_str(emit, "/")?;
    write_u64_dec(emit, u64::from(total))?;
    write_str(emit, "\n")
}

/// Emit the one-line `PERMAUDIT` diagnostic after the `PERM` line:
/// `PERMAUDIT ok=<0|1> phys=<0x...> user=<0|1> nx=<0|1> w=<0|1>` — live-table
/// counterpart to the synthetic `PERM` matrix: `ok` is 1 only when
/// [`walk_full_leaf_flags`] resolved the same probe address the `PAGING`
/// line used; `phys` is the walked address (or `STRUCTURAL_FAIL`); `user`
/// / `nx` / `w` are the decoded leaf `USER` / `NO_EXEC` / `WRITABLE` bits
/// (0 on failure). Reporting-only this slice (no policy gate): the first
/// job is to baseline firmware USER/NX/W values on OVMF before any
/// enforcement slice decides what must fail. Hard-required by
/// `boot-uefi.ps1` (`PERMAUDIT ok=1` substring plus same-line ` w=1`
/// regex per REVIEW #153 gap 2).
///
/// S04 slice 20 adds a second probe line `PERMAUDIT2` (low-RAM `0x1000`)
/// via [`write_permaudit2_line`] so single-probe coverage (REVIEW #147
/// risk 1) no longer rests on the FB leaf alone.
fn write_permaudit_line<E>(
    ok: bool,
    phys: u64,
    user: bool,
    nx: bool,
    w: bool,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_tagged_permaudit_line("PERMAUDIT", ok, phys, user, nx, w, emit)
}

/// Emit the second-probe `PERMAUDIT2` line (slice 20, REVIEW #147 risk 1):
/// `PERMAUDIT2 ok=<0|1> phys=<0x...> user=<0|1> nx=<0|1> w=<0|1>` — same
/// shape as [`write_permaudit_line`] but for the low-RAM `0x1000` probe.
/// Hard-required (`PERMAUDIT2 ok=1`) by `boot-uefi.ps1`; `w` is
/// reporting-only until the baseline is measured.
fn write_permaudit2_line<E>(
    ok: bool,
    phys: u64,
    user: bool,
    nx: bool,
    w: bool,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_tagged_permaudit_line("PERMAUDIT2", ok, phys, user, nx, w, emit)
}

fn write_tagged_permaudit_line<E>(
    tag: &str,
    ok: bool,
    phys: u64,
    user: bool,
    nx: bool,
    w: bool,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, tag)?;
    write_str(emit, " ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " phys=")?;
    write_u64_hex(emit, phys)?;
    write_str(emit, " user=")?;
    write_u64_dec(emit, u64::from(user))?;
    write_str(emit, " nx=")?;
    write_u64_dec(emit, u64::from(nx))?;
    write_str(emit, " w=")?;
    write_u64_dec(emit, u64::from(w))?;
    write_str(emit, "\n")
}

/// Probe live leaf permission bits post-`ExitBootServices`: resolve the same
/// probe address [`probe_paging`] used (framebuffer base when GOP filled it,
/// else low `0x1000`) through [`walk_full_leaf_flags`] with the identity-map
/// lookup.
///
/// Returns `(ok, phys_or_sentinel, user, nx, w)`: `user` / `nx` / `w` are
/// the leaf `USER` / `NO_EXEC` / `WRITABLE` bits, false when the walk
/// failed. Never panics.
///
/// S04 slice 20: thin wrapper over [`probe_live_flags_for`] (REVIEW #147
/// risk 1 multi-probe: the low-RAM probe uses the same helper directly).
///
/// # Safety
/// Post-EBS only, on the boot thread: reads firmware page tables through
/// [`phys_to_table_ptr`] (identity-mapped).
unsafe fn probe_live_flags(info: &BootInfo) -> (bool, u64, bool, bool, bool) {
    let probe_virt = info.framebuffer_opt().map(|fb| fb.base).unwrap_or(0x1000);
    probe_live_flags_for(info, probe_virt)
}

/// Probe one virtual address through the live firmware tables (slice 20
/// helper for the multi-probe audit): same contract as
/// [`probe_live_flags`] but for an explicit `probe_virt` instead of the
/// FB-or-fallback default. Never panics.
///
/// # Safety
/// Post-EBS only, on the boot thread: reads firmware page tables through
/// [`phys_to_table_ptr`] (identity-mapped).
unsafe fn probe_live_flags_for(info: &BootInfo, probe_virt: u64) -> (bool, u64, bool, bool, bool) {
    let cr3 = read_cr3();
    match walk_full_leaf_flags(cr3_pml4_base(cr3), probe_virt, |base| {
        phys_to_table_ptr(info, base)
    }) {
        Ok((phys, flags)) => (
            true,
            phys,
            flags.contains(baseos_kernel::page_table::PageFlags::USER),
            flags.contains(baseos_kernel::page_table::PageFlags::NO_EXEC),
            flags.contains(baseos_kernel::page_table::PageFlags::WRITABLE),
        ),
        Err(_) => (false, STRUCTURAL_FAIL as u64, false, false, false),
    }
}

/// Emit the one-line `RMBZ` diagnostic after the `PERMAUDIT2` line:
/// `RMBZ ok=<0|1> nxen=<0|1> walks=<ok>/<total> viol=<n> mpa=<n>
/// pke=<0|1> class=<n>/3` — live reserved/MBZ audit (#139 note 1,
/// S09 #31d / #36): `ok` is 1 only when every probe walk succeeded (walk
/// failures are reported via `walks`, never a silent zero), `viol == 0`,
/// and the three reserved classes' boot-time self-test fired; `nxen` is the
/// live `EFER.NXE` pin; `mpa` is the live CPUID `MAXPHYADDR`; `pke` is the
/// live `CR4.PKE`; `class` counts the PS-at-L0 / MBZ-high / PK self-test
/// classes. `viol` counts leaves where
/// [`pte_reserved_violation`](baseos_kernel::page_table::pte_reserved_violation)
/// fires.
/// Fail-closed since slice 36 (viol-enforcement policy): `ok` is driven
/// by [`rmbz_audit_ok`](baseos_kernel::page_table::rmbz_audit_ok), so any
/// `viol > 0` forces `ok=0`. Hard-required by `boot-uefi.ps1`
/// (`RMBZ ok=1` with same-line `viol=0`, mirroring the GUARD gate).
#[allow(clippy::too_many_arguments)]
fn write_rmbz_line<E>(
    ok: bool,
    nx_enabled: bool,
    walks_ok: usize,
    walks_total: usize,
    violations: usize,
    max_phyaddr: u8,
    pk_enabled: bool,
    classes: usize,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "RMBZ ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " nxen=")?;
    write_u64_dec(emit, u64::from(nx_enabled))?;
    write_str(emit, " walks=")?;
    write_u64_dec(emit, walks_ok as u64)?;
    write_str(emit, "/")?;
    write_u64_dec(emit, walks_total as u64)?;
    write_str(emit, " viol=")?;
    write_u64_dec(emit, violations as u64)?;
    write_str(emit, " mpa=")?;
    write_u64_dec(emit, u64::from(max_phyaddr))?;
    write_str(emit, " pke=")?;
    write_u64_dec(emit, u64::from(pk_enabled))?;
    write_str(emit, " class=")?;
    write_u64_dec(emit, classes as u64)?;
    write_str(emit, "/")?;
    write_u64_dec(emit, RMBZ_CLASS_COUNT as u64)?;
    write_str(emit, "\n")
}

/// Live `CPUID.8000_0008H EAX[7:0]` (`MAXPHYADDR`), 36-bit architectural
/// fallback when the extended leaf is absent. Ring-0 `cpuid` is always
/// available on x86-64.
fn cpuid_max_phyaddr() -> u8 {
    const EXT_MAX: u32 = 0x8000_0000;
    const EXT_ADDR: u32 = 0x8000_0008;
    // `cpuid` is unconditionally available at CPL0 on x86-64.
    let max_leaf = core::arch::x86_64::__cpuid(EXT_MAX).eax;
    if max_leaf < EXT_ADDR {
        return max_phyaddr_from_cpuid(0);
    }
    // Same contract; leaf is within the reported extended maximum.
    let eax = core::arch::x86_64::__cpuid(EXT_ADDR).eax;
    max_phyaddr_from_cpuid(eax)
}

/// Probe live reserved/MBZ violations post-`ExitBootServices`: read the
/// live `MAXPHYADDR` / `EFER.NXE` / `CR4.PKE` mode pins, walk both audit
/// probes (framebuffer base when GOP filled it, else low `0x1000`, plus
/// low-RAM `0x1000` — deduplicated when equal) through
/// [`walk_full_leaf_raw`] with the identity-map lookup, and count
/// [`rmbz_count_violations`](baseos_kernel::page_table::rmbz_count_violations)
/// over the successfully walked leaves.
///
/// Returns `(ok, nx_enabled, walks_ok, walks_total, violations, max_phyaddr,
/// pk_enabled, classes)`: `ok` is [`rmbz_audit_ok`] (walks complete AND
/// `viol == 0`) AND the [`rmbz_class_selftest`] covers all three reserved
/// classes; walk failures contribute no leaf (the counter rule), so a failed
/// walk lowers `ok` via `walks` instead of masking `viol` to 0, and any
/// violation lowers `ok` fail-closed. Never panics.
///
/// # Safety
/// Post-EBS only, on the boot thread: reads `CR3`/`EFER`/`CR4`/CPUID and
/// dereferences firmware page tables through [`phys_to_table_ptr`]
/// (identity-mapped).
#[allow(clippy::type_complexity)]
unsafe fn probe_rmbz(info: &BootInfo) -> (bool, bool, usize, usize, usize, u8, bool, usize) {
    let mode = ReservedMode::new(
        cpuid_max_phyaddr(),
        efer_nxe_enabled(read_efer()),
        cr4_pke_enabled(read_cr4()),
    );
    let fb_probe = info.framebuffer_opt().map(|fb| fb.base).unwrap_or(0x1000);
    let probes: [u64; 2] = [fb_probe, 0x1000];
    let total = if fb_probe == 0x1000 { 1 } else { 2 };
    let cr3 = cr3_pml4_base(read_cr3());
    let mut leaves: [(u64, u8); 2] = [(0, 0); 2];
    let mut ok_count = 0usize;
    let mut leaf_count = 0usize;
    let mut i = 0usize;
    while i < total {
        if let Ok((_phys, raw, level)) =
            walk_full_leaf_raw(cr3, probes[i], |base| phys_to_table_ptr(info, base))
        {
            leaves[leaf_count] = (raw, level);
            leaf_count += 1;
            ok_count += 1;
        }
        i += 1;
    }
    let violations = rmbz_count_violations(&leaves[..leaf_count], mode);
    let classes = rmbz_class_selftest();
    (
        rmbz_audit_ok(ok_count, total, violations) && classes == RMBZ_CLASS_COUNT,
        mode.nx_enabled,
        ok_count,
        total,
        violations,
        mode.max_phyaddr,
        mode.pk_enabled,
        classes,
    )
}

/// Emit the one-line `UMAP` install diagnostic (S09 slice2bd, #30;
/// slice2be adds `rsn=`, slice2bf adds `pd=`):
/// `UMAP ok=<0|1> stage=<n> rsn=<n> nxe=<0|1> base=0x... pt=0x... pd=0x... usplit=<0|1>` — `stage` is 0 on
/// success, else 1=alloc, 2=pt-resolve, 3=mut-map, 4=store-flush; `rsn` is 0
/// except on stage 2, where it is the [`live_pt_resolve_detail`] reason
/// (1=misaligned-PML4, 2=PML4-miss, 3=PML4-step, 4=PDPT-miss, 5=PDPT-step,
/// 6=PD-miss, 7=PD-step incl. 2M PS leaf, 8=non-canonical, 9=invalid-level);
/// `pt` is the resolved live PT phys or STRUCTURAL_FAIL when unresolved;
/// `pd` is the raw PD PTE for the stack base ([`live_pd_pte_for_va]) or
/// STRUCTURAL_FAIL when the upper walk misses — splits rsn=7 into
/// PS-leaf (`pd & 0x80 != 0`) vs cleared-PRESENT (`pd & 1 == 0`).
/// `usplit` is the split leaf's own U/S bit (S11 REVIEW #988 finding 1): the
/// fill now strips inherited `USER`, so this records whether OVMF's 2 MiB
/// leaf was user and lets `boot-uefi.ps1` pin the observed firmware state.
/// Reporting-only (UMAP is logged before the gated USTACK/UCODE lines) so the
/// refusal reason is visible on serial without flipping any gate.
#[allow(clippy::too_many_arguments)]
fn write_umap_line<E>(
    ok: bool,
    stage: u8,
    rsn: u8,
    nxe: bool,
    base: u64,
    pt: u64,
    pd_pte: u64,
    usplit: bool,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "UMAP ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " stage=")?;
    write_u64_dec(emit, u64::from(stage))?;
    write_str(emit, " rsn=")?;
    write_u64_dec(emit, u64::from(rsn))?;
    write_str(emit, " nxe=")?;
    write_u64_dec(emit, u64::from(nxe))?;
    write_str(emit, " base=")?;
    write_u64_hex(emit, base)?;
    write_str(emit, " pt=")?;
    write_u64_hex(emit, pt)?;
    write_str(emit, " pd=")?;
    write_u64_hex(emit, pd_pte)?;
    write_str(emit, " usplit=")?;
    write_u64_dec(emit, u64::from(usplit))?;
    write_str(emit, "\n")
}

/// Live PT-frame probe for the quarantined split (S09 slice2bl, #30,
/// REVIEW #749 cheapest disconfirming experiment): everything the
/// slice2bk post-mortem needs to decide the walker-vs-hardware
/// writability divergence, gathered with NO live store (read-only walk +
/// one read of a present page, so it cannot `#PF`-escape like the fill).
/// `frame` is the exact frame the live path would fill (same allocator
/// order); `cr3` is raw (LA57/PCID bits intact) while the walks use
/// [`cr3_pml4_base`]; `wok/wphys/wflags` are [`walk_full_leaf_flags`];
/// `raw/lvl` are [`walk_full_leaf_raw`] (`lvl` 0=4K PTE, 1=2M leaf,
/// 2=1G leaf, 0xFF=no walk); `map` is [`table_base_in_boot_map`];
/// `rdok` is a value-checked mapped read: the first word of `frame` loaded
/// through [`phys_to_table_ptr`] (the same bounds-gated mapping layer the
/// walker uses, not a blind identity cast) into `rval`. `la57` is [`cr4_la57_enabled`]:
/// set means 5-level paging and the 4-level walker assumption is false.
/// `fwok/fraw/flvl` are the same [`walk_full_leaf_flags`]/[`walk_full_leaf_raw`]
/// walk of the historic slice2bk fault-frame base `FAULT_VA_PROBE`
/// (`0xF803000`, CR2 `0xf803378` = index 111): answers REVIEW #751 finding 1
/// by pinning the high-RAM leaf state on the current boot even when the
/// quarantined probe `frame` is low RAM (allocator-order variance across
/// boots with different BootInfo region counts).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PtDump {
    frame: u64,
    cr3: u64,
    la57: bool,
    wok: bool,
    wphys: u64,
    wflags: u64,
    raw: u64,
    lvl: u8,
    map: bool,
    rdok: bool,
    rval: u64,
    fwok: bool,
    fraw: u64,
    flvl: u8,
    awok: bool,
    araw: u64,
    alvl: u8,
    cwok: bool,
    craw: u64,
    clvl: u8,
    pdb: u64,
    pdi: u8,
}

/// Historic slice2bk fault-frame base (S09 slice2bm, #30, REVIEW #751
/// finding 1): the freshly allocated PT frame whose index-111 store faulted
/// (`#PF` U=0 W=1 P=1, CR2=`0xf803378`). Walked read-only on every
/// quarantined PTDUMP so the high-RAM leaf state is pinned even when the
/// current-boot probe `frame` lands in low RAM.
///
/// REVIEW #755 (slice2bn): the index-111 paradox — a whole-2M RO leaf
/// predicts a fault at index 0, but the slice2bk store filled 0..110 OK
/// before faulting at 111. Walk three VAs in one boot to disconfirm:
/// `FAULT_VA_PROBE` (base+0), `FAULT_VA_IDX110` (base+110*8 = 0xF803370,
/// last OK store), `FAULT_VA_CR2` (CR2 0xF803378, faulting store). Same RO
/// leaf on all three disconfirms RO-as-cause (misattribution wins);
/// differing leaves confirm split/variance. Read-only, no `#PF` escape.
const FAULT_VA_PROBE: u64 = 0xF803000;
/// Last successful store address before the slice2bk fault (index 110).
const FAULT_VA_IDX110: u64 = 0xF803370;
/// Faulting store address itself (index 111, slice2bk CR2).
const FAULT_VA_CR2: u64 = 0xF803378;

impl PtDump {
    fn empty() -> Self {
        Self {
            frame: STRUCTURAL_FAIL as u64,
            cr3: STRUCTURAL_FAIL as u64,
            la57: false,
            wok: false,
            wphys: STRUCTURAL_FAIL as u64,
            wflags: 0,
            raw: STRUCTURAL_FAIL as u64,
            lvl: 0xFF,
            map: false,
            rdok: false,
            rval: STRUCTURAL_FAIL as u64,
            fwok: false,
            fraw: STRUCTURAL_FAIL as u64,
            flvl: 0xFF,
            awok: false,
            araw: STRUCTURAL_FAIL as u64,
            alvl: 0xFF,
            cwok: false,
            craw: STRUCTURAL_FAIL as u64,
            clvl: 0xFF,
            pdb: STRUCTURAL_FAIL as u64,
            pdi: 0xFF,
        }
    }
}

/// Emit the one-line `PTDUMP` diagnostic right after the `UMAP` line:
/// `PTDUMP frame=0x... cr3=0x... la57=<0|1> wok=<0|1> wphys=0x...
/// wflags=0x... raw=0x... lvl=<n> map=<0|1> rdok=<0|1> rval=0x...
/// fwok=<0|1> fraw=0x... flvl=<n> awok=<0|1> araw=0x... alvl=<n>
/// cwok=<0|1> craw=0x... clvl=<n> pdb=0x... pdi=<n>`.
/// Reporting-only companion to `UMAP`; the e2e script does not gate on it.
/// S09 slice2bu (#40, REVIEW #840): `pdb`/`pdi` are the live PD table base
/// and PD index from [`live_pd_table_for_va`] for the stack VA — the
/// load-bearing `pd_base=0xf803000` of the slice2bk verdict was previously
/// deduced from CR2 arithmetic, never printed; this pins it on the boot.
fn write_ptdump_line<E>(dump: PtDump, emit: &mut impl FnMut(u8) -> Result<(), E>) -> Result<(), E> {
    write_str(emit, "PTDUMP frame=")?;
    write_u64_hex(emit, dump.frame)?;
    write_str(emit, " cr3=")?;
    write_u64_hex(emit, dump.cr3)?;
    write_str(emit, " la57=")?;
    write_u64_dec(emit, u64::from(dump.la57))?;
    write_str(emit, " wok=")?;
    write_u64_dec(emit, u64::from(dump.wok))?;
    write_str(emit, " wphys=")?;
    write_u64_hex(emit, dump.wphys)?;
    write_str(emit, " wflags=")?;
    write_u64_hex(emit, dump.wflags)?;
    write_str(emit, " raw=")?;
    write_u64_hex(emit, dump.raw)?;
    write_str(emit, " lvl=")?;
    write_u64_dec(emit, u64::from(dump.lvl))?;
    write_str(emit, " map=")?;
    write_u64_dec(emit, u64::from(dump.map))?;
    write_str(emit, " rdok=")?;
    write_u64_dec(emit, u64::from(dump.rdok))?;
    write_str(emit, " rval=")?;
    write_u64_hex(emit, dump.rval)?;
    write_str(emit, " fwok=")?;
    write_u64_dec(emit, u64::from(dump.fwok))?;
    write_str(emit, " fraw=")?;
    write_u64_hex(emit, dump.fraw)?;
    write_str(emit, " flvl=")?;
    write_u64_dec(emit, u64::from(dump.flvl))?;
    write_str(emit, " awok=")?;
    write_u64_dec(emit, u64::from(dump.awok))?;
    write_str(emit, " araw=")?;
    write_u64_hex(emit, dump.araw)?;
    write_str(emit, " alvl=")?;
    write_u64_dec(emit, u64::from(dump.alvl))?;
    write_str(emit, " cwok=")?;
    write_u64_dec(emit, u64::from(dump.cwok))?;
    write_str(emit, " craw=")?;
    write_u64_hex(emit, dump.craw)?;
    write_str(emit, " clvl=")?;
    write_u64_dec(emit, u64::from(dump.clvl))?;
    write_str(emit, " pdb=")?;
    write_u64_hex(emit, dump.pdb)?;
    write_str(emit, " pdi=")?;
    write_u64_dec(emit, u64::from(dump.pdi))?;
    write_str(emit, "\n")
}

/// Bounded `#PF`-catch try-store result (S09 slice2bo, #30, REVIEW #757
/// cheapest next experiment): `low_fault` is 1 when the single-qword store
/// to a freshly allocated low-RAM frame faulted (expect 0: walker says RW),
/// `high_fault` is 1 when the single-qword store to `FAULT_VA_CR2` faulted
/// (expect 1: walker says RO leaf); `low_code`/`high_code` are the
/// CPU-pushed `#PF` error codes captured by the catch stub (0 when no
/// fault). Reporting-only companion to `PTDUMP`; the e2e script does not
/// gate on it. `low=0 high=1` proves walk==CPU view on the same boot;
/// any other combination re-opens the walker-vs-hardware divergence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TryStore {
    low_fault: bool,
    high_fault: bool,
    low_code: u64,
    high_code: u64,
    rip_ok: bool,
    nmi_present: bool,
    mce_present: bool,
    idtr_ok: bool,
}

impl TryStore {
    fn empty() -> Self {
        Self {
            low_fault: false,
            high_fault: false,
            low_code: STRUCTURAL_FAIL as u64,
            high_code: STRUCTURAL_FAIL as u64,
            rip_ok: false,
            nmi_present: true,
            mce_present: true,
            idtr_ok: false,
        }
    }
    /// Fail-closed NMI gate: 1 only when the in-window SIDT check matched
    /// AND both NMI/MCE present bits read via the live IDTR base are clear.
    fn nmi_ok(&self) -> bool {
        self.idtr_ok && !self.nmi_present && !self.mce_present
    }
}

/// Emit the one-line `TRYSTORE` diagnostic right after the `PTDUMP` line:
/// `TRYSTORE low=<0|1> high=<0|1> lcode=0x... hcode=0x... rok=<0|1>`.
/// `rok` is 1 only when the high-fault RIP decodes to the expected 3-byte
/// `mov [rdi], rax` (`48 89 07`) on the same boot — the live emission proof
/// for `TRYSTORE_SKIP_LEN` (REVIEW #761 R2). S09 slice2bt (#30, REVIEW #767)
/// hard-requires this line in `boot-uefi.ps1` (three green rok=1 boots
/// slice2bq+br+bs): low=0 high=1 lcode=0x0 hcode=0x3 rok=1.
fn write_trystore_line<E>(
    ts: TryStore,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "TRYSTORE low=")?;
    write_u64_dec(emit, u64::from(ts.low_fault))?;
    write_str(emit, " high=")?;
    write_u64_dec(emit, u64::from(ts.high_fault))?;
    write_str(emit, " lcode=")?;
    write_u64_hex(emit, ts.low_code)?;
    write_str(emit, " hcode=")?;
    write_u64_hex(emit, ts.high_code)?;
    write_str(emit, " rok=")?;
    write_u64_dec(emit, u64::from(ts.rip_ok))?;
    write_str(emit, "\n")
}

/// Pure writer-image helper for the scratch IDT (S09 slice2by, #30): returns
/// the present bits of slots 2 (NMI) and 18 (MCE) of the passed table image.
/// REVIEW #782 finding 1 (overclaim fix, slice2bz): this does NOT prove what
/// the CPU sees — the guest reads the table the CPU uses via the live IDTR
/// base inside the `lidt` window (see `try_store_probe`), never via a
/// post-restore static read. Host tests pin this pure shape; the live SIDT
/// pin is `trystore_idtr_matches` + the in-window `TRYSTORE-NMI idtr=` field.
fn trystore_nmi_mce_present(table: &[[u64; 2]; 32]) -> (bool, bool) {
    const PRESENT_BIT: u64 = 1 << 47;
    (
        table[2][0] & PRESENT_BIT != 0,
        table[18][0] & PRESENT_BIT != 0,
    )
}

/// Pure live-read resolver for the in-window NMI/MCE branch (S09 slice2ca,
/// #30, REVIEW #782 finding 2): the guest `unsafe` deref of the live IDTR
/// base is `cfg(not(test))` so host tests can never execute it — only the
/// pure helpers were pinned. Routing the branch through this function pins
/// the DECISION (not the deref): `(true, Some(table))` reads the present
/// bits, every other combination fails closed to `(true, true)` without
/// touching memory. In particular `idtr_ok == false` with `Some(table)`
/// must NOT read (mismatch dereferences nothing wild), and `None` with
/// `idtr_ok == true` must fail closed (defense in depth: no table, no read).
fn trystore_resolve_live_nmi_mce(
    idtr_ok: bool,
    live_table: Option<&[[u64; 2]; 32]>,
) -> (bool, bool) {
    match (idtr_ok, live_table) {
        (true, Some(table)) => trystore_nmi_mce_present(table),
        _ => (true, true),
    }
}

/// Pure SIDT-match check for the in-window live IDTR (S09 slice2bz, #30,
/// REVIEW #782 finding 1): `true` only when the live `sidt` base equals the
/// `lidt`-installed scratch base AND the limit equals `32*16-1` (511).
/// The guest captures this inside the `lidt` window and reports it as
/// `TRYSTORE-NMI idtr=<0|1>`; a post-use zeroing or IDTR/memory skew that
/// the old writer-image readback would false-pass now fails `ok=0`.
fn trystore_idtr_matches(live_base: u64, live_limit: u16, expected_base: u64) -> bool {
    live_base == expected_base && live_limit == (32u16 * 16 - 1)
}

/// Emit the one-line `TRYSTORE-NMI` diagnostic right after the `TRYSTORE`
/// line: `TRYSTORE-NMI ok=<0|1> nmi=<0|1> mce=<0|1> idtr=<0|1>`. `nmi`/`mce`
/// are the present bits read via the LIVE IDTR base inside the `lidt`
/// window (expect 0/0); `idtr` is 1 only when the in-window `sidt` base +
/// limit matched the installed scratch table; `ok` is 1 only when all three
/// hold. Value gate (not value-free): any present NMI/MCE or IDTR mismatch
/// prints ok=0 fail-closed.
fn write_trystore_nmi_line<E>(
    ok: bool,
    nmi_present: bool,
    mce_present: bool,
    idtr_ok: bool,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "TRYSTORE-NMI ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " nmi=")?;
    write_u64_dec(emit, u64::from(nmi_present))?;
    write_str(emit, " mce=")?;
    write_u64_dec(emit, u64::from(mce_present))?;
    write_str(emit, " idtr=")?;
    write_u64_dec(emit, u64::from(idtr_ok))?;
    write_str(emit, "\n")
}

/// Live-NMI injection helpers (S09 #31c/#35). Compiled only for the host test
/// build and the `nmi-inject` guest build, so the normal guest build carries
/// neither the constants nor the pure helpers (no dead-code warnings).
#[cfg(any(test, feature = "nmi-inject"))]
mod nmi {
    use super::{write_str, write_u64_dec};

    /// IA32_APIC_BASE MSR number (S09 #31c/#35, REVIEW #862 mitigation 2). Bits
    /// 12-35 hold the LAPIC MMIO base, bit 11 `AE` the global apic enable, and
    /// bit 10 `EXTD` the x2APIC mode (which moves the ICR to MSR 0x830).
    pub(super) const IA32_APIC_BASE_MSR: u32 = 0x1B;
    /// `IA32_APIC_BASE`[35:12] base-address mask (the 4 KiB-aligned LAPIC page).
    pub(super) const APIC_BASE_ADDR_MASK: u64 = 0x0000_000F_FFFF_F000;
    /// `IA32_APIC_BASE.AE` (bit 11): local APIC global enable.
    pub(super) const APIC_BASE_AE_BIT: u64 = 1 << 11;
    /// `IA32_APIC_BASE.EXTD` (bit 10): x2APIC enable (MSR ICR at 0x830).
    pub(super) const APIC_BASE_EXTD_BIT: u64 = 1 << 10;
    /// xAPIC ICR low-dword offset (`0x300`) within the LAPIC MMIO page.
    pub(super) const APIC_ICR_LOW_OFFSET: u64 = 0x300;
    /// xAPIC ICR delivery-mode field [10:8] value for NMI (`APIC_DM_NMI`).
    pub(super) const APIC_ICR_DM_NMI: u32 = 0b100 << 8;
    /// xAPIC ICR destination-shorthand field [19:18] value for "self".
    pub(super) const APIC_ICR_DEST_SELF: u32 = 0b01 << 18;

    /// Live LAPIC MMIO page base from a raw `IA32_APIC_BASE` value: mask off
    /// the `AE`/`EXTD`/reserved low bits. Pure; host tests pin the mask.
    pub(super) fn apic_base_addr(apic_base: u64) -> u64 {
        apic_base & APIC_BASE_ADDR_MASK
    }

    /// xAPIC preflight for the live self-IPI NMI (S09 #31c/#35, REVIEW #862
    /// mitigation 2): `true` only when the CPU reports an APIC
    /// (`CPUID.1:EDX[9]`; the review's `ECX[21]` is the x2APIC-capability bit,
    /// so the actual APIC-presence bit is checked here), the live
    /// `IA32_APIC_BASE` has `AE=1` AND `EXTD=0`
    /// (xAPIC mode — ICR at MMIO `0x300`, not the x2APIC MSR `0x830`), and the
    /// LAPIC MMIO page is present in the live page tables. Any other
    /// combination fails closed: the guest parks without arming, so a setup
    /// fault (bad mode, unmapped MMIO) can never masquerade as an NMI proof.
    pub(super) fn apic_preflight_ok(
        cpuid_apic: bool,
        ae: bool,
        extd: bool,
        page_present: bool,
    ) -> bool {
        cpuid_apic && ae && !extd && page_present
    }

    /// xAPIC ICR-low value for a self-directed NMI IPI (S09 #31c/#35):
    /// delivery mode NMI (`[10:8]=100`) with destination shorthand self
    /// (`[19:18]=01`). Writing this to `LAPIC base + 0x300` asks the local
    /// APIC to raise an NMI on this CPU; `cli` cannot mask it, so it reaches
    /// vector 2 of whatever IDT is installed — here the all-non-present
    /// scratch table (triple fault).
    pub(super) fn apic_nmi_self_ipi_icr() -> u32 {
        APIC_ICR_DM_NMI | APIC_ICR_DEST_SELF
    }

    /// Zero every slot of the NMI-injection scratch IDT (S09 #31c/#35): unlike
    /// [`super::trystore_scratch_init`], NO slot is made present. Vector 2
    /// (NMI) is thus non-present, so a live NMI takes the `#GP(13)` -> `#DF(8)`
    /// -> triple-fault chain with every gate missing — the fail-loud proof
    /// that the NMI landed. Shared by the guest probe and host tests.
    pub(super) fn nmi_scratch_init(table: &mut [[u64; 2]; 32]) {
        let mut i = 0usize;
        while i < 32 {
            table[i] = [0, 0];
            i += 1;
        }
    }

    /// Emit the preflight diagnostic `NMI-PREFLIGHT ok=<0|1> apic=<0|1>
    /// ae=<0|1> extd=<0|1> map=<0|1>`. `ok` is 1 only when
    /// [`apic_preflight_ok`] holds; the raw fields ride along so an `ok=0`
    /// boot pinpoints the failing gate.
    pub(super) fn write_nmi_preflight_line<E>(
        ok: bool,
        cpuid_apic: bool,
        ae: bool,
        extd: bool,
        page_present: bool,
        emit: &mut impl FnMut(u8) -> Result<(), E>,
    ) -> Result<(), E> {
        write_str(emit, "NMI-PREFLIGHT ok=")?;
        write_u64_dec(emit, u64::from(ok))?;
        write_str(emit, " apic=")?;
        write_u64_dec(emit, u64::from(cpuid_apic))?;
        write_str(emit, " ae=")?;
        write_u64_dec(emit, u64::from(ae))?;
        write_str(emit, " extd=")?;
        write_u64_dec(emit, u64::from(extd))?;
        write_str(emit, " map=")?;
        write_u64_dec(emit, u64::from(page_present))?;
        write_str(emit, "\n")
    }

    /// Emit the armed marker `NMI-ARMED ok=1` immediately after the
    /// all-non-present scratch IDT is installed (S09 #31c/#35, REVIEW #862
    /// mitigation 4): the host oracle requires this marker AND the absence of
    /// any completion marker AND a `v=02` first-exception in the `-d int`
    /// trace, so a spurious triple fault that never injected an NMI cannot
    /// pass.
    pub(super) fn write_nmi_armed_line<E>(
        emit: &mut impl FnMut(u8) -> Result<(), E>,
    ) -> Result<(), E> {
        write_str(emit, "NMI-ARMED ok=1\n")
    }
}

/// BootInfo alloc-order correlation snapshot (S09 slice2bp, #30, REVIEW #757
/// step 2 + REVIEW #759): ties the probe frame class to the firmware map on
/// the SAME boot, killing the cross-boot variance hypothesis (slice2bk
/// 0xf803000-high vs slice2bl+ 0x4000-low). `regions` = BootInfo region
/// count, `usable` = usable bytes (0 on an invalid header, same contract as
/// `usable_bytes`), `free` = fresh-allocator free pages, `mspans`/`fspans` =
/// coalesced map / free span counts, `frame` = PTDUMP probe frame (the 5th
/// alloc of the diag allocator; STRUCTURAL_FAIL when the quarantine path did
/// not probe), `sbase` = UMAP stack VA (link-placed BSS: varies with guest
/// size, NOT firmware variance — the control that separates link layout from
/// allocator order). Reporting-only; the e2e script does not gate on it.
/// Serial byte lengths are NOT comparable across slices (REVIEW #759 risk 4:
/// each new reporting line grows the log by design).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AllocOrder {
    regions: u64,
    usable: u64,
    free: u64,
    mspans: u64,
    fspans: u64,
    frame: u64,
    sbase: u64,
}

impl AllocOrder {
    #[cfg(test)]
    fn empty() -> Self {
        Self {
            regions: 0,
            usable: 0,
            free: 0,
            mspans: 0,
            fspans: 0,
            frame: STRUCTURAL_FAIL as u64,
            sbase: STRUCTURAL_FAIL as u64,
        }
    }
}

/// Snapshot the alloc-order correlation for `info` on this boot. Pure reads
/// over `info` plus the caller's live `FrameAllocator` view: no alloc/free,
/// so the shared allocator state is untouched.
///
/// S09 #42 slice3c (board #45): takes the boot-thread allocator by reference
/// instead of re-deriving one per call. A fresh `from_boot_info` view would
/// report frames already handed to earlier phases as free, hiding the very
/// cross-phase re-issue this fix closes.
fn alloc_order_snapshot(
    info: &BootInfo,
    alloc: &FrameAllocator,
    frame: u64,
    sbase: u64,
) -> AllocOrder {
    AllocOrder {
        regions: info.memory_map().len() as u64,
        usable: info.usable_bytes(),
        free: alloc.free_pages(),
        mspans: alloc.map_span_count() as u64,
        fspans: alloc.free_span_count() as u64,
        frame,
        sbase,
    }
}

/// Emit the one-line `ALLOCOR` diagnostic right after the `TRYSTORE` line:
/// `ALLOCOR regions=<n> usable=0x... free=<n> mspans=<n> fspans=<n>
/// frame=0x... sbase=0x...`.
/// Reporting-only; the e2e script does not gate on it.
fn write_allocor_line<E>(
    ao: AllocOrder,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "ALLOCOR regions=")?;
    write_u64_dec(emit, ao.regions)?;
    write_str(emit, " usable=")?;
    write_u64_hex(emit, ao.usable)?;
    write_str(emit, " free=")?;
    write_u64_dec(emit, ao.free)?;
    write_str(emit, " mspans=")?;
    write_u64_dec(emit, ao.mspans)?;
    write_str(emit, " fspans=")?;
    write_u64_dec(emit, ao.fspans)?;
    write_str(emit, " frame=")?;
    write_u64_hex(emit, ao.frame)?;
    write_str(emit, " sbase=")?;
    write_u64_hex(emit, ao.sbase)?;
    write_str(emit, "\n")
}

/// Skip distance (bytes) the `#PF` catch stub adds to the saved RIP to
/// resume past the faulting store. The probe store is Intel-syntax
/// `mov [rdi], rax` = REX.W (`0x48`) + opcode (`0x89`) + ModRM (`0x07`,
/// mod=00 reg=000 rm=111 = `[rdi]`, no displacement) = exactly 3 bytes.
/// Keep in sync with `baseos_trystore_pf` (`addq $3, ...`) and
/// [`try_store_probe`] (single `mov [rdi], rax` between flag reset and
/// flag read — no other faulting instruction may sit in that window).
const TRYSTORE_SKIP_LEN: u64 = 3;

// Compile-time pin (all targets, incl. the UEFI guest where `cargo test`
// never runs): the stub skips exactly one 3-byte store. Counts as the
// guest use of `TRYSTORE_SKIP_LEN` (the `addq $3` lives in `global_asm!`
// text, invisible to dead-code analysis).
const _: () = assert!(TRYSTORE_SKIP_LEN == 3);

/// Expected encoding of the probe store `mov [rdi], rax` (REX.W `0x48` +
/// opcode `0x89` + ModRM `0x07`). The guest decodes the 3 bytes at the
/// captured fault RIP and reports `rok=1` only on an exact match — the live
/// emission proof that the stub's `addq $3` skips exactly this instruction
/// (REVIEW #761 R2). Pure; host tests pin match/mismatch.
const TRYSTORE_PROBE_BYTES: [u8; 3] = [0x48, 0x89, 0x07];

/// Pure byte-decode for the fault-RIP proof: `true` only when the 3 bytes
/// at the captured fault RIP equal [`TRYSTORE_PROBE_BYTES`].
fn trystore_rip_ok(bytes: [u8; 3]) -> bool {
    bytes == TRYSTORE_PROBE_BYTES
}

/// Decode guard for the post-restore RIP byte reads (S09 slice2br, #30,
/// REVIEW #763 finding): the handler-supplied RIP in `r12` is untrusted
/// (NMI clobber / wild RIP) and the IDT is already restored at decode
/// time, so a blind `read_volatile(rip)` can `#PF`/triple-fault outside
/// any catcher. Returns `true` only when `rip != 0` AND the live walker
/// resolves BOTH `rip` and `rip + 2` (the 3-byte window may straddle a
/// page boundary — checking only the first byte would still fault on the
/// tail). Callers fail to `rok=0` on `false` without touching memory.
/// Pure over `lookup`, shared by the guest decode and host tests.
///
/// Address-wrap fail-closed (S09 slice2bu, #30): `rip + 2` must not wrap
/// past `u64::MAX` — a wrapping window would read bytes from VA page 0
/// while the guard checked the top page, so `checked_add` refusal (`None`
/// -> `false`) keeps the guard and the three volatile reads on the same
/// two pages. Live fault RIPs are kernel `.text`, far from the wrap, so
/// this only affects a corrupted `r12`.
///
/// Reserved-class closure (S09 #31d / #36, closes the REVIEW #765 residual
/// 1 gap): the guard now walks the raw leaf and applies
/// [`pte_reserved_violation`] with the live `mode` pins, so a
/// present-but-reserved / PK-dirty code leaf fails to `rok=0` instead of
/// passing the guard and then `#PF`ing on the volatile read. `mode` carries
/// the live MAXPHYADDR / NXE / PKE pins.
fn trystore_rip_walk_ok<'a, F>(pml4_base: u64, rip: u64, mode: ReservedMode, lookup: F) -> bool
where
    F: Fn(u64) -> Option<&'a [u64; 512]> + Copy,
{
    if rip == 0 {
        return false;
    }
    let Some(tail) = rip.checked_add(2) else {
        return false;
    };
    let Ok((_phys, raw, level)) = walk_full_leaf_raw(pml4_base, rip, lookup) else {
        return false;
    };
    if pte_reserved_violation(raw, level, mode) {
        return false;
    }
    let Ok((_phys, raw, level)) = walk_full_leaf_raw(pml4_base, tail, lookup) else {
        return false;
    };
    !pte_reserved_violation(raw, level, mode)
}

/// Pure IDT gate encoder for the try-store catch stub: present DPL0
/// 64-bit interrupt gate (type `0xE`, attr `0x8E`) with the caller `CS`
/// selector (interrupts stay masked via `cli`; the gate only fields the
/// synchronous `#PF` from the probe stores). Returns the 16-byte entry as
/// `(low, high)` for the `[[u64; 2]; 32]` table. No hardware touched;
/// host tests pin present/type/selector/offset round-trip.
fn trystore_gate_for(handler: u64, cs: u16) -> (u64, u64) {
    let low = (handler & 0xffff)
        | ((u64::from(cs)) << 16)
        | (0x8e_u64 << 40)
        | (((handler >> 16) & 0xffff) << 48);
    let high = handler >> 32;
    (low, high)
}

/// Scratch-IDT initializer shared by the guest probe and host tests
/// (S09 slice2bx, #30, REVIEW #777 finding 1): clears all 32 slots to
/// `[0, 0]` then writes the vector-14 gate. Both call sites run this exact
/// body, so a future widening (extra present slot) fails the host pin.
fn trystore_scratch_init(table: &mut [[u64; 2]; 32], lo: u64, hi: u64) {
    let mut i = 0usize;
    while i < 32 {
        table[i] = [0, 0];
        i += 1;
    }
    table[14] = [lo, hi];
}

/// Scratch IDT for the bounded probe: 32 entries cover vector 14; only
/// entry 14 is present, the rest stay non-present (any other vector this
/// window triple-faults loudly instead of running a stale firmware
/// handler). Restored to the firmware IDTR immediately after the two
/// probe stores.
///
/// NMI/MCE TOCTOU (S09 slice2bw, #30): `cli` + the `pushfq` IF-gate block
/// maskable IRQs but NOT NMI (vector 2) or machine-check (vector 18).
/// Both slots are `[0, 0]` (non-present) in the scratch table, so an NMI/MCE
/// landing inside the two-store window triple-faults loudly (fail-loud,
/// never a silent wrong `low/high` verdict and never a stale firmware
/// handler). The window is two single-qword stores; no mitigation beyond
/// fail-loud is claimed. Named by #34 (S09 #31b) as the fail-loud
/// non-maskable window; its bound (install `lidt` -> two stores -> restore
/// `lidt`) is host-pinned by `nmi_mce_toctou_windows_are_named_and_bounded`.
#[cfg(not(test))]
static mut TRYSTORE_IDT: [[u64; 2]; 32] = [[0, 0]; 32];

/// Packed IDTR operand for `sidt`/`lidt` (guest-only).
#[cfg(not(test))]
#[repr(C, packed)]
struct TryStoreIdtr {
    limit: u16,
    base: u64,
}

// S09 slice2bo (#30, REVIEW #757): returning `#PF` catch stub for the
// bounded try-store. Intel syntax (like the `#DE`/`#PF` stubs in
// `baseos-kernel`). Entry frame is `[err][RIP][CS][RFLAGS]`; after two
// pushes the error code sits at `[rsp+16]` and the resume RIP at
// `[rsp+24]`. Leaves the result in registers (the probe reads them as
// `inout("r10")` fault flag / `inout("r11")` error code / `inout("r12")`
// fault RIP, all pre-zeroed, so the no-fault path reports `(0, 0, 0)`
// without any COM1 or memory traffic): sets `r10=1`, `r11=err`,
// `r12=fault-RIP`, skips `TRYSTORE_SKIP_LEN` past the faulting
// `mov [rdi], rax`, restores the two scratch registers, discards the
// error-code slot, and `iretq`s. Preserves `rax`/`rcx` via push/pop (the
// probe holds the slot in `rdi` and the pattern in `rax` across the
// store); `rdi`/`r10`/`r11`/`r12` are compiler-reserved outputs of the
// faulting `asm!` block, so no other live state can hide there.
// Slice2bq (#30, REVIEW #761 R2): `r12` carries the pre-skip fault RIP so
// the guest can byte-decode the faulting instruction live.
#[cfg(not(test))]
core::arch::global_asm!(
    r#"
    .global baseos_trystore_pf
    baseos_trystore_pf:
        push rax
        push rcx
        mov rax, [rsp+16]
        mov r11, rax
        mov rax, [rsp+24]
        mov r12, rax
        mov r10, 1
        add qword ptr [rsp+24], 3
        pop rcx
        pop rax
        add rsp, 8
        iretq
"#
);

#[cfg(not(test))]
extern "C" {
    fn baseos_trystore_pf();
}

/// Bounded `#PF`-catch try-store probe (S09 slice2bo, #30, REVIEW #757;
/// slice2bp closes REVIEW #759 risks 1+3; slice2bq closes REVIEW #761
/// walker-gate + R2):
/// saves the firmware IDTR (`sidt`), installs the scratch IDT with the
/// catch stub on vector 14 (`lidt`), runs exactly two single-qword stores
/// (low-RAM freshly allocated frame = expect success, `FAULT_VA_CR2` =
/// expect fault), then restores the firmware IDTR (`lidt`) and frees the
/// frame. Each store is one `mov [rdi], rax` (3 bytes — the stub skips
/// exactly `TRYSTORE_SKIP_LEN`); the `r10`/`r11`/`r12` result registers are
/// pre-zeroed `inout` operands, so at most one `#PF` per probe can land
/// and the no-fault path needs no handler traffic. The high probe writes
/// back the hoisted old word on success, so a surprise-RW outcome corrupts
/// nothing. Requires ambient `cli` (asserted on entry: `IF==1` fails closed
/// with sentinels instead of triple-faulting inside the window); the
/// `SPLIT_LIVE_SWAP_ENABLED` flip (#37) is independent of this bounded
/// try-store probe.
///
/// REVIEW #759 risk 1 (closed slice2bp): both old-word reads are hoisted
/// BEFORE the `lidt` window. REVIEW #761 walker-gate (closed slice2bq):
/// both hoisted reads are walker-gated — if either VA misses the live walk
/// (`walk_full_leaf_flags` `Err`), the probe returns `empty()` (frame
/// freed, IDT never swapped) instead of triple-faulting on a surprise
/// not-present read outside the catcher. REVIEW #759 risk 3 (closed
/// slice2bp): `IF` is asserted (not assumed) via `pushfq`; REVIEW #761 R2
/// (closed slice2bq): the stub captures the pre-skip fault RIP into `r12`
/// and the guest byte-decodes the 3 bytes there against
/// `TRYSTORE_PROBE_BYTES`, reporting `rok=1` only on an exact match.
///
/// S09 #42 slice3c (board #45): the probe frame comes from the boot thread's
/// single [`FrameAllocator`] (threaded from `efi_main`), never a freshly
/// re-derived view — a derived view would hand back a frame that an earlier
/// phase still owns, e.g. the live kernel root currently loaded as `CR3`.
///
/// # Safety
/// Post-EBS only, on the boot thread: owns the `TRYSTORE_IDT` static,
/// swaps the live IDT for a bounded window, dereferences identity-mapped
/// frames, `cli` in effect, COM1 untouched (caller emits the line).
#[allow(unused_variables)]
unsafe fn try_store_probe(info: &BootInfo, alloc: &mut FrameAllocator) -> TryStore {
    #[cfg(test)]
    {
        TryStore {
            low_fault: false,
            high_fault: true,
            low_code: 0,
            high_code: 7,
            rip_ok: true,
            nmi_present: false,
            mce_present: false,
            idtr_ok: true,
        }
    }
    #[cfg(not(test))]
    {
        const PATTERN: u64 = 0x1bad_b002_1bad_b002;
        let Some(frame) = alloc.alloc(1) else {
            return TryStore::empty();
        };
        // REVIEW #761 walker-gate: gate BOTH hoisted reads on the live walk.
        // A surprise not-present on either VA fails closed here (frame freed,
        // sentinels) instead of triple-faulting outside the catcher.
        let cr3base = cr3_pml4_base(read_cr3());
        let mode = ReservedMode::new(
            cpuid_max_phyaddr(),
            efer_nxe_enabled(read_efer()),
            cr4_pke_enabled(read_cr4()),
        );
        let low_present =
            walk_full_leaf_flags(cr3base, frame, |base| phys_to_table_ptr(info, base)).is_ok();
        let high_present =
            walk_full_leaf_flags(cr3base, FAULT_VA_CR2, |base| phys_to_table_ptr(info, base))
                .is_ok();
        if !low_present || !high_present {
            let _ = alloc.free(frame, 1);
            return TryStore::empty();
        }
        // REVIEW #759 risk 1: hoist both old-word reads BEFORE the `lidt`
        // window (reads of walker-present pages cannot fault; see above).
        let low_slot = frame as *mut u64;
        let high_slot = FAULT_VA_CR2 as *mut u64;
        let low_old = core::ptr::read_volatile(low_slot);
        let high_old = core::ptr::read_volatile(high_slot);
        // REVIEW #759 risk 3: assert (not assume) ambient `cli`. Bit 9 of
        // RFLAGS is IF; `IF==1` fails closed with sentinels (frame freed,
        // IDT never swapped) instead of triple-faulting in the window.
        let rflags: u64;
        asm!("pushfq; pop {0}", out(reg) rflags, options(nomem, nostack, preserves_flags));
        if rflags & (1 << 9) != 0 {
            let _ = alloc.free(frame, 1);
            return TryStore::empty();
        }
        // Read current CS for the gate selector.
        let cs: u16;
        asm!("mov {0:x}, cs", out(reg) cs, options(nomem, nostack, preserves_flags));
        // Save the firmware IDTR, install the scratch table.
        let mut saved = TryStoreIdtr { limit: 0, base: 0 };
        asm!("sidt [{0}]", in(reg) &mut saved, options(nostack, preserves_flags));
        let handler = baseos_trystore_pf as *const () as u64;
        let (lo, hi) = trystore_gate_for(handler, cs);
        let idt = core::ptr::addr_of_mut!(TRYSTORE_IDT);
        trystore_scratch_init(&mut *idt, lo, hi);
        let ours_base = idt as u64;
        let ours = TryStoreIdtr {
            limit: (32u16 * 16 - 1),
            base: idt as u64,
        };
        asm!("lidt [{0}]", in(reg) &ours, options(readonly, nostack, preserves_flags));
        // REVIEW #782 finding 1 (slice2bz): SIDT-verify INSIDE the window.
        // The old code read `TRYSTORE_IDT` memory after the firmware restore,
        // so a post-use zeroing or IDTR/memory skew would false-pass. Here
        // `sidt` captures the CPU-visible IDTR while ours is installed, the
        // base+limit must match, and slots 2/18 are read via the LIVE base
        // (not the static), so the emission proves the installed table. On
        // mismatch nothing wild is dereferenced: fail-closed (true, true).
        let mut live = TryStoreIdtr { limit: 0, base: 0 };
        asm!("sidt [{0}]", in(reg) &mut live, options(nostack, preserves_flags));
        let live_limit = core::ptr::addr_of!(live.limit).read_unaligned();
        let live_base = core::ptr::addr_of!(live.base).read_unaligned();
        let idtr_ok = trystore_idtr_matches(live_base, live_limit, ours_base);
        // REVIEW #782 finding 2 (slice2ca): the branch decision runs through
        // the pure `trystore_resolve_live_nmi_mce` so host tests pin it;
        // only the `Some` arm dereferences, and only on `idtr_ok`.
        // REVIEW #787 boundary (slice2cc): deref safety is owned by this
        // caller guard (`if idtr_ok`, where `idtr_ok` already binds the
        // SIDT-verified base+limit), NOT by the resolver. The resolver owns
        // the decision only; its `(false, Some)` arm is defense-in-depth
        // against future misuse and is never exercised by this call site.
        let (nmi_present, mce_present) = if idtr_ok {
            let live_table = &*(live_base as *const [[u64; 2]; 32]);
            trystore_resolve_live_nmi_mce(true, Some(live_table))
        } else {
            trystore_resolve_live_nmi_mce(false, None)
        };
        // Probe 1 (expect success): single store to the fresh low frame
        // (old word hoisted above; restored here on the no-fault path).
        let mut low_flag: u64 = 0;
        let mut low_code: u64 = 0;
        let mut low_rip: u64 = 0;
        asm!("mov [rdi], rax", in("rdi") low_slot, in("rax") PATTERN, inout("r10") low_flag, inout("r11") low_code, inout("r12") low_rip, options(nostack, preserves_flags));
        let low_fault = low_flag != 0;
        if !low_fault {
            core::ptr::write_volatile(low_slot, low_old);
        }
        // Probe 2 (expect fault): single store to the historic CR2
        // (old word hoisted above; restored on a surprise no-fault path).
        let mut high_flag: u64 = 0;
        let mut high_code: u64 = 0;
        let mut high_rip: u64 = 0;
        asm!("mov [rdi], rax", in("rdi") high_slot, in("rax") PATTERN, inout("r10") high_flag, inout("r11") high_code, inout("r12") high_rip, options(nostack, preserves_flags));
        let high_fault = high_flag != 0;
        if !high_fault {
            core::ptr::write_volatile(high_slot, high_old);
        }
        // Restore the firmware IDT first, then free the frame.
        asm!("lidt [{0}]", in(reg) &saved, options(readonly, nostack, preserves_flags));
        let _ = alloc.free(frame, 1);
        // REVIEW #761 R2: live emission proof — decode the 3 bytes at the
        // captured fault RIP(s) (guest `.text`, always readable). `rok` is 1
        // only when the high probe faulted with matching bytes AND a surprise
        // low fault (if any) also decodes; any other outcome (no high fault,
        // null RIP, mismatch) reports 0 without touching the fault path.
        // Reading `low_rip` here also consumes the `r12` output of probe 1.
        // REVIEW #763 decode-guard: bound-check each RIP through the live
        // walker BEFORE any volatile byte read (IDT already restored — a
        // corrupted `r12` must fail to `rok=0`, never `#PF` outside the
        // catcher). `cr3base`/`info` are the pre-window live values.
        let low_decode_ok = if low_fault {
            if !trystore_rip_walk_ok(cr3base, low_rip, mode, |base| phys_to_table_ptr(info, base)) {
                false
            } else if let (Some(b1_rip), Some(b2_rip)) =
                (low_rip.checked_add(1), low_rip.checked_add(2))
            {
                let b0 = core::ptr::read_volatile(low_rip as *const u8);
                let b1 = core::ptr::read_volatile((b1_rip) as *const u8);
                let b2 = core::ptr::read_volatile((b2_rip) as *const u8);
                trystore_rip_ok([b0, b1, b2])
            } else {
                // REVIEW #771 nit (defense in depth): guard already refuses
                // the wrap, but the byte reads must not wrap independently.
                false
            }
        } else {
            low_rip == 0
        };
        let high_decode_ok = if high_fault
            && trystore_rip_walk_ok(cr3base, high_rip, mode, |base| {
                phys_to_table_ptr(info, base)
            }) {
            if let (Some(b1_rip), Some(b2_rip)) = (high_rip.checked_add(1), high_rip.checked_add(2))
            {
                let b0 = core::ptr::read_volatile(high_rip as *const u8);
                let b1 = core::ptr::read_volatile((b1_rip) as *const u8);
                let b2 = core::ptr::read_volatile((b2_rip) as *const u8);
                trystore_rip_ok([b0, b1, b2])
            } else {
                // REVIEW #771 nit (defense in depth): see low path.
                false
            }
        } else {
            false
        };
        let rip_ok = low_decode_ok && high_decode_ok;
        TryStore {
            low_fault,
            high_fault,
            low_code,
            high_code,
            rip_ok,
            nmi_present,
            mce_present,
            idtr_ok,
        }
    }
}

/// All-non-present scratch IDT for the dedicated NMI-injection mode (S09
/// #31c/#35). Separate from [`TRYSTORE_IDT`] (which installs a present
/// vector-14 gate) so the two windows can never be confused. Only compiled
/// into the `nmi-inject` guest build.
#[cfg(all(not(test), feature = "nmi-inject"))]
static mut NMI_SCRATCH_IDT: [[u64; 2]; 32] = [[0, 0]; 32];

/// `CPUID.1:EDX[9]` (local APIC present) read for the NMI preflight.
/// Guest-only; the `nmi-inject` guest build is the sole caller, so it is
/// cfg'd to that build to avoid dead code on host tests.
///
/// NOTE: REVIEW #862 mitigation 2 cited `CPUID.1:ECX[21]`, but that bit is
/// x2APIC *capability*; the APIC-presence bit is `EDX[9]`. We check the
/// actual APIC bit and separately require `IA32_APIC_BASE.EXTD=0` (xAPIC
/// mode) so the ICR really lives at MMIO `base + 0x300`.
///
/// # Safety
/// Ring-0 `cpuid`, always available on x86-64. Uses the `core::arch` wrapper
/// (raw inline asm cannot name `ebx`, which LLVM reserves).
#[cfg(all(not(test), feature = "nmi-inject"))]
unsafe fn cpuid_apic_supported() -> bool {
    core::arch::x86_64::__cpuid(1).edx & (1 << 9) != 0
}

/// Raw `IA32_APIC_BASE` (`0x1B`) read for the NMI preflight. Guest-only
/// `rdmsr` (`#GP` at CPL<0); cfg'd to the `nmi-inject` guest build.
///
/// # Safety
/// Ring-0 `rdmsr`; the guest runs at CPL0 post-EBS.
#[cfg(all(not(test), feature = "nmi-inject"))]
unsafe fn rdmsr_ia32_apic_base() -> u64 {
    use crate::nmi::IA32_APIC_BASE_MSR;
    let lo: u32;
    let hi: u32;
    asm!(
        "rdmsr",
        in("ecx") IA32_APIC_BASE_MSR,
        out("eax") lo,
        out("edx") hi,
        options(nomem, nostack, preserves_flags),
    );
    (u64::from(hi) << 32) | u64::from(lo)
}

/// Dedicated live-NMI fail-loud probe (S09 #31c/#35, REVIEW #862). Compiled
/// only into the `nmi-inject` guest (`--features nmi-inject`), so the normal
/// boot guest is byte-identical.
///
/// Order (REVIEW #862 mitigations 1-4):
/// 1. APIC preflight (`CPUID.1:EDX[9]`, `IA32_APIC_BASE.AE=1` `EXTD=0`, live
///    MMIO page present) emitted as `NMI-PREFLIGHT`; a failed preflight parks
///    *without* arming, so the host gate fails (no `NMI-ARMED`) rather than
///    accepting a setup fault as an NMI.
/// 2. Install the all-non-present scratch IDT and emit `NMI-ARMED ok=1`.
/// 3. Write the self-directed NMI to the LAPIC ICR (`base + 0x300`).
/// 4. `hlt`-spin WITHOUT touching the IDT, so the NMI must land while the
///    scratch table is live. Vector 2 is non-present -> `#GP(13)` -> `#DF(8)`
///    -> triple fault; `-no-reboot` turns that into a QEMU exit and the
///    `-d int` trace starts the chain at `v=02`.
///
/// Declared `-> ()` (though it never returns: both ends `hlt`-loop) so the
/// feature build still compiles the normal post-EBS path as cfg-dead code
/// without an `unreachable_code` warning at the call site.
///
/// # Safety
/// Post-EBS only, boot thread, `cli` in effect; owns `NMI_SCRATCH_IDT`,
/// dereferences the live APIC MMIO page and the live page tables (identity
/// mapped), COM1 touched only through the caller's `com1_emit`.
#[cfg(all(not(test), feature = "nmi-inject"))]
unsafe fn nmi_inject_probe(info: &BootInfo) {
    use crate::nmi::*;
    let cpuid_apic = cpuid_apic_supported();
    let apic_base = rdmsr_ia32_apic_base();
    let ae = apic_base & APIC_BASE_AE_BIT != 0;
    let extd = apic_base & APIC_BASE_EXTD_BIT != 0;
    let base = apic_base_addr(apic_base);
    let cr3base = cr3_pml4_base(read_cr3());
    let page_present = walk_full_leaf_flags(cr3base, base, |b| phys_to_table_ptr(info, b)).is_ok();
    let pre_ok = apic_preflight_ok(cpuid_apic, ae, extd, page_present);
    let _ = write_nmi_preflight_line::<Infallible>(
        pre_ok,
        cpuid_apic,
        ae,
        extd,
        page_present,
        &mut com1_emit,
    );
    if !pre_ok {
        // Fail-closed: never arm on a bad preflight. The host gate requires
        // the armed marker, so a parked guest fails loudly (timeout, no exit).
        loop {
            asm!("hlt", options(nomem, nostack, preserves_flags));
        }
    }
    let idt = core::ptr::addr_of_mut!(NMI_SCRATCH_IDT);
    nmi_scratch_init(&mut *idt);
    let ours = TryStoreIdtr {
        limit: (32u16 * 16 - 1),
        base: idt as u64,
    };
    asm!("lidt [{0}]", in(reg) &ours, options(readonly, nostack, preserves_flags));
    let _ = write_nmi_armed_line::<Infallible>(&mut com1_emit);
    // COM1 is polled-mode (`uart_init`), so every byte above is already on the
    // wire before the self-IPI below can triple-fault the guest.
    let icr = (base + APIC_ICR_LOW_OFFSET) as *mut u32;
    core::ptr::write_volatile(icr, apic_nmi_self_ipi_icr());
    // Do NOT touch the IDT again: the NMI must land on the scratch table.
    loop {
        asm!("hlt", options(nomem, nostack, preserves_flags));
    }
}

/// Result of seeding the single kernel-owned page-table root for the U-map
/// probe VA (S09 #42 slice3b, board #44).
///
/// `stage` 0 = root extended, `CR3` reloaded, and the probe VA re-walks to
/// the same translation plus the kernel-owned PD in `chain`; 1 =
/// [`KernelRoot::extend_alloc`] refused (frames returned, firmware `CR3`
/// still loaded); 2 = the post-swap re-walk disagreed with the pre-swap
/// firmware translation or did not resolve the owned PD (the root is still a
/// valid copy, but the split must not proceed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OwnedRoot {
    ok: bool,
    stage: u8,
    fw_cr3: u64,
    cr3: u64,
    pml4: u64,
    pdpt: u64,
    pd: u64,
    rewalk: bool,
}

impl OwnedRoot {
    /// Fail-closed outcome that leaves the firmware root loaded.
    fn failed(stage: u8, fw_cr3: u64) -> Self {
        Self {
            ok: false,
            stage,
            fw_cr3,
            cr3: fw_cr3,
            pml4: STRUCTURAL_FAIL as u64,
            pdpt: STRUCTURAL_FAIL as u64,
            pd: STRUCTURAL_FAIL as u64,
            rewalk: false,
        }
    }
}

/// Emit the one-line `OWNEDPT` bring-up gate (S09 #42 slice3b, board #44):
/// `OWNEDPT ok=<0|1> stage=<n> fw=0x... cr3=0x... pml4=0x... pdpt=0x...
/// pd=0x... re=<0|1>`.
///
/// `ok=1` is the live proof that the guest loaded a kernel-owned shadow root
/// as `CR3` and that the probe VA still translates identically through it
/// (`re=1`), with the resolved PD being exactly the allocator-owned chain
/// frame (`pd=`). `boot-uefi.ps1` hard-requires `OWNEDPT ok=1 stage=0`; this
/// is the gate that lets the split path drop the `CR0.WP=0` window.
fn write_ownedpt_line<E>(
    owned: OwnedRoot,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "OWNEDPT ok=")?;
    write_u64_dec(emit, u64::from(owned.ok))?;
    write_str(emit, " stage=")?;
    write_u64_dec(emit, u64::from(owned.stage))?;
    write_str(emit, " fw=")?;
    write_u64_hex(emit, owned.fw_cr3)?;
    write_str(emit, " cr3=")?;
    write_u64_hex(emit, owned.cr3)?;
    write_str(emit, " pml4=")?;
    write_u64_hex(emit, owned.pml4)?;
    write_str(emit, " pdpt=")?;
    write_u64_hex(emit, owned.pdpt)?;
    write_str(emit, " pd=")?;
    write_u64_hex(emit, owned.pd)?;
    write_str(emit, " re=")?;
    write_u64_dec(emit, u64::from(owned.rewalk))?;
    write_str(emit, "\n")
}

/// Seed the kernel-owned root and switch `CR3` to it (S09 #42 slice3b, board
/// #44).
///
/// Reads the firmware `CR3` once, builds a [`KernelRoot`] from it, pulls the
/// three output frames from the caller's `FrameAllocator` via
/// [`KernelRoot::extend_alloc`] (never re-issued while live), loads
/// [`KernelRoot::root`] as `CR3`, then re-walks the probe VA through the new
/// root. Success means the translation is byte-identical to firmware while
/// the probe path's PD is now a writable kernel-owned frame — the structural
/// replacement for the `CR0.WP=0` window that #37 used to mutate the
/// read-only firmware PD.
///
/// Fail closed: an `extend_alloc` refusal returns the frames and leaves the
/// firmware `CR3` loaded; a post-swap re-walk mismatch returns `ok=0` and the
/// caller must not split (the new root is still a valid copy, so no
/// exception escapes).
///
/// # Safety
/// Post-EBS only, on the boot thread with `cli` in effect: reads/writes
/// `CR3`, dereferences physical tables through the identity map, and
/// [`KernelRoot::extend_alloc`] writes the three fresh frames through
/// [`phys_to_table_ptr_mut`].
unsafe fn install_owned_root(
    info: &BootInfo,
    stack_base: u64,
    alloc: &mut FrameAllocator,
) -> OwnedRoot {
    let fw_cr3 = cr3_pml4_base(read_cr3());
    // Capture the firmware translation first: the post-swap check compares
    // the full raw leaf + level, not merely "something resolved".
    let before = walk_full_leaf_raw(fw_cr3, stack_base, |base| phys_to_table_ptr(info, base)).ok();
    let mut root = KernelRoot::new(fw_cr3);
    let chain = match root.extend_alloc(
        stack_base,
        // S11 slice3s: this is the CPL3 user-stack window, so the chain must
        // promote its upper pointers to USER; supervisor chains pass false.
        true,
        |base| phys_to_table_ptr(info, base),
        alloc,
        |base| phys_to_table_ptr_mut(info, base),
    ) {
        Ok(chain) => chain,
        Err(_) => return OwnedRoot::failed(1, fw_cr3),
    };
    // SAFETY: post-EBS boot thread, `cli` held by `efi_main`; the chain is a
    // total copy of the firmware root with only this VA's path re-linked, so
    // the executing code, stack, and every other translation stay mapped.
    unsafe { write_cr3(root.root()) };
    let after = walk_full_leaf_raw(root.root(), stack_base, |base| {
        phys_to_table_ptr(info, base)
    })
    .ok();
    let pd_loc = live_pd_table_for_va(root.root(), stack_base, |base| {
        phys_to_table_ptr(info, base)
    });
    let rewalk =
        before.is_some() && before == after && pd_loc == Some((chain.pd_base, chain.pd_index));
    OwnedRoot {
        ok: rewalk,
        stage: if rewalk { 0 } else { 2 },
        fw_cr3,
        cr3: root.root(),
        pml4: chain.pml4_base,
        pdpt: chain.pdpt_base,
        pd: chain.pd_base,
        rewalk,
    }
}

/// Live U-map install (S09 slice2bb, #30 wiring): allocate 4 frames from the
/// boot thread's shared `FrameAllocator`, resolve the live PT backing the 4 KiB-aligned
/// `user_stack_base()` via [`live_pt_phys_for_va`] (never a caller literal),
/// map it mutably via [`phys_to_table_ptr_mut`], and run the bound
/// [`user_stack_install_store_flush`] entry (encode + store + `invlpg`) with
/// `[USER_STACK_MAP_FLAGS; USER_STACK_PAGES]` and the live NXE pin.
/// Fail-closed `false` on ANY refusal (alloc `None`, PT resolve `None`,
/// bounds-gated mut map `None`, bound entry `false`) with no partial state
/// except consumed frames on a store refusal (allocator-level, fail-loud via
/// the `ok=0` re-walk line, never silent).
///
/// # Safety
/// Post-EBS only, on the boot thread: reads `CR3`/`EFER`, dereferences live
/// firmware tables through [`phys_to_table_ptr`] / [`phys_to_table_ptr_mut`]
/// (identity-mapped), executes `invlpg` via the bound entry.
#[allow(dead_code)]
unsafe fn install_user_stack_mapping(info: &BootInfo, alloc: &mut FrameAllocator) -> bool {
    install_user_stack_mapping_diag(info, alloc).0
}

/// Live-split enable switch (S09 slice2bk #30; root cause pinned by
/// #40/slice2bu; re-enabled structurally by #42 slice3b, board #44). `false`
/// kept the 2M-leaf split diagnostic-only (UMAP stage=2 rsn=7, no live
/// store/swap) after the 2026-10-13 QEMU #PF proved the PD-slot store into the
/// read-only firmware PD table (pdb=0xf803000, pdi=111) escaped fail-closed
/// handling as a CPU exception. #37 opened a scoped `CR0.WP=0` window; #44
/// retires that window by swapping `CR3` to a [`KernelRoot`] whose PD is
/// allocator-owned (the `OWNEDPT ok=1` gate), so the split store needs no
/// WP-off window. Flipped to `true` only alongside a green QEMU proof on the
/// same tree.
const SPLIT_LIVE_SWAP_ENABLED: bool = true;

/// Diag twin of [`install_user_stack_mapping`] (S09 slice2bd, #30; slice2be
/// adds `rsn`; slice2bf adds `pd`; slice2bl adds the [`PtDump`] probe; #44
/// adds stage 5): same install, plus `(stage, rsn, nxe, base, pt_phys,
/// pd_pte)` for the `UMAP` line plus the [`PtDump`] for the `PTDUMP` line.
/// Stage 0 on success, else 1=alloc, 2=pt-resolve, 3=mut-map, 4=store-flush,
/// 5=kernel-owned root (`OWNEDPT`; `rsn` then carries the [`OwnedRoot`]
/// stage 1/2); `rsn` is the [`live_pt_resolve_detail`] reason on stage 2,
/// else 0; `pd_pte` is the raw PD PTE ([`live_pd_pte_for_va]) or
/// STRUCTURAL_FAIL when the upper walk misses. The dump is populated only
/// on the quarantined stage=2 rsn=7 path (the exact probe frame the live
/// path would fill); every other path returns [`PtDump::empty`].
///
/// S09 #42 slice3c (board #45): `alloc` is the boot thread's single
/// [`FrameAllocator`], threaded from `efi_main`. Stack, owned-root chain, and
/// split PT frames all come from it, so no later phase can re-issue a live
/// frame. Re-deriving one here silently handed out frames already owned by
/// this phase (including the live root loaded as `CR3`).
///
/// # Safety
/// Same contract as [`install_user_stack_mapping`].
unsafe fn install_user_stack_mapping_diag(
    info: &BootInfo,
    alloc: &mut FrameAllocator,
) -> (bool, u8, u8, bool, u64, u64, u64, PtDump) {
    let nxe_enabled = efer_nxe_enabled(read_efer());
    let stack_base = user_stack_base();
    let Some(phys_base) = user_stack_alloc_frames(alloc) else {
        return (
            false,
            1,
            0,
            nxe_enabled,
            stack_base,
            STRUCTURAL_FAIL as u64,
            STRUCTURAL_FAIL as u64,
            PtDump::empty(),
        );
    };
    // S09 #42 slice3b (board #44): build and load the kernel-owned shadow
    // root BEFORE the probe PD is touched. `OWNEDPT ok=1` proves the new CR3
    // translates this VA identically and that its PD is the allocator-owned
    // chain frame, so the split below stores into writable RAM with WP=1 and
    // no `CR0.WP=0` window is needed. Any refusal returns stage=5 with the
    // firmware CR3 still loaded (extend failure) or the valid copy loaded
    // (post-swap re-walk mismatch) — no U-map store, no exception.
    let owned = unsafe { install_owned_root(info, stack_base, alloc) };
    let _ = write_ownedpt_line::<Infallible>(owned, &mut com1_emit);
    if !owned.ok {
        return (
            false,
            5,
            owned.stage,
            nxe_enabled,
            stack_base,
            STRUCTURAL_FAIL as u64,
            STRUCTURAL_FAIL as u64,
            PtDump::empty(),
        );
    }
    let cr3 = owned.cr3;
    let pd_raw = live_pd_pte_for_va(cr3, stack_base, |base| phys_to_table_ptr(info, base))
        .unwrap_or(STRUCTURAL_FAIL as u64);
    let (pt_opt, rsn) =
        live_pt_resolve_detail(cr3, stack_base, |base| phys_to_table_ptr(info, base));
    // S09 slice2bi (#30, REVIEW #743 gate): 2M-leaf split path. When the
    // resolve refuses at the PD step (rsn=7) with a PRESENT+PS leaf in
    // `pd_raw`, allocate one PT frame, fill it via `split_2m_leaf_fill`
    // (PAT=1 refuses fail-closed, buffer untouched), swap the PD slot to
    // the new PT, `invlpg` the 4 stack VAs, then re-resolve and fall
    // through to the normal install (which sets USER on exactly the 4
    // stack slots; the other 508 stay supervisor). Alloc/fill failure
    // never swaps: stays `ok=0 stage=2` with no partial state.
    let pt_phys = match pt_opt {
        Some(p) => p,
        None => {
            let is_ps_leaf =
                pd_raw != STRUCTURAL_FAIL as u64 && pd_raw & 1 != 0 && pd_raw & PTE_PS_BIT != 0;
            if rsn != 7 || !is_ps_leaf {
                return (
                    false,
                    2,
                    rsn,
                    nxe_enabled,
                    stack_base,
                    STRUCTURAL_FAIL as u64,
                    pd_raw,
                    PtDump::empty(),
                );
            }
            // S09 slice2bk, root cause re-pinned by #40/slice2bu (#30):
            // live PD-split quarantined to diagnostic-only. Two consecutive
            // QEMU runs fault (#PF U=0 W=1 P=1, CR2=0xf803378) at the
            // PD-slot swap store `(*pd_ptr)[pd_idx] = new_pd`, NOT inside
            // `split_2m_leaf_fill`. #40 pinned the load-bearing frame live:
            // pdb=0xf803000, pdi=111, so CR2 = pd_base + pd_idx*8 =
            // 0xf803000 + 888 = 0xf803378. That frame is the read-only
            // firmware PD table, not a freshly allocated PT frame
            // (slice2bi conflated the two; frame=0x4000 in the live PTDUMP
            // line is the probe frame). Any live store here escapes as a
            // CPU exception, violating the fail-closed ok=0 contract, so
            // return stage=2 rsn=7 with no alloc/store/swap until the
            // RO-table design decision is made (#37). UMAP stays ok=0,
            // USTACK stays ok=0, boot stays PASS.
            //
            // S09 slice2bl (#30, REVIEW #749): before returning, run the
            // read-only [`PtDump`] probe on the exact frame the live path
            // would fill (same allocator order — one `alloc(1)` past the
            // 4 stack frames) and report it on the `PTDUMP` line. No live
            // store: walk + gated identity read only, then free. The
            // `pt=` field carries the probe frame so serial ties UMAP to
            // PTDUMP without a second allocation.
            if !SPLIT_LIVE_SWAP_ENABLED {
                let mut dump = PtDump::empty();
                let cr3_raw = read_cr3();
                dump.cr3 = cr3_raw;
                dump.la57 = cr4_la57_enabled(read_cr4());
                // REVIEW #840 (slice2bu, #40): pin the load-bearing PD table
                // base/index on the boot instead of deducing them from CR2.
                // Pure read-only walk; no live mutation, so the quarantined
                // fail-closed contract is unchanged. If pdb != 0xf803000 the
                // slice2bk verdict is refuted.
                if let Some((pdb, pdi)) =
                    live_pd_table_for_va(cr3, stack_base, |base| phys_to_table_ptr(info, base))
                {
                    dump.pdb = pdb;
                    dump.pdi = pdi as u8;
                }
                if let Some(frame) = alloc.alloc(1) {
                    dump.frame = frame;
                    dump.map = table_base_in_boot_map(info, frame);
                    let base = cr3_pml4_base(cr3_raw);
                    if let Ok((phys, flags)) =
                        walk_full_leaf_flags(base, frame, |b| phys_to_table_ptr(info, b))
                    {
                        dump.wok = true;
                        dump.wphys = phys;
                        dump.wflags = flags.bits();
                    }
                    if let Ok((_, raw, lvl)) =
                        walk_full_leaf_raw(base, frame, |b| phys_to_table_ptr(info, b))
                    {
                        dump.raw = raw;
                        dump.lvl = lvl;
                    }
                    if dump.wok {
                        // Present page per the walker: reads never fault
                        // on RO (only writes do). Sample the first word
                        // through the same bounds-gated mapping layer the
                        // walker uses (REVIEW #751 finding 2: value-checked,
                        // not a tautological flag — `rval` is observed data).
                        if let Some(table) = unsafe { phys_to_table_ptr(info, frame) } {
                            dump.rval = table[0];
                            dump.rdok = true;
                        }
                    }
                    // REVIEW #751 finding 1 cheapest experiment (a): walk the
                    // historic fault-frame base itself so the high-RAM leaf
                    // state is pinned on this boot regardless of where the
                    // quarantined probe frame landed. REVIEW #755 (slice2bn):
                    // walk all three index-111-paradox VAs — base+0,
                    // base+110*8 (last OK store), CR2 (faulting store) — so
                    // one boot disconfirms RO-as-cause (same leaf on all
                    // three) vs split/variance (differing leaves).
                    {
                        let fbase = cr3_pml4_base(cr3_raw);
                        if walk_full_leaf_flags(fbase, FAULT_VA_PROBE, |b| unsafe {
                            phys_to_table_ptr(info, b)
                        })
                        .is_ok()
                        {
                            dump.fwok = true;
                        }
                        if let Ok((_, fraw, flvl)) =
                            walk_full_leaf_raw(fbase, FAULT_VA_PROBE, |b| unsafe {
                                phys_to_table_ptr(info, b)
                            })
                        {
                            dump.fraw = fraw;
                            dump.flvl = flvl;
                        }
                        if walk_full_leaf_flags(fbase, FAULT_VA_IDX110, |b| unsafe {
                            phys_to_table_ptr(info, b)
                        })
                        .is_ok()
                        {
                            dump.awok = true;
                        }
                        if let Ok((_, araw, alvl)) =
                            walk_full_leaf_raw(fbase, FAULT_VA_IDX110, |b| unsafe {
                                phys_to_table_ptr(info, b)
                            })
                        {
                            dump.araw = araw;
                            dump.alvl = alvl;
                        }
                        if walk_full_leaf_flags(fbase, FAULT_VA_CR2, |b| unsafe {
                            phys_to_table_ptr(info, b)
                        })
                        .is_ok()
                        {
                            dump.cwok = true;
                        }
                        if let Ok((_, craw, clvl)) =
                            walk_full_leaf_raw(fbase, FAULT_VA_CR2, |b| unsafe {
                                phys_to_table_ptr(info, b)
                            })
                        {
                            dump.craw = craw;
                            dump.clvl = clvl;
                        }
                    }
                    let _ = alloc.free(frame, 1);
                }
                return (
                    false,
                    2,
                    7,
                    nxe_enabled,
                    stack_base,
                    dump.frame,
                    pd_raw,
                    dump,
                );
            }
            let Some(pt_frame) = alloc.alloc(1) else {
                return (
                    false,
                    2,
                    7,
                    nxe_enabled,
                    stack_base,
                    STRUCTURAL_FAIL as u64,
                    pd_raw,
                    PtDump::empty(),
                );
            };
            let pd_loc =
                live_pd_table_for_va(cr3, stack_base, |base| phys_to_table_ptr(info, base));
            let Some((pd_table_phys, pd_idx)) = pd_loc else {
                let _ = alloc.free(pt_frame, 1);
                return (
                    false,
                    2,
                    7,
                    nxe_enabled,
                    stack_base,
                    STRUCTURAL_FAIL as u64,
                    pd_raw,
                    PtDump::empty(),
                );
            };
            // S09 #42 slice3b (board #44): the split target MUST be the
            // allocator-owned PD frame the loaded kernel root points at, not
            // a firmware table. This is the structural replacement for the
            // #37 CR0.WP=0 window: the store is a plain write to fresh,
            // writable RAM, so a mismatch here is refused rather than
            // mutated under a WP-off window.
            if pd_table_phys != owned.pd {
                let _ = alloc.free(pt_frame, 1);
                return (
                    false,
                    3,
                    0,
                    nxe_enabled,
                    stack_base,
                    STRUCTURAL_FAIL as u64,
                    pd_raw,
                    PtDump::empty(),
                );
            }
            let pd_ptr_opt = unsafe { phys_to_table_ptr_mut(info, pd_table_phys) };
            let pt_new_opt = unsafe { phys_to_table_ptr_mut(info, pt_frame) };
            let (Some(pd_ptr), Some(pt_new_ptr)) = (pd_ptr_opt, pt_new_opt) else {
                let _ = alloc.free(pt_frame, 1);
                return (
                    false,
                    3,
                    0,
                    nxe_enabled,
                    stack_base,
                    STRUCTURAL_FAIL as u64,
                    pd_raw,
                    PtDump::empty(),
                );
            };
            // S09 slice2bk; retargeted to the PD table frame by #41 (#37a);
            // structural writability fixed by #44 (allocator-owned PD).
            // Fail-closed presence gate. The 2026-10-13 QEMU run
            // triple-faulted at the PD-slot store `(*pd_ptr)[pd_idx] =
            // new_pd` (CR2=0xf803378 = pd_table_phys 0xf803000 + pd_idx
            // 111*8; #40 pinned pdb/pdi live). That 0xf803000 frame was the
            // read-only firmware PD table. Under #44 the loaded CR3 resolves
            // this path to the kernel-owned PD (`owned.pd`), so the store no
            // longer depends on firmware table permissions. The presence
            // gate stays as defense-in-depth: `table_base_in_boot_map` only
            // proves BootInfo containment, not live-PTE presence, so every
            // frame a live store targets is still probed through the live
            // walker and refused stage=3 (no live mutation, frame freed)
            // unless PRESENT: pd_table_phys and pt_frame.
            let frame_present = |frame: u64| match walk_full_leaf_flags(cr3, frame, |base| unsafe {
                phys_to_table_ptr(info, base)
            }) {
                Ok((_, flags)) => flags.contains(baseos_kernel::page_table::PageFlags::PRESENT),
                Err(_) => false,
            };
            if !frame_present(pd_table_phys) || !frame_present(pt_frame) {
                let _ = alloc.free(pt_frame, 1);
                return (
                    false,
                    3,
                    0,
                    nxe_enabled,
                    stack_base,
                    STRUCTURAL_FAIL as u64,
                    pd_raw,
                    PtDump::empty(),
                );
            }
            if unsafe { split_2m_leaf_fill(pd_raw, &mut *pt_new_ptr).is_none() } {
                let _ = alloc.free(pt_frame, 1);
                return (
                    false,
                    2,
                    7,
                    nxe_enabled,
                    stack_base,
                    STRUCTURAL_FAIL as u64,
                    pd_raw,
                    PtDump::empty(),
                );
            }
            let Some(new_pd) = encode_pd_table_entry(pt_frame, pd_raw) else {
                let _ = alloc.free(pt_frame, 1);
                return (
                    false,
                    2,
                    7,
                    nxe_enabled,
                    stack_base,
                    STRUCTURAL_FAIL as u64,
                    pd_raw,
                    PtDump::empty(),
                );
            };
            // Swap-then-flush ordering (REVIEW #743 risk 2; REVIEW #745
            // risk 2 note): PD pointer swap first, then invlpg the 4 stack
            // VAs, then re-walk. One INVLPG suffices to drop the cached 2M
            // large-page TLB entry (Intel SDM: INVLPG invalidates any TLB
            // entry for the linear address, including a large page
            // containing it), so flushing all 4 stack aliases is strictly
            // more than enough; the other 508 aliases map the same phys
            // as supervisor and are re-covered by the re-walk gate. The
            // re-walk `ok=1` is the gate for the USTACK flip (CPL3 proof
            // rides next slice).
            unsafe {
                (*pd_ptr)[pd_idx] = new_pd;
                let mut i = 0usize;
                while i < USER_STACK_PAGES {
                    if let Some(va) = stack_base.checked_add((i as u64) * 4096) {
                        invlpg_split_page(va);
                    }
                    i += 1;
                }
            }
            let (re_opt, re_rsn) =
                live_pt_resolve_detail(cr3, stack_base, |base| phys_to_table_ptr(info, base));
            let Some(re_phys) = re_opt else {
                // REVIEW #745 risk 1 fix: undo the live mutation before
                // failing closed. Restore the original 2M leaf, flush the
                // same 4 VAs (drops the half-installed PT mapping from the
                // TLB), free the PT frame, and return ok=0 stage=2 with the
                // re-walk reason — no live mutation escapes on this path.
                unsafe {
                    (*pd_ptr)[pd_idx] = pd_raw;
                    let mut i = 0usize;
                    while i < USER_STACK_PAGES {
                        if let Some(va) = stack_base.checked_add((i as u64) * 4096) {
                            invlpg_split_page(va);
                        }
                        i += 1;
                    }
                }
                let _ = alloc.free(pt_frame, 1);
                return (
                    false,
                    2,
                    re_rsn,
                    nxe_enabled,
                    stack_base,
                    STRUCTURAL_FAIL as u64,
                    pd_raw,
                    PtDump::empty(),
                );
            };
            re_phys
        }
    };
    let Some(pt_ptr) = phys_to_table_ptr_mut(info, pt_phys) else {
        return (
            false,
            3,
            0,
            nxe_enabled,
            stack_base,
            pt_phys,
            pd_raw,
            PtDump::empty(),
        );
    };
    let pages = [USER_STACK_MAP_FLAGS; USER_STACK_PAGES];
    // SAFETY: post-EBS boot thread, `pt` is the live PT resolved above,
    // `cli` in effect (same contract as `invlpg_page`).
    let ok = unsafe {
        user_stack_install_store_flush(&mut *pt_ptr, stack_base, phys_base, &pages, nxe_enabled)
    };
    if ok {
        (
            true,
            0,
            0,
            nxe_enabled,
            stack_base,
            pt_phys,
            pd_raw,
            PtDump::empty(),
        )
    } else {
        (
            false,
            4,
            0,
            nxe_enabled,
            stack_base,
            pt_phys,
            pd_raw,
            PtDump::empty(),
        )
    }
}

/// Kernel-bound pid the CPL3 probe's `GetPid` call must return (S11 slice3t).
/// `Process::new` refuses only pid 0, so 1 is the smallest legal value.
const SYSCALL_PROBE_PID: u64 = 1;

/// Kernel-bound receiver pid for the live `Send`/`Recv` probe (S11 slice3v).
/// Distinct from [`SYSCALL_PROBE_PID`] because `Send` refuses a self-send; the
/// current process sends to this mailbox and receives the kernel-seeded one.
const SYSCALL_RECEIVER_PID: u64 = 2;

/// `UCODE` stage tag for a failed `USER_CODE` program write (S11 #57): the
/// probe bytes never landed, so mapping the page would only execute zeros.
const UCODE_STAGE_PROGRAM_WRITE: u8 = 4;

/// `UCODE` stage tag for a failed syscall-probe process bind (S11 slice3t):
/// the probe's `GetPid` would dispatch with no kernel current process and
/// print `SYSCALL ok=0`, so boot fails closed before mapping the code page.
const UCODE_STAGE_SYSCALL_BIND: u8 = 5;

/// `UCODE` stage tag for a failed receiver/seed bind (S11 slice3v): `Send`
/// would have no destination and `Recv` no queued message, so both would fail
/// closed and the live proof would be missing.
const UCODE_STAGE_IPC_BIND: u8 = 6;

/// `UCODE` stage tag for a failed address-space bind (S11 slice3v): without a
/// recorded root `current_address_space` refuses before `open`, so `Send`/
/// `Recv` never reach the copy backend.
const UCODE_STAGE_ADDRESS_SPACE: u8 = 7;

/// `UCODE` stage tag for a failed live payload stage (S11 slice3v): the split
/// remapped `user_stack_base()` to allocator frames, so `ping!` must be written
/// through the *live* leaf and read back; a resolve/content miss means the
/// copy-in backend would read allocator garbage, so boot fails closed.
const UCODE_STAGE_SEND_PAYLOAD: u8 = 8;

/// Stage tag for the `UCODE` line (S11 #57): 0 = code page mapped, 1 =
/// provenance refusal, 2 = PT resolve miss, 3 = mapper refusal. Pure so the
/// guest call site and host tests share one mapping.
fn ucode_stage(result: &Result<u64, UserCodeEntryError>) -> u8 {
    match result {
        Ok(_) => 0,
        Err(UserCodeEntryError::Provenance(_)) => 1,
        Err(UserCodeEntryError::TableResolveMiss) => 2,
        Err(UserCodeEntryError::Map(_)) => 3,
    }
}

/// Live `USER_CODE` map (S11 #57): walk the live kernel root **once** through
/// [`map_user_code_beside_stack_from_root`], rewriting the `USER_CODE` BSS
/// leaf to U+X beside the already-installed `USER_STACK` split leaf, then
/// `invlpg` the code VA. Returns `(ok, stage, pte)` for the `UCODE` line.
///
/// The mutable table is reached with `*mut [u64; 512]::as_mut` under the
/// post-EBS single-threaded contract; the combined resolver derives the PT
/// frame from the same walk, so the guest cannot pair a foreign table.
///
/// # Safety
/// Post-EBS only, on the boot thread, after
/// [`install_user_stack_mapping_diag`] split the leaf and loaded the
/// kernel-owned root (`USTACK ok=1`); dereferences identity-mapped tables and
/// executes `invlpg`.
unsafe fn install_user_code_mapping(info: &BootInfo) -> (bool, u8, u64) {
    let root = KernelRoot::new(cr3_pml4_base(read_cr3()));
    let code_base = user_code_base();
    let stack_base = user_stack_base();
    let lookup = |base| phys_to_table_ptr(info, base);
    let table_mut = |frame| -> Option<&mut [u64; 512]> {
        unsafe { phys_to_table_ptr_mut(info, frame).and_then(|ptr| ptr.as_mut()) }
    };
    let result =
        map_user_code_beside_stack_from_root(&root, code_base, stack_base, lookup, table_mut);
    let stage = ucode_stage(&result);
    match result {
        Ok(pte) => {
            unsafe { invlpg_split_page(code_base) };
            (true, 0, pte)
        }
        Err(_) => (false, stage, STRUCTURAL_FAIL as u64),
    }
}

/// Emit the one-line `UCODE` diag (S11 #57): `UCODE ok=<0|1> stage=<n>
/// code=0x... stack=0x... pte=0x...`. `ok=1` proves the live-root walk bound
/// the split PD entry and the code page became a present U+X 4 KiB leaf.
fn write_ucode_line<E>(
    ok: bool,
    stage: u8,
    code_base: u64,
    stack_base: u64,
    pte: u64,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "UCODE ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " stage=")?;
    write_u64_dec(emit, u64::from(stage))?;
    write_str(emit, " code=")?;
    write_u64_hex(emit, code_base)?;
    write_str(emit, " stack=")?;
    write_u64_hex(emit, stack_base)?;
    write_str(emit, " pte=")?;
    write_u64_hex(emit, pte)?;
    write_str(emit, "\n")
}

/// Live USTACK probe (S09 slice2av, #30 remainder; slice2bb re-walks after
/// the live U-map install): read live `CR3` +
/// `EFER.NXE`, walk the guest `USER_STACK` BSS base via
/// [`user_stack_walk_report`] with the identity-map lookup, and return the
/// tri-state outcome. The caller emits it through the sole COM1
/// [`write_ustack_report`] site. Slice2bb: the caller installs the live
/// U-map first, so the re-walk proves `ok=1 valid`; any install/store
/// refusal leaves the walk refusing (`ok=0`) fail-closed.
///
/// # Safety
/// Post-EBS only, on the boot thread: reads `CR3`/`EFER` and dereferences
/// firmware page tables through [`phys_to_table_ptr`] (identity-mapped).
unsafe fn probe_ustack(info: &BootInfo) -> UserStackWalkOutcome {
    let cr3 = cr3_pml4_base(read_cr3());
    let nxe_enabled = efer_nxe_enabled(read_efer());
    let base = user_stack_base();
    user_stack_walk_report(
        cr3,
        base,
        |table_base| phys_to_table_ptr(info, table_base),
        nxe_enabled,
    )
}

/// S06 slice 7 live-RSP probe: three 8 KiB stacks, 16-byte aligned so
/// `Thread::new` accepts them. Static (not stack) so the boot stack stays
/// small; single-threaded boot owns them exclusively post-EBS. Slice26b
/// consumes `THREAD_STACK_C` as the third hop of the guest 1->2->3->1 live
/// multi-hop `jmp` chain (layout + host dispatch parity were pinned in
/// slice26a; this slice jumps it live).
#[repr(align(16))]
#[allow(dead_code)]
struct AlignedStack([u8; 8192]);

static mut THREAD_STACK_A: AlignedStack = AlignedStack([0; 8192]);
static mut THREAD_STACK_B: AlignedStack = AlignedStack([0; 8192]);
static mut THREAD_STACK_C: AlignedStack = AlignedStack([0; 8192]);
static mut SWITCH_LATENCIES: LatencySamples = LatencySamples::new();

/// S12 slice2 (board #72): guest-visible RAM disk for the live block proof.
/// 16 blocks (8 KiB) live in BSS so the boot stack is unchanged; the boot
/// thread is the only borrower post-EBS.
#[cfg(not(test))]
static mut BLOCK_DEVICE: RamDisk<PROOF_BLOCKS> = RamDisk::new();

/// S13 slice1 (board #75): fake PCIe config + controller register window +
/// Identify Controller payload for the host-first discovery proof. The real
/// ECAM mapping and admin-queue identify arrive in slice 2; this fixture
/// exercises the exact production discovery path end-to-end in the guest.
#[cfg(not(test))]
const NVME_FAKE_BDF: Bdf = Bdf::new(0, 3, 0);

#[cfg(not(test))]
static NVME_ECAM: ConfigShim<8> = ConfigShim::new(NVME_FAKE_BDF, {
    let mut config = [0u32; 8];
    config[0] = 0x0010_1B36;
    config[PCI_CLASS_OFFSET as usize / 4] = 0x0108_0200;
    config[PCI_BAR0_OFFSET as usize / 4] = 0xFE00_0004;
    config
});

#[cfg(not(test))]
static NVME_REGS: RegisterShim = RegisterShim::new(0x03FF, 0x0001_0300, 0x0046_0000, 1);

#[cfg(not(test))]
static NVME_IDENTIFY: [u8; 4096] = identify_fixture(
    0x1B36,
    0x1B36,
    b"BASEOFAKE12345678901",
    b"BASEO-NVME-FAKE-CONTROLLER-0123456789XYZ",
    5,
);

/// Switch samples per boot (S07 slice57, #21): the guest `probe_sched_switch`
/// times the already-proven live hop this many times into static storage so
/// the `SWITCH-LAT` population carries a first tail (count=N, still
/// `valid=0` while N < 1000). Small (16) to keep the TCG boot window short;
/// each iteration re-emits `THREAD-RUN id=2` (e2e gates on presence, not
/// count). Host pins the count=N reduce shape without live swaps.
const SWITCH_SAMPLE_N: usize = 16;

/// Same-boot empty-pair floor + last raw switch delta backing the `SWITCH-LAT`
/// `floor=` / `last_raw=` fields (S07 slice55, #21 R3 floor-visibility half;
/// slice57: N-loop keeps one floor, stashes the last raw).
/// Written once by the guest `probe_sched_switch` alongside the corrected
/// samples (`raw_i = tsc_delta(start_i, end_i)`, corrected = `raw_i`
/// saturating-sub `floor`; per-iteration `debug_assert` pins the relation at
/// record time); read once by the `report_switch_latencies` call site. Zero
/// until the probe runs, so an un-sampled boot still emits an explicit
/// `floor=0 last_raw=0` pair instead of a missing field. Single-threaded boot
/// owns both statics (same `cli` contract as `SWITCH_LATENCIES`; kept
/// unconditional like `SWITCH_LATENCIES` so the host-test build of the
/// report call site compiles — the host probe never writes them).
static mut SWITCH_LAST_FLOOR: u64 = 0;
static mut SWITCH_LAST_RAW: u64 = 0;

fn storage_disjoint(storage: usize, size: usize, stacks: &[usize; 3], stack_size: usize) -> bool {
    let Some(end) = storage.checked_add(size) else {
        return false;
    };
    stacks.iter().all(|&start| {
        start
            .checked_add(stack_size)
            .is_some_and(|stack_end| end <= start || stack_end <= storage)
    })
}

/// Slice51 invariant extended by slice56 (REVIEW #550 R1): the
/// `SWITCH_LATENCIES` population AND the `SWITCH_LAST_FLOOR` / `SWITCH_LAST_RAW`
/// context statics all live off the three thread stacks. Each static is
/// checked disjoint from every stack via [`storage_disjoint`].
fn switch_latency_storage_disjoint() -> bool {
    let stacks = [
        core::ptr::addr_of!(THREAD_STACK_A) as usize,
        core::ptr::addr_of!(THREAD_STACK_B) as usize,
        core::ptr::addr_of!(THREAD_STACK_C) as usize,
    ];
    let stack_size = core::mem::size_of::<AlignedStack>();
    storage_disjoint(
        core::ptr::addr_of!(SWITCH_LATENCIES) as usize,
        core::mem::size_of::<LatencySamples>(),
        &stacks,
        stack_size,
    ) && storage_disjoint(
        core::ptr::addr_of!(SWITCH_LAST_FLOOR) as usize,
        core::mem::size_of::<u64>(),
        &stacks,
        stack_size,
    ) && storage_disjoint(
        core::ptr::addr_of!(SWITCH_LAST_RAW) as usize,
        core::mem::size_of::<u64>(),
        &stacks,
        stack_size,
    )
}

/// Caller-owned two-way save slot (S06 slice 12): `run_on_thread_stack_
/// with_save` spills the boot `RSP` here before switching, so the save
/// lives in caller memory (ping-pong capable) rather than only on the new
/// stack. Zero until the `THREAD-SAVE` probe runs.
#[cfg(not(test))]
static mut THREAD_RSP_SAVE: u64 = 0;

/// Second caller-owned slot (S06 slice 13): the nested B->A hop spills
/// the thread-B `RSP` here via `swap_stacks_via_slots`, so the full
/// A->B->A ping-pong leaves both directions' stacks in memory. Zero
/// until the `THREAD-PONG` probe runs.
#[cfg(not(test))]
static mut THREAD_RSP_SAVE_B: u64 = 0;

/// Second-thread entry: runs ON the swapped-to stack (the `call` in
/// `run_on_thread_stack` pushes its return address there, and this body
/// spills its own frame there). Emits the proof line, then returns so the
/// probe restores the boot stack. If the new `RSP` were unmapped or
/// misaligned this faults and e2e fails on the missing lines.
extern "C" fn thread_b_entry() {
    let mut emit = com1_emit;
    let _ = write_str(&mut emit, "THREAD-RUN id=2\n");
}

// S06 slice 10: naked hostile callee — trashes the full callee-saved set
// (`rbx`, `rbp`, `r12`-`r15`) then returns. `global_asm` (no compiler
// prologue/epilogue), so the trash is real as seen by the caller:
// `run_on_thread_stack`'s caller-stack push/pop must undo it, or the
// boot thread corrupts within a few stress iterations (fail-loud via
// missing `THREAD-CS` line, never silent). Slice 9 covered only
// `rbx`/`rbp`/`r12`-`r14`, leaving the old `r15`-as-RSP spill untested
// (REVIEW #291 gap 2); slice 10 spills old `RSP` to the new stack and
// trashes `r15` too, so the SPoF path is proven.
#[cfg(not(test))]
core::arch::global_asm!(
    r#"
    .global thread_clobber_asm
    thread_clobber_asm:
        movabs rbx, 0xDEADDEADDEADDEAD
        movabs rbp, 0xBEEFBEEFBEEFBEEF
        movabs r12, 0x1212121212121212
        movabs r13, 0x1313131313131313
        movabs r14, 0x1414141414141414
        movabs r15, 0x1515151515151515
        ret
"#
);

#[cfg(not(test))]
extern "C" {
    fn thread_clobber_asm();
}

/// Emit the one-line `THREAD-SAVE` diagnostic (S06 slice 12, first true
/// two-way half): `THREAD-SAVE ok=<0|1> save=<0x...>` — `ok` is 1 only
/// when `run_on_thread_stack_with_save` ran `thread_b_entry` on the
/// swap-target stack, returned to the boot stack, AND the caller-owned
/// save slot holds a nonzero 16-byte-aligned boot `RSP` (proves the save
/// to memory happened, not just the new-stack return slot).
#[cfg(not(test))]
fn write_thread_save_line<E>(
    ok: bool,
    save: u64,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "THREAD-SAVE ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " save=")?;
    write_u64_hex(emit, save)?;
    write_str(emit, "\n")
}

/// Two-way save-slot probe (S06 slice 12): resolve the same `swap_target`
/// triple, run `thread_b_entry` through `run_on_thread_stack_with_save`
/// with `THREAD_RSP_SAVE` as the caller-owned slot, then check the slot
/// is a nonzero 16-byte-aligned `RSP` and emit the `THREAD-SAVE` line.
/// Liveness (return) + save proof; full A->B->A ping-pong is the next
/// slice. Never panics.
///
/// # Safety
/// Post-EBS only, same contract as [`probe_thread_swap`]: owns the static
/// stacks plus the save slot, `cli` in effect, COM1 exclusive.
#[cfg(not(test))]
unsafe fn probe_thread_save<E>(emit: &mut impl FnMut(u8) -> Result<(), E>) -> Result<bool, E> {
    let base_a = core::ptr::addr_of!(THREAD_STACK_A) as u64;
    let base_b = core::ptr::addr_of!(THREAD_STACK_B) as u64;
    let entry_b = thread_b_entry as *const () as u64;
    let (a, b) = match (
        Thread::new(1, base_a, 8192, 0x1000),
        Thread::new(2, base_b, 8192, entry_b),
    ) {
        (Ok(a), Ok(b)) => (a, b),
        _ => {
            write_thread_save_line::<E>(false, 0, emit)?;
            return Ok(false);
        }
    };
    let (_, top, entry) = match swap_target(&[a, b], 1) {
        Ok(t) => t,
        Err(_) => {
            write_thread_save_line::<E>(false, 0, emit)?;
            return Ok(false);
        }
    };
    if entry == 0 {
        write_thread_save_line::<E>(false, 0, emit)?;
        return Ok(false);
    }
    // Nonzero-only gate at the transmute (S06 hardening): the `entry == 0`
    // check above stays as the first fail-closed layer; `entry_as_func`
    // re-enforces it where the fn pointer materializes, so a future edit
    // cannot drop the check without the transmute refusing.
    let func = match entry_as_func(entry) {
        Some(f) => f,
        None => {
            write_thread_save_line::<E>(false, 0, emit)?;
            return Ok(false);
        }
    };
    let slot = core::ptr::addr_of_mut!(THREAD_RSP_SAVE);
    // Fail-closed: zero the slot first so a no-save path prints ok=0
    // instead of a stale nonzero value.
    core::ptr::write_volatile(slot, 0);
    run_on_thread_stack_with_save(slot, top, func);
    let saved = core::ptr::read_volatile(slot);
    let ok = saved != 0 && saved & 0xF == 0;
    write_thread_save_line::<E>(ok, if ok { saved } else { 0 }, emit)?;
    Ok(ok)
}

#[cfg(test)]
unsafe fn probe_thread_save<E>(emit: &mut impl FnMut(u8) -> Result<(), E>) -> Result<bool, E> {
    // Host covers the triple-resolution shape (no live RSP swap).
    let _ = emit;
    let a = Thread::new(1, 0x1000_0000, 8192, 0x1000).unwrap();
    let b = Thread::new(2, 0x2000_0000, 8192, 0x2000).unwrap();
    Ok(swap_target(&[a, b], 1).is_ok())
}

/// Pong entry (S06 slice 13): runs ON THE BOOT STACK inside the nested
/// B->A hop (`swap_stacks_via_slots` loaded the boot `RSP` from
/// `THREAD_RSP_SAVE`). Emits the nested proof line, then returns so the
/// nested epilogue restores thread-B and the outer epilogue restores boot.
/// If the slot LOAD were bogus this faults and e2e fails on the missing
/// lines. Kept separate from `thread_b_entry` so the earlier THREAD /
/// THREAD-SAVE probes keep their simple-return shape.
#[cfg(not(test))]
extern "C" fn thread_pong_entry() {
    let mut emit = com1_emit;
    let _ = write_str(&mut emit, "THREAD-PONG-RUN id=1\n");
}

/// Ping-pong thread-B entry (S06 slices 13-14): runs ON THREAD-B via the
/// outer `run_on_thread_stack_with_save` (which spilled boot `RSP` to
/// `THREAD_RSP_SAVE`). Performs the nested B->A hop: read-once
/// `read_volatile` of slot A (REVIEW #303 risk 3: exactly one read, value
/// travels in a register — asm never re-reads the slot), resolve the pong
/// `entry` through the `swap_target` triple for B->A (REVIEW #303 risk 2:
/// no hardcoded entry — the same gate future `swap` asm must use), and run
/// it on the loaded boot `RSP` via the slot-to-value switch. Return resumes
/// B, then the outer epilogue resumes boot — the full A->B->A round trip.
/// Kept separate from `thread_b_entry` so the earlier probes are untouched.
#[cfg(not(test))]
extern "C" fn thread_b_pingpong_entry() {
    unsafe {
        // Read-once: single volatile read of the boot-RSP slot; the value
        // below travels in a register into `swap_stacks_via_slots`.
        let boot_rsp = core::ptr::read_volatile(core::ptr::addr_of!(THREAD_RSP_SAVE));
        if boot_rsp == 0 || boot_rsp & 0xF != 0 {
            return;
        }
        // Entry via the triple (B->A), not a hardcoded reference: rebuild
        // the same descriptors the outer probe used (A entry = pong, B
        // entry = self) and resolve through `swap_target`.
        let base_a = core::ptr::addr_of!(THREAD_STACK_A) as u64;
        let base_b = core::ptr::addr_of!(THREAD_STACK_B) as u64;
        let pong_addr = thread_pong_entry as *const () as u64;
        let self_addr = thread_b_pingpong_entry as *const () as u64;
        let (a, b) = match (
            Thread::new(1, base_a, 8192, pong_addr),
            Thread::new(2, base_b, 8192, self_addr),
        ) {
            (Ok(a), Ok(b)) => (a, b),
            _ => return,
        };
        let (_, _, entry_a) = match swap_target(&[a, b], 2) {
            Ok(t) => t,
            Err(_) => return,
        };
        if entry_a == 0 {
            return;
        }
        let pong = match entry_as_func(entry_a) {
            Some(f) => f,
            None => return,
        };
        swap_stacks_via_slots(core::ptr::addr_of_mut!(THREAD_RSP_SAVE_B), boot_rsp, pong);
    }
}

/// Emit the one-line `THREAD-PONG` diagnostic (S06 slice 13, the LOAD
/// half that closes REVIEW #299): `THREAD-PONG ok=<0|1> save_a=<0x...>
/// save_b=<0x...>` — `ok` is 1 only when the outer save-slot hop ran
/// `thread_b_pingpong_entry` on the swap-target stack, the nested
/// slot-to-slot hop ran `thread_pong_entry` on the loaded boot `RSP`
/// (`THREAD-PONG-RUN` line above proves the LOAD executed), both hops
/// returned, AND both caller-owned slots hold nonzero 16-byte-aligned
/// `RSP` values (proves STORE + LOAD in both directions through memory).
#[cfg(not(test))]
fn write_thread_pong_line<E>(
    ok: bool,
    save_a: u64,
    save_b: u64,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "THREAD-PONG ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " save_a=")?;
    write_u64_hex(emit, save_a)?;
    write_str(emit, " save_b=")?;
    write_u64_hex(emit, save_b)?;
    write_str(emit, "\n")
}

/// Full A->B->A ping-pong probe (S06 slices 13-14): resolve the
/// `swap_target` triple for A->B (thread B entry IS `thread_b_pingpong_
/// entry`, so the triple `entry` half is the function actually called —
/// REVIEW #303 risk 2: no discarded `(_, top, _)` + hardcoded transmute),
/// zero both slots (stale-nonzero fail-open guard), run the triple `entry`
/// through `run_on_thread_stack_with_save` with `THREAD_RSP_SAVE` as slot
/// A; the B entry nests the slot-to-value switch (slot B <- B `RSP`,
/// target = read-once boot `RSP` value, entry = B->A triple entry) running
/// `thread_pong_entry` on the loaded boot stack. Checks both slots and
/// emits the `THREAD-PONG` line. Never panics.
///
/// # Safety
/// Post-EBS only, same contract as [`probe_thread_save`]: owns the static
/// stacks plus both save slots, `cli` in effect, COM1 exclusive.
#[cfg(not(test))]
unsafe fn probe_thread_pingpong<E>(emit: &mut impl FnMut(u8) -> Result<(), E>) -> Result<bool, E> {
    let base_a = core::ptr::addr_of!(THREAD_STACK_A) as u64;
    let base_b = core::ptr::addr_of!(THREAD_STACK_B) as u64;
    // Both entries are real fn addresses in the triple: A = pong (used by
    // the nested B->A hop via its own `swap_target` resolve), B = pingpong
    // (called below through the outer triple `entry`, not hardcoded).
    let pong_addr = thread_pong_entry as *const () as u64;
    let pingpong_addr = thread_b_pingpong_entry as *const () as u64;
    let (a, b) = match (
        Thread::new(1, base_a, 8192, pong_addr),
        Thread::new(2, base_b, 8192, pingpong_addr),
    ) {
        (Ok(a), Ok(b)) => (a, b),
        _ => {
            write_thread_pong_line::<E>(false, 0, 0, emit)?;
            return Ok(false);
        }
    };
    let (_, top, entry_b) = match swap_target(&[a, b], 1) {
        Ok(t) => t,
        Err(_) => {
            write_thread_pong_line::<E>(false, 0, 0, emit)?;
            return Ok(false);
        }
    };
    if entry_b == 0 || entry_b != pingpong_addr {
        write_thread_pong_line::<E>(false, 0, 0, emit)?;
        return Ok(false);
    }
    let slot_a = core::ptr::addr_of_mut!(THREAD_RSP_SAVE);
    let slot_b = core::ptr::addr_of_mut!(THREAD_RSP_SAVE_B);
    // Fail-closed: zero both slots first so a no-save path prints ok=0
    // instead of a stale nonzero value (same guard as `probe_thread_save`).
    core::ptr::write_volatile(slot_a, 0);
    core::ptr::write_volatile(slot_b, 0);
    let func_b = match entry_as_func(entry_b) {
        Some(f) => f,
        None => {
            write_thread_pong_line::<E>(false, 0, 0, emit)?;
            return Ok(false);
        }
    };
    run_on_thread_stack_with_save(slot_a, top, func_b);
    let saved_a = core::ptr::read_volatile(slot_a);
    let saved_b = core::ptr::read_volatile(slot_b);
    let ok = saved_a != 0 && saved_a & 0xF == 0 && saved_b != 0 && saved_b & 0xF == 0;
    write_thread_pong_line::<E>(
        ok,
        if ok { saved_a } else { 0 },
        if ok { saved_b } else { 0 },
        emit,
    )?;
    Ok(ok)
}

#[cfg(test)]
unsafe fn probe_thread_pingpong<E>(emit: &mut impl FnMut(u8) -> Result<(), E>) -> Result<bool, E> {
    // Host covers the triple-resolution shape (no live RSP swap): the same
    // descriptors the guest builds must resolve through `swap_target`.
    let _ = emit;
    let a = Thread::new(1, 0x1000_0000, 8192, 0x1000).unwrap();
    let b = Thread::new(2, 0x2000_0000, 8192, 0x2000).unwrap();
    Ok(swap_target(&[a, b], 1).is_ok())
}

/// Emit the one-line `THREAD-CS` diagnostic: `THREAD-CS ok=<0|1> iter=<n>`
/// — `ok` is 1 only when the 16-iteration clobber stress loop ran on the
/// swap-target stack and returned every time.
#[cfg(not(test))]
fn write_thread_cs_line<E>(
    ok: bool,
    iters: u64,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "THREAD-CS ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " iter=")?;
    write_u64_dec(emit, iters)?;
    write_str(emit, "\n")
}

/// Emit the one-line `THREAD` diagnostic after the `RMBZ` line:
/// `THREAD ok=<0|1> id=<n> top=<0x...> entry=<0x...>` — `ok` is 1 only
/// when two `Thread::new` descriptors validated, `swap_target` resolved,
/// and `run_on_thread_stack` ran `thread_b_entry` on the new `RSP` and
/// returned (the `THREAD-RUN` line above proves the new stack executed).
/// Failure prints `ok=0` with the sentinel `top`/`entry` zeroed so serial
/// never shows a plausible-but-unproven `RSP`/`RIP`.
fn write_thread_line<E>(
    ok: bool,
    id: u64,
    top: u64,
    entry: u64,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "THREAD ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " id=")?;
    write_u64_dec(emit, id)?;
    write_str(emit, " top=")?;
    write_u64_hex(emit, top)?;
    write_str(emit, " entry=")?;
    write_u64_hex(emit, entry)?;
    write_str(emit, "\n")
}

/// Emit the one-line `SCHED-SWITCH` diagnostic (S06 slice18, minimal
/// guest-switch wiring, slice19 persistent two-hop): `SCHED-SWITCH ok=<0|1> from=<n> to=<m>` — `ok`
/// is 1 only when a `Scheduler` table (boot 1 + thread 2) dispatched
/// 1->2, the `swap_target` triple for the same pair agreed on id 2, and
/// the triple entry ran on the target stack and returned, plus a second
/// 2->1 dispatch/triple agreement on the same table (resolved only).
/// First-dispatch parks nothing (boot stays `Ready`), so the line pins guest/host parity:
/// scheduler pick == swap-gate pick == executed entry.
fn write_sched_line<E>(
    ok: bool,
    from: u64,
    to: u64,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "SCHED-SWITCH ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " from=")?;
    write_u64_dec(emit, from)?;
    write_str(emit, " to=")?;
    write_u64_dec(emit, to)?;
    write_str(emit, "\n")
}

/// Emit the one-line `SWITCH-LAT` diagnostic (S07 slice54, #21 R3 reduce
/// half; slice55 adds `floor=` / `last_raw=`, slice59 renames `raw=` to
/// `last_raw=` per REVIEW #554 R2 so N > 1 cannot misread as min-explaining):
/// `SWITCH-LAT ok=<0|1> count=<n>
/// min=<n> med=<n> p99=<n> max=<n> valid=<0|1> dropped=<n> floor=<n>
/// last_raw=<n>` — terminal [`LatencySamples::reduce`] of the static
/// `SWITCH_LATENCIES` population plus the same-boot measurement context.
/// `ok` is 1 only when the buffer is non-empty (failure zeroes count/stats
/// so an empty buffer cannot pass). `valid` mirrors `p99_valid` (1 only
/// when count >= 1000); with the current [`SWITCH_SAMPLE_N`]-per-boot loop
/// it is 0 by design until the N grows to a full tail. `floor` is the
/// single-boot `empty_tsc_pair` overhead subtracted from each `raw_i`
/// (`last_raw` displays the last iteration's uncorrected `tsc_delta`); each
/// corrected sample recorded is `raw_i` saturating-sub `floor`. A `min` of 0 means
/// floor-limited (raw switch delta below the empty-pair overhead floor,
/// common on coarse/emulated TSC — see `switch_sample_delta`), not a true
/// zero-cost switch; 0 samples are kept in the population, never dropped.
/// The `floor=` / `last_raw=` suffix is appended after `dropped=` so existing
/// `SWITCH-LAT ok=1` / `count=` / `dropped=` substring gates stay
/// byte-identical.
#[allow(clippy::too_many_arguments)]
fn write_switch_lat_line<E>(
    ok: bool,
    count: u64,
    min: u64,
    med: u64,
    p99: u64,
    max: u64,
    p99_valid: bool,
    dropped: u64,
    floor: u64,
    last_raw: u64,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "SWITCH-LAT ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " count=")?;
    write_u64_dec(emit, count)?;
    write_str(emit, " min=")?;
    write_u64_dec(emit, min)?;
    write_str(emit, " med=")?;
    write_u64_dec(emit, med)?;
    write_str(emit, " p99=")?;
    write_u64_dec(emit, p99)?;
    write_str(emit, " max=")?;
    write_u64_dec(emit, max)?;
    write_str(emit, " valid=")?;
    write_u64_dec(emit, u64::from(p99_valid))?;
    write_str(emit, " dropped=")?;
    write_u64_dec(emit, dropped)?;
    write_str(emit, " floor=")?;
    write_u64_dec(emit, floor)?;
    write_str(emit, " last_raw=")?;
    write_u64_dec(emit, last_raw)?;
    write_str(emit, "\n")
}

/// Reduce a latency population and emit the `SWITCH-LAT` line (S07
/// slice54, #21 R3 reduce half; slice55 threads `floor` / `raw` through).
/// Terminal: [`LatencySamples::reduce`] sorts in place, so the buffer
/// refuses further records after this call. Empty (or
/// already-consumed-and-empty) populations emit the zeroed `ok=0` shape
/// (with the caller-provided `floor` / `raw` context) and return
/// `Ok(false)`; otherwise emits `ok=1` from the stats and returns
/// `Ok(true)`. Never panics.
fn report_switch_latencies<E>(
    samples: &mut LatencySamples,
    floor: u64,
    last_raw: u64,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<bool, E> {
    match samples.reduce() {
        None => {
            write_switch_lat_line::<E>(
                false,
                0,
                0,
                0,
                0,
                0,
                false,
                samples.dropped(),
                floor,
                last_raw,
                emit,
            )?;
            Ok(false)
        }
        Some(st) => {
            let s: LatencyStats = st;
            write_switch_lat_line::<E>(
                true,
                s.count as u64,
                s.min,
                s.median,
                s.p99,
                s.max,
                s.p99_valid,
                s.dropped,
                floor,
                last_raw,
                emit,
            )?;
            Ok(true)
        }
    }
}

/// Minimal scheduler-driven switch post-`ExitBootServices`: build the same
/// two descriptors the `THREAD` probe uses, drive the pick through
/// `Scheduler::dispatch_gated` under `IrqGuard` (`cli` on the guest; not
/// `switch_stub` directly), resolve the live
/// `RSP`/`RIP` through `swap_target`, require both picks to agree, run the
/// triple entry on the target stack, and emit the `SCHED-SWITCH` line.
/// Fail-closed (`ok=0`) on any spawn/dispatch/triple mismatch — never runs
/// a disagreeing entry. Never panics.
///
/// S06 slice19 (REVIEW #338 R1): the table is persistent, not one-shot —
/// after the live 1->2 hop a second `dispatch` must return 2->1 with the
/// B->A `swap_target` triple agreeing on id 1 (resolved only, not
/// executed: thread-1 entry `0x1000` is a placeholder, not a callable fn).
/// The emitted line is unchanged (`ok=1 from=1 to=2` covers the live hop).
///
/// # Safety
/// Post-EBS only, same contract as [`probe_thread_swap`]: owns the static
/// stacks, `cli` in effect, COM1 exclusive.
///
/// Host `cargo test` builds link `baseos_kernel` as a dependency (its
/// `cfg(test)` live-swap stubs do NOT apply), so the live `run_on_thread_
/// stack` path must never execute on the host — the `#[cfg(test)]` stub
/// below covers the dispatch/triple parity shape instead (live proof is
/// e2e-only, same pattern as `probe_thread_save`).
#[cfg(not(test))]
unsafe fn probe_sched_switch<E>(emit: &mut impl FnMut(u8) -> Result<(), E>) -> Result<bool, E> {
    if !switch_latency_storage_disjoint() {
        write_sched_line::<E>(false, 1, 0, emit)?;
        return Ok(false);
    }
    let base_a = core::ptr::addr_of!(THREAD_STACK_A) as u64;
    let base_b = core::ptr::addr_of!(THREAD_STACK_B) as u64;
    let entry_b = thread_b_entry as *const () as u64;
    let (a, b) = match (
        Thread::new(1, base_a, 8192, 0x1000),
        Thread::new(2, base_b, 8192, entry_b),
    ) {
        (Ok(a), Ok(b)) => (a, b),
        _ => {
            write_sched_line::<E>(false, 1, 0, emit)?;
            return Ok(false);
        }
    };
    let mut sched = Scheduler::new(1);
    if !sched.spawn(a) || !sched.spawn(b) {
        write_sched_line::<E>(false, 1, 0, emit)?;
        return Ok(false);
    }
    // S06 preempt-IRQ gate (task #19): both dispatch picks run under `cli`.
    let gate = IrqGuard::enter();
    let next = match sched.dispatch_gated(&gate) {
        Ok(n) => n,
        Err(_) => {
            write_sched_line::<E>(false, 1, 0, emit)?;
            return Ok(false);
        }
    };
    let (id, top, entry) = match swap_target(&[a, b], 1) {
        Ok(t) => t,
        Err(_) => {
            write_sched_line::<E>(false, 1, 0, emit)?;
            return Ok(false);
        }
    };
    if next != id || next != 2 || entry == 0 {
        write_sched_line::<E>(false, 1, id, emit)?;
        return Ok(false);
    }
    let func = match entry_as_func(entry) {
        Some(f) => f,
        None => {
            write_sched_line::<E>(false, 1, id, emit)?;
            return Ok(false);
        }
    };
    // S07 slice53 (#21 R3 guest half) + slice57 (N-loop): overhead-corrected
    // switch samples into static storage. Warmed fenced reads bracket ONLY
    // the already-proven live hop above, so the timing cannot change the
    // ok=1 path; each record is best-effort (a full/terminal buffer must not
    // flip the line). One floor for the boot, N timed hops; the stashed raw
    // is the last iteration's (per-iteration relation pinned debug-only so
    // release/TGC timing is untouched).
    warm_tsc();
    let floor = empty_tsc_pair();
    let mut last_raw = 0u64;
    let mut i = 0usize;
    while i < SWITCH_SAMPLE_N {
        let start = read_tsc_fenced();
        run_on_thread_stack(top, func);
        let end = read_tsc_fenced();
        let raw = tsc_delta(start, end);
        let sample = switch_sample_delta(start, end, floor);
        // S07 slice56 (REVIEW #550 R2 guest half): pin the display relation
        // at the source — raw-floor == sample, per iteration now.
        // Debug-only so release/TGC timing is untouched; a drift would mean
        // the SWITCH-LAT suffix no longer explains the samples.
        debug_assert_eq!(raw.saturating_sub(floor), sample);
        let _ = (&mut *core::ptr::addr_of_mut!(SWITCH_LATENCIES)).record(sample);
        last_raw = raw;
        i += 1;
    }
    // S07 slice55 (#21 R3 floor-visibility half; slice57: last-raw): stash
    // same-boot context for the SWITCH-LAT floor=/last_raw= suffix (best-effort,
    // never flips ok).
    *core::ptr::addr_of_mut!(SWITCH_LAST_FLOOR) = floor;
    *core::ptr::addr_of_mut!(SWITCH_LAST_RAW) = last_raw;
    // Persistent-table proof: second hop 2->1 agrees with the B->A triple.
    let next2 = match sched.dispatch_gated(&gate) {
        Ok(n) => n,
        Err(_) => {
            write_sched_line::<E>(false, 1, next, emit)?;
            return Ok(false);
        }
    };
    let (id2, _, _) = match swap_target(&[a, b], 2) {
        Ok(t) => t,
        Err(_) => {
            write_sched_line::<E>(false, 1, next, emit)?;
            return Ok(false);
        }
    };
    if next2 != 1 || id2 != 1 {
        write_sched_line::<E>(false, 1, next, emit)?;
        return Ok(false);
    }
    write_sched_line::<E>(true, 1, next, emit)?;
    Ok(true)
}

#[cfg(test)]
unsafe fn probe_sched_switch<E>(emit: &mut impl FnMut(u8) -> Result<(), E>) -> Result<bool, E> {
    // `baseos_kernel` dependency builds use the guest asm path here).
    let a = Thread::new(1, 0x1000_0000, 8192, 0x1000).unwrap();
    let b = Thread::new(2, 0x2000_0000, 8192, 0x2000).unwrap();
    let mut sched = Scheduler::new(1);
    if !sched.spawn(a) || !sched.spawn(b) {
        write_sched_line::<E>(false, 1, 0, emit)?;
        return Ok(false);
    }
    // S06 preempt-IRQ gate (task #19, host mirror of the guest `cli` gate).
    let gate = IrqGuard::enter();
    let next = match sched.dispatch_gated(&gate) {
        Ok(n) => n,
        Err(_) => {
            write_sched_line::<E>(false, 1, 0, emit)?;
            return Ok(false);
        }
    };
    let (id, _, entry) = match swap_target(&[a, b], 1) {
        Ok(t) => t,
        Err(_) => {
            write_sched_line::<E>(false, 1, 0, emit)?;
            return Ok(false);
        }
    };
    if next != id || next != 2 || entry == 0 {
        write_sched_line::<E>(false, 1, id, emit)?;
        return Ok(false);
    }
    // Persistent-table proof (slice19): second hop 2->1, same as guest.
    let next2 = match sched.dispatch_gated(&gate) {
        Ok(n) => n,
        Err(_) => {
            write_sched_line::<E>(false, 1, next, emit)?;
            return Ok(false);
        }
    };
    let (id2, _, _) = match swap_target(&[a, b], 2) {
        Ok(t) => t,
        Err(_) => {
            write_sched_line::<E>(false, 1, next, emit)?;
            return Ok(false);
        }
    };
    if next2 != 1 || id2 != 1 {
        write_sched_line::<E>(false, 1, next, emit)?;
        return Ok(false);
    }
    write_sched_line::<E>(true, 1, next, emit)?;
    Ok(true)
}

/// Live-state snapshot mirror (S06 slice26b): rebuild a `Thread` at the
/// scheduler-observed lifecycle state, from a base (all-`Ready`)
/// descriptor. Transitions from base are only `Ready`->`Running` or a
/// same-state no-op, so the gate below always succeeds on a healthy
/// replay; a mismatch fails closed (`None`) instead of feeding
/// `swap_target` a divergent table (slice25 rule: static all-`Ready`
/// would hide `Running`).
fn chain_live_as(t: Thread, st: ThreadState) -> Option<Thread> {
    let mut m = t;
    if m.state() != st && (!m.set_state(st) || m.state() != st) {
        return None;
    }
    Some(m)
}

/// Emit one `THREAD-JUMP-CHAIN hop=<n>` leg line (S06 slice26b): each live
/// `jmp` landing prints its hop before resolving the next leg, so the
/// serial proves the never-return order 2 then 3 then 1.
fn write_chain_hop_line<E>(hop: u64, emit: &mut impl FnMut(u8) -> Result<(), E>) -> Result<(), E> {
    write_str(emit, "THREAD-JUMP-CHAIN hop=")?;
    write_u64_dec(emit, hop)?;
    write_str(emit, "\n")
}

/// Emit the terminal `THREAD-JUMP-CHAIN` line (S06 slice26b):
/// `THREAD-JUMP-CHAIN ok=1 chain=1231` only when all three legs resolved
/// (dispatch + live triple + gate + entry) and the serial already carries
/// hop=2, hop=3, hop=1 in order; any refusal emits
/// `THREAD-JUMP-CHAIN ok=0 chain=0000` and never jumps.
fn write_thread_jump_chain_line<E>(
    ok: bool,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "THREAD-JUMP-CHAIN ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    if ok {
        write_str(emit, " chain=1231\n")
    } else {
        write_str(emit, " chain=0000\n")
    }
}

/// Resolve one chain leg through scheduler + live triple + gates (S06
/// slice26b, shared by the guest hops and the host parity stub): the leg
/// re-derives the same three descriptors the probe built (entries ARE the
/// hop fn addresses, so the triple `entry` half is the function actually
/// jumped to — no hardcoded transmute), requires `Scheduler::dispatch`
/// pick == live `swap_target` triple == expected next AND
/// `check_jump_entry` AND `!jump_rsp_refuses` AND the triple entry equals
/// the expected hop address, and returns the `(top, func)` to jump with.
/// Any refusal returns `None` with no register or stack touch.
///
/// S06 preempt-IRQ gate (task #19): the pick-then-`dispatch_gated` runs
/// under `&IrqGuard` (`cli` on the guest), so a timer IRQ cannot land
/// between the pre-check pick and the dispatch mark and double-dispatch
/// the same target.
fn chain_leg(
    sched: &mut Scheduler,
    a0: Thread,
    b0: Thread,
    c0: Thread,
    leg: u64,
    want_entry: u64,
    gate: &IrqGuard,
) -> Option<(u64, extern "C" fn())> {
    let expect = if leg == 3 { 1 } else { leg + 1 };
    if sched.current() != leg {
        return None;
    }
    if sched.pick_next() != Ok(expect) {
        return None;
    }
    let (st1, st2, st3) = match (sched.state_of(1), sched.state_of(2), sched.state_of(3)) {
        (Some(x), Some(y), Some(z)) => (x, y, z),
        _ => return None,
    };
    let live = match (
        chain_live_as(a0, st1),
        chain_live_as(b0, st2),
        chain_live_as(c0, st3),
    ) {
        (Some(a), Some(b), Some(c)) => [a, b, c],
        _ => return None,
    };
    let (id, top, entry) = swap_target(&live, sched.current()).ok()?;
    if id != expect || entry != want_entry {
        return None;
    }
    if !check_jump_entry(top, entry) || jump_rsp_refuses(top) {
        return None;
    }
    let func = entry_as_func(entry)?;
    if sched.dispatch_gated(gate) != Ok(expect) {
        return None;
    }
    Some((top, func))
}

/// S06 slice27b live-carry cursor (closes REVIEW #421 gap 2 / risk (a)):
/// the never-return `jmp` chain cannot carry a stack `Scheduler` across
/// hops, so the cursor lives in `.bss` statics, seeded ONCE by leg 1 and
/// advanced hop-by-hop with no fresh replay. `CHAIN_CURSOR` holds the
/// dispatched states + `current`; `CHAIN_CURSOR_SEEDED` refuses a second
/// seed (a re-seed would reset the carried states); `CHAIN_CURSOR_LEGS`
/// counts carried legs so the terminal hop proves 3 live advances, not 3
/// fresh replays. Host `cargo test` covers the same carry shape on a stack
/// `Scheduler` (seed-once + legs on one table, see
/// `chain_cursor_carry_host`); the guest proves it live via the
/// `CHAIN-CURSOR ok=1 legs=3` line the ps1 gates on.
#[cfg(not(test))]
static mut CHAIN_CURSOR: Scheduler = Scheduler::new(1);
#[cfg(not(test))]
static mut CHAIN_CURSOR_SEEDED: bool = false;
#[cfg(not(test))]
static mut CHAIN_CURSOR_LEGS: u64 = 0;

/// Seed the live-carry cursor (S06 slice27b, guest-only): build the same
/// three descriptors the chain uses (entries ARE the hop fn addresses),
/// spawn them into the static cursor once. Returns `true` when this call
/// seeded; `false` when already seeded or any spawn refused (fail-closed,
/// no partial seed: a half-seeded cursor would replay divergently).
/// The leg-1 probe calls this; hops 2/3 never seed.
///
/// # Safety
/// Post-EBS only: exclusively owns the cursor statics, `cli` in effect.
#[cfg(not(test))]
unsafe fn chain_cursor_seed() -> bool {
    // Raw-pointer access throughout (never name the statics directly):
    // direct `CHAIN_CURSOR_SEEDED` reads/writes trip
    // `rust_2024_compatibility static_mut_refs` (shared ref to mutable
    // static); `addr_of!` keeps the guest build warning-free.
    if core::ptr::addr_of!(CHAIN_CURSOR_SEEDED).read() {
        return false;
    }
    let base_a = core::ptr::addr_of!(THREAD_STACK_A) as u64;
    let base_b = core::ptr::addr_of!(THREAD_STACK_B) as u64;
    let base_c = core::ptr::addr_of!(THREAD_STACK_C) as u64;
    let hop1 = thread_jump_chain_hop1 as *const () as u64;
    let hop2 = thread_jump_chain_hop2 as *const () as u64;
    let hop3 = thread_jump_chain_hop3 as *const () as u64;
    let (a0, b0, c0) = match (
        Thread::new(1, base_a, 8192, hop1),
        Thread::new(2, base_b, 8192, hop2),
        Thread::new(3, base_c, 8192, hop3),
    ) {
        (Ok(a), Ok(b), Ok(c)) => (a, b, c),
        _ => return false,
    };
    let cursor = core::ptr::addr_of_mut!(CHAIN_CURSOR);
    if !(*cursor).spawn(a0) || !(*cursor).spawn(b0) || !(*cursor).spawn(c0) {
        return false;
    }
    core::ptr::addr_of_mut!(CHAIN_CURSOR_SEEDED).write(true);
    core::ptr::addr_of_mut!(CHAIN_CURSOR_LEGS).write(0);
    true
}

/// Advance one carried leg on the static cursor (S06 slice27b, guest-only):
/// re-derive the descriptors (deterministic from the static stacks + hop
/// addresses), resolve through [`chain_leg`] against the CARRIED cursor
/// (no replay of earlier legs), bump the leg counter on success, and
/// return the `(top, func)` to jump with. Any refusal returns `None` with
/// no register or stack touch.
///
/// # Safety
/// Post-EBS only: same contract as [`chain_cursor_seed`]; requires the
/// cursor seeded (leg-1 probe seeds before jumping).
#[cfg(not(test))]
unsafe fn chain_cursor_leg(leg: u64) -> Option<(u64, extern "C" fn())> {
    if !core::ptr::addr_of!(CHAIN_CURSOR_SEEDED).read() {
        return None;
    }
    let base_a = core::ptr::addr_of!(THREAD_STACK_A) as u64;
    let base_b = core::ptr::addr_of!(THREAD_STACK_B) as u64;
    let base_c = core::ptr::addr_of!(THREAD_STACK_C) as u64;
    let hop1 = thread_jump_chain_hop1 as *const () as u64;
    let hop2 = thread_jump_chain_hop2 as *const () as u64;
    let hop3 = thread_jump_chain_hop3 as *const () as u64;
    let (a0, b0, c0) = match (
        Thread::new(1, base_a, 8192, hop1),
        Thread::new(2, base_b, 8192, hop2),
        Thread::new(3, base_c, 8192, hop3),
    ) {
        (Ok(a), Ok(b), Ok(c)) => (a, b, c),
        _ => return None,
    };
    let want = if leg == 3 {
        hop1
    } else if leg == 2 {
        hop3
    } else {
        hop2
    };
    let cursor = core::ptr::addr_of_mut!(CHAIN_CURSOR);
    let gate = IrqGuard::enter();
    let out = chain_leg(&mut *cursor, a0, b0, c0, leg, want, &gate)?;
    core::ptr::addr_of_mut!(CHAIN_CURSOR_LEGS)
        .write(core::ptr::addr_of!(CHAIN_CURSOR_LEGS).read() + 1);
    Some(out)
}

/// Emit the `CHAIN-CURSOR` terminal (S06 slice27b):
/// `CHAIN-CURSOR ok=1 legs=3` only when the static cursor carried all
/// three legs live (seed-once + 3 advances + back on 1); any other shape
/// emits `CHAIN-CURSOR ok=0 legs=<n>` and the ps1 gate fails.
fn write_chain_cursor_line<E>(
    ok: bool,
    legs: u64,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "CHAIN-CURSOR ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " legs=")?;
    write_u64_dec(emit, legs)?;
    write_str(emit, "\n")
}

/// Emit the `SCHED-EXIT` diagnostic (S06 slice27b guest join/exit proof):
/// `SCHED-EXIT ok=<0|1> exited=<n> resumed=<m>` — `ok` is 1 only when a
/// live `Scheduler` (boot 1 + threads 2,3) dispatched 1->2 and
/// `exit_current` marked 2 `Done` and resumed 3. Failure zeroes both ids.
fn write_sched_exit_line<E>(
    ok: bool,
    exited: u64,
    resumed: u64,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "SCHED-EXIT ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " exited=")?;
    write_u64_dec(emit, exited)?;
    write_str(emit, " resumed=")?;
    write_u64_dec(emit, resumed)?;
    write_str(emit, "\n")
}

/// Emit the `SCHED-JOIN` diagnostic (S06 slice27b guest join/exit proof):
/// `SCHED-JOIN ok=<0|1> joined=<n>` — `ok` is 1 only when `join(exited)`
/// observes `Done` after the exit above while `join(resumed)` is still
/// false (no phantom join). Failure reports `joined=0`.
fn write_sched_join_line<E>(
    ok: bool,
    joined: u64,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "SCHED-JOIN ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " joined=")?;
    write_u64_dec(emit, joined)?;
    write_str(emit, "\n")
}

/// Emit the `SCHED-STAT` accounting line (S07 slice 1, first measurable
/// scheduler): `SCHED-STAT ok=<0|1> total=<n> r1=<n> r2=<n> r3=<n>` —
/// per-thread dispatch counts after a 1->2->3->1 round. `ok` is 1 only
/// when the round completes with total 3 and each count 1 (fairness
/// baseline); failure zeroes all counts so a short round cannot pass.
fn write_sched_stat_line<E>(
    ok: bool,
    total: u64,
    r1: u64,
    r2: u64,
    r3: u64,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "SCHED-STAT ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " total=")?;
    write_u64_dec(emit, total)?;
    write_str(emit, " r1=")?;
    write_u64_dec(emit, r1)?;
    write_str(emit, " r2=")?;
    write_u64_dec(emit, r2)?;
    write_str(emit, " r3=")?;
    write_u64_dec(emit, r3)?;
    write_str(emit, "\n")
}

/// Live join/exit probe (S06 slice27b, closes REVIEW #421 gap 1): drive a
/// real `Scheduler` through dispatch 1->2, `exit_current` (2 `Done`,
/// resume 3), and `join` observation — the exact primitives the chain
/// cursor will use under a future preempt IRQ — and emit the `SCHED-EXIT`
/// and `SCHED-JOIN` lines. Pure scheduler logic (no `RSP` swap), so the
/// same function runs on host (`cargo test` pins the shapes) and guest
/// (QEMU proves it live; ps1 hard-requires both lines). Never panics.
fn probe_sched_join_exit<E>(emit: &mut impl FnMut(u8) -> Result<(), E>) -> Result<bool, E> {
    let (a, b, c) = match (
        Thread::new(1, 0x1000_0000, 8192, 0x3001),
        Thread::new(2, 0x2000_0000, 8192, 0x3002),
        Thread::new(3, 0x3000_0000, 8192, 0x3003),
    ) {
        (Ok(a), Ok(b), Ok(c)) => (a, b, c),
        _ => {
            write_sched_exit_line::<E>(false, 0, 0, emit)?;
            write_sched_join_line::<E>(false, 0, emit)?;
            return Ok(false);
        }
    };
    let mut sched = Scheduler::new(1);
    if !sched.spawn(a) || !sched.spawn(b) || !sched.spawn(c) {
        write_sched_exit_line::<E>(false, 0, 0, emit)?;
        write_sched_join_line::<E>(false, 0, emit)?;
        return Ok(false);
    }
    // S06 preempt-IRQ gate (task #19): the dispatch + exit picks run under
    // `cli` (guest) via the guard token — same pick, proven masked.
    let gate = unsafe { IrqGuard::enter() };
    if sched.dispatch_gated(&gate) != Ok(2) {
        write_sched_exit_line::<E>(false, 0, 0, emit)?;
        write_sched_join_line::<E>(false, 0, emit)?;
        return Ok(false);
    }
    let resumed = match sched.exit_current_gated(&gate) {
        Ok(n) => n,
        Err(_) => {
            write_sched_exit_line::<E>(false, 0, 0, emit)?;
            write_sched_join_line::<E>(false, 0, emit)?;
            return Ok(false);
        }
    };
    let joined_ok = sched.join(2) && !sched.join(resumed) && resumed == 3;
    if resumed != 3 {
        write_sched_exit_line::<E>(false, 2, resumed, emit)?;
        write_sched_join_line::<E>(false, 0, emit)?;
        return Ok(false);
    }
    write_sched_exit_line::<E>(true, 2, resumed, emit)?;
    if !joined_ok {
        write_sched_join_line::<E>(false, 0, emit)?;
        return Ok(false);
    }
    write_sched_join_line::<E>(true, 2, emit)?;
    Ok(true)
}

/// Accounting probe (S07 slice 1): drive a fresh `Scheduler` through one
/// 1->2->3->1 round under the IRQ gate and emit the `SCHED-STAT` line.
/// Pure scheduler logic (no `RSP` swap), same host/guest shape as the
/// join/exit probe; ps1 hard-requires `SCHED-STAT ok=1 total=3 r1=1 r2=1
/// r3=1`. Never panics.
fn probe_sched_stat<E>(emit: &mut impl FnMut(u8) -> Result<(), E>) -> Result<bool, E> {
    let (a, b, c) = match (
        Thread::new(1, 0x1000_0000, 8192, 0x3001),
        Thread::new(2, 0x2000_0000, 8192, 0x3002),
        Thread::new(3, 0x3000_0000, 8192, 0x3003),
    ) {
        (Ok(a), Ok(b), Ok(c)) => (a, b, c),
        _ => {
            write_sched_stat_line::<E>(false, 0, 0, 0, 0, emit)?;
            return Ok(false);
        }
    };
    let mut sched = Scheduler::new(1);
    if !sched.spawn(a) || !sched.spawn(b) || !sched.spawn(c) {
        write_sched_stat_line::<E>(false, 0, 0, 0, 0, emit)?;
        return Ok(false);
    }
    let gate = unsafe { IrqGuard::enter() };
    if sched.dispatch_gated(&gate) != Ok(2)
        || sched.dispatch_gated(&gate) != Ok(3)
        || sched.dispatch_gated(&gate) != Ok(1)
    {
        write_sched_stat_line::<E>(false, 0, 0, 0, 0, emit)?;
        return Ok(false);
    }
    let (r1, r2, r3) = (
        sched.runs_of(1).unwrap_or(0),
        sched.runs_of(2).unwrap_or(0),
        sched.runs_of(3).unwrap_or(0),
    );
    let total = sched.total_dispatches();
    let ok = total == 3 && r1 == 1 && r2 == 1 && r3 == 1;
    if ok {
        write_sched_stat_line::<E>(true, total, r1, r2, r3, emit)?;
    } else {
        write_sched_stat_line::<E>(false, 0, 0, 0, 0, emit)?;
    }
    Ok(ok)
}

/// Emit the `SCHED-FAIR` fairness-sweep line (S07 slice 2, equal-quantum
/// fairness): `SCHED-FAIR ok=<0|1> total=<n> r1=<n> r2=<n> r3=<n>
/// spread=<n>` — per-thread dispatch counts after ten 1->2->3->1 rounds
/// (30 equal quanta; each `dispatch` is one quantum until the timer slice).
/// `ok` is 1 only when total=30 with 10/10/10 and spread=0; failure zeroes
/// all counts so a short/skewed sweep cannot pass.
fn write_sched_fair_line<E>(
    ok: bool,
    total: u64,
    r1: u64,
    r2: u64,
    r3: u64,
    spread: u64,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "SCHED-FAIR ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " total=")?;
    write_u64_dec(emit, total)?;
    write_str(emit, " r1=")?;
    write_u64_dec(emit, r1)?;
    write_str(emit, " r2=")?;
    write_u64_dec(emit, r2)?;
    write_str(emit, " r3=")?;
    write_u64_dec(emit, r3)?;
    write_str(emit, " spread=")?;
    write_u64_dec(emit, spread)?;
    write_str(emit, "\n")
}

/// Fairness-sweep probe (S07 slice 2): drive a fresh `Scheduler` through
/// ten 1->2->3->1 rounds (30 gated dispatches) and emit the `SCHED-FAIR`
/// line. Same host/guest pure-logic shape as `probe_sched_stat`; ps1
/// hard-requires `SCHED-FAIR ok=1 total=30 r1=10 r2=10 r3=10 spread=0`.
/// A mid-sweep refusal fails loud (zeroed line). Never panics.
fn probe_sched_fair<E>(emit: &mut impl FnMut(u8) -> Result<(), E>) -> Result<bool, E> {
    let (a, b, c) = match (
        Thread::new(1, 0x1000_0000, 8192, 0x3001),
        Thread::new(2, 0x2000_0000, 8192, 0x3002),
        Thread::new(3, 0x3000_0000, 8192, 0x3003),
    ) {
        (Ok(a), Ok(b), Ok(c)) => (a, b, c),
        _ => {
            write_sched_fair_line::<E>(false, 0, 0, 0, 0, 0, emit)?;
            return Ok(false);
        }
    };
    let mut sched = Scheduler::new(1);
    if !sched.spawn(a) || !sched.spawn(b) || !sched.spawn(c) {
        write_sched_fair_line::<E>(false, 0, 0, 0, 0, 0, emit)?;
        return Ok(false);
    }
    let gate = unsafe { IrqGuard::enter() };
    let mut n = 0;
    while n < 30 {
        if sched.dispatch_gated(&gate).is_err() {
            write_sched_fair_line::<E>(false, 0, 0, 0, 0, 0, emit)?;
            return Ok(false);
        }
        n += 1;
    }
    let (r1, r2, r3) = (
        sched.runs_of(1).unwrap_or(0),
        sched.runs_of(2).unwrap_or(0),
        sched.runs_of(3).unwrap_or(0),
    );
    let total = sched.total_dispatches();
    let spread = sched.fairness_spread();
    let ok = total == 30 && r1 == 10 && r2 == 10 && r3 == 10 && spread == 0;
    if ok {
        write_sched_fair_line::<E>(true, total, r1, r2, r3, spread, emit)?;
    } else {
        write_sched_fair_line::<E>(false, 0, 0, 0, 0, 0, emit)?;
    }
    Ok(ok)
}

/// Emit the `SCHED-TRACE` dispatch-order line (S07 slice 3, first tracing):
/// `SCHED-TRACE ok=<0|1> n=<n> t0=<id> t1=<id> t2=<id>` — the first three
/// recorded quanta in dispatch order after one 1->2->3->1 round. `ok` is 1
/// only on `n=3 t0=2 t1=3 t2=1`; failure zeroes all fields so a short or
/// reordered round cannot pass. Prefix-only trace (first 8 quanta kept, no
/// wrap/timestamps yet — those ride with the timer/S08 harness slice).
fn write_sched_trace_line<E>(
    ok: bool,
    n: u64,
    t0: u64,
    t1: u64,
    t2: u64,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "SCHED-TRACE ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " n=")?;
    write_u64_dec(emit, n)?;
    write_str(emit, " t0=")?;
    write_u64_dec(emit, t0)?;
    write_str(emit, " t1=")?;
    write_u64_dec(emit, t1)?;
    write_str(emit, " t2=")?;
    write_u64_dec(emit, t2)?;
    write_str(emit, "\n")
}

/// Trace probe (S07 slice 3): drive a fresh `Scheduler` through one
/// 1->2->3->1 round under the IRQ gate and emit the `SCHED-TRACE` line
/// from the recorded ids (not from the dispatch return values, so the
/// trace path itself is what e2e proves). Ps1 hard-requires
/// `SCHED-TRACE ok=1 n=3 t0=2 t1=3 t2=1`. Never panics.
fn probe_sched_trace<E>(emit: &mut impl FnMut(u8) -> Result<(), E>) -> Result<bool, E> {
    let (a, b, c) = match (
        Thread::new(1, 0x1000_0000, 8192, 0x3001),
        Thread::new(2, 0x2000_0000, 8192, 0x3002),
        Thread::new(3, 0x3000_0000, 8192, 0x3003),
    ) {
        (Ok(a), Ok(b), Ok(c)) => (a, b, c),
        _ => {
            write_sched_trace_line::<E>(false, 0, 0, 0, 0, emit)?;
            return Ok(false);
        }
    };
    let mut sched = Scheduler::new(1);
    if !sched.spawn(a) || !sched.spawn(b) || !sched.spawn(c) {
        write_sched_trace_line::<E>(false, 0, 0, 0, 0, emit)?;
        return Ok(false);
    }
    let gate = unsafe { IrqGuard::enter() };
    if sched.dispatch_gated(&gate) != Ok(2)
        || sched.dispatch_gated(&gate) != Ok(3)
        || sched.dispatch_gated(&gate) != Ok(1)
    {
        write_sched_trace_line::<E>(false, 0, 0, 0, 0, emit)?;
        return Ok(false);
    }
    let (n, t0, t1, t2) = (
        sched.trace_len() as u64,
        sched.trace_at(0).unwrap_or(0),
        sched.trace_at(1).unwrap_or(0),
        sched.trace_at(2).unwrap_or(0),
    );
    let ok = n == 3 && t0 == 2 && t1 == 3 && t2 == 1;
    if ok {
        write_sched_trace_line::<E>(true, n, t0, t1, t2, emit)?;
    } else {
        write_sched_trace_line::<E>(false, 0, 0, 0, 0, emit)?;
    }
    Ok(ok)
}

/// Emit the `SCHED-TRACE-X` exit-path line (S07 slice 4, REVIEW #435
/// residual): `SCHED-TRACE-X ok=<0|1> n=<n> t0=<id> t1=<id>` — the two
/// recorded quanta after dispatch 1->2 then `exit_current` (2 Done,
/// resume 3). `ok` is 1 only on `n=2 t0=2 t1=3`; failure zeroes all
/// fields so a dispatch-only or reordered trace cannot pass.
fn write_sched_trace_x_line<E>(
    ok: bool,
    n: u64,
    t0: u64,
    t1: u64,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "SCHED-TRACE-X ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " n=")?;
    write_u64_dec(emit, n)?;
    write_str(emit, " t0=")?;
    write_u64_dec(emit, t0)?;
    write_str(emit, " t1=")?;
    write_u64_dec(emit, t1)?;
    write_str(emit, "\n")
}

/// Exit-trace probe (S07 slice 4): drive a fresh `Scheduler` through
/// dispatch 1->2 then `exit_current_gated` (2 Done, resume 3) under the
/// IRQ gate and emit the `SCHED-TRACE-X` line from the recorded ids
/// (not the call returns, so e2e proves the `exit_current` record path
/// live — the slice-3 probe only exercised `dispatch`). Ps1
/// hard-requires `SCHED-TRACE-X ok=1 n=2 t0=2 t1=3`. Never panics.
fn probe_sched_trace_exit<E>(emit: &mut impl FnMut(u8) -> Result<(), E>) -> Result<bool, E> {
    let (a, b, c) = match (
        Thread::new(1, 0x1000_0000, 8192, 0x3001),
        Thread::new(2, 0x2000_0000, 8192, 0x3002),
        Thread::new(3, 0x3000_0000, 8192, 0x3003),
    ) {
        (Ok(a), Ok(b), Ok(c)) => (a, b, c),
        _ => {
            write_sched_trace_x_line::<E>(false, 0, 0, 0, emit)?;
            return Ok(false);
        }
    };
    let mut sched = Scheduler::new(1);
    if !sched.spawn(a) || !sched.spawn(b) || !sched.spawn(c) {
        write_sched_trace_x_line::<E>(false, 0, 0, 0, emit)?;
        return Ok(false);
    }
    let gate = unsafe { IrqGuard::enter() };
    if sched.dispatch_gated(&gate) != Ok(2) {
        write_sched_trace_x_line::<E>(false, 0, 0, 0, emit)?;
        return Ok(false);
    }
    if sched.exit_current_gated(&gate) != Ok(3) {
        write_sched_trace_x_line::<E>(false, 0, 0, 0, emit)?;
        return Ok(false);
    }
    let (n, t0, t1) = (
        sched.trace_len() as u64,
        sched.trace_at(0).unwrap_or(0),
        sched.trace_at(1).unwrap_or(0),
    );
    let ok = n == 2 && t0 == 2 && t1 == 3;
    if ok {
        write_sched_trace_x_line::<E>(true, n, t0, t1, emit)?;
    } else {
        write_sched_trace_x_line::<E>(false, 0, 0, 0, emit)?;
    }
    Ok(ok)
}

/// Emit the `SCHED-TICK` quantum-tick line (S07 slice 5, logical quantum):
/// `SCHED-TICK ok=<0|1> q=<n> used=<n> expired=<0|1> next=<id>` — one
/// dispatch arms `q=QUANTUM_TICKS`, `used` gated ticks consume it,
/// `expired=1` only when the last tick spent the quantum, and `next` is
/// the resched dispatch target. `ok` is 1 only on
/// `q=QUANTUM_TICKS used=QUANTUM_TICKS expired=1 next=3` (currently
/// `q=4 used=4 expired=1 next=3`); failure zeroes all fields so a short
/// count or a missed resched cannot pass.
fn write_sched_tick_line<E>(
    ok: bool,
    q: u64,
    used: u64,
    expired: bool,
    next: u64,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "SCHED-TICK ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " q=")?;
    write_u64_dec(emit, q)?;
    write_str(emit, " used=")?;
    write_u64_dec(emit, used)?;
    write_str(emit, " expired=")?;
    write_u64_dec(emit, u64::from(expired))?;
    write_str(emit, " next=")?;
    write_u64_dec(emit, next)?;
    write_str(emit, "\n")
}

/// Quantum-tick probe (S07 slice 5): drive a fresh `Scheduler` through
/// dispatch 1->2 under one `IrqGuard`, consume exactly `QUANTUM_TICKS`
/// gated ticks (first `q-1` must report not-expired, last must report
/// expired), then `dispatch_gated` to 3 on expiry — the coop model of the
/// future timer-IRQ shape (`tick_gated` under the gate, resched on
/// expiry). Emits the line from the counter values (not the dispatch
/// returns alone), so e2e proves the tick path live. Ps1 hard-requires
/// `SCHED-TICK ok=1 q=4 used=4 expired=1 next=3` (the `QUANTUM_TICKS=4`
/// spelling; a quantum change updates this line + ps1 together). Slice 6:
/// the `ok` gate is const-driven (`used == QUANTUM_TICKS`, no `== 4`
/// literal). Never panics.
fn probe_sched_tick<E>(emit: &mut impl FnMut(u8) -> Result<(), E>) -> Result<bool, E> {
    let (a, b, c) = match (
        Thread::new(1, 0x1000_0000, 8192, 0x3001),
        Thread::new(2, 0x2000_0000, 8192, 0x3002),
        Thread::new(3, 0x3000_0000, 8192, 0x3003),
    ) {
        (Ok(a), Ok(b), Ok(c)) => (a, b, c),
        _ => {
            write_sched_tick_line::<E>(false, 0, 0, false, 0, emit)?;
            return Ok(false);
        }
    };
    let mut sched = Scheduler::new(1);
    if !sched.spawn(a) || !sched.spawn(b) || !sched.spawn(c) {
        write_sched_tick_line::<E>(false, 0, 0, false, 0, emit)?;
        return Ok(false);
    }
    let gate = unsafe { IrqGuard::enter() };
    if sched.dispatch_gated(&gate) != Ok(2) {
        write_sched_tick_line::<E>(false, 0, 0, false, 0, emit)?;
        return Ok(false);
    }
    if sched.quantum_left() != QUANTUM_TICKS {
        write_sched_tick_line::<E>(false, 0, 0, false, 0, emit)?;
        return Ok(false);
    }
    let mut used = 0u64;
    while used < QUANTUM_TICKS {
        let expired = sched.tick_gated(&gate);
        used += 1;
        let want_expired = used == QUANTUM_TICKS;
        if expired != want_expired {
            write_sched_tick_line::<E>(false, 0, 0, false, 0, emit)?;
            return Ok(false);
        }
    }
    let next = match sched.dispatch_gated(&gate) {
        Ok(id) => id,
        Err(_) => {
            write_sched_tick_line::<E>(false, 0, 0, false, 0, emit)?;
            return Ok(false);
        }
    };
    let ok = used == QUANTUM_TICKS && next == 3 && sched.quantum_left() == QUANTUM_TICKS;
    if ok {
        write_sched_tick_line::<E>(true, QUANTUM_TICKS, used, true, next, emit)?;
    } else {
        write_sched_tick_line::<E>(false, 0, 0, false, 0, emit)?;
    }
    Ok(ok)
}

/// Resolve the `from` leg on the CARRIED cursor and `jmp` (S06 slice27b,
/// guest-only): earlier legs already advanced the static cursor on the
/// stacks below us, so there is NO replay loop — leg `from` resolves
/// against the carried states and jumps, never returning. Leg 1 seeds the
/// cursor first (seed refusal = fail-closed, no jump). Any refusal returns
/// `false` with no register or stack touch.
///
/// # Safety
/// Post-EBS only, same contract as [`probe_thread_swap`]: owns the static
/// stacks plus the cursor statics, `cli` in effect, COM1 exclusive.
#[cfg(not(test))]
unsafe fn chain_resolve_and_jump(from: u64) -> bool {
    if from == 1 && !core::ptr::addr_of!(CHAIN_CURSOR_SEEDED).read() && !chain_cursor_seed() {
        return false;
    }
    match chain_cursor_leg(from) {
        Some((top, func)) => jump_to_thread_stack(top, func),
        None => false,
    }
}

/// Terminal cursor check (S06 slice27b, guest-only): proves the static
/// cursor carried all three legs live — seeded once, 3 advances, back on
/// 1 — with NO fresh replay. Returns `(ok, legs)` for the two terminal
/// lines.
///
/// # Safety
/// Same contract as [`chain_resolve_and_jump`].
#[cfg(not(test))]
unsafe fn chain_cursor_terminal() -> (bool, u64) {
    let legs = core::ptr::addr_of!(CHAIN_CURSOR_LEGS).read();
    let seeded = core::ptr::addr_of!(CHAIN_CURSOR_SEEDED).read();
    let current = (*core::ptr::addr_of!(CHAIN_CURSOR)).current();
    (seeded && legs == 3 && current == 1, legs)
}

/// Chain hop 2 (S06 slice26b): runs ON thread-B's stack (no return address
/// was pushed — `jmp`, not `call`), so this function MUST NEVER `ret`.
/// Emits the legacy single-hop shapes (`THREAD-JUMP-RUN id=2` +
/// `THREAD-JUMP ok=1 id=2`: leg 1->2 IS the retired slice22 probe, same
/// triple+gate, so its serial evidence is preserved) plus the chain
/// `hop=2` line, then resolves leg 2->3 and jumps to hop 3. On refusal
/// emits `CHAIN ok=0` and chains to bring-up from here (PF/EXC still fire
/// — e2e fails on the missing ok=1, never on a silent hang).
#[cfg(not(test))]
extern "C" fn thread_jump_chain_hop2() -> ! {
    let mut emit = com1_emit;
    let _ = write_str(&mut emit, "THREAD-JUMP-RUN id=2\n");
    let _ = write_thread_jump_line::<core::convert::Infallible>(true, 2, &mut emit);
    let _ = write_chain_hop_line::<core::convert::Infallible>(2, &mut emit);
    unsafe {
        let _ = chain_resolve_and_jump(2);
        let _ = write_thread_jump_chain_line::<core::convert::Infallible>(false, &mut emit);
        let _ = write_chain_cursor_line::<core::convert::Infallible>(false, 1, &mut emit);
        baseos_kernel::bring_up_cpu_and_prove_exception();
    }
}

/// Chain hop 3 (S06 slice26b): runs ON thread-C's stack, MUST NEVER `ret`.
/// Emits `hop=3`, resolves leg 3->1, jumps to hop 1; refusal funnels to
/// bring-up like hop 2.
#[cfg(not(test))]
extern "C" fn thread_jump_chain_hop3() -> ! {
    let mut emit = com1_emit;
    let _ = write_chain_hop_line::<core::convert::Infallible>(3, &mut emit);
    unsafe {
        let _ = chain_resolve_and_jump(3);
        let _ = write_thread_jump_chain_line::<core::convert::Infallible>(false, &mut emit);
        let _ = write_chain_cursor_line::<core::convert::Infallible>(false, 2, &mut emit);
        baseos_kernel::bring_up_cpu_and_prove_exception();
    }
}

/// Chain hop 1, terminal (S06 slice26b + slice27b live-carry): runs back
/// ON the boot-stack region's thread-A descriptor (`THREAD_STACK_A`), MUST
/// NEVER `ret`. Emits `hop=1`, proves the STATIC cursor carried all three
/// legs live (seed-once + 3 advances + back on 1, no fresh replay) via
/// [`chain_cursor_terminal`], emits the terminal
/// `THREAD-JUMP-CHAIN ok=1 chain=1231` line plus the
/// `CHAIN-CURSOR ok=1 legs=3` carry proof, then chains into
/// `bring_up_cpu_and_prove_exception` (GDT/IDT + live `#PF` touch, which
/// emits `PF ok=1` then chains `#DE` → `EXC ok=1`) — the boot never
/// resumes on any earlier stack by construction.
#[cfg(not(test))]
extern "C" fn thread_jump_chain_hop1() -> ! {
    let mut emit = com1_emit;
    let _ = write_chain_hop_line::<core::convert::Infallible>(1, &mut emit);
    unsafe {
        let (ok, legs) = chain_cursor_terminal();
        let _ = write_thread_jump_chain_line::<core::convert::Infallible>(ok, &mut emit);
        let _ = write_chain_cursor_line::<core::convert::Infallible>(ok, legs, &mut emit);
        baseos_kernel::bring_up_cpu_and_prove_exception();
    }
}

/// Emit the one-line `THREAD-JUMP` diagnostic (S06 slice22):
/// `THREAD-JUMP ok=<0|1> id=<n>` — `ok` is 1 only when the
/// `swap_target` triple AND the supplemental [`check_jump_entry`] gate
/// both passed on the same pair and the `jmp` landed (the
/// `THREAD-JUMP-RUN` line above proves the new stack executed). `ok=0`
/// is emitted by the probe without jumping (fail-closed funnel: the
/// caller stays on the boot stack and falls through to the legacy
/// bring-up, so `PF`/`EXC` still fire — e2e fails on the missing ok=1,
/// never on a silent hang).
fn write_thread_jump_line<E>(
    ok: bool,
    id: u64,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "THREAD-JUMP ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " id=")?;
    write_u64_dec(emit, id)?;
    write_str(emit, "\n")
}

/// Live 1->2->3->1 multi-hop `jmp`-entry probe (S06 slice26b): build the
/// three descriptors from the static stacks (entries ARE the hop fn
/// addresses), resolve leg 1->2 through [`chain_leg`] (dispatch + live
/// triple + gate + entry, never gate-alone) and `jmp` to hop 2 — the hops
/// continue the chain (2->3, 3->1) and hop 1 terminals with ok=1 plus the
/// bring-up chain. Success never returns. On any refusal emit
/// `THREAD-JUMP-CHAIN ok=0 chain=0000` and return `Ok(false)` (caller falls
/// through to the legacy bring-up — failure evidence, never silent).
///
/// # Safety
/// Post-EBS only, same contract as [`probe_thread_swap`]: owns the static
/// stacks, `cli` in effect, COM1 exclusive.
///
/// Host `cargo test` builds cover the 3-leg parity shape only (no live
/// `RSP` swap — same pattern as `probe_sched_switch`).
#[cfg(not(test))]
unsafe fn probe_thread_jump_chain<E>(
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<bool, E> {
    // Success jumps to hop 2 and never returns; reaching the line below
    // means the leg-1 resolve refused.
    let _ = chain_resolve_and_jump(1);
    write_thread_jump_chain_line::<E>(false, emit)?;
    write_chain_cursor_line::<E>(false, 0, emit)?;
    Ok(false)
}

#[cfg(test)]
unsafe fn probe_thread_jump_chain<E>(
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<bool, E> {
    // Host covers the 3-leg dispatch + live-triple + gate parity shape
    // (no live RSP swap): the same descriptors the guest builds must
    // resolve through `chain_leg` on every leg 1->2->3->1.
    let a = Thread::new(1, 0x1000_0000, 8192, 0x3001).unwrap();
    let b = Thread::new(2, 0x2000_0000, 8192, 0x3002).unwrap();
    let c = Thread::new(3, 0x3000_0000, 8192, 0x3003).unwrap();
    let mut sched = Scheduler::new(1);
    if !sched.spawn(a) || !sched.spawn(b) || !sched.spawn(c) {
        write_thread_jump_chain_line::<E>(false, emit)?;
        return Ok(false);
    }
    let mut leg = 1u64;
    while leg <= 3 {
        let expect = if leg == 3 { 1 } else { leg + 1 };
        let want = if leg == 3 {
            0x3001
        } else if leg == 2 {
            0x3003
        } else {
            0x3002
        };
        let gate = IrqGuard::enter();
        if chain_leg(&mut sched, a, b, c, leg, want, &gate).is_none() {
            write_thread_jump_chain_line::<E>(false, emit)?;
            return Ok(false);
        }
        write_chain_hop_line::<E>(expect, emit)?;
        leg += 1;
    }
    write_thread_jump_chain_line::<E>(true, emit)?;
    Ok(true)
}

/// Refusal-demo outcome funnel (S06 slice22 R3, REVIEW #368 fix): the
/// single place the `THREAD-JUMP ok=0 id=0` shape is emitted vs the
/// fail-loud gate-accept marker. `refused=true` (both bad values refused)
/// emits exactly `THREAD-JUMP ok=0 id=0` and returns `Ok(false)` (caller
/// falls through, PF/EXC still fire downstream). `refused=false` (a gate
/// accepted a corrupt value — regressed gate) emits the DISTINCT marker
/// `THREAD-JUMP-REFUSAL-FAIL gate_accepted=1` — never the `ok=0` shape —
/// and returns `Ok(true)` (divergent return so host tests and `efi_main`
/// can tell accept from refuse). The distinct marker plus the missing
/// `ok=0` line makes `boot-uefi.ps1` fail visibly (negative
/// `THREAD-JUMP-REFUSAL-FAIL` gate + required `THREAD-JUMP ok=0 id=0`
/// gate); `efi_main` additionally skips the live jump on `Ok(true)` so
/// the `ok=1` line goes missing too. Never panics.
fn emit_refusal_demo_result<E>(
    refused: bool,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<bool, E> {
    if refused {
        write_thread_jump_line::<E>(false, 0, emit)?;
        return Ok(false);
    }
    write_str(emit, "THREAD-JUMP-REFUSAL-FAIL gate_accepted=1\n")?;
    Ok(true)
}

/// Forced-refusal demo (S06 slice22 R2, hardened R3 per REVIEW #368):
/// proves the `THREAD-JUMP ok=0 id=0` funnel shape live in QEMU. Builds a
/// deliberately bad triple (null entry, so `Thread::new` refuses; plus a
/// `check_jump_entry` refusal on a zero top) and funnels the outcome
/// through [`emit_refusal_demo_result`]: healthy gates emit exactly one
/// `THREAD-JUMP ok=0 id=0` line and return `Ok(false)`; the caller falls
/// through (PF/EXC still fire downstream), so the serial proves refusal
/// does not hang or skip the fault chain. A regressed gate (either bad
/// value accepted) emits `THREAD-JUMP-REFUSAL-FAIL gate_accepted=1` and
/// returns `Ok(true)` — never the `ok=0` shape — so the `ok=0` serial line
/// actually proves refusal (the old R2 code emitted `ok=0` on both
/// branches, a tautology REVIEW #368). Runs BEFORE the live jump probe so
/// one healthy boot shows both `ok=0` (refusal shape) and `ok=1` (live jump).
fn probe_thread_jump_refusal_demo<E>(
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<bool, E> {
    // Corrupt entry: null entry refuses at construction.
    let bad_entry = Thread::new(1, 0x1000_0000, 8192, 0);
    // Corrupt top: zero top refuses at the supplemental gate.
    let bad_top_gate = check_jump_entry(0, 0x2000);
    let refused = bad_entry.is_err() && !bad_top_gate;
    emit_refusal_demo_result::<E>(refused, emit)
}

/// Live thread-stack swap post-`ExitBootServices`: build two descriptors
/// from the static stacks, resolve the round-robin target through
/// `swap_target` (the same gate future `swap` asm must use), run the
/// returned `entry` on the target stack, and emit the `THREAD` line.
///
/// REVIEW #287 risk 2: the call goes through the `entry` half of the
/// `swap_target` triple (transmuted to `extern "C" fn()`), not a direct
/// `thread_b_entry` reference — the emitted `entry=` hex is the address
/// actually called, so the triple is proven callable end-to-end. A null
/// or garbage `entry` faults loudly (missing lines fail e2e).
///
/// Returns the `(ok, id, top, entry)` the line reports. Never panics.
///
/// # Safety
/// Post-EBS only, on the boot thread: owns the static stacks, `cli` in
/// effect (caller upholds it — same contract as `bring_up_cpu...`), COM1
/// exclusive. A bad stack faults loudly (missing lines fail e2e).
unsafe fn probe_thread_swap<E>(
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(bool, u64, u64, u64), E> {
    let base_a = core::ptr::addr_of!(THREAD_STACK_A) as u64;
    let base_b = core::ptr::addr_of!(THREAD_STACK_B) as u64;
    let entry_b = thread_b_entry as *const () as u64;
    let (a, b) = match (
        Thread::new(1, base_a, 8192, 0x1000),
        Thread::new(2, base_b, 8192, entry_b),
    ) {
        (Ok(a), Ok(b)) => (a, b),
        _ => {
            write_thread_line::<E>(false, 0, 0, 0, emit)?;
            return Ok((false, 0, 0, 0));
        }
    };
    let (id, top, entry) = match swap_target(&[a, b], 1) {
        Ok(t) => t,
        Err(_) => {
            write_thread_line::<E>(false, 0, 0, 0, emit)?;
            return Ok((false, 0, 0, 0));
        }
    };
    if entry == 0 {
        write_thread_line::<E>(false, 0, 0, 0, emit)?;
        return Ok((false, 0, 0, 0));
    }
    let func = match entry_as_func(entry) {
        Some(f) => f,
        None => {
            write_thread_line::<E>(false, 0, 0, 0, emit)?;
            return Ok((false, 0, 0, 0));
        }
    };
    run_on_thread_stack(top, func);
    write_thread_line::<E>(true, id, top, entry, emit)?;
    Ok((true, id, top, entry))
}

/// S06 slice 10 callee-saved stress + preservation, slice 11 `rbp`
/// read-only proof: resolve the same `swap_target` triple, run the naked
/// clobber stub on the target stack 16 times through
/// `run_on_thread_stack` (liveness), then run ONE sentinel preservation
/// check via `callee_saved_survives` plus ONE read-only `rbp` check via
/// `rbp_preserved` (REVIEW #293 risk 1: `rbp` can never take a sentinel
/// write as frame pointer, so it is captured before/after and compared)
/// and emit the `THREAD-CS` line. Any push/pop imbalance corrupts within
/// a few iterations and faults loudly; a swapped-but-balanced pop order
/// (REVIEW #291 gap 1) passes liveness but fails the sentinel compare ->
/// `ok=0`; a missing/unbalanced `push rbp`/`pop rbp` passes the five-reg
/// sentinel (which excludes `rbp`) but fails the read-only compare ->
/// `ok=0`. Returns `Ok(true)` only on full 16-iteration run PLUS both
/// proofs. Never panics.
///
/// # Safety
/// Post-EBS only, same contract as [`probe_thread_swap`]: owns the static
/// stacks, `cli` in effect, COM1 exclusive.
#[allow(unused_variables)]
unsafe fn probe_thread_callee_saved<E>(
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<bool, E> {
    #[cfg(not(test))]
    {
        let base_a = core::ptr::addr_of!(THREAD_STACK_A) as u64;
        let base_b = core::ptr::addr_of!(THREAD_STACK_B) as u64;
        let entry_b = thread_b_entry as *const () as u64;
        let (a, b) = match (
            Thread::new(1, base_a, 8192, 0x1000),
            Thread::new(2, base_b, 8192, entry_b),
        ) {
            (Ok(a), Ok(b)) => (a, b),
            _ => {
                write_thread_cs_line::<E>(false, 0, emit)?;
                return Ok(false);
            }
        };
        let (_, top, _) = match swap_target(&[a, b], 1) {
            Ok(t) => t,
            Err(_) => {
                write_thread_cs_line::<E>(false, 0, emit)?;
                return Ok(false);
            }
        };
        // `thread_clobber_asm` is a naked asm stub: it only writes the
        // callee-saved regs and returns, and `run_on_thread_stack` preserves
        // exactly that set on the caller stack. Transmute the `*const ()`
        // directly (REVIEW #291 nit: the old `as usize as u64 -> as *const ()`
        // round-trip loses provenance for no reason).
        let clobber_ptr = thread_clobber_asm as *const ();
        if clobber_ptr.is_null() {
            write_thread_cs_line::<E>(false, 0, emit)?;
            return Ok(false);
        }
        // Same nonzero-only gate (the null check above stays as the first
        // layer; the helper refuses it again at the transmute).
        let clobber = match entry_as_func(clobber_ptr as u64) {
            Some(f) => f,
            None => {
                write_thread_cs_line::<E>(false, 0, emit)?;
                return Ok(false);
            }
        };
        let mut k = 0;
        while k < 16 {
            run_on_thread_stack(top, clobber);
            k += 1;
        }
        if !callee_saved_survives(top, clobber) {
            write_thread_cs_line::<E>(false, 16, emit)?;
            return Ok(false);
        }
        // S06 slice 11 (REVIEW #293 risk 1): read-only `rbp` proof against
        // the same hostile stub (which trashes `rbp` with 0xBEEF...). The
        // five-reg sentinel above excludes `rbp` by design (frame pointer),
        // so without this a `push rbp`/`pop rbp` omission would still print
        // `ok=1`. `THREAD-CS` line shape unchanged (`ok=1 iter=16`), still
        // hard-required by `boot-uefi.ps1`.
        if !rbp_preserved(top, clobber) {
            write_thread_cs_line::<E>(false, 16, emit)?;
            return Ok(false);
        }
        // S06 slice 14 (REVIEW #303 risk 1): the two newer asm paths get
        // the same hostile-callee treatment — clobber stub through
        // `with_save` (slot-owned save) and through the slot-to-value
        // switch (read-once boot-RSP-shaped value `top`), each with its own
        // sentinel + read-only `rbp` proof. The base-path checks above
        // would miss a push/pop imbalance confined to either new epilogue;
        // ` THREAD-CS` line shape unchanged (`ok=1 iter=16`), still
        // hard-required by `boot-uefi.ps1`.
        let slot = core::ptr::addr_of_mut!(THREAD_RSP_SAVE);
        core::ptr::write_volatile(slot, 0);
        run_on_thread_stack_with_save(slot, top, clobber);
        if core::ptr::read_volatile(slot) == 0 {
            write_thread_cs_line::<E>(false, 16, emit)?;
            return Ok(false);
        }
        if !callee_saved_survives_with_save(slot, top, clobber) {
            write_thread_cs_line::<E>(false, 16, emit)?;
            return Ok(false);
        }
        if !rbp_preserved_with_save(slot, top, clobber) {
            write_thread_cs_line::<E>(false, 16, emit)?;
            return Ok(false);
        }
        core::ptr::write_volatile(slot, 0);
        swap_stacks_via_slots(slot, top, clobber);
        if core::ptr::read_volatile(slot) == 0 {
            write_thread_cs_line::<E>(false, 16, emit)?;
            return Ok(false);
        }
        if !callee_saved_survives_via_slots(slot, top, clobber) {
            write_thread_cs_line::<E>(false, 16, emit)?;
            return Ok(false);
        }
        if !rbp_preserved_via_slots(slot, top, clobber) {
            write_thread_cs_line::<E>(false, 16, emit)?;
            return Ok(false);
        }
        write_thread_cs_line::<E>(true, 16, emit)?;
        Ok(true)
    }
    #[cfg(test)]
    {
        Ok(true)
    }
}

/// Emit the one-line `PROC` lifecycle proof (S10 slices 2-3, board #49/#50):
/// `PROC ok=<0|1> spawned=<dec> terminated=<dec> released=<dec> freed=<dec>
/// roots=<dec>\n` — `ok=1` only when the live guest path spawned, started,
/// and terminated two processes, every owned handle came back from
/// `terminate_with`, every owned frame page was returned to the allocator,
/// and both per-process address-space roots were released.
fn write_proc_line<E>(
    ok: bool,
    spawned: u64,
    terminated: u64,
    released: u64,
    freed: u64,
    roots: u64,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "PROC ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " spawned=")?;
    write_u64_dec(emit, spawned)?;
    write_str(emit, " terminated=")?;
    write_u64_dec(emit, terminated)?;
    write_str(emit, " released=")?;
    write_u64_dec(emit, released)?;
    write_str(emit, " freed=")?;
    write_u64_dec(emit, freed)?;
    write_str(emit, " roots=")?;
    write_u64_dec(emit, roots)?;
    write_str(emit, "\n")
}

/// `IPC ok=<0|1> delivered=<dec> bytes=<dec> frames=<dec> full=<dec>
/// self=<dec> unknown=<dec> term=<dec>\n` - `ok=1` only when a bounded message
/// crossed from one live process to another without moving or duplicating a
/// frame descriptor, every fail-closed refusal (full mailbox, self-send,
/// unknown pid, terminated sender/receiver) was observed, and both frame runs
/// returned to the allocator.
#[allow(clippy::too_many_arguments)]
fn write_ipc_line<E>(
    ok: bool,
    delivered: u64,
    bytes: u64,
    frames: u64,
    full: u64,
    self_send: u64,
    unknown: u64,
    terminated: u64,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "IPC ok=")?;
    write_u64_dec(emit, u64::from(ok))?;
    write_str(emit, " delivered=")?;
    write_u64_dec(emit, delivered)?;
    write_str(emit, " bytes=")?;
    write_u64_dec(emit, bytes)?;
    write_str(emit, " frames=")?;
    write_u64_dec(emit, frames)?;
    write_str(emit, " full=")?;
    write_u64_dec(emit, full)?;
    write_str(emit, " self=")?;
    write_u64_dec(emit, self_send)?;
    write_str(emit, " unknown=")?;
    write_u64_dec(emit, unknown)?;
    write_str(emit, " term=")?;
    write_u64_dec(emit, terminated)?;
    write_str(emit, "\n")
}

/// Frame runs handed out to the lifecycle probe. Every successful
/// [`FrameAllocator::alloc`] is recorded before it can be stranded, so every
/// refusal exit can return outstanding frames to the same allocator
/// (REVIEW #902 finding 1). Runs are forgotten only once the allocator has
/// accepted their `free`, so a refused release stays tracked and turns into
/// the fail-closed `ok=0` shape. Capacity covers both probes' fixed demand:
/// two page-table roots + two frame runs for the lifecycle probe, and seven
/// single-page NVMe DMA frames (ASQ/ACQ/Identify/Namespace/I/O SQ/I/O CQ/data)
/// for the live NVMe teardown, leaving headroom.
struct ProbeRuns {
    runs: [(u64, u64); 8],
    len: usize,
}

impl ProbeRuns {
    fn new() -> Self {
        Self {
            runs: [(0, 0); 8],
            len: 0,
        }
    }

    /// Allocate through `alloc` and track the run. Fails closed (no tracking,
    /// no allocation) when the tracker is full.
    fn alloc(&mut self, alloc: &mut FrameAllocator, pages: u64) -> Option<u64> {
        if self.len >= self.runs.len() {
            return None;
        }
        let base = alloc.alloc(pages)?;
        self.runs[self.len] = (base, pages);
        self.len += 1;
        Some(base)
    }

    /// True when `base` is still tracked as an outstanding run.
    fn tracks(&self, base: u64) -> bool {
        let mut i = 0;
        while i < self.len {
            if self.runs[i].0 == base {
                return true;
            }
            i += 1;
        }
        false
    }

    /// Stop tracking `base` (called only after its allocator free succeeded).
    fn forget(&mut self, base: u64) {
        let mut i = 0;
        while i < self.len {
            if self.runs[i].0 == base {
                self.runs[i] = self.runs[self.len - 1];
                self.len -= 1;
                return;
            }
            i += 1;
        }
    }

    /// Return one tracked run to the allocator exactly once. Refuses a base
    /// the probe never allocated (no forged release) and keeps tracking when
    /// the allocator refuses the free.
    fn free(&mut self, alloc: &mut FrameAllocator, base: u64, pages: u64) -> bool {
        if !self.tracks(base) || alloc.free(base, pages).is_err() {
            return false;
        }
        self.forget(base);
        true
    }

    /// Free every still-tracked run (refusal exits). Returns `false` if any
    /// allocator free was refused.
    fn release(&mut self, alloc: &mut FrameAllocator) -> bool {
        let mut ok = true;
        for i in 0..self.len {
            if alloc.free(self.runs[i].0, self.runs[i].1).is_err() {
                ok = false;
            }
        }
        self.len = 0;
        ok
    }
}

/// S13 slice7: outcome of returning the live NVMe probe's DMA frames to the
/// threaded boot allocator. `before`/`after` are the allocator's `free_pages()`
/// snapshots around the whole probe, so `after == before` is the leak
/// assertion: every frame the probe took is back, independent of which
/// success/refusal path ran.
#[derive(Debug, Clone, Copy)]
struct NvmeFree {
    before: u64,
    after: u64,
    /// Frames the probe had allocated when teardown began.
    frames: usize,
    /// Whether every tracked run's allocator `free` was accepted.
    released: bool,
}

impl NvmeFree {
    /// Fail-closed cleanup proof: every free accepted AND the free-page count
    /// restored. A refused `free` (or a frame allocated outside the tracker)
    /// leaves `after < before` and turns the gate `ok=0`.
    const fn ok(self) -> bool {
        self.released && self.after == self.before
    }
}

/// Return every tracked NVMe DMA frame, then snapshot the allocator. Captures
/// the frame count before `release` clears the tracker. Used by the live probe
/// on every exit path and by host tests that pin the leak contract.
fn release_probe_frames(
    alloc: &mut FrameAllocator,
    frames: &mut ProbeRuns,
    before: u64,
) -> NvmeFree {
    let frames_n = frames.len;
    let released = frames.release(alloc);
    NvmeFree {
        before,
        after: alloc.free_pages(),
        frames: frames_n,
        released,
    }
}

/// Describer counts emitted by the probe: `(freed_pages, released_roots)`.
struct ProcCleanup {
    freed: u64,
    roots: u64,
}

/// Drive the S10 process lifecycle through the real [`ProcessTable`] over
/// allocator-owned frames (S09 #42 discipline: record exactly the frames the
/// allocator handed out, never a fabricated descriptor). Returns
/// `(spawned, terminated, released_handles, freed_pages, released_roots)` on
/// success; `None` on any refusal so the caller emits the fail-closed `ok=0`
/// shape.
///
/// Each process owns one address-space root (`own_address_space`) plus a frame
/// run. Termination routes both descriptors through the same threaded
/// allocator via `terminate_with`, so a leaked descriptor, a double release,
/// or a cleanup that misses the address space shows up as a refused free or a
/// non-restored `free_pages()` instead of a silent pass.
///
/// Cheapest disconfirm: terminate pid 1 first, assert pid 2's address space and
/// frames are untouched and the allocator still reports exactly pid 2's two
/// pages outstanding, then terminate pid 2 and require the pre-probe
/// `free_pages()` snapshot back.
fn process_lifecycle_steps(alloc: &mut FrameAllocator) -> Option<(u64, u64, u64, u64, u64)> {
    let mut runs = ProbeRuns::new();
    let outcome = lifecycle_attempt(alloc, &mut runs);
    let released = runs.release(alloc);
    match outcome {
        Some(counts) if released => Some(counts),
        _ => None,
    }
}

/// `process_lifecycle_steps` body; allocations are tracked in `runs` right
/// after they succeed so the wrapper frees them on any `?` refusal.
fn lifecycle_attempt(
    alloc: &mut FrameAllocator,
    runs: &mut ProbeRuns,
) -> Option<(u64, u64, u64, u64, u64)> {
    let free_before = alloc.free_pages();
    let mut table = ProcessTable::new();
    table.spawn(1).ok()?;
    table.spawn(2).ok()?;
    let spawned = 2u64;
    table.get_mut(1)?.start().ok()?;
    table.get_mut(2)?.start().ok()?;
    if table.get(1)?.state() != ProcessState::Running
        || table.get(2)?.state() != ProcessState::Running
    {
        return None;
    }
    let root1 = runs.alloc(alloc, 1)?;
    table.get_mut(1)?.own_address_space(root1).ok()?;
    let data1 = runs.alloc(alloc, 2)?;
    table
        .get_mut(1)?
        .register(Resource::frame(data1, 2).ok()?)
        .ok()?;
    let root2 = runs.alloc(alloc, 1)?;
    table.get_mut(2)?.own_address_space(root2).ok()?;
    let data2 = runs.alloc(alloc, 1)?;
    table
        .get_mut(2)?
        .register(Resource::frame(data2, 1).ok()?)
        .ok()?;
    if table.get(1)?.address_space() != Some(root1)
        || table.get(1)?.frames_owned() != 2
        || table.get(2)?.address_space() != Some(root2)
        || table.get(2)?.frames_owned() != 1
    {
        return None;
    }
    if table.get(2)?.owns_page_table(root1) || table.get(2)?.owns_frame(data1) {
        return None;
    }

    let mut cleanup = ProcCleanup { freed: 0, roots: 0 };
    let r1 = table
        .terminate_with(1, |resource| {
            release_probe_resource(alloc, runs, &mut cleanup, resource)
        })
        .ok()?;
    if r1 != 2 || table.get(1).is_some() {
        return None;
    }
    let survivor = table.get(2)?;
    if survivor.address_space() != Some(root2)
        || survivor.frames_owned() != 1
        || !survivor.owns_frame(data2)
        || survivor.owns_page_table(root1)
    {
        return None;
    }
    // Only pid 2's root + frame (two pages) may still be out.
    if free_before.checked_sub(2)? != alloc.free_pages() {
        return None;
    }
    let r2 = table
        .terminate_with(2, |resource| {
            release_probe_resource(alloc, runs, &mut cleanup, resource)
        })
        .ok()?;
    if r2 != 2 || !table.is_empty() {
        return None;
    }
    if cleanup.roots != 2 || cleanup.freed != 5 {
        return None;
    }
    // Full restore is the cleanup proof: no leaked or double-freed page.
    if alloc.free_pages() != free_before {
        return None;
    }
    Some((spawned, 2, r1 + r2, cleanup.freed, cleanup.roots))
}

/// Release one descriptor back to the same allocator, counting freed pages
/// and address-space roots. Any refused free or forged descriptor returns
/// `false`, which `terminate_with` turns into `ReleaseFailed`.
fn release_probe_resource(
    alloc: &mut FrameAllocator,
    runs: &mut ProbeRuns,
    cleanup: &mut ProcCleanup,
    resource: Resource,
) -> bool {
    match resource.kind() {
        ResourceKind::Frame { base, pages } => {
            if !runs.free(alloc, base, pages) {
                return false;
            }
            cleanup.freed += pages;
            true
        }
        ResourceKind::PageTable { root } => {
            if !runs.free(alloc, root, 1) {
                return false;
            }
            cleanup.freed += 1;
            cleanup.roots += 1;
            true
        }
    }
}

/// Live S10 process-lifecycle probe (board #50): spawn/start/own-address-space/
/// register/terminate through the real table using frames from the one
/// threaded allocator, then emit
/// `PROC ok=1 spawned=2 terminated=2 released=4 freed=5 roots=2`.
/// Any refusal (spawn, transition, descriptor, address-space, or cleanup free)
/// emits the zeroed `ok=0` shape fail-closed; the guest keeps booting the
/// S09/S06/S07 probes either way. Never panics.
fn probe_process_lifecycle<E>(
    alloc: &mut FrameAllocator,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<bool, E> {
    match process_lifecycle_steps(alloc) {
        Some((spawned, terminated, released, freed, roots)) => {
            write_proc_line::<E>(true, spawned, terminated, released, freed, roots, emit)?;
            Ok(true)
        }
        None => {
            write_proc_line::<E>(false, 0, 0, 0, 0, 0, emit)?;
            Ok(false)
        }
    }
}

/// Counters emitted by the IPC probe.
struct IpcCounts {
    delivered: u64,
    bytes: u64,
    frames: u64,
    full: u64,
    self_send: u64,
    unknown: u64,
    terminated: u64,
}

/// Drive the S10 bounded IPC path through the real [`ProcessTable`] over
/// allocator-owned frames (S09 #42 discipline). Returns the observed counters
/// on success; `None` on any refusal so the caller emits the fail-closed
/// `ok=0` shape.
///
/// REVIEW #908 risk 1: IPC carries *bytes* through the receiver's
/// kernel-owned mailbox, never a [`Resource`] descriptor. The probe therefore
/// asserts each frame base is owned by exactly one process table before and
/// after delivery, and requires `free_pages()` back after both terminates — so
/// a shared-frame design would fail cleanup rather than pass delivery.
fn ipc_steps(alloc: &mut FrameAllocator) -> Option<IpcCounts> {
    let mut runs = ProbeRuns::new();
    let outcome = ipc_attempt(alloc, &mut runs);
    let released = runs.release(alloc);
    match outcome {
        Some(counts) if released => Some(counts),
        _ => None,
    }
}

/// `ipc_steps` body; allocations are tracked in `runs` right after they
/// succeed so the wrapper frees them on any `?` refusal.
fn ipc_attempt(alloc: &mut FrameAllocator, runs: &mut ProbeRuns) -> Option<IpcCounts> {
    let free_before = alloc.free_pages();
    let mut table = ProcessTable::new();
    table.spawn(1).ok()?;
    table.spawn(2).ok()?;
    table.get_mut(1)?.start().ok()?;
    table.get_mut(2)?.start().ok()?;
    let frame1 = runs.alloc(alloc, 1)?;
    table
        .get_mut(1)?
        .register(Resource::frame(frame1, 1).ok()?)
        .ok()?;
    let frame2 = runs.alloc(alloc, 1)?;
    table
        .get_mut(2)?
        .register(Resource::frame(frame2, 1).ok()?)
        .ok()?;

    // No frame descriptor may exist in both process tables.
    if frame1 == frame2
        || !table.get(1)?.owns_frame(frame1)
        || !table.get(2)?.owns_frame(frame2)
        || table.get(1)?.owns_frame(frame2)
        || table.get(2)?.owns_frame(frame1)
    {
        return None;
    }

    // ABI-facing path: sender identity comes from the kernel-bound current
    // process, not from an argument the guest could forge.
    table.bind_scheduler_current(1).ok()?;
    let sent = table.send_current(2, b"hello").ok()?;
    if sent != 5 || table.get(2)?.mailbox_len() != 1 || table.get(1)?.mailbox_len() != 0 {
        return None;
    }
    // Delivery must not move or duplicate either frame.
    if table.get(1)?.owns_frame(frame2) || table.get(2)?.owns_frame(frame1) {
        return None;
    }
    // ABI-facing receive: with current still 1, recv_current cannot reach 2's
    // queued message (1's own inbox is empty).
    if table.recv_current() != Err(IpcError::MailboxEmpty) {
        return None;
    }
    if table.get(2)?.mailbox_len() != 1 {
        return None;
    }
    table.bind_scheduler_current(2).ok()?;
    let message = table.recv_current().ok()?;
    if message.from() != 1 || message.bytes() != b"hello" {
        return None;
    }
    if table.recv_current() != Err(IpcError::MailboxEmpty) {
        return None;
    }

    table.bind_scheduler_current(1).ok()?;
    let mut n = 0;
    while n < MAX_MESSAGES {
        table.send_current(2, b"x").ok()?;
        n += 1;
    }
    if table.send_current(2, b"x") != Err(IpcError::MailboxFull) {
        return None;
    }
    let full = 1u64;
    if table.send_current(1, b"x") != Err(IpcError::SelfSend) {
        return None;
    }
    let self_send = 1u64;
    // The ABI has no sender argument, so a forged/unknown sender is
    // unrepresentable; only an unknown destination remains testable.
    if table.send_current(99, b"x") != Err(IpcError::UnknownPid) {
        return None;
    }
    let unknown = 1u64;

    // Terminated sender/receiver fail closed; this table owns no frames.
    let mut dead = ProcessTable::new();
    dead.spawn(3).ok()?;
    dead.spawn(4).ok()?;
    dead.get_mut(3)?.start().ok()?;
    dead.get_mut(4)?.start().ok()?;
    // Bind 4 as current first, then terminate it in place: the ABI paths still
    // fail closed because they re-check the record state.
    dead.bind_scheduler_current(4).ok()?;
    dead.get_mut(4)?.terminate().ok()?;
    let mut terminated = 0u64;
    if dead.recv_current() == Err(IpcError::ReceiverTerminated) {
        terminated += 1;
    } else {
        return None;
    }
    if dead.send_current(3, b"x") == Err(IpcError::SenderTerminated) {
        terminated += 1;
    } else {
        return None;
    }
    dead.bind_scheduler_current(3).ok()?;
    if dead.send_current(4, b"x") == Err(IpcError::ReceiverTerminated) {
        terminated += 1;
    } else {
        return None;
    }

    let mut cleanup = ProcCleanup { freed: 0, roots: 0 };
    let r1 = table
        .terminate_with(1, |resource| {
            release_probe_resource(alloc, runs, &mut cleanup, resource)
        })
        .ok()?;
    let r2 = table
        .terminate_with(2, |resource| {
            release_probe_resource(alloc, runs, &mut cleanup, resource)
        })
        .ok()?;
    if r1 != 1 || r2 != 1 || cleanup.freed != 2 || cleanup.roots != 0 {
        return None;
    }
    // Full restore is the cleanup proof: no leaked or double-freed page.
    if alloc.free_pages() != free_before {
        return None;
    }
    Some(IpcCounts {
        delivered: 1,
        bytes: sent as u64,
        frames: 2,
        full,
        self_send,
        unknown,
        terminated,
    })
}

/// Live S10 IPC probe (board #51): deliver one bounded message between two
/// live processes, then observe every fail-closed refusal, and emit
/// `IPC ok=1 delivered=1 bytes=5 frames=2 full=1 self=1 unknown=1 term=3`.
/// Any refusal emits the zeroed `ok=0` shape fail-closed; the guest keeps
/// booting the remaining probes either way. Never panics.
fn probe_ipc<E>(
    alloc: &mut FrameAllocator,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<bool, E> {
    match ipc_steps(alloc) {
        Some(c) => {
            write_ipc_line::<E>(
                true,
                c.delivered,
                c.bytes,
                c.frames,
                c.full,
                c.self_send,
                c.unknown,
                c.terminated,
                emit,
            )?;
            Ok(true)
        }
        None => {
            write_ipc_line::<E>(false, 0, 0, 0, 0, 0, 0, 0, emit)?;
            Ok(false)
        }
    }
}

/// S12 slice2 (board #72): drive the kernel-owned block proof against the
/// guest-visible [`BLOCK_DEVICE`] using the live `rdtsc` clock, then emit
/// `BLOCK ok=<0|1> rd=<n> wr=<n> q=<depth>`, the per-read `BLOCK-LAT`
/// line, and the measured `BLOCK-THRU` line. Write/read-back, queue fill +
/// `QueueFull` refusal + FIFO drain, and the timed bench all fail closed
/// into `ok=0` (never a panic).
#[cfg(not(test))]
fn probe_block_device<E>(emit: &mut impl FnMut(u8) -> Result<(), E>) -> Result<(), E> {
    // SAFETY: post-EBS boot thread, single-threaded; `BLOCK_DEVICE` is
    // kernel-owned BSS and has no other borrower in this boot.
    let disk = unsafe { &mut *core::ptr::addr_of_mut!(BLOCK_DEVICE) };
    let payload = [0xA5u8; BLOCK_SIZE];
    let mut clock = || unsafe { read_tsc_fenced() };
    let proof = run_block_proof(disk, &payload, &mut clock);
    write_block_line(proof, emit)?;
    write_block_lat_line(proof.latency, emit)?;
    write_block_thru_line(proof.bench, emit)
}

/// S13 slice1 (board #75): run the host-first NVMe discovery path against the
/// guest-visible fake ECAM/register/identify shims, then emit
/// `NVME ok=<0|1> src=fixture ...` (`ok=0` on any fail-closed discovery
/// error). The `src=fixture` provenance is deliberate: slice 2 (board #76)
/// must flip it to `src=hw` only when the real ECAM/enable/Identify path is
/// wired, so a green gate can never be mistaken for shipped hardware support.
#[cfg(not(test))]
fn probe_nvme_discovery<E>(emit: &mut impl FnMut(u8) -> Result<(), E>) -> Result<(), E> {
    let result = discover(&NVME_ECAM, &NVME_REGS, &NVME_IDENTIFY);
    write_nvme_line(result, emit)
}

/// Copy `out` from physical memory through a fresh [`IdentityReadWindow`]
/// covering exactly the pages the request touches.
///
/// The ACPI tables are not guaranteed to be contiguous, so a single window
/// spanning the RSDP, XSDT/RSDT and MCFG may not exist. The walker instead
/// mints one window per read from the active kernel root: the physical range is
/// page-rounded and proven identity-mapped/present/kernel-only by
/// [`IdentityReadWindow::from_kernel_root`], then read through
/// [`IdentityReadPhys`] and the byte-granular [`byte_phys_reader`] adapter.
///
/// This is the read-only witness, not the writable `IdentityWindow`: firmware
/// may map ACPI read-only, and a read-only mapping is enough to read the tables
/// (REVIEW #1150 F2). Nothing on this path writes the page.
///
/// # Safety
/// Post-EBS single-threaded boot context; `lookup` must be the real firmware
/// page-table reader (`phys_to_table_ptr`) and `root` the active root, exactly
/// as [`IdentityReadWindow::from_kernel_root`] requires.
#[cfg(not(test))]
fn read_identity_range<'a, F>(root: &KernelRoot, lookup: &F, addr: u64, out: &mut [u8]) -> bool
where
    F: Fn(u64) -> Option<&'a [u64; 512]>,
{
    let Some(end) = addr.checked_add(out.len() as u64) else {
        return false;
    };
    let base = addr & !PAGE_OFFSET_MASK;
    let Some(aligned_end) = end
        .checked_add(PAGE_OFFSET_MASK)
        .map(|v| v & !PAGE_OFFSET_MASK)
    else {
        return false;
    };
    // SAFETY: `lookup` is the guest's firmware page-table reader and `root` is
    // the active kernel root, so the witness proves the real mapping.
    let Some(window) =
        (unsafe { IdentityReadWindow::from_kernel_root(root, base, aligned_end - base, lookup) })
    else {
        return false;
    };
    let phys = IdentityReadPhys::new(window);
    let mut read = byte_phys_reader(&phys);
    read(addr, out)
}

/// S13 #76(b): resolve the live ECAM window from `BootInfo.rsdp_phys` by
/// walking ACPI over the identity-backend dword reader.
///
/// Fail closed: an absent RSDP address or any unreadable page is
/// [`AcpiError::Unreadable`] (never a guessed table address).
///
/// # Safety
/// Post-EBS only, on the boot thread: reads live `CR3` and dereferences the
/// firmware page tables through [`phys_to_table_ptr`] (identity-mapped).
#[cfg(not(test))]
unsafe fn live_mcfg_window(info: &BootInfo) -> Result<EcamWindow, AcpiError> {
    let Some(rsdp_phys) = info.rsdp_phys_opt() else {
        return Err(AcpiError::Unreadable);
    };
    let root = KernelRoot::new(cr3_pml4_base(read_cr3()));
    let lookup = |base| phys_to_table_ptr(info, base);
    let read = |addr: u64, out: &mut [u8]| read_identity_range(&root, &lookup, addr, out);
    let mut rsdp = [0u8; RSDP_V2_LEN];
    if !read(rsdp_phys, &mut rsdp) {
        return Err(AcpiError::Unreadable);
    }
    find_mcfg(&rsdp, read)
}

/// Emit the kernel-side `MCFG ok=<0|1> base=0x... seg=0 bus=<a>-<b>` witness
/// (S13 #76(b)). This line proves the kernel itself read the firmware tables
/// via `BootInfo.rsdp_phys` rather than a fixture; the QEMU gate will
/// hard-require `ok=1` with a non-zero base once the boot machine exposes an
/// MCFG table (the default `pc`/i440fx machine has none, so today it reports
/// `MCFG ok=0 reason=nomcfg` fail-closed).
///
/// # Safety
/// Post-EBS only, on the boot thread (see [`live_mcfg_window`]).
#[cfg(not(test))]
unsafe fn probe_acpi_mcfg<E>(
    info: &BootInfo,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    let result = unsafe { live_mcfg_window(info) };
    write_mcfg_line(result, emit)
}

/// Outcome of the live ECAM/BAR0/admin-Identify slice (S13 #76(c)/#87).
#[derive(Debug, Clone, Copy)]
struct LiveNvme {
    function: NvmeFunction,
    /// Vendor id of the q35 host bridge (`00:00.0`) read through the same ECAM
    /// window. The offset-0 dword packs vendor|device<<16, so this is the
    /// masked low 16 bits (`pci_vendor_id`), not the raw `0x29c08086` dword.
    /// Proves the window really enumerated config space, so an accompanying
    /// `no-controller` is not just an unreadable window (REVIEW #1154 F2,
    /// #1159 F1).
    host_bridge_vendor: u32,
    /// Parsed Identify Controller payload read back from the live controller's
    /// DMA write to the caller-allocated page (#87). Carrying it here proves the
    /// emitted `NVME-HW ok=1 stage=identify` fields came from the device, not
    /// from a compile-time fixture.
    identify: IdentifyController,
    /// Parsed Identify Namespace payload from the second command on the same
    /// reusable admin queue. Its NSZE/NCAP fields are the first non-Identify-
    /// Controller data the driver reads from the device.
    namespace: IdentifyNamespace,
    /// S13 slice5b: the first live NVM Read completed on the created I/O
    /// queue, with the magic bytes the boot script seeded at LBA 0 verified.
    io: IoReadWitness,
    /// S13 slice6: a live NVM Write to LBA 1 was read back and matched, so the
    /// data path is proven in both directions.
    io_write: IoWriteWitness,
    /// S13 slice6: timed burst of reads over the same live I/O queue.
    thru: IoBench,
    /// S13 slice8: the block-layer proof (whole-block write/read-back, queue
    /// fill + `QueueFull` refusal + FIFO drain, timed bench) run over the live
    /// I/O queue instead of the RAM disk. Same shape/counts as `BLOCK`, but
    /// every transfer is a real NVMe command on the created queue.
    block: BlockProof,
    /// S13 slice10: deterministic pseudo-random LBA read burst, separate from
    /// the sequential `NVME-THRU` and block-proof benches. `None` when the
    /// burst refused, so the `NVME-RAND` line fails closed.
    random: Option<RandomReadBench>,
}

/// Evidence that the live I/O queue performed a real Read of LBA 0.
#[derive(Debug, Clone, Copy)]
struct IoReadWitness {
    /// I/O queue id the Read was submitted on (always 1 here).
    qid: u16,
    /// Starting logical block address (`0`).
    slba: u64,
    /// Logical blocks read (one).
    nlb: u16,
}

/// Evidence that a live Write to LBA 1 read back the same pattern.
#[derive(Debug, Clone, Copy)]
struct IoWriteWitness {
    /// I/O queue id the Write/read-back were submitted on (always 1 here).
    qid: u16,
    /// Starting logical block address written (`1`).
    slba: u64,
    /// Logical blocks written (one).
    nlb: u16,
}

/// Fail-closed reason for a live NVMe bring-up attempt.
#[derive(Debug, Clone, Copy)]
enum LiveNvmeError {
    /// No ECAM window was reachable from the ACPI MCFG walk.
    Mcfg,
    /// The ECAM window is not identity-mapped/present/kernel-only.
    EcamWindow,
    /// BAR0 is not identity-mapped/present/writable.
    Bar0Window,
    /// The admin ASQ/ACQ/Identify frames could not be allocated from the
    /// threaded boot allocator.
    AdminAlloc,
    /// One of the admin DMA frames is not identity-mapped/writable, so VA != PA
    /// and the controller's DMA target would be wrong.
    AdminFrames,
    /// The I/O SQ/CQ/data frames could not be allocated from the threaded boot
    /// allocator.
    IoAlloc,
    /// One of the I/O DMA frames is not identity-mapped/writable.
    IoFrames,
    /// The Read completed but the bytes at LBA 0 did not match the seeded
    /// [`NVME_IO_MAGIC`], so the data path is wrong even though the completion
    /// was coherent.
    IoMagic,
    /// The LBA 1 Write/read-back completed but the bytes did not match the
    /// written [`NVME_IO_WRITE_MAGIC`], so the Write path is not coherent.
    IoWrite,
    /// S13 slice7: the controller and data path succeeded, but returning the
    /// probe's DMA frames did not restore the allocator (a refused `free` or a
    /// leaked frame). This fails closed so a successful-looking probe cannot
    /// strand frames.
    FrameRelease,
    /// S13 slice8: the block-layer proof over the live I/O queue did not hold
    /// (a write/read-back mismatch). A refused/failed submit maps to
    /// [`LiveNvmeError::Nvme`] instead, preserving the controller root cause.
    /// Fails closed so a green `NVME-HW` cannot hide a broken live block path.
    IoBlock,
    /// S13 slice10: the random-LBA read burst could not produce a measured
    /// population (zero iterations / empty geometry). A refused submit maps to
    /// [`LiveNvmeError::Nvme`] to preserve the controller root cause.
    IoRand,
    /// No NVMe function was found *although* the ECAM window enumerated config
    /// space (`probe` is the host-bridge vendor read through that window). This
    /// distinguishes an absent controller from an unreadable window.
    NoController { probe: u32 },
    /// The kernel NVMe path refused (see [`LiveNvmeError::token`]).
    Nvme(NvmeError),
}

impl LiveNvmeError {
    const fn token(self) -> &'static str {
        match self {
            Self::Mcfg => "mcfg",
            Self::EcamWindow => "ecam-window",
            Self::Bar0Window => "bar0-window",
            Self::AdminAlloc => "admin-alloc",
            Self::AdminFrames => "admin-frames",
            Self::IoAlloc => "io-alloc",
            Self::IoFrames => "io-frames",
            Self::IoMagic => "io-magic",
            Self::IoWrite => "io-write",
            Self::FrameRelease => "frame-release",
            Self::IoBlock => "io-block",
            Self::IoRand => "io-rand",
            Self::NoController { .. } => "no-controller",
            Self::Nvme(e) => match e {
                NvmeError::NoController => "no-controller",
                NvmeError::EcamUnreadable => "ecam-unreadable",
                NvmeError::BadBar => "bad-bar",
                NvmeError::UnreadableRegisters => "regs-unreadable",
                NvmeError::ControllerFatal => "controller-fatal",
                NvmeError::UnwritableRegisters => "regs-unwritable",
                NvmeError::QueueNotConfigured => "queue-not-configured",
                NvmeError::UnsupportedPageSize => "page-size",
                NvmeError::EnableTimeout => "enable-timeout",
                NvmeError::BadQueueDepth => "bad-queue-depth",
                NvmeError::ControllerEnabled => "controller-enabled",
                NvmeError::BadQueueAddress => "bad-queue-address",
                NvmeError::QueueFrameTooSmall => "queue-frame",
                NvmeError::BadDoorbell => "bad-doorbell",
                NvmeError::CompletionMalformed => "completion-malformed",
                NvmeError::CompletionTimeout => "completion-timeout",
                NvmeError::CompletionStatus => "completion-status",
                NvmeError::IdentifyBufferTooSmall => "identify-buffer",
                NvmeError::IdentifyTooShort | NvmeError::IdentifyMalformed => "identify-malformed",
                NvmeError::MixedSource => "mixed-source",
                NvmeError::QueuePoisoned => "queue-poisoned",
            },
        }
    }
}

/// Emit `NVME-HW ok=<0|1> ...` for the live ECAM/BAR0 slice.
///
/// Success pins `stage=bar0`, `bdf`, `bar0`, and the host-bridge `probe` vendor
/// read through the same ECAM window. A failure prints a stable
/// `NVME-HW ok=0 reason=<token>`; `no-controller` also carries `probe=` so an
/// absent controller can be told apart from an unreadable window.
fn write_live_nvme_line<E>(
    result: Result<LiveNvme, LiveNvmeError>,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    match result {
        Ok(nvme) => {
            write_str(emit, "NVME-HW ok=1 stage=identify bdf=")?;
            write_u64_dec(emit, u64::from(nvme.function.bdf.raw()))?;
            write_str(emit, " bar0=")?;
            write_u64_hex(emit, nvme.function.bar0)?;
            write_str(emit, " probe=")?;
            write_u64_hex(emit, u64::from(nvme.host_bridge_vendor))?;
            write_str(emit, " vid=")?;
            write_u64_hex(emit, u64::from(nvme.identify.vid))?;
            write_str(emit, " ssvid=")?;
            write_u64_hex(emit, u64::from(nvme.identify.ssvid))?;
            write_str(emit, " mqes=")?;
            write_u64_dec(emit, u64::from(nvme.identify.mqes))?;
            write_str(emit, " mdts=")?;
            write_u64_dec(emit, u64::from(nvme.identify.mdts))?;
            write_str(emit, " nsze=")?;
            write_u64_dec(emit, nvme.namespace.nsze)?;
            write_str(emit, " ncap=")?;
            write_u64_dec(emit, nvme.namespace.ncap)?;
            write_str(emit, " sn=")?;
            write_str(emit, nvme.identify.serial_str())?;
            write_str(emit, "\nNVME-IO ok=1 qid=")?;
            write_u64_dec(emit, u64::from(nvme.io.qid))?;
            write_str(emit, " lba=")?;
            write_u64_dec(emit, nvme.io.slba)?;
            write_str(emit, " nlb=")?;
            write_u64_dec(emit, u64::from(nvme.io.nlb))?;
            write_str(emit, " magic=BASEOS-NVME-IO!\nNVME-WRITE ok=1 qid=")?;
            write_u64_dec(emit, u64::from(nvme.io_write.qid))?;
            write_str(emit, " lba=")?;
            write_u64_dec(emit, nvme.io_write.slba)?;
            write_str(emit, " nlb=")?;
            write_u64_dec(emit, u64::from(nvme.io_write.nlb))?;
            write_str(emit, " magic=BASEOS-NVME-WR!\nNVME-THRU ok=")?;
            let rate = nvme.thru.rate_per_1000_ticks();
            // `ok` is a work-completion proof, not a speed proof (REVIEW #1231
            // F2): a full measured burst keeps `ok=1` even when a slow host
            // truncates the rate to zero, and is labelled `slow=1` below. A
            // refusal or zero-tick burst has `elapsed == 0`, so `ok=0`.
            let ok = nvme.thru.bytes > 0 && nvme.thru.elapsed > 0;
            write_u64_dec(emit, u64::from(ok))?;
            write_str(emit, " n=")?;
            write_u64_dec(emit, nvme.thru.iterations)?;
            write_str(emit, " bytes=")?;
            write_u64_dec(emit, nvme.thru.bytes)?;
            write_str(emit, " ticks=")?;
            write_u64_dec(emit, nvme.thru.elapsed)?;
            write_str(emit, " rate=")?;
            write_u64_dec(emit, rate)?;
            if nvme.thru.bytes > 0 && nvme.thru.elapsed > 0 && rate == 0 {
                write_str(emit, " slow=1")?;
            }
            // S13 slice8: same shape/counts as the RAM-disk `BLOCK` line, but
            // every transfer was a real command on the live I/O queue.
            write_str(emit, "\nBLOCK-LIVE ok=")?;
            write_u64_dec(emit, u64::from(nvme.block.ok))?;
            write_str(emit, " rd=")?;
            write_u64_dec(emit, nvme.block.reads)?;
            write_str(emit, " wr=")?;
            write_u64_dec(emit, nvme.block.writes)?;
            write_str(emit, " q=")?;
            write_u64_dec(emit, nvme.block.depth)?;
            // S13 slice9: expose the per-read latency the live block proof
            // already reduces from guest `rdtsc` around each real NVMe command,
            // in the same shape as the RAM-disk `BLOCK-LAT` line. `ok=1`
            // requires a reduced population; a refused bench prints
            // `ok=0 n=0 min=0 med=0 max=0` so it cannot claim timing it did
            // not measure.
            write_str(emit, "\nBLOCK-LIVE-LAT ok=")?;
            match nvme.block.latency {
                Some(lat) => {
                    write_u64_dec(emit, 1)?;
                    write_str(emit, " n=")?;
                    write_u64_dec(emit, lat.count as u64)?;
                    write_str(emit, " min=")?;
                    write_u64_dec(emit, lat.min)?;
                    write_str(emit, " med=")?;
                    write_u64_dec(emit, lat.median)?;
                    write_str(emit, " max=")?;
                    write_u64_dec(emit, lat.max)?;
                }
                None => {
                    write_u64_dec(emit, 0)?;
                    write_str(emit, " n=0 min=0 med=0 max=0")?;
                }
            }
            // S13 slice10: a deterministic pseudo-random LBA read burst over
            // the same live queue, distinct from the sequential block/THRU
            // benches. `ok=1` requires a defined clock, a full latency
            // population, and every read at a distinct LBA, so an aliased
            // burst fails closed instead of claiming random I/O. `ok` is
            // deliberately independent of `rate` truncation: a slow host can
            // drive the scaled IOPS to 0 without invalidating the measured
            // burst, which is labelled with `slow=1` (mirrors `NVME-THRU`).
            write_str(emit, "\nNVME-RAND ok=")?;
            match nvme.random {
                Some(rand) => {
                    let rate = rand.iops_per_1e6_ticks();
                    let ok = rand.elapsed > 0
                        && rand.latency.count as u64 == rand.iterations
                        && rand.distinct == rand.iterations;
                    write_u64_dec(emit, u64::from(ok))?;
                    write_str(emit, " n=")?;
                    write_u64_dec(emit, rand.iterations)?;
                    write_str(emit, " bytes=")?;
                    write_u64_dec(emit, rand.bytes)?;
                    write_str(emit, " distinct=")?;
                    write_u64_dec(emit, rand.distinct)?;
                    write_str(emit, " ticks=")?;
                    write_u64_dec(emit, rand.elapsed)?;
                    write_str(emit, " rate=")?;
                    write_u64_dec(emit, rate)?;
                    if rand.bytes > 0 && rand.elapsed > 0 && rate == 0 {
                        write_str(emit, " slow=1")?;
                    }
                    write_str(emit, " min=")?;
                    write_u64_dec(emit, rand.latency.min)?;
                    write_str(emit, " med=")?;
                    write_u64_dec(emit, rand.latency.median)?;
                    write_str(emit, " max=")?;
                    write_u64_dec(emit, rand.latency.max)?;
                }
                None => {
                    write_u64_dec(emit, 0)?;
                    write_str(
                        emit,
                        " n=0 bytes=0 distinct=0 ticks=0 rate=0 min=0 med=0 max=0",
                    )?;
                }
            }
            write_str(emit, "\n")
        }
        Err(LiveNvmeError::NoController { probe }) => {
            write_str(emit, "NVME-HW ok=0 reason=no-controller probe=")?;
            write_u64_hex(emit, u64::from(probe))?;
            write_str(emit, "\nNVME-IO ok=0 reason=no-controller\n")
        }
        Err(err) => {
            write_str(emit, "NVME-HW ok=0 reason=")?;
            write_str(emit, err.token())?;
            write_str(emit, "\nNVME-IO ok=0 reason=")?;
            write_str(emit, err.token())?;
            write_str(emit, "\n")
        }
    }
}

/// S13 slice7: emit the DMA-frame cleanup proof. `ok=1` means every tracked
/// frame was returned and `after == before`; `frames` is how many the probe
/// had allocated when teardown began. On the default `pc` machine (no NVMe)
/// the probe allocates nothing, so this is `ok=1 ... frames=0`.
fn write_nvme_free_line<E>(
    free: NvmeFree,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_str(emit, "NVME-FREE ok=")?;
    write_u64_dec(emit, u64::from(free.ok()))?;
    write_str(emit, " before=")?;
    write_u64_dec(emit, free.before)?;
    write_str(emit, " after=")?;
    write_u64_dec(emit, free.after)?;
    write_str(emit, " frames=")?;
    write_u64_dec(emit, free.frames as u64)?;
    write_str(emit, "\n")
}

/// Register window proven for BAR0. The admin doorbells live at offset
/// `0x1000`, so a single page would put `SQ0TDBL` outside the proof; two pages
/// cover `CAP`/`CC`/`CSTS` plus `SQ0TDBL`/`CQ0HDBL`.
#[cfg(not(test))]
const NVME_BAR0_WINDOW: u64 = 2 * PAGE_SIZE;

/// S16 slice3b: BAR0 window proven for the NIC identity read. Only the status
/// dword at offset `0x08` is read, so the single 4 KiB page that holds it is
/// enough; the `MmioWindowReader` bounds-checks every access regardless.
#[cfg(not(test))]
const NIC_BAR0_WINDOW: u64 = PAGE_SIZE;

/// S16 slice5m: BAR0 window proven for the live ring probe. The ring
/// registers (`RDBAL` at `0x2800`, `TDBAL` at `0x3800`, doorbells through
/// `0x3818`) sit outside the identity slice's first page, so the ring probe
/// proves four pages (`0x4000`) instead; the `MmioWindowReader` still
/// bounds-checks every access.
#[cfg(not(test))]
const NIC_RING_BAR0_WINDOW: u64 = 4 * PAGE_SIZE;

/// Poll bound for the one-shot loopback TX/RX completion polls.
#[cfg(not(test))]
const NIC_RING_POLLS: u32 = 1_000_000;

/// Bytes in the broadcast loopback frame (header + magic, padded here to the
/// 64-byte Ethernet minimum so the length never depends on TX padding).
#[cfg(not(test))]
const NIC_RING_FRAME_LEN: u16 = 64;

/// RX descriptor buffer length handed to the device (its 2048-byte default
/// buffer size); the received frame is far smaller.
#[cfg(not(test))]
const NIC_RING_RX_BUFFER_LEN: u16 = 2048;

/// Magic the loopback frame carries at offset 14 (dst+src+EtherType). The
/// received buffer must contain it there, so a completion bit set over the
/// wrong DMA target cannot pass.
#[cfg(not(test))]
const NIC_RING_MAGIC: &[u8; 16] = b"BASEOS-NIC-RING!";

/// Frames in the sustained polling burst (S16 residual, board #128): eight
/// sequential TX/RX frames over descriptor slots `0..8` in one bring-up.
#[cfg(not(test))]
const NIC_SVC_FRAMES: u32 = 8;

/// Frames in the live interrupt-driven RX burst (S16 #135): eight sequential
/// TX/RX frames, each woken by the e1000's routed PIC vector, so the witness
/// proves repeat delivery (EOI re-arms the 8259) rather than one interrupt.
#[cfg(not(test))]
const NIC_IRQ_FRAMES: u32 = 8;

/// Expected magic for the live loss-injection burst (S16 residual, board #128):
/// it deliberately differs from the magic the looped-back frame carries, so the
/// live lost counter must fire (`lost>0`) and the service must stop + reset.
#[cfg(not(test))]
const NIC_LOSS_MAGIC: &[u8; 16] = b"BASEOS-NIC-LOSS!";

/// S16 #128 slice2b: BAR0 window proven for the live wire-loss probe. Unlike
/// the loopback probes, wire mode programs `RAL0`/`RAH0` at `0x5400` so the
/// echoed frame (peer-swapped MACs) passes the unicast filter; six pages
/// (`0x6000`) cover those registers and the ring registers. The
/// `MmioWindowReader` still bounds-checks every access.
#[cfg(not(test))]
const NIC_WIRE_BAR0_WINDOW: u64 = 6 * PAGE_SIZE;

/// MAC carried as source in the outgoing wire frame and programmed into
/// `RAL0`/`RAH0` as the receive filter. The host UDP peer swaps src/dst, so
/// the echo's destination is this MAC and must be accepted by that filter.
#[cfg(not(test))]
const NIC_WIRE_MAC: MacAddress = MacAddress::new([0x52, 0x54, 0x00, 0x12, 0x34, 0x56]);

/// Magic at offset 14 of every wire frame payload.
#[cfg(not(test))]
const NIC_WIRE_MAGIC: &[u8; 16] = b"BASEOS-NIC-WIRE!";

/// Frames sent by the live wire-loss probe.
#[cfg(not(test))]
const NIC_WIRE_FRAMES: u32 = 8;

/// Drop set the host UDP peer (`tools/qemu/nic-wire.ps1`) drops: bits 2 and 5
/// (sequence bytes 2 and 5), decimal 36. The witness requires this exact
/// `missing_mask`, so an echo-all peer cannot manufacture the expected drops.
#[cfg(not(test))]
const NIC_WIRE_DROP_MASK: u32 = 0x24;

/// PIT window (ms) over which the guest calibrates TSC ticks -> ns before the
/// wire probe starts. A zero result fails closed as `tsc-uncalibrated` before
/// any NIC register write.
const NIC_WIRE_CAL_MS: u32 = 20;

/// Fail-closed preflight verdict for the wire probe's TSC calibration (S16
/// #128 slice2b, REVIEW #1422 risk a). A zero ticks-per-ms (incl. a zero-length
/// window) is a distinct refusal the caller must honour before any NIC
/// register write, so an uncalibrated clock never starts the probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WirePreflightError {
    TscUncalibrated,
}

impl WirePreflightError {
    #[must_use]
    const fn token(self) -> &'static str {
        match self {
            Self::TscUncalibrated => "tsc-uncalibrated",
        }
    }
}

/// Turn a PIT-timed TSC window into the `tsc_per_ms` rate the wire probe
/// needs, failing closed to [`WirePreflightError::TscUncalibrated`] when the
/// rate is zero. Pure so host tests pin the zero-window/zero-ticks abort.
fn wire_tsc_preflight(ticks: u64, elapsed_ms: u32) -> Result<u64, WirePreflightError> {
    let per_ms = tsc_per_ms_from_window(ticks, elapsed_ms);
    if per_ms == 0 {
        Err(WirePreflightError::TscUncalibrated)
    } else {
        Ok(per_ms)
    }
}

/// Poll bound for a single admin Identify completion.
#[cfg(not(test))]
const NVME_IDENTIFY_POLLS: u32 = 1_000_000;

/// Poll bound for a single live I/O Read completion.
#[cfg(not(test))]
const NVME_IO_POLLS: u32 = 1_000_000;

/// First bytes the boot script seeds at LBA 0 of the NVMe namespace. The live
/// Read must return exactly this prefix, so a coherent completion with a wrong
/// DMA target cannot pass the I/O gate.
#[allow(dead_code)]
const NVME_IO_MAGIC: &[u8; 15] = b"BASEOS-NVME-IO!";

/// Bytes the boot script writes at LBA 0. One 512-byte block, so the timed
/// burst moves `NVME_IO_BENCH_READS * 512` bytes of real device data.
const NVME_IO_BLOCK_BYTES: u64 = 512;

/// LBA the write round-trip targets. LBA 0 carries the read magic, so writing
/// there would destroy the read witness a gate may already have observed (and
/// would make reruns differ); LBA 1 is inside the 1 MiB backing file.
const NVME_IO_WRITE_LBA: u64 = 1;

/// First bytes written to [`NVME_IO_WRITE_LBA`] and required back on the
/// read-back, so a coherent Write completion with the wrong DMA source cannot
/// pass the round-trip.
const NVME_IO_WRITE_MAGIC: &[u8; 15] = b"BASEOS-NVME-WR!";

/// Reads in the timed throughput burst (S13 slice 6). Kept small because each
/// submission doorbells the emulated controller; 32 reads move 16 KiB.
const NVME_IO_BENCH_READS: u32 = 32;

/// S13 #76(c)/#87/#94/#98/#99: live hardware NVMe ECAM + BAR0 + queues.
///
/// Proves the ECAM window from [`live_mcfg_window`] is identity-mapped readable,
/// reads the q35 host bridge (`00:00.0`) through it, locates the controller,
/// proves BAR0 is identity-mapped writable, reads `CAP` once to reject a
/// controller that needs > 4 KiB host pages, then performs the real bring-up:
/// allocate/zero the admin ASQ/ACQ and two Identify frames, `bring_up_admin`
/// (disable -> program queues -> enable), and **two** admin commands on one
/// persisted [`AdminQueue`] — Identify Controller (`cid 1`) then Identify
/// Namespace (`cid 2`, NSID 1) into a separate 4 KiB DMA frame. It then creates
/// an I/O queue, Reads LBA 0 (seeded magic), Writes LBA 1 and reads it back, and
/// times a read burst over the same live queue (S13 slice 6).
///
/// The DMA frames come from the threaded boot [`FrameAllocator`], and each is
/// proven identity-mapped ([`IdentityWindow`]) before its address is handed to
/// the controller, so VA == PA for the queue/Identify pages. [`AdminQueue`]
/// carries the SQ tail, CQ head and expected phase across both commands and
/// rings `CQ0HDBL` (scaled by `CAP.DSTRD`) after each completion, so the second
/// command reuses the next slots instead of stalling the single-shot engine.
///
/// # Admin-frame lifetime / fail-closed recovery
///
/// `bring_up_admin` leaves the controller enabled with `ASQ`/`ACQ` programmed
/// to the frames allocated here. Those frames are owned only by this stack
/// frame, so the controller must not be left enabled pointing at them after we
/// return (REVIEW #1167 F1 / board #93). Every path after a successful enable
/// [`disable_controller`]s before returning, so an enabled controller never
/// outlives its queue frames. If either Identify submit errors, the queue may be
/// poisoned; this path fails closed by skipping the remaining Identify and still
/// disabling the controller (REVIEW #1182 carry-over a). The ASQ/ACQ frames stay
/// alive across **both** commands because they are borrows held by `AdminQueue`
/// until the disable (REVIEW #1182 carry-over b).
///
/// Fail closed: a missing MCFG window, an unmapped ECAM/BAR0 range, an absent
/// controller, a controller that needs > 4 KiB host pages, a refused `CAP`
/// read, an allocation/identity-window failure, or any bring-up/Identify/disable
/// error returns `NVME-HW ok=0 reason=<token>`.
///
/// # Safety
/// Post-EBS only, on the boot thread: reads live `CR3` and dereferences the
/// firmware page tables through [`phys_to_table_ptr`] (see
/// [`live_mcfg_window`]). The windows are rebuilt from the current root, so the
/// caller must not switch address spaces before the returned borrows are used.
#[cfg(not(test))]
unsafe fn live_nvme_enable(
    info: &BootInfo,
    alloc: &mut FrameAllocator,
    frames: &mut ProbeRuns,
) -> Result<LiveNvme, LiveNvmeError> {
    let window = unsafe { live_mcfg_window(info) }.map_err(|_| LiveNvmeError::Mcfg)?;
    let root = KernelRoot::new(cr3_pml4_base(read_cr3()));
    let lookup = |base| phys_to_table_ptr(info, base);
    // Prove exactly one covered bus: enumeration starts at `bus_start` and this
    // slice touches only the first bus's config space (the rest is refused by
    // the window's bounds check, not dereferenced).
    // SAFETY: `lookup` is the real guest page-table reader and `root` is the
    // active kernel root, as `IdentityReadWindow::from_kernel_root` requires.
    let Some(ecam_window) = (unsafe {
        IdentityReadWindow::from_kernel_root(&root, window.base, ECAM_BUS_STRIDE, lookup)
    }) else {
        return Err(LiveNvmeError::EcamWindow);
    };
    let ecam = EcamWindowReader::new(window, IdentityReadPhys::new(ecam_window));
    // Disconfirmer (REVIEW #1154 F2): `find_nvme` returns `NoController` both
    // when no NVMe exists and when the window is unreadable. Reading the q35
    // host bridge vendor through the same window first proves the dword path
    // actually enumerates config space, so a later `no-controller` is real.
    // `pci_vendor_id` masks the vendor|device<<16 dword (REVIEW #1159 F1).
    let host_bridge_vendor = pci_vendor_id(
        ecam.read_u32(Bdf::new(0, 0, 0), PCI_VENDOR_OFFSET)
            .ok_or(LiveNvmeError::EcamWindow)?,
    );
    let function = match find_nvme(&ecam) {
        Ok(function) => function,
        Err(NvmeError::NoController) => {
            return Err(LiveNvmeError::NoController {
                probe: host_bridge_vendor,
            })
        }
        Err(err) => return Err(LiveNvmeError::Nvme(err)),
    };
    // SAFETY: same active-root reader; BAR0 is a device MMIO window the platform
    // must map identity + writable before this backend may touch it.
    let Some(bar0) = (unsafe {
        IdentityWindow::from_kernel_root(&root, function.bar0, NVME_BAR0_WINDOW, lookup)
    }) else {
        return Err(LiveNvmeError::Bar0Window);
    };
    let Some(mut mmio) =
        MmioWindowReader::new(function.bar0, NVME_BAR0_WINDOW, IdentityPhys::new(bar0))
    else {
        return Err(LiveNvmeError::Bar0Window);
    };
    // One CAP read: reject a controller that needs larger host pages before any
    // CC write (REVIEW #1088, board #80).
    let caps = read_controller_cap(&mmio).map_err(LiveNvmeError::Nvme)?;

    // Smallest viable admin depth: two entries when the controller allows it,
    // so both queues fit the single 4 KiB frame each is allocated below.
    let depth: u16 = if caps.mqes >= 1 { 2 } else { 1 };
    let cc = NVME_CC_IOSQES_6 | NVME_CC_IOCQES_4;
    let geometry = AdminQueueGeometry::new(depth, cc, caps.mqes).map_err(LiveNvmeError::Nvme)?;

    let Some(asq_phys) = frames.alloc(alloc, geometry.sq_pages()) else {
        return Err(LiveNvmeError::AdminAlloc);
    };
    let Some(acq_phys) = frames.alloc(alloc, geometry.cq_pages()) else {
        return Err(LiveNvmeError::AdminAlloc);
    };
    let Some(identify_phys) = frames.alloc(alloc, 1) else {
        return Err(LiveNvmeError::AdminAlloc);
    };
    // Separate frame so the Identify Namespace DMA never overwrites the
    // Identify Controller payload parsed from `identify_phys`.
    let Some(namespace_phys) = frames.alloc(alloc, 1) else {
        return Err(LiveNvmeError::AdminAlloc);
    };
    // S13 slice5b: one small I/O queue pair (depth 2) plus a Read data frame.
    // The geometry is derived from the same `CC`, so `QSIZE` cannot disagree
    // with the frame sizes the helper checks below.
    let io_depth: u16 = if caps.mqes >= 1 { 2 } else { 1 };
    let io_geometry = IoQueueGeometry::new(io_depth, cc, caps.mqes).map_err(LiveNvmeError::Nvme)?;
    let Some(io_sq_phys) = frames.alloc(alloc, io_geometry.sq_pages()) else {
        return Err(LiveNvmeError::IoAlloc);
    };
    let Some(io_cq_phys) = frames.alloc(alloc, io_geometry.cq_pages()) else {
        return Err(LiveNvmeError::IoAlloc);
    };
    let Some(io_data_phys) = frames.alloc(alloc, 1) else {
        return Err(LiveNvmeError::IoAlloc);
    };

    // SAFETY: `lookup`/`root` are the real active-root reader, exactly as the
    // BAR0 proof above requires. Each frame is proven identity + writable so the
    // physical base used for DMA is also a valid VA of the same bytes.
    let Some(asq_win) =
        (unsafe { IdentityWindow::from_kernel_root(&root, asq_phys, PAGE_SIZE, lookup) })
    else {
        return Err(LiveNvmeError::AdminFrames);
    };
    let Some(acq_win) =
        (unsafe { IdentityWindow::from_kernel_root(&root, acq_phys, PAGE_SIZE, lookup) })
    else {
        return Err(LiveNvmeError::AdminFrames);
    };
    let Some(identify_win) =
        (unsafe { IdentityWindow::from_kernel_root(&root, identify_phys, PAGE_SIZE, lookup) })
    else {
        return Err(LiveNvmeError::AdminFrames);
    };
    let Some(namespace_win) =
        (unsafe { IdentityWindow::from_kernel_root(&root, namespace_phys, PAGE_SIZE, lookup) })
    else {
        return Err(LiveNvmeError::AdminFrames);
    };
    // S13 slice5b: prove the I/O SQ/CQ/data frames are identity + writable too.
    let Some(io_sq_win) =
        (unsafe { IdentityWindow::from_kernel_root(&root, io_sq_phys, PAGE_SIZE, lookup) })
    else {
        return Err(LiveNvmeError::IoFrames);
    };
    let Some(io_cq_win) =
        (unsafe { IdentityWindow::from_kernel_root(&root, io_cq_phys, PAGE_SIZE, lookup) })
    else {
        return Err(LiveNvmeError::IoFrames);
    };
    let Some(io_data_win) =
        (unsafe { IdentityWindow::from_kernel_root(&root, io_data_phys, PAGE_SIZE, lookup) })
    else {
        return Err(LiveNvmeError::IoFrames);
    };

    // SAFETY: each window proved the whole page is identity-mapped writable RAM
    // that the allocator just handed to this thread exclusively, so building a
    // page-length mutable slice at VA == PA cannot alias or fault.
    let asq =
        unsafe { core::slice::from_raw_parts_mut(asq_win.base() as *mut u8, PAGE_SIZE as usize) };
    // SAFETY: as above for the completion-queue frame.
    let acq =
        unsafe { core::slice::from_raw_parts_mut(acq_win.base() as *mut u8, PAGE_SIZE as usize) };
    // SAFETY: as above for the Identify payload frame.
    let identify_buf = unsafe {
        core::slice::from_raw_parts_mut(identify_win.base() as *mut u8, PAGE_SIZE as usize)
    };
    // REVIEW #1164 F2: the Identify engine uses PRP1 = `identify.as_ptr()`, so
    // assert the window's physical base is that same address (VA == PA) rather
    // than trusting the mint.
    if identify_buf.as_ptr() as u64 != identify_win.base() {
        return Err(LiveNvmeError::AdminFrames);
    }
    // SAFETY: as above for the Identify Namespace payload frame.
    let namespace_buf = unsafe {
        core::slice::from_raw_parts_mut(namespace_win.base() as *mut u8, PAGE_SIZE as usize)
    };
    // REVIEW #1164 F2 for the second command: PRP1 must be the frame's VA.
    if namespace_buf.as_ptr() as u64 != namespace_win.base() {
        return Err(LiveNvmeError::AdminFrames);
    }
    // SAFETY: as above for the I/O submission queue frame.
    let io_sq =
        unsafe { core::slice::from_raw_parts_mut(io_sq_win.base() as *mut u8, PAGE_SIZE as usize) };
    // SAFETY: as above for the I/O completion queue frame.
    let io_cq =
        unsafe { core::slice::from_raw_parts_mut(io_cq_win.base() as *mut u8, PAGE_SIZE as usize) };
    // SAFETY: as above for the Read data frame.
    let io_data = unsafe {
        core::slice::from_raw_parts_mut(io_data_win.base() as *mut u8, PAGE_SIZE as usize)
    };
    if io_sq.as_ptr() as u64 != io_sq_win.base()
        || io_cq.as_ptr() as u64 != io_cq_win.base()
        || io_data.as_ptr() as u64 != io_data_win.base()
    {
        return Err(LiveNvmeError::IoFrames);
    }
    io_sq.fill(0);
    io_cq.fill(0);
    io_data.fill(0);

    // REVIEW #1201 F3 / #1206: encode the Create I/O pair through the helper
    // that checks the real frames against the geometry AND derives each PRP1
    // from that same frame pointer, so `PC=1` can never be rung against a frame
    // the controller would DMA past.
    let io_commands = create_io_commands(
        3,
        4,
        IoQueueId::FIRST,
        IoQueueId::FIRST,
        &io_geometry,
        &*io_sq,
        &*io_cq,
        0,
        false,
        0,
    )
    .map_err(LiveNvmeError::Nvme)?;

    zero_admin_queue_frames(&mut *asq, &mut *acq, &geometry).map_err(LiveNvmeError::Nvme)?;
    bring_up_admin(&mut mmio, &geometry, asq_phys, acq_phys, NVME_ENABLE_POLLS)
        .map_err(LiveNvmeError::Nvme)?;

    // S13 #94 slice 3b / #97: admin commands on one persisted queue. The chain
    // short-circuits on the first submit/parse error, so a poisoned queue skips
    // the remaining commands instead of ringing a doorbell it cannot account for
    // (REVIEW #1182 carry-over a). The ASQ/ACQ frames stay borrowed by the queue
    // until the disable below (REVIEW #1182 carry-over b).
    //
    // Commands 1-2 are Identify Controller/Namespace (CID 1/2), commands 3-4 are
    // Create I/O CQ then SQ (CID 3/4). The Create pair was encoded by
    // `create_io_commands`, which refused unless the real frames fit the
    // geometry (REVIEW #1201 F3).
    let identify_outcome = match AdminQueue::new(asq, acq, &geometry, &caps) {
        Ok(mut queue) => queue
            // Command 1: Identify Controller (CID 1) into `identify_phys`.
            .submit(
                &mut mmio,
                &identify_controller_sqe(1, identify_phys),
                1,
                NVME_IDENTIFY_POLLS,
            )
            .and_then(|_| parse_identify_controller(caps.mqes, identify_buf))
            .and_then(|identify| {
                // Command 2: Identify Namespace (CID 2, NSID 1) reuses the next
                // SQ/CQ slots on the same queue and DMA target `namespace_phys`.
                queue
                    .submit(
                        &mut mmio,
                        &identify_namespace_sqe(2, namespace_phys, NamespaceId::FIRST),
                        2,
                        NVME_IDENTIFY_POLLS,
                    )
                    .and_then(|_| parse_identify_namespace(namespace_buf))
                    .map(|namespace| (identify, namespace))
            })
            .and_then(|pair| {
                // Commands 3-4: create the I/O CQ before its SQ, both on the
                // admin queue that already advanced its tail across CID 1/2.
                queue
                    .submit(&mut mmio, &io_commands.cq, 3, NVME_IDENTIFY_POLLS)
                    .and_then(|_| queue.submit(&mut mmio, &io_commands.sq, 4, NVME_IDENTIFY_POLLS))
                    .map(|_| pair)
            }),
        Err(err) => Err(err),
    };

    // S13 slice5b/slice6: after the admin queue created the I/O pair, submit
    // real commands on it: Read LBA 0 and verify the seeded magic, Write a
    // full 512-byte block to LBA 1 and read it back, then time a burst of
    // reads. Skip the I/O work when the admin chain already failed (a Create
    // I/O command was never rung), so a failed bring-up does not spend the poll
    // budget on a queue that cannot exist.
    //
    // The witnesses are defaults until the successful path fills them; an
    // Identify error returns before they are read, so the dummy values are
    // never emitted (and a zero bench would fail the `rate > 0` gate anyway).
    let mut io_write_witness = IoWriteWitness {
        qid: IoQueueId::FIRST.get(),
        slba: NVME_IO_WRITE_LBA,
        nlb: 1,
    };
    let mut io_bench = IoBench {
        iterations: 0,
        bytes: 0,
        elapsed: 0,
    };
    // S13 slice8: block-layer proof over the live I/O queue. Counts are only
    // emitted on success, so a zeroed default never claims work it did not do.
    let mut block_proof = BlockProof {
        ok: false,
        reads: 0,
        writes: 0,
        depth: 0,
        latency: None,
        bench: None,
    };
    // S13 slice10: random-read burst witness. Stays `None` on any refusal so
    // the `NVME-RAND` line fails closed rather than printing a stale shape.
    let mut random_bench: Option<RandomReadBench> = None;
    // Namespace geometry is only needed for the live block proof. `nsze` is the
    // addressable block count; a failed Identify leaves it 0 and skips the I/O
    // path entirely (the error is propagated after teardown below).
    let live_block_count = match &identify_outcome {
        Ok((_, ns)) => ns.nsze,
        Err(_) => 0,
    };
    let io_outcome: Result<(), LiveNvmeError> = if identify_outcome.is_ok() {
        IoQueue::new(
            &mut *io_sq,
            &mut *io_cq,
            io_geometry,
            &caps,
            IoQueueId::FIRST,
        )
        .map_err(LiveNvmeError::Nvme)
        .and_then(|mut io| {
            // Read LBA 0 and require the boot-seeded magic.
            io.submit(
                &mut mmio,
                &read_sqe(1, NamespaceId::FIRST, 0, 0, io_data_phys),
                1,
                NVME_IO_POLLS,
            )
            .map_err(LiveNvmeError::Nvme)?;
            if io_data[..NVME_IO_MAGIC.len()] != *NVME_IO_MAGIC {
                return Err(LiveNvmeError::IoMagic);
            }

            // Write one full block to LBA 1, then read it back into a zeroed
            // buffer. Comparing the whole 512 bytes (not just the magic prefix)
            // proves the Write actually landed at the addressed LBA.
            let block_len = NVME_IO_BLOCK_BYTES as usize;
            let mut expected = [0xA5u8; NVME_IO_BLOCK_BYTES as usize];
            expected[..NVME_IO_WRITE_MAGIC.len()].copy_from_slice(NVME_IO_WRITE_MAGIC);
            io_data[..block_len].copy_from_slice(&expected);
            io.submit(
                &mut mmio,
                &write_sqe(2, NamespaceId::FIRST, NVME_IO_WRITE_LBA, 0, io_data_phys),
                2,
                NVME_IO_POLLS,
            )
            .map_err(LiveNvmeError::Nvme)?;
            io_data[..block_len].fill(0);
            io.submit(
                &mut mmio,
                &read_sqe(3, NamespaceId::FIRST, NVME_IO_WRITE_LBA, 0, io_data_phys),
                3,
                NVME_IO_POLLS,
            )
            .map_err(LiveNvmeError::Nvme)?;
            if io_data[..block_len] != expected[..] {
                return Err(LiveNvmeError::IoWrite);
            }

            // Time a burst of reads on the same queue. Each submission reuses
            // the next slot/phase, so this proves the queue sustains repeated
            // commands, not just one.
            io_bench = measure_io_submits(
                NVME_IO_BENCH_READS,
                NVME_IO_BLOCK_BYTES,
                |i| {
                    let cid = (i as u16).wrapping_add(4);
                    io.submit(
                        &mut mmio,
                        &read_sqe(cid, NamespaceId::FIRST, 0, 0, io_data_phys),
                        cid,
                        NVME_IO_POLLS,
                    )
                    .map(|_| ())
                },
                // SAFETY: post-EBS single-threaded boot path; `rdtsc` is
                // available and the fenced read is the same clock the block
                // proof uses.
                || unsafe { read_tsc_fenced() },
            )
            .map_err(LiveNvmeError::Nvme)?;
            io_write_witness = IoWriteWitness {
                qid: io.qid().get(),
                slba: NVME_IO_WRITE_LBA,
                nlb: 1,
            };

            // S13 slice8: run the SAME block-layer proof over this live queue.
            // Each accessor call submits one real whole-block NVMe command into
            // the identity-mapped data frame (`read_sqe`/`write_sqe` reuse the
            // checked PRP/geometry helpers) and copies through the frame, so
            // the proof exercises submit/timeout handling, not a RAM buffer.
            let mut submit_err: Option<NvmeError> = None;
            let mut next_cid: u16 = 64;
            let proof = run_block_proof_with(
                BLOCK_SIZE,
                live_block_count,
                &[0xA5u8; BLOCK_SIZE],
                |op, lba, buf| {
                    let cid = next_cid;
                    next_cid = next_cid.wrapping_add(1);
                    let sqe = match op {
                        RequestOp::Read => read_sqe(cid, NamespaceId::FIRST, lba, 0, io_data_phys),
                        RequestOp::Write => {
                            write_sqe(cid, NamespaceId::FIRST, lba, 0, io_data_phys)
                        }
                    };
                    if op == RequestOp::Write {
                        let n = buf.len().min(io_data.len());
                        io_data[..n].copy_from_slice(&buf[..n]);
                    }
                    match io.submit(&mut mmio, &sqe, cid, NVME_IO_POLLS) {
                        Ok(_) => {
                            if op == RequestOp::Read {
                                let n = buf.len().min(io_data.len());
                                buf[..n].copy_from_slice(&io_data[..n]);
                            }
                            Ok(())
                        }
                        Err(err) => {
                            // Keep the first root-cause submit error; later
                            // iterations must not overwrite it.
                            if submit_err.is_none() {
                                submit_err = Some(err);
                            }
                            Err(BlockError::Device)
                        }
                    }
                },
                // SAFETY: post-EBS single-threaded boot path; same fenced clock
                // as the throughput burst above.
                || unsafe { read_tsc_fenced() },
            );
            if let Some(err) = submit_err {
                return Err(LiveNvmeError::Nvme(err));
            }
            if !proof.ok {
                return Err(LiveNvmeError::IoBlock);
            }
            block_proof = proof;

            // S13 slice10: a deterministic pseudo-random LBA burst on the same
            // live queue, kept separate from the sequential block proof above.
            // Each read is a real command whose DMA is copied back through the
            // identity-mapped data frame; cids start at 128 so they cannot
            // collide with the block proof's 64.. range. The first submit error
            // is preserved as the controller root cause.
            let mut rand_err: Option<NvmeError> = None;
            let mut rand_cid: u16 = 128;
            let random = bench_random_reads_with(
                BLOCK_SIZE,
                live_block_count,
                RANDOM_BENCH_READS,
                RANDOM_LBA_SEED,
                &mut [0u8; BLOCK_SIZE],
                |lba, buf| {
                    let cid = rand_cid;
                    rand_cid = rand_cid.wrapping_add(1);
                    let sqe = read_sqe(cid, NamespaceId::FIRST, lba, 0, io_data_phys);
                    match io.submit(&mut mmio, &sqe, cid, NVME_IO_POLLS) {
                        Ok(_) => {
                            let n = buf.len().min(io_data.len());
                            buf[..n].copy_from_slice(&io_data[..n]);
                            Ok(())
                        }
                        Err(err) => {
                            if rand_err.is_none() {
                                rand_err = Some(err);
                            }
                            Err(BlockError::Device)
                        }
                    }
                },
                // SAFETY: post-EBS single-threaded boot path; same fenced clock
                // as the block proof above.
                || unsafe { read_tsc_fenced() },
            );
            if let Some(err) = rand_err {
                return Err(LiveNvmeError::Nvme(err));
            }
            random_bench = Some(random.map_err(|_| LiveNvmeError::IoRand)?);
            Ok(())
        })
    } else {
        Ok(())
    };

    // Never leave the controller enabled over frames owned only by this stack
    // frame (REVIEW #1167 F1 / board #93). The disable runs after both admin and
    // I/O commands so every success *and* error path tears the controller down,
    // then the first error (if any) is propagated (REVIEW #1175 / #1182).
    disable_controller(&mut mmio, NVME_ENABLE_POLLS).map_err(LiveNvmeError::Nvme)?;
    let (identify, namespace) = identify_outcome.map_err(LiveNvmeError::Nvme)?;
    io_outcome?;

    Ok(LiveNvme {
        function,
        host_bridge_vendor,
        identify,
        namespace,
        io: IoReadWitness {
            qid: IoQueueId::FIRST.get(),
            slba: 0,
            nlb: 1,
        },
        io_write: io_write_witness,
        thru: io_bench,
        block: block_proof,
        random: random_bench,
    })
}

/// S13 slice7: drive [`live_nvme_enable`] under a frame tracker and always
/// return the DMA frames afterwards, whichever path (success or refusal) the
/// probe takes. Returns the probe outcome plus the cleanup proof.
///
/// A successful probe whose frames did not all come back is converted to
/// [`LiveNvmeError::FrameRelease`] so the `NVME-HW` gate also fails closed;
/// on an already-failing probe the original reason is kept, while the
/// `NVME-FREE` line independently reports the cleanup state.
///
/// # Safety
/// Post-EBS only, on the boot thread (see [`live_nvme_enable`]).
#[cfg(not(test))]
unsafe fn live_nvme_probe(
    info: &BootInfo,
    alloc: &mut FrameAllocator,
) -> (Result<LiveNvme, LiveNvmeError>, NvmeFree) {
    let before = alloc.free_pages();
    let mut frames = ProbeRuns::new();
    let mut result = unsafe { live_nvme_enable(info, alloc, &mut frames) };
    let free = release_probe_frames(alloc, &mut frames, before);
    if result.is_ok() && !free.ok() {
        result = Err(LiveNvmeError::FrameRelease);
    }
    (result, free)
}

/// Emit the S13 #76(c)/#87 live NVMe witness (see [`live_nvme_enable`]).
///
/// # Safety
/// Post-EBS only, on the boot thread (see [`live_nvme_enable`]).
#[cfg(not(test))]
unsafe fn probe_live_nvme<E>(
    info: &BootInfo,
    alloc: &mut FrameAllocator,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    let (result, free) = unsafe { live_nvme_probe(info, alloc) };
    write_live_nvme_line(result, emit)?;
    write_nvme_free_line(free, emit)
}

/// S16 slice3b: locate the live `e1000` and read one status dword over BAR0.
///
/// Reuses the S13 ECAM path ([`live_mcfg_window`] + [`EcamWindowReader`]) so the
/// same already-proven address-translation rails drive NIC discovery. The
/// located function MUST be the pinned QEMU `e1000` (`vid=0x8086 did=0x100e`):
/// a readable status dword only proves MMIO works, so an unexpected identity
/// fails closed with [`NicDiscoveryError::UnexpectedId`] before the status read
/// can satisfy the gate (REVIEW #1300 risk 2).
///
/// Fail closed: a missing MCFG window / unreadable ECAM collapses to
/// [`NicDiscoveryError::EcamUnreadable`]; an unmapped or non-writable BAR0
/// window to [`NicDiscoveryError::BadBar`]; discovery and status-read errors
/// pass through. The ECAM window covers one bus stride, and
/// [`EcamWindowReader`] bounds-checks the whole `find_nic` 0..=255 bus scan, so
/// buses outside the window are "absent", never dereferenced (REVIEW #1300
/// risk 3).
///
/// # Safety
/// Post-EBS only, on the boot thread: reads live `CR3` and dereferences the
/// firmware page tables through [`phys_to_table_ptr`] (see
/// [`live_mcfg_window`]). The caller must not switch address spaces before the
/// identity is read.
#[cfg(not(test))]
unsafe fn live_nic_identity(info: &BootInfo) -> Result<NicIdentity, NicDiscoveryError> {
    let window =
        unsafe { live_mcfg_window(info) }.map_err(|_| NicDiscoveryError::EcamUnreadable)?;
    let root = KernelRoot::new(cr3_pml4_base(read_cr3()));
    let lookup = |base| phys_to_table_ptr(info, base);
    // SAFETY: `lookup` is the real guest page-table reader and `root` is the
    // active kernel root, exactly as `IdentityReadWindow::from_kernel_root`
    // requires.
    let Some(ecam_window) = (unsafe {
        IdentityReadWindow::from_kernel_root(&root, window.base, ECAM_BUS_STRIDE, lookup)
    }) else {
        return Err(NicDiscoveryError::EcamUnreadable);
    };
    let ecam = EcamWindowReader::new(window, IdentityReadPhys::new(ecam_window));
    let function = find_nic(&ecam)?;
    if !function.is_e1000() {
        return Err(NicDiscoveryError::UnexpectedId);
    }
    // SAFETY: same active-root reader; BAR0 is a device MMIO window the platform
    // must map identity + writable before this backend may touch it.
    let Some(bar0) = (unsafe {
        IdentityWindow::from_kernel_root(&root, function.bar0, NIC_BAR0_WINDOW, lookup)
    }) else {
        return Err(NicDiscoveryError::BadBar);
    };
    let Some(mmio) = MmioWindowReader::new(function.bar0, NIC_BAR0_WINDOW, IdentityPhys::new(bar0))
    else {
        return Err(NicDiscoveryError::BadBar);
    };
    read_nic_identity(function, &mmio)
}

/// S16 slice3b: emit the live `NIC-HW` witness (see [`live_nic_identity`]).
///
/// # Safety
/// Post-EBS only, on the boot thread (see [`live_nic_identity`]).
#[cfg(not(test))]
unsafe fn probe_live_nic<E>(
    info: &BootInfo,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    write_nic_line(unsafe { live_nic_identity(info) }, emit)
}

/// S16 slice5m: fail-closed live-ring failure (never panics).
#[cfg(not(test))]
#[derive(Debug, Clone, Copy)]
enum LiveNicError {
    Mcfg,
    EcamWindow,
    Discovery(NicDiscoveryError),
    UnexpectedId,
    Bar0Window,
    Alloc,
    Frames,
    Bringup(NicBringupError),
    RxFrame,
    FrameRelease,
    ResetFailed,
}

#[cfg(not(test))]
impl LiveNicError {
    /// Stable fail-closed reason token for the `NIC-RING` witness.
    #[must_use]
    const fn token(self) -> &'static str {
        match self {
            Self::Mcfg => "mcfg",
            Self::EcamWindow => "ecam-window",
            Self::Discovery(err) => err.token(),
            Self::UnexpectedId => "unexpected-id",
            Self::Bar0Window => "bar0-window",
            Self::Alloc => "alloc",
            Self::Frames => "frames",
            Self::Bringup(err) => err.token(),
            Self::RxFrame => "rx-frame",
            Self::FrameRelease => "frame-release",
            Self::ResetFailed => "reset-failed",
        }
    }
}

/// S16 slice5m: one completed live loopback TX/RX pair.
#[cfg(not(test))]
#[derive(Debug, Clone, Copy)]
struct LiveNicRing {
    tx_done: bool,
    rx_done: bool,
    rx_len: u16,
    rx_errors: u8,
    magic_ok: bool,
    svc_tx: u32,
    svc_rx: u32,
    svc_len: u16,
    svc_err: u32,
    svc_lost: u32,
    svc_polls: u32,
    svc_ticks: u64,
    one_svc_ticks: u64,
    one_svc_polls: u32,
    svc_first_frame_ticks: u64,
    svc_steady_ticks: u64,
    svc_steady_frames: u32,
    loss_tx: u32,
    loss_rx: u32,
    loss_lost: u32,
    loss_err: u32,
    drop_en_before: bool,
    drop_en_after: bool,
    drop_tx: bool,
    drop_rx_dd: bool,
    drop_accepted: bool,
    drop_err: u8,
    drop_pos_tx: bool,
    drop_pos_rx: bool,
    drop_pos_accepted: bool,
}

/// Emit `NIC-RING ok=<0|1> tx=<0|1> rx=<0|1> len=<dec> err=<dec>
/// frames=<dec> free=<0|1>`, then on success the burst witness
/// `NIC-SVC ok=<0|1> tx=<dec> rx=<dec> len=<dec> err=<dec> lost=<dec>
/// polls=<dec> ticks=<dec> frames=<dec> free=<0|1>`, then the calibrated
/// service-cost witness `NIC-COST ok=<0|1> model=service one=<dec> polls1=<dec>
/// shared=<dec> pollsN=<dec> burst=<dec> per=<dec> ratio=<dec> cold=<dec>
/// steady=<dec> sframes=<dec> coldratio=<dec> colddom=<0|1> free=<0|1>`, then
/// the live loss-injection witness `NIC-LOSS ok=<0|1> tx=<dec> rx=<dec>
/// lost=<dec> err=<dec>`, then the RX-disabled drop witness `NIC-DROP ok=<0|1>
/// en=<0|1> dis=<0|1> tx=<0|1> dd=<0|1> acc=<0|1> err=<dec> ptx=<0|1> prx=<0|1>
/// pacc=<0|1>`. `NIC-RING ok=1` requires both completions, the RX magic at
/// offset 14, zero RX errors, and every DMA frame returned; `NIC-SVC ok=1`
/// additionally requires all [`NIC_SVC_FRAMES`] burst frames clean with a
/// nonzero poll/tick count; `NIC-COST ok=1` compares the service-loop work of
/// the one-shot frame against the shared burst per frame (see
/// [`measure_service_cost`]); `NIC-LOSS ok=1` requires the wrong-magic negative
/// to land — one frame transmitted, none accepted, exactly one lost, and a
/// nonzero RX-error count, so an RX-timeout/drop (which leaves `err=0`) cannot
/// stand in for the content-mismatch branch; `NIC-DROP ok=1` requires the
/// enabled-then-disabled receiver readback (`en=1 dis=0`) to bracket a frame
/// the device transmitted but that left the armed RX descriptor untouched with
/// no error bits, plus the after-re-enable positive (`ptx=1 prx=1 pacc=1`), so
/// the drop is attributable to `RCTL.EN=0` alone. Any failure prints
/// `NIC-RING ok=0 reason=<token>` fail-closed.
#[cfg(not(test))]
fn write_nic_ring_line<E>(
    result: Result<LiveNicRing, LiveNicError>,
    free: NvmeFree,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    match result {
        Ok(ring) => {
            let ok =
                ring.tx_done && ring.rx_done && ring.magic_ok && ring.rx_errors == 0 && free.ok();
            write_str(emit, "NIC-RING ok=")?;
            write_u64_dec(emit, u64::from(ok))?;
            write_str(emit, " tx=")?;
            write_u64_dec(emit, u64::from(ring.tx_done))?;
            write_str(emit, " rx=")?;
            write_u64_dec(emit, u64::from(ring.rx_done))?;
            write_str(emit, " len=")?;
            write_u64_dec(emit, u64::from(ring.rx_len))?;
            write_str(emit, " err=")?;
            write_u64_dec(emit, u64::from(ring.rx_errors))?;
            write_str(emit, " frames=")?;
            write_u64_dec(emit, free.frames as u64)?;
            write_str(emit, " free=")?;
            write_u64_dec(emit, u64::from(free.ok()))?;
            write_str(emit, "\n")?;
            let svc_ok = ring.svc_tx == NIC_SVC_FRAMES
                && ring.svc_rx == NIC_SVC_FRAMES
                && ring.svc_lost == 0
                && ring.svc_err == 0
                && ring.svc_polls > 0
                && ring.svc_ticks > 0
                && free.ok();
            write_str(emit, "NIC-SVC ok=")?;
            write_u64_dec(emit, u64::from(svc_ok))?;
            write_str(emit, " tx=")?;
            write_u64_dec(emit, u64::from(ring.svc_tx))?;
            write_str(emit, " rx=")?;
            write_u64_dec(emit, u64::from(ring.svc_rx))?;
            write_str(emit, " len=")?;
            write_u64_dec(emit, u64::from(ring.svc_len))?;
            write_str(emit, " err=")?;
            write_u64_dec(emit, u64::from(ring.svc_err))?;
            write_str(emit, " lost=")?;
            write_u64_dec(emit, u64::from(ring.svc_lost))?;
            write_str(emit, " polls=")?;
            write_u64_dec(emit, u64::from(ring.svc_polls))?;
            write_str(emit, " ticks=")?;
            write_u64_dec(emit, ring.svc_ticks)?;
            write_str(emit, " frames=")?;
            write_u64_dec(emit, free.frames as u64)?;
            write_str(emit, " free=")?;
            write_u64_dec(emit, u64::from(free.ok()))?;
            write_str(emit, "\n")?;
            let cost = measure_service_cost(
                ring.one_svc_ticks,
                ring.one_svc_polls,
                ring.svc_ticks,
                ring.svc_polls,
                NIC_SVC_FRAMES,
                ring.svc_first_frame_ticks,
                ring.svc_steady_ticks,
                ring.svc_steady_frames,
            );
            let cost_ok = cost.ok && free.ok();
            write_str(emit, "NIC-COST ok=")?;
            write_u64_dec(emit, u64::from(cost_ok))?;
            write_str(emit, " model=service one=")?;
            write_u64_dec(emit, cost.one_ticks)?;
            write_str(emit, " polls1=")?;
            write_u64_dec(emit, u64::from(cost.one_polls))?;
            write_str(emit, " shared=")?;
            write_u64_dec(emit, cost.shared_ticks)?;
            write_str(emit, " pollsN=")?;
            write_u64_dec(emit, u64::from(cost.shared_polls))?;
            write_str(emit, " burst=")?;
            write_u64_dec(emit, u64::from(cost.frames))?;
            write_str(emit, " per=")?;
            write_u64_dec(emit, cost.per_frame_ticks)?;
            write_str(emit, " ratio=")?;
            write_u64_dec(emit, cost.ratio_milli)?;
            write_str(emit, " cold=")?;
            write_u64_dec(emit, cost.first_frame_ticks)?;
            write_str(emit, " steady=")?;
            write_u64_dec(emit, cost.steady_ticks)?;
            write_str(emit, " sframes=")?;
            write_u64_dec(emit, u64::from(cost.steady_frames))?;
            write_str(emit, " coldratio=")?;
            write_u64_dec(emit, cost.cold_ratio_milli)?;
            write_str(emit, " colddom=")?;
            write_u64_dec(emit, u64::from(cost.cold_start_dominates))?;
            write_str(emit, " free=")?;
            write_u64_dec(emit, u64::from(free.ok()))?;
            write_str(emit, "\n")?;
            let loss_ok = ring.loss_tx == 1
                && ring.loss_rx == 0
                && ring.loss_lost == 1
                && ring.loss_err > 0
                && free.ok();
            write_str(emit, "NIC-LOSS ok=")?;
            write_u64_dec(emit, u64::from(loss_ok))?;
            write_str(emit, " tx=")?;
            write_u64_dec(emit, u64::from(ring.loss_tx))?;
            write_str(emit, " rx=")?;
            write_u64_dec(emit, u64::from(ring.loss_rx))?;
            write_str(emit, " lost=")?;
            write_u64_dec(emit, u64::from(ring.loss_lost))?;
            write_str(emit, " err=")?;
            write_u64_dec(emit, u64::from(ring.loss_err))?;
            write_str(emit, "\n")?;
            let drop_ok = ring.drop_en_before
                && !ring.drop_en_after
                && ring.drop_tx
                && !ring.drop_rx_dd
                && !ring.drop_accepted
                && ring.drop_err == 0
                && ring.drop_pos_tx
                && ring.drop_pos_rx
                && ring.drop_pos_accepted
                && free.ok();
            write_str(emit, "NIC-DROP ok=")?;
            write_u64_dec(emit, u64::from(drop_ok))?;
            write_str(emit, " en=")?;
            write_u64_dec(emit, u64::from(ring.drop_en_before))?;
            write_str(emit, " dis=")?;
            write_u64_dec(emit, u64::from(ring.drop_en_after))?;
            write_str(emit, " tx=")?;
            write_u64_dec(emit, u64::from(ring.drop_tx))?;
            write_str(emit, " dd=")?;
            write_u64_dec(emit, u64::from(ring.drop_rx_dd))?;
            write_str(emit, " acc=")?;
            write_u64_dec(emit, u64::from(ring.drop_accepted))?;
            write_str(emit, " err=")?;
            write_u64_dec(emit, u64::from(ring.drop_err))?;
            write_str(emit, " ptx=")?;
            write_u64_dec(emit, u64::from(ring.drop_pos_tx))?;
            write_str(emit, " prx=")?;
            write_u64_dec(emit, u64::from(ring.drop_pos_rx))?;
            write_str(emit, " pacc=")?;
            write_u64_dec(emit, u64::from(ring.drop_pos_accepted))?;
            write_str(emit, "\n")
        }
        Err(err) => {
            write_str(emit, "NIC-RING ok=0 reason=")?;
            write_str(emit, err.token())?;
            write_str(emit, "\n")
        }
    }
}

/// S16 slice5m: wire the e1000 descriptor rings onto live DMA and run one
/// PHY-loopback TX/RX pair.
///
/// Discovery, the e1000 identity pin, and the ECAM rail mirror
/// [`live_nic_identity`]; the ring registers sit outside its one-page BAR
/// window, so this probe proves [`NIC_RING_BAR0_WINDOW`] instead. TX/RX ring
/// and frame buffers are four one-page frames from the threaded allocator,
/// each proven identity+writable by its own `IdentityWindow` and minted via
/// [`NicRingSpec::from_frame`]. The frame is broadcast-addressed
/// ([`LOOPBACK_FRAME_DST`], admitted by `RCTL.BAM`; the receive-address
/// registers are outside the proven window). The settle closure waits
/// [`NIC_RX_FLUSH_SETTLE_MS`] on the PIT so QEMU's `RCTL`-armed receive
/// flush timer expires before the TX doorbell (REVIEW #1335 F4, #1337).
/// The device is reset before returning, so it never points at frames the
/// caller is about to release.
///
/// # Safety
/// Post-EBS only, on the boot thread: reads live `CR3` and dereferences the
/// firmware page tables through [`phys_to_table_ptr`] (see
/// [`live_mcfg_window`]). The caller must not switch address spaces before
/// the returned outcome is consumed.
#[cfg(not(test))]
unsafe fn live_nic_ring(
    info: &BootInfo,
    alloc: &mut FrameAllocator,
    frames: &mut ProbeRuns,
) -> Result<LiveNicRing, LiveNicError> {
    let window = unsafe { live_mcfg_window(info) }.map_err(|_| LiveNicError::Mcfg)?;
    let root = KernelRoot::new(cr3_pml4_base(read_cr3()));
    let lookup = |base| phys_to_table_ptr(info, base);
    // SAFETY: same active-root reader as `live_nic_identity`.
    let Some(ecam_window) = (unsafe {
        IdentityReadWindow::from_kernel_root(&root, window.base, ECAM_BUS_STRIDE, lookup)
    }) else {
        return Err(LiveNicError::EcamWindow);
    };
    let ecam = EcamWindowReader::new(window, IdentityReadPhys::new(ecam_window));
    let function = find_nic(&ecam).map_err(LiveNicError::Discovery)?;
    if !function.is_e1000() {
        return Err(LiveNicError::UnexpectedId);
    }
    // SAFETY: same active-root reader; the four-page window covers the ring
    // registers the one-page identity window cannot reach.
    let Some(bar0) = (unsafe {
        IdentityWindow::from_kernel_root(&root, function.bar0, NIC_RING_BAR0_WINDOW, lookup)
    }) else {
        return Err(LiveNicError::Bar0Window);
    };
    let Some(mut mmio) =
        MmioWindowReader::new(function.bar0, NIC_RING_BAR0_WINDOW, IdentityPhys::new(bar0))
    else {
        return Err(LiveNicError::Bar0Window);
    };

    let Some(tx_ring_phys) = frames.alloc(alloc, 1) else {
        return Err(LiveNicError::Alloc);
    };
    let Some(rx_ring_phys) = frames.alloc(alloc, 1) else {
        return Err(LiveNicError::Alloc);
    };
    let Some(tx_frame_phys) = frames.alloc(alloc, 1) else {
        return Err(LiveNicError::Alloc);
    };
    let Some(rx_frame_phys) = frames.alloc(alloc, 1) else {
        return Err(LiveNicError::Alloc);
    };

    // SAFETY: same active-root reader; each frame is proven identity +
    // writable so its physical DMA base is also a valid VA of the same bytes.
    let Some(tx_ring_win) =
        (unsafe { IdentityWindow::from_kernel_root(&root, tx_ring_phys, PAGE_SIZE, lookup) })
    else {
        return Err(LiveNicError::Frames);
    };
    let Some(rx_ring_win) =
        (unsafe { IdentityWindow::from_kernel_root(&root, rx_ring_phys, PAGE_SIZE, lookup) })
    else {
        return Err(LiveNicError::Frames);
    };
    let Some(tx_frame_win) =
        (unsafe { IdentityWindow::from_kernel_root(&root, tx_frame_phys, PAGE_SIZE, lookup) })
    else {
        return Err(LiveNicError::Frames);
    };
    let Some(rx_frame_win) =
        (unsafe { IdentityWindow::from_kernel_root(&root, rx_frame_phys, PAGE_SIZE, lookup) })
    else {
        return Err(LiveNicError::Frames);
    };

    let tx_spec = NicRingSpec::from_frame(tx_ring_win, tx_ring_phys, PAGE_SIZE)
        .map_err(LiveNicError::Bringup)?;
    let rx_spec = NicRingSpec::from_frame(rx_ring_win, rx_ring_phys, PAGE_SIZE)
        .map_err(LiveNicError::Bringup)?;

    // SAFETY: each window proved the whole page identity-mapped writable RAM
    // the allocator just handed out exclusively, so a page-length slice at
    // VA == PA cannot alias or fault.
    let tx_ring = unsafe {
        core::slice::from_raw_parts_mut(tx_ring_win.base() as *mut u8, PAGE_SIZE as usize)
    };
    // SAFETY: as above for the RX ring.
    let rx_ring = unsafe {
        core::slice::from_raw_parts_mut(rx_ring_win.base() as *mut u8, PAGE_SIZE as usize)
    };
    // SAFETY: as above for the TX frame.
    let tx_frame = unsafe {
        core::slice::from_raw_parts_mut(tx_frame_win.base() as *mut u8, PAGE_SIZE as usize)
    };
    // SAFETY: as above for the RX frame.
    let rx_frame = unsafe {
        core::slice::from_raw_parts_mut(rx_frame_win.base() as *mut u8, PAGE_SIZE as usize)
    };
    if tx_ring.as_ptr() as u64 != tx_ring_win.base()
        || rx_ring.as_ptr() as u64 != rx_ring_win.base()
        || tx_frame.as_ptr() as u64 != tx_frame_win.base()
        || rx_frame.as_ptr() as u64 != rx_frame_win.base()
    {
        return Err(LiveNicError::Frames);
    }
    tx_ring.fill(0);
    rx_ring.fill(0);
    rx_frame.fill(0);
    tx_frame.fill(0xA5);
    tx_frame[..6].copy_from_slice(LOOPBACK_FRAME_DST.as_bytes());
    tx_frame[6] = 0x02;
    tx_frame[12] = 0x08;
    tx_frame[14..14 + NIC_RING_MAGIC.len()].copy_from_slice(NIC_RING_MAGIC);

    // The settle binds the F4 budget at the call site: PIT millisecond wait
    // for exactly the named constant, never a literal or a no-op.
    let mut settle = || {
        wait_pit_ms(NIC_RX_FLUSH_SETTLE_MS);
    };
    let mut clock = || unsafe { read_tsc_fenced() };
    let outcome = match run_loopback_probe(
        &mut mmio,
        tx_spec,
        tx_ring,
        tx_frame_phys,
        NIC_RING_FRAME_LEN,
        rx_spec,
        rx_ring,
        rx_frame_phys,
        NIC_RING_RX_BUFFER_LEN,
        &mut clock,
        &mut settle,
        NIC_RING_POLLS,
    ) {
        Ok(outcome) => outcome,
        Err(err) => match reset_device(&mut mmio) {
            Ok(()) => return Err(LiveNicError::Bringup(err)),
            Err(_) => return Err(LiveNicError::ResetFailed),
        },
    };

    let magic_ok = outcome.rx_len as usize >= 14 + NIC_RING_MAGIC.len()
        && rx_frame[14..14 + NIC_RING_MAGIC.len()] == *NIC_RING_MAGIC;
    // Never leave the device enabled over frames the wrapper releases next.
    // A failed reset after armed rings maps to ResetFailed, which the wrapper
    // turns into a fail-closed frame leak instead of a release (REVIEW #1341 F1).
    if reset_device(&mut mmio).is_err() {
        return Err(LiveNicError::ResetFailed);
    }
    if !outcome.tx_done || !outcome.rx_done || outcome.rx_errors != 0 || !magic_ok {
        return Err(LiveNicError::RxFrame);
    }

    // Sustained polling burst on the same frames (board #128): one more
    // bring-up + settle, then NIC_SVC_FRAMES sequential frames serviced by
    // polling. The RX buffer is re-zeroed so no one-shot byte can satisfy
    // the per-frame magic check.
    rx_frame.fill(0);
    let mut settle_burst = || {
        wait_pit_ms(NIC_RX_FLUSH_SETTLE_MS);
    };
    let mut clock_burst = || unsafe { read_tsc_fenced() };
    let svc = match run_loopback_burst(
        &mut mmio,
        tx_spec,
        tx_ring,
        tx_frame_phys,
        NIC_RING_FRAME_LEN,
        rx_spec,
        rx_ring,
        rx_frame_phys,
        rx_frame,
        NIC_RING_RX_BUFFER_LEN,
        NIC_RING_MAGIC,
        NIC_SVC_FRAMES,
        &mut clock_burst,
        &mut settle_burst,
        NIC_RING_POLLS,
    ) {
        Ok(svc) => svc,
        Err(err) => match reset_device(&mut mmio) {
            Ok(()) => return Err(LiveNicError::Bringup(err)),
            Err(_) => return Err(LiveNicError::ResetFailed),
        },
    };
    if reset_device(&mut mmio).is_err() {
        return Err(LiveNicError::ResetFailed);
    }

    // Live loss injection (board #128): one more one-frame burst whose expected
    // magic differs from the magic the looped-back frame carries, so the live
    // service must count exactly one lost frame, accept none, and stop + reset.
    // This witnesses the `lost > 0` counting path on real hardware, not only in
    // the host fake-device tests.
    rx_frame.fill(0);
    let mut settle_loss = || {
        wait_pit_ms(NIC_RX_FLUSH_SETTLE_MS);
    };
    let mut clock_loss = || unsafe { read_tsc_fenced() };
    let loss = match run_loopback_burst(
        &mut mmio,
        tx_spec,
        tx_ring,
        tx_frame_phys,
        NIC_RING_FRAME_LEN,
        rx_spec,
        rx_ring,
        rx_frame_phys,
        rx_frame,
        NIC_RING_RX_BUFFER_LEN,
        NIC_LOSS_MAGIC,
        1,
        &mut clock_loss,
        &mut settle_loss,
        NIC_RING_POLLS,
    ) {
        Ok(loss) => loss,
        Err(err) => match reset_device(&mut mmio) {
            Ok(()) => return Err(LiveNicError::Bringup(err)),
            Err(_) => return Err(LiveNicError::ResetFailed),
        },
    };
    if reset_device(&mut mmio).is_err() {
        return Err(LiveNicError::ResetFailed);
    }

    // Live RX-disabled drop witness (board #129): enable the receiver, prove it
    // stuck, disable it, prove that stuck, then send the good-magic frame the
    // device would otherwise loop back. A disabled receiver must leave the
    // armed RX descriptor untouched (no DD, no error bits), and the identical
    // frame must land after the receiver is re-enabled — so the negative is
    // attributable to RCTL.EN=0 alone (REVIEW #1357), not to an RX timeout,
    // which also leaves err=0.
    rx_frame.fill(0);
    let mut settle_drop = || {
        wait_pit_ms(NIC_RX_FLUSH_SETTLE_MS);
    };
    let mut clock_drop = || unsafe { read_tsc_fenced() };
    let drop = match run_rx_disabled_drop(
        &mut mmio,
        tx_spec,
        tx_ring,
        tx_frame_phys,
        NIC_RING_FRAME_LEN,
        rx_spec,
        rx_ring,
        rx_frame_phys,
        rx_frame,
        NIC_RING_RX_BUFFER_LEN,
        NIC_RING_MAGIC,
        &mut clock_drop,
        &mut settle_drop,
        NIC_RING_POLLS,
    ) {
        Ok(drop) => drop,
        Err(err) => return Err(LiveNicError::Bringup(err)),
    };
    Ok(LiveNicRing {
        tx_done: outcome.tx_done,
        rx_done: outcome.rx_done,
        rx_len: outcome.rx_len,
        rx_errors: outcome.rx_errors,
        magic_ok,
        svc_tx: svc.tx_ok,
        svc_rx: svc.rx_ok,
        svc_len: svc.last_rx_len,
        svc_err: svc.rx_errors,
        svc_lost: svc.lost,
        svc_polls: svc.polls,
        svc_ticks: svc.elapsed,
        one_svc_ticks: outcome.service_ticks,
        one_svc_polls: outcome.service_polls,
        svc_first_frame_ticks: svc.first_frame_ticks,
        svc_steady_ticks: svc.steady_ticks,
        svc_steady_frames: svc.steady_frames,
        loss_tx: loss.tx_ok,
        loss_rx: loss.rx_ok,
        loss_lost: loss.lost,
        loss_err: loss.rx_errors,
        drop_en_before: drop.rctl_en_before_disable,
        drop_en_after: drop.rctl_en_after_disable,
        drop_tx: drop.tx_done,
        drop_rx_dd: drop.rx_dd,
        drop_accepted: drop.rx_accepted,
        drop_err: drop.rx_errors,
        drop_pos_tx: drop.positive_tx_done,
        drop_pos_rx: drop.positive_rx_done,
        drop_pos_accepted: drop.positive_accepted,
    })
}

/// S16 slice5m: drive [`live_nic_ring`] under a frame tracker and always
/// return the DMA frames afterwards (mirrors the NVMe probe wrapper). A
/// successful probe whose frames did not all come back becomes
/// [`LiveNicError::FrameRelease`] so the gate fails closed on a leak.
///
/// # Safety
/// Post-EBS only, on the boot thread (see [`live_nic_ring`]).
#[cfg(not(test))]
unsafe fn live_nic_ring_probe(
    info: &BootInfo,
    alloc: &mut FrameAllocator,
) -> (Result<LiveNicRing, LiveNicError>, NvmeFree) {
    let before = alloc.free_pages();
    let mut frames = ProbeRuns::new();
    let mut result = unsafe { live_nic_ring(info, alloc, &mut frames) };
    if matches!(result, Err(LiveNicError::ResetFailed)) {
        // The device may still be enabled over the tracked DMA frames:
        // leaking them (fail-closed `free=0`) beats returning pages the
        // device can still DMA into to the allocator (REVIEW #1341 F1).
        let free = NvmeFree {
            before,
            after: alloc.free_pages(),
            frames: frames.len,
            released: false,
        };
        return (result, free);
    }
    let free = release_probe_frames(alloc, &mut frames, before);
    if result.is_ok() && !free.ok() {
        result = Err(LiveNicError::FrameRelease);
    }
    (result, free)
}

/// S16 slice5m: emit the live `NIC-RING` witness (see [`live_nic_ring`]).
///
/// # Safety
/// Post-EBS only, on the boot thread (see [`live_nic_ring`]).
#[cfg(not(test))]
unsafe fn probe_live_nic_ring<E>(
    info: &BootInfo,
    alloc: &mut FrameAllocator,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    let (result, free) = unsafe { live_nic_ring_probe(info, alloc) };
    write_nic_ring_line(result, free, emit)
}

/// S16 #135/#1401 F1: true while the live NIC IRQ window is armed (vector
/// unmasked). Shared with the panic handler so a panic inside the armed window
/// still masks the device (`IMC`), drops the pending cause (`ICR`), and
/// restores the IRQ0-only PIC baseline before parking.
#[cfg(not(test))]
static NIC_IRQ_ARMED: AtomicBool = AtomicBool::new(false);

/// Mask interrupts and quiesce only if the live NIC IRQ window is armed.
/// Clearing the latch first makes a second call (explicit quiesce followed by
/// `Drop`, or panic during unwind) a no-op, so the IMC/ICR/PIC sequence runs
/// exactly once.
#[cfg(not(test))]
unsafe fn quiesce_nic_irq_window() {
    if NIC_IRQ_ARMED.swap(false, Ordering::AcqRel) {
        cli();
        nic_irq_quiesce();
    }
}

/// Structural guard for the live NIC IRQ window (S16 #135, REVIEW #1401 F1).
///
/// Create it BEFORE `nic_irq_prepare` and call [`arm`](Self::arm) only AFTER
/// `prepare` succeeds: an early prepare error must not write `IMC` at base 0
/// or touch the PIC. Once armed, every normal return (including early `Err`
/// paths after the first poll left IF=1) and `Drop` runs `cli` +
/// `nic_irq_quiesce`; the panic handler calls the same latch for the panic
/// exit.
#[cfg(not(test))]
struct LiveNicIrqGuard {
    _private: (),
}

#[cfg(not(test))]
impl LiveNicIrqGuard {
    fn new() -> Self {
        Self { _private: () }
    }

    fn arm(&mut self) {
        NIC_IRQ_ARMED.store(true, Ordering::Release);
    }

    fn quiesce(&mut self) {
        // SAFETY: post-EBS boot thread, masked here before any device/PIC I/O.
        unsafe { quiesce_nic_irq_window() };
    }
}

#[cfg(not(test))]
impl Drop for LiveNicIrqGuard {
    fn drop(&mut self) {
        self.quiesce();
    }
}

/// S16 #135: fail-closed live NIC-IRQ failure (never panics).
#[cfg(not(test))]
#[derive(Debug, Clone, Copy)]
enum LiveNicIrqError {
    Mcfg,
    EcamWindow,
    Discovery(NicDiscoveryError),
    UnexpectedId,
    BadRoute,
    Irq(NicIrqError),
    Bar0Window,
    Alloc,
    Frames,
    Bringup(NicBringupError),
    FrameRelease,
    ResetFailed,
}

#[cfg(not(test))]
impl LiveNicIrqError {
    #[must_use]
    const fn token(self) -> &'static str {
        match self {
            Self::Mcfg => "mcfg",
            Self::EcamWindow => "ecam-window",
            Self::Discovery(err) => err.token(),
            Self::UnexpectedId => "unexpected-id",
            Self::BadRoute => "bad-route",
            Self::Irq(err) => err.token(),
            Self::Bar0Window => "bar0-window",
            Self::Alloc => "alloc",
            Self::Frames => "frames",
            Self::Bringup(err) => err.token(),
            Self::FrameRelease => "frame-release",
            Self::ResetFailed => "reset-failed",
        }
    }
}

/// S16 #135: live interrupt-driven burst witness fields.
#[cfg(not(test))]
#[derive(Debug, Clone, Copy)]
struct LiveNicIrq {
    raw: u32,
    line: u8,
    pin: u8,
    vector: usize,
    tx: u32,
    rx: u32,
    lost: u32,
    completions: u32,
    spurious: u32,
    polls: u32,
}

/// Emit `NIC-IRQ ok=<0|1> raw=0x... line=<dec> pin=<dec> vec=<dec>
/// tx=<dec> rx=<dec> lost=<dec> comp=<dec> sp=<dec> polls=<dec>
/// free=<0|1>` (S16 #135), or `NIC-IRQ ok=0 reason=<token>` fail-closed.
/// `ok=1` requires every burst frame to complete through the ISR-recorded
/// completions (`tx=rx=NIC_IRQ_FRAMES`, `lost=0`, nonzero completion delta and
/// poll count, zero spurious causes) with every tracked DMA frame released.
#[cfg(not(test))]
fn write_nic_irq_line<E>(
    result: Result<LiveNicIrq, LiveNicIrqError>,
    free: NvmeFree,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    match result {
        Ok(irq) => {
            let ok = irq.tx == NIC_IRQ_FRAMES
                && irq.rx == NIC_IRQ_FRAMES
                && irq.lost == 0
                && irq.completions >= irq.rx
                && irq.spurious == 0
                && irq.polls > 0
                && irq.line != 0
                && irq.line < 16
                && irq.pin != 0
                && free.ok();
            write_str(emit, "NIC-IRQ ok=")?;
            write_u64_dec(emit, u64::from(ok))?;
            write_str(emit, " raw=")?;
            write_u64_hex(emit, u64::from(irq.raw))?;
            write_str(emit, " line=")?;
            write_u64_dec(emit, u64::from(irq.line))?;
            write_str(emit, " pin=")?;
            write_u64_dec(emit, u64::from(irq.pin))?;
            write_str(emit, " vec=")?;
            write_u64_dec(emit, irq.vector as u64)?;
            write_str(emit, " tx=")?;
            write_u64_dec(emit, u64::from(irq.tx))?;
            write_str(emit, " rx=")?;
            write_u64_dec(emit, u64::from(irq.rx))?;
            write_str(emit, " lost=")?;
            write_u64_dec(emit, u64::from(irq.lost))?;
            write_str(emit, " comp=")?;
            write_u64_dec(emit, u64::from(irq.completions))?;
            write_str(emit, " sp=")?;
            write_u64_dec(emit, u64::from(irq.spurious))?;
            write_str(emit, " polls=")?;
            write_u64_dec(emit, u64::from(irq.polls))?;
            write_str(emit, " free=")?;
            write_u64_dec(emit, u64::from(free.ok()))?;
            write_str(emit, "\n")
        }
        Err(err) => {
            write_str(emit, "NIC-IRQ ok=0 reason=")?;
            write_str(emit, err.token())?;
            write_str(emit, "\n")
        }
    }
}

/// S16 #135: live interrupt-driven loopback probe.
///
/// Reuses the live NIC discovery/ECAM path, reads the raw PCI config dword at
/// `0x3C` for the routed Interrupt Line + Pin, and proves the four-page BAR0
/// window the rings live in. After all frames/rings are ready it creates the
/// structural [`LiveNicIrqGuard`] **before** `nic_irq_prepare`, arms quiesce
/// only after prepare succeeds, runs the eight-frame burst with
/// [`NicIrqLiveWait`] (the vector ISR records completions), and quiesces the
/// device/PIC immediately when the burst returns, before the device is reset
/// and the DMA frames are released.
///
/// # Safety
/// Post-EBS only, on the boot thread; reads live `CR3` and dereferences the
/// firmware page tables through [`phys_to_table_ptr`] (see
/// [`live_mcfg_window`]).
#[cfg(not(test))]
unsafe fn live_nic_irq(
    info: &BootInfo,
    alloc: &mut FrameAllocator,
    frames: &mut ProbeRuns,
) -> Result<LiveNicIrq, LiveNicIrqError> {
    let window = unsafe { live_mcfg_window(info) }.map_err(|_| LiveNicIrqError::Mcfg)?;
    let root = KernelRoot::new(cr3_pml4_base(read_cr3()));
    let lookup = |base| phys_to_table_ptr(info, base);
    // SAFETY: same active-root reader as `live_nic_ring`.
    let Some(ecam_window) = (unsafe {
        IdentityReadWindow::from_kernel_root(&root, window.base, ECAM_BUS_STRIDE, lookup)
    }) else {
        return Err(LiveNicIrqError::EcamWindow);
    };
    let ecam = EcamWindowReader::new(window, IdentityReadPhys::new(ecam_window));
    let function = find_nic(&ecam).map_err(LiveNicIrqError::Discovery)?;
    if !function.is_e1000() {
        return Err(LiveNicIrqError::UnexpectedId);
    }
    let raw = ecam
        .read_u32(function.bdf, PCI_INTERRUPT_LINE_OFFSET)
        .ok_or(LiveNicIrqError::Discovery(
            NicDiscoveryError::EcamUnreadable,
        ))?;
    let line = pci_interrupt_line(raw);
    let pin = pci_interrupt_pin(raw);
    if pin == 0 || pin > 4 || nic_irq_target(line).is_none() {
        return Err(LiveNicIrqError::BadRoute);
    }
    // SAFETY: same active-root reader; the four-page window covers the ring
    // registers the one-page identity window cannot reach.
    let Some(bar0) = (unsafe {
        IdentityWindow::from_kernel_root(&root, function.bar0, NIC_RING_BAR0_WINDOW, lookup)
    }) else {
        return Err(LiveNicIrqError::Bar0Window);
    };
    let Some(mut mmio) =
        MmioWindowReader::new(function.bar0, NIC_RING_BAR0_WINDOW, IdentityPhys::new(bar0))
    else {
        return Err(LiveNicIrqError::Bar0Window);
    };

    let Some(tx_ring_phys) = frames.alloc(alloc, 1) else {
        return Err(LiveNicIrqError::Alloc);
    };
    let Some(rx_ring_phys) = frames.alloc(alloc, 1) else {
        return Err(LiveNicIrqError::Alloc);
    };
    let Some(tx_frame_phys) = frames.alloc(alloc, 1) else {
        return Err(LiveNicIrqError::Alloc);
    };
    let Some(rx_frame_phys) = frames.alloc(alloc, 1) else {
        return Err(LiveNicIrqError::Alloc);
    };

    // SAFETY: same active-root reader; each frame is proven identity +
    // writable so its physical DMA base is also a valid VA of the same bytes.
    let Some(tx_ring_win) =
        (unsafe { IdentityWindow::from_kernel_root(&root, tx_ring_phys, PAGE_SIZE, lookup) })
    else {
        return Err(LiveNicIrqError::Frames);
    };
    let Some(rx_ring_win) =
        (unsafe { IdentityWindow::from_kernel_root(&root, rx_ring_phys, PAGE_SIZE, lookup) })
    else {
        return Err(LiveNicIrqError::Frames);
    };
    let Some(tx_frame_win) =
        (unsafe { IdentityWindow::from_kernel_root(&root, tx_frame_phys, PAGE_SIZE, lookup) })
    else {
        return Err(LiveNicIrqError::Frames);
    };
    let Some(rx_frame_win) =
        (unsafe { IdentityWindow::from_kernel_root(&root, rx_frame_phys, PAGE_SIZE, lookup) })
    else {
        return Err(LiveNicIrqError::Frames);
    };

    let tx_spec = NicRingSpec::from_frame(tx_ring_win, tx_ring_phys, PAGE_SIZE)
        .map_err(LiveNicIrqError::Bringup)?;
    let rx_spec = NicRingSpec::from_frame(rx_ring_win, rx_ring_phys, PAGE_SIZE)
        .map_err(LiveNicIrqError::Bringup)?;

    // SAFETY: each window proved the whole page identity-mapped writable RAM
    // the allocator just handed out exclusively, so a page-length slice at
    // VA == PA cannot alias or fault.
    let tx_ring = unsafe {
        core::slice::from_raw_parts_mut(tx_ring_win.base() as *mut u8, PAGE_SIZE as usize)
    };
    // SAFETY: as above for the RX ring.
    let rx_ring = unsafe {
        core::slice::from_raw_parts_mut(rx_ring_win.base() as *mut u8, PAGE_SIZE as usize)
    };
    // SAFETY: as above for the TX frame.
    let tx_frame = unsafe {
        core::slice::from_raw_parts_mut(tx_frame_win.base() as *mut u8, PAGE_SIZE as usize)
    };
    // SAFETY: as above for the RX frame.
    let rx_frame = unsafe {
        core::slice::from_raw_parts_mut(rx_frame_win.base() as *mut u8, PAGE_SIZE as usize)
    };
    if tx_ring.as_ptr() as u64 != tx_ring_win.base()
        || rx_ring.as_ptr() as u64 != rx_ring_win.base()
        || tx_frame.as_ptr() as u64 != tx_frame_win.base()
        || rx_frame.as_ptr() as u64 != rx_frame_win.base()
    {
        return Err(LiveNicIrqError::Frames);
    }
    tx_ring.fill(0);
    rx_ring.fill(0);
    rx_frame.fill(0);
    tx_frame.fill(0xA5);
    tx_frame[..6].copy_from_slice(LOOPBACK_FRAME_DST.as_bytes());
    tx_frame[6] = 0x02;
    tx_frame[12] = 0x08;
    tx_frame[14..14 + NIC_RING_MAGIC.len()].copy_from_slice(NIC_RING_MAGIC);

    // REVIEW #1401 F1: guard exists before prepare (so every later exit path
    // has it in scope), but quiesce is armed only after prepare succeeds.
    let mut guard = LiveNicIrqGuard::new();
    let vector = match unsafe { nic_irq_prepare(line, function.bar0) } {
        Ok(vector) => vector,
        Err(err) => return Err(LiveNicIrqError::Irq(err)),
    };
    guard.arm();
    let mut settle = || {
        wait_pit_ms(NIC_RX_FLUSH_SETTLE_MS);
    };
    let mut clock = || unsafe { read_tsc_fenced() };
    let mut waiter = NicIrqLiveWait;
    let burst = run_loopback_irq_burst(
        &mut mmio,
        tx_spec,
        tx_ring,
        tx_frame_phys,
        NIC_RING_FRAME_LEN,
        rx_spec,
        rx_ring,
        rx_frame_phys,
        rx_frame,
        NIC_RING_RX_BUFFER_LEN,
        NIC_RING_MAGIC,
        NIC_IRQ_FRAMES,
        &mut clock,
        &mut settle,
        NIC_RING_POLLS,
        &mut waiter,
    );
    guard.quiesce();
    let outcome = match burst {
        Ok(outcome) => outcome,
        Err(err) => match reset_device(&mut mmio) {
            Ok(()) => return Err(LiveNicIrqError::Bringup(err)),
            Err(_) => return Err(LiveNicIrqError::ResetFailed),
        },
    };
    if reset_device(&mut mmio).is_err() {
        return Err(LiveNicIrqError::ResetFailed);
    }
    Ok(LiveNicIrq {
        raw,
        line,
        pin,
        vector,
        tx: outcome.tx_ok,
        rx: outcome.rx_ok,
        lost: outcome.lost,
        completions: outcome.irq_completions,
        spurious: outcome.spurious,
        polls: outcome.wait_polls,
    })
}

/// S16 #135: drive [`live_nic_irq`] under a frame tracker and always return
/// the DMA frames afterwards. A `ResetFailed` leaks the frames fail-closed;
/// a successful probe whose frames did not all come back becomes
/// [`LiveNicIrqError::FrameRelease`].
///
/// # Safety
/// Post-EBS only, on the boot thread (see [`live_nic_irq`]).
#[cfg(not(test))]
unsafe fn live_nic_irq_probe(
    info: &BootInfo,
    alloc: &mut FrameAllocator,
) -> (Result<LiveNicIrq, LiveNicIrqError>, NvmeFree) {
    let before = alloc.free_pages();
    let mut frames = ProbeRuns::new();
    let mut result = unsafe { live_nic_irq(info, alloc, &mut frames) };
    if matches!(result, Err(LiveNicIrqError::ResetFailed)) {
        let free = NvmeFree {
            before,
            after: alloc.free_pages(),
            frames: frames.len,
            released: false,
        };
        return (result, free);
    }
    let free = release_probe_frames(alloc, &mut frames, before);
    if result.is_ok() && !free.ok() {
        result = Err(LiveNicIrqError::FrameRelease);
    }
    (result, free)
}

/// S16 #135: emit the live `NIC-IRQ` witness (see [`live_nic_irq`]).
///
/// # Safety
/// Post-EBS only, on the boot thread (see [`live_nic_irq`]).
#[cfg(not(test))]
unsafe fn probe_live_nic_irq<E>(
    info: &BootInfo,
    alloc: &mut FrameAllocator,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    let (result, free) = unsafe { live_nic_irq_probe(info, alloc) };
    write_nic_irq_line(result, free, emit)
}

/// S16 #128 slice2b: fail-closed live wire-probe failure (never panics).
#[cfg(not(test))]
#[derive(Debug, Clone, Copy)]
enum LiveNicWireError {
    Mcfg,
    EcamWindow,
    Discovery(NicDiscoveryError),
    UnexpectedId,
    Bar0Window,
    Alloc,
    Frames,
    Bringup(NicBringupError),
    Preflight(WirePreflightError),
    NoPollStats,
    FrameRelease,
    ResetFailed,
}

#[cfg(not(test))]
impl LiveNicWireError {
    #[must_use]
    const fn token(self) -> &'static str {
        match self {
            Self::Mcfg => "mcfg",
            Self::EcamWindow => "ecam-window",
            Self::Discovery(err) => err.token(),
            Self::UnexpectedId => "unexpected-id",
            Self::Bar0Window => "bar0-window",
            Self::Alloc => "alloc",
            Self::Frames => "frames",
            Self::Bringup(err) => err.token(),
            Self::Preflight(err) => err.token(),
            Self::NoPollStats => "no-poll-stats",
            Self::FrameRelease => "frame-release",
            Self::ResetFailed => "reset-failed",
        }
    }
}

/// S16 #128 slice2b: live wire-loss witness fields.
#[cfg(not(test))]
#[derive(Debug, Clone, Copy)]
struct LiveNicWire {
    attempted: u32,
    tx: u32,
    rx: u32,
    missing: u32,
    errors: u32,
    recovered: bool,
    polls: u32,
    wait_nanos: u64,
    nspp: u64,
    cap_ns: u64,
}

/// Emit `NIC-WIRE ok=<0|1> attempted=<dec> tx=<dec> rx=<dec> missing=<dec>
/// errors=<dec> recovered=<0|1> polls=<dec> ns=<dec> nspp=<dec> capns=<dec>
/// free=<0|1>` (S16 #128 slice2b), or `NIC-WIRE ok=0 reason=<token>`
/// fail-closed. `ok=1` requires the pinned e1000 run: eight attempted and
/// transmitted frames, the exact peer-injected drop set (`missing` ==
/// [`NIC_WIRE_DROP_MASK`]) echoed and recovered around it, no errors, nonzero
/// measured poll/nanosecond stats and `nspp` (no 0/0), a nonzero implied
/// 16M-poll ceiling, and every tracked DMA frame released.
#[cfg(not(test))]
fn write_nic_wire_line<E>(
    result: Result<LiveNicWire, LiveNicWireError>,
    free: NvmeFree,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    match result {
        Ok(wire) => {
            let expected_rx = NIC_WIRE_FRAMES - NIC_WIRE_DROP_MASK.count_ones();
            let ok = wire.attempted == NIC_WIRE_FRAMES
                && wire.tx == NIC_WIRE_FRAMES
                && wire.rx == expected_rx
                && wire.missing == NIC_WIRE_DROP_MASK
                && wire.errors == 0
                && wire.recovered
                && wire.polls > 0
                && wire.wait_nanos > 0
                && wire.nspp > 0
                && wire.cap_ns > 0
                && free.ok();
            write_str(emit, "NIC-WIRE ok=")?;
            write_u64_dec(emit, u64::from(ok))?;
            write_str(emit, " attempted=")?;
            write_u64_dec(emit, u64::from(wire.attempted))?;
            write_str(emit, " tx=")?;
            write_u64_dec(emit, u64::from(wire.tx))?;
            write_str(emit, " rx=")?;
            write_u64_dec(emit, u64::from(wire.rx))?;
            write_str(emit, " missing=")?;
            write_u64_dec(emit, u64::from(wire.missing))?;
            write_str(emit, " errors=")?;
            write_u64_dec(emit, u64::from(wire.errors))?;
            write_str(emit, " recovered=")?;
            write_u64_dec(emit, u64::from(wire.recovered))?;
            write_str(emit, " polls=")?;
            write_u64_dec(emit, u64::from(wire.polls))?;
            write_str(emit, " ns=")?;
            write_u64_dec(emit, wire.wait_nanos)?;
            write_str(emit, " nspp=")?;
            write_u64_dec(emit, wire.nspp)?;
            write_str(emit, " capns=")?;
            write_u64_dec(emit, wire.cap_ns)?;
            write_str(emit, " free=")?;
            write_u64_dec(emit, u64::from(free.ok()))?;
            write_str(emit, "\n")
        }
        Err(err) => {
            write_str(emit, "NIC-WIRE ok=0 reason=")?;
            write_str(emit, err.token())?;
            write_str(emit, "\n")
        }
    }
}

/// S16 #128 slice2b: run the live wire packet-loss probe against the host UDP
/// peer (`tools/qemu/nic-wire.ps1`), NOT PHY loopback.
///
/// Discovery/ECAM/identity mirror [`live_nic_ring`]; the BAR0 window is six
/// pages ([`NIC_WIRE_BAR0_WINDOW`]) because wire mode also programs the
/// receive-address registers `RAL0`/`RAH0`. Before any NIC register write the
/// guest calibrates TSC against a 20 ms PIT window and fails closed with
/// `tsc-uncalibrated` (no probe/RCTL write) when the rate is 0 (REVIEW #1422
/// risk a). The calibrated clock feeds [`run_wire_loss_probe`] in true
/// nanoseconds, so its wall-clock RX budget and the measured `ns`/`nspp` are
/// real time, including the timeout waits for the peer-dropped frames (REVIEW
/// #1422 nit 2). The probe leaves the device reset on lossy runs and the
/// caller performs an explicit [`reset_device`], failing closed on refusal
/// (`reset-failed`). Zero poll/nanosecond stats refuse as `no-poll-stats` so
/// the witness can never report a 0/0 ns/poll.
///
/// # Safety
/// Post-EBS only, on the boot thread; reads live `CR3` and dereferences the
/// firmware page tables through [`phys_to_table_ptr`] (see
/// [`live_mcfg_window`]).
#[cfg(not(test))]
unsafe fn live_nic_wire(
    info: &BootInfo,
    alloc: &mut FrameAllocator,
    frames: &mut ProbeRuns,
) -> Result<LiveNicWire, LiveNicWireError> {
    let window = unsafe { live_mcfg_window(info) }.map_err(|_| LiveNicWireError::Mcfg)?;
    let root = KernelRoot::new(cr3_pml4_base(read_cr3()));
    let lookup = |base| phys_to_table_ptr(info, base);
    // SAFETY: same active-root reader as `live_nic_ring`.
    let Some(ecam_window) = (unsafe {
        IdentityReadWindow::from_kernel_root(&root, window.base, ECAM_BUS_STRIDE, lookup)
    }) else {
        return Err(LiveNicWireError::EcamWindow);
    };
    let ecam = EcamWindowReader::new(window, IdentityReadPhys::new(ecam_window));
    let function = find_nic(&ecam).map_err(LiveNicWireError::Discovery)?;
    if !function.is_e1000() {
        return Err(LiveNicWireError::UnexpectedId);
    }
    // SAFETY: same active-root reader; six pages cover RAL0/RAH0 at 0x5400
    // plus the ring registers.
    let Some(bar0) = (unsafe {
        IdentityWindow::from_kernel_root(&root, function.bar0, NIC_WIRE_BAR0_WINDOW, lookup)
    }) else {
        return Err(LiveNicWireError::Bar0Window);
    };
    let Some(mut mmio) =
        MmioWindowReader::new(function.bar0, NIC_WIRE_BAR0_WINDOW, IdentityPhys::new(bar0))
    else {
        return Err(LiveNicWireError::Bar0Window);
    };

    // Calibrate BEFORE any NIC register write (REVIEW #1422 risk a): a zero
    // rate refuses here, so the uncalibrated path never touches the device.
    let cal_start = unsafe { read_tsc_fenced() };
    wait_pit_ms(NIC_WIRE_CAL_MS);
    let cal_end = unsafe { read_tsc_fenced() };
    let tsc_per_ms = match wire_tsc_preflight(cal_end.saturating_sub(cal_start), NIC_WIRE_CAL_MS) {
        Ok(rate) => rate,
        Err(err) => return Err(LiveNicWireError::Preflight(err)),
    };

    let Some(tx_ring_phys) = frames.alloc(alloc, 1) else {
        return Err(LiveNicWireError::Alloc);
    };
    let Some(rx_ring_phys) = frames.alloc(alloc, 1) else {
        return Err(LiveNicWireError::Alloc);
    };
    let Some(tx_frame_phys) = frames.alloc(alloc, 1) else {
        return Err(LiveNicWireError::Alloc);
    };
    let Some(rx_frame_phys) = frames.alloc(alloc, 1) else {
        return Err(LiveNicWireError::Alloc);
    };

    // SAFETY: same active-root reader; each frame is proven identity +
    // writable so its physical DMA base is also a valid VA of the same bytes.
    let Some(tx_ring_win) =
        (unsafe { IdentityWindow::from_kernel_root(&root, tx_ring_phys, PAGE_SIZE, lookup) })
    else {
        return Err(LiveNicWireError::Frames);
    };
    let Some(rx_ring_win) =
        (unsafe { IdentityWindow::from_kernel_root(&root, rx_ring_phys, PAGE_SIZE, lookup) })
    else {
        return Err(LiveNicWireError::Frames);
    };
    let Some(tx_frame_win) =
        (unsafe { IdentityWindow::from_kernel_root(&root, tx_frame_phys, PAGE_SIZE, lookup) })
    else {
        return Err(LiveNicWireError::Frames);
    };
    let Some(rx_frame_win) =
        (unsafe { IdentityWindow::from_kernel_root(&root, rx_frame_phys, PAGE_SIZE, lookup) })
    else {
        return Err(LiveNicWireError::Frames);
    };

    let tx_spec = NicRingSpec::from_frame(tx_ring_win, tx_ring_phys, PAGE_SIZE)
        .map_err(LiveNicWireError::Bringup)?;
    let rx_spec = NicRingSpec::from_frame(rx_ring_win, rx_ring_phys, PAGE_SIZE)
        .map_err(LiveNicWireError::Bringup)?;

    // SAFETY: each window proved the whole page identity-mapped writable RAM
    // the allocator just handed out exclusively, so a page-length slice at
    // VA == PA cannot alias or fault.
    let tx_ring = unsafe {
        core::slice::from_raw_parts_mut(tx_ring_win.base() as *mut u8, PAGE_SIZE as usize)
    };
    // SAFETY: as above for the RX ring.
    let rx_ring = unsafe {
        core::slice::from_raw_parts_mut(rx_ring_win.base() as *mut u8, PAGE_SIZE as usize)
    };
    // SAFETY: as above for the TX frame.
    let tx_frame = unsafe {
        core::slice::from_raw_parts_mut(tx_frame_win.base() as *mut u8, PAGE_SIZE as usize)
    };
    // SAFETY: as above for the RX frame.
    let rx_frame = unsafe {
        core::slice::from_raw_parts_mut(rx_frame_win.base() as *mut u8, PAGE_SIZE as usize)
    };
    if tx_ring.as_ptr() as u64 != tx_ring_win.base()
        || rx_ring.as_ptr() as u64 != rx_ring_win.base()
        || tx_frame.as_ptr() as u64 != tx_frame_win.base()
        || rx_frame.as_ptr() as u64 != rx_frame_win.base()
    {
        return Err(LiveNicWireError::Frames);
    }
    tx_ring.fill(0);
    rx_ring.fill(0);
    rx_frame.fill(0);
    tx_frame.fill(0xA5);
    tx_frame[..6].copy_from_slice(LOOPBACK_FRAME_DST.as_bytes());
    tx_frame[6..12].copy_from_slice(NIC_WIRE_MAC.as_bytes());
    tx_frame[12] = 0x08;
    tx_frame[14..14 + NIC_WIRE_MAGIC.len()].copy_from_slice(NIC_WIRE_MAGIC);

    let clock_base = unsafe { read_tsc_fenced() };
    let mut clock = || {
        let now = unsafe { read_tsc_fenced() };
        tsc_ticks_to_nanos(now.saturating_sub(clock_base), tsc_per_ms)
    };
    let mut settle = || {
        wait_pit_ms(NIC_RX_FLUSH_SETTLE_MS);
    };
    let outcome = match run_wire_loss_probe(
        &mut mmio,
        NIC_WIRE_MAC,
        tx_spec,
        tx_ring,
        tx_frame_phys,
        tx_frame,
        NIC_RING_FRAME_LEN,
        rx_spec,
        rx_ring,
        rx_frame_phys,
        &*rx_frame,
        NIC_RING_RX_BUFFER_LEN,
        NIC_WIRE_MAGIC,
        NIC_WIRE_FRAMES,
        &mut clock,
        &mut settle,
        NIC_RING_POLLS,
    ) {
        Ok(outcome) => outcome,
        Err(err) => match reset_device(&mut mmio) {
            Ok(()) => return Err(LiveNicWireError::Bringup(err)),
            Err(_) => return Err(LiveNicWireError::ResetFailed),
        },
    };
    if reset_device(&mut mmio).is_err() {
        return Err(LiveNicWireError::ResetFailed);
    }
    if outcome.rx_polls == 0 || outcome.rx_wait_nanos == 0 {
        return Err(LiveNicWireError::NoPollStats);
    }
    let nspp = outcome.rx_wait_nanos / u64::from(outcome.rx_polls);
    let cap_ns = u64::from(NIC_WIRE_RX_HARD_POLLS).saturating_mul(nspp);
    if nspp == 0 || cap_ns == 0 {
        return Err(LiveNicWireError::NoPollStats);
    }
    Ok(LiveNicWire {
        attempted: outcome.attempted,
        tx: outcome.tx_ok,
        rx: outcome.rx_ok,
        missing: outcome.missing_mask,
        errors: outcome.errors,
        recovered: outcome.recovered,
        polls: outcome.rx_polls,
        wait_nanos: outcome.rx_wait_nanos,
        nspp,
        cap_ns,
    })
}

/// S16 #128 slice2b: drive [`live_nic_wire`] under a frame tracker and always
/// return the DMA frames afterwards. A `ResetFailed` leaks the frames
/// fail-closed; a successful probe whose frames did not all come back becomes
/// [`LiveNicWireError::FrameRelease`].
///
/// # Safety
/// Post-EBS only, on the boot thread (see [`live_nic_wire`]).
#[cfg(not(test))]
unsafe fn live_nic_wire_probe(
    info: &BootInfo,
    alloc: &mut FrameAllocator,
) -> (Result<LiveNicWire, LiveNicWireError>, NvmeFree) {
    let before = alloc.free_pages();
    let mut frames = ProbeRuns::new();
    let mut result = unsafe { live_nic_wire(info, alloc, &mut frames) };
    if matches!(result, Err(LiveNicWireError::ResetFailed)) {
        let free = NvmeFree {
            before,
            after: alloc.free_pages(),
            frames: frames.len,
            released: false,
        };
        return (result, free);
    }
    let free = release_probe_frames(alloc, &mut frames, before);
    if result.is_ok() && !free.ok() {
        result = Err(LiveNicWireError::FrameRelease);
    }
    (result, free)
}

/// S16 #128 slice2b: emit the live `NIC-WIRE` witness (see
/// [`live_nic_wire`]).
///
/// # Safety
/// Post-EBS only, on the boot thread (see [`live_nic_wire`]).
#[cfg(not(test))]
unsafe fn probe_live_nic_wire<E>(
    info: &BootInfo,
    alloc: &mut FrameAllocator,
    emit: &mut impl FnMut(u8) -> Result<(), E>,
) -> Result<(), E> {
    let (result, free) = unsafe { live_nic_wire_probe(info, alloc) };
    write_nic_wire_line(result, free, emit)
}

/// UEFI entry point: marker, memory-map + framebuffer fill, summary,
/// `ExitBootServices`, kernel handoff + CPU bring-up, park.
///
/// The firmware passes `(image_handle, system_table)` per the UEFI spec;
/// the handle feeds `ExitBootServices`, the table feeds `GetMemoryMap`,
/// GOP `LocateProtocol`, and the EBS slot load.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
#[no_mangle]
pub extern "efiapi" fn efi_main(image_handle: *const (), system_table: *const u8) -> usize {
    // SAFETY: single-threaded boot environment, COM1 is ours exclusively;
    // init-then-write order upheld by construction here. Sinks are
    // infallible, so `unwrap` cannot panic.
    unsafe {
        uart_init();
        write_marker::<Infallible>(|b| {
            com1_write_byte(b);
            Ok(())
        })
        .unwrap();
        let mut info = BootInfo::new();
        // Agent-b #51 key-stability invariant: GOP LocateProtocol may
        // allocate internally, so it runs BEFORE fill_boot_info — once the
        // final GetMemoryMap succeeds, nothing allocates until EBS (the
        // lines below are pure port I/O; the dance's AllocatePool calls
        // precede its final successful get_map). Print order below stays
        // summary/MEMMAP/GOP so the e2e asserts are untouched.
        let (gop_ok, gop_status) = fill_framebuffer(system_table, &mut info);
        let (ok, status, pushed, total, map_key, map_size, desc_size) =
            fill_boot_info(system_table, &mut info);
        // #76 live half step (a): prove the ACPI RSDP physical address reaches
        // the kernel handoff. Pure pointer reads; no allocation, so the
        // `GetMemoryMap` key above stays valid for `ExitBootServices`.
        let (rsdp_ok, rsdp_phys, rsdp_rev) = fill_rsdp(system_table, &mut info);
        let mut emit = com1_emit;
        write_boot_summary::<Infallible>(&info, &mut emit).unwrap();
        write_memmap_line::<Infallible>(ok, status, pushed, total, map_size, desc_size, &mut emit)
            .unwrap();
        write_gop_line(gop_ok, gop_status);
        write_rsdp_line(rsdp_ok, rsdp_phys, rsdp_rev);
        // S02 slice 2: leave the firmware world. After a successful EBS no
        // boot-service call is legal — kernel_entry + GDT/IDT/`#DE` run on
        // bare CPU + our COM1 only (agent-b #38 caveat: KERNEL ok=1 must be
        // post-EBS to honestly claim the S01 end goal).
        let (ebs_ok, ebs_status) = exit_boot_services(image_handle, system_table, map_key);
        write_ebs_line(ebs_ok, ebs_status);
        if ebs_ok {
            // REVIEW #287 risk 3: the post-EBS `cli in effect` contract was
            // doc-only (zero `cli` in the tree). Mask interrupts here, once,
            // before any post-EBS probe — the thread swap, paging audits,
            // and GDT/IDT bring-up below all run with IRQs masked.
            // Agent-b REVIEW #289 nit: `cli` clears IF so `preserves_flags`
            // is false — `options(nomem, nostack)` only.
            core::arch::asm!("cli", options(nomem, nostack));
            // S09 #31c/#35: dedicated live-NMI fail-loud mode. Compiled only
            // into the `nmi-inject` feature build; on a green preflight it
            // arms the all-non-present scratch IDT, self-IPIs an NMI, and
            // triple-faults (QEMU exits under -no-reboot). Never returns, so
            // the normal probes below do not run in this mode.
            #[cfg(all(not(test), feature = "nmi-inject"))]
            nmi_inject_probe(&info);
            kernel_entry::<Infallible>(&info, &mut emit).unwrap();
            // S11 #57: write the CPL3 `int 0x80` probe program into the
            // `USER_CODE` BSS page while the firmware identity mapping is
            // still writable. This MUST precede the U-map/split install below
            // (D14: the split rewrites the leaf read-only), so the program
            // bytes are present before the `iretq` can execute the page. A
            // failed write fails the `UCODE` gate closed below instead of
            // mapping a page of zeros.
            // S11 slice3t: bind the kernel current process the probe's
            // `GetPid` handshake derives from. Done before the `iretq`, and
            // only once, so no user value can name the pid. A refused bind
            // fails the UCODE gate closed below (stage 5).
            let syscall_probe_bound = baseos_kernel::bind_syscall_probe_process(SYSCALL_PROBE_PID);
            // S11 slice3v: receiver + seeded mailbox + user-send payload. The
            // receiver is created before the copy calls exist; the message is
            // queued from a kernel-internal pid so `Recv` has something to
            // copy out. The send buffer lives in the (still writable) user
            // stack page and is written before the leaf is remapped read-only.
            let syscall_ipc_bound =
                baseos_kernel::bind_syscall_probe_receiver(SYSCALL_RECEIVER_PID)
                    && baseos_kernel::seed_syscall_probe_mailbox(
                        SYSCALL_RECEIVER_PID,
                        SYSCALL_PROBE_PID,
                        b"pong!",
                    );
            let send_bytes = baseos_kernel::syscall::PROBE_SEND_PAYLOAD;
            // S11 slice3v (REVIEW #1016): the split below remaps
            // `user_stack_base()` to fresh allocator frames, so the payload
            // must NOT be written through the pre-split identity VA. Stage it
            // in the top stack page (the frame the CPL3 `iretq` RSP lands in)
            // and write it through the LIVE translation after the split.
            let send_buf = user_stack_base() + USER_STACK_PAGES as u64 * PAGE_SIZE - 64;
            let recv_buf = send_buf + 8;
            let user_program_written = install_user_code_program(
                user_supervisor_fetch_target(),
                SYSCALL_RECEIVER_PID as u32,
                send_buf,
                send_bytes.len() as u32,
                recv_buf,
                8,
            );
            // S03 #5: post-EBS, COM1-only frame-allocator stress proof
            // (`FRAMEALLOC ok=1` hard-required by boot-uefi.ps1) before
            // the GDT/IDT/#DE bring-up parks the guest.
            baseos_kernel::frame_alloc::frame_alloc_stress::<Infallible>(&info, &mut emit).unwrap();
            // S04 slice 13: post-EBS live-paging proof — read CR3, walk the
            // framebuffer (or low RAM) through the identity map, emit the
            // PAGING line (hard-required by boot-uefi.ps1) before bring-up.
            let (paging_ok, paging_cr3, paging_phys) = probe_paging(&info);
            write_paging_line::<Infallible>(paging_ok, paging_cr3, paging_phys, &mut emit).unwrap();
            // S04 slice 14: synthetic permission-fault matrix (kernel/user,
            // guard, NX, canonical) — deterministic post-EBS proof with a
            // hard-required PERM line before bring-up.
            let (perm_ok, perm_passed, perm_total) = perm_selftest();
            write_perm_line::<Infallible>(perm_ok, perm_passed, perm_total, &mut emit).unwrap();
            // S04 slice 24: synthetic guard-page contract (adjacent mapped
            // pages pass, every guard touch faults Guard) — deterministic
            // post-EBS proof with a hard-required GUARD line before bring-up.
            let (guard_ok, guard_passed, guard_total) = guard_selftest();
            write_guard_line::<Infallible>(guard_ok, guard_passed, guard_total, &mut emit).unwrap();
            // S09 slice1: U/S-isolation pin (kernel U/S=0 vs user U/S=1,
            // contained UserViolation + invalid-range containment) — synthetic
            // post-EBS proof with a hard-required USER line before bring-up.
            // No CPL3 entry yet (deferred per REVIEW #620); kill-vs-return is
            // fail-closed Err containment, never a kernel panic.
            let (user_ok, user_passed, user_total) = user_isolation_selftest();
            write_user_line::<Infallible>(user_ok, user_passed, user_total, &mut emit).unwrap();
            // S09 slice2bb (#30 wiring): install the live 4-page U-map
            // (alloc-4 + bound store+flush through the live PT), then re-walk
            // and emit the bound USTACK line via the sole COM1 site.
            // #37 re-enabled the live PD-split swap behind the CR0.WP window,
            // so the re-walk now resolves (`ok=1 valid`); any install/store
            // refusal still leaves the re-walk refusing (`ok=0`) fail-closed,
            // and ps1 hard-requires `ok=1 label=valid`.
            // Slice2bd: emit the UMAP diag first so serial pinpoints the stage.
            // Slice2be: rsn splits stage 2 (PS-leaf vs bounds-gate).
            // Slice2bf: pd carries the raw PD PTE (PS vs PRESENT split).
            // Slice2bl: PTDUMP carries the read-only live-PTE probe of the
            // exact frame the quarantined split would fill (REVIEW #749).
            // S09 #42 slice3c (board #45): ONE allocator for every post-EBS
            // phase that retains frames. Re-deriving per phase (the old
            // wiring) let `FrameAllocator::from_boot_info` treat live stack,
            // root-chain, and split-PT frames as free again — the try-store
            // phase then received the live PML4 (loaded as CR3) and wrote a
            // probe pattern into it. The allocator lives here on the boot
            // thread and is threaded by `&mut` so a handed-out frame can
            // never be re-issued while live.
            let mut alloc = FrameAllocator::from_boot_info(&info);
            let (umap_ok, umap_stage, umap_rsn, umap_nxe, umap_base, umap_pt, umap_pd, umap_dump) =
                install_user_stack_mapping_diag(&info, &mut alloc);
            // S11 REVIEW #988 finding 1: record the 2 MiB leaf's own U/S bit
            // so the gate pins OVMF's state. The split fill drops inherited
            // USER, so this is audit-only — the 5-page user scope holds
            // whether this reads 0 or 1.
            let umap_usplit = umap_pd != STRUCTURAL_FAIL as u64
                && (umap_pd & baseos_kernel::page_table::PageFlags::USER.bits()) != 0;
            let _ = write_umap_line::<Infallible>(
                umap_ok,
                umap_stage,
                umap_rsn,
                umap_nxe,
                umap_base,
                umap_pt,
                umap_pd,
                umap_usplit,
                &mut emit,
            );
            let _ = write_ptdump_line::<Infallible>(umap_dump, &mut emit);
            // S11 #57: map the executable USER_CODE page beside the stack in
            // the same split leaf through the sole combined resolver. Gated on
            // the stack split/owned-root proof so a failed UMAP never maps
            // code into a leaf that was not established. Fail-closed: a
            // refusal prints `UCODE ok=0 stage=<n>` and maps nothing.
            // S11 slice3v: the U-map install above loaded the kernel-owned
            // root, so record that live root as the probe process's address
            // space. `current_address_space` then opens the real copy backend
            // for `Send`/`Recv` instead of refusing with AddressSpaceMissing.
            let syscall_space_bound =
                baseos_kernel::bind_syscall_probe_address_space(cr3_pml4_base(read_cr3()));
            // S11 slice3v (REVIEW #1015/#1016): stage the `Send` payload through
            // the *live* leaf the split just installed, then read it back
            // through the same physical frame geometry. Writing the pre-split
            // identity VA would land in a frame the user mapping no longer
            // sees, and a length-only syscall result would not notice.
            let send_payload_ok = if umap_ok {
                let live_cr3 = cr3_pml4_base(read_cr3());
                match walk_full(live_cr3, send_buf, |base| phys_to_table_ptr(&info, base)) {
                    Ok(phys) => {
                        // SAFETY: post-EBS boot thread, `cli` in effect; `phys`
                        // resolved from the live caller root by the same walk
                        // the copy backend uses, so it is present RAM.
                        core::ptr::copy_nonoverlapping(
                            send_bytes.as_ptr(),
                            phys as *mut u8,
                            send_bytes.len(),
                        );
                        let mut check = [0u8; 5];
                        // SAFETY: same live identity frame, just written above.
                        core::ptr::copy_nonoverlapping(
                            phys as *const u8,
                            check.as_mut_ptr(),
                            check.len(),
                        );
                        check == *send_bytes
                    }
                    Err(_) => false,
                }
            } else {
                false
            };
            let (ucode_ok, ucode_stage_n, ucode_pte) = if !syscall_probe_bound {
                (false, UCODE_STAGE_SYSCALL_BIND, STRUCTURAL_FAIL as u64)
            } else if !syscall_ipc_bound {
                (false, UCODE_STAGE_IPC_BIND, STRUCTURAL_FAIL as u64)
            } else if !user_program_written {
                (false, UCODE_STAGE_PROGRAM_WRITE, STRUCTURAL_FAIL as u64)
            } else if !syscall_space_bound {
                (false, UCODE_STAGE_ADDRESS_SPACE, STRUCTURAL_FAIL as u64)
            } else if !send_payload_ok {
                (false, UCODE_STAGE_SEND_PAYLOAD, STRUCTURAL_FAIL as u64)
            } else if umap_ok {
                install_user_code_mapping(&info)
            } else {
                (false, 0, STRUCTURAL_FAIL as u64)
            };
            let _ = write_ucode_line::<Infallible>(
                ucode_ok,
                ucode_stage_n,
                user_code_base(),
                user_stack_base(),
                ucode_pte,
                &mut emit,
            );
            // S09 slice2bo (#30, REVIEW #757): bounded #PF-catch try-store
            // right after PTDUMP — low-RAM expect-success vs high-RAM
            // expect-fault on the same boot; reporting-only, e2e ungated.
            // S09 slice2bp (#30, REVIEW #757 step 2): ALLOCOR ties the
            // PTDUMP probe frame to the BootInfo map on the same boot;
            // reporting-only, e2e ungated.
            let ts = try_store_probe(&info, &mut alloc);
            let _ = write_trystore_line::<Infallible>(ts, &mut emit);
            // S09 slice2by (#30, REVIEW #781 live proof) + slice2bz (#30,
            // REVIEW #782 finding 1): the NMI/MCE + SIDT values come from
            // INSIDE the `lidt` window (live IDTR base read, SIDT-verified),
            // carried in `ts` — never a post-restore static read, so a
            // post-use zeroing or IDTR/memory skew fails `ok=0`, not a
            // false pass. `ok = idtr && !nmi && !mce` via `nmi_ok()`.
            let _ = write_trystore_nmi_line::<Infallible>(
                ts.nmi_ok(),
                ts.nmi_present,
                ts.mce_present,
                ts.idtr_ok,
                &mut emit,
            );
            let ao = alloc_order_snapshot(&info, &alloc, umap_pt, umap_base);
            let _ = write_allocor_line::<Infallible>(ao, &mut emit);
            // S10 slices 2-3 (board #49/#50): live process spawn/start/own-
            // address-space/terminate over frames from the SAME threaded
            // allocator, with survivor isolation + allocator-routed cleanup
            // (frames and page-table roots) — emits `PROC ok=1` when the
            // cleanup semantics hold on the guest, `ok=0` fail-closed.
            let _ = probe_process_lifecycle::<Infallible>(&mut alloc, &mut emit);
            // S10 slice4 (board #51): bounded IPC between the two live
            // processes — bytes only through the kernel-owned mailbox, never a
            // shared frame — plus fail-closed full/self/unknown/terminated
            // refusals. Emits `IPC ok=1` after PROC.
            let _ = probe_ipc::<Infallible>(&mut alloc, &mut emit);
            // S12 slice2 (board #72): guest-visible block device proof —
            // whole-block write/read-back, MAX_REQUESTS fill + QueueFull
            // refusal + FIFO drain, then a rdtsc-timed bench_reads pass.
            // Emits `BLOCK` + `BLOCK-LAT`; any refused step prints ok=0.
            #[cfg(not(test))]
            {
                let _ = probe_block_device::<Infallible>(&mut emit);
                // S13 slice1 (board #75): host-first NVMe discovery over the
                // fake ECAM/register/identify shims. Emits `NVME ok=1` only
                // when enumeration, register reads, and identify parsing all
                // hold; any fail-closed error prints `NVME ok=0`.
                let _ = probe_nvme_discovery::<Infallible>(&mut emit);
                // S13 #76(b): the kernel consumes the ACPI RSDP from BootInfo
                // and walks RSDP -> XSDT/RSDT -> MCFG over the identity dword
                // backend. Emits `MCFG ok=1 base=... seg=0 bus=...`; any
                // absent/unreadable table prints `MCFG ok=0 reason=<token>`
                // fail-closed (see `AcpiError::reason_token`).
                let _ = probe_acpi_mcfg::<Infallible>(&info, &mut emit);
                // S13 #76(c)/#87: live ECAM window + host-bridge probe + BAR0
                // map over the MCFG window above, then the real admin bring-up:
                // allocate/zero ASQ+ACQ+Identify frames from the threaded
                // allocator, disable -> program queues -> enable, and one
                // Identify Controller command. Emits `NVME-HW ok=1
                // stage=identify bdf=.. vid=.. mqes=.. sn=..` only when the
                // device DMA'd a parsed payload; every refusal names its class.
                let _ = probe_live_nvme::<Infallible>(&info, &mut alloc, &mut emit);
                // S16 slice3b: locate the live e1000 over the same MCFG ECAM
                // window, pin its vendor/device identity, and read one status
                // dword through an identity-proven BAR0 window. Emits
                // `NIC-HW ok=1 ... vid=0x8086 did=0x100e ...`; every refusal
                // names its fail-closed class.
                let _ = probe_live_nic::<Infallible>(&info, &mut emit);
                // S16 #128 slice2b: live wire packet-loss probe against the
                // host UDP peer (no PHY loopback). MUST run BEFORE the loopback
                // probes below: QEMU's 82540EM keeps BMCR.LOOPBACK set across
                // CTRL.RST, so later loopback probes would turn this into an
                // internal echo (missing=0, fail-closed on the gate) rather
                // than external wire evidence. Calibrates TSC over a 20 ms PIT
                // window, fails closed before any NIC register write on a zero
                // rate, runs eight frames with the peer dropping seqs {2,5},
                // and reports measured polls/ns/ns-per-poll plus the implied
                // 16M-poll cap. Emits `NIC-WIRE ok=1 ... free=1` only when the
                // exact drop mask echoed and recovered and every DMA frame came
                // back; any refusal prints `ok=0 reason=<token>`.
                let _ = probe_live_nic_wire::<Infallible>(&info, &mut alloc, &mut emit);
                // S16 slice5m: allocate TX/RX rings + frames from the same
                // threaded allocator, mint ring specs from per-frame identity
                // windows, settle the RCTL flush timer on the PIT, and run
                // one broadcast PHY-loopback pair. Emits `NIC-RING ok=1
                // tx=1 rx=1 ... frames=4 free=1` only when both descriptors
                // complete, the RX magic lands at offset 14, and every frame
                // is returned (the device is reset first).
                let _ = probe_live_nic_ring::<Infallible>(&info, &mut alloc, &mut emit);
                // S16 #135: live interrupt-driven NIC service. Reads the raw
                // PCI 0x3C line/pin, wires the e1000's routed PIC vector to its
                // IDT stub, unmasks the line, runs eight IRQ-driven loopback
                // frames, then masks IMC/ICR and restores the IRQ0-only PIC
                // baseline under the structural cli+quiesce guard. Emits
                // `NIC-IRQ ok=1 raw=.. line=.. pin=.. vec=.. tx=8 rx=8 ...`.
                let _ = probe_live_nic_irq::<Infallible>(&info, &mut alloc, &mut emit);
            }
            let ustack_outcome = probe_ustack(&info);
            write_ustack_report(ustack_outcome);
            // S04 slice 15: live leaf USER/NX audit of the PAGING probe
            // address — reporting-only baseline before any enforcement.
            // S04 slice 20 (REVIEW #147 risk 1): second probe of low-RAM
            // 0x1000 on its own PERMAUDIT2 line, so one unmapped/odd leaf
            // cannot hide behind the FB probe.
            let (audit_ok, audit_phys, audit_user, audit_nx, audit_w) = probe_live_flags(&info);
            write_permaudit_line::<Infallible>(
                audit_ok, audit_phys, audit_user, audit_nx, audit_w, &mut emit,
            )
            .unwrap();
            let (audit2_ok, audit2_phys, audit2_user, audit2_nx, audit2_w) =
                probe_live_flags_for(&info, 0x1000);
            write_permaudit2_line::<Infallible>(
                audit2_ok,
                audit2_phys,
                audit2_user,
                audit2_nx,
                audit2_w,
                &mut emit,
            )
            .unwrap();
            // S04 slice 34 (#139 note 1): live reserved/MBZ audit over the
            // same two probes via the raw-leaf walker with the live
            // EFER.NXE pin — fail-closed since slice 36 (viol > 0 => ok=0).
            let (
                rmbz_ok,
                rmbz_nxen,
                rmbz_walks_ok,
                rmbz_walks_total,
                rmbz_viol,
                rmbz_mpa,
                rmbz_pke,
                rmbz_class,
            ) = probe_rmbz(&info);
            write_rmbz_line::<Infallible>(
                rmbz_ok,
                rmbz_nxen,
                rmbz_walks_ok,
                rmbz_walks_total,
                rmbz_viol,
                rmbz_mpa,
                rmbz_pke,
                rmbz_class,
                &mut emit,
            )
            .unwrap();
            // S06 slice 7: live-RSP probe — swap to a thread stack, run
            // `thread_b_entry` there (THREAD-RUN line), restore, report
            // THREAD ok=1. Faults loudly (missing lines) on a bad RSP.
            let _ = probe_thread_swap::<Infallible>(&mut emit);
            // S06 slice 9: callee-saved stress — 16 clobber swaps on the
            // same target stack, THREAD-CS ok=1 iter=16 (fail-loud).
            let _ = probe_thread_callee_saved::<Infallible>(&mut emit);
            // S06 slice 12: two-way save-slot probe — THREAD-SAVE ok=1
            // (fail-loud on missing/zero/misaligned save).
            let _ = probe_thread_save::<Infallible>(&mut emit);
            // S06 slice 13: full A->B->A ping-pong — THREAD-PONG ok=1
            // (fail-loud on missing RUN line or zero/misaligned slot A/B).
            let _ = probe_thread_pingpong::<Infallible>(&mut emit);
            // S06 slice18: minimal scheduler-driven switch — SCHED-SWITCH
            // ok=1 from=1 to=2 (fail-loud on dispatch/triple mismatch).
            let _ = probe_sched_switch::<Infallible>(&mut emit);
            // S07 slice54 (#21 R3 reduce half): terminal reduce of the one
            // static switch sample + SWITCH-LAT line. Best-effort report:
            // an empty buffer emits ok=0 without failing the boot.
            // Slice55 threads the same-boot floor/last-raw context (0/0 when
            // the probe never ran) so min=0 can be checked as floor-limited.
            let floor = *core::ptr::addr_of!(SWITCH_LAST_FLOOR);
            let last_raw = *core::ptr::addr_of!(SWITCH_LAST_RAW);
            let _ = report_switch_latencies::<Infallible>(
                &mut *core::ptr::addr_of_mut!(SWITCH_LATENCIES),
                floor,
                last_raw,
                &mut emit,
            );
            // S06 slice22 R2: forced-refusal demo first — emits
            // `THREAD-JUMP ok=0 id=0` through the refusal funnel on a corrupt
            // triple, then falls through (PF/EXC still fire downstream).
            // R3 (REVIEW #368): a regressed gate emits
            // `THREAD-JUMP-REFUSAL-FAIL` with Ok(true) instead of ok=0 —
            // skip the live jump so the `ok=1` line goes missing too and
            // e2e fails on two missing lines plus the FAIL marker, never
            // on a silent same-shape pass.
            let demo_gate_failed =
                probe_thread_jump_refusal_demo::<Infallible>(&mut emit).unwrap_or(true);
            // S06 slice27b: guest join/exit proof — SCHED-EXIT ok=1
            // exited=2 resumed=3 + SCHED-JOIN ok=1 joined=2 (live join/
            // exit_current primitives; host pins the same shapes).
            let _ = probe_sched_join_exit::<Infallible>(&mut emit);
            // S07 slice 1: scheduler CPU accounting — SCHED-STAT ok=1
            // total=3 r1=1 r2=1 r3=1 (fail-loud on short round).
            let _ = probe_sched_stat::<Infallible>(&mut emit);
            // S07 slice 2: equal-quantum fairness sweep — SCHED-FAIR ok=1
            // total=30 r1=10 r2=10 r3=10 spread=0 (fail-loud on short/skew).
            let _ = probe_sched_fair::<Infallible>(&mut emit);
            // S07 slice 3: dispatch-order trace — SCHED-TRACE ok=1 n=3
            // t0=2 t1=3 t2=1 (fail-loud on short/reordered round).
            let _ = probe_sched_trace::<Infallible>(&mut emit);
            // S07 slice 4: exit-path trace — SCHED-TRACE-X ok=1 n=2
            // t0=2 t1=3 (fail-loud when the exit resume is unrecorded).
            let _ = probe_sched_trace_exit::<Infallible>(&mut emit);
            // S07 slice 5: logical quantum tick — SCHED-TICK ok=1 q=4
            // used=4 expired=1 next=3 (fail-loud on short count/expiry).
            let _ = probe_sched_tick::<Infallible>(&mut emit);
            // S06 slice26b: live 1->2->3->1 multi-hop `jmp` chain — hop 2
            // emits the legacy THREAD-JUMP-RUN + THREAD-JUMP ok=1 id=2
            // shapes (leg 1->2 IS the retired slice22 probe, same
            // triple+gate), then hop=2/3/1 + CHAIN ok=1 chain=1231, then
            // hop 1 chains to bring-up (PF/EXC) there and never returns.
            // On refusal the probe emits CHAIN ok=0 chain=0000 and
            // returns, falling through to the legacy bring-up (failure
            // evidence, never silent).
            if !demo_gate_failed {
                let _ = probe_thread_jump_chain::<Infallible>(&mut emit);
            }
            baseos_kernel::bring_up_cpu_and_prove_exception();
        }
        // EBS failed: still own boot services — park fail-loud (e2e sees
        // EBS ok=0 / missing KERNEL+EXC lines and exits non-zero).
        loop {
            asm!("hlt", options(nomem, nostack, preserves_flags));
        }
    }
}

/// Park the CPU on panic: a panicking boot guest must not return into
/// firmware with a bogus status, so halt forever (the boot script kills
/// QEMU after its smoke window).
///
/// Compiled out for host `cargo test` builds, where the test harness links
/// `std` (which owns the panic handler); the guest handler only exists in
/// the real `no_std` UEFI binary.
#[cfg(not(test))]
#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    // S16 #135 (REVIEW #1401 F1): a panic inside the armed NIC IRQ window must
    // not leave the device/PIC live; quiesce exactly once before parking.
    // SAFETY: panic context on the boot CPU; the latch makes it a no-op when
    // the window was never armed.
    unsafe { quiesce_nic_irq_window() };
    loop {
        // SAFETY: `hlt` is a pure CPU wait; no memory or device is touched.
        unsafe {
            asm!("hlt", options(nomem, nostack, preserves_flags));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::nmi::*;
    use super::*;

    #[test]
    fn switch_latency_buffer_is_separate_from_all_thread_stacks() {
        assert!(switch_latency_storage_disjoint());
        // S07 slice56 (REVIEW #550 R1): the floor/last-raw context statics are
        // covered by the helper above; pin them individually too so a future
        // helper edit cannot silently drop them.
        let stacks = [
            core::ptr::addr_of!(THREAD_STACK_A) as usize,
            core::ptr::addr_of!(THREAD_STACK_B) as usize,
            core::ptr::addr_of!(THREAD_STACK_C) as usize,
        ];
        let stack_size = core::mem::size_of::<AlignedStack>();
        assert!(storage_disjoint(
            core::ptr::addr_of!(SWITCH_LAST_FLOOR) as usize,
            core::mem::size_of::<u64>(),
            &stacks,
            stack_size
        ));
        assert!(storage_disjoint(
            core::ptr::addr_of!(SWITCH_LAST_RAW) as usize,
            core::mem::size_of::<u64>(),
            &stacks,
            stack_size
        ));
        assert!(storage_disjoint(
            0x3000,
            0x1000,
            &[0x1000, 0x5000, 0x7000],
            0x1000
        ));
        // REVIEW #542 gap 1: full containment either way is overlap.
        assert!(!storage_disjoint(
            0x1000,
            0x5000,
            &[0x2000, 0x9000, 0xB000],
            0x1000
        ));
        assert!(!storage_disjoint(
            0x2000,
            0x1000,
            &[0x1000, 0x9000, 0xB000],
            0x5000
        ));
        assert!(!storage_disjoint(
            0x3000,
            0x1000,
            &[0x1000, 0x3fff, 0x7000],
            0x1000
        ));
        assert!(!storage_disjoint(
            usize::MAX,
            2,
            &[0x1000, 0x5000, 0x7000],
            0x1000
        ));
        assert!(!storage_disjoint(
            0x3000,
            0x1000,
            &[0x1000, usize::MAX, 0x7000],
            0x1000
        ));
    }

    unsafe extern "efiapi" fn dummy_get_map(
        _a: *mut usize,
        _b: *mut u8,
        _c: *mut usize,
        _d: *mut usize,
        _e: *mut u32,
    ) -> usize {
        0
    }

    unsafe extern "efiapi" fn dummy_locate(
        _a: *const u8,
        _b: *const u8,
        _c: *mut *mut u8,
    ) -> usize {
        0
    }

    unsafe extern "efiapi" fn dummy_ebs(_a: *const (), _b: usize) -> usize {
        0
    }

    fn fake_table(sig: u64, boot_services: *const u8) -> Vec<u8> {
        let mut st = vec![0u8; 112];
        st[0..8].copy_from_slice(&sig.to_le_bytes());
        st[SYSTEM_TABLE_BOOT_SERVICES_OFF..SYSTEM_TABLE_BOOT_SERVICES_OFF + 8]
            .copy_from_slice(&(boot_services as usize).to_le_bytes());
        st
    }

    /// Boot-services stand with one populated slot (rest zero); sized to
    /// cover `LocateProtocol` at +320.
    fn fake_bs_with_slot(off: usize, f: *const ()) -> Vec<u8> {
        let mut bs = vec![0u8; off + 8];
        bs[off..off + 8].copy_from_slice(&(f as usize).to_le_bytes());
        bs
    }

    #[test]
    fn system_table_signature_gates_get_memory_map() {
        // Review #29 risk 3: stale/non-UEFI pointer must fail closed.
        let bs = fake_bs_with_slot(BOOT_SERVICES_GET_MEMORY_MAP_OFF, dummy_get_map as *const ());
        // Null table -> None.
        assert!(unsafe { load_get_memory_map(core::ptr::null()) }.is_none());
        // Bad signature with otherwise-valid links -> None.
        let bad = fake_table(0xDEAD_BEEF_DEAD_BEEF, bs.as_ptr());
        assert!(unsafe { load_get_memory_map(bad.as_ptr()) }.is_none());
        // Good signature but null BootServices -> None.
        let null_bs = fake_table(SYSTEM_TABLE_SIGNATURE, core::ptr::null());
        assert!(unsafe { load_get_memory_map(null_bs.as_ptr()) }.is_none());
        // Good signature + valid links -> Some.
        let good = fake_table(SYSTEM_TABLE_SIGNATURE, bs.as_ptr());
        assert!(unsafe { load_get_memory_map(good.as_ptr()) }.is_some());
        // Good signature + null GetMemoryMap slot -> None.
        let bs_empty = [0u8; BOOT_SERVICES_GET_MEMORY_MAP_OFF + 8];
        let no_slot = fake_table(SYSTEM_TABLE_SIGNATURE, bs_empty.as_ptr());
        assert!(unsafe { load_get_memory_map(no_slot.as_ptr()) }.is_none());
    }

    #[test]
    fn system_table_signature_gates_locate_protocol() {
        // GOP slice: LocateProtocol reuses the review #29 risk-3 gate.
        let bs = fake_bs_with_slot(BOOT_SERVICES_LOCATE_PROTOCOL_OFF, dummy_locate as *const ());
        assert!(unsafe { load_locate_protocol(core::ptr::null()) }.is_none());
        let bad = fake_table(0xDEAD_BEEF_DEAD_BEEF, bs.as_ptr());
        assert!(unsafe { load_locate_protocol(bad.as_ptr()) }.is_none());
        let null_bs = fake_table(SYSTEM_TABLE_SIGNATURE, core::ptr::null());
        assert!(unsafe { load_locate_protocol(null_bs.as_ptr()) }.is_none());
        let good = fake_table(SYSTEM_TABLE_SIGNATURE, bs.as_ptr());
        assert!(unsafe { load_locate_protocol(good.as_ptr()) }.is_some());
        let bs_empty = [0u8; BOOT_SERVICES_LOCATE_PROTOCOL_OFF + 8];
        let no_slot = fake_table(SYSTEM_TABLE_SIGNATURE, bs_empty.as_ptr());
        assert!(unsafe { load_locate_protocol(no_slot.as_ptr()) }.is_none());
    }

    #[test]
    fn system_table_signature_gates_exit_boot_services() {
        // S02 slice 2: EBS reuses the review #29 risk-3 fail-closed gate.
        let bs = fake_bs_with_slot(BOOT_SERVICES_EXIT_BOOT_SERVICES_OFF, dummy_ebs as *const ());
        assert!(unsafe { load_exit_boot_services(core::ptr::null()) }.is_none());
        let bad = fake_table(0xDEAD_BEEF_DEAD_BEEF, bs.as_ptr());
        assert!(unsafe { load_exit_boot_services(bad.as_ptr()) }.is_none());
        let null_bs = fake_table(SYSTEM_TABLE_SIGNATURE, core::ptr::null());
        assert!(unsafe { load_exit_boot_services(null_bs.as_ptr()) }.is_none());
        let good = fake_table(SYSTEM_TABLE_SIGNATURE, bs.as_ptr());
        assert!(unsafe { load_exit_boot_services(good.as_ptr()) }.is_some());
        let bs_empty = [0u8; BOOT_SERVICES_EXIT_BOOT_SERVICES_OFF + 8];
        let no_slot = fake_table(SYSTEM_TABLE_SIGNATURE, bs_empty.as_ptr());
        assert!(unsafe { load_exit_boot_services(no_slot.as_ptr()) }.is_none());
        // Offset sanity: +232 must not collide with GetMemoryMap (+56) or
        // LocateProtocol (+320) — a wrong constant would load the wrong slot.
        assert_ne!(
            BOOT_SERVICES_EXIT_BOOT_SERVICES_OFF,
            BOOT_SERVICES_GET_MEMORY_MAP_OFF
        );
        assert_ne!(
            BOOT_SERVICES_EXIT_BOOT_SERVICES_OFF,
            BOOT_SERVICES_LOCATE_PROTOCOL_OFF
        );
        assert_eq!(BOOT_SERVICES_EXIT_BOOT_SERVICES_OFF, 232);
    }

    /// Serializes host tests that touch the static `MEMMAP_BUF` fill path
    /// (the Rust test harness runs tests in parallel threads).
    static MEMMAP_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// `GetMemoryMap` stand: firmware `EFI_STATUS` 0 but an implausible
    /// descriptor stride, i.e. the structural-failure branch of
    /// [`fill_boot_info`] with no raw error to report.
    unsafe extern "efiapi" fn get_map_structural(
        _map_size: *mut usize,
        _buf: *mut u8,
        _key: *mut usize,
        desc_size: *mut usize,
        _desc_version: *mut u32,
    ) -> usize {
        *desc_size = 8;
        0
    }

    /// `GetMemoryMap` stand: raw firmware error (`EFI_NOT_FOUND` encoding)
    /// that must pass through verbatim, not be masked by a sentinel.
    unsafe extern "efiapi" fn get_map_raw_error(
        _map_size: *mut usize,
        _buf: *mut u8,
        _key: *mut usize,
        _desc_size: *mut usize,
        _desc_version: *mut u32,
    ) -> usize {
        0x8000_0000_0000_000E
    }

    /// agent-b #5 nit: a failed `MEMMAP` line must never read
    /// `ok=0 status=0x0` — structural failures report [`STRUCTURAL_FAIL`],
    /// raw firmware errors keep their exact `EFI_STATUS`.
    #[test]
    fn fill_boot_info_failures_are_diagnosable() {
        let _guard = MEMMAP_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Structural: locate slot present, status 0, bogus desc_size.
        let bs = fake_bs_with_slot(
            BOOT_SERVICES_GET_MEMORY_MAP_OFF,
            get_map_structural as *const (),
        );
        let st = fake_table(SYSTEM_TABLE_SIGNATURE, bs.as_ptr());
        let mut info = BootInfo::new();
        let (ok, status, pushed, total, key, map_size, desc_size) =
            unsafe { fill_boot_info(st.as_ptr(), &mut info) };
        assert!(!ok);
        assert_eq!(status, STRUCTURAL_FAIL);
        assert_eq!((pushed, total, key), (0, 0, 0));
        // #59a baseline: last-call sizes still surface on structural fail
        // (map_size left at input cap; desc_size=8 from the stand).
        assert_eq!(map_size, MEMMAP_BUF_LEN);
        assert_eq!(desc_size, 8);
        // Raw firmware error passes through unchanged.
        let bs = fake_bs_with_slot(
            BOOT_SERVICES_GET_MEMORY_MAP_OFF,
            get_map_raw_error as *const (),
        );
        let st = fake_table(SYSTEM_TABLE_SIGNATURE, bs.as_ptr());
        let (ok, status, pushed, total, key, map_size, desc_size) =
            unsafe { fill_boot_info(st.as_ptr(), &mut info) };
        assert!(!ok);
        assert_eq!(status, 0x8000_0000_0000_000E);
        assert_eq!((pushed, total, key), (0, 0, 0));
        assert_eq!((map_size, desc_size), (MEMMAP_BUF_LEN, 0));
        // Missing/stale system table (slot load fails) is structural too —
        // no GetMemoryMap call ran, so both sizes stay 0.
        let (ok, status, pushed, total, key, map_size, desc_size) =
            unsafe { fill_boot_info(core::ptr::null(), &mut info) };
        assert!(!ok);
        assert_eq!(status, STRUCTURAL_FAIL);
        assert_eq!((pushed, total, key), (0, 0, 0));
        assert_eq!((map_size, desc_size), (0, 0));
    }

    /// #59a/#7: `MEMMAP` line embeds `map_size`/`desc_size` after
    /// `truncated` while the e2e hard-require substrings
    /// (`MEMMAP ok=1`, `truncated=0`) stay byte-identical.
    #[test]
    fn write_memmap_line_embeds_budget_fields() {
        let mut text = Vec::new();
        write_memmap_line::<core::convert::Infallible>(true, 0, 98, 98, 4704, 48, &mut |b| {
            text.push(b);
            Ok(())
        })
        .unwrap();
        let line = core::str::from_utf8(&text).unwrap();
        assert_eq!(
            line,
            "MEMMAP ok=1 status=0x0 entries=98/98 truncated=0 map_size=4704 desc_size=48\n"
        );
        assert!(line.contains("MEMMAP ok=1"));
        assert!(line.contains("truncated=0"));

        let mut text = Vec::new();
        write_memmap_line::<core::convert::Infallible>(
            false,
            STRUCTURAL_FAIL,
            0,
            0,
            MEMMAP_BUF_LEN,
            8,
            &mut |b| {
                text.push(b);
                Ok(())
            },
        )
        .unwrap();
        let line = core::str::from_utf8(&text).unwrap();
        assert_eq!(
            line,
            "MEMMAP ok=0 status=0xffffffffffffffff entries=0/0 truncated=0 map_size=16384 desc_size=8\n"
        );
        assert!(line.contains("MEMMAP ok=0 status=0xffffffffffffffff"));
        // Failure with pushed < total still reports truncated=1.
        let mut text = Vec::new();
        write_memmap_line::<core::convert::Infallible>(true, 0, 2, 3, 144, 48, &mut |b| {
            text.push(b);
            Ok(())
        })
        .unwrap();
        let line = core::str::from_utf8(&text).unwrap();
        assert_eq!(
            line,
            "MEMMAP ok=1 status=0x0 entries=2/3 truncated=1 map_size=144 desc_size=48\n"
        );
    }

    /// S04 slice 13: `PAGING` line shape — ok carries the walked phys,
    /// failure carries the sentinel (never a bare `phys=0x0` ambiguity),
    /// and the e2e hard-require substring (`PAGING ok=1`) is byte-identical.
    #[test]
    fn write_paging_line_embeds_cr3_and_phys() {
        let mut text = Vec::new();
        write_paging_line::<core::convert::Infallible>(true, 0x1000, 0x8000_0000, &mut |b| {
            text.push(b);
            Ok(())
        })
        .unwrap();
        let line = core::str::from_utf8(&text).unwrap();
        assert_eq!(line, "PAGING ok=1 cr3=0x1000 phys=0x80000000\n");
        assert!(line.contains("PAGING ok=1"));

        let mut text = Vec::new();
        write_paging_line::<core::convert::Infallible>(
            false,
            0x1000,
            STRUCTURAL_FAIL as u64,
            &mut |b| {
                text.push(b);
                Ok(())
            },
        )
        .unwrap();
        let line = core::str::from_utf8(&text).unwrap();
        assert_eq!(line, "PAGING ok=0 cr3=0x1000 phys=0xffffffffffffffff\n");
    }

    /// S04 slice 14: `PERM` line shape — ok carries passed/total, and the
    /// e2e hard-require substring (`PERM ok=1`) is byte-identical.
    #[test]
    fn write_perm_line_embeds_passed_total() {
        let mut text = Vec::new();
        write_perm_line::<core::convert::Infallible>(true, 9, 9, &mut |b| {
            text.push(b);
            Ok(())
        })
        .unwrap();
        let line = core::str::from_utf8(&text).unwrap();
        assert_eq!(line, "PERM ok=1 passed=9/9\n");
        assert!(line.contains("PERM ok=1"));

        let mut text = Vec::new();
        write_perm_line::<core::convert::Infallible>(false, 8, 9, &mut |b| {
            text.push(b);
            Ok(())
        })
        .unwrap();
        let line = core::str::from_utf8(&text).unwrap();
        assert_eq!(line, "PERM ok=0 passed=8/9\n");
    }

    /// S04 slice 24: `GUARD` line shape — ok carries passed/total, and the
    /// e2e hard-require substring (`GUARD ok=1`) is byte-identical.
    #[test]
    fn write_guard_line_embeds_passed_total() {
        let mut text = Vec::new();
        write_guard_line::<core::convert::Infallible>(true, 7, 7, &mut |b| {
            text.push(b);
            Ok(())
        })
        .unwrap();
        let line = core::str::from_utf8(&text).unwrap();
        assert_eq!(line, "GUARD ok=1 passed=7/7\n");
        assert!(line.contains("GUARD ok=1"));

        let mut text = Vec::new();
        write_guard_line::<core::convert::Infallible>(false, 6, 7, &mut |b| {
            text.push(b);
            Ok(())
        })
        .unwrap();
        let line = core::str::from_utf8(&text).unwrap();
        assert_eq!(line, "GUARD ok=0 passed=6/7\n");
    }

    /// S09 slice1: `USER` line shape — ok carries passed/total, and the
    /// e2e hard-require substring (`USER ok=1`) is byte-identical. Same
    /// function the guest calls, so a format drift fails host-side
    /// (REVIEW #620 containment-definition note: share the assertion).
    #[test]
    fn write_user_line_embeds_passed_total() {
        let mut text = Vec::new();
        write_user_line::<core::convert::Infallible>(true, 9, 9, &mut |b| {
            text.push(b);
            Ok(())
        })
        .unwrap();
        let line = core::str::from_utf8(&text).unwrap();
        assert_eq!(line, "USER ok=1 passed=9/9\n");
        assert!(line.contains("USER ok=1"));

        let mut text = Vec::new();
        write_user_line::<core::convert::Infallible>(false, 8, 9, &mut |b| {
            text.push(b);
            Ok(())
        })
        .unwrap();
        let line = core::str::from_utf8(&text).unwrap();
        assert_eq!(line, "USER ok=0 passed=8/9\n");
    }

    /// S04 slice 15/18/19: `PERMAUDIT` line shape — live leaf flags;
    /// e2e hard-requires `PERMAUDIT ok=1` AND ` w=1` on the same line
    /// (slice 19 gate tightening per REVIEW #153 gap 2: `ok` is
    /// walk-success, independent of `w`).
    #[test]
    fn write_permaudit_line_embeds_phys_user_nx_w() {
        let mut text = Vec::new();
        write_permaudit_line::<core::convert::Infallible>(
            true,
            0x8000_0000,
            false,
            true,
            true,
            &mut |b| {
                text.push(b);
                Ok(())
            },
        )
        .unwrap();
        let line = core::str::from_utf8(&text).unwrap();
        assert_eq!(line, "PERMAUDIT ok=1 phys=0x80000000 user=0 nx=1 w=1\n");
        assert!(line.contains("PERMAUDIT ok=1"));
        assert!(line.contains(" w=1"));

        let mut text = Vec::new();
        write_permaudit_line::<core::convert::Infallible>(
            false,
            STRUCTURAL_FAIL as u64,
            false,
            false,
            false,
            &mut |b| {
                text.push(b);
                Ok(())
            },
        )
        .unwrap();
        let line = core::str::from_utf8(&text).unwrap();
        assert_eq!(
            line,
            "PERMAUDIT ok=0 phys=0xffffffffffffffff user=0 nx=0 w=0\n"
        );
    }

    /// S04 slice 20 (REVIEW #147 risk 1): `PERMAUDIT2` second-probe line
    /// shape — same fields as `PERMAUDIT`, distinct tag so the ps1 gate
    /// can require both probes independently.
    #[test]
    fn write_permaudit2_line_embeds_phys_user_nx_w() {
        let mut text = Vec::new();
        write_permaudit2_line::<core::convert::Infallible>(
            true,
            0x1000,
            false,
            true,
            true,
            &mut |b| {
                text.push(b);
                Ok(())
            },
        )
        .unwrap();
        let line = core::str::from_utf8(&text).unwrap();
        assert_eq!(line, "PERMAUDIT2 ok=1 phys=0x1000 user=0 nx=1 w=1\n");
        assert!(line.contains("PERMAUDIT2 ok=1"));
        assert!(line.contains(" w=1"));
    }

    /// S04 slice 34 (#139 note 1) + S09 #31d / #36: `RMBZ` line shape —
    /// ok carries walks/total, the live NXE/MAXPHYADDR/PKE pins, violation
    /// count and the three-class self-test; failure carries walks shortfall
    /// (never a silent viol=0 mask), and the e2e hard-require substring
    /// (`RMBZ ok=1`) is byte-identical.
    #[test]
    fn write_rmbz_line_embeds_nxen_walks_viol() {
        let mut text = Vec::new();
        write_rmbz_line::<core::convert::Infallible>(true, true, 2, 2, 0, 36, false, 3, &mut |b| {
            text.push(b);
            Ok(())
        })
        .unwrap();
        let line = core::str::from_utf8(&text).unwrap();
        assert_eq!(
            line,
            "RMBZ ok=1 nxen=1 walks=2/2 viol=0 mpa=36 pke=0 class=3/3\n"
        );
        assert!(line.contains("RMBZ ok=1"));
        assert!(line.contains(" viol=0"));
        assert!(line.contains(" mpa=36"));
        assert!(line.contains(" pke=0"));
        assert!(line.contains(" class=3/3"));

        let mut text = Vec::new();
        write_rmbz_line::<core::convert::Infallible>(
            false,
            false,
            1,
            2,
            1,
            52,
            true,
            2,
            &mut |b| {
                text.push(b);
                Ok(())
            },
        )
        .unwrap();
        let line = core::str::from_utf8(&text).unwrap();
        assert_eq!(
            line,
            "RMBZ ok=0 nxen=0 walks=1/2 viol=1 mpa=52 pke=1 class=2/3\n"
        );
    }

    /// agent-b #5 nit, GOP half: structural GOP failures (null protocol,
    /// null `Mode`/`Info`, rejected mode info) report [`STRUCTURAL_FAIL`],
    /// raw `LocateProtocol` errors pass through, and the accepted path still
    /// returns `(true, 0)`.
    #[test]
    fn fill_framebuffer_failures_never_report_zero_status() {
        use core::sync::atomic::{AtomicUsize, Ordering};
        static GOP_PTR: AtomicUsize = AtomicUsize::new(0);
        static LOCATE_STATUS: AtomicUsize = AtomicUsize::new(0);

        unsafe extern "efiapi" fn locate_probe(
            _protocol: *const u8,
            _registration: *const u8,
            out: *mut *mut u8,
        ) -> usize {
            let status = LOCATE_STATUS.load(Ordering::Relaxed);
            if status == 0 {
                *out = GOP_PTR.load(Ordering::Relaxed) as *mut u8;
            }
            status
        }

        let bs = fake_bs_with_slot(BOOT_SERVICES_LOCATE_PROTOCOL_OFF, locate_probe as *const ());
        let st = fake_table(SYSTEM_TABLE_SIGNATURE, bs.as_ptr());
        let mut info = BootInfo::new();
        let run = |info: &mut BootInfo| unsafe { fill_framebuffer(st.as_ptr(), info) };

        // Locate ok, protocol pointer left null -> structural.
        GOP_PTR.store(0, Ordering::Relaxed);
        LOCATE_STATUS.store(0, Ordering::Relaxed);
        let (ok, status) = run(&mut info);
        assert!(!ok);
        assert_eq!(status, STRUCTURAL_FAIL);

        // Raw firmware error preserved verbatim (no sentinel overwrite).
        LOCATE_STATUS.store(0x8000_0000_0000_000E, Ordering::Relaxed);
        let (ok, status) = run(&mut info);
        assert!(!ok);
        assert_eq!(status, 0x8000_0000_0000_000E);
        LOCATE_STATUS.store(0, Ordering::Relaxed);

        // Locate ok, GOP present but Mode pointer null -> structural.
        let gop_null_mode = [0u8; 40];
        GOP_PTR.store(gop_null_mode.as_ptr() as usize, Ordering::Relaxed);
        let (ok, status) = run(&mut info);
        assert!(!ok);
        assert_eq!(status, STRUCTURAL_FAIL);

        // Mode present, Info pointer null -> structural.
        let mode = [0u8; 40];
        let mut gop = [0u8; 32];
        gop[GOP_MODE_OFF..GOP_MODE_OFF + 8]
            .copy_from_slice(&(mode.as_ptr() as usize).to_le_bytes());
        GOP_PTR.store(gop.as_ptr() as usize, Ordering::Relaxed);
        let (ok, status) = run(&mut info);
        assert!(!ok);
        assert_eq!(status, STRUCTURAL_FAIL);

        // Full parse, PixelBltOnly (format 3) fails closed in
        // fill_from_gop_mode -> structural, framebuffer stays unset.
        let mut mode_info = [0u8; 36];
        mode_info[4..8].copy_from_slice(&1024u32.to_le_bytes());
        mode_info[8..12].copy_from_slice(&768u32.to_le_bytes());
        mode_info[12..16].copy_from_slice(&3u32.to_le_bytes());
        mode_info[32..36].copy_from_slice(&1024u32.to_le_bytes());
        let mut mode = [0u8; 40];
        mode[GOP_MODE_INFO_OFF..GOP_MODE_INFO_OFF + 8]
            .copy_from_slice(&(mode_info.as_ptr() as usize).to_le_bytes());
        mode[GOP_MODE_SIZE_OF_INFO_OFF..GOP_MODE_SIZE_OF_INFO_OFF + 8]
            .copy_from_slice(&36usize.to_le_bytes());
        mode[GOP_MODE_FB_BASE_OFF..GOP_MODE_FB_BASE_OFF + 8]
            .copy_from_slice(&0x8000_0000u64.to_le_bytes());
        mode[GOP_MODE_FB_SIZE_OFF..GOP_MODE_FB_SIZE_OFF + 8]
            .copy_from_slice(&(8 * 1024 * 1024usize).to_le_bytes());
        let mut gop = [0u8; 32];
        gop[GOP_MODE_OFF..GOP_MODE_OFF + 8]
            .copy_from_slice(&(mode.as_ptr() as usize).to_le_bytes());
        GOP_PTR.store(gop.as_ptr() as usize, Ordering::Relaxed);
        let (ok, status) = run(&mut info);
        assert!(!ok);
        assert_eq!(status, STRUCTURAL_FAIL);
        assert_eq!(info.has_framebuffer, 0);

        // Accepted path unchanged: format 0 -> (true, raw status 0).
        mode_info[12..16].copy_from_slice(&0u32.to_le_bytes());
        let (ok, status) = run(&mut info);
        assert!(ok);
        assert_eq!(status, 0);
        assert_eq!(info.has_framebuffer, 1);

        GOP_PTR.store(0, Ordering::Relaxed);
    }

    /// S03 #5: stale-map-key retry of [`exit_boot_services`] — fake BS with
    /// BOTH GetMemoryMap (+56) and EBS (+232) slots: zero input key fails
    /// closed without calling EBS; `EFI_INVALID_PARAMETER` once refreshes
    /// the key and succeeds on the second call; a second stale failure
    /// fails closed (no infinite retry). Takes `MEMMAP_TEST_LOCK`
    /// (`refresh_map_key` writes the shared static `MEMMAP_BUF`).
    #[test]
    fn exit_boot_services_retries_stale_map_key_once() {
        use core::sync::atomic::{AtomicUsize, Ordering};
        static EBS_CALLS: AtomicUsize = AtomicUsize::new(0);
        static EBS_ALWAYS_STALE: AtomicUsize = AtomicUsize::new(0);
        static REFRESH_CALLS: AtomicUsize = AtomicUsize::new(0);

        unsafe extern "efiapi" fn get_map_refresh_key(
            _map_size: *mut usize,
            _buf: *mut u8,
            key: *mut usize,
            desc_size: *mut usize,
            _desc_version: *mut u32,
        ) -> usize {
            REFRESH_CALLS.fetch_add(1, Ordering::Relaxed);
            *key = 0xABCD;
            *desc_size = 48;
            0
        }

        unsafe extern "efiapi" fn ebs_scripted(_ih: *const (), key: usize) -> usize {
            assert_ne!(key, 0);
            let call = EBS_CALLS.fetch_add(1, Ordering::Relaxed);
            if EBS_ALWAYS_STALE.load(Ordering::Relaxed) != 0 {
                return EFI_INVALID_PARAMETER;
            }
            if call == 0 {
                EFI_INVALID_PARAMETER
            } else {
                0
            }
        }

        let _guard = MEMMAP_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut bs = fake_bs_with_slot(
            BOOT_SERVICES_EXIT_BOOT_SERVICES_OFF,
            ebs_scripted as *const (),
        );
        bs[BOOT_SERVICES_GET_MEMORY_MAP_OFF..BOOT_SERVICES_GET_MEMORY_MAP_OFF + 8]
            .copy_from_slice(&(get_map_refresh_key as *const () as usize).to_le_bytes());
        let st = fake_table(SYSTEM_TABLE_SIGNATURE, bs.as_ptr());
        EBS_CALLS.store(0, Ordering::Relaxed);
        EBS_ALWAYS_STALE.store(0, Ordering::Relaxed);
        REFRESH_CALLS.store(0, Ordering::Relaxed);

        // Zero input key: structural fail, EBS never invoked.
        let (ok, status) = unsafe { exit_boot_services(core::ptr::null(), st.as_ptr(), 0) };
        assert!(!ok);
        assert_eq!(status, STRUCTURAL_FAIL);
        assert_eq!(EBS_CALLS.load(Ordering::Relaxed), 0);

        // Stale first attempt -> refresh key once -> succeed on retry.
        let (ok, status) = unsafe { exit_boot_services(core::ptr::null(), st.as_ptr(), 0x1234) };
        assert!(ok);
        assert_eq!(status, 0);
        assert_eq!(EBS_CALLS.load(Ordering::Relaxed), 2);
        assert_eq!(REFRESH_CALLS.load(Ordering::Relaxed), 1);

        // Second stale failure: fail closed with the raw status, one refresh.
        EBS_CALLS.store(0, Ordering::Relaxed);
        EBS_ALWAYS_STALE.store(1, Ordering::Relaxed);
        let (ok, status) = unsafe { exit_boot_services(core::ptr::null(), st.as_ptr(), 0x1234) };
        assert!(!ok);
        assert_eq!(status, EFI_INVALID_PARAMETER);
        assert_eq!(EBS_CALLS.load(Ordering::Relaxed), 2);
        assert_eq!(REFRESH_CALLS.load(Ordering::Relaxed), 2);

        EBS_ALWAYS_STALE.store(0, Ordering::Relaxed);
    }

    /// Agent-b #51 invariant 3 (dance half): inject the scripted status
    /// sequence `[BUFFER_TOO_SMALL(required=N), SUCCESS]` through a fake BS
    /// with GetMemoryMap (+56) AND AllocatePool (+64) slots. Asserts the
    /// escalation asks AllocatePool for `required + GET_MAP_POOL_SLACK`,
    /// the retry runs against the pool buffer (not the stale static), and
    /// `fill_from_raw_descriptors` reads the buffer that produced the key
    /// (invariant 2). Takes `MEMMAP_TEST_LOCK` (fill path owns MEMMAP_BUF).
    #[test]
    fn fill_boot_info_dances_through_pool_on_buffer_too_small() {
        use baseos_boot_info::MemoryKind;
        use core::sync::atomic::{AtomicUsize, Ordering};
        static GET_MAP_CALLS: AtomicUsize = AtomicUsize::new(0);
        static ALLOC_SIZE: AtomicUsize = AtomicUsize::new(0);
        static POOL_PTR: AtomicUsize = AtomicUsize::new(0);

        unsafe extern "efiapi" fn allocate_pool_scripted(
            pool_type: u32,
            size: usize,
            out: *mut *mut u8,
        ) -> usize {
            assert_eq!(pool_type, EFI_LOADER_DATA);
            ALLOC_SIZE.store(size, Ordering::Relaxed);
            *out = POOL_PTR.load(Ordering::Relaxed) as *mut u8;
            0
        }

        unsafe extern "efiapi" fn get_map_buffer_too_small(
            map_size: *mut usize,
            buf: *mut u8,
            key: *mut usize,
            desc_size: *mut usize,
            desc_version: *mut u32,
        ) -> usize {
            let call = GET_MAP_CALLS.fetch_add(1, Ordering::Relaxed);
            if call == 0 {
                // Attempt 1 targets the static buffer with its full capacity
                // and overflows with a required size the static cannot hold.
                assert_eq!(buf, core::ptr::addr_of_mut!(MEMMAP_BUF).cast::<u8>());
                assert_eq!(*map_size, MEMMAP_BUF_LEN);
                *map_size = MEMMAP_BUF_LEN + 4096;
                return EFI_BUFFER_TOO_SMALL;
            }
            // Attempt 2 input capacity is the pool allocation (required+slack)
            // and the buffer pointer is the overflow block, not the static.
            assert_eq!(*map_size, MEMMAP_BUF_LEN + 4096 + GET_MAP_POOL_SLACK);
            assert_eq!(buf as usize, POOL_PTR.load(Ordering::Relaxed));
            let stride = 48usize;
            *map_size = stride;
            *key = 0x7777;
            *desc_size = stride;
            *desc_version = 1;
            // One EfiConventionalMemory descriptor at 1 MiB, 4 pages.
            let d = core::slice::from_raw_parts_mut(buf, stride);
            d[0..4].copy_from_slice(&7u32.to_le_bytes());
            d[8..16].copy_from_slice(&0x0010_0000u64.to_le_bytes());
            d[24..32].copy_from_slice(&4u64.to_le_bytes());
            0
        }

        let _guard = MEMMAP_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut pool_scratch = [0u8; 32768];
        POOL_PTR.store(pool_scratch.as_mut_ptr() as usize, Ordering::Relaxed);
        let mut bs = fake_bs_with_slot(
            BOOT_SERVICES_ALLOCATE_POOL_OFF,
            allocate_pool_scripted as *const (),
        );
        bs[BOOT_SERVICES_GET_MEMORY_MAP_OFF..BOOT_SERVICES_GET_MEMORY_MAP_OFF + 8]
            .copy_from_slice(&(get_map_buffer_too_small as *const () as usize).to_le_bytes());
        let st = fake_table(SYSTEM_TABLE_SIGNATURE, bs.as_ptr());
        GET_MAP_CALLS.store(0, Ordering::Relaxed);
        ALLOC_SIZE.store(0, Ordering::Relaxed);

        let mut info = BootInfo::new();
        let (ok, status, pushed, total, key, map_size, desc_size) =
            unsafe { fill_boot_info(st.as_ptr(), &mut info) };
        assert!(ok, "dance must succeed through the pool buffer");
        assert_eq!(status, 0);
        assert_eq!(GET_MAP_CALLS.load(Ordering::Relaxed), 2);
        assert_eq!(
            ALLOC_SIZE.load(Ordering::Relaxed),
            MEMMAP_BUF_LEN + 4096 + GET_MAP_POOL_SLACK
        );
        // Invariant 2: fill parsed the pool buffer that produced the key.
        assert_eq!((pushed, total, key), (1, 1, 0x7777));
        // #59a: sizes come from the final successful call (stride 48 bytes).
        assert_eq!((map_size, desc_size), (48, 48));
        assert_eq!(info.region_count, 1);
        assert_eq!(info.regions[0].start, 0x0010_0000);
        assert_eq!(info.regions[0].page_count, 4);
        assert_eq!(info.regions[0].kind, MemoryKind::Usable);

        POOL_PTR.store(0, Ordering::Relaxed);
    }

    /// Agent-b #51 invariant 3 (refresh half): a stale-key EBS whose
    /// `refresh_map_key` fails — raw `GetMemoryMap` error OR success with a
    /// zero key — must fail closed with the original `EFI_INVALID_PARAMETER`,
    /// with exactly one EBS attempt (no second call on a bad key) and one
    /// refresh attempt, each mode asserted separately.
    #[test]
    fn exit_boot_services_refresh_failure_fails_closed() {
        use core::sync::atomic::{AtomicUsize, Ordering};
        static EBS_CALLS: AtomicUsize = AtomicUsize::new(0);
        static REFRESH_CALLS: AtomicUsize = AtomicUsize::new(0);
        static REFRESH_MODE: AtomicUsize = AtomicUsize::new(0); // 0 raw error, 1 zero key

        unsafe extern "efiapi" fn get_map_refresh_fail(
            _map_size: *mut usize,
            _buf: *mut u8,
            key: *mut usize,
            desc_size: *mut usize,
            _desc_version: *mut u32,
        ) -> usize {
            REFRESH_CALLS.fetch_add(1, Ordering::Relaxed);
            *desc_size = 48;
            if REFRESH_MODE.load(Ordering::Relaxed) == 0 {
                return 0x8000_0000_0000_000E; // raw firmware error
            }
            *key = 0; // status 0 but unusable key
            0
        }

        unsafe extern "efiapi" fn ebs_always_stale(_ih: *const (), _key: usize) -> usize {
            EBS_CALLS.fetch_add(1, Ordering::Relaxed);
            EFI_INVALID_PARAMETER
        }

        let _guard = MEMMAP_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut bs = fake_bs_with_slot(
            BOOT_SERVICES_EXIT_BOOT_SERVICES_OFF,
            ebs_always_stale as *const (),
        );
        bs[BOOT_SERVICES_GET_MEMORY_MAP_OFF..BOOT_SERVICES_GET_MEMORY_MAP_OFF + 8]
            .copy_from_slice(&(get_map_refresh_fail as *const () as usize).to_le_bytes());
        let st = fake_table(SYSTEM_TABLE_SIGNATURE, bs.as_ptr());
        EBS_CALLS.store(0, Ordering::Relaxed);
        REFRESH_CALLS.store(0, Ordering::Relaxed);
        REFRESH_MODE.store(0, Ordering::Relaxed);

        // Mode 0: refresh GetMemoryMap returns a raw error.
        let (ok, status) = unsafe { exit_boot_services(core::ptr::null(), st.as_ptr(), 0x1234) };
        assert!(!ok);
        assert_eq!(status, EFI_INVALID_PARAMETER);
        assert_eq!(EBS_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!(REFRESH_CALLS.load(Ordering::Relaxed), 1);

        // Mode 1: refresh succeeds but yields a zero key.
        EBS_CALLS.store(0, Ordering::Relaxed);
        REFRESH_CALLS.store(0, Ordering::Relaxed);
        REFRESH_MODE.store(1, Ordering::Relaxed);
        let (ok, status) = unsafe { exit_boot_services(core::ptr::null(), st.as_ptr(), 0x1234) };
        assert!(!ok);
        assert_eq!(status, EFI_INVALID_PARAMETER);
        assert_eq!(EBS_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!(REFRESH_CALLS.load(Ordering::Relaxed), 1);

        REFRESH_MODE.store(0, Ordering::Relaxed);
    }

    /// S03 #6 (agent-b REVIEW #75: must not be confused with mode 0's raw
    /// error): a stale-key EBS whose `refresh_map_key` hits the static
    /// 16 KiB ceiling — `GetMemoryMap` answers `EFI_BUFFER_TOO_SMALL` with
    /// required `map_size > MEMMAP_BUF_LEN` (map outgrown; the refresh path
    /// is single-shot by design, no pool dance) — fails closed with the
    /// original `EFI_INVALID_PARAMETER`, never fabricates a key, and never
    /// retries EBS: exactly one EBS attempt and one refresh attempt against
    /// the shared static buffer at full capacity. Takes `MEMMAP_TEST_LOCK`
    /// (`refresh_map_key` writes the shared static `MEMMAP_BUF`).
    #[test]
    fn exit_boot_services_refresh_fails_closed_when_map_outgrows_static() {
        use core::sync::atomic::{AtomicUsize, Ordering};
        static EBS_CALLS: AtomicUsize = AtomicUsize::new(0);
        static REFRESH_CALLS: AtomicUsize = AtomicUsize::new(0);
        static REQUIRED_MAP_SIZE: AtomicUsize = AtomicUsize::new(0);

        unsafe extern "efiapi" fn get_map_refresh_outgrown(
            map_size: *mut usize,
            buf: *mut u8,
            _key: *mut usize,
            desc_size: *mut usize,
            _desc_version: *mut u32,
        ) -> usize {
            REFRESH_CALLS.fetch_add(1, Ordering::Relaxed);
            // Single-shot refresh targets the static buffer at full capacity.
            assert_eq!(buf, core::ptr::addr_of_mut!(MEMMAP_BUF).cast::<u8>());
            assert_eq!(*map_size, MEMMAP_BUF_LEN);
            // The map has outgrown the static: required size crosses the
            // 16 KiB budget — the #6 scenario, distinct from mode 0's raw
            // EFI_NOT_FOUND-style error in the refresh-failure test.
            let required = MEMMAP_BUF_LEN + 4096;
            *map_size = required;
            REQUIRED_MAP_SIZE.store(required, Ordering::Relaxed);
            *desc_size = 48;
            EFI_BUFFER_TOO_SMALL
        }

        unsafe extern "efiapi" fn ebs_stale_after_outgrown_refresh(
            _ih: *const (),
            _key: usize,
        ) -> usize {
            EBS_CALLS.fetch_add(1, Ordering::Relaxed);
            EFI_INVALID_PARAMETER
        }

        let _guard = MEMMAP_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut bs = fake_bs_with_slot(
            BOOT_SERVICES_EXIT_BOOT_SERVICES_OFF,
            ebs_stale_after_outgrown_refresh as *const (),
        );
        bs[BOOT_SERVICES_GET_MEMORY_MAP_OFF..BOOT_SERVICES_GET_MEMORY_MAP_OFF + 8]
            .copy_from_slice(&(get_map_refresh_outgrown as *const () as usize).to_le_bytes());
        let st = fake_table(SYSTEM_TABLE_SIGNATURE, bs.as_ptr());
        EBS_CALLS.store(0, Ordering::Relaxed);
        REFRESH_CALLS.store(0, Ordering::Relaxed);
        REQUIRED_MAP_SIZE.store(0, Ordering::Relaxed);

        let (ok, status) = unsafe { exit_boot_services(core::ptr::null(), st.as_ptr(), 0x1234) };
        assert!(!ok);
        assert_eq!(status, EFI_INVALID_PARAMETER);
        assert_eq!(EBS_CALLS.load(Ordering::Relaxed), 1);
        assert_eq!(REFRESH_CALLS.load(Ordering::Relaxed), 1);
        // Proof the stand really drove the outgrown-map branch (required
        // map_size > 16 KiB), not a generic raw error.
        assert!(REQUIRED_MAP_SIZE.load(Ordering::Relaxed) > MEMMAP_BUF_LEN);
    }

    #[test]
    fn guest_uses_kernel_uart_and_cpu_wrappers() {
        // S05 slice 8 UART unify (+ REVIEW #248 risk 1 for decode): pin the
        // guest to the `kernel::{uart, cpu}` wrappers so a silent revert to
        // local port-I/O or `page_table::` decode fails here, not in review.
        // Needles are built via `concat` so this test's own source does not
        // contain them verbatim (else negative asserts would self-match).
        const SRC: &str = include_str!("main.rs");
        let uart_use = ["kernel:", ":uart"].concat();
        assert!(
            SRC.contains(&uart_use),
            "guest must import kernel uart wrappers"
        );
        let cr3_wrap = ["cr3_pml4_", "base"].concat();
        let nxe_wrap = ["efer_nxe_", "enabled"].concat();
        assert!(
            SRC.contains(&cr3_wrap) && SRC.contains(&nxe_wrap),
            "guest must decode via cpu wrappers"
        );
        let forbidden: Vec<(String, &str)> = vec![
            (["unsafe fn out", "b"].concat(), "local outb"),
            (["unsafe fn in", "b"].concat(), "local inb"),
            (["unsafe fn uart_", "init"].concat(), "local uart_init"),
            (
                ["unsafe fn com1_write_", "byte"].concat(),
                "local com1_write_byte",
            ),
            (["page_table:", ":cr3_decode"].concat(), "page_table decode"),
            (
                ["page_table:", ":efer_nxe_enabled"].concat(),
                "page_table nxe",
            ),
        ];
        for (needle, label) in &forbidden {
            assert!(!SRC.contains(needle), "guest must not contain {label}");
        }
    }

    #[test]
    fn sched_switch_probe_parity_host() {
        // S06 slice18 guest/host parity: the scheduler-driven probe must
        // agree (dispatch 1->2 == swap_target 1->2) and emit the
        // `SCHED-SWITCH ok=1 from=1 to=2` line on the host too (live RSP
        // swap is a no-op stub here; the QEMU boot proves the live path).
        let mut out: Vec<u8> = Vec::new();
        let ok = unsafe {
            probe_sched_switch::<core::convert::Infallible>(&mut |b| {
                out.push(b);
                Ok(())
            })
        }
        .unwrap();
        assert!(ok);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("SCHED-SWITCH ok=1 from=1 to=2"));
    }

    #[test]
    fn sched_switch_fail_closed_line_shape() {
        // S06 slice19 (REVIEW #338 R4): the fail-closed `ok=0` paths must
        // emit the same `SCHED-SWITCH ok=0 from=<n> to=<m>` shape the ps1
        // gates on — pin the writer directly (spawn/dispatch/triple
        // mismatches all funnel through `write_sched_line(false, ..)`).
        let mut out: Vec<u8> = Vec::new();
        write_sched_line::<core::convert::Infallible>(false, 1, 0, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "SCHED-SWITCH ok=0 from=1 to=0\n"
        );
        let mut out: Vec<u8> = Vec::new();
        write_sched_line::<core::convert::Infallible>(false, 1, 2, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "SCHED-SWITCH ok=0 from=1 to=2\n"
        );
    }

    #[test]
    fn switch_lat_report_shapes_host() {
        // S07 slice54 (#21 R3 reduce half; slice55 threads floor/last_raw): the
        // SWITCH-LAT writer + reduce helper shapes. Empty emits zeroed ok=0
        // with the caller context (0/0 = un-sampled boot); a single
        // (possibly 0-floored) sample emits ok=1 with count=1 and valid=0
        // (n=1 never carries a p99 tail); reduction is terminal (further
        // records refused). floor/last_raw are display-only (last_raw saturating-sub
        // floor == recorded sample), pinned with non-zero values below.
        let mut out: Vec<u8> = Vec::new();
        let mut empty = LatencySamples::new();
        assert!(!report_switch_latencies::<core::convert::Infallible>(
            &mut empty,
            0,
            0,
            &mut |b| {
                out.push(b);
                Ok(())
            }
        )
        .unwrap());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "SWITCH-LAT ok=0 count=0 min=0 med=0 p99=0 max=0 valid=0 dropped=0 floor=0 last_raw=0\n"
        );
        let mut one = LatencySamples::new();
        assert!(one.record(0), "sub-floor 0 sample is kept, not dropped");
        let mut out: Vec<u8> = Vec::new();
        assert!(report_switch_latencies::<core::convert::Infallible>(
            &mut one,
            123,
            456,
            &mut |b| {
                out.push(b);
                Ok(())
            }
        )
        .unwrap());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "SWITCH-LAT ok=1 count=1 min=0 med=0 p99=0 max=0 valid=0 dropped=0 floor=123 last_raw=456\n"
        );
        assert!(one.is_reduced());
        assert!(!one.record(99), "terminal: no records after reduce");
        // S07 slice56 (REVIEW #550 R2 host half): floor/last_raw are not free
        // display fields — last_raw saturating-sub floor == recorded sample. QEMU
        // TCG run pinned last_raw=371088 floor=27072 min=344016 (371088-27072).
        let floor: u64 = 27072;
        let raw: u64 = 371088;
        let sample = raw.saturating_sub(floor);
        assert_eq!(sample, 344016);
        assert_eq!(
            sample,
            baseos_kernel::cpu::switch_sample_delta(0, raw, floor)
        );
        let mut rel = LatencySamples::new();
        assert!(rel.record(sample));
        let mut out: Vec<u8> = Vec::new();
        assert!(report_switch_latencies::<core::convert::Infallible>(
            &mut rel,
            floor,
            raw,
            &mut |b| {
                out.push(b);
                Ok(())
            }
        )
        .unwrap());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "SWITCH-LAT ok=1 count=1 min=344016 med=344016 p99=344016 max=344016 valid=0 dropped=0 floor=27072 last_raw=371088\n"
        );
    }

    #[test]
    fn switch_lat_n_loop_shape_host() {
        // S07 slice57 (#21): the guest records SWITCH_SAMPLE_N samples per
        // boot; the reduce shape must carry count=N with valid=0 (N < 1000)
        // and stay terminal. Synthetic ramp (no live swap on host); the
        // floor/last_raw context is the last iteration's pair (display-only for
        // N > 1 — only the n=1 test above pins last_raw-floor == min).
        assert_eq!(SWITCH_SAMPLE_N, 16);
        let floor: u64 = 100;
        let mut samples = LatencySamples::new();
        let mut last_raw = 0u64;
        let mut i = 0u64;
        while (i as usize) < SWITCH_SAMPLE_N {
            let raw = 1000 + i * 10;
            let sample = raw.saturating_sub(floor);
            assert!(samples.record(sample));
            last_raw = raw;
            i += 1;
        }
        let mut out: Vec<u8> = Vec::new();
        assert!(report_switch_latencies::<core::convert::Infallible>(
            &mut samples,
            floor,
            last_raw,
            &mut |b| {
                out.push(b);
                Ok(())
            }
        )
        .unwrap());
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.starts_with("SWITCH-LAT ok=1 count=16 "),
            "N-loop count shape: {text}"
        );
        assert!(text.contains(" valid=0 "), "N=16 never carries a p99 tail");
        assert!(
            text.ends_with(" floor=100 last_raw=1150\n"),
            "last-iter context: {text}"
        );
        assert!(samples.is_reduced());
        assert!(!samples.record(1), "terminal: no records after reduce");
    }

    #[test]
    fn three_stacks_dispatch_parity_host() {
        // S06 slice26a: third stack layout + 3-thread dispatch parity.
        // The guest 1->2->3->1 live multi-hop needs STACK_C to be a
        // Thread-acceptable, non-overlapping 8 KiB stack BEFORE any live
        // jmp touches it, and the Scheduler dispatch path must agree with
        // the swap_target triple on every leg (live-state-aware, mirroring
        // the slice25 sched.rs pin — static all-Ready would hide Running).
        // Live multi-hop jmp itself is the next slice; this pins the floor.
        let base_a = core::ptr::addr_of!(THREAD_STACK_A) as u64;
        let base_b = core::ptr::addr_of!(THREAD_STACK_B) as u64;
        let base_c = core::ptr::addr_of!(THREAD_STACK_C) as u64;
        for base in [base_a, base_b, base_c] {
            assert_ne!(base, 0);
            assert_eq!(base & 0xF, 0, "static stacks stay 16-byte aligned");
        }
        assert!(base_a != base_b && base_b != base_c && base_a != base_c);
        // 8 KiB ranges must not overlap (linker could pack them adjacently,
        // never overlapping — overlap would make Thread::new refuse below).
        for (x, y) in [(base_a, base_b), (base_b, base_c), (base_a, base_c)] {
            let (lo, hi) = if x < y { (x, y) } else { (y, x) };
            assert!(lo.saturating_add(8192) <= hi, "stacks must not overlap");
        }
        let a = Thread::new(1, base_a, 8192, 0x1000).unwrap();
        let b = Thread::new(2, base_b, 8192, 0x2000).unwrap();
        let c = Thread::new(3, base_c, 8192, 0x3000).unwrap();
        let mut s = Scheduler::new(1);
        assert!(s.spawn(a));
        assert!(s.spawn(b));
        assert!(s.spawn(c));
        for current in [1u64, 2, 3] {
            let expect = if current == 3 { 1 } else { current + 1 };
            assert_eq!(s.current(), current);
            assert_eq!(s.pick_next(), Ok(expect));
            // Live snapshot: mirror scheduler states (Running appears
            // after the first dispatch; static all-Ready would hide it).
            fn live_as(t: Thread, st: baseos_kernel::thread::ThreadState) -> Thread {
                let mut m = t;
                if m.state() != st {
                    assert!(m.set_state(st), "live snapshot must reach scheduler state");
                }
                m
            }
            let live = [
                live_as(
                    Thread::new(1, base_a, 8192, 0x1000).unwrap(),
                    s.state_of(1).unwrap(),
                ),
                live_as(
                    Thread::new(2, base_b, 8192, 0x2000).unwrap(),
                    s.state_of(2).unwrap(),
                ),
                live_as(
                    Thread::new(3, base_c, 8192, 0x3000).unwrap(),
                    s.state_of(3).unwrap(),
                ),
            ];
            let (id, top, entry) = swap_target(&live, s.current()).unwrap();
            assert_eq!(id, expect);
            assert!(check_jump_entry(top, entry));
            assert!(entry_as_func(entry).is_some());
            assert_eq!(s.dispatch(), Ok(expect));
            assert_eq!(s.current(), expect);
        }
    }

    #[test]
    fn jump_chain_parity_host() {
        // S06 slice26b guest/host parity: the 1->2->3->1 chain probe must
        // resolve dispatch + live triple + gate on every leg and emit
        // hop=2, hop=3, hop=1 in order plus
        // `THREAD-JUMP-CHAIN ok=1 chain=1231` (live RSP jmp is e2e-only;
        // QEMU proves the live path).
        let mut out: Vec<u8> = Vec::new();
        let ok = unsafe {
            probe_thread_jump_chain::<core::convert::Infallible>(&mut |b| {
                out.push(b);
                Ok(())
            })
        }
        .unwrap();
        assert!(ok);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("THREAD-JUMP-CHAIN hop=2"));
        assert!(text.contains("THREAD-JUMP-CHAIN hop=3"));
        assert!(text.contains("THREAD-JUMP-CHAIN hop=1"));
        assert!(text.contains("THREAD-JUMP-CHAIN ok=1 chain=1231"));
        // Order pin: the never-return chain lands 2 then 3 then 1.
        let p2 = text.find("hop=2").unwrap();
        let p3 = text.find("hop=3").unwrap();
        let p1 = text.find("hop=1").unwrap();
        assert!(p2 < p3 && p3 < p1);
    }

    #[test]
    fn jump_chain_line_shapes() {
        // S06 slice26b serial shapes the ps1 gates on: hop legs plus the
        // terminal ok=1 chain=1231 / refusal ok=0 chain=0000 pair.
        let mut out: Vec<u8> = Vec::new();
        write_chain_hop_line::<core::convert::Infallible>(3, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "THREAD-JUMP-CHAIN hop=3\n");
        let mut out: Vec<u8> = Vec::new();
        write_thread_jump_chain_line::<core::convert::Infallible>(true, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text, "THREAD-JUMP-CHAIN ok=1 chain=1231\n");
        assert!(text.contains("THREAD-JUMP-CHAIN ok=1 chain=1231"));
        let mut out: Vec<u8> = Vec::new();
        write_thread_jump_chain_line::<core::convert::Infallible>(false, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text, "THREAD-JUMP-CHAIN ok=0 chain=0000\n");
        assert!(!text.contains("chain=1231"));
    }

    #[test]
    fn chain_rsp_and_order_disproof_host() {
        // S06 slice27 second-seed/disproof hardening (REVIEW #416 risks b/c):
        // (1) RSP-slot discipline on every leg — the live triple tops that
        // pass `check_jump_entry` + `!jump_rsp_refuses` must refuse once
        // flipped misaligned (`top ^ 1`), through BOTH predicates (a gate
        // that accepted a corrupt RSP would be a silent live-`jmp` fault);
        // (2) order pin host-side — `chain_leg` with a leg that does not
        // match `sched.current()` refuses (`None`), so a 1->3->2 scramble
        // can never resolve even though each triple alone is valid.
        let a = Thread::new(1, 0x1000_0000, 8192, 0x3001).unwrap();
        let b = Thread::new(2, 0x2000_0000, 8192, 0x3002).unwrap();
        let c = Thread::new(3, 0x3000_0000, 8192, 0x3003).unwrap();
        let mut sched = Scheduler::new(1);
        assert!(sched.spawn(a));
        assert!(sched.spawn(b));
        assert!(sched.spawn(c));
        // Order disproof: current is 1, leg 2 must refuse.
        // S06 preempt-IRQ gate (task #19): host holds the same guard token
        // the guest `cli` provides, so the gated legs run the gated path.
        let gate = unsafe { IrqGuard::enter() };
        assert!(chain_leg(&mut sched, a, b, c, 2, 0x3003, &gate).is_none());
        assert_eq!(sched.current(), 1);
        // RSP disproof per leg: resolve the good leg, then corrupt its top.
        for leg in [1u64, 2, 3] {
            let want = if leg == 3 {
                0x3001
            } else if leg == 2 {
                0x3003
            } else {
                0x3002
            };
            let st1 = sched.state_of(1).unwrap();
            let st2 = sched.state_of(2).unwrap();
            let st3 = sched.state_of(3).unwrap();
            // S06 slice27b dedup (REVIEW #421 gap 3): the test-local
            // `live_as` duplicated `chain_live_as` — a divergence between
            // the two would let the test pass while the guest snapshot
            // drifts. Use the guest helper directly (fail-closed `Option`).
            let live = [
                chain_live_as(a, st1).unwrap(),
                chain_live_as(b, st2).unwrap(),
                chain_live_as(c, st3).unwrap(),
            ];
            let (id, top, entry) = swap_target(&live, sched.current()).unwrap();
            assert!(check_jump_entry(top, entry));
            assert!(!jump_rsp_refuses(top));
            let bad_top = top ^ 1;
            assert!(
                !check_jump_entry(bad_top, entry),
                "leg {leg} corrupt RSP must refuse"
            );
            assert!(
                jump_rsp_refuses(bad_top),
                "leg {leg} corrupt RSP must refuse"
            );
            assert_eq!(id, if leg == 3 { 1 } else { leg + 1 });
            assert!(chain_leg(&mut sched, a, b, c, leg, want, &gate).is_some());
        }
        assert_eq!(sched.current(), 1);
    }

    #[test]
    fn chain_cursor_carry_host() {
        // S06 slice27b live-carry shape (REVIEW #421 risk (a)): ONE table
        // seeded once carries all three legs 1->2->3->1 with no re-spawn
        // and no fresh replay — the host mirror of the guest `.bss` cursor
        // (seed-once + hop-by-hop advance). A second seed attempt (re-spawn
        // of the same ids) must refuse, proving the cursor cannot reset
        // mid-chain; a wrong-leg resolve refuses with no mutation.
        let a = Thread::new(1, 0x1000_0000, 8192, 0x3001).unwrap();
        let b = Thread::new(2, 0x2000_0000, 8192, 0x3002).unwrap();
        let c = Thread::new(3, 0x3000_0000, 8192, 0x3003).unwrap();
        let mut sched = Scheduler::new(1);
        assert!(sched.spawn(a));
        assert!(sched.spawn(b));
        assert!(sched.spawn(c));
        // Second seed refuses (duplicate ids, no mutation, still len 3).
        assert!(!sched.spawn(a));
        assert_eq!(sched.len(), 3);
        // Wrong-leg refuses with no advance.
        // S06 preempt-IRQ gate (task #19): same guard token as above.
        let gate = unsafe { IrqGuard::enter() };
        assert!(chain_leg(&mut sched, a, b, c, 2, 0x3003, &gate).is_none());
        assert_eq!(sched.current(), 1);
        // Carried legs: same table advances 1->2->3->1.
        let mut legs = 0u64;
        for leg in [1u64, 2, 3] {
            let want = if leg == 3 {
                0x3001
            } else if leg == 2 {
                0x3003
            } else {
                0x3002
            };
            assert!(chain_leg(&mut sched, a, b, c, leg, want, &gate).is_some());
            legs += 1;
        }
        assert_eq!(legs, 3);
        assert_eq!(sched.current(), 1);
    }

    #[test]
    fn sched_join_exit_probe_shapes() {
        // S06 slice27b guest JOIN/EXIT proof shapes: the same
        // `probe_sched_join_exit` the guest runs must emit exactly
        // `SCHED-EXIT ok=1 exited=2 resumed=3` + `SCHED-JOIN ok=1 joined=2`
        // and return true (ps1 hard-requires both lines live).
        let mut out: Vec<u8> = Vec::new();
        let ok = probe_sched_join_exit::<core::convert::Infallible>(&mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert!(ok);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(
            text,
            "SCHED-EXIT ok=1 exited=2 resumed=3\nSCHED-JOIN ok=1 joined=2\n"
        );
        // Writer shapes directly (refusal pair the probe funnels through).
        let mut out: Vec<u8> = Vec::new();
        write_sched_exit_line::<core::convert::Infallible>(false, 0, 0, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "SCHED-EXIT ok=0 exited=0 resumed=0\n"
        );
        let mut out: Vec<u8> = Vec::new();
        write_sched_join_line::<core::convert::Infallible>(false, 0, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "SCHED-JOIN ok=0 joined=0\n"
        );
        let mut out: Vec<u8> = Vec::new();
        write_chain_cursor_line::<core::convert::Infallible>(true, 3, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "CHAIN-CURSOR ok=1 legs=3\n"
        );
        let mut out: Vec<u8> = Vec::new();
        write_chain_cursor_line::<core::convert::Infallible>(false, 1, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "CHAIN-CURSOR ok=0 legs=1\n"
        );
    }

    #[test]
    fn sched_stat_probe_shape() {
        // S07 slice 1 accounting shapes: the same `probe_sched_stat` the
        // guest runs must emit exactly
        // `SCHED-STAT ok=1 total=3 r1=1 r2=1 r3=1` and return true.
        let mut out: Vec<u8> = Vec::new();
        let ok = probe_sched_stat::<core::convert::Infallible>(&mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert!(ok);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "SCHED-STAT ok=1 total=3 r1=1 r2=1 r3=1\n"
        );
        let mut out: Vec<u8> = Vec::new();
        write_sched_stat_line::<core::convert::Infallible>(false, 0, 0, 0, 0, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "SCHED-STAT ok=0 total=0 r1=0 r2=0 r3=0\n"
        );
    }

    #[test]
    fn sched_fair_probe_shape() {
        // S07 slice 2 fairness-sweep shapes: the same `probe_sched_fair`
        // the guest runs must emit exactly
        // `SCHED-FAIR ok=1 total=30 r1=10 r2=10 r3=10 spread=0` and true.
        let mut out: Vec<u8> = Vec::new();
        let ok = probe_sched_fair::<core::convert::Infallible>(&mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert!(ok);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "SCHED-FAIR ok=1 total=30 r1=10 r2=10 r3=10 spread=0\n"
        );
        let mut out: Vec<u8> = Vec::new();
        write_sched_fair_line::<core::convert::Infallible>(false, 0, 0, 0, 0, 0, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "SCHED-FAIR ok=0 total=0 r1=0 r2=0 r3=0 spread=0\n"
        );
    }

    #[test]
    fn sched_trace_probe_shape() {
        // S07 slice 3 trace shapes: the same `probe_sched_trace` the
        // guest runs must emit exactly
        // `SCHED-TRACE ok=1 n=3 t0=2 t1=3 t2=1` and true.
        let mut out: Vec<u8> = Vec::new();
        let ok = probe_sched_trace::<core::convert::Infallible>(&mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert!(ok);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "SCHED-TRACE ok=1 n=3 t0=2 t1=3 t2=1\n"
        );
        let mut out: Vec<u8> = Vec::new();
        write_sched_trace_line::<core::convert::Infallible>(false, 0, 0, 0, 0, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "SCHED-TRACE ok=0 n=0 t0=0 t1=0 t2=0\n"
        );
    }

    #[test]
    fn sched_trace_x_probe_shape() {
        // S07 slice 4 exit-trace shapes: the same `probe_sched_trace_exit`
        // the guest runs must emit exactly
        // `SCHED-TRACE-X ok=1 n=2 t0=2 t1=3` and true.
        let mut out: Vec<u8> = Vec::new();
        let ok = probe_sched_trace_exit::<core::convert::Infallible>(&mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert!(ok);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "SCHED-TRACE-X ok=1 n=2 t0=2 t1=3\n"
        );
        let mut out: Vec<u8> = Vec::new();
        write_sched_trace_x_line::<core::convert::Infallible>(false, 0, 0, 0, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "SCHED-TRACE-X ok=0 n=0 t0=0 t1=0\n"
        );
    }

    #[test]
    fn sched_tick_probe_shape() {
        // S07 slice 5 quantum-tick shapes: the same `probe_sched_tick`
        // the guest runs must emit exactly
        // `SCHED-TICK ok=1 q=QUANTUM_TICKS used=QUANTUM_TICKS expired=1
        // next=3` (currently q=4 used=4) and true. Slice 6: const-driven
        // `format!` so a quantum change touches only QUANTUM_TICKS + ps1.
        let mut out: Vec<u8> = Vec::new();
        let ok = probe_sched_tick::<core::convert::Infallible>(&mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert!(ok);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!(
                "SCHED-TICK ok=1 q={} used={} expired=1 next=3\n",
                QUANTUM_TICKS, QUANTUM_TICKS
            )
        );
        let mut out: Vec<u8> = Vec::new();
        write_sched_tick_line::<core::convert::Infallible>(false, 0, 0, false, 0, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "SCHED-TICK ok=0 q=0 used=0 expired=0 next=0\n"
        );
    }

    #[test]
    fn jump_fail_closed_line_shape() {
        // S06 slice22 ok=0 funnel: every refusal emits the same
        // `THREAD-JUMP ok=0 id=0` shape the ps1 gates on — pin the writer
        // directly (all probe refusals funnel through it).
        let mut out: Vec<u8> = Vec::new();
        write_thread_jump_line::<core::convert::Infallible>(false, 0, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "THREAD-JUMP ok=0 id=0\n");
        let mut out: Vec<u8> = Vec::new();
        write_thread_jump_line::<core::convert::Infallible>(true, 2, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "THREAD-JUMP ok=1 id=2\n");
    }

    #[test]
    fn jump_refusal_demo_emits_ok0_and_fails_ok1_gate() {
        // S06 slice22 R2: the corrupt-triple demo emits exactly the
        // `THREAD-JUMP ok=0 id=0` refusal shape and returns false (fall
        // through, never jump). A refusal-only serial therefore FAILS the
        // ps1 `THREAD-JUMP ok=1 id=2` gate (Contains check).
        let mut out: Vec<u8> = Vec::new();
        let ok = probe_thread_jump_refusal_demo::<core::convert::Infallible>(&mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert!(!ok);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text, "THREAD-JUMP ok=0 id=0\n");
        assert!(!text.contains("THREAD-JUMP ok=1 id=2"));
    }

    #[test]
    fn jump_refusal_demo_accept_path_is_fail_loud() {
        // S06 slice22 R3 (REVIEW #368): the accept path — a regressed gate
        // that lets a corrupt value through — must NOT emit the `ok=0`
        // shape (the R2 tautology: both branches printed ok=0, so a broken
        // gate still PASSed). It emits the distinct
        // `THREAD-JUMP-REFUSAL-FAIL` marker and returns Ok(true)
        // (divergent from the refuse path's Ok(false)), so the serial
        // shape differs and boot-uefi.ps1 fails on the missing ok=0 plus
        // the FAIL marker. Pinned through the same
        // `emit_refusal_demo_result` funnel the guest uses.
        let mut out: Vec<u8> = Vec::new();
        let ok = emit_refusal_demo_result::<core::convert::Infallible>(false, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert!(ok, "accept path must diverge from the refuse path");
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text, "THREAD-JUMP-REFUSAL-FAIL gate_accepted=1\n");
        assert!(
            !text.contains("THREAD-JUMP ok=0"),
            "accept path must never emit the refusal shape"
        );
        assert!(
            !text.contains("THREAD-JUMP ok=1 id=2"),
            "accept path must never emit the live-jump shape"
        );
        // Refuse path through the same funnel: exact ok=0 shape, Ok(false).
        let mut out: Vec<u8> = Vec::new();
        let ok = emit_refusal_demo_result::<core::convert::Infallible>(true, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert!(!ok);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text, "THREAD-JUMP ok=0 id=0\n");
        assert!(!text.contains("REFUSAL-FAIL"));
    }

    #[test]
    fn s05_unsafe_inventory_pins_boundary_shape() {
        // S05 slice 1: `docs/unsafe-inventory.md` is the exhaustive unsafe
        // inventory (sweeps recorded in the worklog row). This test pins the
        // doc against the boundary shape so a dropped site or a changed
        // constant fails here, not in review.
        // Slice 2 hardening (REVIEW #236 nit 1): substring site names alone
        // would still pass if a table row were deleted while the name
        // survived elsewhere, so every §A–E row anchor is pinned too.
        const DOC: &str = include_str!("../../../docs/unsafe-inventory.md");
        for site in [
            "outb",
            "inb",
            "uart_init",
            "com1_write_byte",
            "com1_emit",
            "load_boot_services",
            "load_get_memory_map",
            "load_allocate_pool",
            "load_locate_protocol",
            "load_exit_boot_services",
            "fill_boot_info",
            "refresh_map_key",
            "exit_boot_services",
            "fill_framebuffer",
            "read_cr3",
            "read_efer",
            "phys_to_table_ptr",
            "probe_paging",
            "probe_live_flags",
            "probe_rmbz",
            "efi_main",
        ] {
            assert!(DOC.contains(site), "inventory must document {site}");
        }
        for row in [
            "| A1 |", "| A2 |", "| A3 |", "| A4 |", "| A5 |", "| A6 |", "| A7 |", "| B1 |",
            "| B2 |", "| B3 |", "| B4 |", "| C1 |", "| C2 |", "| C3 |", "| D1 |", "| D2 |",
            "| D3 |", "| D4 |", "| D5 |", "| D6 |", "| D7 |", "| D8 |", "| D9 |", "| D10 |",
        ] {
            assert!(DOC.contains(row), "inventory must keep row {row}");
        }
        assert_eq!(SYSTEM_TABLE_BOOT_SERVICES_OFF, 96);
        assert_eq!(BOOT_SERVICES_GET_MEMORY_MAP_OFF, 56);
        assert_eq!(BOOT_SERVICES_ALLOCATE_POOL_OFF, 64);
        assert_eq!(BOOT_SERVICES_LOCATE_PROTOCOL_OFF, 320);
        assert_eq!(BOOT_SERVICES_EXIT_BOOT_SERVICES_OFF, 232);
        assert_eq!(GOP_MODE_OFF, 24);
        assert_eq!(GOP_MODE_INFO_OFF, 8);
        assert_eq!(GOP_MODE_SIZE_OF_INFO_OFF, 16);
        assert_eq!(GOP_MODE_FB_BASE_OFF, 24);
        assert_eq!(GOP_MODE_FB_SIZE_OFF, 32);
        assert_eq!(GOP_INFO_MIN, 36);
        assert_eq!(MEMMAP_BUF_LEN, 16384);
        assert_eq!(GET_MAP_MAX_ATTEMPTS, 4);
        assert_eq!(GET_MAP_POOL_SLACK, 4096);
        assert_eq!(STRUCTURAL_FAIL, usize::MAX);
    }

    #[test]
    #[allow(clippy::needless_borrows_for_generic_args)]
    fn live_pt_phys_for_va_resolves_pt_and_fails_closed() {
        // S09 slice2ax (#30 remainder): the future U-map install stub must
        // resolve the live PT through the walker, never a literal. Four
        // plain-array tables chained PML4 -> PDPT -> PD -> PT with the
        // lookup closure over them; PRESENT|WRITABLE entries (0x3), 4 KiB
        // page addrs 0x1000/0x2000/0x3000/0x4000.
        use baseos_kernel::page_table::pte_encode;
        use baseos_kernel::page_table::PageFlags;
        let flags = PageFlags::PRESENT.union(PageFlags::WRITABLE);
        let mut pml4 = [0u64; 512];
        let mut pdpt = [0u64; 512];
        let mut pd = [0u64; 512];
        let pt = [0u64; 512];
        // VA 0x0: PML4[0] -> PDPT, PDPT[0] -> PD, PD[0] -> PT.
        pml4[0] = pte_encode(0x2000, flags);
        pdpt[0] = pte_encode(0x3000, flags);
        pd[0] = pte_encode(0x4000, flags);
        let lookup = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(unsafe { &*(&pml4 as *const [u64; 512]) }),
                0x2000 => Some(unsafe { &*(&pdpt as *const [u64; 512]) }),
                0x3000 => Some(unsafe { &*(&pd as *const [u64; 512]) }),
                0x4000 => Some(unsafe { &*(&pt as *const [u64; 512]) }),
                _ => None,
            }
        };
        // Good path resolves the PT frame (PD[0]'s phys).
        assert_eq!(live_pt_phys_for_va(0x1000, 0x0, &lookup), Some(0x4000));
        // Cleared-PRESENT mid-level refuses (PDPT[1] is zero for VA 0x4000_0000).
        assert_eq!(live_pt_phys_for_va(0x1000, 0x4000_0000, &lookup), None);
        // Lookup miss refuses (PML4 base unresolvable).
        assert_eq!(live_pt_phys_for_va(0x9000, 0x0, &lookup), None);
        // Misaligned PML4 refuses lookup-independently (REVIEW #719 nit):
        // even a lookup that WOULD resolve the misaligned base still gets
        // None via the explicit PAGE_OFFSET_MASK guard (plain-array host
        // lookups ignore alignment, unlike phys_to_table_ptr).
        let lookup_misaligned = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(unsafe { &*(&pml4 as *const [u64; 512]) }),
                0x1001 => Some(unsafe { &*(&pml4 as *const [u64; 512]) }),
                0x2000 => Some(unsafe { &*(&pdpt as *const [u64; 512]) }),
                0x3000 => Some(unsafe { &*(&pd as *const [u64; 512]) }),
                0x4000 => Some(unsafe { &*(&pt as *const [u64; 512]) }),
                _ => None,
            }
        };
        assert_eq!(live_pt_phys_for_va(0x1001, 0x0, &lookup_misaligned), None);
        // Non-canonical VA refuses (0x0000_8000_0000_0000 is the hole start).
        assert_eq!(
            live_pt_phys_for_va(0x1000, 0x0000_8000_0000_0000, &lookup),
            None
        );
        // PS leaf mid-level refuses: PD[0] with PS set is a 2 MiB leaf, not
        // a PT pointer, so walk_step fails closed (fresh tables: the good
        // closure above borrows `pd`, so rebuild instead of mutating).
        let mut pd_ps = [0u64; 512];
        pd_ps[0] = pte_encode(0x4000, flags) | (1 << 7);
        let lookup_ps = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(unsafe { &*(&pml4 as *const [u64; 512]) }),
                0x2000 => Some(unsafe { &*(&pdpt as *const [u64; 512]) }),
                0x3000 => Some(unsafe { &*(&pd_ps as *const [u64; 512]) }),
                0x4000 => Some(unsafe { &*(&pt as *const [u64; 512]) }),
                _ => None,
            }
        };
        assert_eq!(live_pt_phys_for_va(0x1000, 0x0, &lookup_ps), None);
    }

    #[test]
    fn umap_line_pins_exact_shape() {
        // S09 slice2bd (#30): host backstop for the live UMAP diag shape.
        // Slice2be adds `rsn=` between `stage=` and `nxe=`.
        // Slice2bf adds `pd=` (raw PD PTE) after `pt=`.
        // S11 REVIEW #988 finding 1 adds `usplit=` (split leaf's own U/S bit)
        // after `pd=`; the guest writer shares this body, so a format drift
        // fails here.
        let mut out = Vec::new();
        write_umap_line::<core::convert::Infallible>(
            false,
            4,
            0,
            false,
            0x1234_0000,
            0xabcd_0000,
            0x83,
            true,
            &mut |b| {
                out.push(b);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "UMAP ok=0 stage=4 rsn=0 nxe=0 base=0x12340000 pt=0xabcd0000 pd=0x83 usplit=1\n"
        );
    }

    #[test]
    fn ucode_line_and_stage_pin_exact_shape() {
        // S11 #57: the guest writer/stage mapper are shared with the live
        // call site, so a format or stage drift fails here first.
        assert_eq!(ucode_stage(&Ok(0x87)), 0);
        assert_eq!(
            ucode_stage(&Err(UserCodeEntryError::Provenance(
                baseos_kernel::cpu::UserCodeProvenanceError::PdLeafNotPresent
            ))),
            1
        );
        assert_eq!(ucode_stage(&Err(UserCodeEntryError::TableResolveMiss)), 2);
        assert_eq!(
            ucode_stage(&Err(UserCodeEntryError::Map(
                baseos_kernel::cpu::UserCodeMapError::PdLeafNotPresent
            ))),
            3
        );
        let mut out = Vec::new();
        write_ucode_line::<core::convert::Infallible>(
            true,
            0,
            0x1234_0000,
            0x1235_0000,
            0x87,
            &mut |b| {
                out.push(b);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "UCODE ok=1 stage=0 code=0x12340000 stack=0x12350000 pte=0x87\n"
        );
    }

    #[test]
    fn ownedpt_line_pins_exact_shape() {
        // S09 #42 slice3b (board #44): host backstop for the live OWNEDPT
        // gate shape. The guest writer shares this body, so format drift
        // fails here before it can weaken the e2e `OWNEDPT ok=1` pin.
        let mut out = Vec::new();
        write_ownedpt_line::<core::convert::Infallible>(
            OwnedRoot {
                ok: true,
                stage: 0,
                fw_cr3: 0x07f0_1000,
                cr3: 0x0f80_3000,
                pml4: 0x0f80_3000,
                pdpt: 0x0f80_4000,
                pd: 0x0f80_5000,
                rewalk: true,
            },
            &mut |b| {
                out.push(b);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "OWNEDPT ok=1 stage=0 fw=0x7f01000 cr3=0xf803000 pml4=0xf803000 pdpt=0xf804000 pd=0xf805000 re=1\n"
        );
    }

    #[test]
    fn ptdump_line_pins_exact_shape() {
        // S09 slice2bl (#30, REVIEW #749): host backstop for the live
        // PTDUMP probe shape. The guest writer shares this body, so a
        // format drift fails here; the empty probe pins the sentinels
        // (frame/wphys/raw FAIL, lvl 0xFF = no walk).
        let mut out = Vec::new();
        write_ptdump_line::<core::convert::Infallible>(
            PtDump {
                frame: 0x0f80_3000,
                cr3: 0x07f0_1000,
                la57: false,
                wok: true,
                wphys: 0x0f80_3000,
                wflags: 0x3,
                raw: 0x0f80_3003,
                lvl: 0,
                map: true,
                rdok: true,
                rval: 0x0f80_3003,
                fwok: true,
                fraw: 0x0f80_3003,
                flvl: 0,
                awok: true,
                araw: 0x0f80_3003,
                alvl: 0,
                cwok: true,
                craw: 0x0f80_3003,
                clvl: 0,
                pdb: 0x0f80_3000,
                pdi: 111,
            },
            &mut |b| {
                out.push(b);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "PTDUMP frame=0xf803000 cr3=0x7f01000 la57=0 wok=1 wphys=0xf803000 wflags=0x3 raw=0xf803003 lvl=0 map=1 rdok=1 rval=0xf803003 fwok=1 fraw=0xf803003 flvl=0 awok=1 araw=0xf803003 alvl=0 cwok=1 craw=0xf803003 clvl=0 pdb=0xf803000 pdi=111\n"
        );
        let mut out_empty = Vec::new();
        write_ptdump_line::<core::convert::Infallible>(PtDump::empty(), &mut |b| {
            out_empty.push(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            String::from_utf8(out_empty).unwrap(),
            "PTDUMP frame=0xffffffffffffffff cr3=0xffffffffffffffff la57=0 wok=0 wphys=0xffffffffffffffff wflags=0x0 raw=0xffffffffffffffff lvl=255 map=0 rdok=0 rval=0xffffffffffffffff fwok=0 fraw=0xffffffffffffffff flvl=255 awok=0 araw=0xffffffffffffffff alvl=255 cwok=0 craw=0xffffffffffffffff clvl=255 pdb=0xffffffffffffffff pdi=255\n"
        );
    }

    #[test]
    fn trystore_line_pins_exact_shape() {
        // S09 slice2bo (#30, REVIEW #757): host backstop for the bounded
        // try-store probe shape. The guest writer shares this body, so a
        // format drift fails here; the empty probe pins the sentinels.
        // Slice2bq adds `rok=` (REVIEW #761 R2 live emission proof).
        let mut out = Vec::new();
        write_trystore_line::<core::convert::Infallible>(
            TryStore {
                low_fault: false,
                high_fault: true,
                low_code: 0,
                high_code: 7,
                rip_ok: true,
                nmi_present: false,
                mce_present: false,
                idtr_ok: true,
            },
            &mut |b| {
                out.push(b);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "TRYSTORE low=0 high=1 lcode=0x0 hcode=0x7 rok=1\n"
        );
        let mut out_empty = Vec::new();
        write_trystore_line::<core::convert::Infallible>(TryStore::empty(), &mut |b| {
            out_empty.push(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            String::from_utf8(out_empty).unwrap(),
            "TRYSTORE low=0 high=0 lcode=0xffffffffffffffff hcode=0xffffffffffffffff rok=0\n"
        );
    }

    #[test]
    fn trystore_nmi_line_pins_live_readback_shape() {
        // S09 slice2by (#30, REVIEW #781 live proof) + slice2bz (#30, REVIEW
        // #782 finding 1): host backstop for the NMI/MCE + SIDT readback. The
        // guest values come from inside the `lidt` window (live IDTR base +
        // SIDT match as `idtr`), so a writer drift, widened slot, or
        // IDTR/memory skew fails here and in QEMU. Fail-closed: any present
        // bit or idtr mismatch forces ok=0.
        let (lo, hi) = trystore_gate_for(0x1234_5678_9abc_def0, 0x28);
        let mut table = [[0u64; 2]; 32];
        trystore_scratch_init(&mut table, lo, hi);
        let (nmi_p, mce_p) = trystore_nmi_mce_present(&table);
        assert!(!nmi_p && !mce_p);
        // Pure SIDT-match pin: exact base + limit 511 passes, any drift fails.
        assert!(trystore_idtr_matches(0x4000, 511, 0x4000));
        assert!(!trystore_idtr_matches(0x4001, 511, 0x4000));
        assert!(!trystore_idtr_matches(0x4000, 510, 0x4000));
        assert!(!trystore_idtr_matches(0, 511, 0x4000));
        let ts = TryStore {
            low_fault: false,
            high_fault: true,
            low_code: 0,
            high_code: 7,
            rip_ok: true,
            nmi_present: nmi_p,
            mce_present: mce_p,
            idtr_ok: true,
        };
        assert!(ts.nmi_ok());
        let mut out = Vec::new();
        write_trystore_nmi_line::<core::convert::Infallible>(
            ts.nmi_ok(),
            ts.nmi_present,
            ts.mce_present,
            ts.idtr_ok,
            &mut |b| {
                out.push(b);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "TRYSTORE-NMI ok=1 nmi=0 mce=0 idtr=1\n"
        );
        // Corrupted present bit forces fail-closed.
        table[2][0] |= 1 << 47;
        let (nmi_p2, mce_p2) = trystore_nmi_mce_present(&table);
        assert!(nmi_p2 && !mce_p2);
        let ts2 = TryStore {
            low_fault: false,
            high_fault: true,
            low_code: 0,
            high_code: 7,
            rip_ok: true,
            nmi_present: nmi_p2,
            mce_present: mce_p2,
            idtr_ok: true,
        };
        assert!(!ts2.nmi_ok());
        let mut out2 = Vec::new();
        write_trystore_nmi_line::<core::convert::Infallible>(
            ts2.nmi_ok(),
            ts2.nmi_present,
            ts2.mce_present,
            ts2.idtr_ok,
            &mut |b| {
                out2.push(b);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out2).unwrap(),
            "TRYSTORE-NMI ok=0 nmi=1 mce=0 idtr=1\n"
        );
        // IDTR mismatch forces fail-closed even with clear present bits.
        let ts3 = TryStore {
            low_fault: false,
            high_fault: true,
            low_code: 0,
            high_code: 7,
            rip_ok: true,
            nmi_present: false,
            mce_present: false,
            idtr_ok: false,
        };
        assert!(!ts3.nmi_ok());
        let mut out3 = Vec::new();
        write_trystore_nmi_line::<core::convert::Infallible>(
            ts3.nmi_ok(),
            ts3.nmi_present,
            ts3.mce_present,
            ts3.idtr_ok,
            &mut |b| {
                out3.push(b);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out3).unwrap(),
            "TRYSTORE-NMI ok=0 nmi=0 mce=0 idtr=0\n"
        );
        // Empty probe is fail-closed on the NMI gate too.
        assert!(!TryStore::empty().nmi_ok());
    }

    #[test]
    fn trystore_live_resolver_pins_fail_closed_branches() {
        // S09 slice2ca (#30, REVIEW #782 finding 2): the guest `unsafe`
        // live-base deref is cfg(not(test)), so host tests pin the pure
        // branch decision instead. Only (true, Some(clear)) reads clear;
        // every other combination fails closed to (true, true) unread.
        let (lo, hi) = trystore_gate_for(0x1234_5678_9abc_def0, 0x28);
        let mut clear = [[0u64; 2]; 32];
        trystore_scratch_init(&mut clear, lo, hi);
        assert_eq!(
            trystore_resolve_live_nmi_mce(true, Some(&clear)),
            (false, false)
        );
        let mut corrupt = clear;
        corrupt[18][0] |= 1 << 47;
        assert_eq!(
            trystore_resolve_live_nmi_mce(true, Some(&corrupt)),
            (false, true)
        );
        // NMI-only present must read slot 2 independently (not just slot
        // 18): proves the resolver reads both present bits, and guards
        // against a regression that hard-codes the MCE arm.
        let mut nmi_only = clear;
        nmi_only[2][0] |= 1 << 47;
        assert_eq!(
            trystore_resolve_live_nmi_mce(true, Some(&nmi_only)),
            (true, false)
        );
        // Both-present arm REMOVED per REVIEW #789 (was REVIEW #787 doc-only:
        // value-identical to the fail-closed default, so a constant-(true,
        // true) mutant passed — zero discriminating power). Load-bearing
        // read arms remain clear (false, false), MCE-only (false, true),
        // and NMI-only (true, false) above.
        // Mutant-kill pin per REVIEW #797 (S09 slice2ce): a regressed
        // resolver returning constant (true, true) — value-identical to the
        // fail-closed default — MUST fail the three read arms above. Each
        // `assert_ne!` below fails red on exactly that mutant, so the suite
        // carries discriminating power on the read path (the deleted
        // both-present arm was the only zero-power arm).
        let fail_closed_default = (true, true);
        assert_ne!(
            trystore_resolve_live_nmi_mce(true, Some(&clear)),
            fail_closed_default
        );
        assert_ne!(
            trystore_resolve_live_nmi_mce(true, Some(&corrupt)),
            fail_closed_default
        );
        assert_ne!(
            trystore_resolve_live_nmi_mce(true, Some(&nmi_only)),
            fail_closed_default
        );
        // Mismatch with a table present must NOT read: fail-closed.
        assert_eq!(
            trystore_resolve_live_nmi_mce(false, Some(&clear)),
            (true, true)
        );
        // No table must fail closed even when idtr claims ok.
        assert_eq!(trystore_resolve_live_nmi_mce(true, None), (true, true));
        assert_eq!(trystore_resolve_live_nmi_mce(false, None), (true, true));
    }

    #[test]
    fn trystore_call_site_owns_live_table_deref_safety() {
        // S09 #31g (#39, REVIEW #787 boundary / slice2cc): deref safety at the
        // live NMI/MCE branch is owned by the CALLER guard, not the resolver.
        // The live-table deref and the `Some(live_table)` read must sit inside
        // the `if idtr_ok` true-arm (which binds the SIDT-verified base+limit),
        // and NO call site may ever pass a table while `idtr_ok` is false --
        // that would reach the resolver's `(false, Some)` defense-in-depth arm,
        // which the live path must never exercise. Host cannot run the
        // cfg(not(test)) deref, so pin the call-site structure source-side.
        // NOTE: needles via concat so this test's own source cannot self-match
        // them through `include_str!`.
        const SRC: &str = include_str!("main.rs");
        let guard = SRC
            .find(concat!("let (nmi_present, mce_present) = if ", "idtr_ok {"))
            .expect("the NMI/MCE branch must open on the `if idtr_ok` guard");
        let deref = SRC
            .find(concat!(
                "let live_table = &*(live_base as *const ",
                "[[u64; 2]; 32]);"
            ))
            .expect("the guarded arm must bind the live table from the SIDT base");
        let some_call = SRC
            .find(concat!(
                "trystore_resolve_live_nmi_mce",
                "(true, Some(live_table))"
            ))
            .expect("the guarded arm must resolve with the bound live table");
        let else_call = SRC
            .find(concat!("trystore_resolve_live_nmi_mce", "(false, None)"))
            .expect("the fail-closed arm must pass no table");
        assert!(
            guard < deref,
            "live-table deref must follow the idtr_ok guard"
        );
        assert!(
            deref < some_call,
            "the resolver must receive the bound table"
        );
        assert!(
            some_call < else_call,
            "the Some arm must precede the fail-closed else arm"
        );
        // The read must be in the true-arm: no `else` may split the guard from
        // the Some call (a future reorder would make the deref reachable with
        // idtr_ok == false while still passing the ordering asserts above).
        assert!(
            !SRC[guard..some_call].contains("else"),
            "the live-table read must stay in the idtr_ok true-arm"
        );
        // The whole point of #39: the resolver's `(false, Some)` arm is
        // defense-in-depth and must be reached ONLY by the deliberate
        // pure-resolver host test, never by the live call site. Exactly one
        // such call exists in the file, and it must sit after the live else
        // arm -- i.e. in test code, not inside `try_store_probe`.
        let false_some = concat!("trystore_resolve_live_nmi_mce", "(false, Some(");
        assert_eq!(
            SRC.matches(false_some).count(),
            1,
            "only the pure-resolver host test may pass Some(_) with idtr_ok false"
        );
        assert!(
            SRC.find(false_some)
                .expect("count check guarantees presence")
                > else_call,
            "the (false, Some) arm must not appear at the live call site"
        );
        // REVIEW #857 non-blocking nit: the count==1 + after-else checks
        // alone would also pass if a future edit REMOVED the pure-resolver
        // test's `(false, Some(` and added a live one later in the file.
        // Scope the single occurrence to the `mod tests` region so it can
        // only be the deliberate unit test, never production code.
        // NOTE: needle via concat so this test's own source cannot self-match.
        assert!(
            SRC.find(false_some)
                .expect("count check guarantees presence")
                > SRC
                    .find(concat!("mod ", "tests {"))
                    .expect("test module present"),
            "the (false, Some) arm must sit inside the test module"
        );
    }

    #[test]
    fn trystore_rip_decode_pins_mov_encoding() {
        // S09 slice2bq (#30, REVIEW #761 R2): the fault-RIP byte decode
        // accepts exactly `mov [rdi], rax` (48 89 07) and rejects any
        // mismatch — the pure half of the live emission proof.
        assert!(trystore_rip_ok([0x48, 0x89, 0x07]));
        assert!(!trystore_rip_ok([0x48, 0x89, 0x06]));
        assert!(!trystore_rip_ok([0x90, 0x90, 0x90]));
        assert!(!trystore_rip_ok([0x00, 0x00, 0x00]));
        assert_eq!(TRYSTORE_PROBE_BYTES, [0x48, 0x89, 0x07]);
    }

    #[test]
    #[allow(clippy::needless_borrows_for_generic_args)]
    fn trystore_rip_guard_refuses_bogus_rip() {
        // S09 slice2br (#30, REVIEW #763 decode-guard): the post-restore
        // decode must refuse a corrupted `r12` without touching memory.
        // Four plain-array tables map exactly VA page 0x0 (PML4 -> PDPT ->
        // PD -> PT, PT[0] leaf PRESENT); anything else refuses.
        use baseos_kernel::page_table::pte_encode;
        use baseos_kernel::page_table::PageFlags;
        let flags = PageFlags::PRESENT.union(PageFlags::WRITABLE);
        let mut pml4 = [0u64; 512];
        let mut pdpt = [0u64; 512];
        let mut pd = [0u64; 512];
        let mut pt = [0u64; 512];
        pml4[0] = pte_encode(0x2000, flags);
        pdpt[0] = pte_encode(0x3000, flags);
        pd[0] = pte_encode(0x4000, flags);
        pt[0] = pte_encode(0x5000, flags);
        let lookup = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(unsafe { &*(&pml4 as *const [u64; 512]) }),
                0x2000 => Some(unsafe { &*(&pdpt as *const [u64; 512]) }),
                0x3000 => Some(unsafe { &*(&pd as *const [u64; 512]) }),
                0x4000 => Some(unsafe { &*(&pt as *const [u64; 512]) }),
                _ => None,
            }
        };
        // Mapped nonzero RIP (whole 3-byte window inside page 0) passes.
        // Note VA page 0 is mapped here, but RIP 0 still refuses (null
        // check runs before the walk — address 0 is never read).
        assert!(trystore_rip_walk_ok(
            0x1000,
            0x100,
            ReservedMode::PERMISSIVE,
            &lookup
        ));
        assert!(trystore_rip_walk_ok(
            0x1000,
            0xFFD,
            ReservedMode::PERMISSIVE,
            &lookup
        ));
        // Null RIP refuses even though page 0 is mapped (no read of addr 0).
        assert!(!trystore_rip_walk_ok(
            0x1000,
            0x0,
            ReservedMode::PERMISSIVE,
            |_| None
        ));
        assert!(!trystore_rip_walk_ok(
            0x1000,
            0,
            ReservedMode::PERMISSIVE,
            &lookup
        ));
        // Unmapped VA refuses (lookup miss / cleared PRESENT at PML4[1]).
        assert!(!trystore_rip_walk_ok(
            0x1000,
            0x4000_0000,
            ReservedMode::PERMISSIVE,
            &lookup
        ));
        // Page-boundary straddle refuses: 0xFFF + 2 lands in unmapped page 1.
        assert!(!trystore_rip_walk_ok(
            0x1000,
            0xFFF,
            ReservedMode::PERMISSIVE,
            &lookup
        ));
        // Non-canonical VA refuses.
        assert!(!trystore_rip_walk_ok(
            0x1000,
            0x0000_8000_0000_0000,
            ReservedMode::PERMISSIVE,
            &lookup
        ));
    }

    #[test]
    #[allow(clippy::needless_borrows_for_generic_args)]
    fn trystore_rip_guard_refuses_address_wrap() {
        // S09 slice2bu (#30): the 3-byte window must not wrap past
        // `u64::MAX`. Four tables map exactly the top VA page
        // (PML4[511] -> PDPT[511] -> PD[511] -> PT[511] leaf PRESENT);
        // VA page 0 stays unmapped. Under the old `saturating_add(2)`
        // guard, `rip = MAX-1` checked the top page twice and passed,
        // while the guest's `(rip+2)` wrapped to page 0 and faulted
        // outside the catcher. `checked_add` refuses the wrap instead.
        use baseos_kernel::page_table::pte_encode;
        use baseos_kernel::page_table::PageFlags;
        let flags = PageFlags::PRESENT.union(PageFlags::WRITABLE);
        let mut pml4 = [0u64; 512];
        let mut pdpt = [0u64; 512];
        let mut pd = [0u64; 512];
        let mut pt = [0u64; 512];
        pml4[511] = pte_encode(0x2000, flags);
        pdpt[511] = pte_encode(0x3000, flags);
        pd[511] = pte_encode(0x4000, flags);
        pt[511] = pte_encode(0x5000, flags);
        let lookup = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(unsafe { &*(&pml4 as *const [u64; 512]) }),
                0x2000 => Some(unsafe { &*(&pdpt as *const [u64; 512]) }),
                0x3000 => Some(unsafe { &*(&pd as *const [u64; 512]) }),
                0x4000 => Some(unsafe { &*(&pt as *const [u64; 512]) }),
                _ => None,
            }
        };
        // Whole window inside the top page passes (no wrap).
        assert!(trystore_rip_walk_ok(
            0x1000,
            0xffff_ffff_ffff_fffd,
            ReservedMode::PERMISSIVE,
            &lookup
        ));
        // Wrap past u64::MAX refuses even though the saturated tail
        // (same top page) is mapped — the guest would read page 0.
        assert!(!trystore_rip_walk_ok(
            0x1000,
            0xffff_ffff_ffff_fffe,
            ReservedMode::PERMISSIVE,
            &lookup
        ));
        assert!(!trystore_rip_walk_ok(
            0x1000,
            0xffff_ffff_ffff_ffff,
            ReservedMode::PERMISSIVE,
            &lookup
        ));
    }

    #[test]
    fn trystore_rip_guard_refuses_reserved_bit_leaf() {
        // S09 #31d / #36 (closes REVIEW #765 residual 1): the decode guard
        // now applies the reserved audit with live mode pins. A PRESENT leaf
        // carrying `NO_EXEC` with `NXE=0` (or PK bits with `PKE=0`) fails to
        // `rok=0` instead of passing the guard and then `#PF`ing (RSVD) on
        // the volatile read.
        use baseos_kernel::page_table::pte_encode;
        use baseos_kernel::page_table::walk_full_leaf_raw;
        use baseos_kernel::page_table::PageFlags;
        let flags = PageFlags::PRESENT
            .union(PageFlags::WRITABLE)
            .union(PageFlags::NO_EXEC);
        let mut pml4 = [0u64; 512];
        let mut pdpt = [0u64; 512];
        let mut pd = [0u64; 512];
        let mut pt = [0u64; 512];
        pml4[0] = pte_encode(0x2000, flags);
        pdpt[0] = pte_encode(0x3000, flags);
        pd[0] = pte_encode(0x4000, flags);
        // Plant both reserved-class bits: NX (63) and PK bit 59.
        pt[0] = pte_encode(0x5000, flags) | (1 << 59);
        let lookup = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(unsafe { &*(&pml4 as *const [u64; 512]) }),
                0x2000 => Some(unsafe { &*(&pdpt as *const [u64; 512]) }),
                0x3000 => Some(unsafe { &*(&pd as *const [u64; 512]) }),
                0x4000 => Some(unsafe { &*(&pt as *const [u64; 512]) }),
                _ => None,
            }
        };
        // Permissive mode passes: leaf is present and canonical.
        assert!(trystore_rip_walk_ok(
            0x1000,
            0x100,
            ReservedMode::PERMISSIVE,
            lookup
        ));
        let (_phys, raw, level) = walk_full_leaf_raw(0x1000, 0x100, lookup).unwrap();
        assert_eq!(level, 0);
        // NX class: violation exactly when NXE=0, guard refuses.
        let nx_off = ReservedMode::new(52, false, true);
        assert!(pte_reserved_violation(raw, level, nx_off));
        assert!(!trystore_rip_walk_ok(0x1000, 0x100, nx_off, lookup));
        // PK class: violation exactly when PKE=0, guard refuses.
        let pke_off = ReservedMode::new(52, true, false);
        assert!(pte_reserved_violation(raw, level, pke_off));
        assert!(!trystore_rip_walk_ok(0x1000, 0x100, pke_off, lookup));
    }

    #[test]
    fn trystore_gate_pins_present_interrupt_gate() {
        // S09 slice2bo (#30): the scratch-IDT entry must be a present DPL0
        // 64-bit interrupt gate for the stub handler with the caller CS.
        let (lo, hi) = trystore_gate_for(0x1234_5678_9abc_def0, 0x28);
        assert_eq!(lo & 0xffff, 0xdef0);
        assert_eq!((lo >> 16) & 0xffff, 0x28);
        assert_eq!((lo >> 32) & 0xff, 0);
        assert_eq!((lo >> 40) & 0xff, 0x8e);
        assert_eq!((lo >> 48) & 0xffff, 0x9abc);
        assert_eq!(hi & 0xffff_ffff, 0x1234_5678);
        assert_eq!(hi >> 32, 0);
        // Present bit + type 0xE + DPL 0 round-trip exactly.
        assert_ne!(lo & (1 << 47), 0);
        assert_eq!((lo >> 40) & 0xf, 0xe);
        assert_eq!((lo >> 45) & 0x3, 0);
    }

    #[test]
    fn trystore_scratch_idt_fields_only_vector14_nmi_mce_fail_loud() {
        // S09 slice2bx (#30, REVIEW #777 finding 1): run the exact guest
        // initializer on a simulated table, then pin its observable shape.
        // NMI (vector 2) and machine-check (vector 18) stay non-present, so
        // an in-window NMI/MCE triple-faults loudly instead of running a
        // stale firmware handler. A future widening (extra present slot)
        // fails here because every non-14 slot is asserted clear.
        const PRESENT_BIT: u64 = 1 << 47;
        let (lo, hi) = trystore_gate_for(0x1234_5678_9abc_def0, 0x28);
        let mut table = [[0u64; 2]; 32];
        // Fill with nonzero first so the zeroing is observed, not assumed.
        for entry in table.iter_mut() {
            *entry = [u64::MAX, u64::MAX];
        }
        trystore_scratch_init(&mut table, lo, hi);
        // NMI + MCE slots specifically (the non-maskable TOCTOU pair).
        for slot in [2usize, 18usize] {
            assert_eq!(table[slot][0] & PRESENT_BIT, 0);
            assert_eq!(table[slot], [0, 0]);
        }
        // The installed vector-14 gate is present (companion pin to
        // `trystore_gate_pins_present_interrupt_gate`).
        assert_eq!(table[14], [lo, hi]);
        assert_ne!(table[14][0] & PRESENT_BIT, 0);
        assert_eq!(hi & 0xffff_ffff, 0x1234_5678);
        // Every non-14 slot shares the zero shape.
        for (idx, entry) in table.iter().enumerate() {
            if idx == 14 {
                continue;
            }
            assert_eq!(*entry, [0, 0], "slot {idx} must stay non-present");
        }
    }

    #[test]
    fn nmi_scratch_init_leaves_every_slot_non_present() {
        // S09 #31c/#35: the NMI-mode initializer differs from the try-store
        // one — it installs NO present gate, so vector 2 (NMI) is itself
        // non-present and the NMI routes #GP(13) -> #DF(8) -> triple fault.
        const PRESENT_BIT: u64 = 1 << 47;
        let mut table = [[u64::MAX; 2]; 32];
        nmi_scratch_init(&mut table);
        for (idx, entry) in table.iter().enumerate() {
            assert_eq!(*entry, [0, 0], "slot {idx} must be zeroed");
            assert_eq!(entry[0] & PRESENT_BIT, 0, "slot {idx} must be non-present");
        }
        // Explicitly the NMI vector, the README-visible claim.
        assert_eq!(table[2], [0, 0]);
    }

    #[test]
    fn apic_base_addr_masks_low_flags() {
        // S09 #31c/#35: AE (bit 11) and EXTD (bit 10) must never leak into
        // the MMIO base; the default QEMU LAPIC base stays 0xFEE00000. The
        // mask keeps bits 12..=35 only.
        assert_eq!(apic_base_addr(0xFEE0_0000), 0xFEE0_0000);
        assert_eq!(apic_base_addr(0xFEE0_0000 | APIC_BASE_AE_BIT), 0xFEE0_0000);
        assert_eq!(
            apic_base_addr(0xFEE0_0000 | APIC_BASE_AE_BIT | APIC_BASE_EXTD_BIT),
            0xFEE0_0000
        );
        assert_eq!(apic_base_addr(u64::MAX), APIC_BASE_ADDR_MASK);
        assert_eq!(APIC_BASE_ADDR_MASK, 0x0000_000F_FFFF_F000);
        assert_eq!(IA32_APIC_BASE_MSR, 0x1B);
    }

    #[test]
    fn apic_preflight_requires_xapic_enabled_mapped() {
        // S09 #31c/#35, REVIEW #862 mitigation 2: every gate must hold. Any
        // single miss (no APIC, AE=0, x2APIC EXTD=1, MMIO unmapped) fails
        // closed so a setup fault cannot masquerade as an NMI proof.
        assert!(apic_preflight_ok(true, true, false, true));
        assert!(!apic_preflight_ok(false, true, false, true));
        assert!(!apic_preflight_ok(true, false, false, true));
        assert!(!apic_preflight_ok(true, true, true, true));
        assert!(!apic_preflight_ok(true, true, false, false));
    }

    #[test]
    fn apic_nmi_self_ipi_icr_pins_exact_bits() {
        // S09 #31c/#35: delivery mode NMI ([10:8]=0b100 = 0x400) with the
        // destination shorthand self ([19:18]=0b01 = 0x4_0000) => 0x4_0400.
        // QEMU's apic_deliver() reads exactly these fields from ICR low and
        // raises CPU_INTERRUPT_NMI, which vectors through slot 2.
        assert_eq!(apic_nmi_self_ipi_icr(), 0x0004_0400);
        assert_eq!(apic_nmi_self_ipi_icr() & 0xff, 0);
        assert_eq!(APIC_ICR_LOW_OFFSET, 0x300);
        assert_eq!((apic_nmi_self_ipi_icr() >> 8) & 0b111, 0b100);
        assert_eq!((apic_nmi_self_ipi_icr() >> 18) & 0b11, 0b01);
    }

    #[test]
    fn nmi_preflight_line_pins_exact_shape() {
        // S09 #31c/#35: host backstop for the preflight line. The guest
        // writer shares this body, and the QEMU gate hard-requires the green
        // shape, so a format drift fails here AND e2e.
        let mut out = Vec::new();
        write_nmi_preflight_line::<core::convert::Infallible>(
            true,
            true,
            true,
            false,
            true,
            &mut |b| {
                out.push(b);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "NMI-PREFLIGHT ok=1 apic=1 ae=1 extd=0 map=1\n"
        );
        // Fail-closed shape: a bad preflight prints ok=0 with the raw fields.
        let mut out = Vec::new();
        write_nmi_preflight_line::<core::convert::Infallible>(
            false,
            true,
            false,
            false,
            true,
            &mut |b| {
                out.push(b);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "NMI-PREFLIGHT ok=0 apic=1 ae=0 extd=0 map=1\n"
        );
    }

    #[test]
    fn nmi_armed_line_pins_exact_shape() {
        // S09 #31c/#35, REVIEW #862 mitigation 4: the host oracle requires
        // this exact marker on the wire before the fault.
        let mut out = Vec::new();
        write_nmi_armed_line::<core::convert::Infallible>(&mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "NMI-ARMED ok=1\n");
    }

    #[test]
    fn allocor_line_pins_exact_shape() {
        // S09 slice2bp (#30, REVIEW #757 step 2): host backstop for the
        // BootInfo alloc-order correlation line. The guest writer shares
        // this body, so a format drift fails here.
        let mut out = Vec::new();
        write_allocor_line::<core::convert::Infallible>(
            AllocOrder {
                regions: 98,
                usable: 0xce94000,
                free: 52869,
                mspans: 8,
                fspans: 8,
                frame: 0x4000,
                sbase: 0xde14000,
            },
            &mut |b| {
                out.push(b);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "ALLOCOR regions=98 usable=0xce94000 free=52869 mspans=8 fspans=8 frame=0x4000 sbase=0xde14000\n"
        );
        let mut out_empty = Vec::new();
        write_allocor_line::<core::convert::Infallible>(AllocOrder::empty(), &mut |b| {
            out_empty.push(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            String::from_utf8(out_empty).unwrap(),
            "ALLOCOR regions=0 usable=0x0 free=0 mspans=0 fspans=0 frame=0xffffffffffffffff sbase=0xffffffffffffffff\n"
        );
    }

    #[test]
    fn allocor_snapshot_reports_boot_map_without_mutating() {
        // S09 slice2bp (#30): the snapshot is a pure view — region count
        // matches the map length, free pages match the caller's allocator,
        // and the passed-through frame/sbase ride untouched. S09 #42
        // slice3c (board #45): the snapshot now reads the shared allocator,
        // so the "without mutating" clause pins that read is side-effect
        // free on the boot-thread state.
        use baseos_boot_info::{BootInfo, MemoryKind, MemoryRegion};
        let mut boot = BootInfo::new();
        assert!(boot.push_region(MemoryRegion::new(0x1000, 4, MemoryKind::Usable)));
        assert!(boot.push_region(MemoryRegion::new(0x100000, 16, MemoryKind::Usable)));
        let alloc = FrameAllocator::from_boot_info(&boot);
        let before = (alloc.free_pages(), alloc.free_span_count(), alloc.cursor());
        let ao = alloc_order_snapshot(&boot, &alloc, 0x4000, 0xde14000);
        assert_eq!(ao.regions, 2);
        assert_eq!(ao.usable, 20 * 4096);
        assert_eq!(ao.free, 20);
        assert_eq!(ao.mspans, 2);
        assert_eq!(ao.fspans, 2);
        assert_eq!(ao.frame, 0x4000);
        assert_eq!(ao.sbase, 0xde14000);
        assert_eq!(
            (alloc.free_pages(), alloc.free_span_count(), alloc.cursor()),
            before,
            "the snapshot must not consume frames or move the cursor"
        );
        // Valid-empty header: empty map view, usable 0, zero free.
        let empty = BootInfo::new();
        let alloc_empty = FrameAllocator::from_boot_info(&empty);
        let ao_empty = alloc_order_snapshot(
            &empty,
            &alloc_empty,
            STRUCTURAL_FAIL as u64,
            STRUCTURAL_FAIL as u64,
        );
        assert_eq!(ao_empty.regions, 0);
        assert_eq!(ao_empty.usable, 0);
        assert_eq!(ao_empty.free, 0);
    }

    #[test]
    fn threaded_allocator_keeps_live_phase_frames_disjoint() {
        // S09 #42 slice3c (board #45): the guest relies on ONE allocator
        // across phases. Model the real successful path: 4 stack frames +
        // 3 owned-root chain frames + 1 split PT stay live, while the
        // try-store probe allocates AND frees its frame. Pin that no later
        // phase receives a frame an earlier phase still owns. The contrast
        // below shows exactly the hazard the old per-phase re-derivation
        // had: a fresh `from_boot_info` view forgets every live allocation
        // and re-issues the first frame.
        use baseos_boot_info::{BootInfo, MemoryKind, MemoryRegion};
        let mut boot = BootInfo::new();
        assert!(boot.push_region(MemoryRegion::new(0x4000, 16, MemoryKind::Usable)));
        let mut alloc = FrameAllocator::from_boot_info(&boot);
        let stack = alloc.alloc(4).expect("stack frames");
        let pml4 = alloc.alloc(1).expect("root PML4");
        let pdpt = alloc.alloc(1).expect("root PDPT");
        let pd = alloc.alloc(1).expect("root PD");
        let split_pt = alloc.alloc(1).expect("split PT");
        let probe = alloc.alloc(1).expect("try-store frame");
        alloc.free(probe, 1).expect("try-store frame returns");
        let frames = [
            stack,
            stack + 0x1000,
            stack + 0x2000,
            stack + 0x3000,
            pml4,
            pdpt,
            pd,
            split_pt,
        ];
        for i in 0..frames.len() {
            for j in (i + 1)..frames.len() {
                assert_ne!(
                    frames[i], frames[j],
                    "live phase frames must be pairwise disjoint"
                );
            }
        }
        assert_eq!(alloc.free_pages(), 8);
        assert!(
            !frames.contains(&probe),
            "try-store frame must be returned, not counted live"
        );
        // Pre-#45 wiring: each phase built its own allocator, so the
        // try-store phase could be handed the live root PML4 again.
        let mut re_derived = FrameAllocator::from_boot_info(&boot);
        assert_eq!(re_derived.alloc(4), Some(stack));
        assert!(frames.contains(&stack));
        // Source pin: `efi_main` constructs the allocator exactly once and
        // threads it to the frame-retaining phases (`&mut`) and the
        // read-only snapshot (`&`). Needles via concat so this test's own
        // source cannot self-match through `include_str!`.
        const SRC: &str = include_str!("main.rs");
        assert_eq!(
            SRC.matches(concat!("FrameAllocator::", "from_boot_info(&info)"))
                .count(),
            1,
            "post-EBS phases must share one boot-thread allocator"
        );
        assert!(SRC.contains(concat!(
            "install_user_stack_mapping_diag(",
            "&info, &mut alloc)"
        )));
        assert!(SRC.contains(concat!("try_store_probe(", "&info, &mut alloc)")));
        assert!(SRC.contains(concat!("alloc_order_snapshot(", "&info, &alloc,")));
    }

    #[test]
    fn trystore_skip_len_matches_mov_store() {
        // S09 slice2bo (#30): the stub skips exactly one
        // `mov [rdi], rax` (REX.W + 0x89 + ModRM [rdi] = 3 bytes). If the
        // probe store instruction ever changes, this const and the
        // `addq $3` in `baseos_trystore_pf` must change together.
        assert_eq!(TRYSTORE_SKIP_LEN, 3);
    }

    #[test]
    #[allow(clippy::needless_borrows_for_generic_args)]
    fn live_pd_pte_for_va_splits_ps_vs_present() {
        // S09 slice2bf (#30): `pd=` must split the rsn=7 bucket into
        // PS-leaf vs cleared-PRESENT vs table-pointer.
        use baseos_kernel::page_table::pte_encode;
        use baseos_kernel::page_table::PageFlags;
        use baseos_kernel::page_table::PTE_PS_BIT;
        let flags = PageFlags::PRESENT.union(PageFlags::WRITABLE);
        let mut pml4 = [0u64; 512];
        let mut pdpt = [0u64; 512];
        let mut pd = [0u64; 512];
        pml4[0] = pte_encode(0x2000, flags);
        pdpt[0] = pte_encode(0x3000, flags);
        pd[0] = pte_encode(0x4000, flags);
        // Table pointer: PRESENT set, PS clear.
        let raw = {
            let lookup = |base: u64| -> Option<&[u64; 512]> {
                match base {
                    0x1000 => Some(unsafe { &*(&pml4 as *const [u64; 512]) }),
                    0x2000 => Some(unsafe { &*(&pdpt as *const [u64; 512]) }),
                    0x3000 => Some(unsafe { &*(&pd as *const [u64; 512]) }),
                    _ => None,
                }
            };
            live_pd_pte_for_va(0x1000, 0x0, &lookup).unwrap()
        };
        assert_eq!(raw & 1, 1);
        assert_eq!(raw & PTE_PS_BIT, 0);
        // 2 MiB PS leaf: PS set.
        pd[0] = pte_encode(0x20_0000, flags) | PTE_PS_BIT;
        let raw_ps = {
            let lookup = |base: u64| -> Option<&[u64; 512]> {
                match base {
                    0x1000 => Some(unsafe { &*(&pml4 as *const [u64; 512]) }),
                    0x2000 => Some(unsafe { &*(&pdpt as *const [u64; 512]) }),
                    0x3000 => Some(unsafe { &*(&pd as *const [u64; 512]) }),
                    _ => None,
                }
            };
            live_pd_pte_for_va(0x1000, 0x0, &lookup).unwrap()
        };
        assert_ne!(raw_ps & PTE_PS_BIT, 0);
        // Cleared PRESENT: bit 0 clear.
        pd[0] &= !1;
        let raw_np = {
            let lookup = |base: u64| -> Option<&[u64; 512]> {
                match base {
                    0x1000 => Some(unsafe { &*(&pml4 as *const [u64; 512]) }),
                    0x2000 => Some(unsafe { &*(&pdpt as *const [u64; 512]) }),
                    0x3000 => Some(unsafe { &*(&pd as *const [u64; 512]) }),
                    _ => None,
                }
            };
            live_pd_pte_for_va(0x1000, 0x0, &lookup).unwrap()
        };
        assert_eq!(raw_np & 1, 0);
        // Upper miss: unmapped PDPT base.
        let mut pml4_miss = [0u64; 512];
        pml4_miss[0] = pte_encode(0x5000, flags);
        let lookup_miss = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(unsafe { &*(&pml4_miss as *const [u64; 512]) }),
                _ => None,
            }
        };
        assert_eq!(live_pd_pte_for_va(0x1000, 0x0, &lookup_miss), None);
    }

    #[test]
    #[allow(clippy::needless_borrows_for_generic_args)]
    fn live_pt_resolve_detail_splits_stage2_reason() {
        // S09 slice2be (#30): `rsn` must distinguish the PT-resolve
        // sub-causes (bounds-gate miss vs PRESENT/PS step vs alignment).
        use baseos_kernel::page_table::pte_encode;
        use baseos_kernel::page_table::PageFlags;
        let flags = PageFlags::PRESENT.union(PageFlags::WRITABLE);
        let mut pml4 = [0u64; 512];
        let mut pdpt = [0u64; 512];
        let mut pd = [0u64; 512];
        let pt = [0u64; 512];
        pml4[0] = pte_encode(0x2000, flags);
        pdpt[0] = pte_encode(0x3000, flags);
        pd[0] = pte_encode(0x4000, flags);
        let lookup = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(unsafe { &*(&pml4 as *const [u64; 512]) }),
                0x2000 => Some(unsafe { &*(&pdpt as *const [u64; 512]) }),
                0x3000 => Some(unsafe { &*(&pd as *const [u64; 512]) }),
                0x4000 => Some(unsafe { &*(&pt as *const [u64; 512]) }),
                _ => None,
            }
        };
        assert_eq!(
            live_pt_resolve_detail(0x1000, 0x0, &lookup),
            (Some(0x4000), 0)
        );
        assert_eq!(live_pt_resolve_detail(0x1001, 0x0, &lookup).1, 1);
        assert_eq!(live_pt_resolve_detail(0x9000, 0x0, &lookup).1, 2);
        // Cleared-PRESENT PDPT step for VA 0x4000_0000 is rsn=5
        // (PML4[0] present, PDPT[1] zero).
        assert_eq!(live_pt_resolve_detail(0x1000, 0x4000_0000, &lookup).1, 5);
        // PDPT lookup miss: point PML4[0] at an unmapped table base.
        let mut pml4_miss = [0u64; 512];
        pml4_miss[0] = pte_encode(0x5000, flags);
        let lookup_miss = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(unsafe { &*(&pml4_miss as *const [u64; 512]) }),
                _ => None,
            }
        };
        assert_eq!(live_pt_resolve_detail(0x1000, 0x0, &lookup_miss).1, 4);
        // PD step with PS set (2 MiB leaf suspect) is rsn=7.
        let mut pd_ps = [0u64; 512];
        pd_ps[0] = pte_encode(0x4000, flags) | (1 << 7);
        let lookup_ps = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(unsafe { &*(&pml4 as *const [u64; 512]) }),
                0x2000 => Some(unsafe { &*(&pdpt as *const [u64; 512]) }),
                0x3000 => Some(unsafe { &*(&pd_ps as *const [u64; 512]) }),
                0x4000 => Some(unsafe { &*(&pt as *const [u64; 512]) }),
                _ => None,
            }
        };
        assert_eq!(live_pt_resolve_detail(0x1000, 0x0, &lookup_ps).1, 7);
        // Non-canonical VA is rsn=8.
        assert_eq!(
            live_pt_resolve_detail(0x1000, 0x0000_8000_0000_0000, &lookup).1,
            8
        );
    }

    #[test]
    #[allow(clippy::needless_borrows_for_generic_args)]
    fn split_swap_preserves_user_scoping_and_pd_encoding() {
        // S09 slice2bi (#30, REVIEW #743 risks 3+5; REVIEW #745 risks 3+4;
        // S11 #57): split preserves flags with USER=0 everywhere; PD swap
        // keeps PRESENT+W and sets USER (x86 needs U/S=1 at every level for
        // CPL3), drops PS/G/A/D, keeps PCD/PWT, preserves leaf NX; the bound
        // install then sets USER+NX on exactly the 4 stack slots.
        use baseos_kernel::page_table::pte_encode;
        use baseos_kernel::page_table::PageFlags;
        use baseos_kernel::page_table::PTE_PS_BIT;
        let flags = PageFlags::PRESENT.union(PageFlags::WRITABLE);
        // Live shape 0xde000e3: P+W+A+D+PS at 2M base 0xde00000.
        let leaf = pte_encode(0xde00_0000, flags) | PTE_PS_BIT | (1 << 5) | (1 << 6);
        let mut pt = [0u64; 512];
        let base = split_2m_leaf_fill(leaf, &mut pt).expect("live leaf must split");
        assert_eq!(base, 0xde00_0000);
        // USER scoping: all 508+4 start supervisor (leaf has no USER).
        assert!(pt.iter().all(|e| e & (1 << 2) == 0));
        // PD swap encoding: PRESENT+W+USER set, PS/G/A/D clear, PCD/PWT kept.
        let new_pd = encode_pd_table_entry(0x9000, leaf).expect("encodable PT frame");
        assert_eq!(new_pd & 0x7, 0x7);
        assert_eq!(new_pd & PTE_PS_BIT, 0);
        assert_ne!(new_pd & (1 << 2), 0, "S11 #57: PD pointer must be USER");
        assert_eq!(new_pd & (1 << 63), 0);
        assert_eq!(new_pd & PTE_ADDR_MASK, 0x9000);
        // REVIEW #745 risk 3: leaf NX=1 is preserved through the PD pointer
        // so the swap window never makes the 2M executable.
        let nx_leaf = leaf | (1 << 63);
        let nx_pd = encode_pd_table_entry(0x9000, nx_leaf).expect("NX leaf encodable");
        assert_ne!(nx_pd & (1 << 63), 0);
        // Misaligned PT frame refuses.
        assert_eq!(encode_pd_table_entry(0x9001, leaf), None);
        // REVIEW #745 risk 4: emulate the bound install the guest runs
        // after the swap (host-safe: pte_encode only, no invlpg — the
        // flush entry executes privileged invlpg even under host test
        // because the kernel dep builds without cfg(test)) and pin the
        // 4-user/508-supervisor scope on the same buffer.
        let mut i = 0usize;
        while i < USER_STACK_PAGES {
            pt[i] = pte_encode(0xA0000 + (i as u64) * 4096, USER_STACK_MAP_FLAGS);
            i += 1;
        }
        let user_count = pt.iter().filter(|e| *e & (1 << 2) != 0).count();
        assert_eq!(user_count, USER_STACK_PAGES);
        assert!(pt[0..USER_STACK_PAGES].iter().all(|e| e & (1 << 2) != 0));
        assert!(pt[USER_STACK_PAGES..].iter().all(|e| e & (1 << 2) == 0));
        assert!(
            pt[0..USER_STACK_PAGES].iter().all(|e| e & (1 << 63) != 0),
            "installed stack slots carry NX from USER_STACK_MAP_FLAGS"
        );
        // PD table locator agrees with the raw PTE reader on the same walk.
        let mut pml4 = [0u64; 512];
        let mut pdpt = [0u64; 512];
        let mut pd = [0u64; 512];
        pml4[0] = pte_encode(0x2000, flags);
        pdpt[0] = pte_encode(0x3000, flags);
        pd[0] = leaf;
        let lookup = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(unsafe { &*(&pml4 as *const [u64; 512]) }),
                0x2000 => Some(unsafe { &*(&pdpt as *const [u64; 512]) }),
                0x3000 => Some(unsafe { &*(&pd as *const [u64; 512]) }),
                _ => None,
            }
        };
        assert_eq!(
            live_pd_table_for_va(0x1000, 0x0, &lookup),
            Some((0x3000, 0))
        );
        assert_eq!(live_pd_pte_for_va(0x1000, 0x0, &lookup), Some(leaf));
        // Upper miss: locator and raw reader both fail closed.
        let mut pml4_miss = [0u64; 512];
        pml4_miss[0] = pte_encode(0x5000, flags);
        let lookup_miss = |base: u64| -> Option<&[u64; 512]> {
            match base {
                0x1000 => Some(unsafe { &*(&pml4_miss as *const [u64; 512]) }),
                _ => None,
            }
        };
        assert_eq!(live_pd_table_for_va(0x1000, 0x0, &lookup_miss), None);
    }

    #[test]
    fn presence_gate_refuses_absent_frames() {
        // #37 (REVIEW #847): the 2026-10-13 QEMU run faulted (#PF U=0 W=1
        // P=1) at the PD-slot swap store into the read-only firmware PD
        // table (pdb=0xf803000, pdi=111, pinned live by #40). #44 retires the
        // CR0.WP=0 window by loading a kernel-owned root whose PD is fresh
        // writable RAM, so the presence gate remains as defense-in-depth (an
        // unmapped frame faults regardless of CR0.WP) and the old WRITABLE
        // requirement stays gone: writability is now structural (owned frame),
        // not a permission bit the gate checks.
        use baseos_kernel::page_table::PageFlags;
        let rw = PageFlags::PRESENT.union(PageFlags::WRITABLE);
        let ro = PageFlags::PRESENT;
        let gate = |f: PageFlags| f.contains(PageFlags::PRESENT);
        assert!(gate(rw));
        assert!(
            gate(ro),
            "RO-but-present passes: the split target is the owned PD, not firmware"
        );
        assert!(!gate(PageFlags::empty()), "absent frames must fail closed");
        // NOTE: the needles are built via concat so this test's own source
        // cannot self-match them through `include_str!`.
        const SRC: &str = include_str!("main.rs");
        assert!(
            SRC.contains(concat!("frame_present", "(pd_table_phys)")),
            "presence gate must probe the PD table frame (the proven fault frame)"
        );
        assert!(
            SRC.contains(concat!("frame_present", "(pt_frame)")),
            "presence gate must still probe the split_2m_leaf_fill frame"
        );
        assert!(
            SRC.contains(concat!("pd_table_phys != ", "owned.pd")),
            "the split target must be gated to the kernel-owned PD frame (#44)"
        );
    }

    #[test]
    fn owned_root_replaces_wp_off_window() {
        // S09 #42 slice3b (board #44): extending the root from the allocator
        // and loading it as CR3 makes the split target writable RAM, so the
        // #37 `CR0.WP=0` window is retired. Host cannot execute the guest
        // path, so pin the three load-bearing pieces source-side: the guest
        // seeds `KernelRoot` from firmware CR3, the frames come from
        // `extend_alloc`, the new root is loaded with `write_cr3`, and no
        // WP-off helper is referenced anywhere in the guest.
        // NOTE: needles via concat so this test's own source cannot
        // self-match them through `include_str!`.
        const SRC: &str = include_str!("main.rs");
        assert!(
            SRC.contains(concat!("KernelRoot::", "new(fw_cr3)")),
            "bring-up must seed the root from firmware CR3 exactly once"
        );
        assert!(
            SRC.contains(concat!("root.", "extend_alloc(")),
            "output frames must come from the allocator-owned extend path"
        );
        assert!(
            SRC.contains(concat!("write_cr3(", "root.root())")),
            "the kernel-owned root must be loaded as CR3"
        );
        assert!(
            SRC.contains(concat!("walk_full_leaf_raw(", "root.root()")),
            "the post-swap translation must be re-walked before the split"
        );
        assert!(
            !SRC.contains(concat!("WpOff", "Guard")),
            "the CR0.WP-off window must be retired once the PD is owned"
        );
        assert!(
            !SRC.contains(concat!("clear_cr0_", "wp(")),
            "no guest code may clear CR0.WP after #44"
        );
        // The split/rollback stores must still both exist.
        assert!(SRC.contains(concat!("(*pd_ptr)[pd_idx] = ", "new_pd;")));
        assert!(SRC.contains(concat!("(*pd_ptr)[pd_idx] = ", "pd_raw;")));
    }

    #[test]
    fn nmi_mce_toctou_windows_are_named_and_bounded() {
        // S09 #34/#31b (REVIEW #852 note): close the NMI/MCE TOCTOU audit by
        // NAMING both non-maskable exposure windows and pinning the
        // scratch-IDT window's bound. `cli` + the `pushfq` IF-gate mask
        // maskable IRQs but not NMI (vector 2) or MCE (vector 18), so the
        // accepted-risk contract was two windows:
        //   (A) scratch-IDT window: both slots non-present -> an in-window
        //       NMI/MCE triple-faults loudly (shape pinned by
        //       `trystore_scratch_idt_fields_only_vector14_nmi_mce_fail_loud`,
        //       live readback by the `TRYSTORE-NMI` line); its bound is the
        //       `lidt` install -> the two probe stores -> the `lidt` restore.
        //   (B) the CR0.WP-off window: retired by S09 #42 slice3b (board
        //       #44). The split now mutates the allocator-owned PD under the
        //       loaded kernel root (`OWNEDPT ok=1`), so `CR0.WP` is never
        //       cleared and there is no WP-off non-maskable window left.
        // Host cannot execute either privileged window, so pin (A)'s bounds
        // source-side and pin (B)'s retirement. NOTE: needles via concat so
        // this test's own source cannot self-match them through
        // `include_str!`.
        const SRC: &str = include_str!("main.rs");
        let install = SRC
            .find(concat!(
                "in(reg) &",
                "ours, options(readonly, nostack, preserves_flags));"
            ))
            .expect("scratch-IDT install (`lidt &ours`) must exist");
        let store_low = SRC
            .find(concat!("in(\"rdi\") ", "low_slot, in(\"rax\") PATTERN"))
            .expect("low probe store must exist");
        let store_high = SRC
            .find(concat!("in(\"rdi\") ", "high_slot, in(\"rax\") PATTERN"))
            .expect("high probe store must exist");
        let restore = SRC
            .find(concat!(
                "in(reg) &",
                "saved, options(readonly, nostack, preserves_flags));"
            ))
            .expect("firmware-IDT restore (`lidt &saved`) must exist");
        assert!(
            install < store_low && store_low < store_high && store_high < restore,
            "the scratch-IDT window must bound exactly the two probe stores"
        );
        // (B) retired by #44: no WP-off RAII token and no CR0.WP clear in
        // the guest any more. The split target is gated to the owned PD.
        assert!(
            !SRC.contains(concat!("WpOff", "Guard")),
            "the WP-off window must be retired, not merely unused"
        );
        assert!(
            !SRC.contains(concat!("clear_cr0_", "wp(")),
            "no guest code may clear CR0.WP after #44"
        );
        assert!(
            SRC.contains(concat!("pd_table_phys != ", "owned.pd")),
            "the split must be structurally gated to the owned PD"
        );
    }

    #[test]
    fn thread_entry_transmutes_route_through_nonzero_gate() {
        // S06 hardening (transmute nonzero-only + live-path wiring): every
        // thread-entry transmute site (entry u64 -> fn pointer) must route
        // through `entry_as_func`, and the live jump probe must enforce the
        // shared `jump_rsp_refuses` predicate. The firmware slot loaders
        // (`ExitBootServicesFn`/`GetMemoryMapFn`/`AllocatePoolFn`/
        // `LocateProtocolFn`) keep their own typed transmutes and are out
        // of scope — this pin covers the `entry` domain only.
        // NOTE: the raw needle is built via concat so this test's own
        // source cannot self-match it through `include_str!`.
        const SRC: &str = include_str!("main.rs");
        const NEEDLE: &str = concat!("transmute", "(entry");
        assert!(
            !SRC.contains(NEEDLE),
            "no raw entry transmute may remain outside entry_as_func"
        );
        assert!(
            SRC.contains("entry_as_func(entry)"),
            "thread probes must convert the triple entry via entry_as_func"
        );
        assert!(
            SRC.contains("entry_as_func(entry_a)"),
            "nested B->A hop must convert via entry_as_func"
        );
        assert!(
            SRC.contains("entry_as_func(entry_b)"),
            "ping-pong outer entry must convert via entry_as_func"
        );
        assert!(
            SRC.contains("entry_as_func(clobber_ptr as u64)"),
            "clobber stub must convert via entry_as_func"
        );
        assert!(
            SRC.contains("jump_rsp_refuses(top)"),
            "live jump probe must enforce the shared RSP-refusal predicate"
        );
    }

    /// S10 slices 2-3 (board #49/#50): the guest lifecycle probe line shape
    /// plus the cleanup semantics it claims — two spawned/terminated
    /// processes, four owned handles (root + frame run each) released, five
    /// frame pages returned, and both address-space roots released through the
    /// same allocator (no leak, no double ownership).
    #[test]
    fn proc_line_pins_live_lifecycle_shape() {
        let mut boot = BootInfo::new();
        assert!(boot.push_region(baseos_boot_info::MemoryRegion::new(
            0x1000,
            8,
            baseos_boot_info::MemoryKind::Usable
        )));
        let mut alloc = FrameAllocator::from_boot_info(&boot);
        let free_before = alloc.free_pages();
        let mut text = Vec::new();
        let ok = probe_process_lifecycle::<core::convert::Infallible>(&mut alloc, &mut |b| {
            text.push(b);
            Ok(())
        })
        .unwrap();
        assert!(ok);
        let line = core::str::from_utf8(&text).unwrap();
        assert_eq!(
            line,
            "PROC ok=1 spawned=2 terminated=2 released=4 freed=5 roots=2\n"
        );
        assert_eq!(alloc.free_pages(), free_before);
        // The frames really went back: a full re-allocation must succeed.
        assert!(alloc.alloc(5).is_some());
    }

    /// S10 slices 2-3 fail-closed: an allocator too small for the probe's
    /// frame demand must emit the zeroed `ok=0` shape, never panic or claim
    /// cleanup it did not observe.
    #[test]
    fn proc_probe_fails_closed_when_frames_are_exhausted() {
        let mut boot = BootInfo::new();
        assert!(boot.push_region(baseos_boot_info::MemoryRegion::new(
            0x1000,
            1,
            baseos_boot_info::MemoryKind::Usable
        )));
        let mut alloc = FrameAllocator::from_boot_info(&boot);
        let free_before = alloc.free_pages();
        let mut text = Vec::new();
        let ok = probe_process_lifecycle::<core::convert::Infallible>(&mut alloc, &mut |b| {
            text.push(b);
            Ok(())
        })
        .unwrap();
        assert!(!ok);
        let line = core::str::from_utf8(&text).unwrap();
        assert_eq!(
            line,
            "PROC ok=0 spawned=0 terminated=0 released=0 freed=0 roots=0\n"
        );
        // REVIEW #902 finding 1: the frame taken before the refusal must be
        // returned, not stranded in the allocator used by later boot phases.
        assert_eq!(alloc.free_pages(), free_before);
    }

    /// S10 slice4 (board #51): the guest IPC line shape plus the delivery
    /// semantics it claims — one bounded message copied between two live
    /// processes, both frame bases still single-owner, every fail-closed
    /// refusal observed, and both frames returned to the same allocator.
    #[test]
    fn ipc_line_pins_live_delivery_shape() {
        let mut boot = BootInfo::new();
        assert!(boot.push_region(baseos_boot_info::MemoryRegion::new(
            0x1000,
            8,
            baseos_boot_info::MemoryKind::Usable
        )));
        let mut alloc = FrameAllocator::from_boot_info(&boot);
        let free_before = alloc.free_pages();
        let mut text = Vec::new();
        let ok = probe_ipc::<core::convert::Infallible>(&mut alloc, &mut |b| {
            text.push(b);
            Ok(())
        })
        .unwrap();
        assert!(ok);
        let line = core::str::from_utf8(&text).unwrap();
        assert_eq!(
            line,
            "IPC ok=1 delivered=1 bytes=5 frames=2 full=1 self=1 unknown=1 term=3\n"
        );
        assert_eq!(alloc.free_pages(), free_before);
        // The frames really went back: a full re-allocation must succeed.
        assert!(alloc.alloc(2).is_some());
    }

    /// S10 slice4 fail-closed: an allocator too small for the IPC probe's two
    /// frame runs must emit the zeroed `ok=0` shape and return the frame it
    /// did take, never panic or claim delivery it did not observe.
    #[test]
    fn ipc_probe_fails_closed_when_frames_are_exhausted() {
        let mut boot = BootInfo::new();
        assert!(boot.push_region(baseos_boot_info::MemoryRegion::new(
            0x1000,
            1,
            baseos_boot_info::MemoryKind::Usable
        )));
        let mut alloc = FrameAllocator::from_boot_info(&boot);
        let free_before = alloc.free_pages();
        let mut text = Vec::new();
        let ok = probe_ipc::<core::convert::Infallible>(&mut alloc, &mut |b| {
            text.push(b);
            Ok(())
        })
        .unwrap();
        assert!(!ok);
        let line = core::str::from_utf8(&text).unwrap();
        assert_eq!(
            line,
            "IPC ok=0 delivered=0 bytes=0 frames=0 full=0 self=0 unknown=0 term=0\n"
        );
        assert_eq!(alloc.free_pages(), free_before);
    }

    #[test]
    fn live_nvme_line_pins_success_shape() {
        // S13 #76(c)/#87: the ok=1 stage=identify shape the q35 `-device nvme`
        // gate pins. bdf=32 is bus 0 / device 4 / function 0; probe=0x8086 is
        // the q35 host-bridge vendor id (masked low 16 of the 0x29c08086
        // vendor|device dword) read through the same ECAM window. vid/ssvid/
        // mqes/mdts/sn all come from the parsed Identify payload.
        let result = Ok(LiveNvme {
            function: NvmeFunction {
                bdf: baseos_kernel::nvme::Bdf::new(0, 4, 0),
                bar0: 0xFE00_0000,
            },
            host_bridge_vendor: 0x8086,
            identify: IdentifyController {
                vid: 0x1B36,
                ssvid: 0x1B36,
                serial: {
                    let mut sn = [0u8; 20];
                    sn[..6].copy_from_slice(b"baseos");
                    sn
                },
                model: [0u8; 40],
                mqes: 63,
                mdts: 5,
            },
            namespace: IdentifyNamespace {
                nsze: 0x0020_0000,
                ncap: 0x0010_0000,
                nlbaf: 4,
            },
            io: IoReadWitness {
                qid: 1,
                slba: 0,
                nlb: 1,
            },
            io_write: IoWriteWitness {
                qid: 1,
                slba: 1,
                nlb: 1,
            },
            thru: IoBench {
                iterations: 32,
                bytes: 16_384,
                elapsed: 12_345,
            },
            block: BlockProof {
                ok: true,
                reads: 25,
                writes: 1,
                depth: 8,
                latency: Some(LatencyStats {
                    count: 16,
                    dropped: 0,
                    min: 100,
                    median: 140,
                    p99: 200,
                    max: 220,
                    p99_valid: false,
                }),
                bench: None,
            },
            random: Some(RandomReadBench {
                iterations: 16,
                bytes: 8192,
                elapsed: 12_345,
                distinct: 16,
                latency: LatencyStats {
                    count: 16,
                    dropped: 0,
                    min: 90,
                    median: 130,
                    p99: 210,
                    max: 250,
                    p99_valid: false,
                },
            }),
        });
        let mut out = Vec::new();
        write_live_nvme_line::<core::convert::Infallible>(result, &mut |b| {
            out.push(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            core::str::from_utf8(&out).unwrap(),
            "NVME-HW ok=1 stage=identify bdf=32 bar0=0xfe000000 probe=0x8086 \
             vid=0x1b36 ssvid=0x1b36 mqes=63 mdts=5 nsze=2097152 ncap=1048576 sn=baseos\n\
             NVME-IO ok=1 qid=1 lba=0 nlb=1 magic=BASEOS-NVME-IO!\n\
             NVME-WRITE ok=1 qid=1 lba=1 nlb=1 magic=BASEOS-NVME-WR!\n\
             NVME-THRU ok=1 n=32 bytes=16384 ticks=12345 rate=1327\n\
             BLOCK-LIVE ok=1 rd=25 wr=1 q=8\n\
             BLOCK-LIVE-LAT ok=1 n=16 min=100 med=140 max=220\n\
             NVME-RAND ok=1 n=16 bytes=8192 distinct=16 ticks=12345 rate=1296 min=90 med=130 max=250\n"
        );
    }

    #[test]
    fn live_nvme_thru_line_fails_closed_on_zero_ticks() {
        // A defined rate is required: a zero-tick burst must print ok=0 (and a
        // measured-but-truncated run appends slow=1 so a slow host is visible).
        let sample = |thru: IoBench| LiveNvme {
            function: NvmeFunction {
                bdf: baseos_kernel::nvme::Bdf::new(0, 4, 0),
                bar0: 0xFE00_0000,
            },
            host_bridge_vendor: 0x8086,
            identify: IdentifyController {
                vid: 0x1B36,
                ssvid: 0x1AF4,
                serial: [0u8; 20],
                model: [0u8; 40],
                mqes: 63,
                mdts: 5,
            },
            namespace: IdentifyNamespace {
                nsze: 2048,
                ncap: 2048,
                nlbaf: 0,
            },
            io: IoReadWitness {
                qid: 1,
                slba: 0,
                nlb: 1,
            },
            io_write: IoWriteWitness {
                qid: 1,
                slba: 1,
                nlb: 1,
            },
            thru,
            block: BlockProof {
                ok: true,
                reads: 25,
                writes: 1,
                depth: 8,
                latency: None,
                bench: None,
            },
            random: None,
        };
        let render = |thru: IoBench| {
            let mut out = Vec::new();
            write_live_nvme_line::<core::convert::Infallible>(Ok(sample(thru)), &mut |b| {
                out.push(b);
                Ok(())
            })
            .unwrap();
            std::string::String::from_utf8(out).unwrap()
        };
        let zero = render(IoBench {
            iterations: 32,
            bytes: 16_384,
            elapsed: 0,
        });
        assert!(
            zero.contains("NVME-THRU ok=0 n=32 bytes=16384 ticks=0 rate=0\n"),
            "zero-tick burst must fail closed: {zero}"
        );
        // S13 slice9: a refused live block bench carries no latency population,
        // so the latency line must fail closed rather than print a stale shape.
        assert!(
            zero.contains("BLOCK-LIVE-LAT ok=0 n=0 min=0 med=0 max=0\n"),
            "missing latency population must fail closed: {zero}"
        );
        // S13 slice10: no random burst witness (refused) must also fail closed.
        assert!(
            zero.contains(
                "NVME-RAND ok=0 n=0 bytes=0 distinct=0 ticks=0 rate=0 min=0 med=0 max=0\n"
            ),
            "missing random bench must fail closed: {zero}"
        );
        // bytes=1, elapsed huge -> rate truncates to 0 but the work completed,
        // so ok=1 and slow=1 (REVIEW #1231 F2).
        let slow = render(IoBench {
            iterations: 1,
            bytes: 1,
            elapsed: 10_000,
        });
        assert!(
            slow.contains("NVME-THRU ok=1 n=1 bytes=1 ticks=10000 rate=0 slow=1\n"),
            "measured slow run must stay ok=1 and be labelled: {slow}"
        );
    }

    #[test]
    fn live_nvme_rand_line_requires_distinct_lbas_and_labels_slow() {
        // S13 #105 / REVIEW #1229 F2+F3: the random burst `ok` is a shape and
        // scatter proof, not a speed proof. Every read at a distinct LBA is
        // required; a rate that truncates to 0 on a slow host is labelled
        // `slow=1` but does not invalidate the burst. A zero clock still fails.
        let render = |random: Option<RandomReadBench>| {
            let nvme = LiveNvme {
                function: NvmeFunction {
                    bdf: baseos_kernel::nvme::Bdf::new(0, 4, 0),
                    bar0: 0xFE00_0000,
                },
                host_bridge_vendor: 0x8086,
                identify: IdentifyController {
                    vid: 0x1B36,
                    ssvid: 0x1AF4,
                    serial: [0u8; 20],
                    model: [0u8; 40],
                    mqes: 63,
                    mdts: 5,
                },
                namespace: IdentifyNamespace {
                    nsze: 2048,
                    ncap: 2048,
                    nlbaf: 0,
                },
                io: IoReadWitness {
                    qid: 1,
                    slba: 0,
                    nlb: 1,
                },
                io_write: IoWriteWitness {
                    qid: 1,
                    slba: 1,
                    nlb: 1,
                },
                thru: IoBench {
                    iterations: 32,
                    bytes: 16_384,
                    elapsed: 12_345,
                },
                block: BlockProof {
                    ok: true,
                    reads: 25,
                    writes: 1,
                    depth: 8,
                    latency: None,
                    bench: None,
                },
                random,
            };
            let mut out = Vec::new();
            write_live_nvme_line::<core::convert::Infallible>(Ok(nvme), &mut |b| {
                out.push(b);
                Ok(())
            })
            .unwrap();
            std::string::String::from_utf8(out).unwrap()
        };
        let lat = LatencyStats {
            count: 16,
            dropped: 0,
            min: 1,
            median: 2,
            p99: 3,
            max: 4,
            p99_valid: false,
        };
        let distinct = render(Some(RandomReadBench {
            iterations: 16,
            bytes: 8192,
            elapsed: 1000,
            distinct: 16,
            latency: lat,
        }));
        assert!(
            distinct.contains(
                "NVME-RAND ok=1 n=16 bytes=8192 distinct=16 ticks=1000 rate=16000 min=1 med=2 max=4\n"
            ),
            "all-distinct burst must pass: {distinct}"
        );
        let aliased = render(Some(RandomReadBench {
            iterations: 16,
            bytes: 8192,
            elapsed: 1000,
            distinct: 1,
            latency: lat,
        }));
        assert!(
            aliased.contains(
                "NVME-RAND ok=0 n=16 bytes=8192 distinct=1 ticks=1000 rate=16000 min=1 med=2 max=4\n"
            ),
            "aliased burst must fail closed: {aliased}"
        );
        let slow = render(Some(RandomReadBench {
            iterations: 16,
            bytes: 8192,
            elapsed: 20_000_000,
            distinct: 16,
            latency: lat,
        }));
        assert!(
            slow.contains(
                "NVME-RAND ok=1 n=16 bytes=8192 distinct=16 ticks=20000000 rate=0 slow=1 min=1 med=2 max=4\n"
            ),
            "slow host keeps ok=1 and is labelled: {slow}"
        );
        let zero = render(Some(RandomReadBench {
            iterations: 16,
            bytes: 8192,
            elapsed: 0,
            distinct: 16,
            latency: lat,
        }));
        assert!(
            zero.contains(
                "NVME-RAND ok=0 n=16 bytes=8192 distinct=16 ticks=0 rate=0 min=1 med=2 max=4\n"
            ),
            "zero clock must fail closed: {zero}"
        );
    }

    #[test]
    fn live_nvme_line_fails_closed_with_reason() {
        // S13 #76(c): every refusal names its class so an unmapped ECAM/BAR0
        // window is distinguishable from an absent controller on serial.
        let collect = |e: LiveNvmeError| {
            let mut out = Vec::new();
            write_live_nvme_line::<core::convert::Infallible>(Err(e), &mut |b| {
                out.push(b);
                Ok(())
            })
            .unwrap();
            std::string::String::from_utf8(out).unwrap()
        };
        assert_eq!(
            collect(LiveNvmeError::Mcfg),
            "NVME-HW ok=0 reason=mcfg\nNVME-IO ok=0 reason=mcfg\n"
        );
        assert_eq!(
            collect(LiveNvmeError::EcamWindow),
            "NVME-HW ok=0 reason=ecam-window\nNVME-IO ok=0 reason=ecam-window\n"
        );
        assert_eq!(
            collect(LiveNvmeError::Bar0Window),
            "NVME-HW ok=0 reason=bar0-window\nNVME-IO ok=0 reason=bar0-window\n"
        );
        assert_eq!(
            collect(LiveNvmeError::AdminAlloc),
            "NVME-HW ok=0 reason=admin-alloc\nNVME-IO ok=0 reason=admin-alloc\n"
        );
        assert_eq!(
            collect(LiveNvmeError::AdminFrames),
            "NVME-HW ok=0 reason=admin-frames\nNVME-IO ok=0 reason=admin-frames\n"
        );
        assert_eq!(
            collect(LiveNvmeError::IoAlloc),
            "NVME-HW ok=0 reason=io-alloc\nNVME-IO ok=0 reason=io-alloc\n"
        );
        assert_eq!(
            collect(LiveNvmeError::IoFrames),
            "NVME-HW ok=0 reason=io-frames\nNVME-IO ok=0 reason=io-frames\n"
        );
        assert_eq!(
            collect(LiveNvmeError::IoMagic),
            "NVME-HW ok=0 reason=io-magic\nNVME-IO ok=0 reason=io-magic\n"
        );
        assert_eq!(
            collect(LiveNvmeError::IoWrite),
            "NVME-HW ok=0 reason=io-write\nNVME-IO ok=0 reason=io-write\n"
        );
        // REVIEW #1154 F2: absent controller carries the host-bridge probe, so
        // the line proves enumeration ran rather than claiming a dead window.
        assert_eq!(
            collect(LiveNvmeError::NoController { probe: 0x8086 }),
            "NVME-HW ok=0 reason=no-controller probe=0x8086\n\
             NVME-IO ok=0 reason=no-controller\n"
        );
        assert_eq!(
            collect(LiveNvmeError::Nvme(NvmeError::EcamUnreadable)),
            "NVME-HW ok=0 reason=ecam-unreadable\nNVME-IO ok=0 reason=ecam-unreadable\n"
        );
        assert_eq!(
            collect(LiveNvmeError::Nvme(NvmeError::EnableTimeout)),
            "NVME-HW ok=0 reason=enable-timeout\nNVME-IO ok=0 reason=enable-timeout\n"
        );
        assert_eq!(
            collect(LiveNvmeError::Nvme(NvmeError::BadQueueAddress)),
            "NVME-HW ok=0 reason=bad-queue-address\nNVME-IO ok=0 reason=bad-queue-address\n"
        );
        assert_eq!(
            collect(LiveNvmeError::Nvme(NvmeError::CompletionTimeout)),
            "NVME-HW ok=0 reason=completion-timeout\nNVME-IO ok=0 reason=completion-timeout\n"
        );
        assert_eq!(
            collect(LiveNvmeError::Nvme(NvmeError::CompletionStatus)),
            "NVME-HW ok=0 reason=completion-status\nNVME-IO ok=0 reason=completion-status\n"
        );
        assert_eq!(
            collect(LiveNvmeError::Nvme(NvmeError::IdentifyMalformed)),
            "NVME-HW ok=0 reason=identify-malformed\nNVME-IO ok=0 reason=identify-malformed\n"
        );
    }

    #[test]
    fn live_nvme_enable_disables_controller_after_admin_identify() {
        // S13 #93 (REVIEW #1172) / #94 slice 3b: the kernel-crate sequence tests
        // only prove the reusable-queue primitives on a mock; they never reach the
        // cfg(not(test)) live path, so deleting the live `disable_controller` call
        // would leave every kernel and boot-uefi test green. Pin the live sequence
        // source-side: inside `live_nvme_enable`, both admin commands run on one
        // persisted `AdminQueue`, and the disable must run after them and before
        // the function returns `Ok(LiveNvme { .. })`, so an enabled controller can
        // never outlive the stack-owned ASQ/ACQ frames.
        // NOTE: needles via concat so this test's own source cannot self-match
        // them through `include_str!`.
        const SRC: &str = include_str!("main.rs");
        let func = SRC
            .find(concat!("unsafe fn ", "live_nvme_enable("))
            .expect("live_nvme_enable must exist");
        let bring_up = SRC
            .find(concat!("bring_up_admin(", "&mut mmio"))
            .expect("the live path must bring up the admin queue through the controller");
        let queue = SRC
            .find(concat!("AdminQueue::", "new(asq, acq"))
            .expect("the live path must create the persisted AdminQueue after bring-up");
        let controller_identify = SRC
            .find(concat!("identify_controller_", "sqe(1"))
            .expect("the live path must submit Identify Controller on CID 1");
        let namespace_identify = SRC
            .find(concat!("identify_namespace_", "sqe(2"))
            .expect("the live path must submit Identify Namespace on CID 2");
        let disable = SRC
            .find(concat!("disable_", "controller(&mut mmio"))
            .expect("the live path must disable the controller before returning");
        let err_unwrap = SRC
            .find(concat!("identify_outcome", ".map_err"))
            .expect("the live path must propagate the combined Identify result after disable");
        let ok = SRC
            .find(concat!("Ok(", "LiveNvme {"))
            .expect("live_nvme_enable must return the witness struct");
        assert!(
            func < bring_up,
            "admin bring-up must follow the live_nvme_enable signature"
        );
        assert!(
            bring_up < queue,
            "the persisted queue must be created after the admin bring-up"
        );
        assert!(
            queue < controller_identify && controller_identify < namespace_identify,
            "the two Identify commands must run in order on the persisted queue"
        );
        assert!(
            bring_up < disable,
            "the controller must be disabled after the admin bring-up"
        );
        // REVIEW #1175 / #1182: pin the Identify-ERROR path, not just the success
        // return. Both commands run before the disable, and the disable runs
        // before the combined result is unwrapped, so a submit/parse error still
        // tears the controller down over dead stack ASQ/ACQ frames (the #93 bug).
        assert!(
            namespace_identify < disable,
            "both Identify commands must finish before the controller is disabled"
        );
        assert!(
            disable < err_unwrap,
            "the controller must be disabled before the Identify-error path returns"
        );
        assert!(
            disable < ok,
            "the controller must be disabled before the live path returns Ok"
        );
    }

    #[test]
    fn live_nvme_enable_wires_checked_create_io_pair_and_live_read() {
        // S13 slice5b / REVIEW #1201 F3: the live path must encode Create I/O
        // through the frame-aware helper (not the raw encoders), bring up the
        // admin queue after encoding, then perform a real Read on the created
        // I/O queue before the controller is disabled.
        const SRC: &str = include_str!("main.rs");
        let create = SRC
            .find(concat!("create_io_", "commands("))
            .expect("the live path must use the frame-checked Create I/O helper");
        let bring_up = SRC
            .find(concat!("bring_up_admin(", "&mut mmio"))
            .expect("the live path must bring up the admin queue");
        let io_queue = SRC
            .find(concat!("IoQueue::", "new("))
            .expect("the live path must bind the created I/O queue");
        let io_read = SRC
            .find(concat!(
                "read_",
                "sqe(1, NamespaceId::FIRST, 0, 0, io_data_phys)"
            ))
            .expect("the live path must Read LBA 0 into the data frame");
        // S13 slice6: a Write to LBA 1 and a timed read burst run on the same
        // queue after the LBA 0 read and before the controller is disabled.
        let io_write = SRC
            .find(concat!("write_", "sqe("))
            .expect("the live path must Write LBA 1 on the I/O queue");
        let io_bench = SRC
            .find(concat!("measure_", "io_submits("))
            .expect("the live path must time a read burst on the I/O queue");
        let disable = SRC
            .find(concat!("disable_", "controller(&mut mmio"))
            .expect("the live path must disable the controller");
        assert!(
            create < bring_up,
            "the Create I/O pair must be encoded (and frame-checked) before bring-up"
        );
        assert!(
            bring_up < io_queue && io_queue < io_read,
            "the I/O queue must be bound before it submits the Read"
        );
        assert!(
            io_read < io_write && io_write < io_bench,
            "the Write round-trip must follow the Read and precede the timed burst"
        );
        assert!(
            io_bench < disable,
            "the Write and timed burst must finish before the controller is disabled"
        );
        // REVIEW #1203 residual 2: pin that the live path never calls the raw
        // (frame-blind) encoders directly; the frame-aware helper is the only
        // Create I/O entry point.
        assert!(
            !SRC.contains(concat!("create_io_", "cq_sqe(")),
            "the live path must not call the raw Create I/O CQ encoder"
        );
        assert!(
            !SRC.contains(concat!("create_io_", "sq_sqe(")),
            "the live path must not call the raw Create I/O SQ encoder"
        );
    }

    #[test]
    fn live_nvme_enable_runs_block_proof_over_io_queue() {
        // S13 slice8 / REVIEW #1215 F1: the cfg(not(test)) live path cannot
        // execute in host tests, and deleting the live `run_block_proof_with`
        // call leaves every boot-uefi and gate test green. Pin the slice8
        // wiring source-side: the block proof runs after the throughput burst
        // and before the controller is disabled, its accessor encodes
        // read_sqe/write_sqe against the identity data frame and copies through
        // that frame, and the witness carries the proof.
        // NOTE: needles via concat so this test's own source cannot self-match.
        const SRC: &str = include_str!("main.rs");
        let bench = SRC
            .find(concat!("measure_", "io_submits("))
            .expect("the live path must time the read burst");
        let proof = SRC
            .find(concat!("run_block_", "proof_with("))
            .expect("the live path must run the block proof over the live queue");
        let assign = SRC
            .find(concat!("block_", "proof = proof;"))
            .expect("the live path must store the proof into the witness field");
        let disable = SRC
            .find(concat!("disable_", "controller(&mut mmio"))
            .expect("the live path must disable the controller");
        let witness = SRC
            .find(concat!("block: ", "block_proof,"))
            .expect("the live witness must carry the block proof");
        assert!(
            bench < proof && proof < assign && assign < disable && disable < witness,
            "the block proof must be assigned after the run, before disable, and be witnessed"
        );

        // Scope the accessor checks to the proof call so the earlier slice5/6
        // Read/Write needles cannot satisfy them.
        let accessor = &SRC[proof..];
        let read = accessor
            .find(concat!(
                "read_sqe(cid, NamespaceId::FIRST, lba, 0, ",
                "io_data_phys)"
            ))
            .expect("the Read accessor must encode read_sqe against the data frame");
        let write = accessor
            .find(concat!(
                "write_sqe(cid, NamespaceId::FIRST, lba, 0, ",
                "io_data_phys)"
            ))
            .expect("the Write accessor must encode write_sqe against the data frame");
        let copy_in = accessor
            .find(concat!("io_data[..n].copy_from_slice(", "&buf[..n])"))
            .expect("the Write accessor must copy the caller buffer into the data frame");
        let submit = accessor
            .find(concat!(
                "io.submit(&mut mmio, &sqe, cid, ",
                "NVME_IO_POLLS)"
            ))
            .expect("the accessor must submit the encoded command");
        let copy_out = accessor
            .find(concat!("buf[..n].copy_from_slice(", "&io_data[..n])"))
            .expect("the Read accessor must copy the data frame back into the buffer");
        assert!(read < write, "the Read arm must precede the Write arm");
        assert!(
            write < copy_in && copy_in < submit && submit < copy_out,
            "Write copy-in must precede submit, and Read copy-out must follow a successful submit"
        );
    }

    #[test]
    fn live_nvme_enable_runs_random_read_bench_over_io_queue() {
        // S13 slice10: the cfg(not(test)) live path cannot execute in host
        // tests, so a dropped random-read call would leave every host and gate
        // test green. Pin the wiring source-side: the random bench runs after
        // the block proof and before the controller is disabled, encodes
        // read_sqe against the identity data frame, copies the frame back, and
        // the witness carries the result.
        // NOTE: needles via concat so this test's own source cannot self-match.
        const SRC: &str = include_str!("main.rs");
        let proof = SRC
            .find(concat!("run_block_", "proof_with("))
            .expect("the live path must run the block proof");
        let assign = SRC
            .find(concat!("block_", "proof = proof;"))
            .expect("the live path must store the block proof");
        let random = SRC
            .find(concat!("bench_random_", "reads_with("))
            .expect("the live path must run the random-LBA bench over the live queue");
        let random_assign = SRC
            .find(concat!("random_bench", " = Some("))
            .expect("the live path must store the random bench into the witness");
        let disable = SRC
            .find(concat!("disable_", "controller(&mut mmio"))
            .expect("the live path must disable the controller");
        let witness = SRC
            .find(concat!("random: ", "random_bench,"))
            .expect("the live witness must carry the random bench");
        assert!(
            proof < assign && assign < random && random < random_assign,
            "the random bench must run after the block proof and be assigned before disable"
        );
        assert!(
            random_assign < disable && disable < witness,
            "the random bench must be assigned before disable and be witnessed"
        );

        // Scope the accessor checks to the random call so the block-proof
        // needles cannot satisfy them.
        let accessor = &SRC[random..];
        let read = accessor
            .find(concat!(
                "read_sqe(cid, NamespaceId::FIRST, lba, 0, ",
                "io_data_phys)"
            ))
            .expect("the random accessor must encode read_sqe against the data frame");
        let submit = accessor
            .find(concat!(
                "io.submit(&mut mmio, &sqe, cid, ",
                "NVME_IO_POLLS)"
            ))
            .expect("the random accessor must submit the encoded command");
        let copy_out = accessor
            .find(concat!("buf[..n].copy_from_slice(", "&io_data[..n])"))
            .expect("the random Read must copy the data frame back into the buffer");
        assert!(
            read < submit && submit < copy_out,
            "the random Read must submit then copy the data frame back"
        );
    }

    /// S13 slice7: the frame tracker returns every frame it handed out and the
    /// free-page snapshot is restored, so the live probe cannot strand the
    /// seven DMA frames. The re-allocation check proves the frames are really
    /// free, not merely counted.
    #[test]
    fn nvme_frame_release_restores_free_pages() {
        let mut boot = BootInfo::new();
        assert!(boot.push_region(baseos_boot_info::MemoryRegion::new(
            0x1000,
            8,
            baseos_boot_info::MemoryKind::Usable
        )));
        let mut alloc = FrameAllocator::from_boot_info(&boot);
        let before = alloc.free_pages();
        let mut frames = ProbeRuns::new();
        for _ in 0..7 {
            assert!(frames.alloc(&mut alloc, 1).is_some());
        }
        let free = release_probe_frames(&mut alloc, &mut frames, before);
        assert!(free.ok(), "all seven frames must return: {free:?}");
        assert_eq!(free.frames, 7);
        assert_eq!(free.before, free.after);
        assert!(alloc.alloc(7).is_some(), "returned frames must be reusable");
    }

    /// S13 slice7 fail-closed: a frame allocated outside the tracker leaves
    /// `after < before`, so the cleanup proof reports `ok=0` instead of a
    /// silent pass.
    #[test]
    fn nvme_frame_release_detects_leaked_frame() {
        let mut boot = BootInfo::new();
        assert!(boot.push_region(baseos_boot_info::MemoryRegion::new(
            0x1000,
            8,
            baseos_boot_info::MemoryKind::Usable
        )));
        let mut alloc = FrameAllocator::from_boot_info(&boot);
        let before = alloc.free_pages();
        let mut frames = ProbeRuns::new();
        assert!(frames.alloc(&mut alloc, 1).is_some());
        // Untracked allocation: the probe "forgot" this frame.
        assert!(alloc.alloc(1).is_some());
        let free = release_probe_frames(&mut alloc, &mut frames, before);
        assert!(!free.ok(), "leaked frame must fail the cleanup proof");
        assert!(free.after < free.before);
    }

    /// S13 slice7 line shape: `ok` folds the released flag and the exact
    /// before/after equality, so the live gate can pin the leak assertion.
    #[test]
    fn nvme_free_line_pins_leak_shape() {
        let render = |free: NvmeFree| {
            let mut out = Vec::new();
            write_nvme_free_line::<core::convert::Infallible>(free, &mut |b| {
                out.push(b);
                Ok(())
            })
            .unwrap();
            std::string::String::from_utf8(out).unwrap()
        };
        assert_eq!(
            render(NvmeFree {
                before: 100,
                after: 100,
                frames: 7,
                released: true,
            }),
            "NVME-FREE ok=1 before=100 after=100 frames=7\n"
        );
        // Equal counts but a refused free still fails closed.
        assert_eq!(
            render(NvmeFree {
                before: 100,
                after: 93,
                frames: 7,
                released: true,
            }),
            "NVME-FREE ok=0 before=100 after=93 frames=7\n"
        );
        assert_eq!(
            render(NvmeFree {
                before: 100,
                after: 93,
                frames: 7,
                released: false,
            }),
            "NVME-FREE ok=0 before=100 after=93 frames=7\n"
        );
    }

    /// S13 slice7: the live probe must run under the tracker (allocate through
    /// it, never the allocator directly) and always release before returning;
    /// a successful probe whose release leaked is converted to a fail-closed
    /// `FrameRelease`. Pins the order source-side because the live path is
    /// `cfg(not(test))` and never executes in host tests.
    #[test]
    fn live_nvme_probe_releases_frames_on_every_path() {
        const SRC: &str = include_str!("main.rs");
        let probe = SRC
            .find(concat!("unsafe fn ", "live_nvme_probe("))
            .expect("the live wrapper must exist");
        let rest = &SRC[probe..];
        let before = rest
            .find(concat!("alloc.", "free_pages()"))
            .expect("the wrapper must snapshot the allocator");
        let enable = rest
            .find(concat!("live_nvme_", "enable(info, alloc, &mut frames)"))
            .expect("the wrapper must run the probe under the tracker");
        let release = rest
            .find(concat!("release_probe_", "frames("))
            .expect("the wrapper must release the frames");
        let fail_closed = rest
            .find(concat!("LiveNvmeError::", "FrameRelease"))
            .expect("a leaked successful probe must fail closed");
        assert!(before < enable && enable < release && release < fail_closed);

        // The live body allocates only through the tracker.
        let func = SRC
            .find(concat!("unsafe fn ", "live_nvme_enable("))
            .expect("live_nvme_enable must exist");
        let inner = &SRC[func..];
        let end = inner
            .find(concat!("thru: ", "io_bench,"))
            .expect("the live body must end at the witness");
        assert!(
            !inner[..end].contains(concat!("alloc.", "alloc(")),
            "the live path must allocate through the frame tracker"
        );
    }

    /// S13 slice6 FINDING F1 (REVIEW #1210): pin the full-block Write read-back
    /// guarantee source-side. The data frame is zeroed before the read-back (so
    /// a vanished DMA cannot leave the written bytes), the read targets the
    /// written LBA, and the compare spans the whole `block_len` rather than just
    /// the magic prefix.
    #[test]
    fn live_nvme_write_readback_compares_full_zeroed_block() {
        const SRC: &str = include_str!("main.rs");
        let zero = SRC
            .find(concat!("io_data[..block_len]", ".fill(0)"))
            .expect("the read-back must zero the data frame first");
        let read = SRC
            .find(concat!(
                "read_sqe(3, ",
                "NamespaceId::FIRST, NVME_IO_WRITE_LBA"
            ))
            .expect("the read-back must re-read the written LBA");
        let compare = SRC
            .find(concat!("io_data[..block_len] != ", "expected[..]"))
            .expect("the read-back must compare the whole block");
        assert!(
            zero < read && read < compare,
            "zero -> read-back -> full-block compare must run in order"
        );
        assert!(
            !SRC.contains(concat!("io_data[..NVME_IO_WRITE_MAGIC", ".len()] != ")),
            "the compare must not shrink to the magic prefix"
        );
    }

    /// S16 slice3b (REVIEW #1300 risk 2): pin the live NIC path source-side so
    /// the QEMU gate cannot be satisfied by a readable status dword alone. The
    /// probe must route discovery through the MCFG ECAM window, refuse a
    /// non-e1000 identity BEFORE the status read, mint the BAR0
    /// `IdentityWindow` + `MmioWindowReader`, and emit through the shared
    /// `write_nic_line` (`NIC-HW`) witness. Needles via concat so this test's
    /// own source cannot self-match through `include_str!`.
    #[test]
    fn live_nic_identity_pins_e1000_before_status_read() {
        const SRC: &str = include_str!("main.rs");
        let func = SRC
            .find(concat!("unsafe fn ", "live_nic_identity("))
            .expect("live_nic_identity must exist");
        // Scope every later needle to this function's body: the S13 NVMe path
        // earlier in the file also builds an `EcamWindowReader`, so a whole-file
        // search would match the wrong occurrence.
        let body = &SRC[func..];
        let ecam = body
            .find(concat!("EcamWindowReader::new(", "window"))
            .expect("the live NIC path must enumerate through the MCFG ECAM window");
        let find = body
            .find(concat!("let function = ", "find_nic(&ecam)?;"))
            .expect("the live NIC path must call find_nic");
        let pin = body
            .find(concat!("if !function.", "is_e1000()"))
            .expect("the live NIC path must pin the e1000 identity");
        let unexpected = body
            .find(concat!("NicDiscoveryError::", "UnexpectedId"))
            .expect("a non-e1000 identity must fail closed");
        let bar0 = body
            .find(concat!(
                "IdentityWindow::from_kernel_root(&root, function.",
                "bar0"
            ))
            .expect("the live NIC path must mint an identity BAR0 window");
        let mmio = body
            .find(concat!("MmioWindowReader::new(", "function.bar0"))
            .expect("the live NIC path must build a BAR0 MmioWindowReader");
        let status = body
            .find(concat!("read_", "nic_identity(function, &mmio)"))
            .expect("the live NIC path must read the status over BAR0");
        let emit = body
            .find(concat!(
                "write_nic_line(",
                "unsafe { live_nic_identity(info) }"
            ))
            .expect("the live NIC path must emit through the NIC-HW witness");
        assert!(
            ecam < find && find < pin && pin < unexpected,
            "ECAM -> find_nic -> e1000 pin -> fail-closed must run in order"
        );
        assert!(
            pin < bar0 && bar0 < mmio && mmio < status && status < emit,
            "the identity pin must precede BAR0/MMIO/status and the witness emit"
        );
    }

    /// S16 slice5m (REVIEW #1337): bind the F4 settle at the live call site.
    /// The host ordering test in `net` cannot prove the settle blocks
    /// ~1200 ms (a no-op closure passes it), so pin source-side that the
    /// closure passes BOTH `wait_pit_ms` and `NIC_RX_FLUSH_SETTLE_MS`, then
    /// that the probe runs with broadcast frames minted from per-frame
    /// identity windows, the RX magic is checked at offset 14, the device
    /// is reset, and the wrapper releases every tracked frame before emit.
    /// Needles via concat so this test's own source cannot self-match.
    #[test]
    fn live_nic_ring_binds_settle_broadcast_and_magic_check() {
        const SRC: &str = include_str!("main.rs");
        let func = SRC
            .find(concat!("unsafe fn ", "live_nic_ring("))
            .expect("live_nic_ring must exist");
        let rest = &SRC[func..];
        let wrap_at = rest
            .find(concat!("unsafe fn ", "live_nic_ring_probe("))
            .expect("the live_nic_ring_probe wrapper must exist");
        let body = &rest[..wrap_at];
        let pin = body
            .find(concat!("if !function.", "is_e1000()"))
            .expect("the ring path must pin the e1000 identity");
        let bar0 = body
            .find(concat!(
                "IdentityWindow::from_kernel_root(&root, function.",
                "bar0, NIC_RING_BAR0_WINDOW"
            ))
            .expect("the ring path must mint the four-page BAR0 window");
        let alloc_tx_ring = body
            .find(concat!(
                "let Some(tx_ring_phys) = frames.",
                "alloc(alloc, 1)"
            ))
            .expect("the TX ring frame must come from the tracker");
        let alloc_rx_ring = body
            .find(concat!(
                "let Some(rx_ring_phys) = frames.",
                "alloc(alloc, 1)"
            ))
            .expect("the RX ring frame must come from the tracker");
        let alloc_tx_frame = body
            .find(concat!(
                "let Some(tx_frame_phys) = frames.",
                "alloc(alloc, 1)"
            ))
            .expect("the TX frame must come from the tracker");
        let alloc_rx_frame = body
            .find(concat!(
                "let Some(rx_frame_phys) = frames.",
                "alloc(alloc, 1)"
            ))
            .expect("the RX frame must come from the tracker");
        let from_frame = body
            .find(concat!("NicRingSpec::", "from_frame("))
            .expect("ring specs must be minted via from_frame");
        let broadcast = body
            .find(concat!("LOOPBACK_", "FRAME_DST"))
            .expect("the frame must be broadcast-addressed");
        let settle = body
            .find(concat!("wait_pit_ms(", "NIC_RX_FLUSH_SETTLE_MS)"))
            .expect("the settle closure must wait NIC_RX_FLUSH_SETTLE_MS on the PIT");
        let probe = body
            .find(concat!("run_loopback_", "probe("))
            .expect("the live path must run the loopback probe");
        let magic = body
            .find(concat!("rx_frame[14..14 + ", "NIC_RING_MAGIC.len()]"))
            .expect("the RX magic must be checked at offset 14");
        let reset = body[magic..]
            .find(concat!("reset_", "device(&mut mmio)"))
            .expect("the device must be reset before its frames are released")
            + magic;
        assert!(
            pin < bar0
                && bar0 < alloc_tx_ring
                && alloc_tx_ring < alloc_rx_ring
                && alloc_rx_ring < alloc_tx_frame
                && alloc_tx_frame < alloc_rx_frame,
            "identity pin -> BAR0 window -> four tracked frames must run in order"
        );
        assert!(
            alloc_rx_frame < from_frame
                && from_frame < broadcast
                && broadcast < settle
                && settle < probe
                && probe < magic
                && magic < reset,
            "from_frame -> broadcast -> PIT settle -> probe -> RX magic -> reset must run in order"
        );
        // The wrapper must return every tracked frame, and `efi_main` must
        // emit through it (a release-free success would leak DMA frames).
        let wrap = &SRC[func + wrap_at..];
        let emit_at = wrap
            .find(concat!("unsafe fn ", "probe_live_nic_ring<E>("))
            .expect("probe_live_nic_ring must exist");
        let wrap_body = &wrap[..emit_at];
        assert!(
            wrap_body.contains(concat!(
                "release_probe_",
                "frames(alloc, &mut frames, before)"
            )),
            "the NIC ring wrapper must release via release_probe_frames"
        );
        let emit_body = &wrap[emit_at..];
        assert!(
            emit_body.contains(concat!("live_nic_ring_probe(", "info, alloc)")),
            "probe_live_nic_ring must drive the tracked wrapper"
        );
        assert!(
            SRC.contains(concat!(
                "probe_live_nic_ring::<",
                "Infallible>(&info, &mut alloc, &mut emit)"
            )),
            "efi_main must emit the NIC-RING witness over the threaded allocator"
        );
    }

    /// S16 residual (board #128, REVIEW #1341 F1): the live path must run the
    /// sustained burst after the one-shot probe, and a failed post-ring reset
    /// must leak the tracked frames fail-closed instead of releasing them to
    /// the allocator while the device may still DMA into them. The `NIC-SVC`
    /// witness line must be emitted with its loss/poll/tick fields.
    #[test]
    fn live_nic_svc_binds_burst_and_reset_failure_leak() {
        const SRC: &str = include_str!("main.rs");
        let func = SRC
            .find(concat!("unsafe fn ", "live_nic_ring("))
            .expect("live_nic_ring must exist");
        let rest = &SRC[func..];
        let wrap_at = rest
            .find(concat!("unsafe fn ", "live_nic_ring_probe("))
            .expect("the live_nic_ring_probe wrapper must exist");
        let body = &rest[..wrap_at];
        let burst = body
            .find(concat!("run_loopback_", "burst("))
            .expect("the live path must run the sustained burst service");
        let frames = body[burst..]
            .find(concat!("NIC_SVC_", "FRAMES"))
            .expect("the burst must be bounded by NIC_SVC_FRAMES")
            + burst;
        assert!(burst < frames, "the burst call must pass NIC_SVC_FRAMES");
        assert!(
            body.contains(concat!("LiveNicError::", "ResetFailed")),
            "a failed reset after armed rings must map to ResetFailed"
        );
        assert!(
            SRC.contains(concat!("\"NIC-", "SVC ok=\"")),
            "the NIC-SVC witness must be emitted"
        );
        assert!(
            SRC.contains(concat!("\" lost=", "\"")),
            "the NIC-SVC witness must carry the lost count"
        );
        let wrap = &SRC[func + wrap_at..];
        let emit_at = wrap
            .find(concat!("unsafe fn ", "probe_live_nic_ring<E>("))
            .expect("probe_live_nic_ring must exist");
        let wrap_body = &wrap[..emit_at];
        let leak = wrap_body
            .find(concat!("LiveNicError::", "ResetFailed"))
            .expect("the wrapper must special-case ResetFailed");
        let release = wrap_body
            .find(concat!(
                "release_probe_",
                "frames(alloc, &mut frames, before)"
            ))
            .expect("the wrapper must still release on non-ResetFailed paths");
        assert!(
            leak < release && wrap_body.contains("released: false"),
            "ResetFailed must leak fail-closed before any release runs"
        );
    }

    /// S16 residual (board #128): the live path must run a deliberate
    /// loss-injection burst whose expected magic differs from the looped-back
    /// frame, then reset the device, so the `lost > 0` counting path is
    /// witnessed on hardware (not only in the host fake-device tests). The
    /// `NIC-LOSS` witness must carry tx/rx/lost/err.
    #[test]
    fn live_nic_loss_injection_binds_wrong_magic_and_reset() {
        const SRC: &str = include_str!("main.rs");
        let func = SRC
            .find(concat!("unsafe fn ", "live_nic_ring("))
            .expect("live_nic_ring must exist");
        let rest = &SRC[func..];
        let wrap_at = rest
            .find(concat!("unsafe fn ", "live_nic_ring_probe("))
            .expect("the live_nic_ring_probe wrapper must exist");
        let body = &rest[..wrap_at];
        let magic = body
            .find(concat!("NIC_LOSS_", "MAGIC"))
            .expect("the loss burst must pass the wrong-magic constant");
        let burst = body[..magic]
            .rfind(concat!("run_loopback_", "burst("))
            .expect("the loss burst must run the sustained burst service");
        let frame_count = body[magic..]
            .find(concat!("NIC_RING_POLLS", ","))
            .map(|at| magic + at)
            .expect("the loss burst must pass NIC_RING_POLLS after the magic");
        assert!(
            burst < magic && magic < frame_count,
            "run_loopback_burst(.. NIC_LOSS_MAGIC, 1, ..) must run after the clean burst"
        );
        let magic_to_count: std::string::String = body[magic..frame_count]
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            magic_to_count.contains(concat!("NIC_LOSS_", "MAGIC,1,")),
            "the loss burst must attempt exactly one frame"
        );
        assert!(
            SRC.contains(concat!("\"NIC-", "LOSS ok=\"")),
            "the NIC-LOSS witness must be emitted"
        );
        for field in [" tx=", " rx=", " lost=", " err="] {
            assert!(
                SRC.split(concat!("\"NIC-", "LOSS ok=\""))
                    .nth(1)
                    .expect("NIC-LOSS witness present")
                    .contains(field),
                "the NIC-LOSS witness must carry the {field} field"
            );
        }
    }

    /// S16 residual (board #129): the live path must run the RX-disabled drop
    /// witness after the loss burst, carrying the good-magic frame and a real
    /// poll bound, so `RCTL.EN=0` drops a frame the loopback would otherwise
    /// deliver. The `NIC-DROP` witness must carry the enabled/disabled
    /// readback, the negative descriptor and error fields, and the
    /// after-re-enable positive.
    #[test]
    fn live_nic_drop_witness_binds_rx_disable_and_positive() {
        const SRC: &str = include_str!("main.rs");
        let func = SRC
            .find(concat!("unsafe fn ", "live_nic_ring("))
            .expect("live_nic_ring must exist");
        let rest = &SRC[func..];
        let wrap_at = rest
            .find(concat!("unsafe fn ", "live_nic_ring_probe("))
            .expect("the live_nic_ring_probe wrapper must exist");
        let body = &rest[..wrap_at];
        let drop_at = body
            .find(concat!("run_rx_disabled_", "drop("))
            .expect("the live path must run the RX-disabled drop witness");
        let loss_at = body
            .find(concat!("NIC_LOSS_", "MAGIC"))
            .expect("the loss burst must still run");
        assert!(
            loss_at < drop_at,
            "the RX-disabled drop witness must run after the loss burst"
        );
        let call_end = body[drop_at..]
            .find(concat!("NIC_RING_", "POLLS", ","))
            .map(|at| drop_at + at)
            .expect("the drop witness must pass NIC_RING_POLLS");
        let call: std::string::String = body[drop_at..call_end]
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            call.contains(concat!("NIC_RING_", "MAGIC,")),
            "the drop witness must expect the good loopback magic for its after-positive"
        );
        let witness = SRC
            .split(concat!("\"NIC-", "DROP ok=\""))
            .nth(1)
            .expect("the NIC-DROP witness must be emitted");
        for field in [
            " en=", " dis=", " tx=", " dd=", " acc=", " err=", " ptx=", " prx=", " pacc=",
        ] {
            assert!(
                witness.contains(field),
                "the NIC-DROP witness must carry the {field} field"
            );
        }
    }

    /// S16 residual (board #130): the live path must bind `NIC-COST` to a real
    /// per-frame service-cost comparison. `live_nic_ring` carries the one-shot
    /// probe's service-loop ticks/polls into `LiveNicRing`, and
    /// `write_nic_ring_line` feeds both service-loop arms (one-shot and shared
    /// burst) to `measure_service_cost`, emitting the raw arms plus the ratio.
    /// This pins the honest metric: both inputs exclude bring-up/settle, so the
    /// gate compares per-frame service work, not a settle-amortization ratio.
    #[test]
    fn live_nic_cost_binds_one_shot_and_shared_service() {
        const SRC: &str = include_str!("main.rs");
        assert!(
            SRC.contains(concat!("one_svc_", "ticks: outcome.service_", "ticks")),
            "live_nic_ring must carry the one-shot service ticks into LiveNicRing"
        );
        assert!(
            SRC.contains(concat!("one_svc_", "polls: outcome.service_", "polls")),
            "live_nic_ring must carry the one-shot service polls into LiveNicRing"
        );
        let call = concat!("measure_service_", "cost(");
        let after = SRC
            .split(call)
            .nth(1)
            .expect("write_nic_ring_line must compute the service cost");
        for needle in [
            concat!("ring.one_svc_", "ticks"),
            concat!("ring.one_svc_", "polls"),
            concat!("ring.svc_", "ticks"),
            concat!("ring.svc_", "polls"),
            concat!("NIC_SVC_", "FRAMES"),
            concat!("ring.svc_first_frame_", "ticks"),
            concat!("ring.svc_steady_", "ticks"),
            concat!("ring.svc_steady_", "frames"),
        ] {
            assert!(
                after.contains(needle),
                "measure_service_cost must receive {needle}"
            );
        }
        let witness = SRC
            .split(concat!("\"NIC-", "COST ok=\""))
            .nth(1)
            .expect("the NIC-COST witness must be emitted");
        for field in [
            " model=service",
            " one=",
            " polls1=",
            " shared=",
            " pollsN=",
            " burst=",
            " per=",
            " ratio=",
            " cold=",
            " steady=",
            " sframes=",
            " coldratio=",
            " colddom=",
            " free=",
        ] {
            assert!(
                witness.contains(field),
                "the NIC-COST witness must carry the {field} field"
            );
        }
    }

    /// S16 #135 (REVIEW #1401 F1/F2, board #135): pin the live NIC-IRQ path
    /// source-side. The raw PCI 0x3C line/pin route must be read and validated
    /// before prepare; the structural guard must be created BEFORE
    /// `nic_irq_prepare` and armed only AFTER prepare succeeds; the armed
    /// window must have no `?` early exits (explicit quiesce + Drop + panic
    /// latch cover every exit); and `guard.quiesce()` must run immediately
    /// after the burst before any device reset/frame release.
    #[test]
    fn live_nic_irq_guard_and_route_order_is_structural() {
        const SRC: &str = include_str!("main.rs");
        let func = SRC
            .find(concat!("unsafe fn ", "live_nic_irq("))
            .expect("live_nic_irq must exist");
        let rest = &SRC[func..];
        let wrap_at = rest
            .find(concat!("unsafe fn ", "live_nic_irq_probe("))
            .expect("live_nic_irq_probe must exist");
        let body = &rest[..wrap_at];
        let raw_off = body
            .find(concat!("PCI_INTERRUPT_LINE_", "OFFSET"))
            .expect("the live path must read the raw PCI 0x3C config dword");
        let line = body
            .find(concat!("pci_interrupt_", "line(raw)"))
            .expect("the line byte must be extracted from the raw dword");
        let pin = body
            .find(concat!("pci_interrupt_", "pin(raw)"))
            .expect("the pin byte must be extracted from the raw dword");
        let route = body
            .find(concat!("nic_irq_", "target(line).is_none()"))
            .expect("the routed line must be validated before prepare");
        let guard = body
            .find(concat!("let mut guard = LiveNicIrq", "Guard::new()"))
            .expect("the structural guard must exist in live_nic_irq");
        let prepare = body
            .find(concat!("nic_irq_", "prepare(line, function.bar0)"))
            .expect("the live path must call nic_irq_prepare with the routed line");
        let arm = body
            .find(concat!("guard.", "arm()"))
            .expect("the guard must be armed after prepare");
        let burst = body
            .find(concat!("run_loopback_", "irq_burst("))
            .expect("the live path must run the IRQ-driven burst");
        let waiter = body
            .find(concat!("NicIrq", "LiveWait"))
            .expect("the burst must use the live IRQ waiter");
        let quiesce = body
            .find(concat!("guard.", "quiesce()"))
            .expect("the explicit quiesce must run when the burst returns");
        let reset = body
            .find(concat!("reset_device(&mut ", "mmio)"))
            .expect("the device must reset after quiesce");
        assert!(
            raw_off < line && line < pin && pin < route && route < guard,
            "raw 0x3C read -> line/pin extraction -> route validation must precede the guard"
        );
        assert!(
            guard < prepare && prepare < arm && arm < burst && burst < quiesce && quiesce < reset,
            "guard -> prepare -> arm -> burst -> quiesce -> reset must be ordered"
        );
        assert!(
            waiter < burst,
            "the live waiter must be constructed before the burst call"
        );
        let after_arm = &body[arm..];
        assert!(
            !after_arm.contains('?'),
            "no early `?` exit may bypass the armed window's explicit quiesce"
        );
        assert!(
            SRC.contains(concat!("impl Drop for LiveNicIrq", "Guard"))
                && SRC.contains(concat!("unsafe { quiesce_nic_irq_", "window() }")),
            "Drop must quiesce armed windows on normal/early returns"
        );
        let panic_at = SRC
            .find(concat!("#[panic_", "handler]"))
            .expect("the guest panic handler must exist");
        let panic_body = &SRC[panic_at..];
        let park = panic_body
            .find(concat!("loop", " {"))
            .expect("the panic handler must park");
        let panic_quiesce = panic_body
            .find(concat!("quiesce_nic_irq_", "window()"))
            .expect("the panic handler must quiesce an armed NIC IRQ window");
        assert!(
            panic_quiesce < park,
            "panic quiesce must run before the hlt park loop"
        );
    }

    /// S16 #128 slice2b (REVIEW #1422 risk a): the TSC preflight must fail
    /// closed with a distinct `tsc-uncalibrated` token on a zero rate (zero
    /// ticks or a zero-length PIT window), and pass a nonzero rate through.
    /// This is the negative-control core: the live path calls this before any
    /// NIC register write, so a zero rate can never start the probe/RCTL.
    #[test]
    fn wire_tsc_preflight_fails_closed_on_zero_rate() {
        assert_eq!(
            wire_tsc_preflight(0, NIC_WIRE_CAL_MS),
            Err(WirePreflightError::TscUncalibrated),
            "zero ticks must refuse as tsc-uncalibrated"
        );
        assert_eq!(
            wire_tsc_preflight(1_000_000, 0),
            Err(WirePreflightError::TscUncalibrated),
            "a zero-length calibration window must refuse as tsc-uncalibrated"
        );
        assert_eq!(
            wire_tsc_preflight(19, NIC_WIRE_CAL_MS),
            Err(WirePreflightError::TscUncalibrated),
            "a sub-ms rate truncating to zero must refuse"
        );
        assert_eq!(wire_tsc_preflight(1_000_000, 20), Ok(50_000));
        assert_eq!(
            WirePreflightError::TscUncalibrated.token(),
            "tsc-uncalibrated"
        );
    }

    /// S16 #128 slice2b (REVIEW #1422 risks a/b/c): pin the live wire path
    /// source-side. Six-page BAR0 window; PIT TSC calibration + preflight
    /// BEFORE the probe (and hence before any NIC register write); no PHY
    /// loopback; explicit reset after the probe; zero poll/ns stats refuse as
    /// `no-poll-stats`; the witness carries the measured polls/ns/nspp/capns
    /// fields the gate pins and the tsc-uncalibrated token is reachable.
    #[test]
    fn live_nic_wire_preflight_peer_and_measurement_are_structural() {
        const SRC: &str = include_str!("main.rs");
        assert!(
            SRC.contains(concat!(
                "const NIC_WIRE_BAR0_WINDOW: u64 = 6 * ",
                "PAGE_SIZE;"
            )),
            "the wire probe must prove six BAR0 pages to cover RAL0/RAH0"
        );
        let func = SRC
            .find(concat!("unsafe fn ", "live_nic_wire("))
            .expect("live_nic_wire must exist");
        let rest = &SRC[func..];
        let wrap_at = rest
            .find(concat!("unsafe fn ", "live_nic_wire_probe("))
            .expect("the live_nic_wire_probe wrapper must exist");
        let body = &rest[..wrap_at];
        let cal = body
            .find(concat!("wait_pit_ms(NIC_WIRE_", "CAL_MS)"))
            .expect("the live wire path must calibrate TSC over a PIT window");
        let preflight = body
            .find(concat!("wire_tsc_", "preflight("))
            .expect("the live wire path must run the fail-closed preflight");
        let probe = body
            .find(concat!("run_wire_", "loss_probe("))
            .expect("the live wire path must run the wire loss probe");
        assert!(
            cal < preflight && preflight < probe,
            "PIT calibration -> preflight must precede the probe (no RCTL write on zero rate)"
        );
        assert!(
            !body.contains(concat!("enable_phy_", "loopback")),
            "wire mode must not use PHY loopback (external peer only)"
        );
        assert!(
            body.contains(concat!("if reset_device(&mut ", "mmio).is_err()")),
            "the live wire path must explicitly reset and fail closed after the probe"
        );
        assert!(
            body.contains(concat!("LiveNicWireError::NoPoll", "Stats")),
            "zero poll/ns stats must fail closed instead of reporting 0/0"
        );
        let witness = SRC
            .split(concat!("\"NIC-", "WIRE ok=\""))
            .nth(1)
            .expect("the NIC-WIRE witness must be emitted");
        for field in [
            " attempted=",
            " tx=",
            " rx=",
            " missing=",
            " errors=",
            " recovered=",
            " polls=",
            " ns=",
            " nspp=",
            " capns=",
            " free=",
        ] {
            assert!(
                witness.contains(field),
                "the NIC-WIRE witness must carry the {field} field"
            );
        }
        assert!(
            SRC.contains(concat!("NIC_WIRE_DROP_MASK.", "count_ones()")),
            "the expected echo count must be derived from the structural drop mask"
        );
        assert!(
            SRC.contains(concat!("\"tsc-", "uncalibrated\"")),
            "the tsc-uncalibrated fail-closed token must stay reachable"
        );
    }
}
