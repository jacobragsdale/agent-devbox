<#
.SYNOPSIS
Removes the agent-devbox OpenCode profile that install.ps1 merged, and nothing else.

.DESCRIPTION
Removes mcp.servers.agent-devbox, agents.devbox-builder and the block of policy statements the profile
appended. Restores default_agent and share to the values recorded before the first install, but only
where they still hold the profile's values. Removes $schema only if install.ps1 added it and nothing else
is left. Deletes opencode.json only if install.ps1 created it and it is now empty.

The previous file is copied to opencode.json.bak-<timestamp> first. Without the state file the script
removes the profile's keys and the profile's statement block as written in deploy/opencode/opencode.json,
and leaves default_agent and share alone unless they hold the profile's values.

For Machine scope the script first checks %ProgramData%\opencode the way install.ps1 does (links, owners,
permissions, unexpected names) and stops with an error, changing nothing, if anything is wrong. It never
takes ownership of an item it did not create. The folder permissions that install.ps1 set are left in
place: they are OpenCode's recommended hardening for managed configuration and do not depend on this
profile.

.PARAMETER Scope
Machine (default) or User. Use the same scope as the install.

.PARAMETER TargetDirectory
The directory given to install.ps1 -TargetDirectory, if one was used.
#>
[CmdletBinding(SupportsShouldProcess = $true)]
param(
    [ValidateSet('Machine', 'User')]
    [string]$Scope = 'Machine',
    [string]$TargetDirectory
)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'profile-lib.ps1')

$directory = Get-ProfileTargetDirectory -Scope $Scope -TargetDirectory $TargetDirectory
$configPath = Join-Path $directory $script:ConfigFileName
$statePath = Join-Path $directory $script:StateFileName
$manageAcl = ($Scope -eq 'Machine' -and -not $TargetDirectory)
$whatIf = -not $PSCmdlet.ShouldProcess($configPath, 'Remove the agent-devbox OpenCode profile')

$approved = @()
if ($manageAcl) {
    if (-not (Test-IsAdministrator)) { throw 'Scope Machine needs an elevated PowerShell.' }
    $approved = @(Get-RecordedApprovedItems -StatePath $statePath)
    Assert-ManagedDirectory -Directory $directory -ApprovedItem $approved -Stage 'Before changing anything'
}

$state = Read-JsonObjectFile $statePath
if ($null -ne $state -and [string](Get-JsonProperty $state 'profile') -ne $script:StateProfileId) {
    throw "$statePath was not written by install.ps1."
}
$config = Read-JsonObjectFile $configPath
if ($null -eq $config) {
    Write-Note "$configPath does not exist. Nothing to remove."
    if ($null -ne $state -and -not $whatIf) { Remove-Item -LiteralPath $statePath -Force }
    return
}

$profileObject = Read-JsonObjectFile (Join-Path $PSScriptRoot 'opencode.json')
if ($null -ne $state) {
    $block = New-ItemList (Get-JsonProperty $state 'policies')
} else {
    Write-Warn "No state file at $statePath. Removing the profile as written in deploy/opencode/opencode.json."
    $block = Get-ProfileBlock $profileObject @() @()
}

$changes = New-Object System.Collections.ArrayList

$policies = New-ItemList (Get-JsonProperty $config 'policies')
$removed = Remove-StatementBlock $policies $block
if ($removed -gt 0) { [void]$changes.Add("removed $removed policy statements") }
if ($removed -ne $block.Count) {
    Write-Warn "Found $removed of the $($block.Count) profile statements. Review the remaining policies by hand."
}
if ($policies.Count -eq 0) {
    Remove-JsonProperty $config 'policies'
} else {
    Set-JsonProperty $config 'policies' ([object[]]$policies.ToArray())
}

$mcp = Get-JsonProperty $config 'mcp'
$servers = Get-JsonProperty $mcp 'servers'
if (Test-JsonProperty $servers $script:ServerName) {
    Remove-JsonProperty $servers $script:ServerName
    [void]$changes.Add("removed mcp.servers.$($script:ServerName)")
}
if ($null -ne $servers -and (Get-JsonPropertyCount $servers) -eq 0) { Remove-JsonProperty $mcp 'servers' }
if ($null -ne $mcp -and (Get-JsonPropertyCount $mcp) -eq 0) { Remove-JsonProperty $config 'mcp' }

$agents = Get-JsonProperty $config 'agents'
if (Test-JsonProperty $agents $script:AgentName) {
    Remove-JsonProperty $agents $script:AgentName
    [void]$changes.Add("removed agents.$($script:AgentName)")
}
if ($null -ne $agents -and (Get-JsonPropertyCount $agents) -eq 0) { Remove-JsonProperty $config 'agents' }

$stateScalars = Get-JsonProperty $state 'scalars'
foreach ($key in $script:ScalarKeys) {
    $entry = Get-JsonProperty $stateScalars $key
    $ours = Get-JsonProperty $profileObject $key
    if ($null -ne $entry) { $ours = Get-JsonProperty $entry 'value' }
    if (-not (Test-JsonProperty $config $key)) { continue }
    $current = Get-JsonProperty $config $key
    if ([string]$current -cne [string]$ours) {
        Write-Warn "$key is '$current', not the profile's '$ours'. Left alone."
        continue
    }
    if ($null -ne $entry -and [bool](Get-JsonProperty $entry 'hadPrevious')) {
        $previous = Get-JsonProperty $entry 'previous'
        Set-JsonProperty $config $key $previous
        [void]$changes.Add("restored $key to '$previous'")
    } else {
        Remove-JsonProperty $config $key
        [void]$changes.Add("removed $key")
    }
}

$createdFile = $false
if ($null -ne $state) {
    $createdFile = [bool](Get-JsonProperty $state 'createdFile')
    if ([bool](Get-JsonProperty $state 'addedSchema') -and (Get-JsonPropertyCount $config) -eq 1 -and (Test-JsonProperty $config '$schema')) {
        Remove-JsonProperty $config '$schema'
    }
}
$deleteFile = $createdFile -and (Get-JsonPropertyCount $config) -eq 0
$text = ConvertTo-JsonText $config

if ($whatIf) {
    if ($deleteFile) { Write-Note "Would delete $configPath (install.ps1 created it and nothing else is left)." }
    else { Write-Note "Would write ${configPath}:"; Write-Output $text }
    foreach ($c in $changes) { Write-Note "  $c" }
    return
}

$stamp = (Get-Date).ToString('yyyyMMdd-HHmmss')
$backup = Backup-ConfigFile -Path $configPath -Stamp $stamp
if ($deleteFile) {
    Remove-Item -LiteralPath $configPath -Force
    Write-Note "Deleted $configPath (install.ps1 created it and nothing else is left)."
} else {
    Write-TextFileAtomic -Path $configPath -Text $text
    if ($manageAcl) { Reset-ManagedFileAcl -Path $configPath }
    Write-Note "Wrote $configPath"
}
if ($manageAcl -and $backup) { Reset-ManagedFileAcl -Path $backup }
if ($null -ne $state) { Remove-Item -LiteralPath $statePath -Force }
if ($manageAcl) { Assert-ManagedDirectory -Directory $directory -ApprovedItem $approved -Stage 'After writing (the profile was removed)' }
foreach ($c in $changes) { Write-Note "  $c" }
if ($backup) { Write-Note "Previous file kept as $backup" }
Write-Note 'Next: run "opencode service restart" as each user.'
