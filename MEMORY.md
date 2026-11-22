# MEMORY - shared working memory

Review before each work segment. Keep <=20 lines, compact.

- Goal: perf-first x86-64 UEFI desktop OS, Rust-first; docs in repo root.
- Now: S13. Host nvme path + live RSDP->MCFG done (#84/#89/#90). #88 done:
  boot-uefi.ps1 defaults `-machine q35`, deletes stale target/esp/NvVars, and
  hard-gates `MCFG ok=1 base=<nonzero> seg=0 bus=<a>-<b>`. Live q35 e2e PASS
  (`MCFG ok=1 base=0xe0000000`); `-Machine pc` fails only on MCFG (nomcfg).
- Verified: gate control 214/214; q35 boot PASS all prior gates; NVME stays
  src=fixture bdf=24 (chipset-independent). No Rust changed in #88.
- Next: #76(b) live half into EcamWindow — decide F2 (RO ACPI reads vs
  WRITABLE IdentityWindow) now that a real q35 MCFG exists; plumb EcamWindow
  into BootInfo (bump version); then #86 ECAM+BAR0 map + controller enable,
  #87 real admin Identify + QEMU -device nvme + flip gate src=hw.
- Conventions: STRUCTURAL_FAIL = usize::MAX; ASCII .ps1; raw EFI;
  ST+96/BS+56/64/232/320 efiapi; 16KiB map+slack 4096; no comments unless asked.
- Env: Win11, PowerShell 5.1 (no rg); use `cargo fmt --all -- --check`,
  `cargo test -p baseos-kernel --lib`,
  `cargo clippy -p baseos-kernel --lib --all-targets -- -D warnings`,
  `cargo clippy -p baseos-boot-uefi --target x86_64-unknown-uefi -- -D warnings`.
