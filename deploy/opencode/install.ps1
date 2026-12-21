<#
.SYNOPSIS
Installs the agent-devbox OpenCode profile: the agent-devbox MCP server, the devbox-builder agent and the
policies that turn off local file changes and every shell command.

.DESCRIPTION
Merges deploy/opencode/opencode.json into an existing OpenCode configuration file without touching
unrelated settings. Only these keys are written:

  mcp.servers.agent-devbox     replaced as a whole
  agents.devbox-builder        replaced as a whole
  default_agent, share         set; the previous values are recorded for uninstall.ps1
  policies                     the profile's statements appended as one block at the end
  $schema                      added only when absent

The previous file is copied to opencode.json.bak-<timestamp> and the new file replaces it in one step.
What was added is recorded in agent-devbox-opencode.state.json next to the file. Running the script
again replaces the earlier block instead of adding a second one.

Scope Machine (default) writes %ProgramData%\opencode\opencode.json, OpenCode's system configuration,
which outranks user and project configuration. It needs an elevated PowerShell, because the folder must
be owned by Administrators and read-only for users: by default any user can add files under
C:\ProgramData, and OpenCode loads an opencode.jsonc or plugins folder placed there as managed
configuration. Before reading anything in the folder the script:

  1. stops if the folder exists and is a link or is not owned by an administrator;
  2. creates it if absent and gives it to Administrators;
  3. cuts inheritance and grants SYSTEM and Administrators full control and Users read and execute;
  4. checks every item in and below the folder: no links, owned by an administrator, no allow entry that
     lets anyone else change it, and only the names this script writes or names given with -ApprovedItem.

Any problem stops the script with an error (exit code 1 from powershell -File) and a list. It never takes
ownership of an item it did not create. The same check runs again after writing.

If -CommandPath is not given, Machine scope registers the absolute path of agent-devbox found on PATH,
and stops if there is none.

Scope User writes ~/.config/opencode/opencode.json for the current user without elevation. Its policies
still outrank project files, but the user can edit or delete it, a connected OpenCode Console workspace
outranks it, and a project file can replace the agent-devbox server entry. Use it for lab tests only.

See docs/opencode.md.

.PARAMETER Scope
Machine (default) or User.

.PARAMETER TargetDirectory
Write to this directory instead of the scope's directory. No ownership or permission changes are made.
For tests on a disposable profile.

.PARAMETER CommandPath
Absolute path of the signed agent-devbox executable to register. Without it, Machine and User scope
register the absolute path PowerShell finds on PATH (User scope keeps the bare name if there is none).
A bare name would depend on each user's PATH, and OpenCode's process launcher may look in the folder a chat
starts in first. PORT: the approved install path on the desktop image.

.PARAMETER ApprovedItem
Top-level names in %ProgramData%\opencode that an administrator has reviewed and approved, such as
opencode.jsonc or skills. Each must still be owned by an administrator and not changeable by anyone else.
Recorded in the state file for later runs, verify.ps1 and uninstall.ps1.

.PARAMETER AllowMcpServer
Names of other approved MCP servers. The profile denies every MCP server except agent-devbox; each name
given here is allowed again after that statement.

.PARAMETER AllowPlugin
Package names or absolute paths of approved OpenCode plugins. The profile denies every plugin otherwise.

.EXAMPLE
powershell -NoProfile -File .\install.ps1
Installs the machine profile from an elevated Windows PowerShell.

.EXAMPLE
powershell -NoProfile -File .\install.ps1 -Scope User -WhatIf
Shows the merged user configuration without writing it.
#>
[CmdletBinding(SupportsShouldProcess = $true)]
param(
    [ValidateSet('Machine', 'User')]
    [string]$Scope = 'Machine',
    [string]$TargetDirectory,
    [string]$CommandPath,
    [string[]]$AllowMcpServer = @(),
    [string[]]$AllowPlugin = @(),
    [string[]]$ApprovedItem = @()
)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'profile-lib.ps1')

foreach ($name in @($AllowMcpServer) + @($AllowPlugin)) {
    if ([string]::IsNullOrWhiteSpace($name) -or $name.Contains('*') -or $name.Contains('?')) {
        throw "Allowed MCP server and plugin names must be exact names without wildcards: '$name'."
    }
}
if ($AllowMcpServer -contains $script:ServerName) {
    throw "$($script:ServerName) is already allowed by the profile."
}
if ($CommandPath) {
    if (-not [IO.Path]::IsPathRooted($CommandPath)) { throw "-CommandPath must be an absolute path: $CommandPath" }
    if (-not (Test-Path -LiteralPath $CommandPath -PathType Leaf)) { throw "-CommandPath does not exist: $CommandPath" }
}

$directory = Get-ProfileTargetDirectory -Scope $Scope -TargetDirectory $TargetDirectory
$configPath = Join-Path $directory $script:ConfigFileName
$statePath = Join-Path $directory $script:StateFileName
$manageAcl = ($Scope -eq 'Machine' -and -not $TargetDirectory)
$whatIf = -not $PSCmdlet.ShouldProcess($configPath, 'Merge the agent-devbox OpenCode profile')

