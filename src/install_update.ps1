$ErrorActionPreference = 'Stop'
$target = $env:GPTSWAP_UPDATE_TARGET
$stage = $env:GPTSWAP_UPDATE_STAGE
$next = Join-Path $stage 'next.exe'
$previous = Join-Path $stage 'previous.exe'
$parentProcess = $null
$guard = $null
$installed = $false
$stopped = $false
$keepBackup = $false

function Start-GPTSwap {
    Start-Process -FilePath $target -WorkingDirectory ([IO.Path]::GetDirectoryName($target))
}

try {
    $guard = [Threading.Mutex]::new($false, 'Local\GPTSwap')
    try {
        $parentProcess = [Diagnostics.Process]::GetProcessById([int]$env:GPTSWAP_UPDATE_PARENT)
    } catch [ArgumentException] {
        # GPTSwap may have finished shutting down before PowerShell started.
    }
    if ($parentProcess -and -not $parentProcess.WaitForExit(60000)) {
        throw 'GPTSwap did not exit in time.'
    }
    $stopped = $true
    if ((Get-FileHash -LiteralPath $next -Algorithm SHA256).Hash -ine $env:GPTSWAP_UPDATE_SHA256) {
        throw 'The new executable failed its SHA-256 check.'
    }

    # The paths are on the same volume. Keep a backup before replacing the executable.
    [IO.File]::Copy($target, $previous)
    [IO.File]::Replace($next, $target, [NullString]::Value, $true)
    $installed = $true
    $guard.Dispose()
    $guard = $null
    Start-GPTSwap
} catch {
    $message = $_.Exception.Message
    try {
        if ([IO.File]::Exists($previous)) {
            if (-not [IO.File]::Exists($target)) {
                [IO.File]::Move($previous, $target)
            } elseif ($installed) {
                [IO.File]::Replace($previous, $target, [NullString]::Value, $true)
            }
        }
    } catch {
        $keepBackup = $true
        $message += "`nBackup: $previous"
    }
    if ($guard) {
        $guard.Dispose()
        $guard = $null
    }
    if ($stopped -and [IO.File]::Exists($target)) {
        try { Start-GPTSwap } catch { $message += "`n" + $_.Exception.Message }
    }
    Add-Type -AssemblyName System.Windows.Forms
    [void][Windows.Forms.MessageBox]::Show($message, 'GPTSwap update')
} finally {
    if ($guard) { $guard.Dispose() }
    if ($parentProcess) { $parentProcess.Dispose() }
    if (-not $keepBackup) {
        try {
            [IO.File]::Delete($next)
            [IO.File]::Delete($previous)
            [IO.Directory]::Delete($stage)
        } catch [IO.IOException] {
            # A cleanup failure does not affect the installed app.
        }
    }
}
