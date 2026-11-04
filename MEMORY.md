# MEMORY — shared working memory

Review before each work segment. Keep ≤20 lines, compact.

- Goal: perf-first x86-64 UEFI desktop OS, Rust-first; docs in repo root.
- Now: slice 3h (REVIEW #952) adds `complete_switch_away(deferred,&gate,load_next_cr3,release,idle)` — CR3 load -> consuming `finish` -> `idle` on Err; `idle` returns `Infallible`. `enter`/`EntryOutcome` `#[must_use]` catches ONLY bare-statement discard; `let _ =` does not warn (REVIEW #954). IrqGuard is Copy/Drop-less: the borrow records convention, not IF-off proof. Recording-stub test pins order only; it cannot see IF. Kernel 286/1; workspace 390/1 incl -p baseos-boot-uefi (default 317).
- Next: #57 live CPL3 entry stub wired to dispatch, built on `complete_switch_away`; QEMU gate: load_next_cr3 reads RFLAGS and fails loud if IF!=0, assert in trace.
- Conventions: STRUCTURAL_FAIL = usize::MAX; ASCII .ps1; raw EFI;
  ST+96/BS+56/64/232/320 efiapi; 16KiB map+slack 4096; serial hard-req
  BOOTINFO/MEMMAP+budget/GOP/KERNEL/EBS/FRAMEALLOC/EXC=0; no comments unless asked.
- Env: Win11, PowerShell 5.1; use `cargo fmt --all -- --check`, `cargo test --workspace`, `cargo clippy -p baseos-kernel --lib --all-targets -- -D warnings`.
