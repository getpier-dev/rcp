# Installs RCP from a package on Windows and uses it the way people do: the installer, setup, hooks
# in each shell, checkpoint and restore, Pier sync, an update, removal, and another user's try.
#
#   scripts\test-windows.ps1 dist\rcp-x86_64-pc-windows-msvc.zip
#
# For a CI machine only: it changes this user's PATH, login programs and agent settings, and
# adds a second Windows user.
param([Parameter(Mandatory)][string]$Zip)
$ErrorActionPreference = 'Stop'
if (-not $env:GITHUB_ACTIONS) { throw 'this test changes the user account it runs in; it is for GitHub Actions' }

$root = Split-Path $PSScriptRoot
# With a space, like many user names, and on the drive where people's profiles are.
$work = Join-Path $env:SystemDrive 'rcp test'
$dir = Join-Path $work 'bin'
$rcp = Join-Path $dir 'rcp.exe'
$port = 8791
$site = Join-Path $work 'site'
$log = Join-Path $work 'pier.log'
$release = Join-Path $site 'latest\download'
New-Item -ItemType Directory -Force $release | Out-Null

function Step($m) { Write-Host "`n== $m" -ForegroundColor Cyan }
function Check($ok, $m) { if (-not $ok) { throw "FAILED: $m" }; Write-Host "ok: $m" }
function Has($text, $part, $m) { if (-not "$text".Contains($part)) { Write-Host $text }; Check ("$text".Contains($part)) $m }
# Runs a program with exact bytes on stdin and gives back what it wrote, as UTF-8.
function Run($exe, $arguments, $stdin = '', $envs = @{}) {
  $i = New-Object Diagnostics.ProcessStartInfo $exe, $arguments
  $i.UseShellExecute = $false; $i.RedirectStandardInput = $true; $i.RedirectStandardOutput = $true; $i.RedirectStandardError = $true
  $i.StandardOutputEncoding = [Text.Encoding]::UTF8
  $i.WorkingDirectory = $script:repo
  foreach ($k in $envs.Keys) { $i.EnvironmentVariables[$k] = $envs[$k] }
  $p = [Diagnostics.Process]::Start($i)
  $err = $p.StandardError.ReadToEndAsync()
  $bytes = (New-Object Text.UTF8Encoding $false).GetBytes($stdin)
  $p.StandardInput.BaseStream.Write($bytes, 0, $bytes.Length); $p.StandardInput.Close()
  $out = $p.StandardOutput.ReadToEnd()
  if (-not $p.WaitForExit(30000)) { throw "$exe did not end" }
  if ($p.ExitCode -ne 0) { Write-Host "$exe $arguments ended with $($p.ExitCode): $($err.Result)" }
  $out + $err.Result
}
function Rcpd { @(Get-CimInstance Win32_Process -Filter "Name='rcpd.exe'" | Where-Object { $_.CommandLine -like '*.rcp*' }) }
function Install { & ([scriptblock]::Create((Get-Content -Raw "$root\scripts\install.ps1"))) @args }

