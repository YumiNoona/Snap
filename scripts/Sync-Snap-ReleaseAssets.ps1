param([string]$Version = '', [string]$Repository = 'YumiNoona/Snap', [switch]$Apply)
$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path $PSScriptRoot -Parent
if (!$Version) { $Version = (Get-Content -LiteralPath (Join-Path $projectRoot 'package.json') -Raw | ConvertFrom-Json).version }
if ($Version -notmatch '^\d+\.\d+\.\d+(?:-[A-Za-z0-9.-]+)?$' -or $Repository -notmatch '^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$') { throw 'Invalid release version or repository.' }
$tag = "v$Version"
function Get-Release {
    $json = & gh api "repos/$Repository/releases/tags/$tag"
    if ($LASTEXITCODE -ne 0) { throw 'Release lookup failed.' }
    return $json | ConvertFrom-Json
}
$release = Get-Release
if ($release.draft) { throw 'Wait until release publication has finished.' }
$keep = @("Snap_${Version}_x64-setup.exe", "Snap_${Version}_x64.exe", "Snap_Editor_${Version}_x64.exe", 'latest.json')
foreach ($name in $keep) {
    if (@($release.assets | Where-Object name -eq $name).Count -ne 1) { throw "Required release asset is missing: $name" }
}
$obsolete = @($release.assets | Where-Object { $_.name -notin $keep })
$escapedVersion = [regex]::Escape($Version)
foreach ($asset in $obsolete) {
    if ($asset.name -notmatch "^Snap_(?:Recorder_|Editor_)?${escapedVersion}_x64(?:-setup|_en-US)?\.(?:exe(?:\.sha256|\.sig)?|msi(?:\.sig)?)$") {
        throw "Unexpected asset requires review: $($asset.name)"
    }
}
# Preserve a reviewable record before changing release metadata or assets.
$backup = Join-Path $projectRoot ".cache/release-layout-$Version"
[IO.Directory]::CreateDirectory($backup) | Out-Null
$releaseBackup = Join-Path $backup 'release-before.json'
if (!(Test-Path -LiteralPath $releaseBackup)) { $release | ConvertTo-Json -Depth 30 | Set-Content -LiteralPath $releaseBackup -Encoding utf8 }
$manifestAsset = $release.assets | Where-Object name -eq 'latest.json'
$manifestText = & gh api $manifestAsset.url -H 'Accept: application/octet-stream'
if ($LASTEXITCODE -ne 0) { throw 'Updater manifest download failed.' }
$manifestBackup = Join-Path $backup 'latest-before.json'
if (!(Test-Path -LiteralPath $manifestBackup)) { $manifestText | Set-Content -LiteralPath $manifestBackup -Encoding utf8 }
$manifest = $manifestText | ConvertFrom-Json
$manifest.notes = $manifest.notes.Replace('Three standalone editions: full Snap, Snap Recorder and Snap Editor.', 'Snap installer includes recording and editing, plus standalone Snap and Editor-only EXEs.')
$installer = $release.assets | Where-Object name -eq "Snap_${Version}_x64-setup.exe"
$defaultUpdate = $manifest.platforms.'windows-x86_64'
if ($manifest.version -ne $Version -or $defaultUpdate.url -notin @($installer.url, $installer.browser_download_url) -or $defaultUpdate.signature.Length -lt 80) {
    throw 'Updater does not point to the retained signed installer. Nothing was removed.'
}
Write-Host 'Keep: Snap installer, standalone Snap, standalone Snap Editor, latest.json.'
foreach ($asset in $obsolete) { Write-Host "Remove: $($asset.name)" }
if (!$Apply) { Write-Host 'Preview only. Pass -Apply to update the release.'; return }

# The signature lives inside latest.json; separate .sig downloads are redundant.
# Remove platform entries for installers that will no longer be downloadable.
foreach ($property in @($manifest.platforms.PSObject.Properties)) {
    if ($property.Value.url -notin @($installer.url, $installer.browser_download_url)) {
        $manifest.platforms.PSObject.Properties.Remove($property.Name)
    }
}
$manifestPath = Join-Path $backup 'latest.json'
[IO.File]::WriteAllText($manifestPath, ($manifest | ConvertTo-Json -Depth 20), (New-Object Text.UTF8Encoding($false)))
& gh release upload $tag $manifestPath --repo $Repository --clobber
if ($LASTEXITCODE -ne 0) { throw 'Updater manifest upload failed. No other assets were removed.' }
foreach ($asset in $obsolete) {
    & gh api --method DELETE "repos/$Repository/releases/assets/$($asset.id)"
    if ($LASTEXITCODE -ne 0) { throw "Could not remove obsolete asset: $($asset.name)" }
}
$after = Get-Release
if ($after.assets.Count -ne $keep.Count) { throw 'The release still contains unexpected assets.' }
foreach ($name in $keep) {
    $asset = $after.assets | Where-Object name -eq $name
    if (!$asset) { throw "Release verification failed: $name" }
    if ($name -ne 'latest.json') {
        $before = $release.assets | Where-Object name -eq $name
        if ($asset.id -ne $before.id -or $asset.digest -ne $before.digest) { throw "Retained download changed: $name" }
    }
}
Write-Host "Verified compact release: $($after.html_url)"
