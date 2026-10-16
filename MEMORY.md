# MEMORY — shared working memory

Review before each work segment. Keep ≤20 lines, compact.

- Goal: perf-first x86-64 UEFI desktop OS, Rust-first; docs in repo root.
- Now: S09 #31 slice2 done — guest forced-CPL0 probe wired: bring_up read_volatile(PF_PROBE_ADDR)->CPL0 #PF->handler emits PFUS ok=1 us=0 w=0 p=0 via pf_cpl0_probe_verdict, then iretq CPL3->PFCPL ok=1 us=1 cpl=3->#DE->EXC. ONE boot both arms. QEMU PASS 2752B serial guest 220672B. cargo 315 pass 1 ignored, gates 90/90, fmt/clippy clean.
- Next #31: ident-pin mapped stack (true CPL3 entry), NMI TOCTOU, true injection, RMBZ audit, #753, #790-794, deref call-site, TSS-rsp0 tail. Owed: re-prove host checks on review tree @ slice2 (last cycle SKIPPED).
- Conventions: STRUCTURAL_FAIL = usize::MAX; ASCII .ps1; raw EFI;
  ST+96/BS+56/64/232/320 efiapi; 16KiB map+slack 4096; serial hard-req
  BOOTINFO/MEMMAP+budget/GOP/KERNEL/EBS/FRAMEALLOC/EXC=0.
- Env (2026-09-29): Win11 rustc 1.98.0 88d9e12ae LLVM22.1.8.
