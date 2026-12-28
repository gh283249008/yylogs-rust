param(
    [Parameter(Mandatory = $true)][string]$Root,
    [switch]$Product
)
$ErrorActionPreference = 'Stop'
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
    $ciPath = Join-Path $Root 'ci\rust-update-channel.json'
    $ci = Get-Content -LiteralPath $ciPath -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($ci.channel -cne 'rust-standard' -or $ci.domain -cne 'yysls-rust-update-v1') {
        throw 'Rust build channel must be rust-standard'
    }
}
$channel = Get-Content -LiteralPath $configPath -Raw -Encoding UTF8 | ConvertFrom-Json
if ($channel.channel -cne 'rust-standard' -or $channel.domain -cne 'yysls-rust-update-v1') {
    throw 'Unexpected Rust product update channel'
}
foreach ($item in Get-ChildItem -LiteralPath $resources -Force -Recurse) {
    if ($item.Name -match '^(commander(\.|$)|tide-forecast\.json$)|-callouts\.json$') {
        throw "Unexpected resource on the standard release line: $($item.Name)"
    }
}
