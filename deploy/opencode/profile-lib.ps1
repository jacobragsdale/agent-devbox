# Shared helpers for install.ps1, uninstall.ps1 and verify.ps1. Dot-source only.
# Windows PowerShell 5.1 compatible. Keep this file ASCII: 5.1 reads BOM-less scripts in the ANSI code page.

Set-StrictMode -Version 2.0

# Windows PowerShell 5.1 can serialize PSObject-wrapped arrays as {"value":[...],"Count":n}.
# Removing the ETS type data for System.Array in this session is the documented workaround.
if ($PSVersionTable.PSVersion.Major -lt 6) {
    Remove-TypeData -TypeName System.Array -ErrorAction SilentlyContinue
}

$script:ConfigFileName = 'opencode.json'
$script:StateFileName = 'agent-devbox-opencode.state.json'
$script:StateProfileId = 'agent-devbox-opencode'
$script:ServerName = 'agent-devbox'
$script:AgentName = 'devbox-builder'
$script:ScalarKeys = @('default_agent', 'share')
# SYSTEM, BUILTIN\Administrators, NT SERVICE\TrustedInstaller.
$script:AdminSids = @('S-1-5-18', 'S-1-5-32-544', 'S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464')
# Lowest OpenCode release that honours every statement in the profile (experimental.server.pair).
$script:MinimumOpenCode = [Version]'2.4.6'

function Test-IsWindows {
    return ([Environment]::OSVersion.Platform -eq [PlatformID]::Win32NT)
}

