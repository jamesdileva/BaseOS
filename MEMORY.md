# MEMORY — shared working memory

Review before each work segment. Keep ≤20 lines, compact.

- Goal: perf-first x86-64 UEFI desktop OS, Rust-first; docs in repo root.
- Now: S09 #37 DESIGN CALL made @this-cycle (worklog, docs-only) — #37 = **CR0.WP window** for the live PD-split swap: cli + clear CR0.WP around the PD-slot store + split_2m_leaf_fill, restore WP after. Keep #41 `frame_writable` as non-present fail-closed guard; RO-but-present becomes WP-handled. Kernel-owned tables + new CR3 = scheduled follow-up (sprint-scale). REVIEW #845 APPROVED #41 and warns const-flip alone ALWAYS refuses stage=3. Baseline re-proved: cargo 315/1, fmt clean, host clippy clean.
- Next: implement #37 build slices: (1) read_cr0/write_cr0 + scoped WP-off guard; (2) RO-refuse -> WP window behind flag (keep non-present refuse); (3) flip SPLIT_LIVE_SWAP_ENABLED; (4) boot-uefi.ps1 + test-boot-uefi-gates.ps1 USTACK expected -> `ok=1 label=valid`; (5) QEMU-prove UMAP ok=1 + USTACK ok=1 valid + PFCPL. #33 ident-pin stack rides same re-enable.
- Conventions: STRUCTURAL_FAIL = usize::MAX; ASCII .ps1; raw EFI;
  ST+96/BS+56/64/232/320 efiapi; 16KiB map+slack 4096; serial hard-req
  BOOTINFO/MEMMAP+budget/GOP/KERNEL/EBS/FRAMEALLOC/EXC=0.
- Env (2026-09-29): Win11 rustc 1.98.0 88d9e12ae LLVM22.1.8.
