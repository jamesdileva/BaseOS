#Requires -Version 5.1
<#
.SYNOPSIS
  Minimal host L2 peer for the S16 #128 live NIC-WIRE probe.

  QEMU's e1000 is attached with a `-netdev socket,udp=127.0.0.1:<PeerPort>,
  localaddr=127.0.0.1:<LocalPort>` backend. QEMU sends each transmitted
  Ethernet frame as one UDP datagram to <PeerPort>; this script receives them
  on <PeerPort>, swaps the source/destination MACs, and sends every frame
  whose sequence byte (offset 14 + "BASEOS-NIC-WIRE!".Length = 30) is NOT in
  -DropMask back to <LocalPort> so QEMU injects it into the emulated e1000's
  receive path. Frames whose sequence bit is set in -DropMask are deliberately
  dropped, giving the guest probe a real external-wire packet-loss event (not
  PHY loopback).

  The script exits after -FrameCount frames or -TimeoutSec, and writes one
  `NIC-WIRE-PEER received=<n> echoed=<n> dropped=<n>` line to -LogPath (or
  stdout when no log path is given). It never fabricates a frame: every echo
  is a byte-for-byte copy of a frame the guest actually transmitted, with only
  the MAC pair swapped.
#>
param(
  [int]$PeerPort = 23000,
  [int]$LocalPort = 23001,
  [int]$DropMask = 36,
  [int]$FrameCount = 8,
  [int]$TimeoutSec = 30,
  [string]$LogPath = ""
)
$ErrorActionPreference = "Stop"

$magic = [System.Text.Encoding]::ASCII.GetBytes("BASEOS-NIC-WIRE!")
$seqOffset = 14 + $magic.Length
$udp = New-Object System.Net.Sockets.UdpClient($PeerPort)
try {
  $udp.Client.ReceiveTimeout = 500
  $remote = New-Object System.Net.IPEndPoint([System.Net.IPAddress]::Loopback, $LocalPort)
  $any = New-Object System.Net.IPEndPoint([System.Net.IPAddress]::Any, 0)
  $deadline = (Get-Date).AddSeconds($TimeoutSec)
  $received = 0
  $echoed = 0
  $dropped = 0
  $seqs = @()
  while (((Get-Date) -lt $deadline) -and ($received -lt $FrameCount)) {
    $data = $null
    try {
      $data = $udp.Receive([ref]$any)
    } catch [System.Net.Sockets.SocketException] {
      continue
    }
    if ($null -eq $data) { continue }
    $received += 1
    $seq = -1
    if ($data.Length -ge ($seqOffset + 1)) {
      $magicOk = $true
      for ($i = 0; $i -lt $magic.Length; $i++) {
        if ($data[14 + $i] -ne $magic[$i]) { $magicOk = $false; break }
      }
      if ($magicOk) { $seq = [int]$data[$seqOffset] }
    }
    $seqs += $seq
    if (($seq -ge 0) -and ($seq -lt 32) -and (((($DropMask -shr $seq) -band 1)) -ne 0)) {
      $dropped += 1
      if ($LogPath) { Add-Content -LiteralPath $LogPath -Value "RX seq=$seq action=drop" }
      continue
    }
    $echo = New-Object byte[] $data.Length
    [Array]::Copy($data, $echo, $data.Length)
    if ($echo.Length -ge 12) {
      for ($i = 0; $i -lt 6; $i++) {
        $tmp = $echo[$i]
        $echo[$i] = $echo[6 + $i]
        $echo[6 + $i] = $tmp
      }
    }
    [void]$udp.Send($echo, $echo.Length, $remote)
    $echoed += 1
    if ($LogPath) { Add-Content -LiteralPath $LogPath -Value "RX seq=$seq action=echo" }
  }
  Start-Sleep -Milliseconds 300
} finally {
  $udp.Close()
}
$line = "NIC-WIRE-PEER received=$received echoed=$echoed dropped=$dropped seqs=" + ($seqs -join ",")
if ($LogPath) {
  Add-Content -LiteralPath $LogPath -Value $line
} else {
  Write-Output $line
}
