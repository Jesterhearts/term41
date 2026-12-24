# Install a per-user shortcut and terminal: handler without changing machine settings.
[CmdletBinding()]
param(
    [string]$Launcher,
    [switch]$Uninstall
)
$ErrorActionPreference = 'Stop'
if ($env:OS -ne 'Windows_NT') { throw 'Run this installer on Windows.' }
$registry = [Microsoft.Win32.Registry]::CurrentUser
$root = 'Software\Classes\terminal'
$id = 'com.jesterhearts.term41'
$link = Join-Path ([Environment]::GetFolderPath('Programs')) 'term41.lnk'
$shell = New-Object -ComObject WScript.Shell
$shortcut = $shell.CreateShortcut($link)
$key = $registry.OpenSubKey($root)
$registered = $null -ne $key
$owned = $false
if ($registered) {
    try { $owned = $key.GetValue('Term41Owner') -eq $id }
    finally { $key.Dispose() }
}
$ours = $shortcut.Description -eq $id

if ($Uninstall) {
    if ($owned) { $registry.DeleteSubKeyTree($root, $false) }
    if ($ours) { Remove-Item -LiteralPath $link }
    return
}
if ($registered -and !$owned) { throw 'Another user-level terminal: handler already exists.' }
$hasLink = Test-Path -LiteralPath $link
if ($hasLink -and !$ours) { throw "Shortcut already exists: $link" }
if (!$Launcher) { $Launcher = (Get-Command term41-desktop.exe -CommandType Application).Source }
$exe = (Get-Item -LiteralPath $Launcher).FullName
$dir = Split-Path -Parent $exe
if ((Split-Path -Leaf $exe) -ne 'term41-desktop.exe' -or
    !(Test-Path -LiteralPath (Join-Path $dir 'term41.exe') -PathType Leaf)) {
    throw 'Install term41-desktop.exe next to term41.exe first.'
}

function Write-RegistrationKey($registry, $path, $values, $undo) {
    $key = $registry.OpenSubKey($path, $true)
    $created = $null -eq $key
    if ($created) {
        $undo.Push(@{ Path = $path; Created = $true })
        $key = $registry.CreateSubKey($path)
    }
    try {
        foreach ($entry in $values.GetEnumerator()) {
            if (!$created) {
                $name = $entry.Key
                $previous = @{ Path = $path; Name = $name; Present = $key.GetValueNames() -contains $name }
                if ($previous.Present) {
                    $previous.Kind = $key.GetValueKind($name)
                    $previous.Value = $key.GetValue($name, $null, 'DoNotExpandEnvironmentNames')
                }
                $undo.Push($previous)
            }
            $key.SetValue($entry.Key, $entry.Value, 'String')
        }
    } finally {
        $key.Dispose()
    }
}

function Restore-RegistrationChange($registry, $change) {
    if ($change.Created) {
        $registry.DeleteSubKey($change.Path, $false)
        return
    }
    $key = $registry.OpenSubKey($change.Path, $true)
    try {
        if ($change.Present) {
            $key.SetValue($change.Name, $change.Value, $change.Kind)
        } else {
            $key.DeleteValue($change.Name, $false)
        }
    } finally {
        $key.Dispose()
    }
}

$shortcut.TargetPath = $exe
$shortcut.Arguments = ''
$shortcut.WorkingDirectory = $HOME
$shortcut.IconLocation = "$exe,0"
$shortcut.Description = $id
$previousLink = $null
if ($hasLink) { $previousLink = [IO.File]::ReadAllBytes($link) }
$registration = [ordered]@{
    $root                      = @{
        Term41Owner    = $id
        ''             = 'URL:term41 terminal'
        'URL Protocol' = ''
    }
    "$root\DefaultIcon"        = @{ '' = ('"{0}",0' -f $exe) }
    "$root\shell"              = @{}
    "$root\shell\open"         = @{}
    "$root\shell\open\command" = @{ '' = ('"{0}" --terminal-uri "%1"' -f $exe) }
}
# Record each change before attempting the write so a partial write is also undone.
$undo = [Collections.Generic.Stack[hashtable]]::new()
try {
    $shortcut.Save()
    foreach ($entry in $registration.GetEnumerator()) {
        Write-RegistrationKey -Registry $registry -Path $entry.Key -Values $entry.Value -Undo $undo
    }
} catch {
    foreach ($change in $undo) {
        try { Restore-RegistrationChange -Registry $registry -Change $change }
        catch { Write-Warning "Could not restore registry key $($change.Path): $_" -WarningAction Continue }
    }
    try {
        if ($hasLink) { [IO.File]::WriteAllBytes($link, $previousLink) }
        else { [IO.File]::Delete($link) }
    } catch {
        Write-Warning "Could not restore shortcut ${link}: $_" -WarningAction Continue
    }
    throw
}
