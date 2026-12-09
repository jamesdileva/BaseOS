# MEMORY - shared working memory

Review before each work segment. Keep <=20 lines, compact.

- Goal: perf-first x86-64 UEFI desktop OS, Rust-first; docs in repo root.
- Now: S13. #87 slice 2 DONE: live admin Identify over `-device nvme,serial=baseos`
  on q35. `live_nvme_enable(info,&mut alloc)` mints 2-page BAR0 (doorbells at
  0x1000), allocs/zeroes ASQ/ACQ/identify, IdentityWindow VA==PA assert,
  bring_up_admin + admin_identify_controller. Emits `NVME-HW ok=1 stage=identify
  bdf=24 bar0=0xc000000000 probe=0x8086 vid=0x1b36 ssvid=0x1af4 mqes=2047
  mdts=7 sn=baseos`. QEMU UEFI BOOT PASS. #87 can close.
- Bug found+fixed: NVME_CAP_MPSMIN_SHIFT was 16 (CQR/AMS bits) -> QEMU read as
  MPSMIN=1 -> `reason=page-size`. Spec value is 48; literal-bit tests pin it.
- Checks: kernel 461/461, boot-uefi host 76/76, gate control 226/226, clippy
  (kernel all-targets + boot-uefi uefi target) clean, fmt clean.
- Keep: fixture `NVME ok=1 src=fixture` line untouched; do NOT flip src=hw.
  Fixture bdf=24 pinned. Live proof is `NVME-HW` only.
- S15 DONE: #121 reconciled live NVMe path vs decided default. Queue RECONCILED
  (live proof uses same bounded-FIFO RequestQueue, q=8). Direct/borrowed view
  DIVERGENT: live bounces through identity-mapped io_data frame (copy), not
  Borrowed; gated on guest DMA. 535 pass/1 ignored, worklog entry appended.
- Next: S16 (roadmap, network hardware). #121 done; no open S15 threads.
- Conventions: STRUCTURAL_FAIL = usize::MAX; ASCII .ps1; raw EFI;
  ST+96/BS+56/64/232/320 efiapi; 16KiB map+slack 4096; no comments unless asked.
- Env: Win11, PowerShell 5.1 (no rg); QEMU+OVMF at C:\Users\j\msys64\ucrt64.
  `cargo fmt --all -- --check`, `cargo test -p baseos-kernel --lib`,
  `cargo test -p baseos-boot-uefi`,
  `cargo clippy -p baseos-kernel --lib --all-targets -- -D warnings`,
  `cargo clippy -p baseos-boot-uefi --target x86_64-unknown-uefi -- -D warnings`,
  `tools/qemu/test-boot-uefi-gates.ps1`, `tools/qemu/boot-uefi.ps1 -Machine q35`.
