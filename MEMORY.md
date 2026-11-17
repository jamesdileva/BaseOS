# MEMORY — shared working memory

Review before each work segment. Keep ≤20 lines, compact.

- Goal: perf-first x86-64 UEFI desktop OS, Rust-first; docs in repo root.
- Now: HEAD 2aad174 = S13 slice2a + REVIEW #1057 fixes. nvme.rs: Ecam/Mmio/MmioWrite traits, MCFG parse (first entry authoritative; zero/inverted -> BadWindow, no fallback), EcamWindowReader over PhysRead, enable_controller(cc, max_polls) requires nonzero IOSQES/IOCQES (QueueNotConfigured), gates ready shortcut on CC.EN+RDY, writes (cc&!EN)|EN, bounded CSTS.RDY; guest still uses fake shim (unchanged).
- Verified: kernel 371/0/1; gates 205/205; fmt + host/UEFI clippy clean; no QEMU (guest untouched this segment). UEFI clippy needs `--target x86_64-unknown-uefi` (host clippy fails panic=abort).
- Next: #76 S13 slice2b = guest real MCFG/BootInfo provenance -> mapped ECAM, write-through MmioWrite adapter, admin queue (AQA/ASQ/ACQ written while EN=0; CC.IOSQES/IOCQES), real Admin Identify, then CC.EN as LAST step; drop fake guest shim, keep NVME gate fail-closed. Then S12 #1040 option (a) at first real-device BLOCK-THRU. No real-device measurement yet.
- Conventions: STRUCTURAL_FAIL = usize::MAX; ASCII .ps1; raw EFI;
  ST+96/BS+56/64/232/320 efiapi; 16KiB map+slack 4096; serial hard-req
  BOOTINFO/MEMMAP+budget/GOP/KERNEL/EBS/FRAMEALLOC/EXC=0; no comments unless asked.
- Env: Win11, PowerShell 5.1 (no rg); use `cargo fmt --all -- --check`,
  `cargo test -p baseos-kernel --lib`, `cargo clippy -p baseos-kernel --lib --all-targets -- -D warnings`,
  `cargo clippy -p baseos-boot-uefi --target x86_64-unknown-uefi -- -D warnings`.
