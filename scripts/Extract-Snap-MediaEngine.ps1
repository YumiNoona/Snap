$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.IO.Compression.FileSystem
$archive = [IO.Compression.ZipFile]::OpenRead($env:SNAP_ENGINE_ARCHIVE)
try {
    foreach ($name in @('ffmpeg.exe', 'ffprobe.exe', 'LICENSE')) {
        $entry = $archive.Entries | Where-Object {
            $_.FullName.EndsWith("/bin/$name") -or ($name -eq 'LICENSE' -and $_.FullName.EndsWith('/LICENSE'))
        } | Select-Object -First 1
        if (!$entry -or $entry.Length -gt 200MB) { throw "Invalid recording engine archive entry: $name" }
        [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, (Join-Path $env:SNAP_ENGINE_DESTINATION $name), $true)
    }
} finally { $archive.Dispose() }
