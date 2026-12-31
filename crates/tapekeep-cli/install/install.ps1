# why: detached-signature-verified PowerShell installer pulling from https://get.tapekeep.dev
param(
  [string]$Version = "latest",
  [string]$BinDir = "$env:LOCALAPPDATA\tapekeep\bin",
  [switch]$NoRunDemo,
  [switch]$PrintLatest,
  [string]$UpdateTo,
  [switch]$Uninstall,
  [switch]$PurgeData
)

$ErrorActionPreference = "Stop"
$StartedMs = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()

$Slug = "tapekeep"
$BaseUrl = "https://get.tapekeep.dev"
$SignerIdentity = "release@agentoss.org"
$SignNamespace = "agentoss-release"
$AllowedSigners = @'
release@agentoss.org namespaces="agentoss-release" ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBMrdSYLBZWaQgO4WOl00abt04bTMEe2we2Z8uOQH/rYv/XVSTiK42z2TlhLn3ZYpcekBecAFqTJuVkOJ5JvOvLU=
release@agentoss.org namespaces="agentoss-release" ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBPgbvJxlLB1rXyDaTJ2s2CBWQrOzMBv7tqCkdUP9Eo9whoEuFv6HIR+iTS2xruaj7oGCwD0fZz81Mxs/HSFnjiM=
'@
# why: tapekeep.exe goes last, so an update that is stopped in between still counts as not done and runs again
$WindowsBins = @("tapekeepd.exe", "tapekeep.exe")

$Receipt = Join-Path $BinDir ".$Slug-receipt"

function Test-PlainFile([string]$Path) {
  if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { return $false }
  return -not (Get-Item -Force -LiteralPath $Path).LinkType
}

# why: a matching name proves nothing, so a binary is ours only when the receipt lists its exact digest
function Test-OwnedBin([string]$Name) {
  $path = Join-Path $BinDir $Name
  if (-not (Test-PlainFile $path) -or -not (Test-PlainFile $Receipt)) { return $false }
  $sha = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant()
  return @(Get-Content -LiteralPath $Receipt) -contains "$sha  $Name"
}

function Get-DataDir([string]$XdgRoot, [string]$Fallback) {
  if ($XdgRoot) { return Join-Path $XdgRoot $Slug }
  $base = if ($env:HOME) { $env:HOME } else { $env:USERPROFILE }
  return Join-Path (Join-Path $base $Fallback) $Slug
}

# why: Windows refuses to delete or replace a program that is running, and says so in words nobody understands
function Assert-NotRunning {
  foreach ($b in $WindowsBins) {
    $path = Join-Path $BinDir $b
    if (-not (Test-OwnedBin $b)) { continue }
    try {
      [System.IO.File]::Open($path, "Open", "ReadWrite", "None").Close()
    } catch {
      throw "$path is in use. Run '$Slug down', close any window running '$Slug watch', then try again. ($($_.Exception.Message))"
    }
  }
}

function Remove-Replaced {
  foreach ($b in $WindowsBins) {
    foreach ($file in @(Get-ChildItem -Force -File -LiteralPath $BinDir -ErrorAction SilentlyContinue)) {
      if ($file.Name -like ".$b.old-*" -or $file.Name -eq ".$b.new") {
        Remove-Item -Force -LiteralPath $file.FullName -ErrorAction SilentlyContinue
      }
    }
  }
  Remove-Item -Force -LiteralPath "$Receipt.new" -ErrorAction SilentlyContinue
}

# why: a receipt that is cut off half-way would make our own programs look like somebody else's
function Write-Receipt([string[]]$Lines) {
  $dest = Join-Path (Resolve-Path -LiteralPath $BinDir).ProviderPath ".$Slug-receipt"
  Set-Content -LiteralPath "$dest.new" -Value $Lines -Encoding Ascii
  if (Test-Path -LiteralPath $dest) {
    [System.IO.File]::Replace("$dest.new", $dest, [NullString]::Value)
  } else {
    Move-Item -LiteralPath "$dest.new" -Destination $dest
  }
}

