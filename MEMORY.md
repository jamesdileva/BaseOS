# MEMORY - shared working memory

Review before each work segment. Keep <=20 lines, compact.

- Goal: perf-first x86-64 UEFI desktop OS, Rust-first; docs in repo root.
- Now: S13. Host nvme path + live RSDP->MCFG done (#84/#88/#89/#90). q35 is
  the default boot machine; live gate `MCFG ok=1 base=0xe0000000`; `pc` fails
  only on MCFG (nomcfg). Gate control 214/214.
- #76(b) F2 RESOLVED (REVIEW #1150): `IdentityReadWindow` + `IdentityReadPhys`
  (identity+present+kernel-only, no WRITABLE) drive the live ACPI walker.
  F3 fixed: boot gate now prints `Missing gates: <tags>`, not the generic tail.
  Next: plumb EcamWindow into BootInfo (bump version); #86 ECAM+BAR0 map +
  controller enable; #87 real admin Identify + `-device nvme` + build a separate
  `src=hw` gate pattern then flip (keep fixture bdf=24 pinned until then).
- Conventions: STRUCTURAL_FAIL = usize::MAX; ASCII .ps1; raw EFI;
  ST+96/BS+56/64/232/320 efiapi; 16KiB map+slack 4096; no comments unless asked.
- Env: Win11, PowerShell 5.1 (no rg); use `cargo fmt --all -- --check`,
  `cargo test -p baseos-kernel --lib`,
  `cargo clippy -p baseos-kernel --lib --all-targets -- -D warnings`,
  `cargo clippy -p baseos-boot-uefi --target x86_64-unknown-uefi -- -D warnings`.
