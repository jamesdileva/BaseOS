#Requires -Version 5.1
<#
.SYNOPSIS
  S09 #31c/#35: dedicated live-NMI fail-loud proof (`--features nmi-inject`).

  Builds baseos-boot-uefi for x86_64-unknown-uefi with the `nmi-inject`
  feature, boots OVMF under QEMU with `-no-reboot` and
  `-d int,guest_errors`, and proves a REAL NMI was injected — not just that
  the guest exited.

  Oracle (REVIEW #862 mitigations 1-4):
    (a) serial carries the green APIC preflight line
        `NMI-PREFLIGHT ok=1 apic=1 ae=1 extd=0 map=1` (mitigation 2);
    (b) serial carries `NMI-ARMED ok=1` (the all-non-present scratch IDT is
        installed and the guest is spinning without touching the IDT,
        mitigation 3);
    (c) serial carries NO completion/survival marker (the probe never falls
        through to `KERNEL ok=1`);
    (d) the `-d int` trace shows the terminal fault chain starts at v=02
        (NMI) and reaches a triple fault. This is the positive discriminator
        (mitigation 1) that separates a genuine NMI from a spurious fault.
    (e) the QEMU exit code/status is NOT part of the pass decision
        (mitigation 4): only the serial markers + the interrupt trace decide.

  Exits 0 on PASS, 1 on FAIL (no false-positive passes).
#>
param(
  [int]$TimeoutSec = 25,
  [string]$LogDir = "target",
  [ValidateSet("tcg","whpx")][string]$Accel = "tcg",
  # Fast, QEMU-free control for the -d int trace oracle (negative/positive
  # synthetic logs). Wired this way so the oracle lives in ONE place.
  [switch]$TraceSelfTest
)
$ErrorActionPreference = "Stop"

# --- -d int trace oracle (REVIEW #862 mitigation 1) ---
# QEMU logs every interrupt (firmware included), so locate the LAST
# triple-fault marker and walk back to the v=02 that started the terminal
# chain. A spurious fault (e.g. #PF on bad MMIO) has no preceding v=02 and
# fails here. QEMU versions differ on the reset wording: newer ones print an
# explicit "Triple fault" line; this build logs `check_exception old: 0x8
# new 0xd` (a fault while delivering #DF). Accept either as the terminal
# marker.
function Test-NmiIntTrace {
  param([string]$text)
  if (-not $text) { return @{ Ok = $false; Why = "empty -d int log" } }
  $tf = $text.LastIndexOf("Triple fault")
  $trig = $text.LastIndexOf("check_exception old: 0x8 new 0xd")
  $term = [Math]::Max($tf, $trig)
  if ($term -lt 0) { return @{ Ok = $false; Why = "no triple-fault marker in -d int log" } }
  $head = $text.Substring(0, $term)
  $nmi = $head.LastIndexOf("v=02")
  if ($nmi -lt 0) { return @{ Ok = $false; Why = "triple fault not preceded by v=02 (NMI)" } }
  $chain = $head.Substring($nmi)
  # #GP(13) from the non-present NMI gate, then #DF(8) from the non-present
  # #GP gate. QEMU prints these as v=0d / v=08 (hex, zero-padded).
  if ($chain -notmatch "v=0d") { return @{ Ok = $false; Why = "no v=0d (#GP) after the NMI" } }
  if ($chain -notmatch "v=08") { return @{ Ok = $false; Why = "no v=08 (#DF) after the #GP" } }
  return @{ Ok = $true; Why = "v=02 -> v=0d -> v=08 -> reset" }
}

if ($TraceSelfTest) {
  # Synthetic logs: the oracle must accept ONLY the NMI-started terminal
  # chain, so a check-in regression that accepts a spurious fault fails here.
  $reset = "check_exception old: 0x8 new 0xd`n"
  $cases = @(
    @("T-good", ("v=02 e=0000`nv=0d e=0012`nv=08 e=0000`n" + $reset), $true, "NMI -> #GP -> #DF -> reset"),
    @("T-spurious", ("v=0e e=0002`nv=0d e=0000`nv=08 e=0000`n" + $reset), $false, "spurious #PF chain rejected"),
    @("T-no-reset", "v=02 e=0000`nv=0d e=0012`nv=08 e=0000`n", $false, "missing terminal reset rejected"),
    @("T-no-df", ("v=02 e=0000`nv=0d e=0012`n" + $reset), $false, "missing #DF rejected"),
    @("T-no-gp", ("v=02 e=0000`n" + $reset), $false, "missing #GP rejected"),
    @("T-empty", "", $false, "empty trace rejected"),
    @("T-nmi-then-spurious", ("v=02 e=0000`nv=0e e=0002`nv=0d`nv=08`n" + $reset), $true, "v=02 chain still accepted")
  )
  $failed = 0
  foreach ($c in $cases) {
    $got = (Test-NmiIntTrace -text $c[1]).Ok
    if ($got -eq $c[2]) {
      Write-Output ("TRACE OK " + $c[0] + " " + $c[3])
    } else {
      Write-Output ("TRACE TEST FAIL " + $c[0] + " " + $c[3] + ": got=$got want=" + $c[2])
      $failed += 1
    }
  }
  if ($failed -gt 0) {
    Write-Output ("TRACE TEST FAIL ($failed cases)")
    exit 1
  }
  Write-Output ("TRACE TEST PASS (" + $cases.Count + "/" + $cases.Count + ")")
  exit 0
}

Write-Output "=== BaseOS live-NMI injection proof (S09 #31c/#35, accel=$Accel) ==="

# --- 1. Build the dedicated feature guest (debug; .efi artifact, local-only) ---
cargo build -p baseos-boot-uefi --target x86_64-unknown-uefi --features nmi-inject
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

# --- 2. Stage a separate ESP (never clobber the normal boot ESP) ---
$esp = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot "../../target/esp-nmi"))
$bootdir = Join-Path $esp "EFI/BOOT"
New-Item -ItemType Directory -Force -Path $bootdir | Out-Null
Copy-Item -LiteralPath $efi -Destination (Join-Path $bootdir "BOOTX64.EFI") -Force
Write-Output "ESP staged at $bootdir\BOOTX64.EFI"

