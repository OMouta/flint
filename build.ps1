#!/usr/bin/env pwsh
<#
.SYNOPSIS
    Single entry point for building, linting, and testing Flint.

.DESCRIPTION
    Flint spans three toolchains (Rust core, C# WinUI UI, TypeScript SDK/CLI). This script is
    the one command that covers all of them, so running it locally shows the same result CI
    reports. CI calls this rather than duplicating the steps.

.PARAMETER Task
    build   compile every toolchain (default)
    lint    formatting and static analysis
    test    unit tests
    all     lint, build, then test

.EXAMPLE
    ./build.ps1
    ./build.ps1 -Task all
#>
[CmdletBinding()]
param(
    [ValidateSet("build", "lint", "test", "all")]
    [string]$Task = "build"
)

$ErrorActionPreference = "Stop"
$root = $PSScriptRoot
$solution = Join-Path $root "desktop/Flint.slnx"

function Invoke-Step {
    param([string]$Name, [scriptblock]$Body)

    Write-Host "`n=== $Name ===" -ForegroundColor Cyan
    & $Body
    if ($LASTEXITCODE -ne 0) {
        throw "$Name failed with exit code $LASTEXITCODE"
    }
}

function Invoke-Build {
    Invoke-Step "rust: build" { cargo build --workspace --locked }
    Invoke-Step "dotnet: build" { dotnet build $solution }
    Invoke-Step "typescript: build" { pnpm -r build }
}

function Invoke-Lint {
    Invoke-Step "rust: fmt" { cargo fmt --all --check }
    Invoke-Step "rust: clippy" { cargo clippy --workspace --all-targets --locked -- -D warnings }
    # The C# build already treats warnings as errors, so analyzers run as part of the build.
    Invoke-Step "typescript: prettier" { pnpm format:check }
    Invoke-Step "typescript: eslint" { pnpm lint }
    Invoke-Step "typescript: typecheck" { pnpm typecheck }
}

function Invoke-Test {
    Invoke-Step "rust: test" { cargo test --workspace --locked }

    # dotnet test fails on a solution with no test project, so only run it once one exists.
    $testProjects = Get-ChildItem -Path (Join-Path $root "desktop") -Filter "*.Tests.csproj" -Recurse -ErrorAction SilentlyContinue
    if ($testProjects) {
        Invoke-Step "dotnet: test" { dotnet test $solution }
    }
    else {
        Write-Host "`n=== dotnet: test (skipped, no test projects) ===" -ForegroundColor DarkGray
    }
}

switch ($Task) {
    "build" { Invoke-Build }
    "lint" { Invoke-Lint }
    "test" { Invoke-Test }
    "all" { Invoke-Lint; Invoke-Build; Invoke-Test }
}

Write-Host "`nOK" -ForegroundColor Green
