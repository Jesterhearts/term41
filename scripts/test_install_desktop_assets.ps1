param([string]$OverlapDirectory)

$ErrorActionPreference = 'Stop'

class FixtureKey {
    [hashtable]$Values = @{}
    [hashtable]$SubKeys = @{}
    [bool]$FailWrite
    [scriptblock]$BeforeWriteFailure

    [string[]] GetValueNames() { return @($this.Values.Keys) }
    [string[]] GetSubKeyNames() { return @($this.SubKeys.Keys) }
    [object] GetValue([string]$name) { return $this.Values[$name].Value }
    [object] GetValue([string]$name, [object]$default, [Microsoft.Win32.RegistryValueOptions]$options) {
        if ($options -ne 'DoNotExpandEnvironmentNames') { throw 'Expected unexpanded value' }
        return $this.GetValue($name)
    }
    [Microsoft.Win32.RegistryValueKind] GetValueKind([string]$name) { return $this.Values[$name].Kind }
    [void] SetValue([string]$name, [object]$value, [Microsoft.Win32.RegistryValueKind]$kind) {
        $this.Values[$name] = @{ Value = $value; Kind = $kind }
        if ($this.FailWrite) {
            $this.FailWrite = $false
            if ($this.BeforeWriteFailure) { & $this.BeforeWriteFailure }
            throw 'Fixture registry write failed'
        }
    }
    [void] DeleteValue([string]$name, [bool]$throwOnMissingValue) { $this.Values.Remove($name) }
    [void] Dispose() {}
}

class FixtureRegistry {
    [hashtable]$Keys = @{}
    [string]$FailCreate
    [string]$FailWrite
    [scriptblock]$BeforeWriteFailure

