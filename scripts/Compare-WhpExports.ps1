#Requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$OpenVmm,
    [Parameter(Mandatory)][string]$Crosvm,
    [string]$ReadObj = "llvm-readobj.exe"
)

$ErrorActionPreference = "Stop"
if (-not $IsWindows -or -not [Environment]::Is64BitProcess) {
    throw "Run this script in 64-bit Windows PowerShell 7 or newer."
}

function Get-WhpExportNames([string]$Library) {
    $path = Join-Path ([Environment]::SystemDirectory) $Library
    $listing = & $ReadObj --coff-exports $path
    if ($LASTEXITCODE -ne 0) { throw "Cannot inspect $path" }
    $names = @($listing | ForEach-Object {
        if ($_ -cmatch '^\s*Name: (WHv\w+)') { $Matches[1] }
    })
    if (!$names.Count) { throw "No WHP exports parsed for $Library" }
    $names
}

$platform = @(Get-WhpExportNames "WinHvPlatform.dll")
$emulation = @(Get-WhpExportNames "WinHvEmulation.dll")
function Get-WhpCoverage([string]$Group, [string[]]$Names) {
    $symbols = @($Names | Sort-Object -Unique)
    if (!$symbols.Count) { throw "No references found for $Group" }
    $missing = @($symbols | Where-Object {
        if ($_ -clike "WHvEmulator*") { $_ -cnotin $emulation }
        else { $_ -cnotin $platform }
    })
    [pscustomobject]@{
        Group = $Group
        Total = $symbols.Count
        Present = $symbols.Count - $missing.Count
        Missing = $missing
    }
}

$definition = Get-Content -LiteralPath (Join-Path $OpenVmm "vm/whp/WinHvPlatform.def") -Raw
$api = Get-Content -LiteralPath (Join-Path $OpenVmm "vm/whp/src/api.rs") -Raw
$parts = $api -split 'pal::delayload!'
if ($parts.Count -ne 2) { throw "Unexpected OpenVMM delay import layout" }
$fixed = [regex]::Matches($definition, '(?m)^\s*(WHv\w+)') | ForEach-Object { $_.Groups[1].Value }
$optional = [regex]::Matches($parts[1], 'fn (WHv\w+)') | ForEach-Object { $_.Groups[1].Value }
$files = @("hypervisor/src/whpx.rs", "hypervisor/src/whpx/vm.rs", "hypervisor/src/whpx/vcpu.rs")
$calls = foreach ($file in $files) {
    $source = Get-Content -LiteralPath (Join-Path $Crosvm $file) -Raw
    [regex]::Matches($source, '\b(WHv\w+)\(') | ForEach-Object { $_.Groups[1].Value }
}
# These groups have different scopes. No count implies guest compatibility.
Get-WhpCoverage "OpenVMM .def" $fixed
Get-WhpCoverage "OpenVMM delay declarations" $optional
Get-WhpCoverage "crosvm WHPX call sites (3 files)" $calls
