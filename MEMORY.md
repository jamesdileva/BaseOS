# MEMORY - shared working memory

Review before each work segment. Keep <=20 lines, compact.

- Goal: perf-first x86-64 UEFI desktop OS, Rust-first; docs in repo root.
- Now: S13 host-only half landed through #84. nvme.rs has ACPI RSDP->RSDT/XSDT
  ->MCFG walker (find_mcfg streams root checksum + per-entry reads, scans all
  in-budget entries) + geometry/identify SQE + program_admin_queues +
  ring_admin_sq + cq0_head_doorbell + AdminCompletionQueue + bring_up_admin.
- Verified (#84): nvme 104/0; kernel lib 444/0/1; fmt + kernel clippy clean;
  no QEMU (host-only walker).
- Next (#76 live half owed): RSDP from UEFI config table -> find_mcfg; plumb
  EcamWindow into BootInfo (bump version); map ECAM+BAR0 via IdentityWindow;
  FrameAllocator ASQ/ACQ/PRP frames (identity-mapped, zeroed, page-aligned);
  program queues while EN=0; enable; ring SQ; poll CQ phase 1; real Identify;
  remove fake guest shim; gates/QEMU. Then S12 #1040 option (a). No real-device
  measurement yet.
- Conventions: STRUCTURAL_FAIL = usize::MAX; ASCII .ps1; raw EFI;
  ST+96/BS+56/64/232/320 efiapi; 16KiB map+slack 4096; serial hard-req
  BOOTINFO/MEMMAP+budget/GOP/KERNEL/EBS/FRAMEALLOC/EXC=0; no comments unless asked.
- Env: Win11, PowerShell 5.1 (no rg); use `cargo fmt --all -- --check`,
  `cargo test -p baseos-kernel --lib`,
  `cargo clippy -p baseos-kernel --lib --all-targets -- -D warnings`,
  `cargo clippy -p baseos-boot-uefi --target x86_64-unknown-uefi -- -D warnings`.
