# The merge check's Windows step on its host (scripts/lib/fleet-gate.sh windows submits it): runs
# scripts/lib/windows-job.sh under Git Bash (by name, Windows finds WSL's bash.exe first).
#
#   powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File scripts/lib/windows-job.ps1 TREE [TIER]
#
# TIER: the tier windows-job.sh runs (NRESE_WINDOWS_TIER), `windows` by default. An argument, not
# the job's environment: the fleet keys a job's measured memory by its steps, and the stack tier's
# release build peaks above the Windows part's (scripts/lib/fleet-gate.sh).
# Exit: windows-job.sh's; 3 when there is no Git Bash (no verdict).
param([Parameter(Mandatory = $true)][string]$Tree, [string]$Tier = 'windows')
$env:NRESE_WINDOWS_TIER = $Tier

$git = Get-Command git.exe -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
$roots = @('C:/Program Files/Git')
if ($git) { $roots = @(Split-Path (Split-Path $git.Source)) + $roots }
$bash = $roots | ForEach-Object { "$_/bin/bash.exe"; "$_/usr/bin/bash.exe" } |
    Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
if (-not $bash) { Write-Output 'windows-job: no Git Bash on this host (WSL''s bash is not the Windows test host)'; exit 3 }
$env:PATH = (Join-Path $env:USERPROFILE '.cargo/bin') + ';' + (Split-Path $bash) + ';' +
    (Join-Path (Split-Path (Split-Path $bash)) 'usr/bin') + ';' + $env:PATH
& $bash --noprofile --norc 'scripts/lib/windows-job.sh' $Tree
exit $LASTEXITCODE