$repo = Join-Path $work 'repo'
New-Item -ItemType Directory -Force $repo | Out-Null
$bash = 'C:\Program Files\Git\bin\bash.exe'
$pier = Start-Process python -ArgumentList "`"$root\scripts\fake-pier.py`" $port `"$site`" `"$log`"" -PassThru -WindowStyle Hidden
$env:RCP_RELEASES = "http://127.0.0.1:$port"
$env:RCP_INSTALL_DIR = $dir
try {
  Step 'a download that does not match is refused'
  $name = 'rcp-x86_64-pc-windows-msvc.zip'
  Copy-Item $Zip "$release\$name"
  ('0' * 64) + "  $name" | Set-Content -Encoding ascii "$release\SHA256SUMS"
  for ($i = 0; $i -lt 50; $i++) { try { Invoke-WebRequest -UseBasicParsing "$env:RCP_RELEASES/api/v1/me" | Out-Null; break } catch { Start-Sleep -Milliseconds 200 } }
  $refused = ''
  try { Install } catch { $refused = "$_" }
  Has $refused 'checksum' 'the installer says so'
  Check (-not (Test-Path $rcp)) 'nothing was installed'

  Step 'install and set up'
  (Get-FileHash $Zip).Hash.ToLower() + "  $name" | Set-Content -Encoding ascii "$release\SHA256SUMS"
  $mine = '{"model": "x", "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "mine"}]}]}}'
  $claude = Join-Path $env:USERPROFILE '.claude\settings.json'
  New-Item -ItemType Directory -Force (Split-Path $claude) | Out-Null
  [IO.File]::WriteAllText($claude, $mine)
  $pathBefore = [Environment]::GetEnvironmentVariable('Path', 'User')
  Install   # nothing named, so it also changes PATH
  Install codex cursor antigravity opencode
  $plugin = Join-Path $env:USERPROFILE '.config\opencode\plugins\rcp.js'
  Check (Test-Path $plugin) "OpenCode's plugin is there"
  Check (@(Rcpd).Count -eq 1) 'one rcpd runs'
  Check ("$([Environment]::GetEnvironmentVariable('Path', 'User'))".Split(';') -contains $dir) 'the folder is on PATH'
  $run = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
  Has (Get-ItemProperty $run).RCP 'rcpw.exe"' 'it starts at login'
  $acl = (Get-Acl "$env:USERPROFILE\.rcp\rcp.db").Access | ForEach-Object { $_.IdentityReference.Value }
  Check (@($acl | Where-Object { $_ -notmatch "\\$env:USERNAME$|SYSTEM$|Administrators$" }).Count -eq 0) "only this user, SYSTEM and administrators can open the database: $acl"

  Step 'hooks in each shell'
  Has (& $rcp project bind $repo | Out-String) 'prj_' 'bound'
  $rule = 'Keep track of failed approaches'
  & $rcp remember --path $repo $rule | Out-Null
  $settings = Get-Content -Raw $claude | ConvertFrom-Json
  Check ($settings.hooks.Stop.Count -eq 2 -and $settings.model -eq 'x') "the user's own settings stay"
  $hook = $settings.hooks.SessionStart[0].hooks[0].command
  Write-Host "Claude Code: $hook"
  function Start-Json($id) { @{ hook_event_name = 'SessionStart'; session_id = $id; cwd = $repo; source = 'startup' } | ConvertTo-Json -Compress }
  $inBash = Run $bash "-c `"$hook`"" (Start-Json 'c1')
  Has $inBash $rule 'Claude Code in Git Bash restores the rule'
  Has (Run 'powershell' "-NoProfile -Command `"$hook`"" (Start-Json 'c2')) $rule 'Claude Code in PowerShell restores the rule'
  $codex = (Get-Content -Raw "$env:USERPROFILE\.codex\hooks.json" | ConvertFrom-Json).hooks.SessionStart[0].hooks[0].commandWindows
  Write-Host "Codex: $codex"
  $inPs = Run 'powershell' "-NoProfile -Command `"$codex`"" (Start-Json 'x1')
  Has $inPs $rule 'Codex in PowerShell restores the rule'
  Has (Run 'cmd.exe' "/C `"$codex`"" (Start-Json 'x2')) $rule 'Codex in cmd restores the rule'
  $cursor = (Get-Content -Raw "$env:USERPROFILE\.cursor\hooks.json" | ConvertFrom-Json).hooks.beforeSubmitPrompt[0].command
  # A chat gets its memory once, with the first prompt.
  function Prompt-Json($id) { @{ hook_event_name = 'beforeSubmitPrompt'; conversation_id = $id; cursor_version = '3.36.17'; workspace_roots = @($repo); prompt = 'hi' } | ConvertTo-Json -Compress }
  Has (Run 'cmd.exe' "/C `"$cursor`"" (Prompt-Json 'u1')) $rule 'Cursor in cmd restores the rule'
  Has (Run 'powershell' "-NoProfile -Command `"$cursor`"" (Prompt-Json 'u2')) $rule 'Cursor in PowerShell restores the rule'

  Step 'checkpoint and restore, with the command the packet names'
  function Bridge($hookOut) {
    $text = ($hookOut | ConvertFrom-Json).hookSpecificOutput.additionalContext
    if ($text -notmatch '`(\S+ checkpoint --session \S+)') { throw "no checkpoint command in: $text" }
    $Matches[1]
  }
  $save = Bridge $inBash
  Write-Host $save
  Has (Run $bash "-c `"$save --goal 'caf$([char]0xE9) from bash'`"") 'saved locally' 'saved from Git Bash'
  Has (Run $bash "-c `"$hook`"" (Start-Json 'c3')) "caf$([char]0xE9) from bash" 'the next session gets it, accents intact'
  $save = Bridge $inPs
  Has (Run 'powershell' "-NoProfile -Command `"$save --goal 'from powershell'`"") 'saved locally' 'saved from PowerShell'
  Has (Run $bash "-c `"$hook`"" (Start-Json 'c4')) 'from powershell' 'Claude Code gets what Codex saved'

  Step 'Pier sync'
  Has ('pier_test' | & $rcp pier login --url $env:RCP_RELEASES | Out-String) 'Signed in' 'signed in'
  & $rcp pier link demo --path $repo | Out-Null
  & $rcp project sync on --path $repo | Out-Null
  Has (Run $bash "-c `"$(Bridge $inBash) --goal 'to pier'`"") 'Pier: confirmed' 'Pier confirmed the checkpoint'
  Has (Get-Content -Raw -Encoding UTF8 $log) 'to pier' 'and received it'
  Has (Run $bash "-c `"$hook`"" (Start-Json 'c5')) 'from-pier-' "Pier's shared state is in the packet"
  Has (& $rcp sync status --path $repo | Out-String) '"pending": 0' 'nothing is pending'

  Step 'rcpd comes back after a crash'
  $before = @(Rcpd)[0].ProcessId
  Stop-Process -Id $before -Force
  for ($i = 0; $i -lt 100 -and -not (@(Rcpd).Count -eq 1 -and @(Rcpd)[0].ProcessId -ne $before); $i++) { Start-Sleep -Milliseconds 200 }
  Start-Sleep -Milliseconds 500
  Has (& $rcp list --path $repo | Out-String) $rule 'a new rcpd has the rule'

  Step 'update while it runs'
  $before = @(Rcpd)[0].ProcessId
  Install service
  Check (@(Rcpd).Count -eq 1 -and @(Rcpd)[0].ProcessId -ne $before) 'the new rcpd replaced the old one'
  Check (@(Get-ChildItem $dir -Filter '*.old-*').Count -eq 0) 'no old programs are left'
  Has (& $rcp list --path $repo | Out-String) $rule 'the record is still there'

  Step 'another user cannot connect'
  # Both the data and the programs sit where every user can go.
  $shared = 'C:\rcp-shared'
  New-Item -ItemType Directory -Force "$shared\home" | Out-Null
  Copy-Item "$dir\rcp-probe.exe" $shared
  $other = Start-Process "$dir\rcpd.exe" -ArgumentList "--home $shared\home" -PassThru -WindowStyle Hidden
  for ($i = 0; $i -lt 50 -and -not (Test-Path "$shared\home\user.token"); $i++) { Start-Sleep -Milliseconds 100 }
  Start-Sleep -Milliseconds 500
  "@set RCP_HOME=$shared\home`r`n@$shared\rcp-probe.exe call rcp/discover" | Set-Content -Encoding ascii "$shared\try.cmd"
  Has (& "$shared\try.cmd" | Out-String) '"version"' 'this user can'
  $pw = 'Aa1!' + [Guid]::NewGuid().ToString('N')
  $secure = ConvertTo-SecureString $pw -AsPlainText -Force
  New-LocalUser rcpother -Password $secure | Out-Null
  Add-LocalGroupMember -SID 'S-1-5-32-545' -Member rcpother -ErrorAction SilentlyContinue
  $cred = New-Object Management.Automation.PSCredential 'rcpother', $secure
  function As-Other {
    New-Item -ItemType Directory -Force 'C:\rcp-out' | Out-Null
    $o = 'C:\rcp-out\' + [Guid]::NewGuid().ToString('N')
    $p = Start-Process cmd.exe -ArgumentList "/C $shared\try.cmd" -Credential $cred -WorkingDirectory $shared -WindowStyle Hidden -PassThru -Wait -RedirectStandardOutput "$o.out" -RedirectStandardError "$o.err"
    (Get-Content -Raw "$o.out") + (Get-Content -Raw "$o.err")
  }
  $try = As-Other
  Write-Host $try
  Check ($try -match 'connect' -and $try -match 'os error (5|10013)\)' -and $try -notmatch '"version"') 'the other user is refused'
  # The same try with the folder opened up, to know that it was the access list that refused.
  icacls "$shared\home" /grant 'rcpother:(OI)(CI)F' /T | Out-Null
  Has (As-Other) '"version"' 'and gets in only when the access list allows it'
  Stop-Process -Id $other.Id -Force

  Step 'remove'
  & $rcp setup remove
  Check (@(Rcpd).Count -eq 0) 'rcpd stopped'
  Check (-not (Get-ItemProperty $run).RCP) 'it no longer starts at login'
  Check ("$([Environment]::GetEnvironmentVariable('Path', 'User'))" -eq "$pathBefore") 'PATH is as before'
  $left = Get-Content -Raw $claude | ConvertFrom-Json
  Check ($left.hooks.Stop.Count -eq 1 -and -not $left.hooks.SessionStart -and $left.model -eq 'x') "only the user's own settings are left"
  foreach ($f in '.claude\settings.json', '.codex\hooks.json', '.cursor\hooks.json', '.gemini\config\hooks.json') {
    $text = Get-Content -Raw "$env:USERPROFILE\$f"
    if ($text -match 'rcp') { Write-Host $text }
    Check ($text -notmatch 'rcp') "nothing of RCP is left in $f"
  }
  Check (-not (Test-Path $plugin)) "OpenCode's plugin is gone"
  Write-Host "`nAll passed." -ForegroundColor Green
} catch {
  Write-Host "$_" -ForegroundColor Red
  Get-Content "$env:USERPROFILE\.rcp\rcpd.log", "$env:USERPROFILE\.rcp\rcpw-error.log" -Tail 30 -ErrorAction SilentlyContinue
  throw
} finally {
  Stop-Process -Id $pier.Id -Force -ErrorAction SilentlyContinue
}
