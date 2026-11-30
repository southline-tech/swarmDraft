# Prepare the tag Release job to Authenticode-sign Windows bundles.
#
# Runs on pwsh in GitHub Actions, before tauri-action. Writes a temp metadata.json
# and a temp Tauri config overlay (not committed). Default tauri.conf.json has no
# signCommand, so local builds and pull-request CI stay unsigned.
#
# SignTool must be x64 and at least file version 10.0.22621.755 (the SDK build that
# added /dlib). The 10.0.20348 SDK is not supported with the Artifact Signing dlib.
# Microsoft docs sometimes print that floor as 10.0.2261.755.

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

if ([string]::IsNullOrWhiteSpace($env:GITHUB_ENV) -or [string]::IsNullOrWhiteSpace($env:GITHUB_OUTPUT)) {
  throw 'prepare-authenticode.ps1 is for the GitHub Actions release job (GITHUB_ENV and GITHUB_OUTPUT are required).'
}
if ([string]::IsNullOrWhiteSpace($env:ACS_CLIENT_VERSION)) {
  throw 'ACS_CLIENT_VERSION is not set'
}
if ([string]::IsNullOrWhiteSpace($env:SDK_BUILDTOOLS_VERSION)) {
  throw 'SDK_BUILDTOOLS_VERSION is not set'
}

function Add-GithubEnvValue([string] $Name, [string] $Value) {
  $delimiter = "EOF_$([guid]::NewGuid().ToString('N'))"
  # GITHUB_ENV multiline form. The delimiter is a guid so a path cannot collide with it.
  $block = "$Name<<$delimiter`n$Value`n$delimiter`n"
  Add-Content -Path $env:GITHUB_ENV -Value $block -Encoding utf8NoBOM
}

function Get-FileVersion([string] $Path) {
  $info = [System.Diagnostics.FileVersionInfo]::GetVersionInfo($Path)
  $raw = $info.FileVersion
  if ([string]::IsNullOrWhiteSpace($raw)) { $raw = $info.ProductVersion }
  if ($raw -match '(\d+\.\d+\.\d+\.\d+)') {
    return [version] $Matches[1]
  }
  return $null
}

# 10.0.22621.755 is the first SignTool that supports /dlib. 10.0.20348 does not.
$minSignTool = [version] '10.0.22621.755'

function Test-UsableSignTool([string] $Path) {
  if ($Path -notmatch '\\x64\\signtool\.exe$') { return $false }
  if ($Path -match '10\.0\.20348') { return $false }
  $ver = Get-FileVersion $Path
  if ($null -eq $ver) { return $false }
  return ($ver -ge $minSignTool)
}

function Expand-Nupkg([string] $Name, [string] $Version, [string] $Destination) {
  $id = $Name.ToLowerInvariant()
  $ver = $Version.ToLowerInvariant()
  $nupkg = Join-Path $env:RUNNER_TEMP "$Name.$Version.nupkg"
  $zip = "$nupkg.zip"
  $uri = "https://api.nuget.org/v3-flatcontainer/$id/$ver/$id.$ver.nupkg"
  Invoke-WebRequest -Uri $uri -OutFile $nupkg
  Copy-Item -LiteralPath $nupkg -Destination $zip
  Expand-Archive -LiteralPath $zip -DestinationPath $Destination -Force
}

$candidates = @()
$kitRoot = 'C:\Program Files (x86)\Windows Kits\10\bin'
if (Test-Path -LiteralPath $kitRoot) {
  $found = @(
    Get-ChildItem -Path $kitRoot -Filter signtool.exe -Recurse -ErrorAction SilentlyContinue |
      Where-Object { Test-UsableSignTool $_.FullName }
  )
  $candidates += $found
}

$signtool = $candidates |
  Sort-Object { Get-FileVersion $_.FullName } -Descending |
  Select-Object -First 1

if (-not $signtool) {
  Write-Host "No x64 signtool >= $minSignTool on the image. Installing Microsoft.Windows.SDK.BuildTools $($env:SDK_BUILDTOOLS_VERSION)."
  $sdkDir = Join-Path $env:RUNNER_TEMP "Windows.SDK.BuildTools.$($env:SDK_BUILDTOOLS_VERSION)"
  Expand-Nupkg 'Microsoft.Windows.SDK.BuildTools' $env:SDK_BUILDTOOLS_VERSION $sdkDir
  $signtool = @(
    Get-ChildItem -Path $sdkDir -Filter signtool.exe -Recurse |
      Where-Object { Test-UsableSignTool $_.FullName }
  ) |
    Sort-Object { Get-FileVersion $_.FullName } -Descending |
    Select-Object -First 1
  if (-not $signtool) {
    throw "Windows SDK BuildTools $($env:SDK_BUILDTOOLS_VERSION) did not contain an x64 signtool >= $minSignTool. The 10.0.20348 SDK is not supported."
  }
}

