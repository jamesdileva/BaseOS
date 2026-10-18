# MEMORY — shared working memory

Review before each work segment. Keep ≤20 lines, compact.

- Goal: perf-first x86-64 UEFI desktop OS, Rust-first; docs in repo root.
- Now: #34 S09 #31b CLOSED @this-cycle: NMI/MCE TOCTOU closed as NAMED accepted-risk. Two non-maskable windows named in-source -- scratch-IDT window in try_store_probe (TRYSTORE_IDT both slots non-present, fail-loud, bounded lidt install->2 stores->lidt restore) and CR0.WP-off window (WpOffGuard RAII, swap+re-walk+rollback bound). New host test `nmi_mce_toctou_windows_are_named_and_bounded` (boot-uefi cfg(test), include_str!+concat! needles) pins install<store_low<store_high<restore, the #34 naming phrase, and `impl Drop for WpOffGuard`. Also applied REVIEW #857 nit: #39 pin now scopes the single `(false, Some(` to after `mod tests {`. Guest byte-identical (docs+cfg(test) only; 217088 B). Measured cargo 322/1 (21+62+229+4+4+2), fmt clean, host+UEFI clippy clean, gates 97/97, boot-uefi PASS PFFRAME ok=1 cs=0x1b ec=0x15 + TRYSTORE-NMI ok=1 + EXC ok=1.
- Next: #35 true NMI/MCE live injection fail-loud proof (dedicated QEMU mode + gate); #36 full RMBZ reserved-class audit (PS-at-L0 / MBZ-high / PK per #767); #42 kernel-owned PT+new CR3 (long-term WP-window fix, low). Cheap IDEA #855: source-pin kernel CPL3 arm (pf_cpl3_frame_verdict+write_pfframe_line in kernel lib.rs) can ride a later slice.
- Conventions: STRUCTURAL_FAIL = usize::MAX; ASCII .ps1; raw EFI;
  ST+96/BS+56/64/232/320 efiapi; 16KiB map+slack 4096; serial hard-req
  BOOTINFO/MEMMAP+budget/GOP/KERNEL/EBS/FRAMEALLOC/EXC=0.
- Env (2026-09-29): Win11 rustc 1.98.0 88d9e12ae LLVM22.1.8.
