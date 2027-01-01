# StartupSeconds is ENGINE_STARTUP_TIMEOUT of kanade-ipc, which `models activate`
# waits for too. Only a test passes less.
param([Parameter(Mandatory)][string]$Model, [ValidateRange(1, 90)][int]$StartupSeconds = 90)
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$location = Join-Path $env:ProgramW6432 'Kanade'
$engine = Join-Path $location 'kanade-engine.exe'
$ui = Join-Path $location 'kanade-ui.exe'
if (-not (Test-Path -LiteralPath $engine -PathType Leaf)) { throw 'The Kanade installation is missing.' }
$modelPath = (Resolve-Path -LiteralPath $Model).Path

function Get-State {
    $ErrorActionPreference = 'Continue'
    $json = & $ui models status 2>$null
    if ($LASTEXITCODE -eq 0) { return ($json | Out-String | ConvertFrom-Json) }
}

# An engine of the previous version that could not be stopped still takes the model.
try { & (Join-Path $PSScriptRoot 'start-engine.ps1') } catch { Write-Warning $_ }
# The engine answers only once its dictionaries are verified and loaded.
$deadline = [DateTime]::UtcNow.AddSeconds($StartupSeconds)
do {
    $state = Get-State
    if ($state -and $state.state -ne 'loading') { break }
    Start-Sleep -Milliseconds 400
} while ([DateTime]::UtcNow -lt $deadline)
if (-not $state) {
    throw "The installed engine did not answer within $StartupSeconds seconds. AI conversion is not enabled. Run this again, or enable it in the Kanade settings."
}
if (@($state.catalog).Count -ne 1 -or $state.catalog[0].id -ne 'tsumugi-s-f16') {
    throw 'The installed engine did not report the fixed Tsumugi model.'
}
$fixed = $state.catalog[0]
$hash = [Security.Cryptography.SHA256]::Create()
$stream = [IO.File]::OpenRead($modelPath)
try { $digest = [BitConverter]::ToString($hash.ComputeHash($stream)).Replace('-', '') }
finally { $stream.Dispose(); $hash.Dispose() }
if ($digest -ne $fixed.sha256) {
    throw 'The supplied GGUF does not match the installed Tsumugi worker.'
}
& $ui models activate $modelPath --accept-terms $fixed.terms_sha256
if ($LASTEXITCODE -ne 0) { throw 'The installed engine did not confirm Tsumugi activation.' }
Write-Output 'Tsumugi is qualified and enabled.'
