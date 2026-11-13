# Unsafe inventory — S05 slice 1 baseline @bfc4790, slices 2+3+8 deltas noted

Scope: exhaustive over `crates/` for `unsafe`, `asm!`/`global_asm!`,
raw-pointer ops (`read_unaligned`, `from_raw_parts`, `addr_of[_mut]`,
`transmute`, raw deref). Method: the two `Select-String` sweeps recorded
in the S05 slice-1 worklog row (guest + test hits listed, no sampling).

Result: `unsafe` blocks are concentrated in exactly 2 files —
`crates/boot-uefi/src/main.rs` (guest boundary) and
`crates/kernel/src/lib.rs` + `crates/kernel/src/uart.rs` (slice 2 split)
+ `crates/kernel/src/cpu.rs` (slice 3 split: GDT/IDT tables + loads;
CPU/exception boundary)
`crates/kernel/src/page_table.rs`, `crates/kernel/src/frame_alloc.rs`,
`crates/boot-info`, `crates/serial-marker`, `crates/version` contain
**zero** `unsafe` blocks (only doc prose and the safe
`fill_from_raw_descriptors(&[u8])` parser; `page_table.rs` mentions of
`unsafe` are doc-prose lines, no `unsafe` block). Line numbers below are
@bfc4790 unless marked (slice 2).

