# Pictures of the player's window, for checking the interface. The exe must be a copy in a folder of its own: its
# settings.json lies beside it and is replaced here. Example:
#   tools\ui-shot.ps1 -Exe target\ui-check\kimrashi.exe -Midi a.mid -Settings dark.json -Out target\ui-check\shots `
#     -Do 'shot:main','click:960:20','shot:settings','wheel:1000:400:-5','shot:scrolled'
# Steps (positions in the window's pixels): shot:name, click:x:y, double:x:y, move:x:y, drag:x1:y1:x2:y2, wheel:x:y:notches,
# key:virtual-key-code, text:letters, size:WxH, wait:seconds,
# file:path (for the file dialog a click has just opened)
param([Parameter(Mandatory)][string]$Exe, [string]$Midi = '', [string]$Settings = '', [Parameter(Mandatory)][string]$Out,
      [string]$Size = '1280x720', [double]$Wait = 3, [string[]]$Do = @('shot:main'))
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing, System.Windows.Forms
Add-Type @'
using System; using System.Runtime.InteropServices;
public static class Win {
  [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr dc, uint f);
  [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr h, out R r);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out R r);
  [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr h, ref P p);
  [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr a, int x, int y, int w, int t, uint f);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr FindWindowEx(IntPtr p, IntPtr after, string c, string t);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr SendMessage(IntPtr h, uint m, IntPtr w, string l);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint p);
  public static IntPtr Dialog(uint pid) {
    IntPtr h = IntPtr.Zero; uint p;
    while ((h = FindWindowEx(IntPtr.Zero, h, "#32770", null)) != IntPtr.Zero) { GetWindowThreadProcessId(h, out p); if (p == pid) return h; }
    return h;
  }
  public struct R { public int L, T, Rt, B; } public struct P { public int X, Y; }
}
'@
[void][Win]::SetProcessDPIAware()
$Exe = (Resolve-Path $Exe).Path; $dir = Split-Path $Exe
if ($dir -match '\\target\\release$') { throw "copy the exe somewhere else first: this replaces its settings.json" }
if ($Settings) { Copy-Item $Settings "$dir\settings.json" -Force }
New-Item -ItemType Directory -Force $Out | Out-Null; $Out = (Resolve-Path $Out).Path
$start = @{ FilePath = $Exe; WorkingDirectory = $dir; PassThru = $true; RedirectStandardError = "$dir\stderr.txt" }
if ($Midi) { $start.ArgumentList = '"' + (Resolve-Path $Midi).Path + '"' }
$p = Start-Process @start; $null = $p.Handle
try {
  # (its first windows are helpers of the window library)
  for ($i = 0; $i -lt 100 -and $p.MainWindowTitle -ne 'Kimrashi'; $i++) { Start-Sleep -Milliseconds 100; $p.Refresh() }
  $h = $p.MainWindowHandle
  $left = [Windows.Forms.Screen]::AllScreens | Where-Object { $_.Bounds.X -lt 0 } | Select-Object -First 1
  $at = if ($left) { $left.Bounds.Location } else { New-Object Drawing.Point 0, 0 }
  function Resize([string]$s) {
    $w, $t = $s -split 'x'; $a = New-Object Win+R; $c = New-Object Win+R
    [void][Win]::GetWindowRect($h, [ref]$a); [void][Win]::GetClientRect($h, [ref]$c)
    [void][Win]::SetWindowPos($h, [IntPtr]0, $at.X + 40, $at.Y + 40, [int]$w + ($a.Rt - $a.L - $c.Rt), [int]$t + ($a.B - $a.T - $c.B), 0x14)
    Start-Sleep -Milliseconds 500
  }
  function At([int]$x, [int]$y) { [IntPtr](($y -shl 16) -bor ($x -band 0xffff)) }
  function Post([uint32]$m, [int]$w, $l) { [void][Win]::PostMessage($h, $m, [IntPtr]$w, $l); Start-Sleep -Milliseconds 60 }
  # The real mouse is elsewhere, so Windows says "the mouse left" after every move: a button or wheel goes right behind
  # one. A move to where the last one went is ignored, so they take turns by a pixel.
  $odd = 0
  function Mouse([uint32]$m, [int]$w, [int]$x, [int]$y, $l, [int]$rest = 60) {
    $script:odd = 1 - $script:odd
    [void][Win]::PostMessage($h, 0x200, [IntPtr]($w -band 1), (At ($x + $script:odd) $y)); [void][Win]::PostMessage($h, $m, [IntPtr]$w, $l); Start-Sleep -Milliseconds $rest
  }
  Resize $Size; Start-Sleep -Milliseconds ([int]($Wait * 1000))
  foreach ($step in $Do) {
    $s = $step -split ':'
    switch ($s[0]) {
      'shot' {
        $c = New-Object Win+R; [void][Win]::GetClientRect($h, [ref]$c)
        $b = New-Object Drawing.Bitmap $c.Rt, $c.B; $g = [Drawing.Graphics]::FromImage($b); $dc = $g.GetHdc()
        [void][Win]::PrintWindow($h, $dc, 3); $g.ReleaseHdc($dc); $g.Dispose(); $b.Save("$Out\$($s[1]).png"); $b.Dispose()
        "$Out\$($s[1]).png $($c.Rt)x$($c.B)"
      }
      'move' { Post 0x200 0 (At $s[1] $s[2]); Start-Sleep -Milliseconds 700 }
      { $_ -in 'click', 'double' } {
        Post 0x200 0 (At $s[1] $s[2])
        foreach ($n in 1..$(if ($s[0] -eq 'double') { 2 } else { 1 })) {
          # (at once: while a button is down Windows also sends where the real mouse is, which looks like a drag)
          Mouse 0x201 1 $s[1] $s[2] (At $s[1] $s[2]) 0
          [void][Win]::PostMessage($h, 0x202, [IntPtr]0, (At $s[1] $s[2]))
          Start-Sleep -Milliseconds 60
        }
        Start-Sleep -Milliseconds 350
      }
      'drag' {
        Post 0x200 0 (At $s[1] $s[2]); Mouse 0x201 1 $s[1] $s[2] (At $s[1] $s[2])
        foreach ($i in 1..8) { Post 0x200 1 (At ($s[1] + ($s[3] - $s[1]) * $i / 8) ($s[2] + ($s[4] - $s[2]) * $i / 8)) }
        Mouse 0x202 0 $s[3] $s[4] (At $s[3] $s[4]); Start-Sleep -Milliseconds 300
      }
      'wheel' {
        Post 0x200 0 (At $s[1] $s[2]); $q = New-Object Win+P; $q.X = $s[1]; $q.Y = $s[2]; [void][Win]::ClientToScreen($h, [ref]$q)
        Mouse 0x20A ([int]$s[3] * 120 * 65536) $s[1] $s[2] (At $q.X $q.Y); Start-Sleep -Milliseconds 500
      }
      'key' { Post 0x100 $s[1] ([IntPtr]1); Post 0x101 $s[1] ([IntPtr]1); Start-Sleep -Milliseconds 250 }
      'text' { foreach ($c in $s[1].ToCharArray()) { Post 0x102 ([int]$c) ([IntPtr]1) }; Start-Sleep -Milliseconds 250 }
      'file' {
        for ($i = 0; $i -lt 50 -and ($d = [Win]::Dialog($p.Id)) -eq 0; $i++) { Start-Sleep -Milliseconds 100 }
        Start-Sleep -Milliseconds 700
        $e = $d; foreach ($c in 'ComboBoxEx32', 'ComboBox', 'Edit') { $e = [Win]::FindWindowEx($e, [IntPtr]0, $c, [NullString]::Value) }
        [void][Win]::SendMessage($e, 0xC, [IntPtr]0, (Resolve-Path $step.Substring(5)).Path)
        [void][Win]::PostMessage($d, 0x111, [IntPtr]1, [IntPtr]0); Start-Sleep -Milliseconds 700
      }
      'size' { Resize $s[1] }
      'wait' { Start-Sleep -Milliseconds ([int]([double]$s[1] * 1000)) }
      default { throw "unknown step $step" }
    }
  }
} finally {
  $null = $p.CloseMainWindow()
  if (-not $p.WaitForExit(4000)) { Stop-Process -Id $p.Id -Force }
}
