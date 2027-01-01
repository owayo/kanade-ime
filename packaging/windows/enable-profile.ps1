$ErrorActionPreference = 'Stop'
# The installed engine enables the profile. A script would need C# for that, and
# Windows PowerShell compiles none when the path of TEMP has a character outside
# the system's ANSI code page. A busy disk can hold up a program that is new to
# it, so this waits as long as for the first answer of the engine.
$step = Start-Process -FilePath (Join-Path $PSScriptRoot 'kanade-engine.exe') -ArgumentList '--enable-profile' -PassThru
if (-not $step.WaitForExit(90000)) { $step.Kill() }
# 64 is the answer of an engine from before this mode, as in start-engine.ps1.
# The setup that installed it has enabled the profile already.
if ($step.ExitCode -notin 0, 64) {
    throw "Windows could not enable the Japanese Kanade input profile for the current user (exit code $($step.ExitCode))."
}
