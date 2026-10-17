# MEMORY — shared working memory

Review before each work segment. Keep ≤20 lines, compact.

- Goal: perf-first x86-64 UEFI desktop OS, Rust-first; docs in repo root.
- Now: S09 #37 IMPLEMENTED + QEMU-PROVEN @this-cycle (uncommitted -> committing). read_cr0/write_cr0/clear_cr0_wp/CR0_WP_BIT in cpu.rs; boot-uefi RAII `WpOffGuard` (save raw CR0, clear only WP, Drop restores exact saved) spans swap+re-walk+rollback stores (REVIEW #847 closed); gate retargeted `frame_writable`->`frame_present` (PRESENT-only); SPLIT_LIVE_SWAP_ENABLED=true; USTACK expected `ok=1 label=valid`. Measured: cargo 317/1 (21+59+227+4+4+2), fmt clean, host+UEFI clippy clean, gates 90/90, boot-uefi PASS serial `UMAP ok=1 stage=0 rsn=0 nxe=1 base=0xde12000 pt=0x4000 pd=0xde000e3` + `USTACK ok=1 label=valid`.
- Next: file REVIEW #847 reply (finding closed); #37 follow-up = kernel-owned page tables + new CR3 (scheduled). #33 ident-pin mapped CPL3 stack now satisfied by same re-enable -> flip #33 done. Then true CPL3 entry (execute user code) needs user-mode code mapping (#38/#39 rails).
- Conventions: STRUCTURAL_FAIL = usize::MAX; ASCII .ps1; raw EFI;
  ST+96/BS+56/64/232/320 efiapi; 16KiB map+slack 4096; serial hard-req
  BOOTINFO/MEMMAP+budget/GOP/KERNEL/EBS/FRAMEALLOC/EXC=0.
- Env (2026-09-29): Win11 rustc 1.98.0 88d9e12ae LLVM22.1.8.
