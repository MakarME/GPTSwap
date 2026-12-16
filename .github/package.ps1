$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
Set-Location -LiteralPath (Join-Path $PSScriptRoot '..')

$root = (Get-Location).Path
$metadata = cargo metadata --locked --format-version 1 | ConvertFrom-Json
$ravenPackage = $metadata.packages | Where-Object name -eq 'gptswap-raven'
$build = cargo build --release --locked --message-format=json-render-diagnostics |
    ForEach-Object { ConvertFrom-Json -InputObject $_ } |
    Where-Object reason -eq 'build-script-executed' |
    Where-Object package_id -eq $ravenPackage.id
$out = $build.out_dir
if (-not $out) { throw 'Cargo did not report the Raven build output.' }

$raven = Join-Path $out 'raven'
$vulkan = Join-Path $out 'vulkan-headers'
$ravenNotices = (New-Item -ItemType Directory -Path 'dist/licenses/Raven' -Force).FullName
Copy-Item -LiteralPath (Join-Path $metadata.target_directory 'release/gptswap.exe') -Destination 'dist/GPTSwap.exe' -Force
Copy-Item -LiteralPath 'LICENSE' -Destination 'dist/LICENSE' -Force
Copy-Item -LiteralPath (Join-Path $raven 'LICENSE'), (Join-Path $raven 'NOTICE'), (Join-Path $raven 'THIRD_PARTY.md') -Destination $ravenNotices -Force
foreach ($component in 'stb', 'lucide', 'roboto', 'roboto-mono') {
    Copy-Item -LiteralPath (Join-Path $raven "third_party/$component/LICENSE") -Destination (Join-Path $ravenNotices "$component.LICENSE") -Force
}
if ($env:GITHUB_REF_TYPE -ne 'tag') { return }

$sources = (New-Item -ItemType Directory -Path '.build/release-src' -Force).FullName
$release = (New-Item -ItemType Directory -Path 'release' -Force).FullName
$bundle = (New-Item -ItemType Directory -Path (Join-Path $sources '.build') -Force).FullName
$cargoConfig = (New-Item -ItemType Directory -Path (Join-Path $sources '.cargo') -Force).FullName

git archive --format=zip -o .build/gptswap-src.zip HEAD
Expand-Archive -LiteralPath '.build/gptswap-src.zip' -DestinationPath $sources -Force
foreach ($checkout in $raven, $vulkan) {
    $dependency = Split-Path -Leaf $checkout
    $sourceArchive = Join-Path $root ".build/$dependency-src.zip"
    $destination = Join-Path $bundle $dependency
    git -C $checkout archive --format=zip --output=$sourceArchive HEAD
    Expand-Archive -LiteralPath $sourceArchive -DestinationPath $destination -Force
    Copy-Item -LiteralPath (Join-Path $checkout '.gptswap-revision') -Destination $destination
}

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
Copy-Item -LiteralPath (Join-Path $vulkan 'LICENSE.md') -Destination 'dist/licenses/Vulkan-Headers.LICENSE.md'
Copy-Item -LiteralPath (Join-Path $vulkan 'LICENSES') -Destination 'dist/licenses/Vulkan-Headers' -Recurse -Force
Compress-Archive -LiteralPath 'dist/GPTSwap.exe', 'dist/LICENSE', 'dist/licenses' -DestinationPath (Join-Path $release 'GPTSwap-windows-x64.zip') -Force
tar.exe -a -cf (Join-Path $release 'GPTSwap-source.zip') -C $sources .
