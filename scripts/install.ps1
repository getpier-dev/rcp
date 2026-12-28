# Installs RCP on Windows, or updates it: downloads the build, checks it and runs `rcp setup`.
# It needs no administrator.
#
#   irm https://github.com/getpier-dev/rcp/releases/latest/download/install.ps1 | iex
#
# To set up only some apps, name them:
#
#   & ([scriptblock]::Create((irm https://github.com/getpier-dev/rcp/releases/latest/download/install.ps1))) claude service
#
#   $env:RCP_VERSION = '0.3.0'     install that version instead of the newest
#   $env:RCP_INSTALL_DIR = '...'   put the programs somewhere else (default ~\.local\share\rcp\bin)
#   $env:RCP_NO_SETUP = '1'        download only

function Install-Rcp {
  # Local to this function, so the terminal it runs in keeps its own settings.
  $ErrorActionPreference = 'Stop'
  $ProgressPreference = 'SilentlyContinue'  # the progress bar makes Windows PowerShell download slowly
  [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

  $releases = if ($env:RCP_RELEASES) { $env:RCP_RELEASES } else { 'https://github.com/getpier-dev/rcp/releases' }
  $dir = if ($env:RCP_INSTALL_DIR) { $env:RCP_INSTALL_DIR } else { Join-Path $env:USERPROFILE '.local\share\rcp\bin' }

  # A 32-bit PowerShell says x86 and names the real one in the other variable.
  $arch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
  # Windows 11 on ARM runs x64 programs.
  if ($arch -ne 'AMD64' -and $arch -ne 'ARM64') { throw "RCP needs 64-bit Windows; this one is $arch" }
  $file = 'rcp-x86_64-pc-windows-msvc.zip'

  $from = if ($env:RCP_VERSION) { "$releases/download/v$($env:RCP_VERSION -replace '^v')" } else { "$releases/latest/download" }

  $tmp = Join-Path ([IO.Path]::GetTempPath()) ('rcp-' + [Guid]::NewGuid().ToString('N'))
  New-Item -ItemType Directory $tmp | Out-Null
  try {
    Write-Host "Downloading $file"
    Invoke-WebRequest -UseBasicParsing "$from/$file" -OutFile "$tmp\$file"
    Invoke-WebRequest -UseBasicParsing "$from/SHA256SUMS" -OutFile "$tmp\SHA256SUMS"
    $want = Get-Content "$tmp\SHA256SUMS" | ForEach-Object { $sum, $name = $_ -split '\s+\*?', 2; if ($name -eq $file) { $sum } }
    if (-not $want) { throw "SHA256SUMS doesn't list $file" }
    if ((Get-FileHash -Algorithm SHA256 "$tmp\$file").Hash -ne $want) { throw "the download doesn't match its checksum. Nothing was installed; try again." }

    Expand-Archive "$tmp\$file" "$tmp\new"
    $version = & "$tmp\new\rcp.exe" --version
    if ($LASTEXITCODE -ne 0) { throw "the download doesn't run on this computer" }

    New-Item -ItemType Directory -Force $dir | Out-Null
    # Windows won't overwrite a running program but lets it be renamed. What an earlier update
    # left behind has stopped by now.
    Get-ChildItem $dir -Filter '*.exe.old-*' | Remove-Item -Force -ErrorAction SilentlyContinue
    foreach ($f in Get-ChildItem "$tmp\new" -Filter '*.exe') {
      $to = Join-Path $dir $f.Name
      Copy-Item $f.FullName "$to.new" -Force
      $old = $null
      if (Test-Path $to) {
        $old = "$to.old-" + [Guid]::NewGuid().ToString('N').Substring(0, 8)
        Move-Item $to $old
      }
      try { Move-Item "$to.new" $to } catch {
        if ($old) { Move-Item $old $to }
        throw
      }
      if ($old) { Remove-Item $old -Force -ErrorAction SilentlyContinue }
    }
    Write-Host "Installed $version in $dir"
  } finally {
    Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
  }

  if ($env:RCP_NO_SETUP) {
    Write-Host "Next: & '$dir\rcp.exe' setup"
    return
  }
  & "$dir\rcp.exe" setup @args
  if ($LASTEXITCODE -ne 0) { throw 'RCP is installed, but setup did not finish. See the message above.' }
  Get-ChildItem $dir -Filter '*.exe.old-*' | Remove-Item -Force -ErrorAction SilentlyContinue
  Write-Host 'Restart your coding agents so they pick it up.'
}

# Called on the last line, so a download cut short runs nothing.
Install-Rcp @args