if (-not $CommandPath -and -not $TargetDirectory) {
    $CommandPath = Resolve-AgentDevboxCommand
    if ($CommandPath) {
        Write-Note "Registering agent-devbox at $CommandPath (pass -CommandPath to choose another)."
    } elseif ($Scope -eq 'Machine') {
        throw 'agent-devbox is not on PATH. Install the signed CLI first, or pass -CommandPath with its absolute path.'
    } else {
        Write-Warn 'agent-devbox is not on PATH. Registering the bare name; OpenCode will look it up when it starts the server.'
    }
}

foreach ($name in $ApprovedItem) {
    if ([string]::IsNullOrWhiteSpace($name) -or $name.IndexOfAny([char[]]'*?\/') -ge 0) {
        throw "-ApprovedItem takes exact top-level names without wildcards or folders: '$name'."
    }
}
$approved = @($ApprovedItem)

if ($manageAcl) {
    if (-not (Test-IsWindows)) { throw 'Scope Machine is for Windows. Use -TargetDirectory for a test elsewhere.' }
    if (-not (Test-IsAdministrator)) {
        throw 'Scope Machine needs an elevated PowerShell, because %ProgramData%\opencode must be owned by Administrators and read-only for users. For a lab test without elevation use -Scope User (weaker; see docs/opencode.md).'
    }
    $approved = @(@($approved) + @(Get-RecordedApprovedItems -StatePath $statePath) | Select-Object -Unique)
    if ($whatIf) {
        $problems = Get-ManagedDirectoryProblems -Directory $directory -ApprovedItem $approved -OwnerOnly
        foreach ($p in $problems) { Write-Warn "Would stop on: $p" }
    } else {
        Protect-ManagedDirectory -Directory $directory
        Assert-ManagedDirectory -Directory $directory -ApprovedItem $approved -Stage 'Before writing'
    }
}

$profilePath = Join-Path $PSScriptRoot 'opencode.json'
$profileObject = Read-JsonObjectFile $profilePath
if ($null -eq $profileObject) { throw "Profile not found: $profilePath" }

$config = Read-JsonObjectFile $configPath
$createdFile = $false
if ($null -eq $config) { $config = New-JsonObject; $createdFile = $true }

$state = Read-JsonObjectFile $statePath
if ($null -ne $state -and [string](Get-JsonProperty $state 'profile') -ne $script:StateProfileId) {
    throw "$statePath was not written by this script."
}
if ($null -ne $state) { $createdFile = [bool](Get-JsonProperty $state 'createdFile') }

# Policies: drop the block an earlier run added, then append the current block at the end.
$policies = New-ItemList (Get-JsonProperty $config 'policies')
if ($null -ne $state) {
    $previousBlock = New-ItemList (Get-JsonProperty $state 'policies')
    $removed = Remove-StatementBlock $policies $previousBlock
    if ($removed -ne $previousBlock.Count) {
        Write-Warn "Found $removed of the $($previousBlock.Count) statements an earlier run added. Someone edited the policies; review them."
    }
}
$block = Get-ProfileBlock $profileObject $AllowMcpServer $AllowPlugin
$overridden = New-Object System.Collections.ArrayList
foreach ($statement in $policies) {
    $action = [string](Get-JsonProperty $statement 'action')
    if ((Get-JsonProperty $statement 'effect') -ne 'allow' -or @('tool.use', 'mcp.use', 'plugin.use', 'websearch.use') -notcontains $action) { continue }
    $reallowed = $false
    foreach ($ours in $block) { if (Test-StatementEqual $statement $ours) { $reallowed = $true; break } }
    if (-not $reallowed) { [void]$overridden.Add((Format-Statement $statement)) }
}
foreach ($statement in $block) { [void]$policies.Add($statement) }
Set-JsonProperty $config 'policies' ([object[]]$policies.ToArray())

# MCP server: the whole entry is ours.
$mcp = Get-JsonProperty $config 'mcp'
if ($null -eq $mcp) { $mcp = New-JsonObject; Set-JsonProperty $config 'mcp' $mcp }
if (Test-JsonProperty $mcp $script:ServerName) {
    Write-Warn "mcp.$($script:ServerName) uses the V1 layout. It is left alone; the V2 entry under mcp.servers takes precedence."
}
$servers = Get-JsonProperty $mcp 'servers'
if ($null -eq $servers) { $servers = New-JsonObject; Set-JsonProperty $mcp 'servers' $servers }
$server = Get-JsonProperty (Get-JsonProperty (Get-JsonProperty $profileObject 'mcp') 'servers') $script:ServerName
if ($CommandPath) { Set-JsonProperty $server 'command' ([object[]]@($CommandPath, 'mcp')) }
if ((Test-JsonProperty $servers $script:ServerName) -and $null -eq $state) {
    Write-Warn "mcp.servers.$($script:ServerName) already existed and is replaced."
}
Set-JsonProperty $servers $script:ServerName $server