# why: Windows cannot overwrite a running program but can rename it, and Replace leaves no moment without one
function Install-Bin([string]$Source, [string]$Name) {
  $dir = (Resolve-Path -LiteralPath $BinDir).ProviderPath
  $dest = Join-Path $dir $Name
  $new = Join-Path $dir ".$Name.new"
  Copy-Item -Force -LiteralPath $Source -Destination $new
  if (Test-Path -LiteralPath $dest) {
    $old = Join-Path $dir ".$Name.old-$([System.Guid]::NewGuid().ToString("N"))"
    [System.IO.File]::Replace($new, $dest, $old)
  } else {
    Move-Item -LiteralPath $new -Destination $dest
  }
}

$script:Kept = $false
$script:Removed = $false
function Write-Kept([string]$Path, [string]$Why) {
  Write-Host "Kept $Path ($Why)"
  $script:Kept = $true
}

# why: the marker file goes last so an interrupted purge can prove ownership again on the next run
function Remove-DataDir([string]$Root, [string]$Marker, [string]$MarkerPattern, [string[]]$Known) {
  if (-not (Test-Path -LiteralPath $Root)) { return }
  if ((Get-Item -Force -LiteralPath $Root).LinkType -or -not (Test-Path -LiteralPath $Root -PathType Container)) {
    Write-Kept $Root "not a plain directory"
    return
  }
  $markerPath = Join-Path $Root $Marker
  if (-not (Test-PlainFile $markerPath) -or -not (@(Get-Content -LiteralPath $markerPath) -cmatch $MarkerPattern)) {
    Write-Kept $Root "no $Slug $Marker inside, so it may not be ours"
    return
  }
  $spool = Join-Path $Root "spool"
  foreach ($file in @(Get-ChildItem -Force -File -LiteralPath $Root)) {
    if ($file.Name -ne $Marker -and @($Known | Where-Object { $file.Name -like $_ }).Count) {
      Remove-Item -Force -LiteralPath $file.FullName
    }
  }
  if ((Test-Path -LiteralPath $spool -PathType Container) -and -not (Get-Item -Force -LiteralPath $spool).LinkType) {
    foreach ($file in @(Get-ChildItem -Force -File -LiteralPath $spool)) {
      if ($file.Name -like "*.zst" -or $file.Name -like "*.zst.tmp") { Remove-Item -Force -LiteralPath $file.FullName }
    }
    if (-not @(Get-ChildItem -Force -LiteralPath $spool).Count) { Remove-Item -Force -LiteralPath $spool }
  }
  Remove-Item -Force -LiteralPath $markerPath
  if (@(Get-ChildItem -Force -LiteralPath $Root).Count) {
    Write-Kept $Root "$Slug data removed, files it did not create remain"
  } else {
    Remove-Item -Force -LiteralPath $Root
    Write-Host "Purged $Root"
    $script:Removed = $true
  }
}

