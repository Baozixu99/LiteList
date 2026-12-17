# Build a Windows x64 distribution from an explicit allowlist.
[CmdletBinding()]
param([switch]$Offline)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Invoke-LiteListCargo {
    & cargo @args
    if ($LASTEXITCODE -ne 0) { throw "Cargo failed: $args" }
}

Push-Location (Split-Path -Parent $PSScriptRoot)
try {
    $flags = @('--locked')
    if ($Offline) { $flags += '--offline' }
    $metadata = Invoke-LiteListCargo metadata --format-version 1 @flags | ConvertFrom-Json
    $app = $metadata.packages | Where-Object name -EQ 'litelist'
    $platform = 'x86_64-pc-windows-msvc'
    $stem = "LiteList-$($app.version)-windows-x64"
    $out = Join-Path (Get-Location) 'dist'
    $archive = Join-Path $out "$stem.zip"
    $stage = Join-Path $metadata.target_directory ("package-" + [guid]::NewGuid().ToString('N'))
    Invoke-LiteListCargo fmt --check
    Invoke-LiteListCargo clippy @flags --all-targets --all-features --target $platform '--' -D warnings
    Invoke-LiteListCargo test @flags --release --target $platform '--' --include-ignored
    Invoke-LiteListCargo build @flags --release --target $platform
    New-Item -ItemType Directory -Path $stage | Out-Null
    New-Item -ItemType Directory -Path $out -Force | Out-Null
    foreach ($name in 'LiteList.exe','LiteList-CLI.exe','LiteList-MCP.exe') {
        $exe = Join-Path $metadata.target_directory "$platform/release/$name"
        if ((Get-Item -LiteralPath $exe).VersionInfo.ProductVersion -ne $app.version) {
            throw "Missing or mismatched Windows version resource for $name"
        }
        Copy-Item -LiteralPath $exe -Destination (Join-Path $stage $name)
    }
    Copy-Item -LiteralPath 'README.md','LICENSE' -Destination $stage
    foreach ($folder in 'docs','examples') {
        New-Item -ItemType Directory -Path (Join-Path $stage $folder) | Out-Null
    }
    Copy-Item -LiteralPath 'docs/API.md' -Destination (Join-Path $stage 'docs')
    Copy-Item -LiteralPath 'examples/automation.py','examples/events.ps1' -Destination (Join-Path $stage 'examples')

    $notices = Join-Path $stage 'notices'
    New-Item -ItemType Directory -Path $notices | Out-Null
    foreach ($pkg in $metadata.packages | Where-Object name -NE 'litelist') {
        if ($pkg.license -notin 'MIT','MIT OR Apache-2.0','Unlicense OR MIT','(MIT OR Apache-2.0) AND Unicode-3.0') {
            throw "Review dependency notices for $($pkg.name)"
        }
        $source = Split-Path -Parent $pkg.manifest_path
        $label = "$($pkg.name)-$($pkg.version)"
        Copy-Item -LiteralPath (Join-Path $source 'LICENSE-MIT') -Destination (Join-Path $notices "$label-MIT.txt")
        if ($pkg.license.Contains('Unicode-3.0')) {
            Copy-Item -LiteralPath (Join-Path $source 'LICENSE-UNICODE') -Destination (Join-Path $notices "$label-Unicode.txt")
        }
    }
    $sysroot = & rustc --print sysroot
    $rustDoc = Join-Path $sysroot 'share/doc/rust'
    Copy-Item -LiteralPath (Join-Path $rustDoc 'COPYRIGHT-library.html') -Destination $notices
    Copy-Item -LiteralPath (Join-Path $rustDoc 'licenses') -Destination $notices -Recurse
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $built = "$stage.zip"
    [IO.Compression.ZipFile]::CreateFromDirectory($stage, $built)
    Copy-Item -LiteralPath $built -Destination $archive -Force
    $hash = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash.ToLowerInvariant()
    "$hash  $stem.zip" | Set-Content -LiteralPath "$archive.sha256" -Encoding ASCII
    Write-Output "$archive  SHA256 $hash"
} finally {
    Pop-Location
}
