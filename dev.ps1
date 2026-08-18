#!/usr/bin/env pwsh
<#
.SYNOPSIS
    Runs the Flint core and the palette UI together, with interleaved output.

.DESCRIPTION
    Flint is two processes. Starting them by hand every time is tedious and easy to get wrong,
    so this does it: builds both, launches both, prefixes and colours their output, and shuts
    the pair down together on Ctrl+C.

    It runs against an isolated profile under .dev/, on its own named pipe. That means a dev
    session never fights an installed Flint for the pipe or the global shortcut, and its
    database and logs can be deleted without touching real data.

.PARAMETER Release
    Build and run release binaries. Debug builds are noticeably slower to show the palette, so
    use this when looking at latency.

.PARAMETER NoBuild
    Skip building and run whatever is already compiled.

.PARAMETER Clean
    Delete the dev profile first, for a first-run experience.

.PARAMETER Hotkey
    Shortcut the dev core registers. Defaults to something that will not collide with an
    installed Flint or with Ctrl+Space in your editor.

.PARAMETER LogLevel
    Value for FLINT_LOG, e.g. info, debug, or flint_core::ipc=trace.

.EXAMPLE
    ./dev.ps1
    ./dev.ps1 -Release -Hotkey "Ctrl+Space"
    ./dev.ps1 -NoBuild -LogLevel trace
#>
[CmdletBinding()]
param(
    [switch]$Release,
    [switch]$NoBuild,
    [switch]$Clean,
    [string]$Hotkey = "Ctrl+Alt+Space",
    [string]$LogLevel = "debug"
)

$ErrorActionPreference = "Stop"
$root = $PSScriptRoot
$configuration = if ($Release) { "Release" } else { "Debug" }

# Isolated so a dev run cannot corrupt or collide with a real install.
$dataDir = Join-Path $root ".dev/data"
$pipeName = "flint-dev"
# Built from a character rather than written literally: a pipe path is nothing but backslashes,
# and they are the first thing any tool in the chain mangles.
$slash = [string][char]92
$pipePath = $slash + $slash + "." + $slash + "pipe" + $slash + $pipeName

# Line prefixes are separated from the text by a character no log line will contain.
$separator = [char]0x1F

function Write-Banner {
    param([string]$Text)
    Write-Host "  $Text" -ForegroundColor DarkGray
}

if ($Clean -and (Test-Path $dataDir)) {
    Remove-Item -Recurse -Force $dataDir
    Write-Banner "removed the dev profile"
}

New-Item -ItemType Directory -Force -Path $dataDir | Out-Null

if (-not $NoBuild) {
    Write-Host "`nbuilding..." -ForegroundColor Cyan

    if ($Release) { cargo build --workspace --release } else { cargo build --workspace }
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

    dotnet build (Join-Path $root "desktop/Flint.slnx") -c $configuration --nologo -v quiet
    if ($LASTEXITCODE -ne 0) { throw "dotnet build failed" }
}

$coreExe = Join-Path $root "target/$($configuration.ToLowerInvariant())/flint-core.exe"
if (-not (Test-Path $coreExe)) {
    throw "flint-core.exe is missing at $coreExe. Run without -NoBuild."
}

# Located by search rather than by a hard-coded path, so a target-framework bump does not
# silently break this script.
$uiExe = Get-ChildItem -Path (Join-Path $root "desktop/Flint.App/bin/$configuration") `
    -Filter "Flint.App.exe" -Recurse -ErrorAction SilentlyContinue |
    Select-Object -First 1 -ExpandProperty FullName

if (-not $uiExe) {
    throw "Flint.App.exe is missing under desktop/Flint.App/bin/$configuration. Run without -NoBuild."
}

$queue = [System.Collections.Concurrent.ConcurrentQueue[string]]::new()
$children = @()
$subscriptions = @()

function Start-Child {
    param([string]$Name, [string]$Path)

    $info = [System.Diagnostics.ProcessStartInfo]::new($Path)
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.WorkingDirectory = $root

    $info.Environment["FLINT_DATA_DIR"] = $dataDir
    $info.Environment["FLINT_PIPE_NAME"] = $pipePath
    $info.Environment["FLINT_HOTKEY"] = $Hotkey
    $info.Environment["FLINT_LOG"] = $LogLevel

    $process = [System.Diagnostics.Process]::new()
    $process.StartInfo = $info

    # Output arrives on a background thread. Queueing it and printing from the main loop keeps
    # the two streams from interleaving mid-line.
    $pump = {
        $line = $EventArgs.Data
        if (-not [string]::IsNullOrEmpty($line)) {
            $Event.MessageData.Queue.Enqueue($Event.MessageData.Name + $Event.MessageData.Sep + $line)
        }
    }

    $state = @{ Queue = $queue; Name = $Name; Sep = $separator }
    $script:subscriptions += Register-ObjectEvent -InputObject $process -EventName OutputDataReceived -Action $pump -MessageData $state
    $script:subscriptions += Register-ObjectEvent -InputObject $process -EventName ErrorDataReceived -Action $pump -MessageData $state

    [void]$process.Start()
    $process.BeginOutputReadLine()
    $process.BeginErrorReadLine()

    return [pscustomobject]@{ Name = $Name; Process = $process }
}

function Write-Line {
    param([string]$Entry)

    $parts = $Entry.Split($separator, 2)
    $name = $parts[0]
    $text = if ($parts.Count -gt 1) { $parts[1] } else { "" }

    $colour = if ($name -eq "core") { [ConsoleColor]::Magenta } else { [ConsoleColor]::Cyan }
    Write-Host ("{0,-5} | " -f $name) -ForegroundColor $colour -NoNewline
    Write-Host $text
}

function Stop-Children {
    foreach ($child in $script:children) {
        if ($child.Process -and -not $child.Process.HasExited) {
            try { $child.Process.Kill($true) } catch { }
        }
    }

    foreach ($subscription in $script:subscriptions) {
        Unregister-Event -SubscriptionId $subscription.Id -ErrorAction SilentlyContinue
    }
}

Write-Host "`nflint dev" -ForegroundColor Green
Write-Banner "profile   $dataDir"
Write-Banner "pipe      $pipePath"
Write-Banner "hotkey    $Hotkey"
Write-Banner "build     $configuration"
Write-Host "`n  Ctrl+C stops both.`n" -ForegroundColor DarkGray

try {
    # The core first: the UI reconnects on its own, but starting in this order means the first
    # thing in the log is a successful connection rather than a retry.
    $children += Start-Child -Name "core" -Path $coreExe
    Start-Sleep -Milliseconds 400
    $children += Start-Child -Name "app" -Path $uiExe

    while ($true) {
        $line = $null
        while ($queue.TryDequeue([ref]$line)) { Write-Line $line }

        $dead = $children | Where-Object { $_.Process.HasExited } | Select-Object -First 1
        if ($dead) {
            # One half of a two-process app is not a working app, so the pair goes down
            # together rather than leaving a confusing half-running state.
            Write-Host "`n  $($dead.Name) exited with code $($dead.Process.ExitCode); stopping the other" `
                -ForegroundColor Yellow
            break
        }

        Start-Sleep -Milliseconds 50
    }
}
finally {
    Stop-Children

    # Drain whatever the children said on their way out.
    $line = $null
    while ($queue.TryDequeue([ref]$line)) { Write-Line $line }

    Write-Host "  stopped`n" -ForegroundColor DarkGray
}
