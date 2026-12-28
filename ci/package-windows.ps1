param(
    [string]$Workspace = $env:GITHUB_WORKSPACE,
    [string]$Version = "",
    [string]$BinaryPath = ""
)

$ErrorActionPreference = 'Stop'

if (-not $Workspace) {
    $Workspace = (Get-Location).Path
}
if (-not $Version) {
    if ($env:GITHUB_REF_TYPE -eq 'tag' -and $env:GITHUB_REF_NAME) {
        $Version = $env:GITHUB_REF_NAME.TrimStart('v')
    } elseif ($env:RELEASE_LABEL) {
        $Version = $env:RELEASE_LABEL
    } else {
        $Version = '0.6.0-rust'
    }
}
if (-not $BinaryPath) {
    $BinaryPath = Join-Path $Workspace 'target\release\yysls-logs.exe'
}
& (Join-Path $PSScriptRoot 'assert-standard.ps1') -Root $Workspace
if ($Version -notmatch '^\d+\.\d+\.\d+(-[A-Za-z0-9][A-Za-z0-9.-]*)?$') {
    throw 'Invalid version or release label'
}

if (-not (Test-Path -LiteralPath $BinaryPath)) {
    throw "Release binary not found: $BinaryPath"
}

$outDir = Join-Path $Workspace 'dist'
$stage  = Join-Path $outDir "YyslsLogs-$Version-win-x64"
$uiDir  = Join-Path $outDir 'ui-previews'

if ((Test-Path -LiteralPath $stage) -or (Test-Path -LiteralPath $uiDir)) {
    throw 'Select a clean build directory to avoid replacing a prior package.'
}
New-Item -ItemType Directory -Force -Path $stage, $uiDir | Out-Null

