# Run in a second PowerShell window before or during "npm run tauri dev".
# Stop with Ctrl+C. Each sample is flushed to the CSV, even if Keeper crashes.
[CmdletBinding()]
param(
    [ValidateRange(1, 3600)]
    [int]$IntervalSeconds = 10,
    [ValidateRange(0, 2147483647)]
    [int]$Samples = 0
)

$ErrorActionPreference = 'Stop'
$directory = Join-Path (Split-Path -Parent $PSScriptRoot) 'logs'
[void](New-Item -ItemType Directory -Force -Path $directory)
$path = Join-Path $directory ("keeper-memory-{0}-{1}.csv" -f (Get-Date -Format 'yyyyMMdd-HHmmss'), $PID)
Write-Host "Saving samples to $path (Ctrl+C to stop)"
$csvOptions = @{}
if ($PSVersionTable.PSVersion.Major -lt 6) { $csvOptions.NoTypeInformation = $true }

function Get-PrivateMiB([string[]]$Names) {
    $sum = Get-Process -Name $Names -ErrorAction SilentlyContinue |
        Measure-Object -Property PrivateMemorySize64 -Sum
    return [math]::Round($sum.Sum / 1MB)
}

for ($i = 0; $Samples -eq 0 -or $i -lt $Samples; $i++) {
    $memory = Get-CimInstance -ClassName Win32_PerfFormattedData_PerfOS_Memory
    $sample = [pscustomobject]@{
        Timestamp = (Get-Date).ToString('o')
        CommittedMiB = [math]::Round($memory.CommittedBytes / 1MB)
        CommitLimitMiB = [math]::Round($memory.CommitLimit / 1MB)
        CommitFreeMiB = [math]::Round(($memory.CommitLimit - $memory.CommittedBytes) / 1MB)
        AvailableRamMiB = $memory.AvailableMBytes
        KeeperPrivateMiB = Get-PrivateMiB 'keeper-app'
        WslPrivateMiB = Get-PrivateMiB 'vmmemWSL'
        # System-wide totals. Other applications may use the same browser engines.
        AllWebView2PrivateMiB = Get-PrivateMiB 'msedgewebview2'
        AllBrowsersPrivateMiB = Get-PrivateMiB @('chrome', 'msedge')
    }
    $sample | Export-Csv -LiteralPath $path -Append -Encoding UTF8 @csvOptions
    $sample
    if ($Samples -eq 0 -or $i + 1 -lt $Samples) { Start-Sleep -Seconds $IntervalSeconds }
}
