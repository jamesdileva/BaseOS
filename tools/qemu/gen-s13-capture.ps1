#Requires -Version 5.1
<#
.SYNOPSIS
  Auto-generate the S13 #106 gate evidence capture from real tool output.

.DESCRIPTION
  Writes research/benchmarks/reports/s13-106-gate-capture.txt from what the
  tools actually print, so the DoD "reproducible" evidence cannot drift from a
  hand-transcribed copy (board #107 / REVIEW #1238).

  It:
    1. records the current HEAD, host OS, and rustc/cargo/QEMU versions;
    2. runs tools/qemu/boot-uefi.ps1 (unless -SkipBoot), which builds the guest,
       boots OVMF/QEMU q35, and writes target/qemu-uefi-serial.log; the boot
       stdout is also asserted to carry the `UEFI BOOT PASS` line (and no
       `UEFI BOOT FAIL`) so the boot-PASS claim does not rest on exit code alone;
    3. greps that serial log for the gated lines
       (BLOCK-THRU/NVME-THRU/NVME-RAND/BLOCK-LIVE-LAT/NVME-FREE + Boot summary)
       and embeds a SHA-256 of the whole log;
    4. runs tools/qemu/test-boot-uefi-gates.ps1 and embeds its full stdout
       verbatim (no filtered subset to get out of sync).

  The rate=0 note is derived from the captured live lines, not asserted: if no
  live line carried rate=0 it says so and points at the gate control cases.

  Exit 0 only when build/boot and the gate control both pass; otherwise the
  artifact is still written (as failure evidence) and the script exits non-zero.

.PARAMETER OutFile
  Destination. Defaults to research/benchmarks/reports/s13-106-gate-capture.txt.

.PARAMETER SkipBoot
  Reuse the existing target/qemu-uefi-serial.log instead of booting again.
#>
param(
  [string]$OutFile,
  [switch]$SkipBoot
)
$ErrorActionPreference = "Stop"

$here = $PSScriptRoot
$root = [System.IO.Path]::GetFullPath((Join-Path $here "../.."))
$outFile = if ($OutFile) { [System.IO.Path]::GetFullPath($OutFile) }
           else { Join-Path $root "research/benchmarks/reports/s13-106-gate-capture.txt" }
$serialLog = Join-Path $root "target/qemu-uefi-serial.log"

$bootScript = Join-Path $here "boot-uefi.ps1"
$gateScript = Join-Path $here "test-boot-uefi-gates.ps1"

# Run a child PowerShell so a script's own $ErrorActionPreference / native
# stderr (cargo writes progress to stderr) cannot turn into a terminating error
# in this process. Returns combined stdout+stderr and the child exit code.
function Invoke-Captured([string]$scriptPath) {
  $psi = New-Object System.Diagnostics.ProcessStartInfo
  $psi.FileName = "powershell"
  $psi.Arguments = "-NoProfile -ExecutionPolicy Bypass -File `"$scriptPath`""
  $psi.UseShellExecute = $false
  $psi.RedirectStandardOutput = $true
  $psi.RedirectStandardError = $true
  $psi.CreateNoWindow = $true
  $p = [System.Diagnostics.Process]::Start($psi)
  $stdout = $p.StandardOutput.ReadToEnd()
  $stderr = $p.StandardError.ReadToEnd()
  $p.WaitForExit()
  $combined = ($stdout + "`n" + $stderr)
  $outLines = @($combined -split "`r?`n" | Where-Object { $_ -ne "" })
  return [pscustomobject]@{ Lines = $outLines; ExitCode = $p.ExitCode }
}

# --- Provenance -------------------------------------------------------------
$head = (& git -C $root rev-parse HEAD).Trim()
$headSubject = (& git -C $root log -1 --format=%s).Trim()
$rustcVer = (rustc --version)
$cargoVer = (cargo --version)
$qemuVer = (qemu-system-x86_64 --version | Select-Object -First 1)
$osVer = [System.Environment]::OSVersion.VersionString
$generatedUtc = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")

# --- 1. Boot (builds the guest + writes the serial log) ---------------------
$bootOut = @()
$bootExit = 0
if ($SkipBoot) {
  if (-not (Test-Path -LiteralPath $serialLog)) {
    Write-Output "CAPTURE FAIL (-SkipBoot but $serialLog is missing)"
    exit 1
  }
  Write-Output "Reusing existing serial log (no boot): $serialLog"
} else {
  Write-Output "Running boot-uefi.ps1 ..."
  $bootRun = Invoke-Captured $bootScript
  $bootOut = @($bootRun.Lines)
  $bootExit = $bootRun.ExitCode
}

# Self-check the boot-PASS claim from boot-uefi.ps1's stdout, not its exit code
# alone (REVIEW #1240 nit): exit 0 with no `UEFI BOOT PASS` line would otherwise
# be accepted on trust. -SkipBoot cannot re-verify a boot, so it stays explicit.
$bootPassMarker = "UEFI BOOT PASS"
$bootFailMarker = "UEFI BOOT FAIL"
$bootSelfCheck = "skipped (-SkipBoot, boot not re-verified)"
$bootSelfCheckOk = $true
if (-not $SkipBoot) {
  $bootPassedStdout = @($bootOut | Where-Object { $_.Trim() -eq $bootPassMarker }).Count -gt 0
  $bootFailedStdout = @($bootOut | Where-Object { $_.Trim() -eq $bootFailMarker }).Count -gt 0
  $bootSelfCheckOk = $bootPassedStdout -and (-not $bootFailedStdout)
  $bootSelfCheck = if ($bootSelfCheckOk) {
    "$bootPassMarker present in boot stdout ($bootFailMarker absent)"
  } else {
    "MISSING ($bootPassMarker present=$bootPassedStdout, $bootFailMarker present=$bootFailedStdout)"
  }
}

# --- 2. Serial gated lines + hash -------------------------------------------
$serialLines = @()
$serialHash = "missing"
if (Test-Path -LiteralPath $serialLog) {
  $serialHash = (Get-FileHash -LiteralPath $serialLog -Algorithm SHA256).Hash.ToLowerInvariant()
  $serialLines = @(Get-Content -LiteralPath $serialLog | Where-Object {
    $_ -match '^(BLOCK-THRU|NVME-THRU|NVME-RAND|BLOCK-LIVE-LAT|NVME-FREE|NIC-HW)(\s|$)' -or
    $_ -match '^Boot summary:'
  })
}

# Derive the rate=0 honesty note from the live lines rather than asserting it.
$liveRateZero = @($serialLines | Where-Object { $_ -match 'rate=0(\s|$)' })
if ($liveRateZero.Count -gt 0) {
  $rateNote = @(
    "This host run exercised the rate=0 branch (the lines below carry rate=0)."
  )
} else {
  $rateNote = @(
    "This host run did not hit the rate=0 truncation branch (all observed",
    "rates > 0), so the rate=0 slow=1 acceptance and its boundaries are pinned",
    "by the host gate control cases below rather than by this live line."
  )
}

# --- 3. Gate control (full stdout, verbatim) --------------------------------
Write-Output "Running test-boot-uefi-gates.ps1 ..."
$gateRun = Invoke-Captured $gateScript
$gateOut = @($gateRun.Lines)
$gateExit = $gateRun.ExitCode
$gateVerdict = if ($gateExit -eq 0) { "PASS" } else { "FAIL (exit $gateExit)" }

# --- 4. Compose -------------------------------------------------------------
$lines = @()
$lines += "S13 #106 gate evidence capture (auto-generated by tools/qemu/gen-s13-capture.ps1)"
$lines += ""
$lines += "Provenance"
$lines += "- generated: $generatedUtc"
$lines += "- base commit: $head ($headSubject)"
$lines += "- capture host: $osVer"
$lines += "- machine/accel: q35 + TCG (boot-uefi.ps1 defaults)"
$lines += "- toolchain: $rustcVer / $cargoVer / $qemuVer"
$lines += "- commands:"
$lines += "    cargo build -p baseos-boot-uefi --target x86_64-unknown-uefi"
$lines += "    powershell -File tools/qemu/boot-uefi.ps1"
$lines += "    powershell -File tools/qemu/test-boot-uefi-gates.ps1"
$lines += "- serial log: target/qemu-uefi-serial.log sha256=$serialHash"
$bootResultText = if ($SkipBoot) { "skipped (-SkipBoot, reused serial log)" } else { "exit=$bootExit" }
$lines += "- boot result: $bootResultText"
$lines += "- boot self-check: $bootSelfCheck"
$lines += ""
$lines += "Live guest serial lines (target/qemu-uefi-serial.log)"
if ($serialLines.Count -gt 0) { $lines += $serialLines }
else { $lines += "(no gated lines found in serial log)" }
$lines += ""
$lines += "Note:"
$lines += $rateNote
$lines += ""
$lines += "Host gate control (tools/qemu/test-boot-uefi-gates.ps1) - full stdout, verdict=$gateVerdict"
$lines += $gateOut
$lines += ""
if ($SkipBoot) {
  $lines += "Boot output: skipped (-SkipBoot, reused existing serial log)"
} elseif ($bootExit -ne 0) {
  # Only embed boot stdout on failure: the success artifact stays focused on the
  # gated serial lines + gate control, and avoids host-specific absolute paths.
  $lines += "Boot stdout (boot-uefi.ps1) - full stdout (boot FAILED)"
  $lines += $bootOut
  $lines += ""
}

$outDir = Split-Path -Parent $outFile
if (-not (Test-Path -LiteralPath $outDir)) {
  New-Item -ItemType Directory -Force -Path $outDir | Out-Null
}
$content = ($lines -join "`n") + "`n"
[System.IO.File]::WriteAllText($outFile, $content, (New-Object System.Text.UTF8Encoding($false)))
Write-Output "Wrote $outFile"

if ($bootExit -ne 0 -or $gateExit -ne 0 -or -not $bootSelfCheckOk) {
  Write-Output "CAPTURE FAIL (boot exit=$bootExit, boot self-check=$bootSelfCheck, gate verdict=$gateVerdict)"
  exit 1
}
if ($SkipBoot) {
  Write-Output "CAPTURE OK (gate PASS, reused serial log)"
} else {
  Write-Output "CAPTURE OK (boot PASS, gate PASS)"
}
exit 0
