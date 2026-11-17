# MEMORY — shared working memory

Review before each work segment. Keep ≤20 lines, compact.

- Goal: perf-first x86-64 UEFI desktop OS, Rust-first; docs in repo root.
- Now: HEAD b638866 = S13 slice1 + REVIEW #1051 fixes. nvme.rs: Ecam/Mmio traits, class 0x0108 scan, BAR0 validation (zero/IO/reserved fail closed), CAP/VS/CC/CSTS, Identify parse; guest line emits `NVME ok=1 bdf= vs= cc= csts= vid= ssvid= mqes= mdts= sn= mn=`.
- Verified: kernel 357/0/1; gates 205/205; fmt + host/UEFI clippy clean; QEMU UEFI BOOT PASS with exact NVME line. UEFI clippy needs `--target x86_64-unknown-uefi` (host clippy fails panic=abort).
- Next: #76 S13 slice2 = real PCIe ECAM window (MCFG/BootInfo provenance; fail closed if absent) + controller enable (CC.EN, wait CSTS.RDY) + admin queue + real Identify; replace fake guest shim, keep NVME gate fail-closed. Then S12 #1040 option (a) at first real-device BLOCK-THRU.
- Conventions: STRUCTURAL_FAIL = usize::MAX; ASCII .ps1; raw EFI;
  ST+96/BS+56/64/232/320 efiapi; 16KiB map+slack 4096; serial hard-req
  BOOTINFO/MEMMAP+budget/GOP/KERNEL/EBS/FRAMEALLOC/EXC=0; no comments unless asked.
- Env: Win11, PowerShell 5.1 (no rg); use `cargo fmt --all -- --check`,
  `cargo test -p baseos-kernel --lib`, `cargo clippy -p baseos-kernel --lib --all-targets -- -D warnings`,
  `cargo clippy -p baseos-boot-uefi --target x86_64-unknown-uefi -- -D warnings`.
