param(
    [Parameter(Mandatory = $true)][string]$Root,
    [switch]$Product
)
$ErrorActionPreference = 'Stop'
$Root = (Resolve-Path -LiteralPath $Root).Path
$configPath = Join-Path $Root 'resources\config\rust-update-channel.json'
$resources = Join-Path $Root 'resources'
if (-not (Test-Path -LiteralPath $resources -PathType Container)) {
    throw "Missing Rust resources directory: $resources"
}
if ($Product) {
    $manifest = Get-Content -LiteralPath (Join-Path $Root 'build-manifest.json') -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($manifest.releaseLine -cne 'standard' -or $manifest.commanderParity) {
        throw 'Only standard Rust products may be included in this feed.'
    }
    $listed = @($manifest.files)
    if ($listed.Count -ne $manifest.fileCount -or $listed.Count -lt 1) {
        throw 'Invalid product file list'
    }
    if ($manifest.schemaVersion -ne 1 -or $manifest.baselineVersion -cne '0.5.12') {
        throw 'Unexpected portable manifest version or baseline'
    }
    foreach ($required in @('燕云 Logs.exe','yylogs上传器.exe','VERSION.txt','resources/app/package.json',
            'resources/config/rust-update-channel.json','resources/package-generator/upload-client.json')) {
        if ($listed.path -cnotcontains $required) { throw "Missing required file: $required" }
    }
    if ((Get-Content -LiteralPath (Join-Path $Root 'VERSION.txt') -Raw -Encoding UTF8).Trim() -cne $manifest.version) {
        throw 'Product version label does not match the build manifest'
    }
    $actual = @(Get-ChildItem -LiteralPath $Root -File -Recurse -Force)
    if ($actual.Count -ne $listed.Count + 1) { throw 'Unlisted product files' }
    $byPath = @{}
    foreach ($item in $listed) {
        if (-not $item.path -or $byPath.ContainsKey($item.path)) { throw 'Invalid manifest path' }
        $byPath[$item.path] = $item
    }
    foreach ($file in $actual) {
        $rel = [IO.Path]::GetRelativePath($Root, $file.FullName).Replace('\', '/')
        if ($rel -eq 'build-manifest.json') { continue }
        $item = $byPath[$rel]
        if (-not $item -or $item.bytes -ne $file.Length -or
            $item.sha256 -ne (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash) {
            throw "File is not in the selected product: $rel"
        }
    }
} else {
    $source = Join-Path $Root 'crates'
    if (-not (Test-Path -LiteralPath $source -PathType Container)) { throw 'Missing Rust source tree' }
    if (Test-Path -LiteralPath (Join-Path $Root 'ci/commander-configs')) { throw 'Unexpected bundled callout configuration' }
    foreach ($file in Get-ChildItem -LiteralPath $source -File -Force -Recurse -Filter '*.rs') {
        if ($file.Name -match '^(commander(_proj|_settings)?|tts_sapi|caption_overlay)\.rs$' -or
            (Select-String -LiteralPath $file.FullName -Pattern '\b(mod\s+|::)(commander(_proj|_settings)?|tts_sapi|caption_overlay)\b|::(commander(_proj|_settings)?|tts_sapi|caption_overlay)\b' -Quiet)) {
            throw "Unexpected module on the standard release line: $($file.Name)"
        }
    }
    $ciPath = Join-Path $Root 'ci\rust-update-channel.json'
    $ci = Get-Content -LiteralPath $ciPath -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($ci.channel -cne 'rust-standard' -or $ci.domain -cne 'yysls-rust-update-v1') {
        throw 'Rust build channel must be rust-standard'
    }
}
$channel = Get-Content -LiteralPath $configPath -Raw -Encoding UTF8 | ConvertFrom-Json
if ($channel.schemaVersion -ne 1 -or $channel.channel -cne 'rust-standard' -or $channel.domain -cne 'yysls-rust-update-v1') {
    throw 'Unexpected Rust product update channel'
}
foreach ($item in Get-ChildItem -LiteralPath $resources -Force -Recurse) {
    if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw "Invalid linked resource: $($item.Name)"
    }
    if ($item.Name -match '^(commander(\.|$)|tide-forecast\.json$)|-callouts\.json$') {
        throw "Unexpected resource on the standard release line: $($item.Name)"
    }
}