function Test-IsAdministrator {
    if (-not (Test-IsWindows)) { return $false }
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($identity)
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

# Directory that holds opencode.json for the chosen scope.
# Machine: %ProgramData%\opencode (OpenCode's system configuration directory).
# User: ~/.config/opencode (OpenCode's global configuration directory).
function Get-ProfileTargetDirectory {
    param([string]$Scope, [string]$TargetDirectory)
    if ($TargetDirectory) { return [IO.Path]::GetFullPath($TargetDirectory) }
    if ($Scope -eq 'Machine') {
        return (Join-Path ([Environment]::GetFolderPath('CommonApplicationData')) 'opencode')
    }
    if ($env:XDG_CONFIG_HOME) { return (Join-Path $env:XDG_CONFIG_HOME 'opencode') }
    return (Join-Path (Join-Path $HOME '.config') 'opencode')
}

function Get-JsonProperty {
    param($Object, [string]$Name)
    if ($null -eq $Object) { return $null }
    $property = $Object.PSObject.Properties[$Name]
    if ($null -eq $property) { return $null }
    return , $property.Value
}

function Test-JsonProperty {
    param($Object, [string]$Name)
    if ($null -eq $Object) { return $false }
    return ($null -ne $Object.PSObject.Properties[$Name])
}

function Set-JsonProperty {
    param($Object, [string]$Name, $Value)
    $Object | Add-Member -NotePropertyName $Name -NotePropertyValue $Value -Force
}

function Remove-JsonProperty {
    param($Object, [string]$Name)
    if ($null -ne $Object -and $null -ne $Object.PSObject.Properties[$Name]) {
        $Object.PSObject.Properties.Remove($Name)
    }
}

function Get-JsonPropertyCount {
    param($Object)
    if ($null -eq $Object) { return 0 }
    $count = 0
    foreach ($p in $Object.PSObject.Properties) { $count++ }
    return $count
}

function New-JsonObject {
    return (New-Object PSObject)
}

function New-Statement {
    param([string]$Action, [string]$Resource, [string]$Effect)
    return (New-Object PSObject -Property ([ordered]@{ action = $Action; resource = $Resource; effect = $Effect }))
}

# Always returns an ArrayList, never an unrolled scalar.
function New-ItemList {
    param($Value)
    $list = New-Object System.Collections.ArrayList
    if ($null -ne $Value) {
        foreach ($item in $Value) { [void]$list.Add($item) }
    }
    return , $list
}

function Test-StatementEqual {
    param($A, $B)
    foreach ($key in @('action', 'resource', 'effect')) {
        if ([string](Get-JsonProperty $A $key) -cne [string](Get-JsonProperty $B $key)) { return $false }
    }
    return $true
}

function Format-Statement {
    param($Statement)
    return ('{0} {1} {2}' -f (Get-JsonProperty $Statement 'action'), (Get-JsonProperty $Statement 'resource'), (Get-JsonProperty $Statement 'effect'))
}

# Index of the last contiguous occurrence of $Block in $List, or -1.
function Find-StatementBlock {
    param($List, $Block)
    if ($Block.Count -eq 0 -or $List.Count -lt $Block.Count) { return -1 }
    for ($start = $List.Count - $Block.Count; $start -ge 0; $start--) {
        $match = $true
        for ($j = 0; $j -lt $Block.Count; $j++) {
            if (-not (Test-StatementEqual $List[$start + $j] $Block[$j])) { $match = $false; break }
        }
        if ($match) { return $start }
    }
    return -1
}

# Removes the profile's statements from $List (an ArrayList). Prefers the contiguous block; falls back to
# removing the last occurrence of each statement. Returns the number of statements removed.
function Remove-StatementBlock {
    param($List, $Block)
    $index = Find-StatementBlock $List $Block
    if ($index -ge 0) {
        $List.RemoveRange($index, $Block.Count)
        return $Block.Count
    }
    $removed = 0
    for ($b = $Block.Count - 1; $b -ge 0; $b--) {
        for ($i = $List.Count - 1; $i -ge 0; $i--) {
            if (Test-StatementEqual $List[$i] $Block[$b]) { $List.RemoveAt($i); $removed++; break }
        }
    }
    return $removed
}

# The statements this profile appends: the profile's policies, then any approved extra MCP servers and plugins.
function Get-ProfileBlock {
    param($ProfileObject, [string[]]$AllowMcpServer, [string[]]$AllowPlugin)
    $block = New-ItemList (Get-JsonProperty $ProfileObject 'policies')
    foreach ($name in $AllowMcpServer) { [void]$block.Add((New-Statement 'mcp.use' $name 'allow')) }
    foreach ($name in $AllowPlugin) { [void]$block.Add((New-Statement 'plugin.use' $name 'allow')) }
    return , $block
}

# True when the text has comments or trailing commas outside strings (JSONC). Rewriting such a file
# through ConvertFrom-Json would drop the comments, so the scripts refuse to touch it.
function Test-JsoncSyntax {
    param([string]$Text)
    $inString = $false
    $escape = $false
    $last = ''
    for ($i = 0; $i -lt $Text.Length; $i++) {
        $c = [string]$Text[$i]
        if ($inString) {
            if ($escape) { $escape = $false }
            elseif ($c -eq '\') { $escape = $true }
            elseif ($c -eq '"') { $inString = $false; $last = '"' }
            continue
        }
        if ($c -eq '"') { $inString = $true; continue }
        if ($c -eq '/' -and ($i + 1) -lt $Text.Length) {
            $next = [string]$Text[$i + 1]
            if ($next -eq '/' -or $next -eq '*') { return $true }
        }
        if (($c -eq '}' -or $c -eq ']') -and $last -eq ',') { return $true }
        if ($c.Trim().Length -gt 0) { $last = $c }
    }
    return $false
}

# Reads a JSON object file. Returns $null when the file does not exist.
function Read-JsonObjectFile {
    param([string]$Path)
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { return $null }
    $text = [IO.File]::ReadAllText($Path, [Text.Encoding]::UTF8)
    if ($text.Trim().Length -eq 0) { return (New-JsonObject) }
    if (Test-JsoncSyntax $text) {
        throw "$Path has comments or trailing commas. This script does not rewrite it, because the comments would be lost. Merge deploy/opencode/opencode.json into it by hand, or remove the comments and run again."
    }
    try {
        $value = ConvertFrom-Json -InputObject $text
    } catch {
        throw "$Path is not valid JSON: $($_.Exception.Message)"
    }
    if ($null -eq $value -or $value.GetType().FullName -ne 'System.Management.Automation.PSCustomObject') {
        throw "$Path does not hold a JSON object."
    }
    return $value
}

function ConvertTo-JsonText {
    param($Object)
    return (ConvertTo-Json -InputObject $Object -Depth 64)
}

# Writes UTF-8 without a byte order mark through a temporary file in the same directory, then
# replaces the target in one step.
function Write-TextFileAtomic {
    param([string]$Path, [string]$Text)
    $directory = Split-Path -Parent $Path
    $temp = Join-Path $directory ('.' + [IO.Path]::GetFileName($Path) + '.tmp-' + [Guid]::NewGuid().ToString('N'))
    $encoding = New-Object Text.UTF8Encoding($false)
    [IO.File]::WriteAllText($temp, $Text, $encoding)
    try {
        if (Test-Path -LiteralPath $Path -PathType Leaf) {
            [IO.File]::Replace($temp, $Path, [NullString]::Value)
        } else {
            [IO.File]::Move($temp, $Path)
        }
    } finally {
        if (Test-Path -LiteralPath $temp -PathType Leaf) { Remove-Item -LiteralPath $temp -Force }
    }
}

function Backup-ConfigFile {
    param([string]$Path, [string]$Stamp)
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { return $null }
    $backup = '{0}.bak-{1}' -f $Path, $Stamp
    Copy-Item -LiteralPath $Path -Destination $backup -Force
    return $backup
}

function Resolve-SidName {
    param([string]$Sid)
    try {
        $id = New-Object Security.Principal.SecurityIdentifier($Sid)
        return $id.Translate([Security.Principal.NTAccount]).Value
    } catch {
        return $Sid
    }
}

# True for the top-level names these scripts write in the managed folder: the configuration file, the
# state file and timestamped backups. Windows file names are case-insensitive.
function Test-ProfileItemName {
    param([string]$Name)
    if ($Name -ieq $script:ConfigFileName -or $Name -ieq $script:StateFileName) { return $true }
    return ($Name -imatch '^opencode\.json\.bak-\d{8}-\d{6}$')
}

# Problems with one item that would let a non-administrator change managed configuration: a link or
# junction, an owner other than SYSTEM, Administrators or TrustedInstaller, an allow entry that gives
# anyone else write, delete, permission or ownership rights, and for the folder itself (-Root)
# permissions still inherited from its parent. -OwnerOnly checks links and owners only.
function Get-ManagedItemProblems {
    param($Item, [switch]$OwnerOnly, [switch]$Root)
    $problems = New-Object System.Collections.ArrayList
    if ($Item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
        [void]$problems.Add("link or junction: $($Item.FullName)")
        return , $problems
    }
    $acl = Get-Acl -LiteralPath $Item.FullName
    $owner = $acl.GetOwner([Security.Principal.SecurityIdentifier]).Value
    if ($script:AdminSids -notcontains $owner) {
        [void]$problems.Add("owned by $(Resolve-SidName $owner): $($Item.FullName)")
    }
    if ($OwnerOnly) { return , $problems }
    if ($Root -and -not $acl.AreAccessRulesProtected) {
        [void]$problems.Add("inherits permissions from its parent folder: $($Item.FullName)")
    }
    $writeMask = [int64]([Security.AccessControl.FileSystemRights]'WriteData, AppendData, WriteExtendedAttributes, WriteAttributes, DeleteSubdirectoriesAndFiles, Delete, ChangePermissions, TakeOwnership')
    # GENERIC_ALL and GENERIC_WRITE can appear raw in inherit-only entries.
    $genericMask = [int64]0x50000000
    foreach ($rule in $acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])) {
        if ($rule.AccessControlType -ne [Security.AccessControl.AccessControlType]::Allow) { continue }
        $sid = $rule.IdentityReference.Value
        if ($script:AdminSids -contains $sid) { continue }
        $rights = [int64]$rule.FileSystemRights
        if (($rights -band $writeMask) -ne 0 -or ($rights -band $genericMask) -ne 0) {
            [void]$problems.Add("$(Resolve-SidName $sid) can change: $($Item.FullName) ($($rule.FileSystemRights))")
        }
    }
    return , $problems
}

