# Install, open and remove the Windows downloads the way a player would.
# Run it on a throwaway Windows computer: it installs for the current user.
param(
    [Parameter(Mandatory)][string]$Tag,
    [Parameter(Mandatory)][string]$Folder,
    [Parameter(Mandatory)][string]$Shots
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
Add-Type -AssemblyName System.Drawing, System.Windows.Forms
$version = $Tag -replace '^vardis-v', ''
$work = Join-Path ([IO.Path]::GetTempPath()) ([IO.Path]::GetRandomFileName())
New-Item -ItemType Directory -Force $work, $Shots | Out-Null
$installed = Join-Path $env:LOCALAPPDATA 'Programs\Vardis'
$shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'Vardis.lnk'
$key = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Vardis'

function Assert-Version([string]$program) {
    $out = Join-Path $work 'version.txt'
    $run = Start-Process $program '--version' -Wait -PassThru -RedirectStandardOutput $out
    $text = (Get-Content -Raw $out).Trim()
    if ($run.ExitCode -ne 0 -or $text -notmatch "^Vardis $([regex]::Escape($version)) \(git [0-9a-f]{40}\)$") {
        throw "wrong version: $text"
    }
}

# Open the offline demo, wait for its window, and check that it drew something.
function Assert-Opens([string]$program, [string]$shot) {
    $log = Join-Path $work "$shot.log"
    $app = Start-Process $program '--demo', '--view', 'fittings' -PassThru -RedirectStandardError $log
    try {
        foreach ($i in 1..60) {
            Start-Sleep 1
            $app.Refresh()
            if ($app.HasExited) { Get-Content -Tail 30 $log; throw "$program closed by itself" }
            if ($app.MainWindowHandle -ne 0 -and $app.MainWindowTitle -like 'Vardis*') { break }
        }
        if ($app.MainWindowTitle -notlike 'Vardis*') { Get-Content -Tail 30 $log; throw "$program opened no window" }
        $colours = 0
        foreach ($i in 1..30) {
            $area = [Windows.Forms.Screen]::PrimaryScreen.Bounds
            $image = [Drawing.Bitmap]::new($area.Width, $area.Height)
            $canvas = [Drawing.Graphics]::FromImage($image)
            $canvas.CopyFromScreen($area.Location, [Drawing.Point]::Empty, $area.Size)
            $image.Save((Join-Path $Shots "$shot.png"))
            $seen = [Collections.Generic.HashSet[int]]::new()
            for ($y = 0; $y -lt $area.Height; $y += 3) {
                for ($x = 0; $x -lt $area.Width; $x += 3) { [void]$seen.Add($image.GetPixel($x, $y).ToArgb()) }
            }
            $canvas.Dispose(); $image.Dispose()
            $colours = $seen.Count
            if ($colours -ge 200) { break }
            Start-Sleep 1
        }
        if ($colours -lt 200) { throw "$program drew an empty window ($colours colours)" }
        $app.Refresh()
        if ($app.HasExited) { throw "$program closed after opening" }
        Write-Host "[qa] $shot opened and drew $colours colours"
    } finally {
        if (-not $app.HasExited) { $app.Kill(); $app.WaitForExit() }
    }
}

Expand-Archive (Join-Path $Folder "Vardis-$version-windows-x64-portable.zip") $work
$portable = Join-Path $work 'Vardis\vardis.exe'
Assert-Version $portable
Assert-Opens $portable 'portable'

$setup = Join-Path $Folder "Vardis-$version-windows-x64-setup.exe"
$run = Start-Process $setup '/S' -Wait -PassThru
if ($run.ExitCode -ne 0) { throw "the installer failed with $($run.ExitCode)" }
$program = Join-Path $installed 'vardis.exe'
Assert-Version $program
if (-not (Test-Path $shortcut)) { throw 'no Start menu entry' }
if ((Get-ItemProperty $key).DisplayVersion -ne $version) { throw 'not listed in Installed apps' }
Assert-Opens $program 'installed'

$data = Join-Path $env:APPDATA 'infiquetra\vardis'
New-Item -ItemType Directory -Force $data | Out-Null
Set-Content (Join-Path $data 'mine.txt') 'keep'
# The uninstaller copies itself elsewhere and returns at once, so wait for it.
Start-Process (Join-Path $installed 'uninstall.exe') '/S' -Wait
foreach ($i in 1..30) { if (-not (Test-Path $installed)) { break }; Start-Sleep 1 }
if ((Test-Path $installed) -or (Test-Path $shortcut) -or (Test-Path $key)) { throw 'removal left files behind' }
if ((Get-Content (Join-Path $data 'mine.txt')) -ne 'keep') { throw "removal touched the player's data" }
Write-Host '[qa] Windows downloads install, open and come out cleanly'
