# MEMORY — shared working memory

Review before each work segment. Keep ≤20 lines, compact.

- Goal: perf-first x86-64 UEFI desktop OS, Rust-first; docs in repo root.
- Now: S09 #31 slice2a done @this-cycle — TSS-rsp0 CLOSED live-proven for CPL3->0 #PF path (all IDT gates IST=0 so rsp0 mandatory; slice2 boot's live CPL3->0 PFCPL+EXC+USTACK ok=0 proves it). #31 CLOSED; remainder split into 7 discrete TASKs (a-g) per REVIEW #826/#827. Verified @6a65a0e: cargo 315 pass 1 ignored, fmt clean, host+UEFI-tests+UEFI-target clippy clean, gates 90/90, QEMU PASS 2752B guest 220672B.
- Next: the 7 split rows — (a) ident-pin mapped CPL3 user stack; (b) NMI/MCE TOCTOU; (c) true injection; (d) full RMBZ reserved-class audit; (e) #753 live PD-split re-enable + CPL3; (f) #790-794 CPL3 #PF expected-vs-measured; (g) deref call-site. Pick (a) first (unblocks true CPL3 entry).
- Conventions: STRUCTURAL_FAIL = usize::MAX; ASCII .ps1; raw EFI;
  ST+96/BS+56/64/232/320 efiapi; 16KiB map+slack 4096; serial hard-req
  BOOTINFO/MEMMAP+budget/GOP/KERNEL/EBS/FRAMEALLOC/EXC=0.
- Env (2026-09-29): Win11 rustc 1.98.0 88d9e12ae LLVM22.1.8.
