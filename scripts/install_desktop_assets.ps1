# Install a per-user shortcut and terminal: handler without changing machine settings.
[CmdletBinding()]
param(
    [string]$Launcher,
    [switch]$Uninstall
)
$ErrorActionPreference = 'Stop'
if ($env:OS -ne 'Windows_NT') { throw 'Run this installer on Windows.' }
$root = 'HKCU:\Software\Classes\terminal'
$id = 'com.jesterhearts.term41'
$link = Join-Path ([Environment]::GetFolderPath('Programs')) 'term41.lnk'
$shell = New-Object -ComObject WScript.Shell
$shortcut = $shell.CreateShortcut($link)
$registered = Test-Path -LiteralPath $root
$owned = $registered -and (Get-Item -LiteralPath $root).GetValue('Term41Owner') -eq $id
$ours = $shortcut.Description -eq $id

if ($Uninstall) {
    if ($owned) { Remove-Item -LiteralPath $root -Recurse }
    if ($ours) { Remove-Item -LiteralPath $link }
    return
}
if ($registered -and !$owned) { throw 'Another user-level terminal: handler already exists.' }
if ((Test-Path -LiteralPath $link) -and !$ours) { throw "Shortcut already exists: $link" }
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
$shortcut.Save()
if (!$registered) { New-Item -Path $root | Out-Null }
Set-ItemProperty -LiteralPath $root -Name Term41Owner -Value $id
Set-Item -LiteralPath $root -Value 'URL:term41 terminal'
Set-ItemProperty -LiteralPath $root -Name 'URL Protocol' -Value ''
foreach ($key in 'DefaultIcon', 'shell', 'shell\open', 'shell\open\command') {
    if (!(Test-Path -LiteralPath "$root\$key")) { New-Item -Path "$root\$key" | Out-Null }
}
Set-Item -LiteralPath "$root\DefaultIcon" -Value ('"{0}",0' -f $exe)
Set-Item -LiteralPath "$root\shell\open\command" -Value ('"{0}" --terminal-uri "%1"' -f $exe)
