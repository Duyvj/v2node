# Runs v2node (Go original or Rust port) against the mock panel for every case and
# stores the panel request log and the program's stdout/stderr per case.
#   powershell -File record-cases.ps1 -Binary ..\..\build_assets\v2node.exe -Out cases-go
#   powershell -File record-cases.ps1 -Binary <rust build> -Out cases-rust -Only F4
param(
  [Parameter(Mandatory)] [string]$Binary,
  [Parameter(Mandatory)] [string]$Out,
  [string[]]$Only
)
$ErrorActionPreference = 'Stop'
if ($Only) { $Only = @($Only | ForEach-Object { $_ -split ',' } | Where-Object { $_ }) }   # -File passes "A,B" as one string
$tools = $PSScriptRoot
$mock = Join-Path $tools 'mockpanel'
$client = Join-Path $tools 'xray-client.exe'
$Binary = (Resolve-Path $Binary).Path
$base = 'http://127.0.0.1:18080'

# Each case: scenario to start with, steps run in order after v2node starts.
# Step kinds: @('sleep', s) | @('post', '/_mock/...') | @('client') | @('curl', url)
$cases = [ordered]@{
  'F1-start-config-500' = @{ scenario = 'basic'; pre = @('/_mock/fail?path=/api/v2/server/config&status=500'); steps = @(,@('sleep', 4)) }
  'F2-start-no-users'   = @{ scenario = 'empty-users'; steps = @(,@('sleep', 4)) }
  'F3-users-json'       = @{ scenario = 'users-json'; steps = @(@('sleep', 7), @('post', '/_mock/scenario?name=users-changed'), @('sleep', 6)) }
  'F4-user-timeout'     = @{ scenario = 'basic'; steps = @(@('sleep', 3), @('post', '/_mock/fail?path=/api/v1/server/UniProxy/user&status=200&delay_ms=7000&count=2'), @('sleep', 22)) }
  'F5-alivelist-500'    = @{ scenario = 'basic'; steps = @(@('sleep', 3), @('post', '/_mock/fail?path=/api/v1/server/UniProxy/alivelist&status=500&count=1'), @('sleep', 5)) }
  'F6-push-500'         = @{ scenario = 'basic'; steps = @(@('client'), @('curl', 'https://www.example.com/'), @('post', '/_mock/fail?path=/api/v1/server/UniProxy/push&status=500'), @('sleep', 8)) }
  'F7-node-changed'     = @{ scenario = 'basic'; steps = @(@('sleep', 3), @('post', '/_mock/scenario?name=node-changed'), @('sleep', 9)) }
  'F8-config-500-tick'  = @{ scenario = 'basic'; steps = @(@('sleep', 3), @('post', '/_mock/fail?path=/api/v2/server/config&status=500&count=1'), @('sleep', 5)) }
}

$cfg = @'
{
  "Log": { "Level": "debug", "Output": "", "Access": "none" },
  "Nodes": [ { "ApiHost": "http://127.0.0.1:18080", "NodeID": 50, "ApiKey": "test-token-123", "Timeout": 5 } ]
}
'@

New-Item -ItemType Directory -Force $Out | Out-Null
$Out = (Resolve-Path $Out).Path
foreach ($name in $cases.Keys) {
  if ($Only -and -not ($Only | Where-Object { $name.StartsWith($_) })) { continue }
  $c = $cases[$name]
  $d = Join-Path $Out $name
  if (Test-Path $d) { Remove-Item -Recurse -Force $d }
  New-Item -ItemType Directory $d | Out-Null
  [IO.File]::WriteAllText((Join-Path $d 'config.json'), $cfg)
  $procs = @()
  $mp = Start-Process (Join-Path $mock 'mockpanel.exe') -ArgumentList "-fixtures `"$mock\fixtures`" -scenario $($c.scenario) -log `"$d\requests.jsonl`"" -PassThru -WindowStyle Hidden -RedirectStandardError "$d\mock.err"
  $procs += $mp
  Start-Sleep -Milliseconds 800
  foreach ($p in @($c.pre)) { if ($p) { Invoke-RestMethod -Method Post "$base$p" | Out-Null } }
  $vp = Start-Process $Binary -ArgumentList "server -c `"$d\config.json`" -w=false" -WorkingDirectory $d -PassThru -WindowStyle Hidden -RedirectStandardOutput "$d\stdout.txt" -RedirectStandardError "$d\stderr.txt"
  $null = $vp.Handle   # keep the handle so ExitCode is available after exit
  $procs += $vp
  Start-Sleep 2
  foreach ($s in $c.steps) {
    switch ($s[0]) {
      'sleep'  { Start-Sleep $s[1] }
      'post'   { Invoke-RestMethod -Method Post "$base$($s[1])" | Out-Null }
      'client' { $procs += Start-Process $client -ArgumentList "run -c `"$mock\run2\client.json`"" -PassThru -WindowStyle Hidden -RedirectStandardOutput "$d\client.out" -RedirectStandardError "$d\client.err"; Start-Sleep 2 }
      'curl'   { curl.exe -s -o NUL --max-time 10 --socks5-hostname 127.0.0.1:21080 $s[1] | Out-Null }
    }
  }
  $exited = $vp.HasExited
  $code = if ($exited) { $vp.ExitCode } else { 'running' }
  foreach ($p in $procs) { if (-not $p.HasExited) { Stop-Process -Id $p.Id -Force } }
  [IO.File]::WriteAllText((Join-Path $d 'exit.txt'), "$code")
  Write-Output "$name : v2node $code"
}
