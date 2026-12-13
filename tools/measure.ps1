param([string]$Exe, [string]$ExeArgs = "", [int]$Warmup = 8, [int]$Seconds = 60, [string]$Label = "run", [hashtable]$Env = @{})
# Starts $Exe, measures it, then closes it gracefully (WM_CLOSE) and reports.
# dwm via perf counter (no admin), GPU engines system-wide: hardware decode work is not in process CPU.
$cores = [Environment]::ProcessorCount
foreach ($k in $Env.Keys) { Set-Item "env:$k" $Env[$k] }
$p = if ($ExeArgs) { Start-Process -FilePath $Exe -ArgumentList $ExeArgs -PassThru } else { Start-Process -FilePath $Exe -PassThru }
foreach ($k in $Env.Keys) { Remove-Item "env:$k" }
Start-Sleep -Seconds $Warmup
$p.Refresh(); $c0 = $p.TotalProcessorTime; $t0 = Get-Date
$gpu = @(); $ws = @(); $pb = @(); $dw = @(); $missed = 0
$end = (Get-Date).AddSeconds($Seconds)
while ((Get-Date) -lt $end -and -not $p.HasExited) {
  # a counter read can fail transiently (GPU engines come and go); count it instead of hiding it
  try { $s = (Get-Counter '\GPU Engine(*)\Utilization Percentage' -ErrorAction Stop).CounterSamples } catch { $missed++; $s = @() }
  $gpu += [pscustomobject]@{
    d3d    = ($s | Where-Object InstanceName -like '*engtype_3D*'              | Measure-Object CookedValue -Sum).Sum
    decode = ($s | Where-Object InstanceName -like '*engtype_VideoDecode*'     | Measure-Object CookedValue -Sum).Sum
    vproc  = ($s | Where-Object InstanceName -like '*engtype_VideoProcessing*' | Measure-Object CookedValue -Sum).Sum
  }
  try { $dw += ((Get-Counter '\Process(dwm)\% Processor Time' -ErrorAction Stop).CounterSamples | Measure-Object CookedValue -Sum).Sum / $cores } catch { $missed++ }
  $p.Refresh(); if (-not $p.HasExited) { $ws += $p.WorkingSet64; $pb += $p.PrivateMemorySize64 }
  Start-Sleep -Seconds 3
}
$el = ((Get-Date) - $t0).TotalSeconds
$p.Refresh(); $cpu = if ($p.HasExited) { -1 } else { ($p.TotalProcessorTime - $c0).TotalSeconds / $el / $cores * 100 }
if (-not $p.HasExited) { & taskkill.exe /PID $p.Id | Out-Null; $null = $p.WaitForExit(5000) }
$closed = $p.HasExited
if (-not $closed) { Stop-Process -Id $p.Id -Force }
function avg($x) { if ($x.Count) { ($x | Measure-Object -Average).Average } else { 0 } }
[pscustomobject]@{
  label = $Label; seconds = [math]::Round($el)
  proc_cpu_pct = [math]::Round($cpu, 2); dwm_cpu_pct = [math]::Round((avg $dw), 2)
  ws_mb = [math]::Round((avg $ws) / 1MB, 1); private_mb = [math]::Round((avg $pb) / 1MB, 1)
  gpu3d_pct = [math]::Round((avg $gpu.d3d), 1); gpu_decode_pct = [math]::Round((avg $gpu.decode), 1)
  gpu_vproc_pct = [math]::Round((avg $gpu.vproc), 1); closed_gracefully = $closed; missed_samples = $missed
}