if ($Uninstall) {
  $binsLeft = $false
  if (Test-OwnedBin "$Slug.exe") {
    try { & (Join-Path $BinDir "$Slug.exe") down | Out-Null } catch { Write-Host "Could not stop ${Slug}d: $($_.Exception.Message)" }
  }
  Assert-NotRunning
  $pathAdded = (Test-PlainFile $Receipt) -and (@(Get-Content -LiteralPath $Receipt) -contains "# path-added")
  foreach ($b in $WindowsBins) {
    $target = Join-Path $BinDir $b
    if (-not (Test-Path -LiteralPath $target)) { continue }
    if (Test-OwnedBin $b) {
      Remove-Item -Force -LiteralPath $target
      Write-Host "Removed $target"
      $script:Removed = $true
    } else {
      $binsLeft = $true
      Write-Kept $target "not installed by install.ps1, or changed since; delete it yourself if you want it gone"
    }
  }
  if ($pathAdded -and -not $binsLeft) {
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if ($userPath) {
      $filtered = ($userPath -split ";" | Where-Object { $_ -and $_ -ne $BinDir }) -join ";"
      if ($filtered -ne $userPath) {
        [Environment]::SetEnvironmentVariable("Path", $filtered, "User")
        Write-Host "Removed $BinDir from user PATH"
      }
    }
  }
  Remove-Replaced
  if (-not $binsLeft -and (Test-PlainFile $Receipt)) {
    Remove-Item -Force -LiteralPath $Receipt
    if (-not @(Get-ChildItem -Force -LiteralPath $BinDir).Count) { Remove-Item -Force -LiteralPath $BinDir }
  }
  if ($PurgeData) {
    Remove-DataDir (Get-DataDir $env:XDG_CONFIG_HOME ".config") "config.toml" '^client_id = "cli_[0-9A-Za-z]+"' @("redact.toml", "traceignore", "config.toml.new-*")
    Remove-DataDir (Get-DataDir $env:XDG_STATE_HOME ".local/state") "redact-placeholder.key" '^[0-9a-f]{64}$' @("allowlist-stops.json", "amp-chats*", "chats-without-folder.json", "client.db*", "closed-folders.json", "collector.lock", "flush.req", "import.lock", "local-archive.db*", "last-update", "last-update-check", "last-poll-errors.json", "mcp-configs.json", "older-chats.json", "tapekeepd.log", "tapekeepd.pid", "traceignore-left-out.json", "up.lock", "update.lock", "watcher.lock", "watcher.log", "watcher.pid")
  } else {
    Write-Host "Left config and archive data in place (pass -PurgeData to remove them)."
  }
  if ($script:Kept) {
    Write-Host "Some files were kept because $Slug could not prove it created them."
    exit 1
  }
  if (-not $script:Removed) { Write-Host "Nothing to remove: no $Slug install found in $BinDir." }
  exit 0
}

# why: the check of a release and scripts run without a person, and nothing may wait for an answer there
function Test-PersonIsHere {
  if ($NoRunDemo -or $env:CI -or $env:NO_COLOR -or $env:TERM -eq "dumb") { return $false }
  if ($Host.Name -ne "ConsoleHost" -or -not [Environment]::UserInteractive) { return $false }
  if (@([Environment]::GetCommandLineArgs()) -match "^-noni") { return $false }
  try { return -not ([Console]::IsOutputRedirected -or [Console]::IsInputRedirected) } catch { return $false }
}

$Look = @{ On = $false; Cassette = $false; Row = 0; Width = 0; Label = $Slug; Cursor = $true; Progress = $global:ProgressPreference }

# why: Windows PowerShell 5.1 reads a script without a mark as ANSI, so every other sign is written as its number
function Start-Look {
  $Look.On = $true
  $Look.Utf8 = [bool]$env:WT_SESSION -or [Environment]::OSVersion.Platform -ne "Win32NT"
  if ($Look.Utf8) {
    $Look.Ok = [string][char]0x2713
    $Look.Tape = [string][char]0x2501
    $Look.Empty = [string][char]0x254C
    $Look.Reels = @(0x25D0, 0x25D3, 0x25D1, 0x25D2) | ForEach-Object { [string][char]$_ }
    $Look.Done = [string][char]0x25C9
  } else {
    $Look.Ok = "ok"
    $Look.Tape = "="
    $Look.Empty = "-"
    $Look.Reels = @("(|)", "(/)", "(-)", "(\)")
    $Look.Done = "(o)"
  }
  $global:ProgressPreference = "SilentlyContinue"
  try {
    $Look.Width = [Console]::WindowWidth
    $Look.Cassette = $Look.Width -ge 60 -and [Console]::WindowHeight -ge 14
    [Console]::CursorVisible = $false
  } catch { $Look.Cassette = $false }
  Write-Host ""
  if (-not $Look.Cassette) { return }
  $tagline = if ($Look.Width -ge 72) { "your AI coding sessions, kept and searchable" } else { "" }
  if ($Look.Utf8) {
    $line = [string][char]0x2500
    Write-Host ("  " + [char]0x256D + $line * 15 + [char]0x256E)
    Write-Host ""
    Write-Host ("  " + [char]0x2570 + $line * 2 + [char]0x2572 + "_" * 9 + [char]0x2571 + $line * 2 + [char]0x256F + "   ") -NoNewline
  } else {
    Write-Host "  .-----------------."
    Write-Host ""
    Write-Host "  '---\_________/---'   " -NoNewline
  }
  Write-Host $tagline -ForegroundColor DarkGray
  Write-Host ""
  $Look.Row = 3
  Show-Reels 0 0
}

