# Exercise the setup launcher with disposable copies of a built engine, from
# both Windows PowerShells: setup starts the 64-bit one, and install.bat the one
# of its parent. The engines have an endpoint and a data directory of their own.
# More of how a previous image is told apart is tested by `cargo test -p
# kanade-engine --test windows_setup`, the supervisor by `windows_supervisor`.
#
# The copies have a file name of their own. The engine looks only at processes
# with its own file name, so a defect in what it compares cannot end the engine
# of whoever runs this.
param([string]$Engine = (Join-Path $PSScriptRoot '../../target/debug/kanade-engine.exe'))
$ErrorActionPreference = 'Stop'
$Engine = (Resolve-Path -LiteralPath $Engine).Path
$scratch = Join-Path ([IO.Path]::GetTempPath()) ('kanade-recovery-' + [Guid]::NewGuid().ToString('N'))
$file = "engine-of-recovery-$PID.exe"
# A 32-bit host is given the 32-bit programs under the name of System32.
$system = if ([Environment]::Is64BitProcess) { 'System32' } else { 'Sysnative' }
# No ANSI code page has all of these letters. Windows PowerShell compiles no C#
# when TEMP is in such a folder, as it is under some user names.
$temp = Join-Path $scratch "Zo$([char]0xEB) $([char]0xD55C)$([char]0xAE00) $([char]0x304B)"
$variables = 'TEMP', 'TMP', 'KANADE_INSTANCE', 'KANADE_DATA_DIR', 'KANADE_RUST_DICTIONARY'
$saved = @{}
foreach ($name in $variables) { $saved[$name] = [Environment]::GetEnvironmentVariable($name) }

function Get-Supervisor([string]$Image) {
    # Its engine finds no dictionary, ends and is started again all the time.
    @(Get-CimInstance Win32_Process -Filter "Name='$file'" | Where-Object {
        $_.ExecutablePath -eq $Image -and $_.CommandLine -match '--supervise\s*$'
    })
}
function Wait-Supervisor([string]$Image) {
    # A second supervisor of one endpoint is there for a moment, and exits.
    $deadline = [DateTime]::UtcNow.AddSeconds(60)
    do {
        $found = @(Get-Supervisor $Image)
        if ($found.Count -eq 1) { return $found[0].ProcessId }
        Start-Sleep -Milliseconds 100
    } until ([DateTime]::UtcNow -gt $deadline)
    throw "Expected one supervisor of $Image, found $($found.Count)."
}
function Invoke-Launcher([string]$Shell, [string]$Folder, [int]$ExitCode = 0) {
    $run = Start-Process -FilePath $Shell -WindowStyle Hidden -PassThru -ArgumentList (
        '-NoLogo -NoProfile -NonInteractive -ExecutionPolicy RemoteSigned -File "{0}" -Engine "{1}"' -f (Join-Path $Folder 'start-engine.ps1'), (Join-Path $Folder $file)
    )
    # Not -Wait: that also waits for the supervisor the launcher leaves running.
    if (-not $run.WaitForExit(200000)) {
        $run.Kill()
        throw 'The launcher did not return.'
    }
    if ($run.ExitCode -ne $ExitCode) { throw "The launcher returned $($run.ExitCode) and not $ExitCode." }
}
function Invoke-Patiently([scriptblock]$Action) {
    # A scanner can hold a program for a moment after it was written.
    $deadline = [DateTime]::UtcNow.AddSeconds(20)
    while ($true) {
        try { return & $Action } catch { if ([DateTime]::UtcNow -gt $deadline) { throw } }
        Start-Sleep -Milliseconds 100
    }
}
function New-Installation([string]$Folder) {
    New-Item -ItemType Directory -Path $Folder | Out-Null
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot '../../packaging/windows/start-engine.ps1') -Destination $Folder
}
function Update-Image([string]$Image, [string]$Moved, [int]$Minutes) {
    # Windows Installer moves a file in use and puts the new one in its place.
    # A supervisor that finds no file there stops by itself, so be quick.
    $new = Join-Path $rollback "$Moved.new"
    Copy-Item -LiteralPath $Engine -Destination $new
    Invoke-Patiently { (Get-Item -LiteralPath $new).LastWriteTimeUtc = [DateTime]::UtcNow.AddMinutes($Minutes) }
    Invoke-Patiently { Move-Item -LiteralPath $Image -Destination (Join-Path $rollback $Moved) }
    Invoke-Patiently { Move-Item -LiteralPath $new -Destination $Image }
}
function Test-Launcher([string]$Name, [string]$Shell) {
    $folder = Join-Path $scratch "$Name\Kanade"
    $image = Join-Path $folder $file
    New-Installation $folder
    $env:KANADE_INSTANCE = "recovery-$PID-$Name"

    # Without an image there is nothing to start, and no engine to convert.
    Invoke-Launcher $Shell $folder 1
    if (@(Get-Supervisor $image).Count) { throw 'Something was started without an image.' }

    Copy-Item -LiteralPath $Engine -Destination $image
    Invoke-Launcher $Shell $folder
    $current = Wait-Supervisor $image
    # A current engine is left alone.
    Invoke-Launcher $Shell $folder
    if ((Wait-Supervisor $image) -ne $current) { throw 'A current engine was stopped.' }

    # Setup can install a build made before the user signed in, or one that
    # seems to be made later. Replace the image in both timestamp orders.
    foreach ($minutes in -60, 5) {
        $previous = $current
        Update-Image $image "$Name$minutes.rbf" $minutes
        if ((Wait-Supervisor $image) -ne $previous) { throw 'The previous supervisor did not wait for the launcher.' }
        Invoke-Launcher $Shell $folder
        $current = Wait-Supervisor $image
        if ($current -eq $previous) { throw 'An engine of the previous image kept running.' }
    }
    # Even a future build timestamp must not force a second restart.
    Invoke-Launcher $Shell $folder
    if ((Wait-Supervisor $image) -ne $current) { throw 'The updated engine was stopped on relaunch.' }
    Write-Output "${Name}: kept the current supervisor and replaced previous images regardless of build time."
}

