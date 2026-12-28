<#
.SYNOPSIS
    Builds an isolated Rust standard-line incremental update payload (`yysls-rust-update-v1`)
    from a packaged `YyslsLogs-<ver>-win-x64` directory.
.DESCRIPTION
    Compresses every allowed Rust file (燕云 Logs.exe, yylogs上传器.exe, VERSION.txt, build-manifest.json,
    and resources/config|evidence|sample|logo.ico) into `<gz_sha256>.gz` blobs and writes
    `manifest-payload.json`. If `-PrivateKeyPem` is supplied (and `node` is available),
    also produces the Ed25519-signed `manifest.json` envelope ready for `/api/rust-updates/`.
#>
param(
    [Parameter(Mandatory = $true)]
    [string]$ProductDir,

    [Parameter(Mandatory = $true)]
    [string]$Version,

    [string]$OutDir = "",
    [string]$Title = "",
    [string[]]$Notes = @(),
    [string]$BlobsBaseUrl = "https://yylogs.dreemurr.net/api/rust-updates/blobs/",
    [string]$FullDownloadUrl = "",
    [string[]]$RemovedPaths = @(),
    [string]$PrivateKeyPem = ""
)

$ErrorActionPreference = 'Stop'

$root = (Resolve-Path -LiteralPath $ProductDir).Path
& (Join-Path $PSScriptRoot 'assert-standard.ps1') -Root $root -Product
# Portable archive labels can carry a suffix. The client accepts three
# numeric components for an update target and compares them to the binary.
$marker = Get-Content -LiteralPath (Join-Path $root 'resources/app/package.json') -Raw -Encoding UTF8 | ConvertFrom-Json
$label = (Get-Content -LiteralPath (Join-Path $root 'VERSION.txt') -Raw -Encoding UTF8).Trim()
if ($Version -notmatch '^[0-9]+\.[0-9]+\.[0-9]+$' -or $Version -cne $marker.version -or
    ($label -split '-', 2)[0] -cne $Version) {
    throw 'Use the exact numeric product version for updates, without the archive label suffix'
}
if ($PrivateKeyPem -and -not (Test-Path -LiteralPath $PrivateKeyPem -PathType Leaf)) {
    throw 'The selected signing key does not exist'
}
if (-not $OutDir) {
    $OutDir = Join-Path (Split-Path -Parent $root) "rust-update-$Version"
}
if (-not $Title) {
    $Title = "燕云 Logs Rust v$Version 增量更新"
}

$blobsDir = Join-Path $OutDir 'blobs'
if (Test-Path -LiteralPath $OutDir) { throw 'Select a fresh update output directory.' }
New-Item -ItemType Directory -Force -Path $blobsDir | Out-Null

$allowedTop = @('燕云 Logs.exe', 'yylogs上传器.exe', 'VERSION.txt', 'build-manifest.json')
$allowedResDirs = @('config', 'evidence', 'sample')
$forbiddenResExt = @('.exe', '.dll', '.sys', '.ps1', '.bat', '.cmd', '.vbs', '.js', '.cjs', '.mjs', '.py', '.sqlite', '.pcap', '.pcapng', '.yylogs', '.key', '.pem')

function Test-AllowedRustRelPath([string]$rel) {
    if ([string]::IsNullOrWhiteSpace($rel) -or $rel.Length -gt 240 -or $rel -match '[\\:\x00-\x1F<>"|?*]|\.private\.') {
        return $false
    }
    $parts = $rel.Split('/')
    foreach ($segment in $parts) {
        if (-not $segment -or $segment -match '[ .]$|^(node_modules|runtime|__pycache__|tide-forecast\.json)$|^commander(\.|$)|-callouts\.json$') {
            return $false
        }
    }
    if ($parts.Count -eq 1) {
        return $allowedTop -ccontains $parts[0]
    }
    if ($parts[0] -cne 'resources') { return $false }
    $base = $parts[$parts.Count - 1].ToLowerInvariant()
    foreach ($ext in $forbiddenResExt) {
        if ($base.EndsWith($ext)) { return $false }
    }
    if ($parts.Count -eq 2) {
        return $base -eq 'logo.ico'
    }
    if ($rel -cin @('resources/app/package.json','resources/app/assets/logo.ico',
            'resources/app/assets/logo.png','resources/package-generator/upload-client.json')) {
        return $true
    }
    return $allowedResDirs -ccontains $parts[1]
}

