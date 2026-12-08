[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidatePattern('^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$')]
    [string] $Version,

    [Parameter(Mandatory = $true)]
    [string] $MihomoExecutable,

    [Parameter(Mandatory = $true)]
    [string] $MihomoLicense,

    [Parameter(Mandatory = $true)]
    [string] $OutputDirectory
)

$ErrorActionPreference = 'Stop'
$repositoryRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))

$arguments = @(
    '--version', $Version,
    '--rid', 'win-x64',
    '--mihomo', ([IO.Path]::GetFullPath($MihomoExecutable)),
    '--mihomo-license', ([IO.Path]::GetFullPath($MihomoLicense)),
    '--output', ([IO.Path]::GetFullPath($OutputDirectory))
)
& node (Join-Path $repositoryRoot 'scripts\stage-release.mjs') @arguments
if ($LASTEXITCODE -ne 0) {
    throw "Windows Tauri resource staging failed with exit code $LASTEXITCODE"
}

Write-Output "Windows Tauri resources staged at $([IO.Path]::GetFullPath($OutputDirectory))"