# Every problem in the managed folder: the folder itself, each item in it and below it (links are
# reported, not followed), and any top-level name these scripts do not write unless an administrator
# approved it with install.ps1 -ApprovedItem.
function Get-ManagedDirectoryProblems {
    param([string]$Directory, [string[]]$ApprovedItem = @(), [switch]$OwnerOnly)
    $problems = New-Object System.Collections.ArrayList
    if (-not (Test-Path -LiteralPath $Directory)) { return , $problems }
    $root = Get-Item -LiteralPath $Directory -Force
    foreach ($p in (Get-ManagedItemProblems $root -OwnerOnly:$OwnerOnly -Root)) { [void]$problems.Add($p) }
    if (-not $root.PSIsContainer -or ($root.Attributes -band [IO.FileAttributes]::ReparsePoint)) { return , $problems }
    $pending = New-Object System.Collections.Queue
    foreach ($child in @(Get-ChildItem -LiteralPath $Directory -Force -ErrorAction Stop)) {
        if (-not (Test-ProfileItemName $child.Name) -and @($ApprovedItem) -notcontains $child.Name) {
            [void]$problems.Add("not written by install.ps1 and not approved with -ApprovedItem: $($child.FullName)")
        }
        $pending.Enqueue($child)
    }
    while ($pending.Count -gt 0) {
        $item = $pending.Dequeue()
        foreach ($p in (Get-ManagedItemProblems $item -OwnerOnly:$OwnerOnly)) { [void]$problems.Add($p) }
        if ($item.PSIsContainer -and -not ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            foreach ($child in @(Get-ChildItem -LiteralPath $item.FullName -Force -ErrorAction Stop)) { $pending.Enqueue($child) }
        }
    }
    return , $problems
}