$signtoolPath = $signtool.FullName
Write-Host "signtool $signtoolPath ($(Get-FileVersion $signtoolPath))"

$acsDir = Join-Path $env:RUNNER_TEMP "Microsoft.ArtifactSigning.Client.$($env:ACS_CLIENT_VERSION)"
Expand-Nupkg 'Microsoft.ArtifactSigning.Client' $env:ACS_CLIENT_VERSION $acsDir
$dlib = Join-Path $acsDir 'bin\x64\Azure.CodeSigning.Dlib.dll'
if (-not (Test-Path -LiteralPath $dlib)) {
  throw "x64 Artifact Signing dlib not found at $dlib"
}

$dotnetCmd = Get-Command dotnet -ErrorAction SilentlyContinue
if (-not $dotnetCmd) {
  throw 'dotnet is not on PATH. The Artifact Signing dlib needs the .NET 10 runtime.'
}
$dotnetRoot = Split-Path -Parent $dotnetCmd.Source
$fxrDirs = @(Get-ChildItem -Path (Join-Path $dotnetRoot 'host\fxr') -Filter hostfxr.dll -Recurse -ErrorAction SilentlyContinue)
$hasHostfxr = (Test-Path -LiteralPath (Join-Path $dotnetRoot 'hostfxr.dll')) -or ($fxrDirs.Count -gt 0)
if (-not $hasHostfxr) {
  throw "hostfxr.dll not found under $dotnetRoot. The Artifact Signing dlib cannot load .NET 10."
}
$runtimeRoot = Join-Path $dotnetRoot 'shared\Microsoft.NETCore.App'
$net10 = @(Get-ChildItem -Path $runtimeRoot -Directory -ErrorAction SilentlyContinue | Where-Object { $_.Name -like '10.*' })
if ($net10.Count -lt 1) {
  $listed = & dotnet --list-runtimes
  throw "Artifact Signing dlib $($env:ACS_CLIENT_VERSION) needs the .NET 10 runtime under $runtimeRoot.`n$listed"
}
Write-Host "DOTNET_ROOT $dotnetRoot"
& dotnet --list-runtimes

$metadataPath = Join-Path $env:RUNNER_TEMP 'artifact-signing-metadata.json'
# Azure CLI only. azure/login has already signed in; every other DefaultAzureCredential
# type is excluded so the dlib does not hang on managed identity or pick a different one.
$metadata = [ordered]@{
  Endpoint               = 'https://eus.codesigning.azure.net/'
  CodeSigningAccountName = 'swarmdraft-signing'
  CertificateProfileName = 'swarmdraft-public'
  ExcludeCredentials     = @(
    'EnvironmentCredential'
    'WorkloadIdentityCredential'
    'ManagedIdentityCredential'
    'SharedTokenCacheCredential'
    'VisualStudioCredential'
    'VisualStudioCodeCredential'
    'AzurePowerShellCredential'
    'AzureDeveloperCliCredential'
    'InteractiveBrowserCredential'
  )
}
$metadata | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $metadataPath -Encoding utf8NoBOM

$scriptPath = (Join-Path $env:GITHUB_WORKSPACE 'scripts\authenticode-sign.ps1') -replace '\\', '/'
if (-not (Test-Path -LiteralPath $scriptPath)) {
  throw "Authenticode wrapper missing: $scriptPath"
}

# Forward slashes so Tauri's Debug formatting of the NSIS uninstaller hook does not
# double backslashes. %1 is Tauri's placeholder for the file being signed.
$overlayPath = Join-Path $env:RUNNER_TEMP 'authenticode-tauri.overlay.json'
$overlay = [ordered]@{
  bundle = [ordered]@{
    windows = [ordered]@{
      signCommand = [ordered]@{
        cmd  = 'powershell.exe'
        args = @(
          '-NoProfile'
          '-NonInteractive'
          '-ExecutionPolicy'
          'Bypass'
          '-File'
          $scriptPath
          '%1'
        )
      }
    }
  }
}
$overlay | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $overlayPath -Encoding utf8NoBOM
$overlayText = Get-Content -Raw -LiteralPath $overlayPath
if ($overlayText -notmatch '"%1"') {
  throw 'Tauri sign overlay lost the %1 placeholder'
}

Add-GithubEnvValue 'SWARMDRAFT_SIGNTOOL' $signtoolPath
Add-GithubEnvValue 'SWARMDRAFT_ACS_DLIB' $dlib
Add-GithubEnvValue 'SWARMDRAFT_ACS_METADATA' $metadataPath
Add-GithubEnvValue 'DOTNET_ROOT' $dotnetRoot
Add-GithubEnvValue 'DOTNET_ROOT(x64)' $dotnetRoot

$overlayForward = $overlayPath -replace '\\', '/'
"overlay=$overlayForward" | Add-Content -Path $env:GITHUB_OUTPUT -Encoding utf8NoBOM
Write-Host "Tauri sign overlay $overlayForward"
Write-Host "Artifact Signing metadata $metadataPath"