$collectorExe = Join-Path $stage '燕云 Logs.exe'
$uploaderExe  = Join-Path $stage 'yylogs上传器.exe'
Copy-Item -Force -LiteralPath $BinaryPath -Destination $collectorExe
Copy-Item -Force -LiteralPath $BinaryPath -Destination $uploaderExe
$resourceSource = Join-Path $Workspace 'resources'
foreach ($file in Get-ChildItem -LiteralPath $resourceSource -Recurse -File -Force) {
    $relative = [IO.Path]::GetRelativePath($resourceSource, $file.FullName)
    if ($relative.Replace('\','/') -eq 'app/assets/AGENTS.md') { continue }
    $dest = Join-Path (Join-Path $stage 'resources') $relative
    [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($dest))
    Copy-Item -LiteralPath $file.FullName -Destination $dest
}
$rustChannelSrc = Join-Path $Workspace 'ci\rust-update-channel.json'
if (Test-Path -LiteralPath $rustChannelSrc) {
    Copy-Item -Force -LiteralPath $rustChannelSrc -Destination (Join-Path $stage 'resources\config\rust-update-channel.json')
}
$appMarkerSrc = Join-Path $Workspace 'ci\app-package-marker.json'
if (Test-Path -LiteralPath $appMarkerSrc) {
    $appMarkerDir = Join-Path $stage 'resources\app'
    New-Item -ItemType Directory -Force -Path $appMarkerDir | Out-Null
    Copy-Item -Force -LiteralPath $appMarkerSrc -Destination (Join-Path $appMarkerDir 'package.json')
}
Set-Content -Path (Join-Path $stage 'VERSION.txt') -Value $Version -Encoding UTF8

# Generate build-manifest.json with exact file hashes
$files = Get-ChildItem -Path $stage -Recurse -File | Sort-Object FullName
$rows = foreach ($f in $files) {
    $rel = $f.FullName.Substring($stage.Length + 1).Replace('\', '/')
    [ordered]@{
        path   = $rel
        bytes  = $f.Length
        sha256 = (Get-FileHash -LiteralPath $f.FullName -Algorithm SHA256).Hash.ToLower()
    }
}
$manifest = [ordered]@{
    schemaVersion   = 1
    version         = $Version
    releaseLine     = 'standard'
    baselineVersion = '0.5.12'
    fileCount       = $rows.Count
    files           = $rows
}
$manifest | ConvertTo-Json -Depth 6 | Set-Content -Path (Join-Path $stage 'build-manifest.json') -Encoding UTF8
& (Join-Path $PSScriptRoot 'assert-standard.ps1') -Root $stage -Product

function Invoke-GuiVerify {
    param(
        [string]$ExePath,
        [string[]]$ArgList,
        [string]$Tag
    )
    $stdoutFile = Join-Path $outDir "$Tag.stdout.txt"
    $stderrFile = Join-Path $outDir "$Tag.stderr.txt"
    if (Test-Path -LiteralPath $stdoutFile) { Remove-Item -Force -LiteralPath $stdoutFile }
    if (Test-Path -LiteralPath $stderrFile) { Remove-Item -Force -LiteralPath $stderrFile }
    $proc = Start-Process -FilePath $ExePath -ArgumentList $ArgList -Wait -PassThru -WindowStyle Hidden `
        -RedirectStandardOutput $stdoutFile -RedirectStandardError $stderrFile
    if (Test-Path -LiteralPath $stdoutFile) {
        $txt = Get-Content -LiteralPath $stdoutFile -Raw -Encoding UTF8
        if ($txt) { Write-Host $txt }
    }
    if ($proc.ExitCode -ne 0) {
        if (Test-Path -LiteralPath $stderrFile) {
            $errTxt = Get-Content -LiteralPath $stderrFile -Raw -Encoding UTF8
            if ($errTxt) { Write-Host "::error::$errTxt" }
        }
        throw "$Tag failed with exit code $($proc.ExitCode)"
    }
}

# Verify embedded application icon resource exists in EXE (pure Win32 shell32, works in pwsh 7+)
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class PeIconProbe {
    [DllImport("shell32.dll", CharSet = CharSet.Unicode)]
    public static extern uint ExtractIconExW(string lpszFile, int nIconIndex, IntPtr[] phiconLarge, IntPtr[] phiconSmall, uint nIcons);
}
"@
$iconCount = [PeIconProbe]::ExtractIconExW($collectorExe, -1, $null, $null, 0)
if ($iconCount -lt 1) {
    throw "Embedded application icon missing in $collectorExe (ExtractIconExW returned $iconCount)"
}
Write-Host "Embedded EXE icon verified (group icon count=$iconCount)."

# Self-contained config and Direct2D headless UI verification
$env:YYSLS_RESOURCES_ROOT = Join-Path $stage 'resources'
Invoke-GuiVerify -ExePath $collectorExe -ArgList @('--verify-configs') -Tag 'verify-configs'
Invoke-GuiVerify -ExePath $collectorExe -ArgList @('--verify-ui', '--out', ('"' + $uiDir + '"')) -Tag 'verify-ui'

$expectedPngs = @(
    'main-dps.png',
    'main-dps-given-taken.png',
    'main-qi.png',
    'buff-unlocked.png',
    'buff-locked.png',
    'boss-hp-normal.png',
    'boss-hp-split.png',
    'buff-settings.png',
    'uploader-workbench.png',
    'home-overview.png',
    'home-history.png',
    'home-login.png',
    'home-reports.png',
    'home-detail.png',
    'home-settings.png'
)
foreach ($png in $expectedPngs) {
    $p = Join-Path $uiDir $png
    if (-not (Test-Path -LiteralPath $p) -or (Get-Item -LiteralPath $p).Length -lt 1000) {
        throw "Missing or empty UI preview PNG: $png"
    }
}

# Build an unsigned, disposable payload, covering every packaged file. Nothing
# from this directory is uploaded to the update service or to the artifact.
$cfg = Get-Content -LiteralPath (Join-Path $outDir 'verify-configs.stdout.txt') -Raw -Encoding UTF8 | ConvertFrom-Json
if (-not $cfg.passed -or $cfg.updateChannel -cne 'rust-standard') { throw 'Invalid native release config' }
$dryRun = Join-Path $outDir 'update-check'
& (Join-Path $PSScriptRoot 'build-rust-update-manifest.ps1') -ProductDir $stage -Version $cfg.appVersion -OutDir $dryRun
$payload = Get-Content -LiteralPath (Join-Path $dryRun 'manifest-payload.json') -Raw -Encoding UTF8 | ConvertFrom-Json
if ($payload.files.Count -ne $rows.Count + 1) { throw 'Incomplete incremental update coverage' }
Write-Host "UPDATE_MEMBERS=$($payload.files.Count)"

# Pack portable ZIP and SHA-256 checksum
$zipName = "YyslsLogs-$Version-win-x64.zip"
$zipPath = Join-Path $outDir $zipName
if (Test-Path -LiteralPath $zipPath) { throw 'ZIP already exists' }
Add-Type -AssemblyName System.IO.Compression.FileSystem
[System.IO.Compression.ZipFile]::CreateFromDirectory(
    $stage,
    $zipPath,
    [System.IO.Compression.CompressionLevel]::Optimal,
    $false
)
$zipHash = (Get-FileHash -LiteralPath $zipPath -Algorithm SHA256).Hash.ToLower()
"$zipHash  $zipName" | Set-Content -Path "$zipPath.sha256" -Encoding ASCII

$exeBytes = (Get-Item -LiteralPath $collectorExe).Length
$zipBytes = (Get-Item -LiteralPath $zipPath).Length
Write-Host "EXE_BYTES=$exeBytes"
Write-Host "PACKAGED=$zipName"
Write-Host "ZIP_BYTES=$zipBytes"
Write-Host "ZIP_SHA256=$zipHash"

if ($env:GITHUB_ENV) {
    "ZIP_PATH=$zipPath" | Out-File -FilePath $env:GITHUB_ENV -Append -Encoding utf8
    "SHA_PATH=$zipPath.sha256" | Out-File -FilePath $env:GITHUB_ENV -Append -Encoding utf8
    "ZIP_NAME=$zipName" | Out-File -FilePath $env:GITHUB_ENV -Append -Encoding utf8
}