# --- 3. OVMF/EDK2 firmware (required: fail fast when absent) ---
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
  Write-Output "OVMF: MISSING (live-NMI boot requires edk2-x86_64-code.fd; set OVMF_CODE)"
  exit 1
}
Write-Output "OVMF: FOUND at $ovmf"

# --- 4. Logs + writable OVMF vars (regenerated every run) ---
$logAbs = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot "../../$LogDir"))
New-Item -ItemType Directory -Force -Path $logAbs | Out-Null
$serialLog = Join-Path $logAbs "qemu-nmi-serial.log"
$intLog = Join-Path $logAbs "qemu-nmi-int.log"
$stdoutLog = Join-Path $logAbs "qemu-nmi-stdout.log"
foreach ($f in @($serialLog, $intLog, $stdoutLog, ($stdoutLog + ".err"))) {
  if (Test-Path -LiteralPath $f) { Remove-Item -LiteralPath $f -Force }
}
New-Item -ItemType File -Force -Path $serialLog | Out-Null

$varsFd = Join-Path $logAbs "ovmf-vars-nmi.fd"
if (Test-Path -LiteralPath $varsFd) { Remove-Item -LiteralPath $varsFd -Force }
[System.IO.File]::WriteAllBytes($varsFd, [byte[]]::new(540672))
Write-Output "OVMF vars: $varsFd"

