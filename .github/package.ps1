$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
Set-Location -LiteralPath (Join-Path $PSScriptRoot '..')

$sources = (New-Item -ItemType Directory -Path '.build/release-src' -Force).FullName
$release = (New-Item -ItemType Directory -Path 'release' -Force).FullName
$bundle = (New-Item -ItemType Directory -Path (Join-Path $sources '.build') -Force).FullName
$cargoConfig = (New-Item -ItemType Directory -Path (Join-Path $sources '.cargo') -Force).FullName

git archive --format=zip -o .build/gptswap-src.zip HEAD
Expand-Archive -LiteralPath '.build/gptswap-src.zip' -DestinationPath $sources -Force
foreach ($dependency in 'raven', 'vulkan-headers') {
    git -C ".build/$dependency" archive --format=zip --output="$PWD/.build/$dependency-src.zip" HEAD
    Expand-Archive -LiteralPath ".build/$dependency-src.zip" -DestinationPath (Join-Path $bundle $dependency) -Force
}
git -C .build/raven rev-parse HEAD | Set-Content -LiteralPath (Join-Path $bundle 'raven/.gptswap-revision')

cargo vendor --locked --versioned-dirs (Join-Path $sources 'vendor') |
    ForEach-Object { $_ -replace '^directory = .*$', 'directory = "vendor"' } |
    Set-Content -LiteralPath (Join-Path $cargoConfig 'config.toml')

$rustNotices = (New-Item -ItemType Directory -Path 'dist/licenses/Rust' -Force).FullName
foreach ($crate in Get-ChildItem -LiteralPath (Join-Path $sources 'vendor') -Directory) {
    $notices = Get-ChildItem -LiteralPath $crate.FullName -File |
        Where-Object Name -Match '^(LICENSE|COPYING|COPYRIGHT|NOTICE)'
    if ($notices) {
        $destination = New-Item -ItemType Directory -Path (Join-Path $rustNotices $crate.Name) -Force
        $notices | Copy-Item -Destination $destination.FullName -Force
    }
}
Copy-Item -LiteralPath '.build/vulkan-headers/LICENSE.md' -Destination 'dist/licenses/Vulkan-Headers.LICENSE.md'
Copy-Item -LiteralPath '.build/vulkan-headers/LICENSES' -Destination 'dist/licenses/Vulkan-Headers' -Recurse -Force
Compress-Archive -LiteralPath 'dist/GPTSwap.exe', 'dist/LICENSE', 'dist/licenses' -DestinationPath (Join-Path $release 'GPTSwap-windows-x64.zip') -Force
tar.exe -a -cf (Join-Path $release 'GPTSwap-source.zip') -C $sources .
