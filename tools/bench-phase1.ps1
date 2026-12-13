param([int]$Seconds = 45, [string]$Out = "$PSScriptRoot\..\measurements\phase1-raw.json")
# Runs every phase-1 scenario against the release build and writes the raw numbers.
# Keeps the user's config.toml: backed up before, restored after.
$exe = Resolve-Path "$PSScriptRoot\..\target\release\nj-wallpaper.exe"
$cfg = "$env:APPDATA\NJ-Wallpaper\config.toml"
$bak = "$cfg.bench-backup"; Copy-Item $cfg $bak -Force
$lib = "$env:USERPROFILE\Pictures\NJ-Wallpaper"
Add-Type -AssemblyName System.Windows.Forms
$mon = [System.Windows.Forms.Screen]::PrimaryScreen.DeviceName
function Write-Cfg($file, $quality, $paused, $covered) {
@"
quality = "$quality"
paused = $paused
library = '$lib'
[auto_pause]
fullscreen = $covered
covered = $covered
battery = false
[screens.'$mon']
file = '$lib\$file'
fit = "Fill"
"@ | Set-Content $cfg -Encoding utf8NoBOM
}
$runs = @(
  @{ l = "idle (app not running)"; f = $null },
  @{ l = "still";                 f = "Meadow.jpg";  q = "Balanced"; p = "false"; c = "false" },
  @{ l = "video Low";             f = "Fractal.mp4"; q = "Low";      p = "false"; c = "false" },
  @{ l = "video Balanced";        f = "Fractal.mp4"; q = "Balanced"; p = "false"; c = "false" },
  @{ l = "video High";            f = "Fractal.mp4"; q = "High";     p = "false"; c = "false" },
  @{ l = "video paused (tray)";   f = "Fractal.mp4"; q = "Balanced"; p = "true";  c = "false" },
  @{ l = "video auto-paused (maximised window in front)"; f = "Fractal.mp4"; q = "Balanced"; p = "false"; c = "true" },
  @{ l = "video Low, WARP (no GPU)"; f = "Fractal.mp4"; q = "Low";   p = "false"; c = "false"; warp = $true }
)
$res = @()
try {
  foreach ($r in $runs) {
    if (-not $r.f) {
      $res += & "$PSScriptRoot\measure.ps1" -Exe "powershell.exe" -ExeArgs "-NoProfile -Command Start-Sleep $($Seconds + 10)" -Label $r.l -Seconds $Seconds
      continue
    }
    Write-Cfg $r.f $r.q $r.p $r.c
    $envs = if ($r.warp) { @{ NJW_FORCE_WARP = "1" } } else { @{} }
    $res += & "$PSScriptRoot\measure.ps1" -Exe $exe -Label $r.l -Seconds $Seconds -Env $envs
  }
} finally {
  Copy-Item $bak $cfg -Force; Remove-Item $bak
}
$res | ConvertTo-Json | Set-Content $Out -Encoding utf8NoBOM
$res | Format-Table label, proc_cpu_pct, dwm_cpu_pct, ws_mb, private_mb, gpu3d_pct, gpu_decode_pct, gpu_vproc_pct, closed_gracefully -AutoSize | Out-String -Width 220