# Agent: the whole entry is ours.
$agents = Get-JsonProperty $config 'agents'
if ($null -eq $agents) { $agents = New-JsonObject; Set-JsonProperty $config 'agents' $agents }
if ((Test-JsonProperty $agents $script:AgentName) -and $null -eq $state) {
    Write-Warn "agents.$($script:AgentName) already existed and is replaced."
}
Set-JsonProperty $agents $script:AgentName (Get-JsonProperty (Get-JsonProperty $profileObject 'agents') $script:AgentName)

# Scalars: keep the value from before the first install so uninstall can restore it.
$scalars = New-JsonObject
$stateScalars = Get-JsonProperty $state 'scalars'
foreach ($key in $script:ScalarKeys) {
    $ours = Get-JsonProperty $profileObject $key
    $entry = Get-JsonProperty $stateScalars $key
    if ($null -eq $entry) {
        $hadPrevious = Test-JsonProperty $config $key
        $previous = $null
        if ($hadPrevious) {
            $previous = Get-JsonProperty $config $key
            if ([string]$previous -cne [string]$ours) {
                Write-Warn "$key was '$previous' and is set to '$ours'. uninstall.ps1 restores '$previous'."
            }
        }
        $entry = New-Object PSObject -Property ([ordered]@{ hadPrevious = $hadPrevious; previous = $previous; value = $ours })
    } else {
        Set-JsonProperty $entry 'value' $ours
    }
    Set-JsonProperty $scalars $key $entry
    Set-JsonProperty $config $key $ours
}

$addedSchema = [bool](Get-JsonProperty $state 'addedSchema')
if (-not (Test-JsonProperty $config '$schema')) {
    Set-JsonProperty $config '$schema' (Get-JsonProperty $profileObject '$schema')
    $addedSchema = $true
}

$text = ConvertTo-JsonText $config
$null = ConvertFrom-Json -InputObject $text

$stateObject = New-Object PSObject -Property ([ordered]@{
    profile     = $script:StateProfileId
    installedAt = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
    target      = $configPath
    createdFile = $createdFile
    addedSchema = $addedSchema
    scalars     = $scalars
    keys        = [object[]]@("mcp.servers.$($script:ServerName)", "agents.$($script:AgentName)")
    policies    = [object[]]$block.ToArray()
    approvedItems = [object[]]@($approved)
})
$stateText = ConvertTo-JsonText $stateObject

if ($whatIf) {
    Write-Note "Would write ${configPath}:"
    Write-Output $text
    return
}

if (-not (Test-Path -LiteralPath $directory)) {
    $null = New-Item -ItemType Directory -Path $directory
}
$stamp = (Get-Date).ToString('yyyyMMdd-HHmmss')
$backup = Backup-ConfigFile -Path $configPath -Stamp $stamp
Write-TextFileAtomic -Path $configPath -Text $text
Write-TextFileAtomic -Path $statePath -Text $stateText
if ($manageAcl) {
    Reset-ManagedFileAcl -Path $configPath
    Reset-ManagedFileAcl -Path $statePath
    if ($backup) { Reset-ManagedFileAcl -Path $backup }
    Assert-ManagedDirectory -Directory $directory -ApprovedItem $approved -Stage 'After writing (the profile was written)'
}

Write-Note "Wrote $configPath"
if ($backup) { Write-Note "Previous file kept as $backup" }
Write-Note "Recorded the profile's keys in $statePath"
if ($overridden.Count -gt 0) {
    Write-Warn 'These earlier allow statements in the same file now come before the profile''s denies, and the last matching statement wins:'
    foreach ($line in $overridden) { Write-Warn "  $line" }
    Write-Warn 'Re-run with -AllowMcpServer or -AllowPlugin for MCP servers and plugins you approve. A tool.use allow cannot be kept without weakening the profile.'
}
if (Test-Path -LiteralPath (Join-Path $directory 'opencode.jsonc') -PathType Leaf) {
    Write-Warn "$directory also has opencode.jsonc. OpenCode loads it too; this script did not change it. Check it does not loosen the profile."
}
foreach ($name in $approved) {
    if (Test-Path -LiteralPath (Join-Path $directory $name)) {
        Write-Warn "Approved item kept: $(Join-Path $directory $name). OpenCode may load it for every user."
    }
}
if ($manageAcl) {
    $registry = Get-RegistryPolicyConfig
    if ($null -ne $registry) {
        Write-Warn 'HKLM\SOFTWARE\Policies\opencode has a Config value. It outranks this file and its policies are evaluated after these. Check that it does not deny the agent-devbox MCP server or allow tools this profile denies.'
    }
}
if ($Scope -eq 'User' -and -not $TargetDirectory) {
    Write-Warn 'User scope: the user can edit or delete this file, a connected OpenCode Console workspace outranks it, and a project file can replace the agent-devbox server entry. Use Machine scope on pilot desktops.'
}
Write-Note 'Next: run "opencode service restart" as each user (OpenCode keeps one background service per user), then run verify.ps1.'
