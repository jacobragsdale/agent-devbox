<#
.SYNOPSIS
Writes the agent-devbox OpenCode profile to %ProgramData%\opencode, OpenCode's managed configuration.

.DESCRIPTION
Run it elevated from desktop management. OpenCode loads everything in that folder for every user, and by
default any user can add files under C:\ProgramData, so the script:

  1. stops if the folder exists and is a link or is not owned by an administrator;
  2. gives SYSTEM and Administrators full control and Users read, and nobody else anything;
  3. stops if the folder holds anything but opencode.json, or a file that others own or can change;
  4. writes opencode.json with the absolute path of agent-devbox, and checks the folder again.

It never takes over an item it did not create. If IT keeps other OpenCode settings there, merge the
profile into them with desktop management instead. To remove the profile, delete opencode.json.

.PARAMETER CommandPath
The signed agent-devbox.exe, in a folder only administrators can change. Default: the one on PATH.
PORT: the approved install path on the desktop image.

.PARAMETER Replace
Replace an opencode.json that differs, such as an earlier version of the profile.

.PARAMETER Check
Change nothing; check the folder and compare the file. Works as a normal user.
#>
param([string]$CommandPath, [switch]$Replace, [switch]$Check)

# For Windows PowerShell 5.1. Keep this file ASCII: 5.1 reads scripts without a BOM in the ANSI code page.
Set-StrictMode -Version 2.0
$ErrorActionPreference = 'Stop'

$directory = Join-Path ([Environment]::GetFolderPath('CommonApplicationData')) 'opencode'
$target = Join-Path $directory 'opencode.json'
# SYSTEM, Administrators, TrustedInstaller.
$admins = 'S-1-5-18', 'S-1-5-32-544', 'S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464'
# The last value is GENERIC_ALL and GENERIC_WRITE, which inherit-only entries can hold as they are.
$write = [int64][Security.AccessControl.FileSystemRights]('WriteData, AppendData, WriteExtendedAttributes, ' +
    'WriteAttributes, DeleteSubdirectoriesAndFiles, Delete, ChangePermissions, TakeOwnership') -bor 0x50000000

# What would let someone other than an administrator change $Path.
function Get-Problem([string]$Path, [switch]$OwnerOnly) {
    if ((Get-Item -LiteralPath $Path -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) {
        return "$Path is a link"
    }
    $sid = [Security.Principal.SecurityIdentifier]
    $acl = Get-Acl -LiteralPath $Path
    $owner = $acl.GetOwner($sid).Value
    if ($admins -notcontains $owner) { "$Path is owned by $owner" }
    if ($OwnerOnly) { return }
    foreach ($rule in $acl.GetAccessRules($true, $true, $sid)) {
        $who = $rule.IdentityReference.Value
        if ($rule.AccessControlType -eq 'Allow' -and $admins -notcontains $who -and
            ([int64]$rule.FileSystemRights -band $write)) { "$who can change $Path" }
    }
}

function Assert-NoProblem([string[]]$Problems) {
    if ($Problems) { throw ("Review as an administrator, then run this again: " + ($Problems -join '; ')) }
}

function Assert-ManagedFolder {
    $problems = @(Get-Problem $directory)
    foreach ($item in @(Get-ChildItem -LiteralPath $directory -Force)) {
        if ($item.FullName -ne $target -or $item.PSIsContainer) { $problems += "$($item.FullName) is not part of the profile" }
        else { $problems += @(Get-Problem $item.FullName) }
    }
    Assert-NoProblem $problems
}

function Invoke-Icacls {
    & (Join-Path $env:SystemRoot 'System32\icacls.exe') @args /Q | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "icacls $args failed with exit code $LASTEXITCODE" }
}

# Never the bare name: OpenCode may look for it in the folder a chat starts in.
if (-not $CommandPath) { $CommandPath = (Get-Command 'agent-devbox' -CommandType Application | Select-Object -First 1).Path }
if (-not [IO.Path]::IsPathRooted($CommandPath) -or -not (Test-Path -LiteralPath $CommandPath -PathType Leaf)) {
    throw "-CommandPath must be the absolute path of agent-devbox.exe: $CommandPath"
}
$bare = '"command": ["agent-devbox", "mcp"]'
$text = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'opencode.json'))
if (-not $text.Contains($bare)) { throw "opencode.json next to this script does not hold $bare" }
$text = $text.Replace($bare, '"command": ["' + $CommandPath.Replace('\', '\\') + '", "mcp"]')

if (-not $Check) {
    if (Test-Path -LiteralPath $directory) {
        Assert-NoProblem @(Get-Problem $directory -OwnerOnly)
    } else {
        $null = New-Item -ItemType Directory -Path $directory
        Invoke-Icacls $directory /setowner '*S-1-5-32-544'
    }
    Invoke-Icacls $directory /inheritance:r /grant:r '*S-1-5-18:(OI)(CI)(F)' '*S-1-5-32-544:(OI)(CI)(F)' '*S-1-5-32-545:(OI)(CI)(RX)'
    Assert-ManagedFolder
    $exists = Test-Path -LiteralPath $target
    if ($exists -and -not $Replace -and [IO.File]::ReadAllText($target) -cne $text) {
        throw "$target exists and differs. Use -Replace if it is an earlier version of this profile."
    }
    [IO.File]::WriteAllText($target, $text)
    Invoke-Icacls $target /setowner '*S-1-5-32-544'
    Invoke-Icacls $target /reset
}
Assert-ManagedFolder
if (-not (Test-Path -LiteralPath $target) -or [IO.File]::ReadAllText($target) -cne $text) { throw "$target is not this profile." }
Write-Output "$target is in place. Each user: opencode service restart."
