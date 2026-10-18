# MEMORY — shared working memory

Review before each work segment. Keep ≤20 lines, compact.

- Goal: perf-first x86-64 UEFI desktop OS, Rust-first; docs in repo root.
- Now: #39 S09 #31g CLOSED @this-cycle: host source-pin `trystore_call_site_owns_live_table_deref_safety` (boot-uefi cfg(test), include_str!+concat! needles) proves the live NMI/MCE call site passes `Some(live_table)` only under `if idtr_ok`, deref-after-guard, no `else` splits them, and `(false, Some(` occurs exactly once (pure-resolver unit test) after the live else arm -- never in try_store_probe. Guest byte-identical (test-only cfg). Measured: cargo 321/1 (21+61+229+4+4+2), fmt clean, host+UEFI clippy clean, gates 97/97, boot-uefi PASS PFFRAME ok=1 cs=0x1b ec=0x15 + TRYSTORE-NMI ok=1 + EXC ok=1, guest 217088 B.
- Next: #34 S09 #31b close the NMI/MCE TOCTOU window (host-pinned or explicit accepted-risk); NAMING the CR0.WP-off window from write_cr0(clear_cr0_wp) in boot-uefi main.rs is owed in #34 body (REVIEW #852 note). Cheap follow-up #855 (IDEA): source-pin CPL3 arm -> pf_cpl3_frame_verdict+write_pfframe_line in kernel lib.rs (same class, can ride #34). Then #35 true injection, #36 RMBZ, #42 kernel-owned PT+new CR3 (long-term WP-window fix, low).
- Conventions: STRUCTURAL_FAIL = usize::MAX; ASCII .ps1; raw EFI;
  ST+96/BS+56/64/232/320 efiapi; 16KiB map+slack 4096; serial hard-req
  BOOTINFO/MEMMAP+budget/GOP/KERNEL/EBS/FRAMEALLOC/EXC=0.
- Env (2026-09-29): Win11 rustc 1.98.0 88d9e12ae LLVM22.1.8.
