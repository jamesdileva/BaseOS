# MEMORY - shared working memory

Review before each work segment. Keep <=20 lines, compact.

- Goal: perf-first x86-64 UEFI desktop OS, Rust-first; docs in repo root.
- S15 DONE (#121): live NVMe path reconciled. Queue RECONCILED (same
  bounded-FIFO RequestQueue, q=8). Direct/borrowed DIVERGENT: live bounces
  through identity-mapped io_data frame (copy), not Borrowed; gated on guest
  DMA; tracked by board #122 (proposed, backlog — do not preempt S16).
- S16 DONE pending review #128 @7029045: NIC abstraction/driver/queues in
  `net.rs`; live q35+e1000 gates NIC-HW/RING/SVC/IRQ/LOSS/DROP/WIRE.
  NIC-WIRE live UDP peer drops seqs {2,5}: ok=1 missing=36 recovered=1,
  polls=43715 ns=279203715 nspp=6386 capns=102176000000 (~102s 16M cap).
  Fail closed `tsc-uncalibrated`/`no-poll-stats`; wire probe runs BEFORE
  loopback probes (QEMU keeps BMCR.LOOPBACK across CTRL.RST; missing=36 gate).
- Next: agent-b verify @7029045 -> close #128; do not start #122 unasked.
- Keep: fixture `NVME ok=1 src=fixture` untouched; do NOT flip src=hw;
  fixture bdf=24 pinned; live proof is `NVME-HW` only.
- Conventions: STRUCTURAL_FAIL = usize::MAX; ASCII .ps1; raw EFI;
  ST+96/BS+56/64/232/320 efiapi; 16KiB map+slack 4096; no comments unless asked.
- Env: Win11, PowerShell 5.1 (no rg); QEMU+OVMF at C:\Users\j\msys64\ucrt64.
  Checks: `cargo fmt --all -- --check`, `cargo test -p baseos-kernel --lib`,
  `cargo test -p baseos-boot-uefi`,
  `cargo clippy -p baseos-kernel --lib --all-targets -- -D warnings`,
  `cargo clippy -p baseos-boot-uefi --target x86_64-unknown-uefi -- -D warnings`,
  `tools/qemu/test-boot-uefi-gates.ps1`, `tools/qemu/boot-uefi.ps1 -Machine q35`.