    [FixtureKey] OpenSubKey([string]$path) { return $this.Keys[$path] }
    [FixtureKey] OpenSubKey([string]$path, [bool]$writable) { return $this.OpenSubKey($path) }
    [FixtureKey] CreateSubKey([string]$path) {
        $key = [FixtureKey]::new()
        $key.FailWrite = $path -eq $this.FailWrite
        $key.BeforeWriteFailure = $this.BeforeWriteFailure
        $this.Keys[$path] = $key
        $separator = $path.LastIndexOf('\')
        $parent = $this.Keys[$path.Substring(0, $separator)]
        if ($parent) { $parent.SubKeys[$path.Substring($separator + 1)] = $key }
        if ($path -eq $this.FailCreate) { throw 'Fixture registry creation failed' }
        return $key
    }
    [void] DeleteSubKey([string]$path, [bool]$throwOnMissingSubKey) {
        foreach ($candidate in $this.Keys.Keys) {
            if ($candidate.StartsWith("$path\")) { throw "Subkey still exists: $candidate" }
        }
        $this.Keys.Remove($path)
        $separator = $path.LastIndexOf('\')
        $parent = $this.Keys[$path.Substring(0, $separator)]
        if ($parent) { $parent.SubKeys.Remove($path.Substring($separator + 1)) }
    }
}

class FixtureShortcut {
    [string]$Path
    [string]$TargetPath
    [string]$Arguments
    [string]$WorkingDirectory
    [string]$IconLocation
    [string]$Description
    [bool]$FailSave

    [void] Save() {
        [IO.File]::WriteAllText($this.Path, $this.TargetPath)
        if ($this.FailSave) { throw 'Fixture shortcut save failed' }
    }
}

function Get-RegistrySnapshot($registry) {
    $keys = [ordered]@{}
    foreach ($path in ($registry.Keys.Keys | Sort-Object)) {
        $key = $registry.Keys[$path]
        $values = [ordered]@{}
        foreach ($name in ($key.Values.Keys | Sort-Object)) { $values[$name] = $key.Values[$name] }
        $keys[$path] = $values
    }
    ConvertTo-Json -InputObject $keys -Depth 8 -Compress
}

function Test-Install($fixtureScript, $launcher, $fixtureLink, $upgrade, $failure, $contentionSignal) {
    $root = 'Software\Classes\terminal'
    $command = "$root\shell\open\command"
    $icon = "$root\DefaultIcon"
    $fixtureRegistry = [FixtureRegistry]::new()
    $fixtureShortcut = [FixtureShortcut]::new()
    $fixtureShortcut.Path = $fixtureLink
    if ($upgrade) {
        $fixtureShortcut.Description = 'com.jesterhearts.term41'
        $fixtureShortcut.TargetPath = 'C:\Old\term41-desktop.exe'
        [IO.File]::WriteAllBytes($fixtureLink, [byte[]]@(0, 255, 42))
        $key = $fixtureRegistry.CreateSubKey($root)
        $key.SetValue('Term41Owner', $fixtureShortcut.Description, 'String')
        # Exercise the legacy shortcut fallback on a successful upgrade.
        if ($failure) { $key.SetValue('Term41Launcher', $fixtureShortcut.TargetPath, 'String') }
        $key.SetValue('', '%USERPROFILE%\old', 'ExpandString')
        if ($failure -ne 'registry creation') {
            $key = $fixtureRegistry.CreateSubKey($icon)
            $key.SetValue('', [byte[]]@(1, 2, 3), 'Binary')
            $key.SetValue('Other', 42, 'DWord')
        }
        foreach ($path in "$root\shell", "$root\shell\open", $command) {
            $key = $fixtureRegistry.CreateSubKey($path)
        }
        $key.SetValue('', ('"{0}" --terminal-uri "%1"' -f $fixtureShortcut.TargetPath), 'String')
    }

    $before = Get-RegistrySnapshot $fixtureRegistry
    switch ($failure) {
        'shortcut save' { $fixtureShortcut.FailSave = $true }
        'registry creation' { $fixtureRegistry.FailCreate = $icon }
        'registry write' {
            $fixtureRegistry.FailWrite = $command
            if ($upgrade) { $fixtureRegistry.Keys[$command].FailWrite = $true }
        }
    }
    $message = $null
    try { & $fixtureScript -Launcher $launcher }
    catch { $message = $_.Exception.Message }

    if (!$failure) {
        if ($message) { throw $message }
        if ([IO.File]::ReadAllText($fixtureLink) -ne $launcher) { throw 'Shortcut was not installed' }
        $expected = '"{0}" --terminal-uri "%1"' -f $launcher
        if ($fixtureRegistry.OpenSubKey($command).GetValue('') -ne $expected) {
            throw 'Handler command was not installed'
        }
    } else {
        if ($message -notlike "*Fixture $failure failed*") { throw "Unexpected failure: $message" }
        if ((Get-RegistrySnapshot $fixtureRegistry) -cne $before) {
            throw "Registry was not restored: $failure, upgrade=$upgrade"
        }
        if ($upgrade) {
            $bytes = [IO.File]::ReadAllBytes($fixtureLink) -join ','
            if ($bytes -ne '0,255,42') { throw "Shortcut was not restored: $failure" }
        } elseif (Test-Path -LiteralPath $fixtureLink) {
            throw "New shortcut was not removed: $failure"
        }
    }
    [IO.File]::Delete($fixtureLink)
}

function Test-Uninstall($fixtureScript, $launcher, $fixtureLink, $scenario) {
    $root = 'Software\Classes\terminal'
    $command = "$root\shell\open\command"
    $icon = "$root\DefaultIcon"
    $otherVerb = "$root\shell\inspect"
    $fixtureRegistry = [FixtureRegistry]::new()
    $fixtureShortcut = [FixtureShortcut]::new()
    $fixtureShortcut.Path = $fixtureLink
    & $fixtureScript -Launcher $launcher

    $rootKey = $fixtureRegistry.OpenSubKey($root)
    $commandKey = $fixtureRegistry.OpenSubKey($command)
    switch ($scenario) {
        { $_ -in 'replacement', 'legacy replacement' } {
            $replacement = 'C:\Other\term41-desktop.exe'
            $commandKey.SetValue('', ('"{0}" --terminal-uri "%1"' -f $replacement), 'String')
            if ($_ -eq 'legacy replacement') {
                $rootKey.DeleteValue('Term41Launcher', $true)
            } else {
                $fixtureShortcut.TargetPath = $replacement
            }
        }
        'missing command' { $commandKey.DeleteValue('', $true) }
        'unrelated values' {
            $rootKey.SetValue('Other', 42, 'DWord')
            $rootKey.SetValue('', 'Custom description', 'String')
            $commandKey.SetValue('Other', 'command metadata', 'String')
            $fixtureRegistry.OpenSubKey($icon).SetValue('', 'Custom icon', 'String')
            $fixtureRegistry.CreateSubKey($otherVerb).SetValue('', 'Inspect', 'String')
        }
        'legacy' { $rootKey.DeleteValue('Term41Launcher', $true) }
        'missing shortcut' {
            [IO.File]::Delete($fixtureLink)
            $fixtureShortcut.Description = ''
            $fixtureShortcut.TargetPath = ''
        }
    }

    $before = Get-RegistrySnapshot $fixtureRegistry
    $preserveHandler = $scenario -in 'replacement', 'legacy replacement', 'missing command'
    if ($preserveHandler) {
        $beforeLink = [Convert]::ToBase64String([IO.File]::ReadAllBytes($fixtureLink))
        $message = $null
        try { & $fixtureScript -Launcher $launcher }
        catch { $message = $_.Exception.Message }
        if ($message -ne 'Another user-level terminal: handler already exists.') {
            throw "Reinstall did not reject ${scenario}: $message"
        }
        if ((Get-RegistrySnapshot $fixtureRegistry) -cne $before -or
            [Convert]::ToBase64String([IO.File]::ReadAllBytes($fixtureLink)) -cne $beforeLink) {
            throw "Reinstall changed the registry or shortcut: $scenario"
        }
    }
    & $fixtureScript -Uninstall
    if (Test-Path -LiteralPath $fixtureLink) { throw "Shortcut was not removed: $scenario" }
    switch ($scenario) {
        { $preserveHandler } {
            if ((Get-RegistrySnapshot $fixtureRegistry) -cne $before) {
                throw "Uninstall changed the registry: $scenario"
            }
        }
        'unrelated values' {
            if (($rootKey.GetValueNames().Length -ne 2) -or
                ($rootKey.GetValue('Other') -ne 42) -or
                ($rootKey.GetValue('') -cne 'Custom description') -or
                ($commandKey.GetValueNames().Length -ne 1) -or
                ($commandKey.GetValue('Other') -cne 'command metadata') -or
                ($fixtureRegistry.OpenSubKey($icon).GetValue('') -cne 'Custom icon') -or
                ($fixtureRegistry.OpenSubKey($otherVerb).GetValue('') -cne 'Inspect')) {
                throw 'Uninstall did not leave exactly the unrelated values'
            }
        }
        default {
            if ($fixtureRegistry.Keys.Count -ne 0) { throw "Owned registration was not removed: $scenario" }
        }
    }
}

function Wait-FixtureSignal($path) {
    $deadline = [DateTime]::UtcNow.AddSeconds(20)
    while (!(Test-Path -LiteralPath $path)) {
        if ([DateTime]::UtcNow -ge $deadline) { throw "Timed out waiting for fixture signal: $path" }
        Start-Sleep -Milliseconds 20
    }
}

if ($OverlapDirectory) {
    $fixtureRegistry = [FixtureRegistry]::new()
    $fixtureLink = Join-Path $OverlapDirectory 'term41.lnk'
    $fixtureShortcut = [FixtureShortcut]::new()
    $fixtureShortcut.Path = $fixtureLink
    $fixtureRegistry.FailWrite = 'Software\Classes\terminal\shell\open\command'
    $fixtureRegistry.BeforeWriteFailure = {
        [IO.File]::WriteAllText((Join-Path $OverlapDirectory 'first-writing'), '')
        Wait-FixtureSignal (Join-Path $OverlapDirectory 'second-contending')
    }
    $fixtureScript = Join-Path $OverlapDirectory 'install_desktop_assets.ps1'
    $launcher = Join-Path $OverlapDirectory 'term41-desktop.exe'
    try { & $fixtureScript -Launcher $launcher }
    catch {
        if ($_.Exception.Message -notlike '*Fixture registry write failed*') { throw }
        if ($fixtureRegistry.Keys.Count -ne 0) { throw 'The first fixture registry was not restored' }
        return
    }
    throw 'The first fixture installation did not fail'
}

$source = Get-Content -LiteralPath (Join-Path $PSScriptRoot 'install_desktop_assets.ps1') -Raw
# Redirect all system access in a fixture copy before running it.
$bindings = [ordered]@{
    'if ($env:OS -ne ''Windows_NT'') { throw ''Run this installer on Windows.'' }'  = ''
    '$registry = [Microsoft.Win32.Registry]::CurrentUser'                           = '$registry = $fixtureRegistry'
    '$link = Join-Path ([Environment]::GetFolderPath(''Programs'')) ''term41.lnk''' = '$link = $fixtureLink'
    '$shell = New-Object -ComObject WScript.Shell'                                  = ''
    '$shortcut = $shell.CreateShortcut($link)'                                      = '$shortcut = $fixtureShortcut'
    '$sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value'          = '$sid = Split-Path -Leaf (Split-Path -Parent $fixtureLink)'
    '$acquired = $mutex.WaitOne()'                                                 = @'
if ($contentionSignal) {
    if ($mutex.WaitOne(0)) {
        $mutex.ReleaseMutex()
        throw 'The competing installer did not hold the mutex'
    }
    [IO.File]::WriteAllText($contentionSignal, '')
}
$acquired = $mutex.WaitOne()
'@
}
foreach ($entry in $bindings.GetEnumerator()) {
    if (!$source.Contains($entry.Key)) { throw "Installer binding changed: $($entry.Key)" }
    $source = $source.Replace($entry.Key, $entry.Value)
}
$directory = Join-Path ([IO.Path]::GetTempPath()) ("term41-installer-test-" + [guid]::NewGuid())
$null = New-Item -ItemType Directory -Path $directory
try {
    $fixtureScript = Join-Path $directory 'install_desktop_assets.ps1'
    $launcher = Join-Path $directory 'term41-desktop.exe'
    $fixtureLink = Join-Path $directory 'term41.lnk'
    Set-Content -LiteralPath $fixtureScript -Value $source
    $null = New-Item -ItemType File -Path $launcher, (Join-Path $directory 'term41.exe')
    foreach ($upgrade in $false, $true) {
        foreach ($failure in '', 'shortcut save', 'registry creation', 'registry write') {
            Test-Install -FixtureScript $fixtureScript -Launcher $launcher -FixtureLink $fixtureLink `
                -Upgrade $upgrade -Failure $failure
        }
    }
    foreach ($scenario in 'clean', 'legacy', 'missing shortcut', 'replacement', 'legacy replacement',
        'missing command', 'unrelated values') {
        Test-Uninstall -FixtureScript $fixtureScript -Launcher $launcher -FixtureLink $fixtureLink -Scenario $scenario
    }

    $testScript = $PSCommandPath
    $job = Start-Job -ScriptBlock { & $using:testScript -OverlapDirectory $using:directory }
    try {
        Wait-FixtureSignal (Join-Path $directory 'first-writing')
        Test-Install -FixtureScript $fixtureScript -Launcher $launcher -FixtureLink $fixtureLink `
            -ContentionSignal (Join-Path $directory 'second-contending')
        Receive-Job -Job $job -Wait
        if ($job.State -ne 'Completed') { throw "Overlap fixture failed: $($job.State)" }
    } finally {
        Stop-Job -Job $job
        Remove-Job -Job $job
    }
} finally {
    Remove-Item -LiteralPath $directory -Recurse
}