$files = Get-ChildItem -LiteralPath $root -Recurse -File -Force | Sort-Object FullName
$specs = @()
foreach ($f in $files) {
    $rel = $f.FullName.Substring($root.Length + 1).Replace('\', '/')
    if (-not (Test-AllowedRustRelPath $rel)) {
        throw "Unsupported file in the Rust product: $rel"
    }
    $rawBytes = [System.IO.File]::ReadAllBytes($f.FullName)
    $rawHash = (Get-FileHash -LiteralPath $f.FullName -Algorithm SHA256).Hash.ToLowerInvariant()

    $ms = New-Object System.IO.MemoryStream
    $gz = New-Object System.IO.Compression.GZipStream($ms, [System.IO.Compression.CompressionLevel]::Optimal, $true)
    $gz.Write($rawBytes, 0, $rawBytes.Length)
    $gz.Dispose()
    $gzBytes = $ms.ToArray()
    $ms.Dispose()

    $shaObj = [System.Security.Cryptography.SHA256]::Create()
    $gzHash = ([BitConverter]::ToString($shaObj.ComputeHash($gzBytes))).Replace('-', '').ToLowerInvariant()
    $shaObj.Dispose()

    $blobPath = Join-Path $blobsDir "$gzHash.gz"
    if (-not (Test-Path -LiteralPath $blobPath)) {
        [System.IO.File]::WriteAllBytes($blobPath, $gzBytes)
    }
    $specs += [ordered]@{
        path     = $rel
        bytes    = $rawBytes.Length
        sha256   = $rawHash
        gzBytes  = $gzBytes.Length
        gzSha256 = $gzHash
    }
}

$names = @{}
foreach ($spec in $specs) { $names[$spec.path] = $true }
foreach ($path in $RemovedPaths) {
    if (-not (Test-AllowedRustRelPath $path) -or $names.ContainsKey($path) -or
        $allowedTop -contains $path -or $path -in @('resources/app/package.json',
            'resources/config/rust-update-channel.json','resources/package-generator/upload-client.json')) {
        throw "Invalid or conflicting removal: $path"
    }
    $names[$path] = $true
}

$manifest = [ordered]@{
    schemaVersion   = 1
    channel         = 'rust-standard'
    version         = $Version
    publishedAt     = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ss.fffZ")
    title           = $Title
    notes           = $Notes
    files           = $specs
    removedPaths    = $RemovedPaths
    fileBaseUrl     = $BlobsBaseUrl
}
if ($FullDownloadUrl) {
    $manifest['fullDownloadUrl'] = $FullDownloadUrl
}

$payloadJson = $manifest | ConvertTo-Json -Depth 6 -Compress
$payloadPath = Join-Path $OutDir 'manifest-payload.json'
[System.IO.File]::WriteAllText($payloadPath, $payloadJson, (New-Object System.Text.UTF8Encoding($false)))

Write-Host "Rust update payload written: $payloadPath ($($specs.Count) files, domain=yysls-rust-update-v1)"

if ($PrivateKeyPem -and (Test-Path -LiteralPath $PrivateKeyPem)) {
    $nodeCmd = Get-Command node -ErrorAction SilentlyContinue
    if (-not $nodeCmd) {
        throw "Node.js is required to sign Ed25519 envelope when -PrivateKeyPem is specified."
    }
    $signJs = @"
const fs = require('node:fs');
const crypto = require('node:crypto');
const domain = 'yysls-rust-update-v1';
const payload = fs.readFileSync(process.argv[1], 'utf8');
const key = fs.readFileSync(process.argv[2], 'utf8');
const sig = crypto.sign(null, Buffer.from(domain + '\n' + payload, 'utf8'), key).toString('base64');
const env = { schemaVersion: 1, domain, payload, signature: sig };
fs.writeFileSync(process.argv[3], JSON.stringify(env, null, 2) + '\n', 'utf8');
"@
    $envPath = Join-Path $OutDir 'manifest.json'
    & $nodeCmd.Source -e $signJs $payloadPath $PrivateKeyPem $envPath
    if ($LASTEXITCODE -ne 0) { throw "Failed to sign Rust update manifest" }
    Write-Host "Signed Ed25519 envelope written: $envPath"
}
