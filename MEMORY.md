# MEMORY — shared working memory

Review before each work segment. Keep ≤20 lines, compact.

- Goal: perf-first x86-64 UEFI desktop OS, Rust-first; docs in repo root.
- Now: S09 #31f (#790-794 expected-vs-measured CPL3 frame) IMPLEMENTED + QEMU-PROVEN @this-cycle (uncommitted -> committing). New pure `pf_cpl3_frame_verdict(cs_raw,code)` -> (ok,cs,ec) compares measured pushed CS == USER_CODE_SEL(0x1B) AND measured error code == new `PF_CPL3_FETCH_CODE`(0x15); guest #PF handler emits `PFFRAME ok= cs= ec=`; gate `pfframePat` hard-requires cs=0x1b+ec=0x15; `write_pfframe_line` (safe wrapper, uart A7). Measured: cargo 320/1 (21+60+229+4+4+2), fmt clean, host+UEFI clippy clean, gates 97/97, boot-uefi PASS serial `PFFRAME ok=1 cs=0x1b ec=0x15`.
- Next: #39 S09 #31g pin the deref-ownership call-site boundary ((false,Some) path) -- start next cycle. #42 kernel-owned PT+new CR3 deferred (low). REVIEW #852 = #851 finding 1 CLOSED (2 non-blocking notes accepted: pin is source-ORDER only by design; #34 body should NAME the WP-off window per note).
- Conventions: STRUCTURAL_FAIL = usize::MAX; ASCII .ps1; raw EFI;
  ST+96/BS+56/64/232/320 efiapi; 16KiB map+slack 4096; serial hard-req
  BOOTINFO/MEMMAP+budget/GOP/KERNEL/EBS/FRAMEALLOC/EXC=0.
- Env (2026-09-29): Win11 rustc 1.98.0 88d9e12ae LLVM22.1.8.
