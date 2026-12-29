#Requires -Version 5.1
<#
.SYNOPSIS
  S01 UEFI guest boot: builds baseos-boot-uefi for x86_64-unknown-uefi,
  stages it as EFI/BOOT/BOOTX64.EFI on a QEMU virtual-FAT ESP, boots OVMF
  with serial-to-file capture, and asserts the S01 guest marker
  (BASEOS-S01-BOOT-MARKER, see crates/serial-marker/src/lib.rs) is present.
  Exits 0 on PASS, non-zero on FAIL (no false-positive passes).

  Unlike tools/qemu/smoke.ps1 (SeaBIOS, no guest), the marker assert here is
  REQUIRED: a missing marker means the guest never ran. OVMF firmware is
  likewise required (fail fast when absent).
#>
param(
  [int]$TimeoutSec = 20,
  [string]$LogDir = "target",
  [ValidateSet("tcg","whpx")][string]$Accel = "tcg",
  [ValidateSet("pc","q35")][string]$Machine = "q35"
)
$ErrorActionPreference = "Stop"

Write-Output "=== BaseOS UEFI guest boot (S07 slice63: C2 emulator compare, accel=$Accel, machine=$Machine) ==="
Write-Output "Accelerator: $Accel (SWITCH-LAT cycles are emulator-relative, C2; TCG default, WHPX opt-in)"
Write-Output "Machine: $Machine (q35 default since S13 #88: ACPI MCFG present; pc has no MCFG)"

# --- 1. Build the guest (debug; .efi artifact, never committed) ---
cargo build -p baseos-boot-uefi --target x86_64-unknown-uefi
if ($LASTEXITCODE -ne 0) {
  Write-Output "GUEST BUILD FAIL (cargo build exit $LASTEXITCODE)"
  exit 1
}
$efi = Join-Path $PSScriptRoot "../../target/x86_64-unknown-uefi/debug/bootx64.efi"
$efi = [System.IO.Path]::GetFullPath($efi)
if (-not (Test-Path -LiteralPath $efi)) {
  Write-Output "GUEST BUILD FAIL (missing artifact $efi)"
  exit 1
}
Write-Output ("Guest: " + $efi + " (" + (Get-Item -LiteralPath $efi).Length + " bytes)")

# --- 2. Stage the ESP (gitignored target/, local-only) ---
$esp = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot "../../target/esp"))
$bootdir = Join-Path $esp "EFI/BOOT"
New-Item -ItemType Directory -Force -Path $bootdir | Out-Null
Copy-Item -LiteralPath $efi -Destination (Join-Path $bootdir "BOOTX64.EFI") -Force
Write-Output "ESP staged at $bootdir\BOOTX64.EFI"

# S13 #88: OVMF writes an NvVars file into the ESP root. A stale one (from a
# prior boot on a different machine) can pin the NVRAM boot order and drop the
# next boot to the UEFI shell instead of BOOTX64.EFI. Delete it every run.
$espNvVars = Join-Path $esp "NvVars"
if (Test-Path -LiteralPath $espNvVars) { Remove-Item -LiteralPath $espNvVars -Force }

# --- 3. OVMF/EDK2 firmware (required for S01: fail fast when absent) ---
function Find-OvmfCode {
  $candidates = @()
  if ($env:OVMF_CODE) { $candidates += $env:OVMF_CODE }
  try {
    $qemuExe = (Get-Command "qemu-system-x86_64" -ErrorAction Stop).Source
    $qemuBin = Split-Path $qemuExe
    $qemuShare = Join-Path (Split-Path $qemuBin) "share/qemu"
    $candidates += (Join-Path $qemuShare "edk2-x86_64-code.fd")
    $candidates += (Join-Path $qemuShare "OVMF_CODE.fd")
  } catch { }
  $candidates += @(
    "/usr/share/OVMF/OVMF_CODE.fd",
    "/usr/share/edk2/x86_64/OVMF_CODE.fd",
    "/usr/share/qemu/edk2-x86_64-code.fd",
    "C:\Program Files\qemu\share\edk2-x86_64-code.fd"
  )
  foreach ($c in $candidates) {
    if ($c -and (Test-Path -LiteralPath $c)) { return $c }
  }
  return $null
}

$ovmf = Find-OvmfCode
if (-not $ovmf) {
  Write-Output "OVMF: MISSING (S01 UEFI boot requires edk2-x86_64-code.fd; set OVMF_CODE env var)"
  exit 1
}
Write-Output "OVMF: FOUND at $ovmf"

# --- 4. Serial-to-file capture setup (log dir first: vars live here too) ---
$logAbs = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot "../../$LogDir"))
New-Item -ItemType Directory -Force -Path $logAbs | Out-Null
$serialLog = Join-Path $logAbs "qemu-uefi-serial.log"
$stdoutLog = Join-Path $logAbs "qemu-uefi-stdout.log"
foreach ($f in @($serialLog, $stdoutLog)) {
  if (Test-Path -LiteralPath $f) { Remove-Item -LiteralPath $f -Force }
}
New-Item -ItemType File -Force -Path $serialLog | Out-Null

# --- 5. OVMF vars store (writable NVRAM, gitignored target/, local-only) ---
# OVMF runs from split flash images: code (readonly) + vars (writable).
# Regenerated every run (review #17 finding 1): a reused vars store carries
# stale NVRAM boot-order across runs, which can mask ESP/boot-entry changes.
# A blank 528 KiB store is enough — EDK2 reformats it on first boot.
$varsFd = Join-Path $logAbs "ovmf-vars.fd"
if (Test-Path -LiteralPath $varsFd) { Remove-Item -LiteralPath $varsFd -Force }
[System.IO.File]::WriteAllBytes($varsFd, [byte[]]::new(540672))
Write-Output "OVMF vars: $varsFd"

# S13 #94 slice 3b: the second admin command is Identify Namespace on NSID 1,
# which only succeeds when the controller actually exposes namespace 1. Attach a
# fixed-size raw backing file (1 MiB / 512 B LBA => NSZE = NCAP = 2048) so the
# live witness has real non-zero NSZE/NCAP to read back.
$nvmeDisk = Join-Path $logAbs "nvme-ns.raw"
# S13 slice5b: seed LBA 0 with a known magic every run so the live Read on the
# created I/O queue is verified by content, not just by a coherent completion.
[byte[]]$nvmeBytes = [byte[]]::new(1048576)
[byte[]]$nvmeMagic = [System.Text.Encoding]::ASCII.GetBytes("BASEOS-NVME-IO!")
[Array]::Copy($nvmeMagic, $nvmeBytes, $nvmeMagic.Length)
[System.IO.File]::WriteAllBytes($nvmeDisk, $nvmeBytes)
$nvmeDiskQemu = $nvmeDisk -replace "\\", "/"
Write-Output "NVMe namespace backing: $nvmeDisk"

# QEMU virtual-FAT drive: the ESP directory is exposed as a disk, so no
# FAT-image tooling (mtools) is needed on the Windows host. OVMF boots via
# pflash (its standard path: code readonly + vars writable) — `-bios` cannot
# load the 3.5 MB code image ("could not load PC BIOS"). Forward slashes
# keep backslashes (and the drive-letter colon) unambiguous to QEMU's option
# parser.
$espFat = $esp -replace "\\", "/"
$ovmfQemu = $ovmf -replace "\\", "/"
$varsQemu = $varsFd -replace "\\", "/"
$serialQemu = $serialLog -replace "\\", "/"

# S16 #128 slice2b: start the host UDP L2 peer BEFORE QEMU so the live NIC-WIRE
# probe reaches an external wire (not PHY loopback). QEMU's socket netdev sends
# raw Ethernet frames to PeerPort and receives echoed frames on LocalPort; the
# peer swaps the MAC pair and drops the injected seq set (0x24 = seqs 2,5).
$nicPeerPort = 24000 + (Get-Random -Minimum 0 -Maximum 2000)
$nicLocalPort = $nicPeerPort + 2000
$peerScript = Join-Path $PSScriptRoot "nic-wire.ps1"
$peerLog = Join-Path $logAbs "nic-wire-peer.log"
if (Test-Path -LiteralPath $peerLog) { Remove-Item -LiteralPath $peerLog -Force }
$peerProc = Start-Process -FilePath "powershell.exe" -ArgumentList @(
  "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", $peerScript,
  "-PeerPort", $nicPeerPort, "-LocalPort", $nicLocalPort,
  "-DropMask", 36, "-FrameCount", 8, "-TimeoutSec", ($TimeoutSec + 20),
  "-LogPath", $peerLog) -PassThru -WindowStyle Hidden
Start-Sleep -Milliseconds 500

$qemuArgs = @(
  "-display", "none",
  "-accel", $Accel,
  "-machine", $Machine,
  "-m", "256",
  "-drive", ("if=pflash,format=raw,unit=0,file=" + $ovmfQemu + ",readonly=on"),
  "-drive", ("if=pflash,format=raw,unit=1,file=" + $varsQemu),
  "-drive", ("file=fat:rw:" + $espFat + ",format=raw"),
  # S13 #87/#94: a real NVMe controller on the PCIe root complex with one
  # namespace backed by the raw file created above. `serial=baseos` pins the
  # Identify Controller serial so the live witness proves the payload came from
  # the emulated device (not a fixture); the namespace makes Identify Namespace
  # on NSID 1 succeed with real NSZE/NCAP.
  "-drive", ("if=none,id=nvmedisk,format=raw,file=" + $nvmeDiskQemu),
  "-device", "nvme,serial=baseos,drive=nvmedisk",
  # S16 slice3b: a real e1000 (82540EM, vid=0x8086 did=0x100e) on the PCIe root
  # complex so the live NIC probe must locate it over the MCFG ECAM window and
  # read STATUS through an identity-proven BAR0 window. S16 #128 slice2b: the
  # netdev is a socket UDP wire to the host peer above, so NIC-WIRE drives real
  # external-wire frames; all earlier loopback probes are PHY-internal and
  # unaffected by the backend.
  "-netdev", ("socket,id=nic0,udp=127.0.0.1:" + $nicPeerPort + ",localaddr=127.0.0.1:" + $nicLocalPort),
  "-device", "e1000,netdev=nic0",
  "-serial", ("file:" + $serialQemu),
  "-no-reboot"
)
Write-Output ("QEMU args: qemu-system-x86_64 " + ($qemuArgs -join " "))

$proc = Start-Process -FilePath "qemu-system-x86_64" -ArgumentList $qemuArgs `
  -PassThru -NoNewWindow `
  -RedirectStandardOutput $stdoutLog -RedirectStandardError ($stdoutLog + ".err")
