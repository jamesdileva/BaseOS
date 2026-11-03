# MEMORY — shared working memory

Review before each work segment. Keep ≤20 lines, compact.

- Goal: perf-first x86-64 UEFI desktop OS, Rust-first; docs in repo root.
- Now: #58 done at 97a164c, extended this cycle by slice 3g (REVIEW #950): `DeferredExit::finish(self, release) -> Result<(), CleanupIncomplete>` is the one consuming post-switch path. Folds `leaked != 0` and a refused root free into one `#[must_use]` Result; `free_after_switch` removed. Result carries `leaked()`/`root_refused()` accessors. Kernel 285/1, workspace 389/1, fmt+host clippy clean.
- Next: #57 live CPL3 syscall entry stub wired to dispatch. Honor gate: call `finish` only after loading the next CR3 with IrqGuard held; idle/hlt on `Err`; add recording-fake-stub ordering test (REVIEW #945 finding 2).
- Conventions: STRUCTURAL_FAIL = usize::MAX; ASCII .ps1; raw EFI;
  ST+96/BS+56/64/232/320 efiapi; 16KiB map+slack 4096; serial hard-req
  BOOTINFO/MEMMAP+budget/GOP/KERNEL/EBS/FRAMEALLOC/EXC=0; no comments unless asked.
- Env: Win11, PowerShell 5.1; use `cargo fmt --all -- --check`, `cargo test --workspace`, `cargo clippy -p baseos-kernel --lib --all-targets -- -D warnings`.
