# why: detached-signature-verified PowerShell installer pulling from https://get.tapekeep.dev
param(
  [string]$Version = "latest",
  [string]$BinDir = "$env:LOCALAPPDATA\tapekeep\bin",
  [switch]$NoRunDemo,
  [switch]$Uninstall,
  [switch]$PurgeData
)

$ErrorActionPreference = "Stop"

$Slug = "tapekeep"
$BaseUrl = "https://get.tapekeep.dev"
$SignerIdentity = "release@agentoss.org"
$SignNamespace = "agentoss-release"
$AllowedSigners = @'
release@agentoss.org namespaces="agentoss-release" ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBMrdSYLBZWaQgO4WOl00abt04bTMEe2we2Z8uOQH/rYv/XVSTiK42z2TlhLn3ZYpcekBecAFqTJuVkOJ5JvOvLU=
release@agentoss.org namespaces="agentoss-release" ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBPgbvJxlLB1rXyDaTJ2s2CBWQrOzMBv7tqCkdUP9Eo9whoEuFv6HIR+iTS2xruaj7oGCwD0fZz81Mxs/HSFnjiM=
'@
$WindowsBins = @("tapekeep.exe", "tapekeepd.exe")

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
      throw "$path is in use. Close the window running '$Slug up' or '$Slug watch', run '$Slug down', then try again. ($($_.Exception.Message))"
    }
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
  if (-not $binsLeft -and (Test-PlainFile $Receipt)) {
    Remove-Item -Force -LiteralPath $Receipt
    if (-not @(Get-ChildItem -Force -LiteralPath $BinDir).Count) { Remove-Item -Force -LiteralPath $BinDir }
  }
  if ($PurgeData) {
    Remove-DataDir (Get-DataDir $env:XDG_CONFIG_HOME ".config") "config.toml" '^client_id = "cli_[0-9A-Za-z]+"' @("redact.toml", "traceignore", "config.toml.new-*")
    Remove-DataDir (Get-DataDir $env:XDG_STATE_HOME ".local/state") "redact-placeholder.key" '^[0-9a-f]{64}$' @("allowlist-stops.json", "amp-chats*", "client.db*", "closed-folders.json", "collector.lock", "import.lock", "local-archive.db*", "last-poll-errors.json", "tapekeepd.log", "tapekeepd.pid", "traceignore-left-out.json", "up.lock")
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
Assert-NotRunning

$WorkDir = Join-Path ([System.IO.Path]::GetTempPath()) ("$Slug-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null

function Verify-SshSig([string]$DataFile, [string]$SigFile, [string]$SignersFile) {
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

  if ($Version -eq "latest") {
    $RelJson = Join-Path $WorkDir "releases.json"
    $RelSig = Join-Path $WorkDir "releases.json.sig"
    Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/releases.json" -OutFile $RelJson
    Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/releases.json.sig" -OutFile $RelSig
    Verify-SshSig $RelJson $RelSig $SignersFile
    $doc = Get-Content -Raw $RelJson | ConvertFrom-Json
    $Version = $doc.latest
    if (-not $Version) { throw "Signed releases.json missing latest version." }
  }
  if (-not $Version.StartsWith("v")) {
    $Version = "v$Version"
  }

  $Archive = "$Slug-x86_64-pc-windows-msvc.zip"
  $RelUrl = "$BaseUrl/$Version"
  $SumsFile = Join-Path $WorkDir "SHA256SUMS"
  $SumsSig = Join-Path $WorkDir "SHA256SUMS.sig"
  $ArchiveFile = Join-Path $WorkDir $Archive

  Write-Host "Downloading $Archive ($Version) from $BaseUrl..."
  Invoke-WebRequest -UseBasicParsing -Uri "$RelUrl/SHA256SUMS" -OutFile $SumsFile
  Invoke-WebRequest -UseBasicParsing -Uri "$RelUrl/SHA256SUMS.sig" -OutFile $SumsSig
  Invoke-WebRequest -UseBasicParsing -Uri "$RelUrl/$Archive" -OutFile $ArchiveFile

  Verify-SshSig $SumsFile $SumsSig $SignersFile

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

  $UnpackDir = Join-Path $WorkDir "unpack"
  Expand-Archive -Path $ArchiveFile -DestinationPath $UnpackDir -Force
  New-Item -ItemType Directory -Force -Path $BinDir | Out-Null

  $previous = @()
  if (Test-Path -LiteralPath $Receipt) { $previous = @(Get-Content -LiteralPath $Receipt | Where-Object { $_ -notlike "# $Slug-receipt*" }) }
  $current = @()
  foreach ($b in $WindowsBins) {
    $src = Join-Path $UnpackDir $b
    if (-not (Test-Path $src)) { throw "Expected binary $b missing from $Archive." }
    $current += "$((Get-FileHash -LiteralPath $src -Algorithm SHA256).Hash.ToLowerInvariant())  $b"
  }
  $header = "# $Slug-receipt v1 $Version"
  $pathLine = @($previous | Where-Object { $_ -eq "# path-added" })
  # why: listing old and new digests before the swap keeps every binary provably ours if the install is interrupted
  Set-Content -LiteralPath $Receipt -Value (@($header) + $previous + $current) -Encoding Ascii
  foreach ($b in $WindowsBins) {
    Copy-Item -Force (Join-Path $UnpackDir $b) (Join-Path $BinDir $b)
  }

  $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
  if (-not $userPath -or ($userPath -split ";" -notcontains $BinDir)) {
    $newPath = if ($userPath) { "$userPath;$BinDir" } else { $BinDir }
    [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
    $pathLine = @("# path-added")
    Write-Host "Added $BinDir to your user PATH."
  }
  if ($env:Path -split ";" -notcontains $BinDir) { $env:Path = "$env:Path;$BinDir" }
  Set-Content -LiteralPath $Receipt -Value (@($header) + $pathLine + $current) -Encoding Ascii

  Write-Host "Verified OpenSSH signature + SHA-256 and installed $Slug $Version into $BinDir"
  if (-not $NoRunDemo) {
    & (Join-Path $BinDir "$Slug.exe") --version
    Write-Host "`nNext steps:"
    Write-Host "  $Slug audit              # read-only local scan (0 bytes uploaded)"
    Write-Host "  $Slug up                 # start local vault + watcher (keep this window open)"
    Write-Host "  $Slug demo               # try an ephemeral seeded team demo"
  }
} finally {
  Remove-Item -Recurse -Force $WorkDir -ErrorAction SilentlyContinue
}
