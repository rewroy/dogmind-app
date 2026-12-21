# Where the conversation is after the window, or the session, was out of sight while an answer came. The view stays at the words the person had scrolled up to, or at the end where it followed
# the answer: minimized and back, hidden and back, the window made wider, another session opened and this one again. The answer is even_flow.py's numbered lines, not a model's: what is looked
# at is the place of the view, and how fast the words come is part of it. TERM_UI_EXE: the app to run (the debug build beside this file where not given). -Ways: only these.
param([string[]]$Ways = @('minimized', 'hidden', 'wider', 'another session'))
. "$PSScriptRoot\lib.ps1"
$ErrorActionPreference = 'Stop'
$env:DOGMIND_TEST_TERMINAL = '1'
$exe = if ($env:TERM_UI_EXE) { $env:TERM_UI_EXE } else { Join-Path $PSScriptRoot '..\..\target\debug\dogmind-app.exe' }
if (-not ('Bar' -as [type])) {
Add-Type @"
using System; using System.Runtime.InteropServices;
public static class Bar {
  [StructLayout(LayoutKind.Sequential)] public struct SI { public uint cb, mask; public int min, max; public uint page; public int pos, track; }
  [DllImport("user32.dll")] static extern bool GetScrollInfo(IntPtr h, int b, ref SI s);
  public static SI Of(IntPtr h) { var s = new SI(); s.cb = (uint)Marshal.SizeOf(typeof(SI)); s.mask = 23; GetScrollInfo(h, 1, ref s); return s; }
}
"@
}
$results = @()
function Check([string]$Name, [bool]$Ok, $Detail = '') { $script:results += [pscustomobject]@{ Name = $Name; Ok = $Ok }; Write-Host ("{0,-6} {1} {2}" -f $(if ($Ok) { 'ok' } else { 'FAIL' }), $Name, $Detail) }
# The view: its place, how many pages are below it, and the character its first line begins with, which is the same words' at any width.
function Look($t) {
  $b = [Bar]::Of($t); $r = New-Object UI+RECT; [void][UI]::GetClientRect($t, [ref]$r)
  $line = [UI]::SendMessageW($t, 0xCE, [IntPtr]0, [IntPtr]0)
  [pscustomobject]@{ Pos = $b.pos; Below = if ($b.page) { [math]::Round(($b.max - $b.page - $b.pos) / $b.page, 1) } else { -1 }; First = [int][UI]::SendMessageW($t, 0xBB, $line, [IntPtr]0); Size = "$($r.R)x$($r.B)" }
}
# (a notch of the wheel is a message to the transcript: the pointer is not used)
function Scroll-Up($t) { 1..5 | % { [void][UI]::PostMessageW($t, 0x020A, [IntPtr](120 -shl 16), [IntPtr]0); Start-Sleep -Milliseconds 80 }; Start-Sleep -Milliseconds 600 }
$port = 18900 + (Get-Random -Maximum 400)
$start = New-Object Diagnostics.ProcessStartInfo 'python', "-I `"$PSScriptRoot\even_flow.py`" $port"; $start.CreateNoWindow = $true; $start.UseShellExecute = $false
$server = [Diagnostics.Process]::Start($start)
try {
  foreach ($way in $Ways) {
    foreach ($up in $true, $false) {
      $name = "$way, $(if ($up) { 'scrolled up' } else { 'at the end' })"
      $data = New-Data ("away-" + ($name -replace '\W+', '-')) -Display en -Port $port
      $a = Start-App -Exe $exe -Data $data -Width 1300 -Height 900 -Env @{ DOGMIND_TEST_TERMINAL = '1' }
      try {
        # (the frame of the tool window the driver made of it, made now and not as it is first restored, which would change its size then)
        [void][UI]::SetWindowPos($a.Window, [IntPtr]::Zero, 0, 0, 0, 0, 0x37); Start-Sleep -Milliseconds 1500
        $t = (Rich $a)[0]
        # (made wider once the answer has ended: how tall the whole is has not settled then, which is what a view kept as a share of it went wrong by)
        Say $a $(if ($way -eq 'wider') { 'lines=90 ms=20' } else { 'lines=400 ms=20' }); Start-Sleep -Seconds 4
        if ($up) { Scroll-Up $t }
        $before = Look $t
        switch ($way) {
          'minimized' { [void][UI]::ShowWindow($a.Window, 7) }
          'hidden' { [void][UI]::ShowWindow($a.Window, 0) }
          'another session' { Press $a '*New session' }
        }
        Start-Sleep -Seconds 3; $away = Look $t
        if ($way -in 'minimized', 'hidden') { Check "${name}: the conversation keeps its room meanwhile" ($away.Size -eq $before.Size) "$($before.Size) -> $($away.Size)" }
        switch ($way) {
          'minimized' { [void][UI]::ShowWindow($a.Window, 4) }
          'hidden' { [void][UI]::ShowWindow($a.Window, 8) }
          'wider' { [void][UI]::SetWindowPos($a.Window, [IntPtr]::Zero, 0, 0, 1800, 1000, 0x16) }
          'another session' {
            # (the last row of the list is the session; the one above it is its folder)
            $side = Kids $a | ? { [UI]::Cls($_) -eq 'ListBox' -and [UI]::IsWindowVisible($_) } | Select-Object -First 1
            $rows = [int][UI]::SendMessageW($side, 0x18B, [IntPtr]0, [IntPtr]0); $y = 12
            for ($row = 0; $row -lt $rows - 1; $row++) { $y += [int][UI]::SendMessageW($side, 0x1A1, [IntPtr]$row, [IntPtr]0) }
            $at = [IntPtr](($y -shl 16) -bor 60); [void][UI]::PostMessageW($side, 0x201, [IntPtr]1, $at); [void][UI]::PostMessageW($side, 0x202, [IntPtr]0, $at)
          }
        }
        # (soon, for a view that runs to its place from elsewhere; and once a change of width has been written again)
        Start-Sleep -Milliseconds 130; $soon = Look $t; Start-Sleep -Milliseconds 900; $after = Look $t
        if ($up -and $way -ne 'another session') {
          # (at another width the words begin their line elsewhere, by less than a line of it)
          Check "${name}: the same words are at the top" ([math]::Abs($after.First - $before.First) -lt 160) "character $($before.First) -> $($after.First)"
        } else {
          Check "${name}: the end is in view at once" ($soon.Pos -gt 0 -and $soon.Below -lt 2) "$($soon.Below) pages below, then $($after.Below)"
        }
        Shot $a ("away-" + ($name -replace '\W+', '-')) | Out-Null
      } finally { Stop-App $a; [void]$a.Process.WaitForExit(10000) }
    }
  }
} finally { if (-not $server.HasExited) { $server.Kill() } }
$failed = @($results | ? { -not $_.Ok }).Count
Write-Host "away: $($results.Count - $failed) ok, $failed failed"
if ($failed) { exit 1 }