function Write-Blue([string]$Text) {
  if ($Look.Utf8) { Write-Host "$([char]27)[38;5;27m$Text$([char]27)[0m" -NoNewline } else { Write-Host $Text -NoNewline -ForegroundColor Cyan }
}

function Show-Reels([int]$Turn, [int]$Filled) {
  if (-not $Look.Cassette) { return }
  try {
    if ([Console]::WindowWidth -ne $Look.Width) { $Look.Cassette = $false; return }
    $below = [Console]::CursorTop
    $column = [Console]::CursorLeft
    [Console]::SetCursorPosition(0, $below - $Look.Row)
    $wall = if ($Look.Utf8) { [string][char]0x2502 } else { "|" }
    $gap = if ($Look.Utf8) { "  " } else { " " }
    $reel = if ($Turn -lt 0) { $Look.Done } else { $Look.Reels[$Turn % 4] }
    Write-Host "  $wall$gap" -NoNewline
    Write-Blue "$reel $($Look.Tape * $Filled)"
    Write-Host ($Look.Empty * (7 - $Filled)) -NoNewline -ForegroundColor DarkGray
    Write-Blue " $reel"
    Write-Host "$gap$wall   $($Look.Label)" -NoNewline
    [Console]::SetCursorPosition($column, $below)
  } catch { $Look.Cassette = $false }
}

function Clear-Doing {
  if ($Look.On) { Write-Host ("`r" + " " * 40 + "`r") -NoNewline }
}

function Write-Tick([string]$What, [string]$More) {
  if (-not $Look.On) { return }
  Clear-Doing
  Write-Host "  " -NoNewline
  Write-Host $Look.Ok -NoNewline -ForegroundColor Green
  Write-Host (" " + $What.PadRight(12)) -NoNewline
  Write-Host $More -ForegroundColor DarkGray
  $Look.Row++
}

function Stop-Look {
  if (-not $Look.On) { return }
  Clear-Doing
  $Look.On = $false
  $global:ProgressPreference = $Look.Progress
  try { [Console]::CursorVisible = $true } catch { return }
}

# why: without a limit a dead connection stops the install without a word
$Limits = @{ TimeoutSec = 30 }
if ((Get-Command Invoke-WebRequest).Parameters.ContainsKey("OperationTimeoutSeconds")) { $Limits.OperationTimeoutSeconds = 30 }

# why: the download runs beside the script, because PowerShell can't draw while Invoke-WebRequest works
function Get-File([string]$Uri, [string]$OutFile, [string]$Doing) {
  if (-not $Look.On) {
    # why: Windows PowerShell 5.1 redraws its progress bar for every small piece, which makes the download take seconds longer
    $ProgressPreference = "SilentlyContinue"
    try { Invoke-WebRequest @Limits -UseBasicParsing -Uri $Uri -OutFile $OutFile } catch {
      throw "$Uri could not be downloaded; nothing was installed. $($_.Exception.Message)"
    }
    return
  }
  Clear-Doing
  Write-Host "  $Doing" -NoNewline -ForegroundColor DarkGray
  $state = [hashtable]::Synchronized(@{ Total = 0; Error = $null })
  $worker = [PowerShell]::Create()
  try {
    [void]$worker.AddScript({
      param($Uri, $OutFile, $State, $Limits)
      $ErrorActionPreference = "Stop"
      $ProgressPreference = "SilentlyContinue"
      try {
        if ($OutFile -like "*.zip") {
          try {
            $head = Invoke-WebRequest @Limits -UseBasicParsing -Method Head -Uri $Uri
            $State.Total = [long]("$($head.Headers['Content-Length'])")
          } catch { $State.Total = 0 }
        }
        Invoke-WebRequest @Limits -UseBasicParsing -Uri $Uri -OutFile $OutFile
      } catch { $State.Error = $_.Exception.Message }
    }).AddArgument($Uri).AddArgument($OutFile).AddArgument($state).AddArgument($Limits)
    $running = $worker.BeginInvoke()
    $turn = 0
    $filled = 0
    while (-not $running.IsCompleted) {
      if ($state.Total -gt 0 -and (Test-Path -LiteralPath $OutFile)) {
        $filled = [Math]::Min(6, [Math]::Floor((Get-Item -LiteralPath $OutFile).Length * 6 / $state.Total))
      }
      Show-Reels $turn $filled
      $turn++
      [void]$running.AsyncWaitHandle.WaitOne(200)
    }
    [void]$worker.EndInvoke($running)
  } finally {
    $worker.Dispose()
  }
  if ($state.Error) { throw "$Uri could not be downloaded; nothing was installed. $($state.Error)" }
}

