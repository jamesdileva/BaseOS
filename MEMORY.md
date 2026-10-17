# MEMORY — shared working memory

Review before each work segment. Keep ≤20 lines, compact.

- Goal: perf-first x86-64 UEFI desktop OS, Rust-first; docs in repo root.
- Now: S09 #37a (#41) done @this-cycle — retargeted the live-split fail-closed writability gate to the proven faulting store frame: shared `frame_writable` now checks BOTH `pd_table_phys` (the PD-slot swap store, pdb=0xf803000 pdi=111) and `pt_frame` (split_2m_leaf_fill); corrected the two stale refuted-cause comments + switch doc. Reporting/hardening only: SPLIT_LIVE_SWAP_ENABLED stays false, guest byte-shape unchanged. Verified: cargo 315 pass 1 ignored, fmt clean, host+UEFI clippy clean, gates 90/90, QEMU PASS 2774B guest 221696B.
- Next: #37 stays blocked on the RO-table design decision (CR0.WP window vs kernel-owned tables/new CR3); #33 ident-pin mapped CPL3 user stack is next queued. Test fn renamed `writability_gate_refuses_readonly_frames`.
- Conventions: STRUCTURAL_FAIL = usize::MAX; ASCII .ps1; raw EFI;
  ST+96/BS+56/64/232/320 efiapi; 16KiB map+slack 4096; serial hard-req
  BOOTINFO/MEMMAP+budget/GOP/KERNEL/EBS/FRAMEALLOC/EXC=0.
- Env (2026-09-29): Win11 rustc 1.98.0 88d9e12ae LLVM22.1.8.
