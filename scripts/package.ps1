#Requires -Version 5.1
<#
.SYNOPSIS
  Build release binaries and pack a Windows zip under dist/.
#>
$ErrorActionPreference = 'Stop'

function Get-PackageVersion {
    param(
        [Parameter(Mandatory = $true)]
        [string]$RepoRoot
    )

    $workspaceToml = Join-Path $RepoRoot 'Cargo.toml'
    if (Test-Path -LiteralPath $workspaceToml) {
        $content = Get-Content -LiteralPath $workspaceToml -Raw
        if ($content -match '(?ms)\[workspace\.package\].*?^\s*version\s*=\s*"([^"]+)"') {
            return $Matches[1]
        }
    }

    $appToml = Join-Path (Join-Path (Join-Path $RepoRoot 'apps') 'swarm') 'Cargo.toml'
    if (Test-Path -LiteralPath $appToml) {
        $content = Get-Content -LiteralPath $appToml -Raw
        if ($content -match '(?m)^\s*version\s*=\s*"([^"]+)"') {
            return $Matches[1]
        }
    }

    throw "Could not find a package version in workspace Cargo.toml or apps/swarm/Cargo.toml."
}

function Invoke-Native {
    param(
        [Parameter(Mandatory = $true)]
        [string]$Label,
        [Parameter(Mandatory = $true)]
        [scriptblock]$Command
    )

    & $Command
    if ($null -eq $LASTEXITCODE) {
        return
    }
    if ($LASTEXITCODE -ne 0) {
        throw "$Label failed with exit code $LASTEXITCODE."
    }
}

if (-not $PSScriptRoot) {
    throw 'PSScriptRoot is unavailable; run this script as a .ps1 file.'
}

$RepoRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
Set-Location -LiteralPath $RepoRoot

$Version = Get-PackageVersion -RepoRoot $RepoRoot
Write-Host "Packaging Swarm $Version (Windows x86_64)"

Write-Host 'Building release binaries (cargo build --release --locked)...'
Invoke-Native -Label 'cargo build' -Command {
    cargo build --release --locked -p swarm -p swarm-cli
}

if ($env:CARGO_TARGET_DIR -and $env:CARGO_TARGET_DIR.Trim().Length -gt 0) {
    $TargetRoot = $env:CARGO_TARGET_DIR.TrimEnd('\', '/')
} else {
    $TargetRoot = Join-Path $RepoRoot 'target'
}
$ReleaseDir = Join-Path $TargetRoot 'release'

$SwarmExe = Join-Path $ReleaseDir 'swarm.exe'
$SwarmCliExe = Join-Path $ReleaseDir 'swarm-cli.exe'
if (-not (Test-Path -LiteralPath $SwarmExe)) {
    throw "Missing release binary: $SwarmExe (check CARGO_TARGET_DIR)."
}
if (-not (Test-Path -LiteralPath $SwarmCliExe)) {
    throw "Missing release binary: $SwarmCliExe (check CARGO_TARGET_DIR)."
}

$GitSha = $null
$GitPorcelain = $null
Invoke-Native -Label 'git status' -Command {
    $script:GitPorcelain = @(git status --porcelain)
}
if ($GitPorcelain.Count -eq 0) {
    Invoke-Native -Label 'git rev-parse' -Command {
        $script:GitSha = ((git rev-parse --short HEAD) | Out-String).Trim()
    }
    if (-not $GitSha) {
        throw 'git rev-parse --short HEAD returned an empty SHA.'
    }
}

if ($GitSha) {
    $ArchiveBase = "swarm-$Version-$GitSha-windows-x86_64"
} else {
    $ArchiveBase = "swarm-$Version-windows-x86_64"
    Write-Host 'Working tree is dirty; omitting git SHA from archive name.'
}

$DistDir = Join-Path $RepoRoot 'dist'
$StageDir = Join-Path $DistDir $ArchiveBase
$ZipPath = Join-Path $DistDir ($ArchiveBase + '.zip')

if (-not (Test-Path -LiteralPath $DistDir)) {
    New-Item -ItemType Directory -Path $DistDir -Force | Out-Null
}
if (Test-Path -LiteralPath $StageDir) {
    Remove-Item -LiteralPath $StageDir -Recurse -Force
}
if (Test-Path -LiteralPath $ZipPath) {
    Remove-Item -LiteralPath $ZipPath -Force
}
New-Item -ItemType Directory -Path $StageDir -Force | Out-Null
New-Item -ItemType Directory -Path (Join-Path $StageDir 'docs') -Force | Out-Null

Copy-Item -LiteralPath $SwarmExe -Destination (Join-Path $StageDir 'swarm.exe') -Force
Copy-Item -LiteralPath $SwarmCliExe -Destination (Join-Path $StageDir 'swarm-cli.exe') -Force

$ProfilesSrc = Join-Path $RepoRoot 'profiles'
if (-not (Test-Path -LiteralPath $ProfilesSrc)) {
    throw "Missing profiles directory: $ProfilesSrc"
}
Copy-Item -LiteralPath $ProfilesSrc -Destination (Join-Path $StageDir 'profiles') -Recurse -Force

$UserGuide = Join-Path (Join-Path $RepoRoot 'docs') 'user-guide.md'
if (-not (Test-Path -LiteralPath $UserGuide)) {
    throw "Missing user guide: $UserGuide"
}
Copy-Item -LiteralPath $UserGuide -Destination (Join-Path (Join-Path $StageDir 'docs') 'user-guide.md') -Force

$Readme = Join-Path $RepoRoot 'README.md'
if (-not (Test-Path -LiteralPath $Readme)) {
    throw "Missing README.md: $Readme"
}
Copy-Item -LiteralPath $Readme -Destination (Join-Path $StageDir 'README.md') -Force

foreach ($licenseName in @('LICENSE', 'LICENSE.md', 'LICENSE.txt', 'COPYING')) {
    $licensePath = Join-Path $RepoRoot $licenseName
    if (Test-Path -LiteralPath $licensePath) {
        Copy-Item -LiteralPath $licensePath -Destination (Join-Path $StageDir $licenseName) -Force
        break
    }
}

Write-Host "Creating $ZipPath ..."
# Compress-Archive in Windows PowerShell 5.1 expands wildcards on -Path.
$StageItems = @(Get-ChildItem -LiteralPath $StageDir -Force)
if ($StageItems.Count -eq 0) {
    throw "Staging directory is empty: $StageDir"
}
Compress-Archive -Path $StageItems.FullName -DestinationPath $ZipPath -Force

Write-Host "Done: $ZipPath"
Get-Item -LiteralPath $ZipPath | Format-List FullName, Length, LastWriteTime