function Read-Yes([string]$Question) {
  try {
    while ([Console]::KeyAvailable) { [void][Console]::ReadKey($true) }
    $answer = Read-Host "  $Question [Y/n]"
  } catch { return $false }
  return $null -ne $answer -and $answer.Trim() -match "^(y|yes)?$"
}

# why: `up` makes this computer's own archive the target, which would take somebody away from their team
function Get-TeamServer {
  $config = Join-Path (Get-DataDir $env:XDG_CONFIG_HOME ".config") "config.toml"
  if (-not (Test-PlainFile $config)) { return $null }
  foreach ($line in @(Get-Content -LiteralPath $config)) {
    if ($line -match '^server_url = "(.*)"$' -and $Matches[1] -notlike "http://127.0.0.1:*") { return $Matches[1] }
  }
  return $null
}

$sshKeygen = Get-Command ssh-keygen -ErrorAction SilentlyContinue
if (-not $sshKeygen) {
  throw "OpenSSH ssh-keygen is required to verify signed releases (built into Windows 10/11)."
}

foreach ($b in $WindowsBins) {
  $existing = Join-Path $BinDir $b
  if ((Test-Path -LiteralPath $existing) -and -not (Test-OwnedBin $b)) {
    throw "$existing exists and was not installed by install.ps1; move it away or pass -BinDir <dir>."
  }
}
if (-not $UpdateTo -and -not $PrintLatest) { Assert-NotRunning }