# Names an earlier install recorded as approved. Read only when the state file itself is owned by an
# administrator and no one else can change it, so a planted state file cannot approve anything.
function Get-RecordedApprovedItems {
    param([string]$StatePath)
    if (-not (Test-Path -LiteralPath $StatePath -PathType Leaf)) { return @() }
    $item = Get-Item -LiteralPath $StatePath -Force
    if ((Get-ManagedItemProblems $item).Count -gt 0) { return @() }
    $state = Read-JsonObjectFile $StatePath
    if ($null -eq $state -or [string](Get-JsonProperty $state 'profile') -ne $script:StateProfileId) { return @() }
    $names = Get-JsonProperty $state 'approvedItems'
    if ($null -eq $names) { return @() }
    return @($names | ForEach-Object { [string]$_ })
}

# Lists the problems and stops with an error (exit code 1 from powershell -File).
function Assert-ManagedDirectory {
    param([string]$Directory, [string[]]$ApprovedItem = @(), [string]$Stage)
    $problems = Get-ManagedDirectoryProblems -Directory $Directory -ApprovedItem $ApprovedItem
    if ($problems.Count -eq 0) { return }
    foreach ($p in $problems) { Write-Warn "  $p" }
    throw ("{0}: {1} problem(s) in {2}, listed above. OpenCode loads this folder as managed configuration for every user. " +
        "Nothing here takes ownership of items it did not create. Review each item as an administrator: remove it, or fix its " +
        "owner and permissions by hand and pass its name with -ApprovedItem if it is approved. Then run the script again.") -f $Stage, $problems.Count, $Directory
}

function Invoke-Icacls {
    param([string[]]$Arguments)
    $exe = Join-Path $env:SystemRoot 'System32\icacls.exe'
    $output = & $exe @Arguments 2>&1 | Out-String
    if ($LASTEXITCODE -ne 0) {
        throw ("icacls {0} failed with exit code {1}: {2}" -f ($Arguments -join ' '), $LASTEXITCODE, $output.Trim())
    }
}

# Locks the managed folder before anything in it is read: inheritance cut, SYSTEM and Administrators
# full control, Users read and execute, as in OpenCode's enterprise guide. A folder this script creates
# is given to Administrators. An existing folder must already be owned by an administrator and must not
# be a link; otherwise the script stops without changing anything. Nothing inside the folder changes
# owner here: Assert-ManagedDirectory checks every item afterwards.
function Protect-ManagedDirectory {
    param([string]$Directory)
    if (Test-Path -LiteralPath $Directory) {
        $root = Get-Item -LiteralPath $Directory -Force
        if (-not $root.PSIsContainer) { throw "$Directory is a file, not a folder. Review it as an administrator and remove it." }
        $rootProblems = Get-ManagedItemProblems $root -OwnerOnly
        if ($rootProblems.Count -gt 0) {
            throw ("Stopped without changing anything: {0}. Review {1} and its contents as an administrator, then remove the folder " +
                "(this script creates it again) or fix its owner by hand.") -f ($rootProblems -join '; '), $Directory
        }
    } else {
        $null = New-Item -ItemType Directory -Path $Directory
        Invoke-Icacls @($Directory, '/setowner', '*S-1-5-32-544', '/Q')
    }
    Invoke-Icacls @($Directory, '/inheritance:r',
        '/grant:r', '*S-1-5-18:(OI)(CI)(F)',
        '/grant:r', '*S-1-5-32-544:(OI)(CI)(F)',
        '/grant:r', '*S-1-5-32-545:(OI)(CI)(RX)', '/Q')
}

# Absolute path of agent-devbox from PATH, as PowerShell resolves it (never the current folder).
# Registering the bare name would let OpenCode's process launcher pick up an agent-devbox.exe in the
# folder a chat starts in.
function Resolve-AgentDevboxCommand {
    $found = @(Get-Command 'agent-devbox' -CommandType Application -ErrorAction SilentlyContinue)
    if ($found.Count -eq 0) { return $null }
    return [string]$found[0].Path
}

# Makes a file this script just wrote inherit the folder's entries only.
function Reset-ManagedFileAcl {
    param([string]$Path)
    if (Test-Path -LiteralPath $Path -PathType Leaf) {
        Invoke-Icacls @($Path, '/setowner', '*S-1-5-32-544', '/Q')
        Invoke-Icacls @($Path, '/reset', '/Q')
    }
}

# The Config value OpenCode reads from HKLM\SOFTWARE\Policies\opencode. It outranks the system file.
# Read only: these scripts never write the registry.
function Get-RegistryPolicyConfig {
    if (-not (Test-IsWindows)) { return $null }
    $key = 'HKLM:\SOFTWARE\Policies\opencode'
    if (-not (Test-Path -LiteralPath $key)) { return $null }
    $item = Get-ItemProperty -LiteralPath $key -Name 'Config' -ErrorAction SilentlyContinue
    if ($null -eq $item) { return $null }
    return [string]$item.Config
}

function Write-Note {
    param([string]$Message)
    Write-Host $Message
}

function Write-Warn {
    param([string]$Message)
    Write-Warning $Message
}