$rollback = Join-Path $scratch 'Config.Msi'
New-Item -ItemType Directory -Path $scratch, $temp, $rollback | Out-Null
try {
    $env:TEMP = $env:TMP = $temp
    $env:KANADE_DATA_DIR = Join-Path $scratch 'data'
    $env:KANADE_RUST_DICTIONARY = Join-Path $scratch 'no-such-dictionary.knd'
    # Another installation with a previous image is none of the launcher's business.
    $other = Join-Path $scratch 'other\Kanade'
    $otherImage = Join-Path $other $file
    New-Installation $other
    Copy-Item -LiteralPath $Engine -Destination $otherImage
    $env:KANADE_INSTANCE = "recovery-$PID-other"
    Start-Process -FilePath $otherImage -ArgumentList '--supervise'
    $elsewhere = Wait-Supervisor $otherImage
    Update-Image $otherImage 'other.rbf' 0

    Test-Launcher '64-bit' (Join-Path $env:SystemRoot "$system\WindowsPowerShell\v1.0\powershell.exe")
    Test-Launcher '32-bit' (Join-Path $env:SystemRoot 'SysWOW64\WindowsPowerShell\v1.0\powershell.exe')
    if ((Wait-Supervisor $otherImage) -ne $elsewhere) { throw 'An engine of another installation was stopped.' }
} finally {
    foreach ($name in $variables) {
        if ($null -eq $saved[$name]) { Remove-Item -LiteralPath "Env:$name" -ErrorAction SilentlyContinue }
        else { Set-Item -LiteralPath "Env:$name" -Value $saved[$name] }
    }
    $deadline = [DateTime]::UtcNow.AddSeconds(20)
    do {
        # The supervisors first, or they would start their engines again.
        Get-CimInstance Win32_Process -Filter "Name='$file'" |
            Where-Object { $_.ExecutablePath -and $_.ExecutablePath.StartsWith("$scratch\") } |
            Sort-Object { $_.CommandLine -notmatch '--supervise' } |
            ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
        Start-Sleep -Milliseconds 100
        Remove-Item -LiteralPath $scratch -Recurse -Force -ErrorAction SilentlyContinue
    } while ((Test-Path -LiteralPath $scratch) -and [DateTime]::UtcNow -lt $deadline)
}