Re-baseline policy (REVIEW #236 nit 2): line numbers drift whenever
wrappers move code, so they are NOT the gate — the host shape-pin tests
(`s05_unsafe_inventory_pins_*`, now with per-row `| A1 |`…`| D10 |`
anchors) are. Each slice that moves an inventoried site notes the new
path here and re-baselines only that site's lines; full line re-baseline
rides with the slice that closes S05. Slice 3 moved D1/D2 (+ tables) from
`kernel/lib.rs` to `kernel/cpu.rs` with zero guest behavior change
(guest `bootx64.efi` byte-identical 85504B); safe `gate_for` /
`probe_addr_valid` added alongside.

## A. Port I/O — COM1 UART (no safe equivalent on a `no_std` guest)

| # | Site | Why unsafe | Invariant / caller contract | Proof |
|---|---|---|---|---|
| A1 | kernel `uart::outb` (private unsafe body; slice 8 unify: sole `out` site, ex-boot-uefi A1 removed) | `out` touches hardware directly | Caller passes a COM1 UART register; QEMU `pc` target always has COM1 | QEMU serial bytes |
| A2 | kernel `uart::inb` (private unsafe body; slice 8 unify: sole `in` site, ex-boot-uefi A2 removed) | `in` reads hardware directly | Caller passes a readable port (COM1 LSR) | THR-empty poll never hangs on QEMU |
| A3 | kernel `uart::uart_init` (safe wrapper; slice 8 unify: moved from boot-uefi 181, guest calls `kernel::uart::uart_init`) | Programs UART divisor/line/FIFO regs | Call once before any byte; single-threaded boot | Marker FOUND on every boot |
| A4 | kernel `uart::com1_write_byte` (safe wrapper; slice 8 unify: guest calls `kernel::uart::com1_write_byte`, ex-boot-uefi 196 removed) | LSR poll + TX write | `uart_init` ran; exclusive owner (pre-EBS boot thread) | All serial lines |
| A5 | boot-uefi `com1_emit` (safe delegation to kernel A4, no `unsafe` block since slice 8) | Bridges infallible sink style to A4 | Same as A4, by construction at `efi_main` | `write_marker`/`write_boot_summary` output |
| A6 | kernel `uart::outb/uart::inb` (private unsafe bodies) + safe `uart::com1_write_byte` (slice 2 @this-slice, was lib.rs 248/262/279 @bfc4790) | Post-EBS copy of A1/A2/A4 (firmware gone, same UART) | S01 `uart_init` ran pre-handoff; post-EBS COM1 is plain port I/O; `unsafe` confined to `outb`/`inb` bodies, callers safe | `EXC`/`PF` lines post-EBS |
| A7 | kernel `uart::write_exc_line`, `uart::write_pf_line`, `uart::write_pfframe_line`, `uart::write_dec_u64`, `uart::write_hex_u64` (safe wrappers, slice 2 @this-slice, was lib.rs 290/365/390/411 @bfc4790; `write_pfframe_line` added S09 #31f) | Interrupt-context writers, cannot use caller sink | COM1 initialized; single-threaded exception context owns UART; host pin `uart_wrappers_are_safe_without_unsafe_block` proves `fn` (not `unsafe fn`) type | `EXC`/`PF`/`PFFRAME` e2e gates |
| A8 | kernel `timer::outb` (private unsafe body, S07 slice14) + safe `timer::remap_pic` / `timer::program_pit` (consume `pic_remap_writes` / `pic_mask_writes` / `pit_program_writes` const plans, never raw literals; S07 slice15: bring-up early-fails before `sti` when the PIT plan is `None`) | `out` to PIC/PIT program ports | Post-EBS guest, `cli` in effect, single-threaded boot owns PIC/PIT; `TIMER_PROGRAM` `Some` (fail-closed `None` = no program, fail-loud `TICK ok=0` before `sti`) | `TICK ok=1` e2e |
| A9 | kernel `uart::write_tick_line` (safe wrapper, S07 slice14) | Bring-up-context writer, cannot use caller sink | COM1 initialized; single-threaded bring-up owns UART; host pin extended (`fn(bool,u64)` type) | `TICK ok=1` e2e |
| A10 | kernel `uart::write_irqstack_line` (safe wrapper, S07 slice68) | Bring-up-context writer for the two-stack proof, cannot use caller sink | COM1 initialized; single-threaded bring-up owns UART; host pin extended (`fn(bool,u64,u64,u64,u64)` type) | `IRQSTACK ok=1` e2e |
| A11 | kernel `uart::write_sti_line` (safe wrapper, S08 slice2; slice3 +`spins` trace field; slice4 +`batch`/`target` knob-report fields, batch knob 4000->2000) | Bring-up-context writer for the joint tick+work preemption proof, cannot use caller sink | COM1 initialized; single-threaded bring-up owns UART; host pin (`fn(bool,u64,u64,u64,u64,u64)` type) | `STI ok=1` e2e |

## B. UEFI table / slot loads — raw offsets + `read_unaligned` + `transmute`

| # | Site | Why unsafe | Invariant / caller contract | Proof |
|---|---|---|---|---|
| B1 | `load_boot_services` (248): null check, signature `read_unaligned`, +96 slot `read_unaligned` | Raw firmware pointer deref | Live `EFI_SYSTEM_TABLE` or null; signature `0x5453595320494249` gates every offset read; null BS fails closed | 5-case host gate test (null/bad-sig/null-BS/good/null-slot) |
| B2 | `load_get_memory_map` (272, +56), `load_allocate_pool` (293, +64), `load_locate_protocol` (315, +320), `load_exit_boot_services` (221, +232) | `transmute` of a raw slot to `extern "efiapi"` fn | Via B1 gate; null slot fails closed (never transmute null) | Same 5-case pattern per loader; offset-collision asserts (+232 vs +56/+320) |
| B3 | `fill_framebuffer` GOP derefs (561-572): `Mode`/`Info`/`SizeOfInfo`/`FB base`/`FB size` + `from_raw_parts(info_ptr, 36)` | Firmware-owned pointers, sized slice build | `LocateProtocol` ok + non-null `gop`/`Mode`/`Info` + `size_of_info >= 36`; parse via `fill_from_gop_mode` (fail-closed) | Host locate-probe tests; `FB present=1` e2e |
| B4 | `efi_main` (935, `extern "efiapi"`, `#[allow(not_unsafe_ptr_arg_deref)]` 933, `unsafe` block 939) | Firmware entry ABI; raw `(image_handle, system_table)` | Single-threaded boot; init-then-write order; sinks infallible | Whole `boot-uefi.ps1` chain |

## C. Map buffers — static + pool + raw slices

| # | Site | Why unsafe | Invariant / caller contract | Proof |
|---|---|---|---|---|
| C1 | `fill_boot_info` (365): `addr_of_mut!(MEMMAP_BUF)` (378), `from_raw_parts(buf, map_size)` (420) | Static scratch + slice over firmware-filled bytes | Exclusive owner (boot thread pre-EBS); `desc_size >= 40`, `map_size <= cap`; one `buf` pointer threads the dance (reads exactly the buffer that produced `map_key`); pool buffer retained, never freed pre-EBS | BTS-dance + structural + raw-error host tests; `MEMMAP` budget e2e |
| C2 | `refresh_map_key` (436): `&mut *addr_of_mut!(MEMMAP_BUF)` (440) | Same static, key-only refresh | Pre-EBS; single-shot (no dance): outgrown map fails closed, EBS reports original stale status | Outgrown-static host test; refresh-failure test |
| C3 | `phys_to_table_ptr` (626): `&*(phys as *const [u64; 512])` | Identity-map deref of firmware table frame | `table_base_in_boot_map` gate (aligned, non-zero, no overflow, whole frame in one `BootInfo` region); caller passes only walker bases | Bounds-gate host test; `MissingTable` e2e via `PAGING` |

## D. CPU registers / tables / traps (kernel + guest probes)

| # | Site | Why unsafe | Invariant / caller contract | Proof |
|---|---|---|---|---|
| D1 | kernel `cpu::load_gdt` (slice 3 @this-slice, was lib.rs 494 @bfc4790; S09 slice2g: GDT 5->7 slots + `TSS` static + `ltr TSS_SEL`; slice2h: `RING0_STACK` 16 KiB static + `rsp0`=stack top via `write_unaligned` before `ltr`) | Privileged descriptor load + segment switch | Post-EBS boot CPU; static outlives use; selectors `0x08`/`0x10` | Survival into `#DE` e2e |
| D2 | kernel `cpu::load_idt` (slice 3 @this-slice, was lib.rs 528 @bfc4790): `addr_of_mut!(IDT)` gate writes, `addr_of!(IDT)`, `lidt` — gates built via safe [`gate_for`] (pins `KERNEL_CODE_SEL`; slice 4: `IdtEntry::from_handler` is private to `cpu`, so the pin is compiler-enforced) | Privileged table load; raw static mutation | `cli` in effect; gates target `baseos_isr_div0`/`baseos_isr_pf` with `KERNEL_CODE_SEL` | `PF`+`EXC` lines e2e |
| D3 | `global_asm!` stubs (481/483) + `extern "C"` fwd decls (544) | Hand-written entry code (Win64 ABI: vector in `RCX`, shadow space, align) | Host ABI-pin tests share the macro source | Stub-ABI tests; live fire e2e |
| D4 | `exception_handler_rust` body (327) / `exception_handler_pf_rust` body (349): `hlt`, chained `div eax` (352) | `hlt`/fault-chain are CPU instructions | COM1-exclusive exception context; never returns so the pushed `#PF` error code needs no pop (`add rsp,8` owed only if a future handler returns) | `PF ok=1` then `EXC ok=1` chained e2e |
| D5 | `bring_up_cpu_and_prove_exception` guest (560): `load_gdt/load_idt` + volatile probe read (566) + `hlt` (573) | Crosses to the exception world; touches unmapped guard | Post-EBS, `cli`, COM1 ready; probe = `PF_PROBE_ADDR` canonical guard | `PF`+`EXC` e2e |
| D6 | `bring_up_cpu_and_prove_exception` host stub (584, `cfg(test)`) | Same signature without hardware | Spin-only; never touches hardware | Never invoked by tests |
| D7 | kernel `cpu::read_cr3` (slice 6 @this-slice, was boot-uefi 609): `mov {}, cr3` | Privileged register read (valid at CPL0) | Post-EBS boot CPU, single-threaded boot path | `PAGING` e2e |
| D8 | kernel `cpu::read_efer` (slice 6 @this-slice, was boot-uefi 835): `rdmsr` on `EFER_MSR` | `rdmsr` is privileged | CPL0 guest; `ECX` = `EFER_MSR`, NXE = bit 11 | `RMBZ nxen=1` e2e |
| D9 | guest probes `probe_paging`, `probe_live_flags[_for]`, `probe_rmbz` via `kernel::cpu::read_cr3/read_efer` for reads + `kernel::cpu::cr3_pml4_base/efer_nxe_enabled` for decode (slice 7: read+decode co-located, call-site pairing unified) | Read `CR3`/`EFER` + deref firmware tables | Post-EBS boot thread; identity-map lookup via C3 | `PAGING`/`PERMAUDIT[x]`/`RMBZ` e2e |
| D10 | guest `panic` handler (1045, `hlt` 1046) + EBS-fail park (1028, `hlt`) | Must never return into firmware | Guest-only (`cfg(not(test))`) | Fail-loud e2e (missing lines = FAIL) |
| D11 | kernel `cpu::sti` (S07 slice14, paired enable for IRQ0; `cli` stays the only mask site in `efi_main`) + `timer::pending_snapshot` (volatile `TIMER_TICKS` read; S07 slice15: single-core aligned-`u64` single-copy, drain gated under `cli`+guard anyway) + `timer::drain_into_scheduler` (S07 slice15: static `TIMER_TICKS` into `Scheduler::drain_timer` under `IrqGuard`, bulk accounting, at most one dispatch owed; supersedes slice14 count-only `drain_gated`, removed; S07 slice18: removed, `poll_timer_dispatch` delegates directly to `Scheduler::drain_then_dispatch_gated` so no two drain paths can drift) + `timer::poll_timer_dispatch` (S07 slice17: combined drain-then-dispatch over the static `TIMER_TICKS` via `Scheduler::drain_then_dispatch_gated`, credits pre-dispatch current so the backlog never misattributes; S07 slice18: delegates instead of re-implementing drain+dispatch, retry-spin on failed resched documented; bring-up call site; S07 slice19: static-only over `TIMER_TICKS` + `sched::STATIC_SCHED`, no stack sched arg) + `sched::STATIC_SCHED` (S07 slice19: IRQ-owned static table armed via `sched_init_demo_static` from `demo_armed_scheduler`, drained via `sched_poll_static`; S07 slice66 record-then-defer flip: IRQ body `timer_irq_rust` records one tick and returns with no drain/dispatch, sole `poll_timer_dispatch` call site is the task-context remainder) + extended `bring_up_cpu_and_prove_exception` (remap → early-fail-before-`sti` on `None` PIT plan → program → `sti` → bounded `hlt` tick wait → `cli` → static arm + static combined quantum drain/dispatch → `TICK` line → `#PF` probe) | `sti` sets IF; snapshot/drain touch IRQ-owned counter | Post-EBS boot CPU; IDT 32 wired via `gate_for` + PIC remapped + PIT armed BEFORE `sti`; bounded wait (200 `hlt`, fail-loud `TICK ok=0`); drain under `cli`+guard | `TICK ok=1` then `PF`+`EXC` e2e |
| D12 | kernel `cpu::read_rsp` (S07 slice68: safe `mov {}, rsp` wrapper — `unsafe` confined to the asm body, call sites need no `unsafe` block; host pin `read_rsp_is_nonzero_and_nests_down` proves the `fn` type) + `timer::IRQ_STACK` (`repr(C, align(16))` 8 KiB static, IRQ-owned like `TIMER_TICKS`) + `timer::tick_on_irq_stack` (records inner `RSP` volatile into `IRQ_INNER_RSP`, then gated tick) + `timer::timer_irq_rust` switch body (S07 slice68: `run_on_thread_stack(irq_top, tick_on_irq_stack)` — record runs on the IRQ stack, entry `RSP` restored before stub EOI/`iretq`; still no drain/dispatch in IRQ) + `timer::irq_stack_snapshot` (volatile `(base, inner)` read for the task-context proof line) + extended `bring_up_cpu_and_prove_exception` (`IRQSTACK ok=1 task=<0x...> irq=<0x...>` two-stack line after `TICK`, before the `#PF` probe) | `RSP` switch in IRQ context; raw static mutation | Post-EBS boot CPU; interrupt gate cleared IF (still cleared inside the inner — the switch never enables interrupts); PIC withholds IRQ0 until stub EOI so no nested use of the IRQ stack; top 16-aligned by construction; proof line under `cli` | `IRQSTACK ok=1` + `TICK ok=1` e2e |

| D13 | kernel `cpu::read_cr0` / `cpu::write_cr0` (S09 #37: `mov {}, cr0` / `mov cr0, {}`) + boot-uefi `WpOffGuard` RAII window (`enter` saves raw `CR0` + `clear_cr0_wp`, `Drop` restores it) | Privileged register read/write (valid at CPL0); clears `CR0.WP` so a CPL0 store to the read-only firmware PD table is legal | Post-EBS boot CPU, interrupts masked (`cli`) for the whole window (single CPU); `Drop` restores the exact saved raw value so every other `CR0` bit and `WP` survive; guard spans the swap, re-walk, and rollback stores | `USTACK ok=1` e2e (live PD-split swap) + host pins `cr0_wp_decode_pins_bit16_and_clear_preserves_other_bits` / `wp_guard_spans_swap_and_rollback_stores` |
| D14 | kernel `cpu::install_user_code_program` (S11 #57): `copy_nonoverlapping` into the `USER_CODE` static | Writes the executable user page before it is mapped U+X | Runs before the PD split while the firmware identity mapping is still writable; length checked against `USER_CODE_LEN`; guest-only (`cfg(not(test))`, host stub returns `false`) | `UCODE ok=1` e2e + host pin `user_syscall_program_pins_getpid_error_abi_and_supervisor_jump` |
| D15 | kernel `syscall_isr_stub_asm!` / `baseos_isr_syscall` (`global_asm!`, S11 #57) + `syscall_handler_rust` body: `extern "C"` fwd decl, `static mut SYSCALL_TABLE` via `addr_of_mut!`, `IrqGuard::enter` + `bind_syscall_probe_process` (slice3t: idempotent `spawn` + crate-private `set_current` on the same static) | Hand-written `int 0x80` entry (Win64 register remap, shadow space, align, `iretq`) + raw static mutation | DPL3 interrupt gate clears IF; single-threaded post-EBS boot owns the table; `GetPid`/`AbiVersion`/unknown-number never open user memory (no copy backend); registers saved/restored except the returned `rax` | Stub-ABI host pin `syscall_isr_stub_maps_abi_to_win64_and_returns_via_iretq`; `SYSCALL ok=1 n=2 ret=1` + `SYSCALL ok=0 n=99 ret=<wire -1>` + `SYSCALL ok=1 n=1 ret=1` e2e |

## E. Test-only `unsafe` (host `#[cfg(test)]`, fake tables — sound by fixture)

`load_*` 5-case gates, `fill_boot_info`/`fill_framebuffer`/
`exit_boot_services` scripted stands (incl. `from_raw_parts_mut` buffer
setup at 1682), `MEMMAP_BUF` identity asserts (1667/1818). Static-touching
tests serialize via `MEMMAP_TEST_LOCK`. These call the same unsafe fns as
the guest but with heap `Vec` fakes, so no firmware/hardware is touched.

## Shape pins (host tests)

- `boot-uefi`: `s05_unsafe_inventory_pins_boundary_shape` — this doc lists
  every §A–E site; boundary constants pinned
  (96/56/64/320/232, GOP 24/8/16/24/32, `GOP_INFO_MIN` 36, `MEMMAP_BUF_LEN`
  16384, `GET_MAP_MAX_ATTEMPTS` 4, `GET_MAP_POOL_SLACK` 4096,
  `STRUCTURAL_FAIL == usize::MAX`).
- `kernel`: `s05_unsafe_inventory_pins_cpu_boundary_shape` — this doc lists
  every §A/D site; `KERNEL_CODE_SEL` 0x08 / `KERNEL_DATA_SEL` 0x10,
  `VECTOR_DE` 0 / `VECTOR_PF` 14 / `EXCEPTION_VECTORS` 32,
  `PF_PROBE_ADDR` 0x500000000000, COM1 `0x3F8`/`+5`/`0x20`.

Follow-ups (not this slice): per-site invariant
docs beyond this table. Done: port-I/O safe wrappers (slice 2), CPU
gate/probe safe wrappers `gate_for` / `probe_addr_valid` (slice 3),
selector-pin enforcement + agreement test (slice 4), single-source probe
guard + pure CR3/EFER decode wrappers `cr3_pml4_base` / `efer_nxe_enabled`
(slice 5, host-only — live reads stay D7/D8), live register reads
`read_cr3` / `read_efer` moved into `cpu` (slice 6 — probes
call `kernel::cpu::read_*`), read+decode call-site unification onto
`cpu::cr3_pml4_base` / `cpu::efer_nxe_enabled` (slice 7 — REVIEW #246
wiring gap closed), guest port-I/O unification onto
`kernel::uart::{uart_init, com1_write_byte}` (slice 8, this slice —
guest holds no `out`/`in` `unsafe`; pre-EBS init included).
