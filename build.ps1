param(
    [string] $TargetDir = 'target',
    [switch] $Test
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
Set-Location -LiteralPath $PSScriptRoot

$revision = 'dd4e0aa06095bb30d72ed4a6aa0ac0143b2216b6'
$raven = Join-Path $PSScriptRoot '.build/raven'
$bundledRevision = Join-Path $raven '.gptswap-revision'
if (Test-Path -LiteralPath $bundledRevision) {
    if ((Get-Content -LiteralPath $bundledRevision -Raw).Trim() -ne $revision) {
        throw 'The bundled Raven revision does not match build.ps1.'
    }
} else {
    if (-not (Test-Path -LiteralPath (Join-Path $raven '.git'))) {
        New-Item -ItemType Directory -Force -Path '.build' | Out-Null
        git clone --filter=blob:none --no-checkout https://github.com/oscar-soirey/Raven.git $raven
    }
    if (-not (Test-Path -LiteralPath (Join-Path $raven 'bindings/rust/Cargo.toml')) -or
        (git -C $raven rev-parse --verify HEAD) -ne $revision) {
        git -C $raven fetch --depth 1 origin $revision
        git -C $raven checkout --detach $revision
    }
}

$portable = Join-Path $PSScriptRoot '.build/tools/cmake-3.31.8-windows-x86_64/bin/cmake.exe'
$cmake = if (Test-Path -LiteralPath $portable) { $portable } else { (Get-Command cmake.exe).Source }
$native = Join-Path $PSScriptRoot '.build/native'
$vulkanHeaders = Join-Path $PSScriptRoot '.build/vulkan-headers/include'
$vulkanOptions = @(
    if (Test-Path -LiteralPath $vulkanHeaders) {
        "-DRAVEN_VULKAN_INCLUDE_DIR=$vulkanHeaders"
    }
)
& $cmake -S $raven -B $native -G 'Visual Studio 17 2022' -A x64 `
    -DRAVEN_BUILD_EXAMPLES=OFF -DRAVEN_BUILD_TOOLS=OFF -DRAVEN_BUILD_TESTS=OFF `
    -DRAVEN_BACKEND_VULKAN=ON -DRAVEN_BUILD_WEB=OFF -DRAVEN_WITH_STB_IMAGE=OFF `
    -DRAVEN_WITH_SVG=OFF '-DCMAKE_C_FLAGS_MINSIZEREL=/O1 /Ob1 /DNDEBUG /Gy /Gw' @vulkanOptions
& $cmake --build $native --config MinSizeRel --target raven --parallel

$env:RAVEN_LIB_DIR = Join-Path $native 'MinSizeRel'
$env:RAVEN_STATIC = '1'
if ($Test) {
    cargo fmt --check --package gptswap
    cargo test --locked --target-dir $TargetDir
}
cargo build --release --locked --target-dir $TargetDir
New-Item -ItemType Directory -Force -Path dist | Out-Null
Copy-Item -LiteralPath (Join-Path $TargetDir 'release/gptswap.exe') -Destination 'dist/GPTSwap.exe' -Force
Copy-Item -LiteralPath 'LICENSE' -Destination 'dist/LICENSE' -Force
$ravenNotices = New-Item -ItemType Directory -Path 'dist/licenses/Raven' -Force
Copy-Item -LiteralPath (Join-Path $raven 'LICENSE'),(Join-Path $raven 'NOTICE'),(Join-Path $raven 'THIRD_PARTY.md') -Destination $ravenNotices.FullName -Force
foreach ($component in 'stb', 'lucide', 'roboto', 'roboto-mono') {
    Copy-Item -LiteralPath (Join-Path $raven "third_party/$component/LICENSE") -Destination (Join-Path $ravenNotices.FullName "$component.LICENSE") -Force
}
