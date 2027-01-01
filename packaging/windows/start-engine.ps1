param([string]$Engine = (Join-Path $PSScriptRoot 'kanade-engine.exe'))
$ErrorActionPreference = 'Stop'
if (-not (Test-Path -LiteralPath $Engine -PathType Leaf)) { throw 'The Kanade engine is missing. Repair the installation.' }

# An engine whose file an update has moved away keeps the endpoint. The installed
# engine finds such engines of this installation and session and stops them. This
# shell could not: a 32-bit one is told no image path of a 64-bit process.
$previous = Start-Process -FilePath $Engine -ArgumentList '--stop-previous' -PassThru
if (-not $previous.WaitForExit(90000)) { $previous.Kill() }

# The supervisor starts the engine and starts it again whenever it ends. It is
# the engine's own executable, so nothing here stays running. A second
# supervisor for the same user and session exits at once. None of this tells
# whether the engine gets to handle keys: `--await-engine` does.
Start-Process -FilePath $Engine -ArgumentList '--supervise'

# 64 is the answer of an engine from before this mode. Its file is then still in
# place until Windows restarts, and there is no newer one to change to.
if ($previous.ExitCode -notin 0, 64) {
    throw "A previous Kanade engine could not be stopped (exit code $($previous.ExitCode)). Sign out of Windows and sign in again."
}