# Forward slashes keep QEMU's option parser unambiguous on Windows.
$espFat = $esp -replace "\\", "/"
$ovmfQemu = $ovmf -replace "\\", "/"
$varsQemu = $varsFd -replace "\\", "/"
$serialQemu = $serialLog -replace "\\", "/"
$intQemu = $intLog -replace "\\", "/"
$qemuArgs = @(
  "-display", "none",
  "-accel", $Accel,
  # The default `qemu64` model does not advertise CPUID.1:ECX[21] (APIC), so
  # the guest preflight correctly fails closed. Pin the APIC bit explicitly:
  # a minimal, version-stable model that exposes the local APIC.
  "-cpu", "qemu64,+apic",
  "-m", "256",
  "-drive", ("if=pflash,format=raw,unit=0,file=" + $ovmfQemu + ",readonly=on"),
  "-drive", ("if=pflash,format=raw,unit=1,file=" + $varsQemu),
  "-drive", ("file=fat:rw:" + $espFat + ",format=raw"),
  "-serial", ("file:" + $serialQemu),
  "-d", "int,guest_errors",
  "-D", $intQemu,
  "-no-reboot"
)
Write-Output ("QEMU args: qemu-system-x86_64 " + ($qemuArgs -join " "))

$proc = Start-Process -FilePath "qemu-system-x86_64" -ArgumentList $qemuArgs `
  -PassThru -NoNewWindow `
  -RedirectStandardOutput $stdoutLog -RedirectStandardError ($stdoutLog + ".err")
# Wait for exit OR timeout. The triple fault under -no-reboot should exit, but
# (mitigation 4) exit is NOT the oracle; a hung guest still fails on markers.
$exited = $proc.WaitForExit($TimeoutSec * 1000)
if (-not $exited) {
  Stop-Process -Id $proc.Id -Force
  $proc.WaitForExit(5000) | Out-Null
}
Write-Output ("QEMU exited=" + $exited + " exitCode=" + $(if ($exited) { $proc.ExitCode } else { "timeout" }) + " (informational only)")

$serialText = ""
if (Test-Path -LiteralPath $serialLog) { $serialText = Get-Content -LiteralPath $serialLog -Raw }
$intText = ""
if (Test-Path -LiteralPath $intLog) { $intText = Get-Content -LiteralPath $intLog -Raw }
Write-Output ("Serial log: " + $serialLog + " (" + $serialText.Length + " chars)")
Write-Output ("Int log:    " + $intLog + " (" + $intText.Length + " chars)")

# --- 5. Serial oracle: positive preflight + armed, no completion/survival ---
$preflightPat = "NMI-PREFLIGHT ok=1 apic=1 ae=1 extd=0 map=1"
$armedPat = "NMI-ARMED ok=1"
# Both are completion markers: either means the probe/guest fell through or a
# normal boot ran, which invalidates the NMI proof.
$survivedMarkers = @("NMI-SURVIVED", "KERNEL ok=1")
$hasPreflight = $serialText.Contains($preflightPat)
$hasArmed = $serialText.Contains($armedPat)
$leaked = @($survivedMarkers | Where-Object { $serialText.Contains($_) })
$noSurvived = ($leaked.Count -eq 0)
Write-Output ("Serial oracle: PREFLIGHT=$hasPreflight ARMED=$hasArmed NO-SURVIVED=$noSurvived" +
  $(if ($leaked.Count -gt 0) { " leaked=" + ($leaked -join ",") } else { "" }))

# --- 6. -d int trace oracle: terminal chain starts at v=02 (NMI) ---
$trace = Test-NmiIntTrace -text $intText
Write-Output ("Int trace oracle: OK=" + $trace.Ok + " (" + $trace.Why + ")")

# Show the terminal chain for repro/debug (bounded, tail only).
if ($intText) {
  $tailStart = [Math]::Max(0, $intText.Length - 1200)
  Write-Output "--- -d int tail (last 1200 chars) ---"
  Write-Output $intText.Substring($tailStart)
}

if ($hasPreflight -and $hasArmed -and $noSurvived -and $trace.Ok) {
  Write-Output "NMI INJECT PASS (preflight green + armed + v=02 chain + no survival)"
  exit 0
}
Write-Output ("NMI INJECT FAIL (preflight=" + $hasPreflight + " armed=" + $hasArmed +
  " no-survived=" + $noSurvived + " trace=" + $trace.Ok + " why=" + $trace.Why + ")")
exit 1
