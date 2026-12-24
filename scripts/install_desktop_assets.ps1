# Install a per-user shortcut and terminal: handler without changing machine settings.
[CmdletBinding()]
param(
    [string]$Launcher,
    [switch]$Uninstall
)
$ErrorActionPreference = 'Stop'
if ($env:OS -ne 'Windows_NT') { throw 'Run this installer on Windows.' }

function Get-TerminalRegistration($root, $id, $exe) {
    [ordered]@{
        $root                      = @{
            Term41Owner    = $id
            Term41Launcher = $exe
            ''             = 'URL:term41 terminal'
            'URL Protocol' = ''
        }
        "$root\DefaultIcon"        = @{ '' = ('"{0}",0' -f $exe) }
        "$root\shell"              = @{}
        "$root\shell\open"         = @{}
        "$root\shell\open\command" = @{ '' = ('"{0}" --terminal-uri "%1"' -f $exe) }
    }
}

function Test-RegistrationValue($key, $name, $expected) {
    ($key.GetValueNames() -contains $name) -and
    ($key.GetValueKind($name) -eq 'String') -and
    ($key.GetValue($name, $null, 'DoNotExpandEnvironmentNames') -ceq $expected)
}

function Test-RegistrationCommand($registry, $commandPath, $expected) {
    $command = $registry.OpenSubKey($commandPath)
    if ($null -eq $command) { return $false }
    try {
        Test-RegistrationValue -Key $command -Name '' -Expected $expected
    } finally {
        $command.Dispose()
    }
}

function Invoke-RegistrationCleanup($registry, $registration) {
    # Delete from the leaves up, keeping keys that still have values or children.
    $paths = @($registration.Keys)
    [array]::Reverse($paths)
    foreach ($path in $paths) {
        $key = $registry.OpenSubKey($path, $true)
        if ($null -eq $key) { continue }
        try {
            foreach ($entry in $registration[$path].GetEnumerator()) {
                if (Test-RegistrationValue -Key $key -Name $entry.Key -Expected $entry.Value) {
                    $key.DeleteValue($entry.Key, $false)
                }
            }
            $empty = $key.GetValueNames().Length -eq 0 -and $key.GetSubKeyNames().Length -eq 0
        } finally {
            $key.Dispose()
        }
        if ($empty) { $registry.DeleteSubKey($path, $false) }
    }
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

function Invoke-DesktopSetup($Launcher, [switch]$Uninstall) {
    $registry = [Microsoft.Win32.Registry]::CurrentUser
    $root = 'Software\Classes\terminal'
    $commandPath = "$root\shell\open\command"
    $id = 'com.jesterhearts.term41'
    $link = Join-Path ([Environment]::GetFolderPath('Programs')) 'term41.lnk'
    $shell = New-Object -ComObject WScript.Shell
    $shortcut = $shell.CreateShortcut($link)
    $ours = $shortcut.Description -eq $id
    $key = $registry.OpenSubKey($root)
    $registered = $null -ne $key
    $owned = $false
    $installedLauncher = $null
    if ($registered) {
        try {
            $owned = $key.GetValue('Term41Owner') -eq $id
            if ($owned -and ($key.GetValueNames() -contains 'Term41Launcher') -and
                ($key.GetValueKind('Term41Launcher') -eq 'String')) {
                $installedLauncher = $key.GetValue('Term41Launcher')
            }
        } finally {
            $key.Dispose()
        }
    }
    # Older installations record the executable only in the shortcut.
    if (!$installedLauncher -and $ours) { $installedLauncher = $shortcut.TargetPath }
    $ownsCommand = $false
    if ($owned -and $installedLauncher) {
        $installedRegistration = Get-TerminalRegistration -Root $root -Id $id -Exe $installedLauncher
        $ownsCommand = Test-RegistrationCommand -Registry $registry -CommandPath $commandPath `
            -Expected $installedRegistration[$commandPath]['']
    }
    if ($Uninstall) {
        if ($ownsCommand) {
            Invoke-RegistrationCleanup -Registry $registry -Registration $installedRegistration
        }
        if ($ours) { Remove-Item -LiteralPath $link }
        return
    }
    if ($registered -and !$ownsCommand) { throw 'Another user-level terminal: handler already exists.' }
    $hasLink = Test-Path -LiteralPath $link
    if ($hasLink -and !$ours) { throw "Shortcut already exists: $link" }
    if (!$Launcher) { $Launcher = (Get-Command term41-desktop.exe -CommandType Application).Source }
    $exe = (Get-Item -LiteralPath $Launcher).FullName
    $dir = Split-Path -Parent $exe
    if ((Split-Path -Leaf $exe) -ne 'term41-desktop.exe' -or
        !(Test-Path -LiteralPath (Join-Path $dir 'term41.exe') -PathType Leaf)) {
        throw 'Install term41-desktop.exe next to term41.exe first.'
    }

    $shortcut.TargetPath = $exe
    $shortcut.Arguments = ''
    $shortcut.WorkingDirectory = $HOME
    $shortcut.IconLocation = "$exe,0"
    $shortcut.Description = $id
    $previousLink = $null
    if ($hasLink) { $previousLink = [IO.File]::ReadAllBytes($link) }
    $registration = Get-TerminalRegistration -Root $root -Id $id -Exe $exe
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
}

# HKCU is shared by this user across Windows sessions.
$sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$mutex = [Threading.Mutex]::new($false, "Global\term41-desktop-assets-$sid")
$acquired = $false
try {
    try {
        $acquired = $mutex.WaitOne()
    } catch [Threading.AbandonedMutexException] {
        $acquired = $true
        Write-Verbose 'Acquired the installer mutex after its previous owner exited.'
    }
    Invoke-DesktopSetup -Launcher $Launcher -Uninstall:$Uninstall
} finally {
    try {
        if ($acquired) { $mutex.ReleaseMutex() }
    } finally {
        $mutex.Dispose()
    }
}
