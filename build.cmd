@echo off
setlocal EnableExtensions DisableDelayedExpansion
pushd "%~dp0" || exit /b 1

set "target_dir=target"
set "run_tests="
:options
if "%~1"=="" goto setup
if /i "%~1"=="--test" (
    set "run_tests=1"
    shift
    goto options
)
if /i "%~1"=="--target-dir" if not "%~2"=="" (
    set "target_dir=%~2"
    shift
    shift
    goto options
)
echo Usage: build.cmd [--test] [--target-dir PATH] >&2
goto failed

:setup
set "raven=.build\raven"
set "revision=dd4e0aa06095bb30d72ed4a6aa0ac0143b2216b6"
if exist "%raven%\.gptswap-revision" (
    findstr /x /l /c:"%revision%" "%raven%\.gptswap-revision" >nul || (
        echo The bundled Raven revision does not match build.cmd. >&2
        goto failed
    )
    goto build
)
if not exist "%raven%\.git" (
    git clone --filter=blob:none --no-checkout https://github.com/oscar-soirey/Raven.git "%raven%" || goto failed
)
set "raven_head="
for /f %%H in ('git -C .build/raven rev-parse --verify HEAD') do set "raven_head=%%H"
if exist "%raven%\bindings\rust\Cargo.toml" if "%raven_head%"=="%revision%" goto build
git -C "%raven%" fetch --depth 1 origin "%revision%" || goto failed
git -C "%raven%" checkout --detach "%revision%" || goto failed

:build
set "cmake=cmake.exe"
set "portable=.build\tools\cmake-3.31.8-windows-x86_64\bin\cmake.exe"
if exist "%portable%" set "cmake=%portable%"
set "native=.build\native"
set "vulkan_options="
if exist ".build\vulkan-headers\include\vulkan\vulkan.h" set vulkan_options="-DRAVEN_VULKAN_INCLUDE_DIR=%CD%\.build\vulkan-headers\include"
"%cmake%" -S "%raven%" -B "%native%" -G "Visual Studio 17 2022" -A x64 ^
    -DRAVEN_BUILD_EXAMPLES=OFF -DRAVEN_BUILD_TOOLS=OFF -DRAVEN_BUILD_TESTS=OFF ^
    -DRAVEN_BACKEND_VULKAN=ON -DRAVEN_BUILD_WEB=OFF -DRAVEN_WITH_STB_IMAGE=OFF ^
    -DRAVEN_WITH_SVG=OFF "-DCMAKE_C_FLAGS_MINSIZEREL=/O1 /Ob1 /DNDEBUG /Gy /Gw" %vulkan_options% || goto failed
"%cmake%" --build "%native%" --config MinSizeRel --target raven --parallel || goto failed

set "RAVEN_LIB_DIR=%CD%\%native%\MinSizeRel"
set "RAVEN_STATIC=1"
if defined run_tests (
    cargo fmt --check --package gptswap || goto failed
    cargo test --locked --target-dir "%target_dir%" || goto failed
)
cargo build --release --locked --target-dir "%target_dir%" || goto failed
if not exist "dist\licenses\Raven\" mkdir "dist\licenses\Raven" || goto failed
copy /y "%target_dir%\release\gptswap.exe" "dist\GPTSwap.exe" >nul || goto failed
copy /y "LICENSE" "dist\LICENSE" >nul || goto failed
for %%F in (LICENSE NOTICE THIRD_PARTY.md) do (
    copy /y "%raven%\%%F" "dist\licenses\Raven\" >nul || goto failed
)
for %%C in (stb lucide roboto roboto-mono) do (
    copy /y "%raven%\third_party\%%C\LICENSE" "dist\licenses\Raven\%%C.LICENSE" >nul || goto failed
)
echo Built dist\GPTSwap.exe
popd
exit /b 0

:failed
popd
exit /b 1