Start-Sleep -Seconds $TimeoutSec

if (-not $proc.HasExited) {
  Stop-Process -Id $proc.Id -Force
  $proc.WaitForExit(5000) | Out-Null
}
if (-not $peerProc.HasExited) { [void]$peerProc.WaitForExit(3000) }
if (-not $peerProc.HasExited) { Stop-Process -Id $peerProc.Id -Force }
if (Test-Path -LiteralPath $peerLog) {
  Write-Output ("NIC wire peer: " + (Get-Content -LiteralPath $peerLog | Select-Object -Last 1))
}

$size = 0
if (Test-Path -LiteralPath $serialLog) { $size = (Get-Item -LiteralPath $serialLog).Length }
Write-Output "Serial log: $serialLog (${size} bytes)"

# Must match crates/serial-marker/src/lib.rs::SERIAL_MARKER (see also
# tests/serial_marker.rs sync test); literal here because PS cannot
# import the Rust const without a build step.
$marker = "BASEOS-S01-BOOT-MARKER"
$serialText = ""
if (Test-Path -LiteralPath $serialLog) {
  $serialText = (Get-Content -LiteralPath $serialLog -Raw -ErrorAction SilentlyContinue)
}
if ($serialText -and $serialText.Contains($marker)) {
  Write-Output "Serial marker: FOUND ($marker)"
  $bootinfo = "BOOTINFO valid=1"
  $memmap = "MEMMAP ok=1"
  $notrunc = "truncated=0"
  # #59a/#7: budget baseline fields sit on the MEMMAP line after truncated;
  # hard-require them so a regression that drops the fields fails e2e.
  $mapsize = "map_size="
  $descsize = "desc_size="
  $fb = "FB present=1"
  $gop = "GOP ok=1"
  $ebs = "EBS ok=1"
  $kernel = "KERNEL ok=1"
  $framealloc = "FRAMEALLOC ok=1"
  $paging = "PAGING ok=1"
  $perm = "PERM ok=1"
  # S04 slice 25 (REVIEW #168 nits 1+2): GUARD gate is a same-line regex
  # `GUARD ok=1 [^\r\n]*passed=7/7(\s|$)` — the literal space after `ok=1`
  # stops `ok=10`/`ok=1x` false-passing via the `ok=1` substring (same class
  # as #158 finding 1 / #162 nit for PERMAUDIT W), pinning `passed=7/7`
  # stops a future coverage shrink (e.g. 6/6) passing on `ok=1` alone, and
  # `[^\r\n]*` keeps the pin same-line so a newline-split `ok=1` / passed
  # pair fails. See tools/qemu/test-boot-uefi-gates.ps1 for the control.
  $guardPat = "GUARD ok=1 [^\r\n]*passed=7/7(\s|$)"
  # S09 slice1 (REVIEW #620 containment definition): USER gate mirrors the
  # GUARD gate — `USER ok=1 [^\r\n]*passed=9/9(\s|$)` pins the U/S-isolation
  # pin (user-ok / NX-refuse / kernel-refuse / invalid-contained) plus the
  # coverage count, same-line so a newline-split pair fails. Slice2a
  # (REVIEW #622 risk 1) grows 7/7 to 9/9 with the NX readable-but-no-exec
  # pair. See tools/qemu/test-boot-uefi-gates.ps1 for the control.
  $userPat = "USER ok=1 [^\r\n]*passed=9/9(\s|$)"
  $permaudit = "PERMAUDIT ok=1"
  # REVIEW #153 gap (2): `ok` is walk-success, independent of `w`, so a w=0
  # regression still matched the substring above. Hard-require the W bit on
  # the same line via regex (slice19 gate tightening; baseline OVMF is w=1).
  # Slice 22 tightens `w=1` with `(\s|$)` so `w=10` no longer matches
  # (REVIEW #158 finding 1); see tools/qemu/test-boot-uefi-gates.ps1.
  $permauditWPat = "PERMAUDIT ok=1 [^\r\n]* w=1(\s|$)"
  # S04 slice 27 (#147r4 user/nx report-only closeout): `user`/`nx` stay
  # value-free by design (baseline OVMF is user=0 nx=0, but a future NX/SMEP
  # policy may flip nx/user -- do NOT pin 0). Hard-require the field SHAPE
  # same-line instead so a dropped/truncated/multi-char field fails e2e:
  # ` user=[01] ` (literal trailing space = single-char boundary, consumed
  # once) then `[^\r\n]*nx=[01](\s|$)` (space before w=1 or line end).
  # S04 slice 28 (#182 nit2 carried): `user=[01]` now uses `[ \t]`
  # instead of the slice-27 literal space. `[ \t]` pins the same
  # single-char boundary (space/tab, same-line) without assuming only
  # spaces; `(\s|$)` was rejected mid-line here because `\s` matches
  # `\n` and let a newline-split `user`/`nx` pair false-pass (caught by
  # the gate test this slice). `nx` keeps `(\s|$)` because it sits
  # before ` w=` or line-end, consistent with `w=1(\s|$)`.
  # VALUE/boundary policy (REVIEW #184 nit2, one place): PERMAUDIT lines
  # assume field order phys/user/nx/w. VALUES stay value-free ([01] shape,
  # never pinned 0) so a future NX/SMEP policy flipping user/nx still
  # passes shape. BOUNDARIES are trailing-class choices per position:
  # mid-line `user` uses `[ \t]` (single same-line blank: space/tab,
  # consumed once) because `(\s|$)` matches `\n` and false-passed the
  # newline-split pair; line-terminal `nx`/`w` use `(\s|$)` (space or
  # line-end) since a field or EOL always follows. Same rule mirrors to
  # PERMAUDIT2.
  $permauditUNPat = "PERMAUDIT ok=1 [^\r\n]* user=[01][ \t][^\r\n]*nx=[01](\s|$)"
  # S04 slice 20 (REVIEW #147 risk 1 multi-probe): second low-RAM probe on
  # its own line. Slice 21 gates `w=1` same-line (baseline measured w=1 on
  # OVMF in slice 20); `user`/`nx` stay reporting-only by design.
  # Slice 22 tightens both W patterns with `(\s|$)` (finding 1).
  $permaudit2 = "PERMAUDIT2 ok=1"
  $permaudit2WPat = "PERMAUDIT2 ok=1 [^\r\n]* w=1(\s|$)"
  # Slice 27 mirror for the low-RAM probe (same shape gate, same rationale).
  $permaudit2UNPat = "PERMAUDIT2 ok=1 [^\r\n]* user=[01][ \t][^\r\n]*nx=[01](\s|$)"
  # S04 slice 36 viol-enforcement policy (fail-closed, #139 note 1 RMBZ):
  # `RMBZ ok=1 [^\r\n]*viol=0(\s|$)` mirrors the GUARD + W gates — the
  # literal space after `ok=1` stops `ok=10`/`ok=1x` false-passing,
  # same-line `[^\r\n]*` stops a newline-split `ok=1` / viol pair, and
  # `viol=0(\s|$)` pins the count at zero so any viol>0 fails e2e.
  # Value gate (not value-free): reserved violations must always be zero,
  # unlike user/nx which stay shape-only for the future NX/SMEP flip.
  # Defense in depth with the guest: probe_rmbz forces ok=0 on viol>0 via
  # rmbz_audit_ok, so a viol>0 boot fails both the ok=1 and viol=0 pins.
  # `nxen`/`walks` ride along reporting-only (not gated) this slice.
  $rmbzPat = "RMBZ ok=1 [^\r\n]*viol=0(\s|$)"
  $thread = "THREAD ok=1"
  $threadRun = "THREAD-RUN id=2"
  $threadCs = "THREAD-CS ok=1 iter=16"
  $threadSave = "THREAD-SAVE ok=1"
  $threadPong = "THREAD-PONG ok=1"
  $threadPongRun = "THREAD-PONG-RUN id=1"
  $schedSwitch = "SCHED-SWITCH ok=1 from=1 to=2"
  # S07 slice58 (QEMU count=16 confirm, REVIEW #554 risk 1): the N-loop emits
  # 16 timed hops per boot, so e2e must pin the population count, not just
  # presence -- `count=16` fails if sampling regresses to n=1 or balloons.
  # `valid=0` rides along (no tail yet until N grows toward 1000).
  $switchLat = "SWITCH-LAT ok=1 count=16"
  $threadJump = "THREAD-JUMP ok=1 id=2"
  $threadJumpRun = "THREAD-JUMP-RUN id=2"
  # S06 slice22 R3 (REVIEW #368 fail-loud refusal): the forced-refusal demo
  # must prove the gates refused -- require the `THREAD-JUMP ok=0 id=0`
  # refusal shape AND forbid the `THREAD-JUMP-REFUSAL-FAIL` gate-accept
  # marker. The old demo emitted ok=0 on both branches (tautology), so a
  # regressed gate still printed ok=0 and passed; now accept emits only
  # the FAIL marker (no ok=0) and skips the live jump (no ok=1 either).
  $threadJumpRefusal = "THREAD-JUMP ok=0 id=0"
  $refusalFail = "THREAD-JUMP-REFUSAL-FAIL"
  # S06 slice26b (multi-hop 1->2->3->1 live jmp chain): each live `jmp`
  # landing prints its hop before resolving the next leg, so the serial
  # must carry hop=2 then hop=3 then hop=1 IN ORDER plus the terminal
  # `THREAD-JUMP-CHAIN ok=1 chain=1231` line. Order matters: a 1->3->2
  # scramble must fail even though all three hop lines are present.
  $chainHop2 = "THREAD-JUMP-CHAIN hop=2"
  $chainHop3 = "THREAD-JUMP-CHAIN hop=3"
  $chainHop1 = "THREAD-JUMP-CHAIN hop=1"
  $chainOk = "THREAD-JUMP-CHAIN ok=1 chain=1231"
  # S06 slice27b (live-carry cursor + guest join/exit): the static cursor
  # must prove 3 carried legs with no fresh replay, and the join/exit
  # probe must prove exit_current + join live (REVIEW #421 gaps 1+2).
  $chainCursor = "CHAIN-CURSOR ok=1 legs=3"
  $schedExit = "SCHED-EXIT ok=1 exited=2 resumed=3"
  $schedJoin = "SCHED-JOIN ok=1 joined=2"
  $schedStat = "SCHED-STAT ok=1 total=3 r1=1 r2=1 r3=1"
  $schedFair = "SCHED-FAIR ok=1 total=30 r1=10 r2=10 r3=10 spread=0"
  $schedTrace = "SCHED-TRACE ok=1 n=3 t0=2 t1=3 t2=1"
  $schedTraceX = "SCHED-TRACE-X ok=1 n=2 t0=2 t1=3"
   $schedTick = "SCHED-TICK ok=1 q=4 used=4 expired=1 next=3"
   # S07 slice14 (timer IRQ0 enable): PIC remap + PIT 100Hz + sti must deliver
   # the first tick before the #PF/#DE chain. Same-line shape mirrors the
   # GUARD gate (literal space after ok=1 stops ok=10 false-passing).
   $tickPat = "TICK ok=1 [^\r\n]*ticks=[1-9][0-9]*(\s|$)"
  # S08 slice2 (preemption probe): the sti window must prove BOTH halves of
  # the sti_window_ready gate - cumulative ticks AND preempted-workload
  # progress - on one line. Same-line shape mirrors the TICK gate (literal
  # space after ok=1 stops ok=10 false-passing, [1-9] stops ticks=0/work=0).
  # S08 slice3 (trace capture): the used hlt-spin count rides on the same
  # line so a parameter change is comparable before/after; spins=[0-9]+
  # requires the field present while tolerating a 0-spin immediate wakeup.
  # S08 slice4 (knob report, REVIEW #605 note 1): batch/target ride on the
  # same line because spins couples to work when work-bound - both required
  # so a tick-bound vs work-bound change stays legible.
  $stiPat = "STI ok=1 [^\r\n]*ticks=[1-9][0-9]*[^\r\n]*work=[1-9][0-9]*[^\r\n]*spins=[0-9]+[^\r\n]*batch=[0-9]+[^\r\n]*target=[0-9]+(\s|$)"
  # S07 slice68 (nit 3 RSP-switch proof): the IRQ body runs on the dedicated
  # IRQ stack while dispatch stays on the task stack. Same-line regex mirrors
  # the PF gate: literal space after ok=1 stops ok=10 false-passing,
  # [^\r\n]* keeps both hex fields same-line, (\s|$) terminates the irq field.
  $irqstackPat = "IRQSTACK ok=1 [^\r\n]*task=0x[0-9a-f]+[^\r\n]*irq=0x[0-9a-f]+(\s|$)"
   $exc = "EXC ok=1 vector=0"
  # S04 #168n6 live-#PF (REVIEW #229 cheapest disconfirm): the guest touches
  # the unmapped PF_PROBE_ADDR guard, so the PF stub must emit
  # `PF ok=1 vector=14 code=0x... addr=0x...` before chaining into #DE.
  # Same-line regex mirrors the RMBZ/GUARD gates: literal space after ok=1
  # stops ok=10 false-passing, [^\r\n]* keeps code/addr same-line, hex pins
  # stop dropped fields, (\s|$) terminates the addr field.
  $pfPat = "PF ok=1 vector=14 [^\r\n]*code=0x[0-9a-f]+[^\r\n]*addr=0x[0-9a-f]+(\s|$)"
  # S09 slice2cg live-CPL3 #PF path (REVIEW #799/#801: supersedes the
  # slice2b supervisor PFUS proof — the single guest fault is now the
  # CPL3 fetch-fault entry, so the handler emits PFCPL instead of PFUS):
  # the #PF stub captures the pushed CS into R9 and the handler emits
  # `PFCPL ok=1 us=1 cpl=3` for vector 14 + U/S=1 + CPL 3.
  # Value gate (not value-free): us must be 1 and cpl 3 — any supervisor
  # fault, wrong vector, or CPL0 delivery prints ok=0 fail-closed.
  # Mid-line `us` uses `[ \t]` (single same-line blank, mirrors the
  # PERMAUDIT user pin: `(\s|$)` would match `\n` and false-pass a
  # newline-split pair); line-terminal `cpl` uses `(\s|$)`.
  $pfcplPat = "PFCPL ok=1 [^\r\n]*us=1[ \t][^\r\n]*cpl=3(\s|$)"
  # S09 #31 slice2 forced-CPL0-probe (REVIEW #824 owed; reinstates the
  # slice2b supervisor PFUS proof alongside PFCPL, NOT a supersession):
  # the guest volatile-reads the unmapped PF_PROBE_ADDR guard at CPL0, so
  # the #PF handler emits `PFUS ok=1 us=0 w=0 p=0` via the combined
  # `pf_cpl0_probe_verdict` (vector + U/S=0 + CR2 + CPL0) before chaining
  # into the CPL3 entry. Same-line shape mirrors PFCPL: literal space after
  # `ok=1` stops `ok=10` false-passing, mid-line `us`/`w` use `[ \t]`
  # (single same-line blank; `(\s|$)` would match `\n` and false-pass a
  # newline-split pair), line-terminal `p` uses `(\s|$)`.
  $pfusPat = "PFUS ok=1 [^\r\n]*us=0[ \t][^\r\n]*w=0[ \t][^\r\n]*p=0(\s|$)"
  # S09 #31f (#790-794 expected-vs-measured frame): `PFCPL` only pins
  # `cs & 3 == 3`, so the handler also emits `PFFRAME ok=1 cs=0x1b ec=0x15`
  # comparing the *measured* pushed CS + error code against the *expected*
  # `iretq` constants (USER_CODE_SEL 0x1B, PF_CPL3_FETCH_CODE 0x15).
  # Value gate (not value-free): literal space after `ok=1` stops `ok=10`
  # false-passing, mid-line `cs` uses `[ \t]` (single same-line blank;
  # `(\s|$)` would match `\n` and false-pass a newline-split pair), the
  # exact measured selector/code are pinned, and `(\s|$)` terminates `ec`.
  $pfframePat = "PFFRAME ok=1 [^\r\n]*cs=0x1b[ \t][^\r\n]*ec=0x15(\s|$)"
  # S09 slice2bt TRYSTORE rok hard-require (#30, REVIEW #765 R1 + #767:
  # three green rok=1 boots slice2bq+br+bs): the bounded #PF-catch must prove
  # walk==CPU (low=0 high=1) with the historic code (hcode=0x3 = P+W present
  # supervisor-write) AND the live emission proof (rok=1 = fault RIP decodes
  # to 48 89 07). Value gate (not value-free): any low=1, high=0, wrong code,
  # or rok=0 prints fail-closed. Same-line shape mirrors the PFUS/RMBZ gates:
  # literal space after TRYSTORE stops prefix false-passing, [^\r\n]* keeps
  # all fields same-line, (\s|$) terminates rok. lcode=0x0 rides pinned (low
  # no-fault reports 0). See tools/qemu/test-boot-uefi-gates.ps1.
  $trystorePat = "TRYSTORE low=0 high=1 [^\r\n]*lcode=0x0[^\r\n]*hcode=0x3[^\r\n]*rok=1(\s|$)"
  # S09 slice2by NMI/MCE live readback (#30, REVIEW #781 cheapest
  # disconfirm) + slice2bz (#30, REVIEW #782 finding 1 SIDT pin): the guest
  # captures the live IDTR via `sidt` inside the `lidt` window, checks
  # base+limit, reads slots 2/18 via the LIVE base, and emits
  # `TRYSTORE-NMI ok=1 nmi=0 mce=0 idtr=1` (`ok = idtr && !nmi && !mce`).
  # Value gate (not value-free): any present NMI/MCE or IDTR mismatch prints
  # ok=0 fail-closed. Same-line shape mirrors the TRYSTORE gate: literal
  # space after ok=1 stops ok=10 false-passing, [ \t] mid-line keeps
  # nmi/mce/idtr same-line (`(\s|$)` would match `\n` and false-pass a split
  # pair), (\s|$) terminates idtr. See test-boot-uefi-gates.ps1.
  $trystoreNmiPat = "TRYSTORE-NMI ok=1 [^\r\n]*nmi=0[ \t][^\r\n]*mce=0[ \t][^\r\n]*idtr=1(\s|$)"
  # S09 #37 live PD-split swap re-enabled; #44 retires its CR0.WP window by
  # swapping CR3 to a kernel-owned root (OWNEDPT), so the split target is
  # writable RAM: the guest installs the 4-page U+W+NX map (alloc-4 + bound
  # store+flush through the live PT, 4K base) then re-walks to
  # `USTACK ok=1 label=valid`. Value gate (not value-free): literal space
  # after `ok=1` stops ok=10 false-passing, [^\r\n]* keeps the label
  # same-line, label must be exactly `valid` (perms-refused/walk-failed now
  # fail), and (\s|$) terminates it.
  $ustackPat = "USTACK ok=1 [^\r\n]*label=valid(\s|$)"
  # S10 slices 2-3 (board #49/#50) live process lifecycle: the guest
  # spawns/starts/terminates two processes over frames from the one threaded
  # allocator, releases both per-process address-space roots plus every frame
  # page, and must report both terminations plus all four owned handles
  # released. Value gate: literal space after `ok=1` stops ok=10, mid-line
  # `spawned`/`terminated` use `[ \t]` (a `\s` there would match a
  # newline-split pair), and line-terminal `released=4` / `freed=5` /
  # `roots=2` pins lock the exact cleanup counts.
  $procPat = "PROC ok=1 [^\r\n]*spawned=2[ \t][^\r\n]*terminated=2[ \t][^\r\n]*released=4[ \t][^\r\n]*freed=5[ \t][^\r\n]*roots=2(\s|$)"
  # S10 slice4 (board #51) bounded IPC: one message copied between two live
  # processes through the kernel-owned mailbox (never a shared frame), with
  # both frame bases still single-owner, every fail-closed refusal observed
  # (full/self/unknown/terminated), and both frames returned. Value gate:
  # literal space after `ok=1`, mid-line counts use `[ \t]`, and the
  # line-terminal `term=3` pin locks the three terminated refusals.
  $ipcPat = "IPC ok=1 [^\r\n]*delivered=1[ \t][^\r\n]*bytes=5[ \t][^\r\n]*frames=2[ \t][^\r\n]*full=1[ \t][^\r\n]*self=1[ \t][^\r\n]*unknown=1[ \t][^\r\n]*term=3(\s|$)"
  # S09 #42 slice3b (board #44): `OWNEDPT ok=1 stage=0 ... cr3=0x... re=1`
  # pins the new kernel-owned CR3 bring-up: extend_alloc succeeded, CR3 was
  # loaded, and the probe VA re-walks to the identical translation (re=1).
  # This is the gate that retires the #37 CR0.WP=0 window; a refused extend
  # (stage=1), re-walk mismatch (stage=2), or unswapped root fails e2e.
  $ownedptPat = "OWNEDPT ok=1 stage=0 [^\r\n]*cr3=0x[0-9a-f]+[^\r\n]*re=1(\s|$)"
  # S11 #57 (REVIEW #956): `CR3GATE ok=1 if=0` pins the write_cr3 IF-off
  # gate on the live CR3 load. `ok=1` requires IF clear; `if=0` proves the
  # RFLAGS read actually ran (a gate that never ran cannot print the line),
  # so this is a positive proof, not a silent pass. A stray `sti` prints
  # `ok=0 if=1` and parks, failing e2e instead of switching under IF=1.
  $cr3gatePat = "CR3GATE ok=1 if=0(\s|$)"
  # S11 REVIEW #988 finding 1: `UMAP ok=1 stage=0 ... pd=0x... usplit=0` pins
  # the 2 MiB split leaf's own U/S bit. The split fill strips inherited USER,
  # so `usplit=0` is the observed OVMF leaf state, not a permission the user
  # window depends on; a firmware change to a USER leaf now fails loud here
  # instead of silently widening CPL3 access to 508 aliases. Literal space
  # after `ok=1` (boundary), same-line `stage=0` / `pd=0x...` / `usplit=0`
  # pins, and `(\s|$)` termination stop ok=10 / nonzero-stage / missing-field
  # / usplit=1 / newline-split false passes.
  $umapPat = "UMAP ok=1 stage=0 [^\r\n]*pd=0x[0-9a-f]+[^\r\n]*usplit=0(\s|$)"
  # S11 #57 live CPL3 `int 0x80` e2e: `UCODE ok=1 stage=0 ... pte=0x...` proves
  # the USER_CODE page was mapped U+X beside the stack through the sole
  # combined resolver. Literal space after `ok=1` (boundary), same-line
  # `stage=0` pin (a failed program write / provenance / resolve / map prints
  # a nonzero stage and fails), and `pte=0x...(\s|$)` termination. Without
  # this the page could map but hold zeros, so the gate alone is not enough.
  $ucodePat = "UCODE ok=1 stage=0 [^\r\n]*code=0x[0-9a-f]+[ \t][^\r\n]*pte=0x[0-9a-f]+(\s|$)"
  # S11 #57: `SYSCALL ok=1 n=1 ret=1` is the live dispatch proof — the CPL3
  # `int 0x80` ABI-version call entered the DPL3 gate, ran `syscall::enter`,
  # and returned `rax=1` to CPL3. Literal space after `ok=1` (boundary) and
  # same-line exact `n=1`/`ret=1` pins; a boot that never runs the program
  # omits the line and fails closed.
  $syscallPat = "SYSCALL ok=1 n=1[ \t]ret=1(\s|$)"
  # S11 slice3t: the same CPL3 program also proves a documented process call
  # (`GetPid` derives the kernel-bound pid; no user register names it) and the
  # stable error model (unpublished `rax=99` returns `UnknownSyscall` = -1,
  # printed as its u64 two's-complement wire value). Both lines are
  # hard-required with the same literal-separator / line-terminal discipline.
  $syscallGetPidPat = "SYSCALL ok=1 n=2[ \t]ret=1(\s|$)"
  $syscallUnknownPat = "SYSCALL ok=0 n=99[ \t]ret=18446744073709551615(\s|$)"
  # S11 slice3v: the same CPL3 program proves the real page-table copy backend
  # in both directions. `Send` copies a 5-byte user payload in and returns its
  # length (ret=5); `Recv` copies the kernel-seeded 5-byte message out through
  # the caller's live root (ret=5). A backend refusal prints `ok=0` for that
  # call, so a missing/refusing copy cannot false-pass either pin.
  # S11 slice3v follow-up (REVIEW #1018 finding 2): a length-only `ret=5` still
  # passes when `Send` copies the wrong bytes. `SENDPROOF ok=1` is emitted only
  # after the receiver mailbox message matches `PROBE_SEND_PAYLOAD` and came
  # from the kernel-bound sender, so this line pins delivery *content*. Literal
  # space after `ok=1`, same-line `bytes=5[ \t]from=1`, and `(\s|$)` termination
  # stop ok=0 / short bytes / wrong sender / newline-split false passes.
  $sendproofPat = "SENDPROOF ok=1 bytes=5[ \t]from=1(\s|$)"
  # S12 slice2 (board #72): guest-visible block device proof. `BLOCK ok=1`
  # means the whole-block write/read-back matched, the queue filled to
  # MAX_REQUESTS (q=8) and refused the ninth submit with QueueFull, and the
  # drain plus timed bench completed every read (rd=25 = 1 + 8 + 16). Literal
  # space after `ok=1`, same-line count pins, and `(\s|$)` termination stop
  # ok=0 / short counts / q=8 false-passes via a suffix (q=80).
  $blockPat = "BLOCK ok=1 rd=25[ \t]wr=1[ \t]q=8(\s|$)"
  # The per-read latency line carries a real guest `rdtsc` reduction (n=16).
  # Values are timing-dependent, so only presence/shape is pinned; `ok=0`
  # (bench refusal) or a short population fails closed.
  $blockLatPat = "BLOCK-LAT ok=1 n=16[ \t]min=\d+[ \t]med=\d+[ \t]max=\d+(\s|$)"
  # S12 slice3: measured throughput over the same bench. `n=16 bytes=8192` is
  # the fixed work (`PROOF_BENCH_READS * BLOCK_SIZE`); `ticks`/`rate` are
  # guest-`rdtsc`-dependent so only `\d+` shape is pinned. `ok=1` requires a
  # full measured run (`bytes>0`, `elapsed>0`), NOT `rate>0`: a slow host that
  # truncates the rate to 0 keeps `ok=1` and appends `slow=1`, and the pattern
  # accepts that labelled line (`rate=0[ \t]slow=1`) so a valid run is not
  # false-failed (REVIEW #1231 F2). A refusal or zero-tick run prints `ok=0`.
  # S13 replaces this line.
  $blockThruPat = "BLOCK-THRU ok=1 n=16[ \t]bytes=8192[ \t]ticks=\d+[ \t]rate=(?:[1-9]\d*|0[ \t]slow=1)(\s|$)"
  # S13 slice1 (board #75): host-first NVMe discovery over the fake ECAM /
  # register / identify shims. `ok=1` means the PCIe class scan found the
  # 0x0108 function, BAR0/CC/VS/CSTS read back, and the Identify Controller
  # fixed fields parsed. Every parsed value is pinned, including the register
  # reads (`vs`/`cc`/`csts`) so a wrong-but-readable register cannot hide
  # (REVIEW #1051 F1); `[ \t]` mid-line keeps a `\n` from satisfying a split
  # pair, and `(\s|$)` terminates the line, so ok=0 / wrong field /
  # newline-split pairs all fail. Real ECAM mapping + admin-queue identify
  # arrive in slice 2; this line proves the discovery path, not device I/O.
  # `src=fixture` is hard-required (REVIEW #1090): the gate must fail closed if
  # the provenance flips to `src=hw` until the real #76 path is wired and this
  # pin is intentionally bumped.
  $nvmePat = "NVME ok=1 src=fixture[ \t]bdf=24[ \t]vs=0x10300[ \t]cc=0x460000[ \t]csts=0x1[ \t]vid=0x1b36[ \t]ssvid=0x1b36[ \t]mqes=1023[ \t]mdts=5[ \t]sn=BASEOFAKE12345678901[ \t]mn=BASEO-NVME-FAKE-CONTROLLER-0123456789XYZ(\s|$)"
  # S13 #76 live-half step (a): the ACPI RSDP must reach the kernel handoff
  # from the UEFI configuration table. `phys` must be non-zero (a real
  # pointer) and `rev` a decimal revision; `[ \t]` mid-line and `(\s|$)` end
  # keep a newline-split pair from passing. `ok=1` proves the config-table
  # GUID was found AND the RSDP signature matched at that pointer.
  $rsdpPat = "RSDP ok=1 [^\r\n]*phys=0x[1-9a-f][0-9a-f]*[ \t]rev=\d+(\s|$)"
  # S13 #88: hard-require a live ACPI MCFG table on the q35 boot. `ok=1` alone
  # is not enough — the ECAM base must be a real non-zero address
  # (`[1-9a-f][0-9a-f]*`), the segment must be 0, and a bus range must be
  # present. `[^\r\n]*` keeps `ok=1`/base/seg/bus same-line (a newline-split
  # pair cannot satisfy the gate) and `(\s|$)` terminates the line so
  # `seg=01`/`bus=0-2555` do not false-pass. On `pc`/i440fx the walker emits
  # `MCFG ok=0 reason=nomcfg`, so the gate fails closed there by design.
  $mcfgPat = "MCFG ok=1 [^\r\n]*base=0x[1-9a-f][0-9a-f]*[ \t]seg=0[ \t]bus=\d+-\d+(\s|$)"
  # S13 #87 (REVIEW #1160 F1/F3, #1164): with `-device nvme,serial=baseos`
  # the live boot must reach the admin Identify and emit one fully-parsed
  # witness. Value gate: the literal space after `ok=1` stops `ok=10`
  # false-passing, `stage=identify` pins the completed bring-up, `probe=0x8086`
  # is the masked q35 host-bridge vendor read through the same ECAM window,
  # `vid=0x1b36 ssvid=0x1af4` and `sn=baseos` come from the DMA'd Identify
  # Controller payload (so a fixture cannot satisfy it), and `nsze`/`ncap` come
  # from the second Identify Namespace command on the same reusable queue
  # (S13 #94 slice 3b). They are pinned to the exact geometry of the fixed
  # 1 MiB / 512 B backing file (NSZE = NCAP = 2048): a single command, a
  # never-filled (all-zero) frame, or a fixture cannot satisfy them
  # (REVIEW #1184 F1). `(\s|$)` terminates the line.
  $nvmeHwPat = "NVME-HW ok=1 stage=identify bdf=\d+ bar0=0x[0-9a-f]+ probe=0x8086 vid=0x1b36 ssvid=0x1af4 mqes=\d+ mdts=\d+ nsze=2048 ncap=2048 sn=baseos(\s|$)"
  # S16 slice3b (board #125): with `-device e1000` the live NIC probe must locate
  # the network-class function over the same MCFG ECAM window, pin its identity,
  # and read STATUS through an identity-proven BAR0 window. Value gate: literal
  # space after `ok=1` stops `ok=10`, and `vid=0x8086 did=0x100e` pins the exact
  # e1000 (REVIEW #1300 risk 2) so a readable status alone cannot pass. `bdf`,
  # `bar0`, `class`, and `status` are device/MMIO values, so only their shape is
  # pinned; `(\s|$)` terminates the line.
  $nicHwPat = "NIC-HW ok=1 bdf=\d+ bar0=0x[0-9a-f]+ vid=0x8086 did=0x100e class=0x[0-9a-f]+ status=0x[0-9a-f]+(\s|$)"
  # S16 slice5m (board #126): with the live ring probe wired, one broadcast
  # PHY-loopback frame must complete both descriptors over real DMA rings,
  # land the RX magic at offset 14 with no RX errors, and return all four
  # frames. Value gate: literal space after `ok=1` stops `ok=10`, the completion
  # fields pin the TX/RX completion pair, zero errors, the four tracked
  # frames, and their release; `len` is device-written so only its shape is
  # pinned (the guest requires it to cover the magic). `(\s|$)` ends the line.
  $nicRingPat = "NIC-RING ok=1 tx=1[ \t]rx=1[ \t]len=\d+[ \t]err=0[ \t]frames=4[ \t]free=1(\s|$)"
  # S16 residual (board #128): the sustained polling burst services eight
  # sequential frames on one bring-up. Value gate: literal space after `ok=1`
  # stops `ok=10`, `tx=8 rx=8` pin every frame completing, `lost=0 err=0` pin
  # loss/error-free service, `frames=4 free=1` pin frame release; `len`,
  # `polls`, and `ticks` are device/timing dependent so only their shape is
  # pinned (the guest requires a nonzero poll/tick count). `(\s|$)` ends it.
  $nicSvcPat = "NIC-SVC ok=1 tx=8[ \t]rx=8[ \t]len=\d+[ \t]err=0[ \t]lost=0[ \t]polls=\d+[ \t]ticks=\d+[ \t]frames=4[ \t]free=1(\s|$)"
  # S16 #135 (REVIEW #1401 F1/F2): the live interrupt-driven NIC burst must
  # read the raw PCI 0x3C dword (pin 1, line 11), wire the routed PIC vector
  # (43), complete all eight frames through ISR-recorded completions (comp=8,
  # the per-burst delta, not an absolute counter), report no lost/spurious
  # causes, poll at least once (proving the IRQ-driven wait woke), and release
  # every DMA frame. Value gate: literal space after `ok=1` stops `ok=10`;
  # raw/line/pin/vec pin the real e1000 route; `(\s|$)` ends the line.
  $nicIrqPat = "NIC-IRQ ok=1 raw=0x10b[ \t]line=11[ \t]pin=1[ \t]vec=43[ \t]tx=8[ \t]rx=8[ \t]lost=0[ \t]comp=8[ \t]sp=0[ \t]polls=[1-9]\d*[ \t]free=1(\s|$)"
  # S16 #128 slice2b (REVIEW #1422): the live wire-loss probe must reach the
  # external host UDP peer (no PHY loopback), drop exactly the injected peer set
  # (missing=36 = 0x24), echo/recover around it (attempted=8 tx=8 rx=6
  # recovered=1), report no errors, and emit nonzero measured poll/ns/ns-per-poll
  # AND the implied 16M-poll cap ceiling (capns) so the hard-cap rationale is
  # backed by a real guest measurement. Value gate: literal space after `ok=1`
  # stops `ok=10`; `missing=36 rx=6 recovered=1` forbids an echo-all peer or a
  # silent peer from passing; nonzero `polls`/`ns`/`nspp`/`capns` forbid 0/0;
  # `free=1(\s|$)` ends the line and pins frame release.
  $nicWirePat = "NIC-WIRE ok=1 attempted=8[ \t]tx=8[ \t]rx=6[ \t]missing=36[ \t]errors=0[ \t]recovered=1[ \t]polls=[1-9]\d*[ \t]ns=[1-9]\d*[ \t]nspp=[1-9]\d*[ \t]capns=[1-9]\d*[ \t]free=1(\s|$)"
  # S16 residual (board #128): a deliberate live loss-injection burst whose
  # expected magic differs from the looped-back frame must witness the
  # content-mismatch counting path on real hardware. Value gate: literal space
  # after `ok=1` stops `ok=10`; `tx=1 rx=0 lost=1` pin one transmitted, none
  # accepted, exactly one lost; `err=[1-9]\d*` requires the mismatch to have
  # bumped the RX-error counter, so a true RX-timeout drop (which leaves
  # `err=0`) cannot satisfy the witness (REVIEW #1350 F1). `(\s|$)` ends it.
  $nicLossPat = "NIC-LOSS ok=1 tx=1[ \t]rx=0[ \t]lost=1[ \t]err=[1-9]\d*(\s|$)"
  # S16 residual (board #129): true RX-disabled device-drop witness. Value gate:
  # literal space after `ok=1` stops `ok=10`; `en=1 dis=0` pins the measured
  # enabled-then-disabled RCTL.EN readback; `tx=1 dd=0 acc=0 err=0` pins a frame
  # the device consumed but that never filled the armed RX descriptor (no DD, no
  # RX error bits), so an RX-timeout drop cannot satisfy it; `ptx=1 prx=1 pacc=1`
  # pins the after-re-enable positive that attributes the drop to EN=0 alone.
  $nicDropPat = "NIC-DROP ok=1 en=1[ \t]dis=0[ \t]tx=1[ \t]dd=0[ \t]acc=0[ \t]err=0[ \t]ptx=1[ \t]prx=1[ \t]pacc=1(\s|$)"
  # S16 residual (board #130/#132): calibrated service-cost comparison between
  # one standalone one-shot frame and a shared-bring-up burst of NIC_SVC_FRAMES
  # frames. Both arms are service-loop ticks/polls only (bring-up and settle
  # excluded), so this is per-frame CPU/service work, not a settle-amortization
  # ratio. The burst records slot 0 (cold) separately from the steady slots, and
  # `per` is derived only from `steady/sframes` so a cold first frame cannot
  # masquerade as steady cost; `colddom` flags when slot 0 dominates. Value gate:
  # literal space after `ok=1` stops `ok=10`; every raw arm must be nonzero
  # (`one`, `polls1`, `shared`, `pollsN`, `per`, `burst`, `cold`, `steady`,
  # `sframes`); `ratio<=2000` and `sframes==burst-1` are enforced in firmware
  # (measure_service_cost), the regex only pins shape and `free=1`.
  $nicCostPat = "NIC-COST ok=1 model=service one=[1-9]\d*[ \t]polls1=[1-9]\d*[ \t]shared=[1-9]\d*[ \t]pollsN=[1-9]\d*[ \t]burst=[1-9]\d*[ \t]per=[1-9]\d*[ \t]ratio=\d+[ \t]cold=[1-9]\d*[ \t]steady=[1-9]\d*[ \t]sframes=[1-9]\d*[ \t]coldratio=\d+[ \t]colddom=[01][ \t]free=1(\s|$)"
  # S13 slice5b (board #98, closes REVIEW #1201 F3 at the live call site): the
  # boot must create an I/O queue over the persisted admin queue and complete a
  # real Read of LBA 0 whose DMA buffer starts with the seeded magic. Value
  # gate: literal space after `ok=1` stops `ok=10`, `qid=1 lba=0 nlb=1` pins the
  # exact queue/command, and `magic=BASEOS-NVME-IO!` proves the data path rather
  # than just a completion. `(\s|$)` terminates the line.
  $nvmeIoPat = "NVME-IO ok=1 qid=1 lba=0 nlb=1 magic=BASEOS-NVME-IO!(\s|$)"
  # S13 slice6 (board #99): the live queue must also Write LBA 1 and read the
  # exact pattern back, proving the data path in both directions (a Read-only
  # completion cannot satisfy this). Literal space after `ok=1` stops `ok=10`.
  $nvmeWritePat = "NVME-WRITE ok=1 qid=1 lba=1 nlb=1 magic=BASEOS-NVME-WR!(\s|$)"
  # S13 slice6 timed burst over the same queue. `n=32[ \t]bytes=16384` is the
  # fixed work (`NVME_IO_BENCH_READS * 512`); `ticks` is guest-`rdtsc`-
  # dependent so only shape is pinned. `ok=1` requires a full measured burst
  # (`bytes>0`, `elapsed>0`), NOT `rate>0` (REVIEW #1231 F2): a slow host that
  # truncates the rate to 0 keeps `ok=1` and appends `slow=1`, which the
  # pattern accepts via `rate=0[ \t]slow=1`. A refusal or zero-tick burst
  # prints `ok=0`.
  $nvmeThruPat = "NVME-THRU ok=1 n=32[ \t]bytes=16384[ \t]ticks=\d+[ \t]rate=(?:[1-9]\d*|0[ \t]slow=1)(\s|$)"
  # S13 slice10 (roadmap Random I/O + IOPS): a deterministic pseudo-random LBA
  # read burst on the same live I/O queue, separate from the sequential
  # `NVME-THRU`/block benches. `n=16[ \t]bytes=8192` is the fixed work
  # (`RANDOM_BENCH_READS * 512`); `distinct=16` pins REVIEW #1229 F3 (every one
  # of the 16 reads hit a different LBA, so the burst is a real scatter, not an
  # alias). `ticks` and the per-read `min/med/max` are guest-`rdtsc`-dependent
  # so only shape is pinned. `rate` is IOPS scaled by 1e6
  # (`iterations * 1e6 / ticks`) and must be non-zero, so a refused or
  # zero-tick run fails closed. Because `ok` is a scatter/shape proof (not a
  # speed proof), a slow host keeps `ok=1` and appends `slow=1`; the pattern
  # accepts that labelled line via `rate=0[ \t]slow=1` (REVIEW #1231 F2).
  # Literal space after `ok=1` stops `ok=10`, `[ \t]` keeps a newline-split
  # pair from passing, and `(\s|$)` terminates the line.
  $nvmeRandPat = "NVME-RAND ok=1 n=16[ \t]bytes=8192[ \t]distinct=16[ \t]ticks=\d+[ \t]rate=(?:[1-9]\d*|0[ \t]slow=1)[ \t]min=\d+[ \t]med=\d+[ \t]max=\d+(\s|$)"
  # S13 slice7 (board #100): after the probe disables the controller it must
  # return every DMA frame (ASQ/ACQ/Identify/Namespace/I/O SQ/I/O CQ/data) to
  # the threaded allocator. `ok=1` folds "every free accepted" AND the exact
  # before==after free-page equality (the guest computes it, so a leaked frame
  # prints ok=0). `frames=[1-9]\d*` requires the q35 probe to have allocated
  # and freed real frames (a path that never allocates cannot pass this gate).
  # Literal space after `ok=1` stops `ok=10`; same-line `[^\r\n]*` keeps all
  # three fields together and `(\s|$)` terminates the line.
  $nvmeFreePat = "NVME-FREE ok=1 [^\r\n]*before=\d+[ \t][^\r\n]*after=\d+[ \t][^\r\n]*frames=[1-9]\d*(\s|$)"
  # S13 slice8 (board #101): the SAME block-layer proof (whole-block
  # write/read-back, MAX_REQUESTS fill + QueueFull refusal + FIFO drain, timed
  # bench) must run over the live NVMe I/O queue, not just the RAM disk. Counts
  # match the RAM-disk `BLOCK` line (rd=25 = 1 + 8 + 16, wr=1, q=8), but every
  # transfer is a real command on qid 1. Literal space after `ok=1` and `(\s|$)`
  # termination keep ok=0 / short counts / q=80 from false-passing.
  $blockLivePat = "BLOCK-LIVE ok=1 rd=25[ \t]wr=1[ \t]q=8(\s|$)"
  # S13 slice9: the live block proof already times every read with guest
  # `rdtsc`; expose that reduction as its own value gate. `n=16` is the fixed
  # `PROOF_BENCH_READS` population (BLOCK-LIVE rd=25 = 1 + 8 + 16); the timing
  # values are host-dependent so only `\d+` shape is pinned. Literal space
  # after `ok=1` stops `ok=10`, `[ \t]` keeps a newline-split from satisfying a
  # pair, and `ok=1` requires a reduced population so a refused bench
  # (`ok=0 n=0`) fails closed.
  $blockLiveLatPat = "BLOCK-LIVE-LAT ok=1 n=16[ \t]min=\d+[ \t]med=\d+[ \t]max=\d+(\s|$)"
  $syscallSendPat = "SYSCALL ok=1 n=3[ \t]ret=5(\s|$)"
  $syscallRecvPat = "SYSCALL ok=1 n=4[ \t]ret=5(\s|$)"
  # S09 slice2l (REVIEW #648 risk 1 load-bearing gate gap: TR liveness was
  # human-reads-serial, not automated): `TR ok=1 [^\r\n]*sel=0x28(\s|$)`
  # mirrors the PFUS/RMBZ value gates — the literal space after `ok=1`
  # stops `ok=10`/`ok=1x` false-passing, same-line `[^\r\n]*` stops a
  # newline-split `ok=1` / sel pair, and `sel=0x28(\s|$)` pins the exact
  # TSS_SEL so a skipped/faulted `ltr` printing `ok=0` fails e2e.
  # Value gate (not value-free): TR must equal TSS_SEL == 0x28.
  # Defense in depth with the guest: write_tr_line forces ok=0 on
  # tr != TSS_SEL, so a faulted ltr fails both the ok=1 and sel pins.
  # `TR ok=0` is additionally forbidden outright (refusal-FAIL shape).
  $trPat = "TR ok=1 [^\r\n]*sel=0x28(\s|$)"
  $trFail = "TR ok=0"
  # #59a value check (agent-b REVIEW #75 finding 1): presence of the
  # substrings alone would let map_size=999999999 or map_size=abc PASS.
  # Regex-capture the actual values off the MEMMAP ok=1 line and enforce
  # the 16 KiB static + 4 KiB pool-slack budget (20480) plus a plausible
  # descriptor stride [40,256]; missing/non-numeric/out-of-range fails.
  $budgetOk = $false
  $budgetDetail = ""
  $mmVals = [regex]::Match($serialText, "MEMMAP ok=1 [^\r\n]*map_size=(\d+) desc_size=(\d+)")
  if ($mmVals.Success) {
    $mv = 0L
    $dv = 0L
    if ([long]::TryParse($mmVals.Groups[1].Value, [ref]$mv) -and
        [long]::TryParse($mmVals.Groups[2].Value, [ref]$dv)) {
      $budgetOk = ($mv -le 20480) -and ($dv -ge 40) -and ($dv -le 256)
      $budgetDetail = "map_size=$mv (<=20480), desc_size=$dv ([40,256]), ok=$budgetOk"
    } else {
      $budgetDetail = "non-numeric map_size/desc_size ($($mmVals.Groups[1].Value)/$($mmVals.Groups[2].Value))"
    }
  } else {
    $budgetDetail = "MEMMAP ok=1 line with map_size=<dec> desc_size=<dec> not found"
  }
  Write-Output "Budget check: $budgetDetail"
  # S08 slice4 (knob report, REVIEW #605 note 2; slice5 REVIEW #607 N2):
  # extract the STI wait-cost trace for the before/after report.
  # Presence-only still passes, but spins>=200 rides at the budget boundary
  # and must never read as healthy. Note the regex above requires ok=1, so
  # a true budget-miss (ok=0, gate never cleared) never matches here and
  # already fails the ok=1 hard-require -- this print-only flag marks the
  # ambiguous spins==200 + ok==1 boundary (gate cleared on the 201st batch
  # check, spins caps at exactly 200 for both gate-wake and budget-exit).
  # -ge 200 kept (-gt 200 is unreachable since spins caps at 200).
  $stiDetail = "STI ok=1 line with ticks/work/spins/batch/target not found"
  $stiVals = [regex]::Match($serialText, "STI ok=1 [^\r\n]*ticks=(\d+)[^\r\n]*work=(\d+)[^\r\n]*spins=(\d+)[^\r\n]*batch=(\d+)[^\r\n]*target=(\d+)")
  if ($stiVals.Success) {
    $stiDetail = "ticks=$($stiVals.Groups[1].Value) work=$($stiVals.Groups[2].Value) spins=$($stiVals.Groups[3].Value) batch=$($stiVals.Groups[4].Value) target=$($stiVals.Groups[5].Value)"
    $stiSpins = 0L
    if ([long]::TryParse($stiVals.Groups[3].Value, [ref]$stiSpins) -and ($stiSpins -ge 200)) {
      $stiDetail = $stiDetail + " [WARNING at budget boundary spins>=200 -- inspect gate vs budget]"
    }
  }
  Write-Output "STI trace: $stiDetail"
  $hasBootinfo = $serialText.Contains($bootinfo)
  $hasMemmap = $serialText.Contains($memmap)
  $hasNotrunc = $serialText.Contains($notrunc)
  $hasMapsize = $serialText.Contains($mapsize)
  $hasDescsize = $serialText.Contains($descsize)
  $hasFb = $serialText.Contains($fb)
  $hasGop = $serialText.Contains($gop)
  $hasEbs = $serialText.Contains($ebs)
  $hasKernel = $serialText.Contains($kernel)
  $hasFramealloc = $serialText.Contains($framealloc)
  $hasPaging = $serialText.Contains($paging)
  $hasPerm = $serialText.Contains($perm)
  $hasGuard = [regex]::IsMatch($serialText, $guardPat)
  $hasUser = [regex]::IsMatch($serialText, $userPat)
  $hasPermaudit = $serialText.Contains($permaudit)
  $hasPermauditW = [regex]::IsMatch($serialText, $permauditWPat)
  $hasPermauditUN = [regex]::IsMatch($serialText, $permauditUNPat)
  $hasPermaudit2 = $serialText.Contains($permaudit2)
  $hasPermaudit2W = [regex]::IsMatch($serialText, $permaudit2WPat)
  $hasPermaudit2UN = [regex]::IsMatch($serialText, $permaudit2UNPat)
  $hasRmbz = [regex]::IsMatch($serialText, $rmbzPat)
  $hasThread = $serialText.Contains($thread)
  $hasThreadRun = $serialText.Contains($threadRun)
  $hasThreadCs = $serialText.Contains($threadCs)
  $hasThreadSave = $serialText.Contains($threadSave)
  $hasThreadPong = $serialText.Contains($threadPong)
  $hasThreadPongRun = $serialText.Contains($threadPongRun)
  $hasSchedSwitch = $serialText.Contains($schedSwitch)
  $hasSwitchLat = $serialText.Contains($switchLat)
  $hasThreadJump = $serialText.Contains($threadJump)
  $hasThreadJumpRun = $serialText.Contains($threadJumpRun)
  $hasThreadJumpRefusal = $serialText.Contains($threadJumpRefusal)
  $noRefusalFail = -not $serialText.Contains($refusalFail)
  $hasChainOk = $serialText.Contains($chainOk)
  $hasChainCursor = $serialText.Contains($chainCursor)
  $hasSchedExit = $serialText.Contains($schedExit)
  $hasSchedJoin = $serialText.Contains($schedJoin)
  $hasSchedStat = $serialText.Contains($schedStat)
  $hasSchedFair = $serialText.Contains($schedFair)
  $hasSchedTrace = $serialText.Contains($schedTrace)
  $hasSchedTraceX = $serialText.Contains($schedTraceX)
   $hasSchedTick = $serialText.Contains($schedTick)
   $hasTick = [regex]::IsMatch($serialText, $tickPat)
   $hasSti = [regex]::IsMatch($serialText, $stiPat)
   $hasIrqstack = [regex]::IsMatch($serialText, $irqstackPat)
  $chainOrderOk = $false
  $ci2 = $serialText.IndexOf($chainHop2)
  $ci3 = $serialText.IndexOf($chainHop3)
  if ($ci2 -ge 0 -and $ci3 -gt $ci2) {
    $ci1 = $serialText.IndexOf($chainHop1, $ci3)
    $chainOrderOk = ($ci1 -gt $ci3) -and $hasChainOk
  }
   $hasPf = [regex]::IsMatch($serialText, $pfPat)
   $hasPfcpl = [regex]::IsMatch($serialText, $pfcplPat)
   $hasPfus = [regex]::IsMatch($serialText, $pfusPat)
   $hasPfframe = [regex]::IsMatch($serialText, $pfframePat)
   $hasTrystore = [regex]::IsMatch($serialText, $trystorePat)
   $hasTrystoreNmi = [regex]::IsMatch($serialText, $trystoreNmiPat)
   $hasUstack = [regex]::IsMatch($serialText, $ustackPat)
   $hasUmap = [regex]::IsMatch($serialText, $umapPat)
   $hasProc = [regex]::IsMatch($serialText, $procPat)
   $hasIpc = [regex]::IsMatch($serialText, $ipcPat)
   $hasOwnedpt = [regex]::IsMatch($serialText, $ownedptPat)
   $hasCr3gate = [regex]::IsMatch($serialText, $cr3gatePat)
   $hasUcode = [regex]::IsMatch($serialText, $ucodePat)
   $hasSyscall = [regex]::IsMatch($serialText, $syscallPat)
   $hasSyscallGetPid = [regex]::IsMatch($serialText, $syscallGetPidPat)
   $hasSyscallUnknown = [regex]::IsMatch($serialText, $syscallUnknownPat)
   $hasSendproof = [regex]::IsMatch($serialText, $sendproofPat)
   $hasBlock = [regex]::IsMatch($serialText, $blockPat)
   $hasBlockLat = [regex]::IsMatch($serialText, $blockLatPat)
   $hasBlockThru = [regex]::IsMatch($serialText, $blockThruPat)
   $hasNvme = [regex]::IsMatch($serialText, $nvmePat)
    $hasRsdp = [regex]::IsMatch($serialText, $rsdpPat)
    $hasMcfg = [regex]::IsMatch($serialText, $mcfgPat)
      $hasNvmeHw = [regex]::IsMatch($serialText, $nvmeHwPat)
      $hasNicHw = [regex]::IsMatch($serialText, $nicHwPat)
      $hasNicRing = [regex]::IsMatch($serialText, $nicRingPat)
      $hasNicSvc = [regex]::IsMatch($serialText, $nicSvcPat)
      $hasNicIrq = [regex]::IsMatch($serialText, $nicIrqPat)
      $hasNicWire = [regex]::IsMatch($serialText, $nicWirePat)
      $hasNicLoss = [regex]::IsMatch($serialText, $nicLossPat)
      $hasNicDrop = [regex]::IsMatch($serialText, $nicDropPat)
      $hasNicCost = [regex]::IsMatch($serialText, $nicCostPat)
      $hasNvmeIo = [regex]::IsMatch($serialText, $nvmeIoPat)
      $hasNvmeWrite = [regex]::IsMatch($serialText, $nvmeWritePat)
       $hasNvmeThru = [regex]::IsMatch($serialText, $nvmeThruPat)
       $hasNvmeRand = [regex]::IsMatch($serialText, $nvmeRandPat)
      $hasNvmeFree = [regex]::IsMatch($serialText, $nvmeFreePat)
      $hasBlockLive = [regex]::IsMatch($serialText, $blockLivePat)
      $hasBlockLiveLat = [regex]::IsMatch($serialText, $blockLiveLatPat)
   $hasSyscallSend = [regex]::IsMatch($serialText, $syscallSendPat)
   $hasSyscallRecv = [regex]::IsMatch($serialText, $syscallRecvPat)
   $hasTr = [regex]::IsMatch($serialText, $trPat)
  $noTrFail = -not $serialText.Contains($trFail)
  $hasExc = $serialText.Contains($exc)
  # REVIEW #1150 F3 + nit a: this list is the single source of truth for the
  # boot gate. PASS is DERIVED from it below (there is no second hand-maintained
  # conjunction), so the failing-gate diagnostic and the PASS decision cannot
  # drift: adding/removing a gate here changes both at once. The old shape kept
  # a parallel `if ($has... -and ...)` list that could silently drift and only
  # report "summary mismatch"; that whole class is now structurally impossible.
  $gateChecks = @(
    @("BOOTINFO", $hasBootinfo), @("MEMMAP", $hasMemmap),
    @("notrunc", $hasNotrunc), @("map_size", $hasMapsize),
    @("desc_size", $hasDescsize), @("budget", $budgetOk),
    @("FB", $hasFb), @("GOP", $hasGop), @("EBS", $hasEbs),
    @("KERNEL", $hasKernel), @("FRAMEALLOC", $hasFramealloc),
    @("PAGING", $hasPaging), @("PERM", $hasPerm), @("GUARD", $hasGuard),
    @("USER", $hasUser), @("PERMAUDIT", $hasPermaudit),
    @("PERMAUDIT-w", $hasPermauditW), @("PERMAUDIT-user/nx", $hasPermauditUN),
    @("PERMAUDIT2", $hasPermaudit2), @("PERMAUDIT2-w", $hasPermaudit2W),
    @("PERMAUDIT2-user/nx", $hasPermaudit2UN), @("RMBZ", $hasRmbz),
    @("THREAD", $hasThread), @("THREAD-RUN", $hasThreadRun),
    @("THREAD-CS", $hasThreadCs), @("THREAD-SAVE", $hasThreadSave),
    @("THREAD-PONG", $hasThreadPong), @("THREAD-PONG-RUN", $hasThreadPongRun),
    @("SCHED-SWITCH", $hasSchedSwitch), @("SWITCH-LAT", $hasSwitchLat),
    @("SCHED-EXIT", $hasSchedExit), @("SCHED-JOIN", $hasSchedJoin),
    @("SCHED-STAT", $hasSchedStat), @("SCHED-FAIR", $hasSchedFair),
    @("SCHED-TRACE", $hasSchedTrace), @("SCHED-TRACE-X", $hasSchedTraceX),
    @("SCHED-TICK", $hasSchedTick), @("TICK", $hasTick),
    @("STI", $hasSti), @("IRQSTACK", $hasIrqstack),
    @("THREAD-JUMP", $hasThreadJump), @("THREAD-JUMP-RUN", $hasThreadJumpRun),
    @("THREAD-JUMP-refusal", $hasThreadJumpRefusal),
    @("no-REFUSAL-FAIL", $noRefusalFail), @("CHAIN-order", $chainOrderOk),
    @("CHAIN-CURSOR", $hasChainCursor), @("PF", $hasPf),
    @("PFUS", $hasPfus), @("PFCPL", $hasPfcpl), @("PFFRAME", $hasPfframe),
    @("TRYSTORE", $hasTrystore), @("TRYSTORE-NMI", $hasTrystoreNmi),
    @("OWNEDPT", $hasOwnedpt), @("CR3GATE", $hasCr3gate),
    @("UMAP", $hasUmap), @("UCODE", $hasUcode),
    @("SYSCALL n=1", $hasSyscall), @("SYSCALL n=2", $hasSyscallGetPid),
    @("SYSCALL n=99", $hasSyscallUnknown), @("SYSCALL n=3", $hasSyscallSend),
    @("SYSCALL n=4", $hasSyscallRecv), @("SENDPROOF", $hasSendproof),
    @("USTACK", $hasUstack), @("PROC", $hasProc), @("IPC", $hasIpc),
    @("BLOCK", $hasBlock), @("BLOCK-LAT", $hasBlockLat),
    @("BLOCK-THRU", $hasBlockThru), @("NVME", $hasNvme),
    @("RSDP", $hasRsdp), @("MCFG", $hasMcfg), @("NVME-HW", $hasNvmeHw),
    @("NIC-HW", $hasNicHw), @("NIC-RING", $hasNicRing),
    @("NIC-SVC", $hasNicSvc),
    @("NIC-IRQ", $hasNicIrq),
    @("NIC-COST", $hasNicCost),
    @("NIC-LOSS", $hasNicLoss),
    @("NIC-DROP", $hasNicDrop),
    @("NIC-WIRE", $hasNicWire),
    @("NVME-IO", $hasNvmeIo),
    @("NVME-WRITE", $hasNvmeWrite), @("NVME-THRU", $hasNvmeThru),
    @("NVME-RAND", $hasNvmeRand),
    @("NVME-FREE", $hasNvmeFree), @("BLOCK-LIVE", $hasBlockLive),
    @("BLOCK-LIVE-LAT", $hasBlockLiveLat),
    @("TR", $hasTr),
    @("no-TR-ok=0", $noTrFail), @("EXC", $hasExc)
  )
   # Parity guard: a duplicate tag would let one row shadow another in the
   # summary; reject it loudly instead of gating on the first match.
   $gateDupes = @($gateChecks | ForEach-Object { $_[0] } | Group-Object | Where-Object { $_.Count -gt 1 } | ForEach-Object { $_.Name })
   if ($gateDupes.Count -gt 0) {
     Write-Output ("Gate list duplicate tag(s): " + ($gateDupes -join ", "))
     Write-Output "UEFI BOOT FAIL"
     exit 1
   }
   # Derived PASS predicate: pass iff every listed gate check passed. This is
   # the only PASS condition; the diagnostic below reuses the same list.
   $missingGates = @($gateChecks | Where-Object { -not $_[1] } | ForEach-Object { $_[0] })
   if ($missingGates.Count -eq 0) {
    Write-Output ("Boot summary: FOUND (" + $bootinfo + " + " + $memmap + " + " + $notrunc + " + " + $mapsize + " + " + $descsize + " + " +
      "budget ok + $fb + $gop + $ebs + $kernel + $framealloc + $paging + $perm + GUARD ok=1 passed=7/7 + USER ok=1 passed=9/9 + $permaudit + $permaudit2 + RMBZ ok=1 viol + THREAD ok=1 + THREAD-RUN id=2 + THREAD-CS ok=1 iter=16 + THREAD-SAVE ok=1 + THREAD-PONG ok=1 + THREAD-PONG-RUN id=1 + SCHED-SWITCH ok=1 from=1 to=2 + SWITCH-LAT ok=1 count=16 + SCHED-EXIT ok=1 + SCHED-JOIN ok=1 + SCHED-STAT ok=1 + SCHED-FAIR ok=1 + SCHED-TRACE ok=1 + SCHED-TRACE-X ok=1 + SCHED-TICK ok=1 + TICK ok=1 + STI ok=1 + IRQSTACK ok=1 + THREAD-JUMP ok=1 id=2 + THREAD-JUMP-RUN id=2 + THREAD-JUMP ok=0 id=0 + no REFUSAL-FAIL + CHAIN hop=2/3/1 + CHAIN ok=1 chain=1231 + CHAIN-CURSOR ok=1 legs=3 + PF ok=1 vector=14 + PFUS ok=1 us=0 w=0 p=0 + PFCPL ok=1 us=1 cpl=3 + PFFRAME ok=1 cs=0x1b ec=0x15 + TRYSTORE low=0 high=1 lcode=0x0 hcode=0x3 rok=1 + TRYSTORE-NMI ok=1 nmi=0 mce=0 idtr=1 + OWNEDPT ok=1 stage=0 re=1 + CR3GATE ok=1 if=0 + UMAP ok=1 usplit=0 + UCODE ok=1 stage=0 + SYSCALL ok=1 n=2 ret=1 + SYSCALL ok=0 n=99 ret=-1(wire) + SYSCALL ok=1 n=1 ret=1 + SYSCALL ok=1 n=3 ret=5 + SYSCALL ok=1 n=4 ret=5 + SENDPROOF ok=1 bytes=5 from=1 + USTACK ok=1 label=valid + PROC ok=1 spawned=2 terminated=2 released=4 freed=5 roots=2 + IPC ok=1 delivered=1 bytes=5 frames=2 full=1 self=1 unknown=1 term=3 + BLOCK ok=1 rd=25 wr=1 q=8 + BLOCK-LAT ok=1 n=16 + BLOCK-THRU ok=1 n=16 + NVME ok=1            src=fixture bdf=24 + RSDP ok=1 phys/rev + MCFG ok=1 base/seg/bus + NVME-HW ok=1 stage=identify vid=0x1b36    sn=baseos + NVME-IO ok=1 qid=1 lba=0 + NVME-WRITE ok=1 lba=1 + NVME-THRU ok=1 n=32 + NVME-RAND ok=1 n=16 + NVME-FREE ok=1 + BLOCK-LIVE ok=1 rd=25 wr=1 q=8 + BLOCK-LIVE-LAT ok=1 n=16 + NIC-HW ok=1 vid=0x8086 did=0x100e + NIC-RING ok=1 tx=1 rx=1 err=0 frames=4 free=1 + NIC-SVC ok=1 tx=8 rx=8 lost=0 err=0 frames=4 free=1 + NIC-IRQ ok=1 raw=0x10b line=11 pin=1 vec=43 tx=8 rx=8 lost=0 comp=8 sp=0 polls=nonzero free=1 + NIC-LOSS ok=1 tx=1 rx=0 lost=1 err=1 + NIC-DROP ok=1 en=1 dis=0 tx=1 dd=0 acc=0 err=0 ptx=1 prx=1 pacc=1 + NIC-WIRE ok=1 attempted=8 tx=8 rx=6 missing=36 errors=0 recovered=1 polls/ns/nspp/capns=nonzero free=1 + TR ok=1 sel=0x28 + no TR ok=0 + $exc)")
    Write-Output "UEFI BOOT PASS"
    exit 0
  } else {
    Write-Output ("Boot summary: MISSING (BOOTINFO valid=1 present=$hasBootinfo, " +
      "MEMMAP ok=1 present=$hasMemmap, truncated=0 present=$hasNotrunc, " +
      "map_size= present=$hasMapsize, desc_size= present=$hasDescsize, " +
      "budget ok=$budgetOk ($budgetDetail), " +
      "FB present=1 present=$hasFb, GOP ok=1 present=$hasGop, " +
      "EBS ok=1 present=$hasEbs, KERNEL ok=1 present=$hasKernel, " +
      "FRAMEALLOC ok=1 present=$hasFramealloc, " +
      "PAGING ok=1 present=$hasPaging, " +
      "PERM ok=1 present=$hasPerm, " +
      "GUARD ok=1 passed=7/7 present=$hasGuard, " +
      "USER ok=1 passed=9/9 present=$hasUser, " +
      "PERMAUDIT ok=1 present=$hasPermaudit, w=1 present=$hasPermauditW, user/nx shape present=$hasPermauditUN, " +
      "PERMAUDIT2 ok=1 present=$hasPermaudit2, w=1 present=$hasPermaudit2W, user/nx shape present=$hasPermaudit2UN, " +
      "RMBZ ok=1 viol-shape present=$hasRmbz, " +
      "THREAD ok=1 present=$hasThread, " +
      "THREAD-RUN id=2 present=$hasThreadRun, " +
      "THREAD-CS ok=1 iter=16 present=$hasThreadCs, " +
      "THREAD-SAVE ok=1 present=$hasThreadSave, " +
      "THREAD-PONG ok=1 present=$hasThreadPong, " +
      "THREAD-PONG-RUN id=1 present=$hasThreadPongRun, " +
      "SCHED-SWITCH ok=1 from=1 to=2 present=$hasSchedSwitch, " +
      "SWITCH-LAT ok=1 count=16 present=$hasSwitchLat, " +
      "SCHED-EXIT ok=1 exited=2 resumed=3 present=$hasSchedExit, " +
      "SCHED-JOIN ok=1 joined=2 present=$hasSchedJoin, " +
      "SCHED-STAT ok=1 present=$hasSchedStat, " +
      "SCHED-FAIR ok=1 present=$hasSchedFair, " +
       "SCHED-TRACE ok=1 present=$hasSchedTrace, " +
       "SCHED-TRACE-X ok=1 present=$hasSchedTraceX, " +
       "SCHED-TICK ok=1 present=$hasSchedTick, " +
       "TICK ok=1 ticks-shape present=$hasTick, " +
       "STI ok=1 ticks/work/spins/batch/target-shape present=$hasSti, " +
      "IRQSTACK ok=1 task/irq-shape present=$hasIrqstack, " +
      "THREAD-JUMP ok=1 id=2 present=$hasThreadJump, " +
      "THREAD-JUMP-RUN id=2 present=$hasThreadJumpRun, " +
      "THREAD-JUMP ok=0 id=0 present=$hasThreadJumpRefusal, " +
      "no REFUSAL-FAIL present=$noRefusalFail, " +
      "CHAIN hop=2/3/1 in-order + ok=1 chain=1231 present=$chainOrderOk, " +
      "CHAIN-CURSOR ok=1 legs=3 present=$hasChainCursor, " +
      "PF ok=1 vector=14-shape present=$hasPf, " +
      "PFUS ok=1 us=0 w=0 p=0-shape present=$hasPfus, " +
      "PFCPL ok=1 us=1 cpl=3-shape present=$hasPfcpl, " +
      "PFFRAME ok=1 cs=0x1b ec=0x15-shape present=$hasPfframe, " +
      "TRYSTORE low=0 high=1 lcode=0x0 hcode=0x3 rok=1-shape present=$hasTrystore, " +
      "TRYSTORE-NMI ok=1 nmi=0 mce=0 idtr=1-shape present=$hasTrystoreNmi, " +
      "OWNEDPT ok=1 stage=0 re=1-shape present=$hasOwnedpt, " +
      "UMAP ok=1 usplit=0-shape present=$hasUmap, " +
      "UCODE ok=1 stage=0 pte-shape present=$hasUcode, " +
       "SYSCALL ok=1 n=1 ret=1-shape present=$hasSyscall, " +
       "SYSCALL ok=1 n=2 ret=1-shape present=$hasSyscallGetPid, " +
       "SYSCALL ok=0 n=99 ret=-1(wire)-shape present=$hasSyscallUnknown, " +
       "SYSCALL ok=1 n=3 ret=5-shape present=$hasSyscallSend, " +
       "SYSCALL ok=1 n=4 ret=5-shape present=$hasSyscallRecv, " +
       "SENDPROOF ok=1 bytes=5 from=1-shape present=$hasSendproof, " +
      "USTACK ok=1 label=valid-shape present=$hasUstack, " +
      "PROC ok=1 spawned=2 terminated=2 released=4 freed=5 roots=2-shape present=$hasProc, " +
       "IPC ok=1 delivered=1 bytes=5 frames=2 full=1 self=1 unknown=1 term=3-shape present=$hasIpc, " +
       "BLOCK ok=1 rd=25 wr=1 q=8-shape present=$hasBlock, " +
       "BLOCK-LAT ok=1 n=16-shape present=$hasBlockLat, " +
       "BLOCK-THRU ok=1 n=16 bytes=8192-shape present=$hasBlockThru, " +
       "NVME ok=1 src=fixture bdf=24-shape present=$hasNvme, " +
       "RSDP ok=1 phys/rev-shape present=$hasRsdp, " +
       "MCFG ok=1 base/seg/bus-shape present=$hasMcfg, " +
       "NVME-HW ok=1 stage=identify vid=0x1b36 sn=baseos-shape present=$hasNvmeHw, " +
       "NIC-HW ok=1 vid=0x8086 did=0x100e-shape present=$hasNicHw, " +
       "NIC-RING ok=1 tx=1 rx=1 err=0 frames=4 free=1-shape present=$hasNicRing, " +
       "NIC-SVC ok=1 tx=8 rx=8 lost=0 err=0 frames=4 free=1-shape present=$hasNicSvc, " +
       "NIC-IRQ ok=1 raw=0x10b line=11 pin=1 vec=43 tx=8 rx=8 lost=0 comp=8 sp=0 polls=.. free=1-shape present=$hasNicIrq, " +
       "NIC-LOSS ok=1 tx=1 rx=0 lost=1 err=1-shape present=$hasNicLoss, " +
       "NIC-DROP ok=1 en=1 dis=0 tx=1 dd=0 acc=0 err=0 ptx=1 prx=1 pacc=1-shape present=$hasNicDrop, " +
       "NIC-WIRE ok=1 attempted=8 tx=8 rx=6 missing=36 errors=0 recovered=1 polls=ns=nspp=capns=nonzero free=1-shape present=$hasNicWire, " +
       "NVME-IO ok=1 qid=1 lba=0 magic-shape present=$hasNvmeIo, " +
       "NVME-WRITE ok=1 lba=1 magic-shape present=$hasNvmeWrite, " +
       "NVME-THRU ok=1 n=32 bytes=16384-shape present=$hasNvmeThru, " +
       "NVME-RAND ok=1 n=16 bytes=8192-shape present=$hasNvmeRand, " +
       "NVME-FREE ok=1 before/after/frames-shape present=$hasNvmeFree, " +
       "BLOCK-LIVE ok=1 rd=25 wr=1 q=8-shape present=$hasBlockLive, " +
       "BLOCK-LIVE-LAT ok=1 n=16-shape present=$hasBlockLiveLat, " +
      "TR ok=1 sel=0x28-shape present=$hasTr, " +
      "no TR ok=0 present=$noTrFail, " +
      "EXC ok=1 vector=0 present=$hasExc")
    Write-Output ("Missing gates: " + ($missingGates -join ", ") + " -- see serial log")
    Write-Output "UEFI BOOT FAIL"
    exit 1
  }
} else {
  Write-Output "Serial marker: MISSING ($marker not in $serialLog, ${size} bytes)"
  if (Test-Path -LiteralPath $stdoutLog) {
    $tail = (Get-Content -LiteralPath $stdoutLog -Raw -ErrorAction SilentlyContinue)
    if ($tail -and $tail.Length -gt 2000) { $tail = $tail.Substring(0, 2000) }
    if ($tail) { Write-Output ("--- qemu stdout (truncated) ---`n" + $tail) }
  }
  Write-Output "UEFI BOOT FAIL"
  exit 1
}
