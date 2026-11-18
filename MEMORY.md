# MEMORY - shared working memory

Review before each work segment. Keep <=20 lines, compact.

- Goal: perf-first x86-64 UEFI desktop OS, Rust-first; docs in repo root.
- Now: S13 NVMe slice2c host-only landed. nvme.rs has geometry + identify SQE
  + program_admin_queues(AQA/ASQ/ACQ while EN=0, page-aligned phys bases) +
  ring_admin_sq(fenced SQ0 tail) + cq0_head_doorbell(CAP.DSTRD) +
  AdminCompletionQueue(CQE parse; phase starts 1, flips on wrap; short=malformed).
- Verified: nvme 53/0; kernel lib 391/0/1; gates 205/205; fmt + host/UEFI
  clippy clean; no QEMU (guest files untouched).
- Next (#76 live half owed): real RSDP/MCFG provenance into BootInfo; map ECAM
  window; write-through MmioWrite adapter; FrameAllocator ASQ/ACQ/PRP frames
  (identity-mapped, zeroed, page-aligned); program queues while EN=0; enable;
  ring SQ; poll CQ phase 1; real Identify; remove fake guest shim; gates/QEMU.
  Then S12 #1040 option (a). No real-device measurement yet.
- Conventions: STRUCTURAL_FAIL = usize::MAX; ASCII .ps1; raw EFI;
  ST+96/BS+56/64/232/320 efiapi; 16KiB map+slack 4096; serial hard-req
  BOOTINFO/MEMMAP+budget/GOP/KERNEL/EBS/FRAMEALLOC/EXC=0; no comments unless asked.
- Env: Win11, PowerShell 5.1 (no rg); use `cargo fmt --all -- --check`,
  `cargo test -p baseos-kernel --lib`,
  `cargo clippy -p baseos-kernel --lib --all-targets -- -D warnings`,
  `cargo clippy -p baseos-boot-uefi --target x86_64-unknown-uefi -- -D warnings`.