$startNow = $false
$WorkDir = Join-Path ([System.IO.Path]::GetTempPath()) ("$Slug-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null

function Verify-SshSig([string]$DataFile, [string]$SigFile, [string]$SignersFile) {
  # why: Start-Process can add a newline to the signed bytes on Unix
  if ($PSVersionTable.PSVersion -ge [version]"7.4") {
    Get-Content -LiteralPath $DataFile -AsByteStream -Raw |
      & $sshKeygen.Source -Y verify -f $SignersFile -I $SignerIdentity -n $SignNamespace -s $SigFile > "$SigFile.out" 2> "$SigFile.err"
    if ($LASTEXITCODE -ne 0) {
      throw "OpenSSH signature verification failed for ${DataFile}: $(Get-Content -Raw -LiteralPath "$SigFile.err")"
    }
    return
  }
  # why: piping through .NET puts a byte order mark first when the console uses UTF-8, and the signature then never matches
  $opts = @{
    FilePath = $sshKeygen.Source
    ArgumentList = "-Y verify -f `"$SignersFile`" -I $SignerIdentity -n $SignNamespace -s `"$SigFile`""
    RedirectStandardInput = $DataFile
    RedirectStandardOutput = "$SigFile.out"
    RedirectStandardError = "$SigFile.err"
  }
  $proc = Start-Process @opts -NoNewWindow -Wait -PassThru
  if ($proc.ExitCode -ne 0) {
    throw "OpenSSH signature verification failed for ${DataFile}: $(Get-Content -Raw -LiteralPath "$SigFile.err")"
  }
}

try {
  $SignersFile = Join-Path $WorkDir "allowed_signers"
  Set-Content -Path $SignersFile -Value $AllowedSigners -Encoding Ascii
  if ($UpdateTo -or $PrintLatest) { $NoRunDemo = $true }
  if (Test-PersonIsHere) { Start-Look }

  $doc = $null
  if ($Version -eq "latest") {
    $RelJson = Join-Path $WorkDir "releases.json"
    $RelSig = Join-Path $WorkDir "releases.json.sig"
    Get-File "$BaseUrl/releases.json" $RelJson "looking for the newest version"
    Get-File "$BaseUrl/releases.json.sig" $RelSig "looking for the newest version"
    Verify-SshSig $RelJson $RelSig $SignersFile
    $doc = Get-Content -Raw $RelJson | ConvertFrom-Json
    $Version = $doc.latest
    if (-not $Version) { throw "Signed releases.json missing latest version." }
    if ($PrintLatest) { return $Version }
    if ($UpdateTo -and $UpdateTo -ne $Version) {
      throw "The newest version is now $Version, not $UpdateTo. Run the update again."
    }
  }
  if (-not $Version.StartsWith("v")) {
    $Version = "v$Version"
  }

  $Archive = "$Slug-x86_64-pc-windows-msvc.zip"
  $RelUrl = "$BaseUrl/$Version"
  $SumsFile = Join-Path $WorkDir "SHA256SUMS"
  $SumsSig = Join-Path $WorkDir "SHA256SUMS.sig"
  $ArchiveFile = Join-Path $WorkDir $Archive

  $Look.Label = "$Slug $($Version.TrimStart("v"))"
  if (-not $Look.On) { Write-Host "Downloading $Archive ($Version) from $BaseUrl..." }
  Get-File "$RelUrl/SHA256SUMS" $SumsFile "downloading"
  Get-File "$RelUrl/SHA256SUMS.sig" $SumsSig "downloading"
  Get-File "$RelUrl/$Archive" $ArchiveFile "downloading"
  Show-Reels 0 6
  Write-Tick "downloaded" "$([Math]::Floor((Get-Item -LiteralPath $ArchiveFile).Length / 1000000)) MB from $($BaseUrl -replace '^https?://', '')"

  Verify-SshSig $SumsFile $SumsSig $SignersFile
  Write-Tick "signature" "signed by $SignerIdentity"

  $ExpectedSha = $null
  foreach ($line in Get-Content $SumsFile) {
    $parts = $line.Trim() -split "\s+"
    if ($parts.Length -ge 2 -and ($parts[1].TrimStart("*") -eq $Archive)) {
      $ExpectedSha = $parts[0].ToLowerInvariant()
      break
    }
  }
  if (-not $ExpectedSha) { throw "$Archive not listed in signed SHA256SUMS." }

  $ActualSha = (Get-FileHash -Path $ArchiveFile -Algorithm SHA256).Hash.ToLowerInvariant()
  if ($ActualSha -ne $ExpectedSha) {
    throw "SHA-256 mismatch for $Archive (expected $ExpectedSha, got $ActualSha)."
  }
  Write-Tick "checksum" "matches the signed list"

  # why: only the signed list says which files belong to a version, so an old release cannot pass for the new one
  if ($doc) {
    $listed = @($doc.releases | ForEach-Object { $_.artifacts } | Where-Object { $_.path -ceq "$Version/$Archive" })
    if ($listed.Count -ne 1 -or $listed[0].sha256 -ne $ActualSha) {
      throw "Signed releases.json lists another $Archive for $Version."
    }
  }

  $UnpackDir = Join-Path $WorkDir "unpack"
  Expand-Archive -Path $ArchiveFile -DestinationPath $UnpackDir -Force
  New-Item -ItemType Directory -Force -Path $BinDir | Out-Null

  $previous = @()
  $oldVersion = $null
  if (Test-Path -LiteralPath $Receipt) {
    $previous = @(Get-Content -LiteralPath $Receipt | Where-Object { $_ -notlike "# $Slug-receipt*" })
    $oldVersion = "$(@(Get-Content -LiteralPath $Receipt -TotalCount 1))" -replace "^# $Slug-receipt v1 ", ""
  }
  $current = @()
  foreach ($b in $WindowsBins) {
    $src = Join-Path $UnpackDir $b
    if (-not (Test-Path $src)) { throw "Expected binary $b missing from $Archive." }
    $current += "$((Get-FileHash -LiteralPath $src -Algorithm SHA256).Hash.ToLowerInvariant())  $b"
  }
  $header = "# $Slug-receipt v1 $Version"
  $pathLine = @($previous | Where-Object { $_ -eq "# path-added" })
  # why: listing old and new digests before the swap keeps every binary provably ours if the install is interrupted
  Write-Receipt (@($header) + $previous + $current)
  foreach ($b in $WindowsBins) {
    Install-Bin (Join-Path $UnpackDir $b) $b
  }

  Remove-Replaced
  $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
  if (-not $userPath -or ($userPath -split ";" -notcontains $BinDir)) {
    $newPath = if ($userPath) { "$userPath;$BinDir" } else { $BinDir }
    [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
    $pathLine = @("# path-added")
    if (-not $Look.On) { Write-Host "Added $BinDir to your user PATH." }
  }
  $pathBefore = $env:Path
  if ($env:Path -split ";" -notcontains $BinDir) { $env:Path = "$env:Path;$BinDir" }
  Write-Receipt (@($header) + $pathLine + $current)

  if ($Look.On) {
    $said = "$(& (Join-Path $BinDir "$Slug.exe") --version 2>&1)"
    if ($LASTEXITCODE -ne 0) { throw "$Slug $Version is installed but does not start: $said" }
    Show-Reels -1 7
    if (-not $oldVersion) {
      Write-Tick "installed" "$Slug and ${Slug}d in $BinDir"
    } elseif ($oldVersion -eq $Version) {
      Write-Tick "installed" "$($Version.TrimStart("v")) again in $BinDir"
    } else {
      Write-Tick "updated" "from $($oldVersion.TrimStart("v")) to $($Version.TrimStart("v")) in $BinDir"
    }
    # why: a PowerShell that was started from cmd ends after the install, and its window keeps the old PATH
    $isPassing = [bool](@([Environment]::GetCommandLineArgs()) -match "^[-/](c|command|f|file|e|ec|enc|encodedcommand)$")
    if ($isPassing -and $env:Path -ne $pathBefore) {
      Write-Tick "PATH" "open a new window, this one doesn't know $Slug yet"
    } elseif ($pathLine -and -not $oldVersion) {
      Write-Tick "PATH" "new windows find $Slug"
    }
    Stop-Look
    Write-Host ""
    $joined = Get-TeamServer
    if ($oldVersion) {
      Write-Host "  To start it again, as before: $Slug up (or $Slug watch for a team)`n"
    } elseif ($joined) {
      Write-Host "  This computer is set up for $joined already.`n`n  To see how it is doing:  $Slug status`n"
    } else {
      & (Join-Path $BinDir "$Slug.exe") hello --installed-at $StartedMs
      $cardExit = $LASTEXITCODE
      if ($cardExit -eq 10) {
        $startNow = $true
      } elseif ($cardExit -eq 11) {
        if (Read-Yes "Start Tapekeep now?") {
          $startNow = $true
        } else {
          Write-Host "`n  Next step:  $Slug up`n  Or a demo:  $Slug demo`n  Your card:  $Slug hello`n"
        }
      } else {
        Write-Host "`n  Next step:  $Slug up`n  Or a demo:  $Slug demo`n  Your card:  $Slug hello`n"
      }
    }
  } else {
    Write-Host "Verified OpenSSH signature + SHA-256 and installed $Slug $Version into $BinDir"
    if (-not $NoRunDemo) {
      & (Join-Path $BinDir "$Slug.exe") --version
      Write-Host "`nNext steps:"
      Write-Host "  $Slug audit              # read-only local scan (0 bytes uploaded)"
      Write-Host "  $Slug up                 # start local vault + background watcher"
      Write-Host "  $Slug demo               # try an ephemeral seeded team demo"
    }
  }
} finally {
  Stop-Look
  Remove-Item -Recurse -Force $WorkDir -ErrorAction SilentlyContinue
}
if ($startNow) { & (Join-Path $BinDir "$Slug.exe") up }
