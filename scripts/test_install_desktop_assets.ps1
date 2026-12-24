$ErrorActionPreference = 'Stop'

class FixtureKey {
    [hashtable]$Values = @{}
    [hashtable]$SubKeys = @{}
    [bool]$FailWrite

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

    [FixtureKey] OpenSubKey([string]$path) { return $this.Keys[$path] }
    [FixtureKey] OpenSubKey([string]$path, [bool]$writable) { return $this.OpenSubKey($path) }
    [FixtureKey] CreateSubKey([string]$path) {
        $key = [FixtureKey]::new()
        $key.FailWrite = $path -eq $this.FailWrite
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

function Test-Install($fixtureScript, $launcher, $fixtureLink, $upgrade, $failure) {
    $root = 'Software\Classes\terminal'
    $command = "$root\shell\open\command"
    $fixtureRegistry = [FixtureRegistry]::new()
    $fixtureShortcut = [FixtureShortcut]::new()
    $fixtureShortcut.Path = $fixtureLink
    if ($upgrade) {
        $fixtureShortcut.Description = 'com.jesterhearts.term41'
        [IO.File]::WriteAllBytes($fixtureLink, [byte[]]@(0, 255, 42))
        $key = $fixtureRegistry.CreateSubKey($root)
        $key.SetValue('Term41Owner', $fixtureShortcut.Description, 'String')
        $key.SetValue('', '%USERPROFILE%\old', 'ExpandString')
        $key = $fixtureRegistry.CreateSubKey("$root\DefaultIcon")
        $key.SetValue('', [byte[]]@(1, 2, 3), 'Binary')
        $key.SetValue('Other', 42, 'DWord')
        if ($failure -ne 'registry creation') {
            foreach ($path in "$root\shell", "$root\shell\open", $command) {
                $key = $fixtureRegistry.CreateSubKey($path)
            }
            $key.SetValue('', 'old command', 'String')
        }
    }

    $before = Get-RegistrySnapshot $fixtureRegistry
    switch ($failure) {
        'shortcut save' { $fixtureShortcut.FailSave = $true }
        'registry creation' { $fixtureRegistry.FailCreate = $command }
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
        'replacement' {
            $commandKey.SetValue('', '"C:\Other\term41-desktop.exe" --terminal-uri "%1"', 'String')
        }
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
    & $fixtureScript -Uninstall
    if (Test-Path -LiteralPath $fixtureLink) { throw "Shortcut was not removed: $scenario" }
    switch ($scenario) {
        'replacement' {
            if ((Get-RegistrySnapshot $fixtureRegistry) -cne $before) {
                throw 'Replacement handler was changed'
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

$source = Get-Content -LiteralPath (Join-Path $PSScriptRoot 'install_desktop_assets.ps1') -Raw
# Redirect all system access in a fixture copy before running it.
$bindings = [ordered]@{
    'if ($env:OS -ne ''Windows_NT'') { throw ''Run this installer on Windows.'' }'  = ''
    '$registry = [Microsoft.Win32.Registry]::CurrentUser'                           = '$registry = $fixtureRegistry'
    '$link = Join-Path ([Environment]::GetFolderPath(''Programs'')) ''term41.lnk''' = '$link = $fixtureLink'
    '$shell = New-Object -ComObject WScript.Shell'                                  = ''
    '$shortcut = $shell.CreateShortcut($link)'                                      = '$shortcut = $fixtureShortcut'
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
    foreach ($scenario in 'clean', 'legacy', 'missing shortcut', 'replacement', 'unrelated values') {
        Test-Uninstall -FixtureScript $fixtureScript -Launcher $launcher -FixtureLink $fixtureLink -Scenario $scenario
    }
} finally {
    Remove-Item -LiteralPath $directory -Recurse
}
