[CmdletBinding()]
param(
    [Parameter(Mandatory = $true, Position = 0)]
    [ValidateNotNullOrEmpty()]
    [string]$Exe,

    [Parameter(Mandatory = $true, Position = 1)]
    [ValidateNotNullOrEmpty()]
    [string]$ExpectedVersion
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Convert-ToWindowsBaseVersion {
    param([string]$Version)

    if ([string]::IsNullOrWhiteSpace($Version)) {
        throw 'ExpectedVersion must not be empty.'
    }

    $withoutBuild = $Version
    $plusIndex = $withoutBuild.IndexOf('+')
    if ($plusIndex -ge 0) {
        $build = $withoutBuild.Substring($plusIndex + 1)
        $withoutBuild = $withoutBuild.Substring(0, $plusIndex)
        if ($build -notmatch '^[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*$') {
            throw "Invalid SemVer build metadata in '$Version'."
        }
    }

    $core = $withoutBuild
    $dashIndex = $withoutBuild.IndexOf('-')
    if ($dashIndex -ge 0) {
        $prerelease = $withoutBuild.Substring($dashIndex + 1)
        $core = $withoutBuild.Substring(0, $dashIndex)
        if ($prerelease -notmatch '^[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*$') {
            throw "Invalid SemVer prerelease in '$Version'."
        }
        foreach ($identifier in $prerelease.Split('.')) {
            if ($identifier -match '^[0-9]+$' -and $identifier.Length -gt 1 -and $identifier.StartsWith('0')) {
                throw "Numeric prerelease identifier '$identifier' has a leading zero in '$Version'."
            }
        }
    }

    if ($core -notmatch '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$') {
        throw "ExpectedVersion '$Version' must contain a SemVer major.minor.patch core."
    }

    $parts = @()
    foreach ($index in 1..3) {
        [uint64]$value = 0
        if (-not [uint64]::TryParse($Matches[$index], [ref]$value) -or $value -gt 65535) {
            throw "Version component '$($Matches[$index])' exceeds the Windows VERSIONINFO 16-bit limit (65535)."
        }
        $parts += [int]$value
    }
    return $parts
}

if (-not (Test-Path -LiteralPath $Exe -PathType Leaf)) {
    throw "Executable not found: $Exe"
}

$resolvedExe = (Resolve-Path -LiteralPath $Exe).Path
$sizeBytes = (Get-Item -LiteralPath $resolvedExe).Length
$sha256 = (Get-FileHash -LiteralPath $resolvedExe -Algorithm SHA256).Hash
$parts = @(Convert-ToWindowsBaseVersion -Version $ExpectedVersion)
$major = [int]$parts[0]
$minor = [int]$parts[1]
$patch = [int]$parts[2]
$expectedFileVersion = '{0}.{1}.{2}.0' -f $major, $minor, $patch
$expectedProductVersion = '{0}.{1}.{2}' -f $major, $minor, $patch

$info = [System.Diagnostics.FileVersionInfo]::GetVersionInfo($resolvedExe)
$expectedStrings = [ordered]@{
    CompanyName      = 'NagatoAsa'
    ProductName      = 'ffmpegfreeui-rs'
    FileDescription  = 'FFmpegFreeUI-RS - FFmpeg GUI'
    InternalName     = 'ffmpegfreeui-rs'
    OriginalFilename = 'ffmpegfreeui-rs.exe'
    LegalCopyright   = 'Copyright (c) 2026 NagatoAsa'
    Comments         = 'Cross-platform FFmpeg GUI built with Rust and egui'
    FileVersion      = $expectedFileVersion
    ProductVersion   = $expectedProductVersion
}
$expectedNumbers = [ordered]@{
    FileMajorPart      = $major
    FileMinorPart      = $minor
    FileBuildPart      = $patch
    FilePrivatePart    = 0
    ProductMajorPart   = $major
    ProductMinorPart   = $minor
    ProductBuildPart   = $patch
    ProductPrivatePart = 0
}

$failures = @()
$lines = @()
$lines += "Executable: $resolvedExe"
$lines += "SizeBytes: $sizeBytes"
$lines += "SHA256: $sha256"
$lines += "ExpectedPackageVersion: $ExpectedVersion (numeric base $expectedProductVersion)"
$lines += '--- FileVersionInfo string fields ---'
foreach ($field in $expectedStrings.Keys) {
    $actual = [string]$info.$field
    $expected = [string]$expectedStrings[$field]
    $lines += "${field}: $actual"
    if ($actual -cne $expected) {
        $failures += "$field expected '$expected', got '$actual'"
    }
}
$lines += '--- FileVersionInfo numeric fields ---'
foreach ($field in $expectedNumbers.Keys) {
    $actual = [int]$info.$field
    $expected = [int]$expectedNumbers[$field]
    $lines += "${field}: $actual"
    if ($actual -ne $expected) {
        $failures += "$field expected $expected, got $actual"
    }
}

if ($failures.Count -gt 0) {
    $lines += '--- Failures ---'
    $failures += 'VERSIONINFO verification: FAIL'
    ($lines + $failures) -join [Environment]::NewLine | Write-Output
    exit 1
}

$lines += "VERSIONINFO verification: PASS ($($expectedStrings.Count) string fields, $($expectedNumbers.Count) numeric fields)"
$lines -join [Environment]::NewLine | Write-Output
exit 0
