param(
    [string] $TargetDir = 'target',
    [switch] $Test
)

$buildArgs = @('--target-dir', $TargetDir)
if ($Test) {
    $buildArgs += '--test'
}
& (Join-Path $PSScriptRoot 'build.cmd') @buildArgs
exit $LASTEXITCODE
