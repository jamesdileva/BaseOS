#Requires -Version 5.1
<#
.SYNOPSIS
  Checked-in regex control for boot-uefi.ps1 gates (S04 slices 22+25+27+28+34).
  Reads the live W + user/nx-shape patterns + GUARD pattern from boot-uefi.ps1
  (no duplication) and asserts:
  PERMAUDIT/W: w=1 passes, w=0 fails, w=10 fails (REVIEW #158 finding 1),
  newline-split fails (same-line gate). Covers both PERMAUDIT and PERMAUDIT2.
  PERMAUDIT user/nx shape (slice 27 #147r4): good passes, user=2 fails,
  nx=2 fails, missing-user fails, newline-split fails (value-free, both probes).
  Slice 29 (#184 nit1): tab-positive U1-tab/U2-tab (user=0<TAB>nx=0 passes)
  pins the slice-28 [ \t] acceptance; VALUE/boundary policy documented once
  in boot-uefi.ps1 (order phys/user/nx/w, value-free [01], [ \t] mid-line vs
  (\s|$) line-terminal).
  GUARD (REVIEW #168 nits 1-3): ok=1 passed=7/7 passes; ok=10 / ok=1x fail
  (boundary tightening); passed=6/7 fails (coverage pin); missing passed
  fails; newline-split fails.
  RMBZ (S04 slice 36 viol-enforcement, #139 note 1): ok=1 viol=0 passes;
  viol=10 / viol=1 / ok=0-viol=1 fail (fail-closed value gate);
  ok=10 / ok=1x fail; missing viol fails; newline-split fails.
  PFCPL (S09 slice2cg live-CPL3 #PF, REVIEW #799/#801):
  ok=1 us=1 cpl=3 passes; us=0 / cpl=0 fail (fail-closed value gate);
  ok=10 fails; missing cpl fails; newline-split fails.
  PFUS (S09 #31 slice2 forced-CPL0 probe, REVIEW #824, reinstates slice2b
  alongside PFCPL): ok=1 us=0 w=0 p=0 passes; us=1 / w=1 / p=1 / ok=0 fail
  (fail-closed value gate); ok=10 fails; missing p fails; newline-split fails.
  PFFRAME (S09 #31f #790-794 expected-vs-measured frame): ok=1 cs=0x1b
  ec=0x15 passes; wrong measured cs / wrong ec / ok=0 fail (fail-closed
  value gate); ok=10 fails; missing ec fails; newline-split fails.
  TRYSTORE (S09 slice2bt rok hard-require, #30 REVIEW #767: three green
  rok=1 boots slice2bq+br+bs): low=0 high=1 lcode=0x0 hcode=0x3 rok=1
  passes; low=1 / high=0 / wrong-hcode / rok=0 fail (fail-closed value
  gate); rok=10 fails; missing rok fails; newline-split fails.
  USTACK (S09 #37 live PD-split swap re-enabled: ok=1 valid wired gate):
  ok=1 label=valid passes; ok=0 / wrong-label (perms-refused|walk-failed) /
  missing label / ok=10 / newline-split fail (fail-closed value gate).
  UMAP (S11 REVIEW #988 finding 1 split-leaf U/S audit): ok=1 stage=0
  pd=0x... usplit=0 passes; ok=0 / nonzero stage / missing usplit /
  usplit=1 / missing pd / ok=10 / newline-split fail (fail-closed value gate).
  UCODE (S11 #57 live CPL3 code page): ok=1 stage=0 ... pte=0x... passes;
  ok=0 / nonzero stage / missing pte / ok=10 / newline-split fail.
  SYSCALL (S11 #57 live `int 0x80` dispatch proof): ok=1 n=1 ret=1 passes;
  ok=0 / ret=0 / wrong n / missing ret / ok=10 / newline-split fail.
  SYSCALL-SEND/RECV (S11 slice3v live user-copy backend): ok=1 n=3 ret=5 and
  ok=1 n=4 ret=5 pass; ok=0 / wrong n / wrong ret / ok=10 / newline-split fail.
  BLOCK (S12 slice2 guest block device): ok=1 rd=25 wr=1 q=8 passes; ok=0 /
  short/wrong read/write counts / q=7 / q=80 / missing q / ok=10 /
  newline-split fail. BLOCK-LAT pins the bench shape (ok=1 n=16 min/med/max).
  BLOCK-THRU (S12 slice3 throughput) pins fixed work `n=16 bytes=8192`; a
  positive `rate` or a full measured `rate=0 slow=1` run passes (a slow host is
  not a block fault, REVIEW #1231 F2); ok=0 / zero-tick-rate-without-slow /
  short bytes / newline-split fail. `slow=1` cannot mask zero work: `bytes`
  stays pinned (`BT-slow-bytes0`), and `BT-ok0-iso` has every other field valid
  so it fails on `ok=0` alone (REVIEW #1234). A real S13 device measurement
  replaces this RAM-disk line.
  NVME (S13 slice1 #75 + #76 prereq board #78 / mail #1095): ok=1 src=fixture
  full fixture line passes; src=hw paired with fixture identity (BASEOFAKE
  sn/vid/vs/cc) fails so token and data cannot diverge; missing src / wrong
  bdf/vs/cc/csts/vid/ssvid/mqes/mdts/SN/MN / newline-split fail. A pattern lock
  keeps `src=fixture` bound to the fixture identity and forbids `src=hw` until
  #76 has a real QEMU line, so a token-only flip is caught.
  MCFG (S13 #88 q35 live ACPI): ok=1 base=0x<nonzero> seg=0 bus=<a>-<b>
  passes; ok=0 / zero base / nonzero seg / missing bus / ok=10 /
  newline-split fail (fail-closed value gate; on pc/i440fx the walker
  emits `MCFG ok=0 reason=nomcfg`, so the gate must fail there).
  NVME-HW (S13 #87 q35 live admin Identify): ok=1 stage=identify with
  probe=0x8086 / vid=0x1b36 / ssvid=0x1af4 / sn=baseos passes; ok=0, the
  unfinished bar0 stage, the raw 0x29c08086 vendor|device dword, zero/missing
  probe, wrong identify vid/ssvid/serial, missing serial, ok=10, and
  newline-split fail (fail-closed value gate).
  NVME-IO / NVME-WRITE (S13 slices 5b/6): the live queue must complete a Read
  of LBA 0 with the seeded magic and a Write of LBA 1 read back with the
  written magic; ok=0 / wrong qid/lba/nlb / missing or wrong magic /
  ok=10 / newline-split fail.
  NVME-THRU (S13 slice6): timed burst pins fixed work n=32 bytes=16384; a
  positive rate or a full measured `rate=0 slow=1` burst passes (REVIEW #1231
  F2); ok=0 / zero-tick-rate-without-slow / short count / wrong bytes /
  missing ticks / ok=10 / newline-split fail. `slow=1` cannot mask zero work:
  bytes stays pinned (`NT-slow-bytes0`), and `NT-ok0-iso` fails on `ok=0` alone.
  Exits 0 on PASS, 1 on FAIL.
#>
$ErrorActionPreference = "Stop"

$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$gate = Join-Path $here "boot-uefi.ps1"
$text = Get-Content -LiteralPath $gate -Raw

# REVIEW #1150 nit a (board #91): the boot gate list must be DERIVED, not
# mirrored by a second hand-maintained PASS conjunction. Pin that boot-uefi.ps1
# builds `$gateChecks`, derives PASS/failure from `$missingGates`, and that the
# legacy `if ($hasBootinfo -and ...)` conjunction is gone. A regression that
# reintroduces a parallel list fails here, where it used to only surface as a
# runtime "summary mismatch".
if ((-not $text.Contains('$gateChecks = @(')) -or
    (-not $text.Contains('$missingGates = @($gateChecks')) -or
    ($text.Contains('if ($hasBootinfo -and $hasMemmap'))) {
  Write-Output "GATE TEST FAIL (boot gate list not derived from `$gateChecks)"
  exit 1
}

function Get-Pat([string]$name) {
  $m = [regex]::Match($text, '\$' + $name + '\s*=\s*"([^"]+)"')
  if (-not $m.Success) {
    Write-Output "GATE TEST FAIL (pattern $name not found in boot-uefi.ps1)"
    exit 1
  }
  return $m.Groups[1].Value
}

$w1 = Get-Pat "permauditWPat"
$w2 = Get-Pat "permaudit2WPat"
$u1 = Get-Pat "permauditUNPat"
$u2 = Get-Pat "permaudit2UNPat"
$g = Get-Pat "guardPat"
$u = Get-Pat "userPat"
$r = Get-Pat "rmbzPat"
$f = Get-Pat "pfcplPat"
$z = Get-Pat "pfusPat"
$pfr = Get-Pat "pfframePat"
$y = Get-Pat "trystorePat"
$yn = Get-Pat "trystoreNmiPat"
$t = Get-Pat "trPat"
$s = Get-Pat "ustackPat"
$pr = Get-Pat "procPat"
$ip = Get-Pat "ipcPat"
$uc = Get-Pat "ucodePat"
$sc = Get-Pat "syscallPat"
$ss = Get-Pat "syscallSendPat"
$sr = Get-Pat "syscallRecvPat"
$sp = Get-Pat "sendproofPat"
$bl = Get-Pat "blockPat"
$bll = Get-Pat "blockLatPat"
$blt = Get-Pat "blockThruPat"
$nv = Get-Pat "nvmePat"
$mc = Get-Pat "mcfgPat"
$nh = Get-Pat "nvmeHwPat"
$nic = Get-Pat "nicHwPat"
$nring = Get-Pat "nicRingPat"
$nsvc = Get-Pat "nicSvcPat"
$nloss = Get-Pat "nicLossPat"
$ndrop = Get-Pat "nicDropPat"
$ncost = Get-Pat "nicCostPat"
$nirq = Get-Pat "nicIrqPat"
$nwire = Get-Pat "nicWirePat"
$ni = Get-Pat "nvmeIoPat"
$nw = Get-Pat "nvmeWritePat"
$nt = Get-Pat "nvmeThruPat"
$nr = Get-Pat "nvmeRandPat"
$nf = Get-Pat "nvmeFreePat"
$bllive = Get-Pat "blockLivePat"
$bllat = Get-Pat "blockLiveLatPat"
$um = Get-Pat "umapPat"

# Finding-1 lock: both patterns must carry the literal `w=1(\s|$)` tightening
# so w=10 cannot match via the w=1 substring. Match the literal suffix
# (REVIEW #162 nit: `*w=1(*` would also accept a wrong-but-parenthesized
# variant such as `w=1(x)`).
foreach ($p in @($w1, $w2)) {
  if ($p -notlike '*w=1(\s|$)*') {
    Write-Output "GATE TEST FAIL (pattern missing w=1(\s|$) tightening: $p)"
    exit 1
  }
}
# Slice 27 lock, tightened slice 28 (#182 nit2): user/nx-shape patterns
# must carry the literal `user=[01][ \t]` and `nx=[01]` pins, value-free
# so a future user=1/nx=1 policy still passes the shape. Slice 27 used a
# literal trailing space after `user=[01]`; slice 28 accepts space-or-tab
# (same-line blank). `(\s|$)` was rejected for `user` because `\s`
# matches `\n` and false-passed the newline-split case.
foreach ($p in @($u1, $u2)) {
  if ((-not $p.Contains('user=[01][ \t]')) -or (-not $p.Contains('nx=[01]'))) {
    Write-Output "GATE TEST FAIL (user/nx-shape pattern missing user=[01]/nx=[01] pins: $p)"
    exit 1
  }
}
# REVIEW #168 nit-1/nit-2 lock, tightened per REVIEW #170 nit:
# GUARD pattern must carry literal space after `ok=1` (boundary), same-line
# `[^\r\n]*passed`, pin `passed=7/7`, and `(\s|$)` boundary. The prior lock
# `*GUARD ok=1*passed=7/7(\s|$)*` let `*` match zero chars, so a regression
# to the boundary-less form still passed the lock line (caught only by G-ten).
if (($g -notlike '*GUARD ok=1 *') -or (-not $g.Contains('[^\r\n]*passed=7/7')) -or ($g -notlike '*passed=7/7(\s|$)*')) {
  Write-Output "GATE TEST FAIL (GUARD pattern missing ok=1/passed=7/7 tightening: $g)"
  exit 1
}
# S09 slice1 USER gate (REVIEW #620): mirrors the GUARD lock — literal
# space after `ok=1`, same-line `[^\r\n]*passed=9/9`, `(\s|$)` boundary.
# Slice2a (REVIEW #622 risk 1) grows 7/7 to 9/9 with the NX pair.
if (($u -notlike '*USER ok=1 *') -or (-not $u.Contains('[^\r\n]*passed=9/9')) -or ($u -notlike '*passed=9/9(\s|$)*')) {
  Write-Output "GATE TEST FAIL (USER pattern missing ok=1/passed=9/9 tightening: $u)"
  exit 1
}
# S04 slice 36 viol-enforcement (fail-closed, #139 note 1 RMBZ gate):
# pattern must carry the literal space after `ok=1` (boundary, mirrors
# GUARD), same-line `[^\r\n]*viol=0`, and a `viol=0(\s|$)` value pin so
# ok=10 / viol>0 / missing-viol / newline-split pairs fail.
if (($r -notlike '*RMBZ ok=1 *') -or (-not $r.Contains('[^\r\n]*viol=0')) -or ($r -notlike '*viol=0(\s|$)*')) {
  Write-Output "GATE TEST FAIL (RMBZ pattern missing ok=1/viol tightening: $r)"
  exit 1
}
# S09 slice2cg live-CPL3 #PF (REVIEW #799/#801, supersedes slice2b PFUS):
# pattern must carry the literal space after `ok=1` (boundary), same-line
# `us=1` pin with single same-line-blank `[ \t]` (mid-line: `(\s|$)`
# would match `\n` and false-pass a newline-split pair, same class as the
# PERMAUDIT `user` pin), same-line `[^\r\n]*cpl=3` with a `cpl=3(\s|$)`
# value pin so us=0 / cpl=0 / missing-cpl / newline-split pairs fail.
if (($f -notlike '*PFCPL ok=1 *') -or (-not $f.Contains('us=1')) -or (-not $f.Contains('[^\r\n]*cpl=3')) -or ($f -notlike '*cpl=3(\s|$)*')) {
  Write-Output "GATE TEST FAIL (PFCPL pattern missing ok=1/us/cpl tightening: $f)"
  exit 1
}
# S09 #31 slice2 forced-CPL0-probe (REVIEW #824 owed, reinstates PFUS next
# to PFCPL): pattern must carry the literal space after `ok=1` (boundary),
# mid-line `us=0[ \t]` + `w=0[ \t]` pins (single same-line blank: `(\s|$)`
# would match `\n` and false-pass a split pair), same-line `[^\r\n]*p=0`
# with a `p=0(\s|$)` value pin so us=1 / w=1 / p=1 / ok=0 / missing-p /
# newline-split pairs fail.
if (($z -notlike '*PFUS ok=1 *') -or (-not $z.Contains('us=0[ \t]')) -or (-not $z.Contains('w=0[ \t]')) -or (-not $z.Contains('[^\r\n]*p=0')) -or ($z -notlike '*p=0(\s|$)*')) {
  Write-Output "GATE TEST FAIL (PFUS pattern missing ok=1/us/w/p tightening: $z)"
  exit 1
}
# S09 #31f (#790-794 expected-vs-measured frame): pattern must carry the
# literal space after `ok=1` (boundary), mid-line `cs=0x1b[ \t]` pin (single
# same-line blank: `(\s|$)` would match `\n` and false-pass a split pair),
# same-line `[^\r\n]*ec=0x15` with an `ec=0x15(\s|$)` value pin so a wrong
# measured selector (cs != 0x1b) / wrong error code (ec != 0x15) / ok=0 /
# ok=10 / missing-ec / newline-split pairs fail.
if (($pfr -notlike '*PFFRAME ok=1 *') -or (-not $pfr.Contains('cs=0x1b[ \t]')) -or (-not $pfr.Contains('[^\r\n]*ec=0x15')) -or ($pfr -notlike '*ec=0x15(\s|$)*')) {
  Write-Output "GATE TEST FAIL (PFFRAME pattern missing ok=1/cs/ec tightening: $pfr)"
  exit 1
}
# S09 slice2bt TRYSTORE rok hard-require (#30, REVIEW #767: three green
# rok=1 boots slice2bq+br+bs): pattern must carry the literal space after
# `low=0` / `high=1` (boundary, mirrors PFCPL), same-line `lcode=0x0` /
# `hcode=0x3` pins with the historic code (P+W present supervisor-write),
# and a `rok=1(\s|$)` value pin so low=1 / high=0 / wrong-code / rok=0 /
# missing-rok / newline-split pairs fail.
if (($y -notlike '*TRYSTORE low=0 high=1 *') -or (-not $y.Contains('lcode=0x0')) -or (-not $y.Contains('hcode=0x3')) -or ($y -notlike '*rok=1(\s|$)*')) {
  Write-Output "GATE TEST FAIL (TRYSTORE pattern missing low/high/lcode/hcode/rok tightening: $y)"
  exit 1
}
# S09 slice2by TRYSTORE-NMI live readback (#30, REVIEW #781: host-only ->
# QEMU-observed) + slice2bz (#30, REVIEW #782 finding 1 SIDT pin: the old
# writer-image readback false-passed an IDTR/memory skew, now `sidt`-verified
# in-window as `idtr`): pattern must carry the literal space after `ok=1`
# (boundary, mirrors TRYSTORE), same-line `nmi=0[ \t]` + `mce=0[ \t]` pins
# (mid-line: `(\s|$)` would match `\n` and false-pass a split pair, same class
# as PFUS us/w), and an `idtr=1(\s|$)` value pin so nmi=1 / mce=1 / ok=0 /
# idtr=0 / missing-idtr / newline-split pairs fail.
if (($yn -notlike '*TRYSTORE-NMI ok=1 *') -or (-not $yn.Contains('nmi=0[ \t]')) -or (-not $yn.Contains('mce=0[ \t]')) -or (-not $yn.Contains('[^\r\n]*idtr=1')) -or ($yn -notlike '*idtr=1(\s|$)*')) {
  Write-Output "GATE TEST FAIL (TRYSTORE-NMI pattern missing ok=1/nmi/mce/idtr tightening: $yn)"
  exit 1
}
# S09 #37 live PD-split swap re-enabled (WpOffGuard CR0.WP window): the
# guest now installs the 4-page U-map and re-walks to `USTACK ok=1
# label=valid`, so pattern must carry the literal space after `ok=1`
# (boundary), same-line `label=valid` pin, and `(\s|$)` termination so
# ok=0 / ok=10 / wrong-label (perms-refused|walk-failed) / missing-label /
# newline-split pairs all fail (fail-closed value gate).
if (($s -notlike '*USTACK ok=1 *') -or (-not $s.Contains('[^\r\n]*label=valid')) -or ($s -notlike '*label=valid(\s|$)*')) {
  Write-Output "GATE TEST FAIL (USTACK pattern missing ok=1/valid-label tightening)"
  exit 1
}
# S11 REVIEW #988 finding 1 split-leaf U/S audit. The fill strips inherited
# USER, so the gate pins the observed OVMF leaf state instead of relying on
# it: literal space after `ok=1` (boundary), same-line `stage=0` and
# `pd=0x...` pins, and a `usplit=0(\s|$)` value pin so ok=0 / nonzero-stage /
# missing-pd / missing-usplit / usplit=1 / ok=10 / newline-split pairs fail.
if (($um -notlike '*UMAP ok=1 stage=0 *') -or (-not $um.Contains('[^\r\n]*pd=0x[0-9a-f]+')) -or (-not $um.Contains('[^\r\n]*usplit=0')) -or ($um -notlike '*usplit=0(\s|$)*')) {
  Write-Output "GATE TEST FAIL (UMAP pattern missing ok=1/stage=0/pd/usplit tightening: $um)"
  exit 1
}
# S11 #57 live CPL3 `int 0x80` e2e. UCODE must carry the literal space after
# `ok=1` (boundary), a same-line `stage=0` pin (nonzero stage = program write /
# provenance / resolve / map failure), and a `pte=0x...(\s|$)` value pin so
# ok=0 / nonzero-stage / missing-pte / ok=10 / newline-split pairs all fail.
if ((-not $uc.Contains('UCODE ok=1 stage=0 ')) -or (-not $uc.Contains('[^\r\n]*code=0x[0-9a-f]+')) -or (-not $uc.Contains('[^\r\n]*pte=0x[0-9a-f]+(\s|$)'))) {
  Write-Output "GATE TEST FAIL (UCODE pattern missing ok=1/stage=0/code/pte tightening: $uc)"
  exit 1
}
# SYSCALL is the load-bearing dispatch proof: literal space after `ok=1`
# (boundary), same-line `n=1[ \t]` pin (mid-line: `\s` would match `\n` and
# false-pass a split pair), and `ret=1(\s|$)` value pin so ok=0 / ret=0 /
# wrong-number / missing-ret / ok=10 / newline-split pairs all fail.
if (($sc -notlike '*SYSCALL ok=1 *') -or (-not $sc.Contains('n=1[ \t]ret=1')) -or ($sc -notlike '*ret=1(\s|$)*')) {
  Write-Output "GATE TEST FAIL (SYSCALL pattern missing ok=1/n=1/ret=1 tightening: $sc)"
  exit 1
}
# S11 slice3v Send/Recv live-copy pins: literal space after `ok=1` (boundary),
# same-line `n=3[ \t]ret=5` / `n=4[ \t]ret=5` (a `\s` there would match `\n`
# and false-pass a split pair), and a line-terminal `ret=5(\s|$)` value pin so
# ok=0 / wrong number / wrong length / ok=10 / newline-split pairs fail.
if (($ss -notlike '*SYSCALL ok=1 *') -or (-not $ss.Contains('n=3[ \t]ret=5')) -or ($ss -notlike '*ret=5(\s|$)*')) {
  Write-Output "GATE TEST FAIL (SYSCALL-SEND pattern missing ok=1/n=3/ret=5 tightening: $ss)"
  exit 1
}
if (($sr -notlike '*SYSCALL ok=1 *') -or (-not $sr.Contains('n=4[ \t]ret=5')) -or ($sr -notlike '*ret=5(\s|$)*')) {
  Write-Output "GATE TEST FAIL (SYSCALL-RECV pattern missing ok=1/n=4/ret=5 tightening: $sr)"
  exit 1
}
# S11 slice3v follow-up (REVIEW #1018 finding 2): `SENDPROOF ok=1` is the
# delivery-content gate (the receiver mailbox bytes matched the staged payload),
# so a length-only `ret=5` can no longer pass. Lock the literal space after
# `ok=1` (boundary), same-line `bytes=5[ \t]from=1`, and `(\s|$)` termination.
if (($sp -notlike '*SENDPROOF ok=1 *') -or (-not $sp.Contains('bytes=5[ \t]from=1')) -or ($sp -notlike '*from=1(\s|$)*')) {
  Write-Output "GATE TEST FAIL (SENDPROOF pattern missing ok=1/bytes=5/from=1 tightening: $sp)"
  exit 1
}
# S12 slice2 (board #72) guest block proof. Lock the literal space after
# `ok=1` (boundary), mid-line `rd=25[ \t]wr=1` pins (a `\s` there would match
# `\n` and false-pass a split pair), same-line `q=8`, and a line-terminal
# `q=8(\s|$)` value pin so ok=0 / short read/write counts / q=80 / missing-q /
# newline-split pairs all fail.
if (($bl -notlike '*BLOCK ok=1 *') -or (-not $bl.Contains('rd=25[ \t]wr=1')) -or (-not $bl.Contains('q=8(\s|$)')) -or ($bl -notlike '*q=8(\s|$)*')) {
  Write-Output "GATE TEST FAIL (BLOCK pattern missing ok=1/rd=25/wr=1/q=8 tightening: $bl)"
  exit 1
}
# The latency line pins shape only (values are guest-timing dependent):
# literal space after `ok=1`, `n=16[ \t]min=...`, same-line `max=\d+`, and a
# `(\s|$)` termination so ok=0 / short population / missing max /
# newline-split pairs fail.
if (($bll -notlike '*BLOCK-LAT ok=1 *') -or (-not $bll.Contains('n=16[ \t]min=')) -or (-not $bll.Contains('max=\d+')) -or ($bll -notlike '*(\s|$)*')) {
  Write-Output "GATE TEST FAIL (BLOCK-LAT pattern missing ok=1/n=16/min/max tightening: $bll)"
  exit 1
}
# S12 slice3 measured throughput. Fixed work `n=16[ \t]bytes=8192` is exact;
# `ticks` is guest-clock dependent so only `\d+`. `ok=1` requires a full
# measured run, not a non-zero rate: the rate clause accepts either a defined
# positive rate or `0 slow=1` (a slow host that did the work but truncated to
# zero, REVIEW #1231 F2). A zero-tick / refused run still has `ok=0` and fails.
if (($blt -notlike '*BLOCK-THRU ok=1 *') -or (-not $blt.Contains('n=16[ \t]bytes=8192[ \t]ticks=\d+')) -or (-not $blt.Contains('rate=(?:[1-9]\d*|0[ \t]slow=1)(\s|$)')) -or (-not $blt.Contains('(\s|$)'))) {
  Write-Output "GATE TEST FAIL (BLOCK-THRU pattern missing ok=1/n=16/bytes=8192/rate-slack tightening: $blt)"
  exit 1
}
# S13 slice1 (board #75) host-first NVMe discovery. Every parsed field is
# pinned, including the register reads (`vs`/`cc`/`csts`) so a wrong read that
# still returns a discovery is caught (REVIEW #1051 F1): literal space after
# `ok=1` (boundary), mid-line `[ \t]` pins (a `\s` there would match `\n` and
# false-pass a split pair), and a line-terminal `(\s|$)` so ok=0 / wrong
# bdf/vs/cc/csts/vid/ssvid/mqes/mdts/SN/MN / newline-split pairs all fail.
if ((-not $nv.Contains('NVME ok=1 src=fixture')) -or (-not $nv.Contains('bdf=24[ \t]vs=0x10300[ \t]cc=0x460000[ \t]csts=0x1[ \t]vid=0x1b36')) -or (-not $nv.Contains('mqes=1023[ \t]mdts=5')) -or (-not $nv.Contains('sn=BASEOFAKE12345678901[ \t]mn=')) -or ($nv -notlike '*(\s|$)*')) {
  Write-Output "GATE TEST FAIL (NVME pattern missing ok=1 src=fixture/bdf/vs/cc/csts/vid/mqes/mdts/sn/mn tightening: $nv)"
  exit 1
}
# S13 #76 prereq (board #78 / mail #1095): the NVME source token is
# load-bearing, not cosmetic. Until #76 lands a real QEMU hw line the pattern
# must keep `src=fixture` bound to the fixture identity (`bdf=24`, `vs`,
# `sn=BASEOFAKE...`) and must not mention `src=hw` at all, so the dangerous
# edit — flipping the token alone — fails here. #76 must instead add an explicit
# hw branch carrying hw-observed VS/SN/MN/BDF, keep the `src=hw` + fixture
# identity negative case below, and only add the positive hw case once a real
# QEMU line exists.
if ((-not $nv.Contains('src=fixture')) -or (-not $nv.Contains('bdf=24[ \t]vs=0x10300')) -or (-not $nv.Contains('sn=BASEOFAKE12345678901')) -or ($nv.Contains('src=hw'))) {
  Write-Output "GATE TEST FAIL (NVME pattern must bind src=fixture to fixture identity and omit src=hw until #76: $nv)"
  exit 1
}
# S13 #87 (REVIEW #1160 F1/F3, #1164): with `-device nvme,serial=baseos` the
# live boot must reach admin Identify and gate on its fully-parsed witness.
# The pattern must pin the completed stage, the masked host-bridge vendor
# (`probe=0x8086`), the Identify payload fields (vid/ssvid/sn), the exact
# namespace geometry (`nsze=2048 ncap=2048`, REVIEW #1184 F1) and terminate
# with `(\s|$)` so a raw `0x29c08086` vendor|device dword (REVIEW #1159 F1), a
# bare ok=1, an all-zero namespace frame, or a fixture relabel fails.
if ((-not $nh.Contains('NVME-HW ok=1 stage=identify')) -or (-not $nh.Contains('probe=0x8086')) -or (-not $nh.Contains('vid=0x1b36')) -or (-not $nh.Contains('nsze=2048 ncap=2048')) -or (-not $nh.Contains('sn=baseos(\s|$)'))) {
  Write-Output "GATE TEST FAIL (NVME-HW pattern missing ok=1/stage=identify/vid/nsze=2048/ncap=2048/sn tightening: $nh)"
  exit 1
}
# S16 slice3b (board #125, REVIEW #1300 risk 2): the live NIC gate must bind
# ok=1 to the pinned e1000 identity so a readable status dword cannot pass.
# Literal space after `ok=1`, same-line `vid=0x8086 did=0x100e`, and the
# line-terminal `(\s|$)` are all required.
if (($nic -notlike '*NIC-HW ok=1 *') -or (-not $nic.Contains('vid=0x8086 did=0x100e')) -or (-not $nic.Contains('status=0x[0-9a-f]+(\s|$)'))) {
  Write-Output "GATE TEST FAIL (NIC-HW pattern missing ok=1/vid=0x8086/did=0x100e/status tightening: $nic)"
  exit 1
}
# S16 slice5m (board #126): the live ring gate must bind ok=1 to both DD
# completions, zero RX errors, and all four frames returned, so a TX-only
# completion, a dropped loopback frame, or a leaked DMA frame cannot pass.
# Literal space after `ok=1`, same-line completion fields, and the
# line-terminal `free=1(\s|$)` are all required.
if (($nring -notlike '*NIC-RING ok=1 *') -or (-not $nring.Contains('tx=1[ \t]rx=1')) -or (-not $nring.Contains('err=0[ \t]frames=4[ \t]free=1(\s|$)'))) {
  Write-Output "GATE TEST FAIL (NIC-RING pattern missing ok=1/tx=1/rx=1/err=0/frames=4/free=1 tightening: $nring)"
  exit 1
}
# S16 residual (board #128): the sustained burst gate must bind ok=1 to all
# eight frames completing, no loss/errors, and all four frames returned, so a
# partial burst, a dropped frame, or a leaked DMA frame cannot pass. Literal
# space after `ok=1`, same-line counts, and the line-terminal free=1 are
# required; `polls`/`ticks` are shape-only (device/timing dependent).
if (($nsvc -notlike '*NIC-SVC ok=1 *') -or (-not $nsvc.Contains('tx=8[ \t]rx=8')) -or (-not $nsvc.Contains('lost=0[ \t]polls=\d+[ \t]ticks=\d+[ \t]frames=4[ \t]free=1(\s|$)'))) {
  Write-Output "GATE TEST FAIL (NIC-SVC pattern missing ok=1/tx=8/rx=8/lost=0/polls/ticks/frames=4/free=1 tightening: $nsvc)"
  exit 1
}
# S16 residual (board #128): the live loss-injection gate must bind ok=1 to one
# transmitted / none accepted / exactly one lost frame AND a nonzero RX-error
# count, so a clean burst (lost=0), an over-count, or a true RX-timeout drop
# (err=0) cannot pass as the content-mismatch negative (REVIEW #1350 F1).
# Literal space after `ok=1` stops `ok=10`; `(\s|$)` ends the line.
if (($nloss -notlike '*NIC-LOSS ok=1 *') -or (-not $nloss.Contains('tx=1[ \t]rx=0[ \t]lost=1[ \t]err=[1-9]\d*(\s|$)'))) {
  Write-Output "GATE TEST FAIL (NIC-LOSS pattern missing ok=1/tx=1/rx=0/lost=1/err>0 tightening: $nloss)"
  exit 1
}
# S16 residual (board #129): the true RX-disabled drop gate must bind ok=1 to
# the measured enabled-then-disabled RCTL.EN readback (`en=1 dis=0`), a
# transmitted frame that left the armed RX descriptor untouched (`tx=1 dd=0
# acc=0 err=0`), and the after-re-enable positive (`ptx=1 prx=1 pacc=1`), so a
# disable write that did not stick, an RX completion while disabled, a
# timeout/no-TX, or a missing positive all fail. Literal space after `ok=1`
# stops `ok=10`; `(\s|$)` ends the line.
if (($ndrop -notlike '*NIC-DROP ok=1 *') -or (-not $ndrop.Contains('en=1[ \t]dis=0[ \t]tx=1[ \t]dd=0[ \t]acc=0[ \t]err=0[ \t]ptx=1[ \t]prx=1[ \t]pacc=1(\s|$)'))) {
  Write-Output "GATE TEST FAIL (NIC-DROP pattern missing ok=1/en=1/dis=0/tx=1/dd=0/acc=0/err=0/ptx=1/prx=1/pacc=1 tightening: $ndrop)"
  exit 1
}
# S16 residual (board #130/#132): the NIC-COST gate pins the per-frame
# service-cost comparison. Literal space after `ok=1` stops `ok=10`; every raw
# arm is required nonzero (`one`, `polls1`, `shared`, `pollsN`, `burst`, `per`,
# `cold`, `steady`, `sframes`), `colddom` must be 0/1, and `free=1(\s|$)` ends
# the line. `ratio` is shape-only here; the <=2x bound and `sframes==burst-1`
# are enforced in firmware by measure_service_cost and pinned by host unit tests.
if (($ncost -notlike '*NIC-COST ok=1 model=service *') -or (-not $ncost.Contains('one=[1-9]\d*[ \t]polls1=[1-9]\d*[ \t]shared=[1-9]\d*[ \t]pollsN=[1-9]\d*[ \t]burst=[1-9]\d*[ \t]per=[1-9]\d*[ \t]ratio=\d+[ \t]cold=[1-9]\d*[ \t]steady=[1-9]\d*[ \t]sframes=[1-9]\d*[ \t]coldratio=\d+[ \t]colddom=[01][ \t]free=1(\s|$)'))) {
  Write-Output "GATE TEST FAIL (NIC-COST pattern missing ok=1/model=service/nonzero arms/cold+steady/colddom/ratio/free=1 tightening: $ncost)"
  exit 1
}
# S16 #135 (REVIEW #1401 F1/F2): the live NIC-IRQ gate must bind ok=1 to the
# real e1000 route (raw 0x3C dword with pin=1/line=11, PIC vector 43), all
# eight frames driven by ISR-recorded completions (comp=8, the per-burst delta),
# no lost/spurious causes, a nonzero poll count, and all DMA frames returned.
# Literal space after `ok=1` stops `ok=10`; `(\s|$)` ends the line.
if (($nirq -notlike '*NIC-IRQ ok=1 *') -or (-not $nirq.Contains('raw=0x10b[ \t]line=11[ \t]pin=1[ \t]vec=43')) -or (-not $nirq.Contains('tx=8[ \t]rx=8[ \t]lost=0[ \t]comp=8[ \t]sp=0[ \t]polls=[1-9]\d*[ \t]free=1(\s|$)'))) {
  Write-Output "GATE TEST FAIL (NIC-IRQ pattern missing ok=1/raw=0x10b/line=11/pin=1/vec=43/tx=8/rx=8/lost=0/comp=8/sp=0/polls>0/free=1 tightening: $nirq)"
  exit 1
}
# S16 #128 slice2b (REVIEW #1422): the live wire-loss gate must pin the exact
# peer-injected drop set (missing=36, rx=6 recovered=1), all eight attempted
# and transmitted, no errors, nonzero measured polls/ns/nspp AND the implied
# 16M-poll cap ceiling (capns), plus frame release. A value-only positive with
# zero nspp/capns, an echo-all peer (missing=0), a silent peer, or an
# uncalibrated-clock fail-closed line must all fail.
if (($nwire -notlike '*NIC-WIRE ok=1 *') -or (-not $nwire.Contains('attempted=8[ \t]tx=8[ \t]rx=6[ \t]missing=36[ \t]errors=0[ \t]recovered=1')) -or (-not $nwire.Contains('polls=[1-9]\d*[ \t]ns=[1-9]\d*[ \t]nspp=[1-9]\d*[ \t]capns=[1-9]\d*[ \t]free=1(\s|$)'))) {
  Write-Output "GATE TEST FAIL (NIC-WIRE pattern missing ok=1/attempted=8/tx=8/rx=6/missing=36/errors=0/recovered=1/polls>0/ns>0/nspp>0/capns>0/free=1 tightening: $nwire)"
  exit 1
}
# S13 slice5b (board #98): the live I/O gate must bind ok=1 to a real Read on
# the created queue (qid=1, LBA 0, one block) AND to the seeded data magic, so
# a coherent completion that DMA'd elsewhere cannot pass. Literal space after
# `ok=1`, mid-line `qid=1[ \t]lba=0[ \t]nlb=1[ \t]`, and the line-terminal
# `magic=...(\s|$)` are all required.
if ((-not $ni.Contains('NVME-IO ok=1 ')) -or (-not $ni.Contains('qid=1 lba=0 nlb=1 magic=BASEOS-NVME-IO!(\s|$)'))) {
  Write-Output "GATE TEST FAIL (NVME-IO pattern missing ok=1/qid=1/lba=0/nlb=1/magic tightening: $ni)"
  exit 1
}
# S13 slice6 (board #99): the Write round-trip must bind ok=1 to LBA 1 and to
# the written pattern magic, so a Read-only completion or a Write that landed
# elsewhere cannot pass.
if ((-not $nw.Contains('NVME-WRITE ok=1 ')) -or (-not $nw.Contains('qid=1 lba=1 nlb=1 magic=BASEOS-NVME-WR!(\s|$)'))) {
  Write-Output "GATE TEST FAIL (NVME-WRITE pattern missing ok=1/qid=1/lba=1/nlb=1/magic tightening: $nw)"
  exit 1
}
# S13 slice6 timed burst: fixed work `n=32[ \t]bytes=16384`; `ticks` is
# guest-clock dependent so shape only. The rate clause accepts a positive rate
# or `0 slow=1` (full measured run on a slow host, REVIEW #1231 F2); a
# zero-tick/refused burst is `ok=0` and fails.
if (($nt -notlike '*NVME-THRU ok=1 *') -or (-not $nt.Contains('n=32[ \t]bytes=16384[ \t]ticks=\d+')) -or (-not $nt.Contains('rate=(?:[1-9]\d*|0[ \t]slow=1)(\s|$)'))) {
  Write-Output "GATE TEST FAIL (NVME-THRU pattern missing ok=1/n=32/bytes=16384/rate-slack tightening: $nt)"
  exit 1
}
# S13 slice10 random-read burst: fixed work `n=16[ \t]bytes=8192`, a pinned
# `distinct=16` (REVIEW #1229 F3: every read at a different LBA), and per-read
# `min/med/max` shape. The rate clause accepts a positive IOPS rate or
# `0 slow=1` (a full measured scatter on a slow host, REVIEW #1231 F2). Literal
# space after `ok=1` and `(\s|$)` termination keep ok=0 / short work /
# newline-split and `ok=10` from false-passing.
if (($nr -notlike '*NVME-RAND ok=1 *') -or (-not $nr.Contains('n=16[ \t]bytes=8192[ \t]distinct=16[ \t]ticks=\d+')) -or (-not $nr.Contains('rate=(?:[1-9]\d*|0[ \t]slow=1)[ \t]min=\d+[ \t]med=\d+[ \t]max=\d+(\s|$)'))) {
  Write-Output "GATE TEST FAIL (NVME-RAND pattern missing ok=1/n=16/bytes=8192/distinct=16/rate-slack/min/med/max tightening: $nr)"
  exit 1
}
# S13 slice7 (board #100) DMA-frame teardown. `NVME-FREE ok=1` folds the
# allocator's before==after equality and the released flag, so a leaked or
# refused free prints ok=0. The pattern must pin the boundary space after
# `ok=1`, same-line before/after, and require at least one freed frame
# (`frames=[1-9]\d*`), so a probe that never allocates cannot pass.
if (($nf -notlike '*NVME-FREE ok=1 *') -or (-not $nf.Contains('before=\d+[ \t]')) -or (-not $nf.Contains('[^\r\n]*after=\d+[ \t]')) -or (-not $nf.Contains('[^\r\n]*frames=[1-9]\d*(\s|$)'))) {
  Write-Output "GATE TEST FAIL (NVME-FREE pattern missing ok=1/before/after/frames tightening: $nf)"
  exit 1
}
# S13 slice8 (board #101) live-queue block proof. Same counts as the RAM-disk
# `BLOCK` line but every transfer runs on the live I/O queue. Literal space
# after `ok=1`, mid-line `rd=25[ \t]wr=1[ \t]`, and `q=8(\s|$)` termination keep
# ok=0 / short counts / q=80 from false-passing.
if (($bllive -notlike '*BLOCK-LIVE ok=1 *') -or (-not $bllive.Contains('rd=25[ \t]wr=1')) -or (-not $bllive.Contains('q=8(\s|$)'))) {
  Write-Output "GATE TEST FAIL (BLOCK-LIVE pattern missing ok=1/rd=25/wr=1/q=8 tightening: $bllive)"
  exit 1
}
# S13 slice9 live-queue per-read latency. `n=16` pins the fixed
# `PROOF_BENCH_READS` population; `min`/`med`/`max` are host-dependent so only
# `\d+` shape is pinned. Literal space after `ok=1`, mid-line `[ \t]`, and
# `max=\d+(\s|$)` termination keep ok=0 / short population / newline-split from
# false-passing.
if (($bllat -notlike '*BLOCK-LIVE-LAT ok=1 *') -or (-not $bllat.Contains('n=16[ \t]min=')) -or (-not $bllat.Contains('[ \t]med=\d+[ \t]max=\d+(\s|$)')) ) {
  Write-Output "GATE TEST FAIL (BLOCK-LIVE-LAT pattern missing ok=1/n=16/min/med/max tightening: $bllat)"
  exit 1
}
# S10 slices 2-3 (board #49/#50) live process lifecycle: pattern must carry
# the literal space after `ok=1` (boundary), mid-line `spawned=2[ \t]` /
# `terminated=2[ \t]` pins (a `\s` there would match `\n` and false-pass a
# split pair), plus line-terminal `released=4` / `freed=5` / `roots=2` value
# pins so ok=0, short counts, missing fields, and newline splits all fail.
if (($pr -notlike '*PROC ok=1 *') -or (-not $pr.Contains('spawned=2[ \t]')) -or (-not $pr.Contains('[^\r\n]*terminated=2[ \t]')) -or (-not $pr.Contains('[^\r\n]*released=4[ \t]')) -or (-not $pr.Contains('[^\r\n]*freed=5[ \t]')) -or ($pr -notlike '*roots=2(\s|$)*')) {
  Write-Output "GATE TEST FAIL (PROC pattern missing ok=1/spawned/terminated/released/freed/roots tightening: $pr)"
  exit 1
}
# S10 slice4 (board #51) bounded IPC: pattern must carry the literal space
# after `ok=1` (boundary), mid-line `[ \t]` pins for every count (a `\s`
# there would match `\n` and false-pass a split pair), and a line-terminal
# `term=3` value pin so ok=0, short/zero counts, missing fields, and newline
# splits all fail.
if (($ip -notlike '*IPC ok=1 *') -or (-not $ip.Contains('delivered=1[ \t]')) -or (-not $ip.Contains('[^\r\n]*bytes=5[ \t]')) -or (-not $ip.Contains('[^\r\n]*frames=2[ \t]')) -or (-not $ip.Contains('[^\r\n]*full=1[ \t]')) -or (-not $ip.Contains('[^\r\n]*self=1[ \t]')) -or (-not $ip.Contains('[^\r\n]*unknown=1[ \t]')) -or ($ip -notlike '*term=3(\s|$)*')) {
  Write-Output "GATE TEST FAIL (IPC pattern missing ok=1/delivered/bytes/frames/full/self/unknown/term tightening: $ip)"
  exit 1
}
# S09 slice2l TR gate (REVIEW #648 risk 1 load-bearing gap: TR liveness was
# human-reads-serial, not automated): pattern must carry the literal space
# after `ok=1` (boundary, mirrors GUARD), same-line `[^\r\n]*sel=0x28`,
# and a `sel=0x28(\s|$)` value pin so ok=0 / ok=10 / wrong-sel /
# missing-sel / newline-split pairs fail.
if (($t -notlike '*TR ok=1 *') -or (-not $t.Contains('[^\r\n]*sel=0x28')) -or ($t -notlike '*sel=0x28(\s|$)*')) {
  Write-Output "GATE TEST FAIL (TR pattern missing ok=1/sel tightening: $t)"
  exit 1
}

$cases = @(
  # tag, pattern, sample, expected, label
  @("P1-good", $w1, "PERMAUDIT ok=1 phys=0x80000000 user=0 nx=0 w=1`n", $true, "w=1 passes"),
  @("P1-zero", $w1, "PERMAUDIT ok=1 phys=0x80000000 user=0 nx=0 w=0`n", $false, "w=0 fails"),
  @("P1-ten", $w1, "PERMAUDIT ok=1 phys=0x80000000 user=0 nx=0 w=10`n", $false, "w=10 fails"),
  @("P1-split", $w1, "PERMAUDIT ok=1 phys=0x80000000 user=0 nx=0`n w=1`n", $false, "newline-split fails"),
  @("P2-good", $w2, "PERMAUDIT2 ok=1 phys=0x1000 user=0 nx=0 w=1`n", $true, "w=1 passes"),
  @("P2-zero", $w2, "PERMAUDIT2 ok=1 phys=0x1000 user=0 nx=0 w=0`n", $false, "w=0 fails"),
  @("P2-ten", $w2, "PERMAUDIT2 ok=1 phys=0x1000 user=0 nx=0 w=10`n", $false, "w=10 fails"),
  @("P2-split", $w2, "PERMAUDIT2 ok=1 phys=0x1000 user=0 nx=0`n w=1`n", $false, "newline-split fails"),
  @("U1-good", $u1, "PERMAUDIT ok=1 phys=0x80000000 user=0 nx=0 w=1`n", $true, "user/nx shape passes"),
  @("U1-tab", $u1, "PERMAUDIT ok=1 phys=0x80000000 user=0`t nx=0 w=1`n", $true, "tab separator passes"),
  @("U1-good-flip", $u1, "PERMAUDIT ok=1 phys=0x80000000 user=1 nx=1 w=1`n", $true, "flipped values still pass shape"),
  @("U1-baduser", $u1, "PERMAUDIT ok=1 phys=0x80000000 user=2 nx=0 w=1`n", $false, "user=2 fails"),
  @("U1-ten", $u1, "PERMAUDIT ok=1 phys=0x80000000 user=10 nx=0 w=1`n", $false, "user=10 fails"),
  @("U1-onex", $u1, "PERMAUDIT ok=1 phys=0x80000000 user=1x nx=0 w=1`n", $false, "user=1x fails"),
  @("U1-nouser", $u1, "PERMAUDIT ok=1 phys=0x80000000 nx=0 w=1`n", $false, "missing user fails"),
  @("U1-badnx", $u1, "PERMAUDIT ok=1 phys=0x80000000 user=0 nx=2 w=1`n", $false, "nx=2 fails"),
  @("U1-split", $u1, "PERMAUDIT ok=1 phys=0x80000000 user=0`n nx=0 w=1`n", $false, "newline-split fails"),
  @("U2-good", $u2, "PERMAUDIT2 ok=1 phys=0x1000 user=0 nx=0 w=1`n", $true, "user/nx shape passes"),
  @("U2-tab", $u2, "PERMAUDIT2 ok=1 phys=0x1000 user=0`t nx=0 w=1`n", $true, "tab separator passes"),
  @("U2-good-flip", $u2, "PERMAUDIT2 ok=1 phys=0x1000 user=1 nx=1 w=1`n", $true, "flipped values still pass shape"),
  @("U2-baduser", $u2, "PERMAUDIT2 ok=1 phys=0x1000 user=2 nx=0 w=1`n", $false, "user=2 fails"),
  @("U2-ten", $u2, "PERMAUDIT2 ok=1 phys=0x1000 user=10 nx=0 w=1`n", $false, "user=10 fails"),
  @("U2-onex", $u2, "PERMAUDIT2 ok=1 phys=0x1000 user=1x nx=0 w=1`n", $false, "user=1x fails"),
  @("U2-nouser", $u2, "PERMAUDIT2 ok=1 phys=0x1000 nx=0 w=1`n", $false, "missing user fails"),
  @("U2-badnx", $u2, "PERMAUDIT2 ok=1 phys=0x1000 user=0 nx=2 w=1`n", $false, "nx=2 fails"),
  @("U2-split", $u2, "PERMAUDIT2 ok=1 phys=0x1000 user=0`n nx=0 w=1`n", $false, "newline-split fails"),
  @("G-good", $g, "GUARD ok=1 passed=7/7`n", $true, "ok=1 7/7 passes"),
  @("G-ten", $g, "GUARD ok=10 passed=7/7`n", $false, "ok=10 fails"),
  @("G-onex", $g, "GUARD ok=1x passed=7/7`n", $false, "ok=1x fails"),
  @("G-six", $g, "GUARD ok=1 passed=6/7`n", $false, "6/7 fails"),
  @("G-nopass", $g, "GUARD ok=1`n", $false, "missing passed fails"),
  @("G-split", $g, "GUARD ok=1`n passed=7/7`n", $false, "newline-split fails"),
  @("U-good", $u, "USER ok=1 passed=9/9`n", $true, "ok=1 9/9 passes"),
  @("U-ten", $u, "USER ok=10 passed=9/9`n", $false, "ok=10 fails"),
  @("U-onex", $u, "USER ok=1x passed=9/9`n", $false, "ok=1x fails"),
  @("U-six", $u, "USER ok=1 passed=8/9`n", $false, "8/9 fails"),
  @("U-seven", $u, "USER ok=1 passed=7/7`n", $false, "old 7/7 fails (NX shrink)"),
  @("U-nopass", $u, "USER ok=1`n", $false, "missing passed fails"),
  @("U-split", $u, "USER ok=1`n passed=9/9`n", $false, "newline-split fails"),
  @("R-good", $r, "RMBZ ok=1 nxen=1 walks=2/2 viol=0`n", $true, "ok=1 viol=0 passes"),
  @("R-viol10", $r, "RMBZ ok=1 nxen=1 walks=2/2 viol=10`n", $false, "viol=10 fails fail-closed"),
  @("R-viol1", $r, "RMBZ ok=1 nxen=1 walks=2/2 viol=1`n", $false, "viol=1 fails fail-closed"),
  @("R-ten", $r, "RMBZ ok=10 nxen=1 walks=2/2 viol=0`n", $false, "ok=10 fails"),
  @("R-onex", $r, "RMBZ ok=1x nxen=1 walks=2/2 viol=0`n", $false, "ok=1x fails"),
  @("R-ok0viol1", $r, "RMBZ ok=0 nxen=1 walks=2/2 viol=1`n", $false, "ok=0 viol=1 fails"),
  @("R-noviol", $r, "RMBZ ok=1 nxen=1 walks=2/2`n", $false, "missing viol fails"),
  @("R-split", $r, "RMBZ ok=1 nxen=1 walks=2/2`n viol=0`n", $false, "newline-split fails"),
  @("F-good", $f, "PFCPL ok=1 us=1 cpl=3`n", $true, "ok=1 us=1 cpl=3 passes"),
  @("F-us0", $f, "PFCPL ok=1 us=0 cpl=3`n", $false, "us=0 fails fail-closed"),
  @("F-cpl0", $f, "PFCPL ok=1 us=1 cpl=0`n", $false, "cpl=0 fails fail-closed"),
  @("F-ok0", $f, "PFCPL ok=0 us=1 cpl=3`n", $false, "ok=0 fails fail-closed"),
  @("F-ten", $f, "PFCPL ok=10 us=1 cpl=3`n", $false, "ok=10 fails"),
  @("F-nocpl", $f, "PFCPL ok=1 us=1`n", $false, "missing cpl fails"),
  @("F-split", $f, "PFCPL ok=1 us=1`n cpl=3`n", $false, "newline-split fails"),
  @("Z-good", $z, "PFUS ok=1 us=0 w=0 p=0`n", $true, "ok=1 us=0 w=0 p=0 passes"),
  @("Z-us1", $z, "PFUS ok=1 us=1 w=0 p=0`n", $false, "us=1 fails fail-closed"),
  @("Z-w1", $z, "PFUS ok=1 us=0 w=1 p=0`n", $false, "w=1 fails fail-closed"),
  @("Z-p1", $z, "PFUS ok=1 us=0 w=0 p=1`n", $false, "p=1 fails fail-closed"),
  @("Z-ok0", $z, "PFUS ok=0 us=0 w=0 p=0`n", $false, "ok=0 fails fail-closed"),
  @("Z-ten", $z, "PFUS ok=10 us=0 w=0 p=0`n", $false, "ok=10 fails"),
  @("Z-nop", $z, "PFUS ok=1 us=0 w=0`n", $false, "missing p fails"),
  @("Z-split", $z, "PFUS ok=1 us=0 w=0`n p=0`n", $false, "newline-split fails"),
  @("Q-good", $pfr, "PFFRAME ok=1 cs=0x1b ec=0x15`n", $true, "ok=1 cs=0x1b ec=0x15 passes"),
  @("Q-cs1f", $pfr, "PFFRAME ok=1 cs=0x1f ec=0x15`n", $false, "wrong measured cs fails"),
  @("Q-ec14", $pfr, "PFFRAME ok=1 cs=0x1b ec=0x14`n", $false, "wrong measured ec fails"),
  @("Q-ok0", $pfr, "PFFRAME ok=0 cs=0x1b ec=0x15`n", $false, "ok=0 fails fail-closed"),
  @("Q-ten", $pfr, "PFFRAME ok=10 cs=0x1b ec=0x15`n", $false, "ok=10 fails"),
  @("Q-noec", $pfr, "PFFRAME ok=1 cs=0x1b`n", $false, "missing ec fails"),
  @("Q-split", $pfr, "PFFRAME ok=1 cs=0x1b`n ec=0x15`n", $false, "newline-split fails"),
  @("Y-good", $y, "TRYSTORE low=0 high=1 lcode=0x0 hcode=0x3 rok=1`n", $true, "low/high/code/rok passes"),
  @("Y-low1", $y, "TRYSTORE low=1 high=1 lcode=0x0 hcode=0x3 rok=1`n", $false, "low=1 fails fail-closed"),
  @("Y-high0", $y, "TRYSTORE low=0 high=0 lcode=0x0 hcode=0x3 rok=1`n", $false, "high=0 fails fail-closed"),
  @("Y-badhcode", $y, "TRYSTORE low=0 high=1 lcode=0x0 hcode=0x7 rok=1`n", $false, "wrong hcode fails"),
  @("Y-rok0", $y, "TRYSTORE low=0 high=1 lcode=0x0 hcode=0x3 rok=0`n", $false, "rok=0 fails fail-closed"),
  @("Y-rok10", $y, "TRYSTORE low=0 high=1 lcode=0x0 hcode=0x3 rok=10`n", $false, "rok=10 fails"),
  @("Y-norok", $y, "TRYSTORE low=0 high=1 lcode=0x0 hcode=0x3`n", $false, "missing rok fails"),
  @("Y-split", $y, "TRYSTORE low=0 high=1 lcode=0x0 hcode=0x3`n rok=1`n", $false, "newline-split fails"),
  @("N-good", $yn, "TRYSTORE-NMI ok=1 nmi=0 mce=0 idtr=1`n", $true, "ok=1 nmi=0 mce=0 idtr=1 passes"),
  @("N-nmi1", $yn, "TRYSTORE-NMI ok=1 nmi=1 mce=0 idtr=1`n", $false, "nmi=1 fails fail-closed"),
  @("N-mce1", $yn, "TRYSTORE-NMI ok=1 nmi=0 mce=1 idtr=1`n", $false, "mce=1 fails fail-closed"),
  @("N-ok0", $yn, "TRYSTORE-NMI ok=0 nmi=0 mce=0 idtr=1`n", $false, "ok=0 fails fail-closed"),
  @("N-ten", $yn, "TRYSTORE-NMI ok=10 nmi=0 mce=0 idtr=1`n", $false, "ok=10 fails"),
  @("N-nomce", $yn, "TRYSTORE-NMI ok=1 nmi=0 idtr=1`n", $false, "missing mce fails"),
  @("N-noidtr", $yn, "TRYSTORE-NMI ok=1 nmi=0 mce=0`n", $false, "missing idtr fails"),
  @("N-idtr0", $yn, "TRYSTORE-NMI ok=1 nmi=0 mce=0 idtr=0`n", $false, "idtr=0 fails fail-closed"),
  @("N-ok0idtr0", $yn, "TRYSTORE-NMI ok=0 nmi=0 mce=0 idtr=0`n", $false, "ok=0 idtr=0 fails"),
  @("N-split", $yn, "TRYSTORE-NMI ok=1 nmi=0`n mce=0 idtr=1`n", $false, "newline-split nmi/mce fails"),
  @("N-splitidtr", $yn, "TRYSTORE-NMI ok=1 nmi=0 mce=0`n idtr=1`n", $false, "newline-split idtr fails"),
  @("T-good", $t, "TR ok=1 sel=0x28`n", $true, "ok=1 sel=0x28 passes"),
  @("T-ok0", $t, "TR ok=0 sel=0x0`n", $false, "ok=0 fails fail-closed"),
  @("T-ten", $t, "TR ok=10 sel=0x28`n", $false, "ok=10 fails"),
  @("T-onex", $t, "TR ok=1x sel=0x28`n", $false, "ok=1x fails"),
  @("T-badsel", $t, "TR ok=1 sel=0x30`n", $false, "wrong sel fails"),
  @("T-split", $t, "TR ok=1`n sel=0x28`n", $false, "newline-split fails"),
  @("S-good-valid", $s, "USTACK ok=1 label=valid`n", $true, "ok=1 valid passes wired gate"),
  @("S-ok0", $s, "USTACK ok=0 label=valid`n", $false, "ok=0 fails fail-closed"),
  @("S-refuse-perms", $s, "USTACK ok=1 label=perms-refused`n", $false, "perms-refused label fails wired gate"),
  @("S-refuse-walk", $s, "USTACK ok=1 label=walk-failed`n", $false, "walk-failed label fails wired gate"),
  @("S-nolabel", $s, "USTACK ok=1`n", $false, "missing label fails"),
  @("S-ten", $s, "USTACK ok=10 label=valid`n", $false, "ok=10 fails"),
  @("S-split", $s, "USTACK ok=1`n label=valid`n", $false, "newline-split fails"),
  @("U-good", $um, "UMAP ok=1 stage=0 rsn=0 nxe=1 base=0xdc00000 pt=0x7000 pd=0xdc000e3 usplit=0`n", $true, "ok=1 stage=0 usplit=0 passes"),
  @("U-ok0", $um, "UMAP ok=0 stage=0 rsn=0 nxe=1 base=0xdc00000 pt=0x7000 pd=0xdc000e3 usplit=0`n", $false, "ok=0 fails fail-closed"),
  @("U-stage2", $um, "UMAP ok=1 stage=2 rsn=7 nxe=1 base=0xdc00000 pt=0xffffffffffffffff pd=0xdc000e3 usplit=0`n", $false, "nonzero stage fails"),
  @("U-usplit1", $um, "UMAP ok=1 stage=0 rsn=0 nxe=1 base=0xdc00000 pt=0x7000 pd=0xdc000e7 usplit=1`n", $false, "usplit=1 fails (leaf must stay supervisor)"),
  @("U-nousplit", $um, "UMAP ok=1 stage=0 rsn=0 nxe=1 base=0xdc00000 pt=0x7000 pd=0xdc000e3`n", $false, "missing usplit fails"),
  @("U-nopd", $um, "UMAP ok=1 stage=0 rsn=0 nxe=1 base=0xdc00000 pt=0x7000 usplit=0`n", $false, "missing pd fails"),
  @("U-ten", $um, "UMAP ok=10 stage=0 rsn=0 nxe=1 base=0xdc00000 pt=0x7000 pd=0xdc000e3 usplit=0`n", $false, "ok=10 fails"),
  @("U-split", $um, "UMAP ok=1 stage=0 rsn=0 nxe=1 base=0xdc00000 pt=0x7000 pd=0xdc000e3`n usplit=0`n", $false, "newline-split fails"),
  @("C-good", $uc, "UCODE ok=1 stage=0 code=0x7f0000001000 stack=0x7f0000002000 pte=0x8000000000000163`n", $true, "ok=1 stage=0 pte passes"),
  @("C-ok0", $uc, "UCODE ok=0 stage=4 code=0x7f0000001000 stack=0x7f0000002000 pte=0xffffffffffffffff`n", $false, "ok=0 fails fail-closed"),
  @("C-stage4", $uc, "UCODE ok=1 stage=4 code=0x7f0000001000 stack=0x7f0000002000 pte=0x163`n", $false, "nonzero stage fails"),
  @("C-nopte", $uc, "UCODE ok=1 stage=0 code=0x7f0000001000 stack=0x7f0000002000`n", $false, "missing pte fails"),
  @("C-ten", $uc, "UCODE ok=10 stage=0 code=0x7f0000001000 stack=0x7f0000002000 pte=0x163`n", $false, "ok=10 fails"),
  @("C-split", $uc, "UCODE ok=1 stage=0 code=0x7f0000001000 stack=0x7f0000002000`n pte=0x163`n", $false, "newline-split fails"),
  @("V-good", $sc, "SYSCALL ok=1 n=1 ret=1`n", $true, "ok=1 n=1 ret=1 passes"),
  @("V-ok0", $sc, "SYSCALL ok=0 n=1 ret=0`n", $false, "ok=0 fails fail-closed"),
  @("V-ret0", $sc, "SYSCALL ok=1 n=1 ret=0`n", $false, "ret=0 fails dispatch proof"),
  @("V-n2", $sc, "SYSCALL ok=1 n=2 ret=1`n", $false, "wrong syscall number fails"),
  @("V-ten", $sc, "SYSCALL ok=10 n=1 ret=1`n", $false, "ok=10 fails"),
  @("V-noret", $sc, "SYSCALL ok=1 n=1`n", $false, "missing ret fails"),
  @("V-split", $sc, "SYSCALL ok=1 n=1`n ret=1`n", $false, "newline-split fails"),
  @("E-good", $ss, "SYSCALL ok=1 n=3 ret=5`n", $true, "ok=1 n=3 ret=5 passes"),
  @("E-ok0", $ss, "SYSCALL ok=0 n=3 ret=0`n", $false, "ok=0 Send refusal fails"),
  @("E-ret0", $ss, "SYSCALL ok=1 n=3 ret=0`n", $false, "zero copied length fails"),
  @("E-n4", $ss, "SYSCALL ok=1 n=4 ret=5`n", $false, "wrong syscall number fails"),
  @("E-ten", $ss, "SYSCALL ok=10 n=3 ret=5`n", $false, "ok=10 fails"),
  @("E-split", $ss, "SYSCALL ok=1 n=3`n ret=5`n", $false, "newline-split fails"),
  @("W-good", $sr, "SYSCALL ok=1 n=4 ret=5`n", $true, "ok=1 n=4 ret=5 passes"),
  @("W-ok0", $sr, "SYSCALL ok=0 n=4 ret=0`n", $false, "ok=0 Recv refusal fails"),
  @("W-ret0", $sr, "SYSCALL ok=1 n=4 ret=0`n", $false, "zero copied length fails"),
  @("W-n3", $sr, "SYSCALL ok=1 n=3 ret=5`n", $false, "wrong syscall number fails"),
  @("W-ten", $sr, "SYSCALL ok=10 n=4 ret=5`n", $false, "ok=10 fails"),
  @("W-split", $sr, "SYSCALL ok=1 n=4`n ret=5`n", $false, "newline-split fails"),
  @("SP-good", $sp, "SENDPROOF ok=1 bytes=5 from=1`n", $true, "ok=1 bytes=5 from=1 passes"),
  @("SP-ok0", $sp, "SENDPROOF ok=0 bytes=5 from=1`n", $false, "ok=0 fails fail-closed"),
  @("SP-bytes4", $sp, "SENDPROOF ok=1 bytes=4 from=1`n", $false, "short byte count fails"),
  @("SP-from2", $sp, "SENDPROOF ok=1 bytes=5 from=2`n", $false, "wrong sender pid fails"),
  @("SP-from10", $sp, "SENDPROOF ok=1 bytes=5 from=10`n", $false, "from=10 fails end-anchor"),
  @("SP-ok10", $sp, "SENDPROOF ok=10 bytes=5 from=1`n", $false, "ok=10 fails"),
  @("SP-split", $sp, "SENDPROOF ok=1 bytes=5`n from=1`n", $false, "newline-split fails"),
  @("B-good", $bl, "BLOCK ok=1 rd=25 wr=1 q=8`n", $true, "ok=1 rd=25 wr=1 q=8 passes"),
  @("B-ok0", $bl, "BLOCK ok=0 rd=0 wr=0 q=0`n", $false, "ok=0 fails fail-closed"),
  @("B-rd24", $bl, "BLOCK ok=1 rd=24 wr=1 q=8`n", $false, "short read count fails"),
  @("B-rd250", $bl, "BLOCK ok=1 rd=250 wr=1 q=8`n", $false, "rd=250 fails suffix"),
  @("B-wr0", $bl, "BLOCK ok=1 rd=25 wr=0 q=8`n", $false, "zero write count fails"),
  @("B-wr2", $bl, "BLOCK ok=1 rd=25 wr=2 q=8`n", $false, "wrong write count fails"),
  @("B-q7", $bl, "BLOCK ok=1 rd=25 wr=1 q=7`n", $false, "short queue depth fails"),
  @("B-q80", $bl, "BLOCK ok=1 rd=25 wr=1 q=80`n", $false, "q=80 fails end-anchor"),
  @("B-noq", $bl, "BLOCK ok=1 rd=25 wr=1`n", $false, "missing q fails"),
  @("B-ten", $bl, "BLOCK ok=10 rd=25 wr=1 q=8`n", $false, "ok=10 fails"),
  @("B-split", $bl, "BLOCK ok=1 rd=25 wr=1`n q=8`n", $false, "newline-split fails"),
  @("BL-good", $bll, "BLOCK-LAT ok=1 n=16 min=120 med=140 max=200`n", $true, "ok=1 n=16 timing shape passes"),
  @("BL-ok0", $bll, "BLOCK-LAT ok=0 n=0 min=0 med=0 max=0`n", $false, "ok=0 fails fail-closed"),
  @("BL-n15", $bll, "BLOCK-LAT ok=1 n=15 min=120 med=140 max=200`n", $false, "short population fails"),
  @("BL-n160", $bll, "BLOCK-LAT ok=1 n=160 min=120 med=140 max=200`n", $false, "n=160 fails suffix"),
  @("BL-nomax", $bll, "BLOCK-LAT ok=1 n=16 min=120 med=140`n", $false, "missing max fails"),
  @("BL-split", $bll, "BLOCK-LAT ok=1 n=16 min=120 med=140`n max=200`n", $false, "newline-split fails"),
  @("BT-good", $blt, "BLOCK-THRU ok=1 n=16 bytes=8192 ticks=1234 rate=6`n", $true, "ok=1 n=16 bytes=8192 rate=6 passes"),
  @("BT-slow", $blt, "BLOCK-THRU ok=1 n=16 bytes=8192 ticks=20000000 rate=0 slow=1`n", $true, "full measured slow run (rate=0 slow=1) passes"),
  @("BT-slow-bytes0", $blt, "BLOCK-THRU ok=1 n=16 bytes=0 ticks=20000000 rate=0 slow=1`n", $false, "slow=1 cannot mask zero work (bytes=0 fails)"),
  @("BT-ok0", $blt, "BLOCK-THRU ok=0 n=0 bytes=0 ticks=0 rate=0`n", $false, "ok=0 fails fail-closed"),
  @("BT-ok0-iso", $blt, "BLOCK-THRU ok=0 n=16 bytes=8192 ticks=1234 rate=6`n", $false, "ok=0 with all-valid fields fails on ok alone"),
  @("BT-rate0", $blt, "BLOCK-THRU ok=1 n=16 bytes=8192 ticks=0 rate=0`n", $false, "zero-tick/zero-rate without slow fails"),
  @("BT-n15", $blt, "BLOCK-THRU ok=1 n=15 bytes=8192 ticks=1234 rate=6`n", $false, "short read count fails"),
  @("BT-bytes0", $blt, "BLOCK-THRU ok=1 n=16 bytes=0 ticks=1234 rate=6`n", $false, "wrong byte count fails"),
  @("BT-noticks", $blt, "BLOCK-THRU ok=1 n=16 bytes=8192 rate=6`n", $false, "missing ticks fails"),
  @("BT-ten", $blt, "BLOCK-THRU ok=10 n=16 bytes=8192 ticks=1234 rate=6`n", $false, "ok=10 fails"),
  @("BT-split", $blt, "BLOCK-THRU ok=1 n=16 bytes=8192`n ticks=1234 rate=6`n", $false, "newline-split fails"),
  @("NV-good", $nv, "NVME ok=1 src=fixture bdf=24 vs=0x10300 cc=0x460000 csts=0x1 vid=0x1b36 ssvid=0x1b36 mqes=1023 mdts=5 sn=BASEOFAKE12345678901 mn=BASEO-NVME-FAKE-CONTROLLER-0123456789XYZ`n", $true, "ok=1 src=fixture full discovery line passes"),
  @("NV-ok0", $nv, "NVME ok=0`n", $false, "ok=0 fails fail-closed"),
  @("NV-srchw", $nv, "NVME ok=1 src=hw bdf=24 vs=0x10300 cc=0x460000 csts=0x1 vid=0x1b36 ssvid=0x1b36 mqes=1023 mdts=5 sn=BASEOFAKE12345678901 mn=BASEO-NVME-FAKE-CONTROLLER-0123456789XYZ`n", $false, "src=hw fails until #76 real path is wired"),
  @("NV-srcmissing", $nv, "NVME ok=1 bdf=24 vs=0x10300 cc=0x460000 csts=0x1 vid=0x1b36 ssvid=0x1b36 mqes=1023 mdts=5 sn=BASEOFAKE12345678901 mn=BASEO-NVME-FAKE-CONTROLLER-0123456789XYZ`n", $false, "missing src provenance fails"),
  @("NV-bdf23", $nv, "NVME ok=1 src=fixture bdf=23 vs=0x10300 cc=0x460000 csts=0x1 vid=0x1b36 ssvid=0x1b36 mqes=1023 mdts=5 sn=BASEOFAKE12345678901 mn=BASEO-NVME-FAKE-CONTROLLER-0123456789XYZ`n", $false, "wrong bdf fails"),
  @("NV-vs", $nv, "NVME ok=1 src=fixture bdf=24 vs=0x10301 cc=0x460000 csts=0x1 vid=0x1b36 ssvid=0x1b36 mqes=1023 mdts=5 sn=BASEOFAKE12345678901 mn=BASEO-NVME-FAKE-CONTROLLER-0123456789XYZ`n", $false, "wrong version fails"),
  @("NV-cc", $nv, "NVME ok=1 src=fixture bdf=24 vs=0x10300 cc=0x460001 csts=0x1 vid=0x1b36 ssvid=0x1b36 mqes=1023 mdts=5 sn=BASEOFAKE12345678901 mn=BASEO-NVME-FAKE-CONTROLLER-0123456789XYZ`n", $false, "wrong CC fails"),
  @("NV-csts0", $nv, "NVME ok=1 src=fixture bdf=24 vs=0x10300 cc=0x460000 csts=0x0 vid=0x1b36 ssvid=0x1b36 mqes=1023 mdts=5 sn=BASEOFAKE12345678901 mn=BASEO-NVME-FAKE-CONTROLLER-0123456789XYZ`n", $false, "wrong CSTS fails"),
  @("NV-vid", $nv, "NVME ok=1 src=fixture bdf=24 vs=0x10300 cc=0x460000 csts=0x1 vid=0x1b37 ssvid=0x1b36 mqes=1023 mdts=5 sn=BASEOFAKE12345678901 mn=BASEO-NVME-FAKE-CONTROLLER-0123456789XYZ`n", $false, "wrong vendor id fails"),
  @("NV-ssvid", $nv, "NVME ok=1 src=fixture bdf=24 vs=0x10300 cc=0x460000 csts=0x1 vid=0x1b36 ssvid=0x1b37 mqes=1023 mdts=5 sn=BASEOFAKE12345678901 mn=BASEO-NVME-FAKE-CONTROLLER-0123456789XYZ`n", $false, "wrong subsystem vendor id fails"),
  @("NV-mqes", $nv, "NVME ok=1 src=fixture bdf=24 vs=0x10300 cc=0x460000 csts=0x1 vid=0x1b36 ssvid=0x1b36 mqes=1024 mdts=5 sn=BASEOFAKE12345678901 mn=BASEO-NVME-FAKE-CONTROLLER-0123456789XYZ`n", $false, "wrong MQES fails"),
  @("NV-mdts", $nv, "NVME ok=1 src=fixture bdf=24 vs=0x10300 cc=0x460000 csts=0x1 vid=0x1b36 ssvid=0x1b36 mqes=1023 mdts=6 sn=BASEOFAKE12345678901 mn=BASEO-NVME-FAKE-CONTROLLER-0123456789XYZ`n", $false, "wrong MDTS fails"),
  @("NV-sn", $nv, "NVME ok=1 src=fixture bdf=24 vs=0x10300 cc=0x460000 csts=0x1 vid=0x1b36 ssvid=0x1b36 mqes=1023 mdts=5 sn=BASEOFAKE1234567890 mn=BASEO-NVME-FAKE-CONTROLLER-0123456789XYZ`n", $false, "short serial fails"),
  @("NV-mn", $nv, "NVME ok=1 src=fixture bdf=24 vs=0x10300 cc=0x460000 csts=0x1 vid=0x1b36 ssvid=0x1b36 mqes=1023 mdts=5 sn=BASEOFAKE12345678901 mn=BASEO-NVME-FAKE-CONTROLLER-0123456789XY`n", $false, "short model fails"),
  @("NV-ten", $nv, "NVME ok=10 src=fixture bdf=24 vs=0x10300 cc=0x460000 csts=0x1 vid=0x1b36 ssvid=0x1b36 mqes=1023 mdts=5 sn=BASEOFAKE12345678901 mn=BASEO-NVME-FAKE-CONTROLLER-0123456789XYZ`n", $false, "ok=10 fails"),
  @("NV-novs", $nv, "NVME ok=1 src=fixture bdf=24 cc=0x460000 csts=0x1 vid=0x1b36 ssvid=0x1b36 mqes=1023 mdts=5 sn=BASEOFAKE12345678901 mn=BASEO-NVME-FAKE-CONTROLLER-0123456789XYZ`n", $false, "missing vs fails"),
  @("NV-split", $nv, "NVME ok=1 src=fixture bdf=24 vs=0x10300 cc=0x460000`n csts=0x1 vid=0x1b36 ssvid=0x1b36 mqes=1023 mdts=5 sn=BASEOFAKE12345678901 mn=BASEO-NVME-FAKE-CONTROLLER-0123456789XYZ`n", $false, "newline-split fails"),
  @("MC-good", $mc, "MCFG ok=1 base=0xe0000000 seg=0 bus=0-255`n", $true, "ok=1 nonzero base seg=0 bus range passes"),
  @("MC-ok0", $mc, "MCFG ok=0 reason=nomcfg`n", $false, "ok=0 fails fail-closed"),
  @("MC-base0", $mc, "MCFG ok=1 base=0x0 seg=0 bus=0-255`n", $false, "zero base fails"),
  @("MC-seg1", $mc, "MCFG ok=1 base=0xe0000000 seg=1 bus=0-255`n", $false, "wrong segment fails"),
  @("MC-nobus", $mc, "MCFG ok=1 base=0xe0000000 seg=0`n", $false, "missing bus range fails"),
  @("MC-ten", $mc, "MCFG ok=10 base=0xe0000000 seg=0 bus=0-255`n", $false, "ok=10 fails"),
  @("MC-split", $mc, "MCFG ok=1 base=0xe0000000`n seg=0 bus=0-255`n", $false, "newline-split fails"),
  @("NH-good", $nh, "NVME-HW ok=1 stage=identify bdf=32 bar0=0xfe000000 probe=0x8086 vid=0x1b36 ssvid=0x1af4 mqes=63 mdts=5 nsze=2048 ncap=2048 sn=baseos`n", $true, "live identify witness passes"),
  @("NH-nonsze", $nh, "NVME-HW ok=1 stage=identify bdf=32 bar0=0xfe000000 probe=0x8086 vid=0x1b36 ssvid=0x1af4 mqes=63 mdts=5 ncap=2048 sn=baseos`n", $false, "missing namespace NSZE fails"),
  @("NH-noncap", $nh, "NVME-HW ok=1 stage=identify bdf=32 bar0=0xfe000000 probe=0x8086 vid=0x1b36 ssvid=0x1af4 mqes=63 mdts=5 nsze=2048 sn=baseos`n", $false, "missing namespace NCAP fails"),
  @("NH-nsze0", $nh, "NVME-HW ok=1 stage=identify bdf=32 bar0=0xfe000000 probe=0x8086 vid=0x1b36 ssvid=0x1af4 mqes=63 mdts=5 nsze=0 ncap=2048 sn=baseos`n", $false, "zero NSZE (unfilled frame) fails"),
  @("NH-ncap0", $nh, "NVME-HW ok=1 stage=identify bdf=32 bar0=0xfe000000 probe=0x8086 vid=0x1b36 ssvid=0x1af4 mqes=63 mdts=5 nsze=2048 ncap=0 sn=baseos`n", $false, "zero NCAP (unfilled frame) fails"),
  @("NH-nsze-wrong", $nh, "NVME-HW ok=1 stage=identify bdf=32 bar0=0xfe000000 probe=0x8086 vid=0x1b36 ssvid=0x1af4 mqes=63 mdts=5 nsze=1024 ncap=2048 sn=baseos`n", $false, "wrong NSZE geometry fails"),
  @("NH-split-ns", $nh, "NVME-HW ok=1 stage=identify bdf=32 bar0=0xfe000000 probe=0x8086 vid=0x1b36 ssvid=0x1af4 mqes=63 mdts=5`n nsze=2048 ncap=2048 sn=baseos`n", $false, "newline-split namespace fields fail"),
  @("NH-ok0", $nh, "NVME-HW ok=0 reason=no-controller probe=0x8086`n", $false, "ok=0 fails fail-closed"),
  @("NH-stage-bar0", $nh, "NVME-HW ok=1 stage=bar0 bdf=32 bar0=0xfe000000 probe=0x8086 vid=0x1b36 ssvid=0x1af4 mqes=63 mdts=5 sn=baseos`n", $false, "unfinished bar0 stage fails"),
  @("NH-rawdword", $nh, "NVME-HW ok=1 stage=identify bdf=32 bar0=0xfe000000 probe=0x29c08086 vid=0x1b36 ssvid=0x1af4 mqes=63 mdts=5 sn=baseos`n", $false, "raw vendor|device dword fails (must mask)"),
  @("NH-probe0", $nh, "NVME-HW ok=1 stage=identify bdf=32 bar0=0xfe000000 probe=0x0 vid=0x1b36 ssvid=0x1af4 mqes=63 mdts=5 sn=baseos`n", $false, "zero probe fails"),
  @("NH-noprobe", $nh, "NVME-HW ok=1 stage=identify bdf=32 bar0=0xfe000000 vid=0x1b36 ssvid=0x1af4 mqes=63 mdts=5 sn=baseos`n", $false, "missing probe fails"),
  @("NH-vid", $nh, "NVME-HW ok=1 stage=identify bdf=32 bar0=0xfe000000 probe=0x8086 vid=0x1b37 ssvid=0x1af4 mqes=63 mdts=5 sn=baseos`n", $false, "wrong Identify vendor fails"),
  @("NH-ssvid", $nh, "NVME-HW ok=1 stage=identify bdf=32 bar0=0xfe000000 probe=0x8086 vid=0x1b36 ssvid=0x1b36 mqes=63 mdts=5 sn=baseos`n", $false, "wrong Identify subsystem vendor fails"),
  @("NH-sn", $nh, "NVME-HW ok=1 stage=identify bdf=32 bar0=0xfe000000 probe=0x8086 vid=0x1b36 ssvid=0x1af4 mqes=63 mdts=5 sn=qemu`n", $false, "wrong Identify serial fails"),
  @("NH-nosn", $nh, "NVME-HW ok=1 stage=identify bdf=32 bar0=0xfe000000 probe=0x8086 vid=0x1b36 ssvid=0x1af4 mqes=63 mdts=5`n", $false, "missing serial fails"),
  @("NH-ten", $nh, "NVME-HW ok=10 stage=identify bdf=32 bar0=0xfe000000 probe=0x8086 vid=0x1b36 ssvid=0x1af4 mqes=63 mdts=5 sn=baseos`n", $false, "ok=10 fails"),
  @("NH-split", $nh, "NVME-HW ok=1 stage=identify bdf=32 bar0=0xfe000000 probe=0x8086`n vid=0x1b36 ssvid=0x1af4 mqes=63 mdts=5 sn=baseos`n", $false, "newline-split fails"),
  @("NIC-good", $nic, "NIC-HW ok=1 bdf=16 bar0=0xfe000000 vid=0x8086 did=0x100e class=0x2000000 status=0x80080783`n", $true, "live e1000 identity witness passes"),
  @("NIC-ok0", $nic, "NIC-HW ok=0 reason=no-controller`n", $false, "ok=0 fails fail-closed"),
  @("NIC-vid", $nic, "NIC-HW ok=1 bdf=16 bar0=0xfe000000 vid=0x8087 did=0x100e class=0x2000000 status=0x80080783`n", $false, "wrong vendor fails"),
  @("NIC-did", $nic, "NIC-HW ok=1 bdf=16 bar0=0xfe000000 vid=0x8086 did=0x100f class=0x2000000 status=0x80080783`n", $false, "wrong device fails (status alone is not identity)"),
  @("NIC-nostatus", $nic, "NIC-HW ok=1 bdf=16 bar0=0xfe000000 vid=0x8086 did=0x100e class=0x2000000`n", $false, "missing status fails"),
  @("NIC-ten", $nic, "NIC-HW ok=10 bdf=16 bar0=0xfe000000 vid=0x8086 did=0x100e class=0x2000000 status=0x80080783`n", $false, "ok=10 fails"),
  @("NIC-split", $nic, "NIC-HW ok=1 bdf=16`n bar0=0xfe000000 vid=0x8086 did=0x100e class=0x2000000 status=0x80080783`n", $false, "newline-split fails"),
  @("NIR-good", $nring, "NIC-RING ok=1 tx=1 rx=1 len=64 err=0 frames=4 free=1`n", $true, "live loopback ring witness passes"),
  @("NIR-ok0", $nring, "NIC-RING ok=0 reason=rx-timeout`n", $false, "ok=0 fails fail-closed"),
  @("NIR-tx0", $nring, "NIC-RING ok=1 tx=0 rx=1 len=64 err=0 frames=4 free=1`n", $false, "missing TX completion fails"),
  @("NIR-rx0", $nring, "NIC-RING ok=1 tx=1 rx=0 len=64 err=0 frames=4 free=1`n", $false, "missing RX completion fails"),
  @("NIR-err1", $nring, "NIC-RING ok=1 tx=1 rx=1 len=64 err=1 frames=4 free=1`n", $false, "nonzero RX errors fail"),
  @("NIR-frames3", $nring, "NIC-RING ok=1 tx=1 rx=1 len=64 err=0 frames=3 free=1`n", $false, "short frame count fails"),
  @("NIR-notfree", $nring, "NIC-RING ok=1 tx=1 rx=1 len=64 err=0 frames=4 free=0`n", $false, "unreleased frames fail"),
  @("NIR-nolen", $nring, "NIC-RING ok=1 tx=1 rx=1 err=0 frames=4 free=1`n", $false, "missing device-written len fails"),
  @("NIR-ten", $nring, "NIC-RING ok=10 tx=1 rx=1 len=64 err=0 frames=4 free=1`n", $false, "ok=10 fails"),
  @("NIR-split", $nring, "NIC-RING ok=1 tx=1 rx=1`n len=64 err=0 frames=4 free=1`n", $false, "newline-split fails"),
  @("NSVC-good", $nsvc, "NIC-SVC ok=1 tx=8 rx=8 len=68 err=0 lost=0 polls=16 ticks=3284604 frames=4 free=1`n", $true, "sustained burst witness passes"),
  @("NSVC-ok0", $nsvc, "NIC-SVC ok=0 reason=rx-timeout`n", $false, "ok=0 fails fail-closed"),
  @("NSVC-tx7", $nsvc, "NIC-SVC ok=1 tx=7 rx=8 len=68 err=0 lost=0 polls=16 ticks=1 frames=4 free=1`n", $false, "missing a TX completion fails"),
  @("NSVC-rx7", $nsvc, "NIC-SVC ok=1 tx=8 rx=7 len=68 err=0 lost=0 polls=16 ticks=1 frames=4 free=1`n", $false, "missing an RX completion fails"),
  @("NSVC-lost1", $nsvc, "NIC-SVC ok=1 tx=8 rx=8 len=68 err=0 lost=1 polls=16 ticks=1 frames=4 free=1`n", $false, "a lost frame fails"),
  @("NSVC-err1", $nsvc, "NIC-SVC ok=1 tx=8 rx=8 len=68 err=1 lost=0 polls=16 ticks=1 frames=4 free=1`n", $false, "nonzero RX errors fail"),
  @("NSVC-nolen", $nsvc, "NIC-SVC ok=1 tx=8 rx=8 err=0 lost=0 polls=16 ticks=1 frames=4 free=1`n", $false, "missing device-written len fails"),
  @("NSVC-notfree", $nsvc, "NIC-SVC ok=1 tx=8 rx=8 len=68 err=0 lost=0 polls=16 ticks=1 frames=4 free=0`n", $false, "unreleased frames fail"),
  @("NSVC-ten", $nsvc, "NIC-SVC ok=10 tx=8 rx=8 len=68 err=0 lost=0 polls=16 ticks=1 frames=4 free=1`n", $false, "ok=10 fails"),
  @("NSVC-split", $nsvc, "NIC-SVC ok=1 tx=8 rx=8 len=68`n err=0 lost=0 polls=16 ticks=1 frames=4 free=1`n", $false, "newline-split fails"),
  @("NLOSS-good", $nloss, "NIC-LOSS ok=1 tx=1 rx=0 lost=1 err=1`n", $true, "live loss-injection witness passes"),
  @("NLOSS-ok0", $nloss, "NIC-LOSS ok=0 tx=1 rx=0 lost=1 err=1`n", $false, "ok=0 fails fail-closed"),
  @("NLOSS-lost0", $nloss, "NIC-LOSS ok=1 tx=1 rx=0 lost=0 err=0`n", $false, "a clean burst (lost=0) is not a loss witness"),
  @("NLOSS-err0", $nloss, "NIC-LOSS ok=1 tx=1 rx=0 lost=1 err=0`n", $false, "a true RX drop (err=0) is not the content-mismatch witness"),
  @("NLOSS-rx1", $nloss, "NIC-LOSS ok=1 tx=1 rx=1 lost=1 err=1`n", $false, "an accepted frame fails the negative"),
  @("NLOSS-tx0", $nloss, "NIC-LOSS ok=1 tx=0 rx=0 lost=1 err=1`n", $false, "missing TX completion fails"),
  @("NLOSS-lost2", $nloss, "NIC-LOSS ok=1 tx=1 rx=0 lost=2 err=2`n", $false, "loss over-count fails"),
  @("NLOSS-ten", $nloss, "NIC-LOSS ok=10 tx=1 rx=0 lost=1 err=1`n", $false, "ok=10 fails"),
  @("NLOSS-split", $nloss, "NIC-LOSS ok=1 tx=1 rx=0`n lost=1 err=1`n", $false, "newline-split fails"),
  @("NDROP-good", $ndrop, "NIC-DROP ok=1 en=1 dis=0 tx=1 dd=0 acc=0 err=0 ptx=1 prx=1 pacc=1`n", $true, "live RX-disabled drop witness passes"),
  @("NDROP-ok0", $ndrop, "NIC-DROP ok=0 en=1 dis=0 tx=1 dd=0 acc=0 err=0 ptx=1 prx=1 pacc=1`n", $false, "ok=0 fails fail-closed"),
  @("NDROP-en0", $ndrop, "NIC-DROP ok=1 en=0 dis=0 tx=1 dd=0 acc=0 err=0 ptx=1 prx=1 pacc=1`n", $false, "an enable that did not stick fails"),
  @("NDROP-dis1", $ndrop, "NIC-DROP ok=1 en=1 dis=1 tx=1 dd=0 acc=0 err=0 ptx=1 prx=1 pacc=1`n", $false, "a disable that did not stick fails"),
  @("NDROP-tx0", $ndrop, "NIC-DROP ok=1 en=1 dis=0 tx=0 dd=0 acc=0 err=0 ptx=1 prx=1 pacc=1`n", $false, "missing TX completion fails"),
  @("NDROP-dd1", $ndrop, "NIC-DROP ok=1 en=1 dis=0 tx=1 dd=1 acc=0 err=0 ptx=1 prx=1 pacc=1`n", $false, "an RX completion while disabled fails"),
  @("NDROP-acc1", $ndrop, "NIC-DROP ok=1 en=1 dis=0 tx=1 dd=0 acc=1 err=0 ptx=1 prx=1 pacc=1`n", $false, "an accepted frame fails the drop"),
  @("NDROP-err1", $ndrop, "NIC-DROP ok=1 en=1 dis=0 tx=1 dd=0 acc=0 err=1 ptx=1 prx=1 pacc=1`n", $false, "nonzero RX error bits fail"),
  @("NDROP-ptx0", $ndrop, "NIC-DROP ok=1 en=1 dis=0 tx=1 dd=0 acc=0 err=0 ptx=0 prx=1 pacc=1`n", $false, "missing after-positive TX fails"),
  @("NDROP-prx0", $ndrop, "NIC-DROP ok=1 en=1 dis=0 tx=1 dd=0 acc=0 err=0 ptx=1 prx=0 pacc=1`n", $false, "missing after-positive RX fails"),
  @("NDROP-pacc0", $ndrop, "NIC-DROP ok=1 en=1 dis=0 tx=1 dd=0 acc=0 err=0 ptx=1 prx=1 pacc=0`n", $false, "an after-positive that did not land cannot attribute the drop"),
  @("NDROP-ten", $ndrop, "NIC-DROP ok=10 en=1 dis=0 tx=1 dd=0 acc=0 err=0 ptx=1 prx=1 pacc=1`n", $false, "ok=10 fails"),
  @("NDROP-split", $ndrop, "NIC-DROP ok=1 en=1 dis=0`n tx=1 dd=0 acc=0 err=0 ptx=1 prx=1 pacc=1`n", $false, "newline-split fails"),
  @("NC-good", $ncost, "NIC-COST ok=1 model=service one=1000 polls1=2 shared=8000 pollsN=16 burst=8 per=1000 ratio=1000 cold=1000 steady=7000 sframes=7 coldratio=1000 colddom=0 free=1`n", $true, "per-frame service cost within 2x passes"),
  @("NC-ok0", $ncost, "NIC-COST ok=0 model=service one=1000 polls1=2 shared=8000 pollsN=16 burst=8 per=1000 ratio=1000 cold=1000 steady=7000 sframes=7 coldratio=1000 colddom=0 free=1`n", $false, "ok=0 fails fail-closed"),
  @("NC-one0", $ncost, "NIC-COST ok=1 model=service one=0 polls1=2 shared=8000 pollsN=16 burst=8 per=1000 ratio=0 cold=1000 steady=7000 sframes=7 coldratio=0 colddom=0 free=1`n", $false, "zero one-shot ticks fails"),
  @("NC-shared0", $ncost, "NIC-COST ok=1 model=service one=1000 polls1=2 shared=0 pollsN=0 burst=8 per=0 ratio=0 cold=1000 steady=7000 sframes=7 coldratio=0 colddom=0 free=1`n", $false, "zero shared ticks fails"),
  @("NC-burst0", $ncost, "NIC-COST ok=1 model=service one=1000 polls1=2 shared=8000 pollsN=16 burst=0 per=0 ratio=0 cold=1000 steady=7000 sframes=7 coldratio=0 colddom=0 free=1`n", $false, "zero burst frame count fails"),
  @("NC-per0", $ncost, "NIC-COST ok=1 model=service one=1000 polls1=2 shared=8000 pollsN=16 burst=8 per=0 ratio=0 cold=1000 steady=7000 sframes=7 coldratio=0 colddom=0 free=1`n", $false, "zero per-frame ticks fails"),
  @("NC-polls0", $ncost, "NIC-COST ok=1 model=service one=1000 polls1=0 shared=8000 pollsN=16 burst=8 per=1000 ratio=1000 cold=1000 steady=7000 sframes=7 coldratio=1000 colddom=0 free=1`n", $false, "zero one-shot polls fails"),
  @("NC-cold0", $ncost, "NIC-COST ok=1 model=service one=1000 polls1=2 shared=8000 pollsN=16 burst=8 per=1000 ratio=1000 cold=0 steady=7000 sframes=7 coldratio=0 colddom=0 free=1`n", $false, "missing cold slot-0 sample fails"),
  @("NC-steady0", $ncost, "NIC-COST ok=1 model=service one=1000 polls1=2 shared=8000 pollsN=16 burst=8 per=1000 ratio=1000 cold=1000 steady=0 sframes=7 coldratio=0 colddom=0 free=1`n", $false, "zero steady ticks fails"),
  @("NC-sframes0", $ncost, "NIC-COST ok=1 model=service one=1000 polls1=2 shared=8000 pollsN=16 burst=8 per=1000 ratio=1000 cold=1000 steady=7000 sframes=0 coldratio=0 colddom=0 free=1`n", $false, "zero steady frames (no warm sample) fails closed"),
  @("NC-colddom2", $ncost, "NIC-COST ok=1 model=service one=1000 polls1=2 shared=8000 pollsN=16 burst=8 per=1000 ratio=1000 cold=8000 steady=7000 sframes=7 coldratio=8000 colddom=2 free=1`n", $false, "non-boolean colddom fails"),
  @("NC-notfree", $ncost, "NIC-COST ok=1 model=service one=1000 polls1=2 shared=8000 pollsN=16 burst=8 per=1000 ratio=1000 cold=1000 steady=7000 sframes=7 coldratio=1000 colddom=0 free=0`n", $false, "unreleased frames fail"),
  @("NC-ten", $ncost, "NIC-COST ok=10 model=service one=1000 polls1=2 shared=8000 pollsN=16 burst=8 per=1000 ratio=1000 cold=1000 steady=7000 sframes=7 coldratio=1000 colddom=0 free=1`n", $false, "ok=10 fails"),
  @("NC-split", $ncost, "NIC-COST ok=1 model=service one=1000 polls1=2`n shared=8000 pollsN=16 burst=8 per=1000 ratio=1000 cold=1000 steady=7000 sframes=7 coldratio=1000 colddom=0 free=1`n", $false, "newline-split fails"),
  @("NIRQ-good", $nirq, "NIC-IRQ ok=1 raw=0x10b line=11 pin=1 vec=43 tx=8 rx=8 lost=0 comp=8 sp=0 polls=19716 free=1`n", $true, "live IRQ-driven burst witness passes"),
  @("NIRQ-ok0", $nirq, "NIC-IRQ ok=0 reason=irq-not-delivered`n", $false, "ok=0 fails fail-closed"),
  @("NIRQ-pin0", $nirq, "NIC-IRQ ok=1 raw=0x10b line=11 pin=0 vec=43 tx=8 rx=8 lost=0 comp=8 sp=0 polls=19716 free=1`n", $false, "unrouted pin=0 fails"),
  @("NIRQ-line0", $nirq, "NIC-IRQ ok=1 raw=0x10b line=0 pin=1 vec=43 tx=8 rx=8 lost=0 comp=8 sp=0 polls=19716 free=1`n", $false, "line 0 fails"),
  @("NIRQ-raw", $nirq, "NIC-IRQ ok=1 raw=0x10a line=10 pin=1 vec=43 tx=8 rx=8 lost=0 comp=8 sp=0 polls=19716 free=1`n", $false, "wrong raw/line route fails"),
  @("NIRQ-vec", $nirq, "NIC-IRQ ok=1 raw=0x10b line=11 pin=1 vec=42 tx=8 rx=8 lost=0 comp=8 sp=0 polls=19716 free=1`n", $false, "wrong PIC vector fails"),
  @("NIRQ-tx7", $nirq, "NIC-IRQ ok=1 raw=0x10b line=11 pin=1 vec=43 tx=7 rx=8 lost=0 comp=8 sp=0 polls=19716 free=1`n", $false, "missing TX completion fails"),
  @("NIRQ-rx7", $nirq, "NIC-IRQ ok=1 raw=0x10b line=11 pin=1 vec=43 tx=8 rx=7 lost=0 comp=8 sp=0 polls=19716 free=1`n", $false, "missing RX completion fails"),
  @("NIRQ-lost1", $nirq, "NIC-IRQ ok=1 raw=0x10b line=11 pin=1 vec=43 tx=8 rx=8 lost=1 comp=8 sp=0 polls=19716 free=1`n", $false, "a lost frame fails"),
  @("NIRQ-comp7", $nirq, "NIC-IRQ ok=1 raw=0x10b line=11 pin=1 vec=43 tx=8 rx=8 lost=0 comp=7 sp=0 polls=19716 free=1`n", $false, "fewer ISR completions than frames fails"),
  @("NIRQ-comp9", $nirq, "NIC-IRQ ok=1 raw=0x10b line=11 pin=1 vec=43 tx=8 rx=8 lost=0 comp=9 sp=0 polls=19716 free=1`n", $false, "inflated/stale completion count fails"),
  @("NIRQ-sp1", $nirq, "NIC-IRQ ok=1 raw=0x10b line=11 pin=1 vec=43 tx=8 rx=8 lost=0 comp=8 sp=1 polls=19716 free=1`n", $false, "nonzero spurious causes fail"),
  @("NIRQ-polls0", $nirq, "NIC-IRQ ok=1 raw=0x10b line=11 pin=1 vec=43 tx=8 rx=8 lost=0 comp=8 sp=0 polls=0 free=1`n", $false, "zero polls (never woke) fails"),
  @("NIRQ-notfree", $nirq, "NIC-IRQ ok=1 raw=0x10b line=11 pin=1 vec=43 tx=8 rx=8 lost=0 comp=8 sp=0 polls=19716 free=0`n", $false, "unreleased frames fail"),
  @("NIRQ-ten", $nirq, "NIC-IRQ ok=10 raw=0x10b line=11 pin=1 vec=43 tx=8 rx=8 lost=0 comp=8 sp=0 polls=19716 free=1`n", $false, "ok=10 fails"),
  @("NIRQ-split", $nirq, "NIC-IRQ ok=1 raw=0x10b line=11 pin=1 vec=43 tx=8 rx=8`n lost=0 comp=8 sp=0 polls=19716 free=1`n", $false, "newline-split fails"),
  @("NWIRE-good", $nwire, "NIC-WIRE ok=1 attempted=8 tx=8 rx=6 missing=36 errors=0 recovered=1 polls=4000000 ns=200000000 nspp=50 capns=800000000 free=1`n", $true, "live UDP-peer wire-loss witness passes"),
  @("NWIRE-ok0", $nwire, "NIC-WIRE ok=0 reason=rx-timeout`n", $false, "ok=0 fails fail-closed"),
  @("NWIRE-tsc0", $nwire, "NIC-WIRE ok=0 reason=tsc-uncalibrated`n", $false, "zero TSC calibration aborts fail-closed before any probe/RCTL write"),
  @("NWIRE-nopoll", $nwire, "NIC-WIRE ok=0 reason=no-poll-stats`n", $false, "zero poll/ns stats abort fail-closed (no 0/0 nspp)"),
  @("NWIRE-att7", $nwire, "NIC-WIRE ok=1 attempted=7 tx=8 rx=6 missing=36 errors=0 recovered=1 polls=4000000 ns=200000000 nspp=50 capns=800000000 free=1`n", $false, "short attempted count fails"),
  @("NWIRE-tx7", $nwire, "NIC-WIRE ok=1 attempted=8 tx=7 rx=6 missing=36 errors=0 recovered=1 polls=4000000 ns=200000000 nspp=50 capns=800000000 free=1`n", $false, "missing TX completion fails"),
  @("NWIRE-rx8", $nwire, "NIC-WIRE ok=1 attempted=8 tx=8 rx=8 missing=36 errors=0 recovered=1 polls=4000000 ns=200000000 nspp=50 capns=800000000 free=1`n", $false, "unexpected RX count fails"),
  @("NWIRE-miss0", $nwire, "NIC-WIRE ok=1 attempted=8 tx=8 rx=6 missing=0 errors=0 recovered=1 polls=4000000 ns=200000000 nspp=50 capns=800000000 free=1`n", $false, "an echo-all peer (missing=0) is not the injected-loss witness"),
  @("NWIRE-miss255", $nwire, "NIC-WIRE ok=1 attempted=8 tx=8 rx=0 missing=255 errors=0 recovered=0 polls=4000000 ns=200000000 nspp=50 capns=800000000 free=1`n", $false, "a silent peer is not the injected-loss witness"),
  @("NWIRE-rec0", $nwire, "NIC-WIRE ok=1 attempted=8 tx=8 rx=6 missing=36 errors=0 recovered=0 polls=4000000 ns=200000000 nspp=50 capns=800000000 free=1`n", $false, "no recovery after the drop fails"),
  @("NWIRE-err1", $nwire, "NIC-WIRE ok=1 attempted=8 tx=8 rx=6 missing=36 errors=1 recovered=1 polls=4000000 ns=200000000 nspp=50 capns=800000000 free=1`n", $false, "nonzero errors fails"),
  @("NWIRE-polls0", $nwire, "NIC-WIRE ok=1 attempted=8 tx=8 rx=6 missing=36 errors=0 recovered=1 polls=0 ns=200000000 nspp=50 capns=800000000 free=1`n", $false, "zero polls (no measured cost) fails"),
  @("NWIRE-ns0", $nwire, "NIC-WIRE ok=1 attempted=8 tx=8 rx=6 missing=36 errors=0 recovered=1 polls=4000000 ns=0 nspp=50 capns=800000000 free=1`n", $false, "zero ns fails"),
  @("NWIRE-nspp0", $nwire, "NIC-WIRE ok=1 attempted=8 tx=8 rx=6 missing=36 errors=0 recovered=1 polls=4000000 ns=200000000 nspp=0 capns=0 free=1`n", $false, "zero nspp (0/0 floor) fails"),
  @("NWIRE-capns0", $nwire, "NIC-WIRE ok=1 attempted=8 tx=8 rx=6 missing=36 errors=0 recovered=1 polls=4000000 ns=200000000 nspp=50 capns=0 free=1`n", $false, "zero implied 16M-poll ceiling fails"),
  @("NWIRE-nonspp", $nwire, "NIC-WIRE ok=1 attempted=8 tx=8 rx=6 missing=36 errors=0 recovered=1 polls=4000000 ns=200000000 capns=800000000 free=1`n", $false, "missing nspp fails"),
  @("NWIRE-notfree", $nwire, "NIC-WIRE ok=1 attempted=8 tx=8 rx=6 missing=36 errors=0 recovered=1 polls=4000000 ns=200000000 nspp=50 capns=800000000 free=0`n", $false, "unreleased frames fails"),
  @("NWIRE-ten", $nwire, "NIC-WIRE ok=10 attempted=8 tx=8 rx=6 missing=36 errors=0 recovered=1 polls=4000000 ns=200000000 nspp=50 capns=800000000 free=1`n", $false, "ok=10 fails"),
  @("NWIRE-split", $nwire, "NIC-WIRE ok=1 attempted=8 tx=8 rx=6 missing=36 errors=0 recovered=1`n polls=4000000 ns=200000000 nspp=50 capns=800000000 free=1`n", $false, "newline-split fails"),
  @("IO-good", $ni, "NVME-IO ok=1 qid=1 lba=0 nlb=1 magic=BASEOS-NVME-IO!`n", $true, "live I/O Read on qid 1 with seeded magic passes"),
  @("IO-ok0", $ni, "NVME-IO ok=0 qid=1 lba=0 nlb=1 magic=BASEOS-NVME-IO!`n", $false, "ok=0 fails fail-closed"),
  @("IO-qid0", $ni, "NVME-IO ok=1 qid=0 lba=0 nlb=1 magic=BASEOS-NVME-IO!`n", $false, "admin/invalid qid 0 fails"),
  @("IO-lba1", $ni, "NVME-IO ok=1 qid=1 lba=1 nlb=1 magic=BASEOS-NVME-IO!`n", $false, "wrong LBA fails"),
  @("IO-nlb2", $ni, "NVME-IO ok=1 qid=1 lba=0 nlb=2 magic=BASEOS-NVME-IO!`n", $false, "wrong block count fails"),
  @("IO-nomagic", $ni, "NVME-IO ok=1 qid=1 lba=0 nlb=1`n", $false, "missing seeded magic fails"),
  @("IO-wrongmagic", $ni, "NVME-IO ok=1 qid=1 lba=0 nlb=1 magic=BASEOS-NVME-IOX`n", $false, "wrong seeded magic fails"),
  @("IO-ten", $ni, "NVME-IO ok=10 qid=1 lba=0 nlb=1 magic=BASEOS-NVME-IO!`n", $false, "ok=10 fails"),
  @("IO-split", $ni, "NVME-IO ok=1 qid=1 lba=0`n nlb=1 magic=BASEOS-NVME-IO!`n", $false, "newline-split fails"),
  @("NW-good", $nw, "NVME-WRITE ok=1 qid=1 lba=1 nlb=1 magic=BASEOS-NVME-WR!`n", $true, "live Write round-trip on LBA 1 passes"),
  @("NW-ok0", $nw, "NVME-WRITE ok=0 qid=1 lba=1 nlb=1 magic=BASEOS-NVME-WR!`n", $false, "ok=0 fails fail-closed"),
  @("NW-lba0", $nw, "NVME-WRITE ok=1 qid=1 lba=0 nlb=1 magic=BASEOS-NVME-WR!`n", $false, "wrong LBA fails"),
  @("NW-nlb2", $nw, "NVME-WRITE ok=1 qid=1 lba=1 nlb=2 magic=BASEOS-NVME-WR!`n", $false, "wrong block count fails"),
  @("NW-nomagic", $nw, "NVME-WRITE ok=1 qid=1 lba=1 nlb=1`n", $false, "missing pattern magic fails"),
  @("NW-wrongmagic", $nw, "NVME-WRITE ok=1 qid=1 lba=1 nlb=1 magic=BASEOS-NVME-WRX`n", $false, "wrong pattern magic fails"),
  @("NW-ten", $nw, "NVME-WRITE ok=10 qid=1 lba=1 nlb=1 magic=BASEOS-NVME-WR!`n", $false, "ok=10 fails"),
  @("NW-split", $nw, "NVME-WRITE ok=1 qid=1 lba=1`n nlb=1 magic=BASEOS-NVME-WR!`n", $false, "newline-split fails"),
  @("NT-good", $nt, "NVME-THRU ok=1 n=32 bytes=16384 ticks=1234 rate=6`n", $true, "ok=1 n=32 bytes=16384 rate=6 passes"),
  @("NT-slow", $nt, "NVME-THRU ok=1 n=32 bytes=16384 ticks=20000000 rate=0 slow=1`n", $true, "full measured slow burst passes"),
  @("NT-slow-bytes0", $nt, "NVME-THRU ok=1 n=32 bytes=0 ticks=20000000 rate=0 slow=1`n", $false, "slow=1 cannot mask zero work (bytes=0 fails)"),
  @("NT-ok0", $nt, "NVME-THRU ok=0 n=0 bytes=0 ticks=0 rate=0`n", $false, "ok=0 fails fail-closed"),
  @("NT-ok0-iso", $nt, "NVME-THRU ok=0 n=32 bytes=16384 ticks=1234 rate=6`n", $false, "ok=0 with all-valid fields fails on ok alone"),
  @("NT-rate0", $nt, "NVME-THRU ok=1 n=32 bytes=16384 ticks=0 rate=0`n", $false, "zero-tick/zero-rate without slow fails"),
  @("NT-n31", $nt, "NVME-THRU ok=1 n=31 bytes=16384 ticks=1234 rate=6`n", $false, "short read count fails"),
  @("NT-bytes0", $nt, "NVME-THRU ok=1 n=32 bytes=0 ticks=1234 rate=6`n", $false, "wrong byte count fails"),
  @("NT-noticks", $nt, "NVME-THRU ok=1 n=32 bytes=16384 rate=6`n", $false, "missing ticks fails"),
  @("NT-ten", $nt, "NVME-THRU ok=10 n=32 bytes=16384 ticks=1234 rate=6`n", $false, "ok=10 fails"),
  @("NT-split", $nt, "NVME-THRU ok=1 n=32 bytes=16384`n ticks=1234 rate=6`n", $false, "newline-split fails"),
  @("NR-good", $nr, "NVME-RAND ok=1 n=16 bytes=8192 distinct=16 ticks=1234 rate=5 min=90 med=130 max=250`n", $true, "ok=1 random I/O shape passes"),
  @("NR-slow", $nr, "NVME-RAND ok=1 n=16 bytes=8192 distinct=16 ticks=20000000 rate=0 slow=1 min=90 med=130 max=250`n", $true, "full measured slow scatter (rate=0 slow=1) passes"),
  @("NR-slow-bytes0", $nr, "NVME-RAND ok=1 n=16 bytes=0 distinct=16 ticks=20000000 rate=0 slow=1 min=90 med=130 max=250`n", $false, "slow=1 cannot mask zero work (bytes=0 fails)"),
  @("NR-distinct1", $nr, "NVME-RAND ok=1 n=16 bytes=8192 distinct=1 ticks=1234 rate=5 min=90 med=130 max=250`n", $false, "aliased burst (distinct=1) fails"),
  @("NR-distinct15", $nr, "NVME-RAND ok=1 n=16 bytes=8192 distinct=15 ticks=1234 rate=5 min=90 med=130 max=250`n", $false, "one repeated LBA fails"),
  @("NR-nodistinct", $nr, "NVME-RAND ok=1 n=16 bytes=8192 ticks=1234 rate=5 min=90 med=130 max=250`n", $false, "missing distinct fails"),
  @("NR-ok0", $nr, "NVME-RAND ok=0 n=0 bytes=0 ticks=0 rate=0 min=0 med=0 max=0`n", $false, "ok=0 fails fail-closed"),
  @("NR-ok0-iso", $nr, "NVME-RAND ok=0 n=16 bytes=8192 distinct=16 ticks=1234 rate=5 min=90 med=130 max=250`n", $false, "ok=0 with all-valid fields (incl distinct=16) fails on ok alone"),
  @("NR-rate0", $nr, "NVME-RAND ok=1 n=16 bytes=8192 distinct=16 ticks=0 rate=0 min=90 med=130 max=250`n", $false, "zero-tick/zero-rate without slow fails"),
  @("NR-n15", $nr, "NVME-RAND ok=1 n=15 bytes=8192 distinct=16 ticks=1234 rate=5 min=90 med=130 max=250`n", $false, "short read count fails"),
  @("NR-bytes0", $nr, "NVME-RAND ok=1 n=16 bytes=0 distinct=16 ticks=1234 rate=5 min=90 med=130 max=250`n", $false, "wrong byte count fails"),
  @("NR-nomax", $nr, "NVME-RAND ok=1 n=16 bytes=8192 distinct=16 ticks=1234 rate=5 min=90 med=130`n", $false, "missing max fails"),
  @("NR-ten", $nr, "NVME-RAND ok=10 n=16 bytes=8192 distinct=16 ticks=1234 rate=5 min=90 med=130 max=250`n", $false, "ok=10 fails"),
  @("NR-split", $nr, "NVME-RAND ok=1 n=16 bytes=8192 distinct=16 ticks=1234`n rate=5 min=90 med=130 max=250`n", $false, "newline-split fails"),
  @("NF-good", $nf, "NVME-FREE ok=1 before=100 after=100 frames=7`n", $true, "ok=1 before/after/frames passes"),
  @("NF-ok0", $nf, "NVME-FREE ok=0 before=100 after=93 frames=7`n", $false, "leaked/refused free fails fail-closed"),
  @("NF-frames0", $nf, "NVME-FREE ok=1 before=100 after=100 frames=0`n", $false, "no freed frames fails"),
  @("NF-nobefore", $nf, "NVME-FREE ok=1 after=100 frames=7`n", $false, "missing before fails"),
  @("NF-noafter", $nf, "NVME-FREE ok=1 before=100 frames=7`n", $false, "missing after fails"),
  @("NF-ten", $nf, "NVME-FREE ok=10 before=100 after=100 frames=7`n", $false, "ok=10 fails"),
  @("NF-split", $nf, "NVME-FREE ok=1 before=100`n after=100 frames=7`n", $false, "newline-split fails"),
  @("BLV-good", $bllive, "BLOCK-LIVE ok=1 rd=25 wr=1 q=8`n", $true, "live-queue block proof passes"),
  @("BLV-ok0", $bllive, "BLOCK-LIVE ok=0 rd=0 wr=0 q=0`n", $false, "ok=0 fails fail-closed"),
  @("BLV-rd24", $bllive, "BLOCK-LIVE ok=1 rd=24 wr=1 q=8`n", $false, "short read count fails"),
  @("BLV-wr0", $bllive, "BLOCK-LIVE ok=1 rd=25 wr=0 q=8`n", $false, "zero write count fails"),
  @("BLV-q7", $bllive, "BLOCK-LIVE ok=1 rd=25 wr=1 q=7`n", $false, "short queue depth fails"),
  @("BLV-q80", $bllive, "BLOCK-LIVE ok=1 rd=25 wr=1 q=80`n", $false, "q=80 fails end-anchor"),
  @("BLV-ten", $bllive, "BLOCK-LIVE ok=10 rd=25 wr=1 q=8`n", $false, "ok=10 fails"),
  @("BLV-split", $bllive, "BLOCK-LIVE ok=1 rd=25 wr=1`n q=8`n", $false, "newline-split fails"),
  @("BLL-good", $bllat, "BLOCK-LIVE-LAT ok=1 n=16 min=120 med=140 max=200`n", $true, "live latency shape passes"),
  @("BLL-ok0", $bllat, "BLOCK-LIVE-LAT ok=0 n=0 min=0 med=0 max=0`n", $false, "ok=0 fails fail-closed"),
  @("BLL-n15", $bllat, "BLOCK-LIVE-LAT ok=1 n=15 min=120 med=140 max=200`n", $false, "short population fails"),
  @("BLL-n160", $bllat, "BLOCK-LIVE-LAT ok=1 n=160 min=120 med=140 max=200`n", $false, "n=160 fails suffix"),
  @("BLL-nomax", $bllat, "BLOCK-LIVE-LAT ok=1 n=16 min=120 med=140`n", $false, "missing max fails"),
  @("BLL-ten", $bllat, "BLOCK-LIVE-LAT ok=10 n=16 min=120 med=140 max=200`n", $false, "ok=10 fails"),
  @("BLL-split", $bllat, "BLOCK-LIVE-LAT ok=1 n=16 min=120 med=140`n max=200`n", $false, "newline-split fails"),
  @("P-good", $pr, "PROC ok=1 spawned=2 terminated=2 released=4 freed=5 roots=2`n", $true, "live lifecycle counts pass"),
  @("P-ok0", $pr, "PROC ok=0 spawned=0 terminated=0 released=0 freed=0 roots=0`n", $false, "ok=0 fails fail-closed"),
  @("P-spawn1", $pr, "PROC ok=1 spawned=1 terminated=2 released=4 freed=5 roots=2`n", $false, "short spawn count fails"),
  @("P-term1", $pr, "PROC ok=1 spawned=2 terminated=1 released=4 freed=5 roots=2`n", $false, "short terminate count fails"),
  @("P-rel3", $pr, "PROC ok=1 spawned=2 terminated=2 released=3 freed=5 roots=2`n", $false, "short release count fails"),
  @("P-freed4", $pr, "PROC ok=1 spawned=2 terminated=2 released=4 freed=4 roots=2`n", $false, "short freed-pages count fails"),
  @("P-roots1", $pr, "PROC ok=1 spawned=2 terminated=2 released=4 freed=5 roots=1`n", $false, "short address-space root count fails"),
  @("P-ten", $pr, "PROC ok=10 spawned=2 terminated=2 released=4 freed=5 roots=2`n", $false, "ok=10 fails"),
  @("P-norel", $pr, "PROC ok=1 spawned=2 terminated=2 freed=5 roots=2`n", $false, "missing released fails"),
  @("P-nofreed", $pr, "PROC ok=1 spawned=2 terminated=2 released=4 roots=2`n", $false, "missing freed fails"),
  @("P-noroots", $pr, "PROC ok=1 spawned=2 terminated=2 released=4 freed=5`n", $false, "missing roots fails"),
  @("P-split", $pr, "PROC ok=1 spawned=2`n terminated=2 released=4 freed=5 roots=2`n", $false, "newline-split fails"),
  @("I-good", $ip, "IPC ok=1 delivered=1 bytes=5 frames=2 full=1 self=1 unknown=1 term=3`n", $true, "live IPC counts pass"),
  @("I-ok0", $ip, "IPC ok=0 delivered=0 bytes=0 frames=0 full=0 self=0 unknown=0 term=0`n", $false, "ok=0 fails fail-closed"),
  @("I-deliv0", $ip, "IPC ok=1 delivered=0 bytes=5 frames=2 full=1 self=1 unknown=1 term=3`n", $false, "zero delivery count fails"),
  @("I-bytes4", $ip, "IPC ok=1 delivered=1 bytes=4 frames=2 full=1 self=1 unknown=1 term=3`n", $false, "short byte count fails"),
  @("I-frames1", $ip, "IPC ok=1 delivered=1 bytes=5 frames=1 full=1 self=1 unknown=1 term=3`n", $false, "short frame count fails"),
  @("I-full0", $ip, "IPC ok=1 delivered=1 bytes=5 frames=2 full=0 self=1 unknown=1 term=3`n", $false, "unobserved full refusal fails"),
  @("I-self0", $ip, "IPC ok=1 delivered=1 bytes=5 frames=2 full=1 self=0 unknown=1 term=3`n", $false, "unobserved self refusal fails"),
  @("I-unknown0", $ip, "IPC ok=1 delivered=1 bytes=5 frames=2 full=1 self=1 unknown=0 term=3`n", $false, "unobserved unknown refusal fails"),
  @("I-term2", $ip, "IPC ok=1 delivered=1 bytes=5 frames=2 full=1 self=1 unknown=1 term=2`n", $false, "short terminated refusal count fails"),
  @("I-ten", $ip, "IPC ok=10 delivered=1 bytes=5 frames=2 full=1 self=1 unknown=1 term=3`n", $false, "ok=10 fails"),
  @("I-nobytes", $ip, "IPC ok=1 delivered=1 frames=2 full=1 self=1 unknown=1 term=3`n", $false, "missing bytes fails"),
  @("I-split", $ip, "IPC ok=1 delivered=1`n bytes=5 frames=2 full=1 self=1 unknown=1 term=3`n", $false, "newline-split fails")
)

$failed = 0
foreach ($c in $cases) {
  $got = [regex]::IsMatch($c[2], $c[1])
  $ok = ($got -eq $c[3])
  if ($ok) {
    Write-Output ("GATE OK $($c[0]) $($c[4])")
  } else {
    Write-Output ("GATE TEST FAIL $($c[0]) $($c[4]): got=$got want=$($c[3]) pat=$($c[1])")
    $failed += 1
  }
}

if ($failed -gt 0) {
  Write-Output "GATE TEST FAIL ($failed cases)"
  exit 1
}
Write-Output "GATE TEST PASS ($($cases.Count)/$($cases.Count))"
exit 0
