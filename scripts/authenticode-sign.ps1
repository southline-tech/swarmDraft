# Authenticode-sign one file with Azure Artifact Signing.
#
# Invoked only from the tag Release job, via a Tauri signCommand overlay.
# Local builds and pull-request CI do not set that overlay.
# Requires Windows PowerShell (powershell.exe) and these environment variables,
# set by scripts/prepare-authenticode.ps1:
#   SWARMDRAFT_SIGNTOOL, SWARMDRAFT_ACS_DLIB, SWARMDRAFT_ACS_METADATA
# Paths are passed as arguments so spaces stay intact.

[CmdletBinding()]
param(
  [Parameter(Mandatory = $true, Position = 0)]
  [string] $File
)

$ErrorActionPreference = 'Stop'

function Fail([string] $Message) {
  [Console]::Error.WriteLine($Message)
  exit 1
}

if ([string]::IsNullOrWhiteSpace($File) -or -not (Test-Path -LiteralPath $File)) {
  Fail "File to sign was not found: $File"
}

$signtool = $env:SWARMDRAFT_SIGNTOOL
$dlib = $env:SWARMDRAFT_ACS_DLIB
$metadata = $env:SWARMDRAFT_ACS_METADATA

if ([string]::IsNullOrWhiteSpace($signtool)) { Fail 'SWARMDRAFT_SIGNTOOL is not set' }
if ([string]::IsNullOrWhiteSpace($dlib)) { Fail 'SWARMDRAFT_ACS_DLIB is not set' }
if ([string]::IsNullOrWhiteSpace($metadata)) { Fail 'SWARMDRAFT_ACS_METADATA is not set' }
if (-not (Test-Path -LiteralPath $signtool)) { Fail "signtool was not found: $signtool" }
if (-not (Test-Path -LiteralPath $dlib)) { Fail "Artifact Signing dlib was not found: $dlib" }
if (-not (Test-Path -LiteralPath $metadata)) { Fail "Artifact Signing metadata was not found: $metadata" }

$dlibFull = [System.IO.Path]::GetFullPath($dlib)
if ($dlibFull -notmatch '\\x64\\Azure\.CodeSigning\.Dlib\.dll$') {
  Fail "Refusing to sign: expected the x64 Azure.CodeSigning.Dlib.dll, got $dlibFull"
}

Write-Output "Authenticode sign $File"
& $signtool sign /fd SHA256 /tr http://timestamp.acs.microsoft.com /td SHA256 /dlib $dlibFull /dmdf $metadata $File
if ($LASTEXITCODE -ne 0) {
  Fail "signtool exited $LASTEXITCODE"
}
