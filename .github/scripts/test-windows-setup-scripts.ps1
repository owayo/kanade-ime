# Run the scripts that set Kanade up for a user, and install.bat, against
# stand-ins for the installed programs. Nothing installed is read or changed:
# each case has a folder of its own in place of Program Files, and the message
# boxes appear on a desktop that is never shown.
$ErrorActionPreference = 'Stop'
$source = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../..')).Path
$scratch = Join-Path ([IO.Path]::GetTempPath()) ('kanade-setup-' + [Guid]::NewGuid().ToString('N'))
$windowed = Join-Path $scratch 'windowed.exe'
$console = Join-Path $scratch 'console.exe'
$desktop = Join-Path $scratch 'hidden-desktop.exe'
$digest = '0123456789abcdef' * 4
# A 32-bit host is given the 32-bit programs under the name of System32.
$system = if ([Environment]::Is64BitProcess) { 'System32' } else { 'Sysnative' }
$shells = [ordered]@{
    '64-bit' = Join-Path $env:SystemRoot "$system\WindowsPowerShell\v1.0\powershell.exe"
    '32-bit' = Join-Path $env:SystemRoot 'SysWOW64\WindowsPowerShell\v1.0\powershell.exe'
}
# No ANSI code page has all of these letters. Windows PowerShell compiles no C#
# when TEMP is in such a folder, as it is under some user names.
$temp = Join-Path $scratch "Zo$([char]0xEB) $([char]0xD55C)$([char]0xAE00) $([char]0x304B)"
$messages = @{
    Profile  = 'Windows の言語設定で、日本語のキーボードに Kanade を追加してください。'
    Engine   = 'インストールした版の変換エンジンを起動できませんでした。Windows にサインインし直してください。'
    Silent   = '変換エンジンが応答しないため、日本語を変換できません。'
    Settings = 'スタートメニューの「Kanade の設定」から開いてください。'
    Model    = 'AI 変換の準備を確認できませんでした。'
    Ready    = 'AI 変換の準備ができました。'
}
$stages = 'kanade-engine --enable-profile', 'kanade-engine --stop-previous', 'kanade-engine --supervise'
$awaited = 'kanade-engine --await-engine'

function Add-Program([string]$Program, [string]$Path) {
    # A link, since a scanner would look at every new copy before it starts.
    New-Item -ItemType HardLink -Path $Path -Value $Program | Out-Null
}
function New-Case([string[]]$Answers = @()) {
    $folder = Join-Path $scratch ([Guid]::NewGuid().ToString('N').Substring(0, 8))
    $product = Join-Path $folder 'Program Files\Kanade'
    New-Item -ItemType Directory -Path (Join-Path $product 'models') | Out-Null
    foreach ($script in 'start-engine.ps1', 'setup-user.ps1', 'enable-profile.ps1', 'enable-tsumugi.ps1') {
        Copy-Item -LiteralPath (Join-Path $source "packaging/windows/$script") -Destination $product
    }
    Add-Program $windowed (Join-Path $product 'kanade-engine.exe')
    Add-Program $console (Join-Path $product 'kanade-ui.exe')
    $model = Join-Path $product 'models\tsumugi.gguf'
    Set-Content -LiteralPath $model -Value 'synthetic model'
    $answers = @("sha256=$((Get-FileHash -LiteralPath $model -Algorithm SHA256).Hash.ToLowerInvariant())") + $Answers
    [IO.File]::WriteAllLines((Join-Path $product 'answers.txt'), [string[]]$answers)
    [pscustomobject]@{ Folder = $folder; Programs = Split-Path $product; Product = $product; Model = $model }
}
function Invoke-Program($Case, [string]$File, [string]$Arguments, [hashtable]$Variables = @{}) {
    $start = [Diagnostics.ProcessStartInfo]::new($File, $Arguments)
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $start.EnvironmentVariables['TEMP'] = $start.EnvironmentVariables['TMP'] = $temp
    $start.EnvironmentVariables['ProgramW6432'] = $Case.Programs
    # PowerShell 7 hands down module folders that Windows PowerShell cannot use.
    $start.EnvironmentVariables.Remove('PSModulePath')
    foreach ($name in $Variables.Keys) { $start.EnvironmentVariables[$name] = $Variables[$name] }
    $process = [Diagnostics.Process]::Start($start)
    try {
        $output = $process.StandardOutput.ReadToEndAsync()
        $errors = $process.StandardError.ReadToEndAsync()
        if (-not $process.WaitForExit(330000)) { $process.Kill(); throw "$File did not return." }
        [pscustomobject]@{ ExitCode = $process.ExitCode; Output = ($output.Result + $errors.Result).Trim() }
    } finally { $process.Dispose() }
}
function Test-Said($Run, [string]$Text) {
    # PowerShell breaks the text of an error anywhere to fit its console.
    ($Run.Output -replace '\s').Contains($Text -replace '\s')
}
function Assert-Calls($Case, [string[]]$Expected, [string]$Label) {
    # The supervisor and the settings window are started and not waited for.
    $log = Join-Path $Case.Product 'calls.log'
    $deadline = [DateTime]::UtcNow.AddSeconds(15)
    do {
        $calls = @(if (Test-Path -LiteralPath $log) { [IO.File]::ReadAllLines($log) | Where-Object { $_ -ne 'kanade-ui models status' } })
        if ($calls.Count -ge $Expected.Count) { break }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    if ((($calls | Sort-Object) -join "`n") -cne (($Expected | Sort-Object) -join "`n")) { throw "${Label}: unexpected calls: $($calls -join '; ')" }
}

# The finish button of setup, with the arguments that the bundle gives it.
[xml]$bundle = Get-Content -LiteralPath (Join-Path $source 'packaging/windows/Bundle.wxs') -Raw
$finish = $bundle.SelectSingleNode("//*[local-name()='WixStandardBootstrapperApplication']")
if ($finish.LaunchTarget -cne '[System64Folder]WindowsPowerShell\v1.0\powershell.exe') { throw 'The finish button does not start the 64-bit Windows PowerShell.' }
function Invoke-FinishButton([string]$Shell, $Case, [int]$UseModel) {
    $arguments = $finish.LaunchArguments.Replace('[ProgramFiles64Folder]', "$($Case.Programs)\").Replace('[UseTsumugi]', "$UseModel").Replace('[ModelTermsDigest]', $digest)
    if ($arguments -match '\[') { throw "Unknown variable in the bundle: $arguments" }
    $shown = Join-Path $Case.Folder 'shown.txt'
    $run = Invoke-Program $Case $desktop "`"$shown`" 300" @{ KANADE_TEST_COMMAND = "`"$($shells[$Shell])`" $arguments" }
    [pscustomobject]@{ ExitCode = $run.ExitCode; Output = $run.Output; Boxes = @(if (Test-Path -LiteralPath $shown) { [IO.File]::ReadAllLines($shown) }) }
}
function Test-FinishButton([string]$Shell, [int]$UseModel, [string[]]$Answers, [string[]]$Problems, [string[]]$Without = @()) {
    $label = "$Shell, model $UseModel, $(if ($Problems) { $Problems -join ' and ' } else { 'no' }) problem"
    $case = New-Case $Answers
    foreach ($name in $Without) { Remove-Item -LiteralPath (Join-Path $case.Product $name) }
    $result = Invoke-FinishButton $Shell $case $UseModel
    $label += " [$($result.Output)]"
    if ($result.ExitCode -ne [int][bool]$Problems) { throw "${label}: exit code $($result.ExitCode). $($result.Boxes)" }
    # Every stage runs once, whatever became of the others. There is nothing to
    # wait for after an engine that was not started, and no model for one that
    # does not answer or is not there.
    $last = @(if ('Engine' -notin $Problems) { $awaited })
    if (-not $UseModel) { $last += 'kanade-ui' } elseif ('Silent' -notin $Problems -and 'kanade-engine.exe' -notin $Without) { $last += "kanade-ui models activate $($case.Model) --accept-terms $digest" }
    Assert-Calls $case (@($stages + $last) | Where-Object { "$(($_ -split ' ')[0]).exe" -notin $Without }) $label
    if (-not $UseModel -and -not $Problems) {
        if ($result.Boxes) { throw "${label}: a message was shown: $($result.Boxes)" }
        return
    }
    if ($result.Boxes.Count -ne 1) { throw "${label}: $($result.Boxes.Count) messages were shown." }
    $title, $position, $text = $result.Boxes[0] -split "`t"
    if ($title -cne 'Kanade インストーラー') { throw "${label}: unexpected title: $title" }
    # The settings window opens at the same time and would cover the message.
    if (-not $UseModel -and $position -ne 'topmost') { throw "${label}: the message can be covered." }
    $expected = @($Problems)
    if ($UseModel -and 'Model' -notin $Problems) { $expected += 'Ready' }
    foreach ($key in $messages.Keys) {
        if ($text.Contains($messages[$key]) -ne ($key -in $expected)) { throw "${label}: unexpected message: $text" }
    }
}

New-Item -ItemType Directory -Path $scratch, $temp | Out-Null
try {
    $compiler = Join-Path $env:SystemRoot 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
    # The engine is a windowed program. The settings program is a console one
    # whose manifest keeps Windows from opening a console for it.
    & $compiler /nologo /target:winexe /platform:x64 "/out:$windowed" (Join-Path $PSScriptRoot 'setup-stand-in.cs')
    if ($LASTEXITCODE) { throw 'Could not compile the windowed stand-in.' }
    & $compiler /nologo /target:exe /platform:x64 "/win32manifest:$(Join-Path $source 'packaging/windows/kanade-ui.manifest')" "/out:$console" (Join-Path $PSScriptRoot 'setup-stand-in.cs')
    if ($LASTEXITCODE) { throw 'Could not compile the console stand-in.' }
    & $compiler /nologo /target:winexe /platform:x64 "/out:$desktop" (Join-Path $PSScriptRoot 'hidden-desktop.cs')
    if ($LASTEXITCODE) { throw 'Could not compile the hidden desktop.' }

    foreach ($model in 0, 1) {
        Test-FinishButton '64-bit' $model @() @()
        Test-FinishButton '64-bit' $model @('kanade-engine --enable-profile=1') @('Profile')
        Test-FinishButton '64-bit' $model @('kanade-engine --stop-previous=1') @('Engine')
    }
    Test-FinishButton '64-bit' 0 @('kanade-engine --await-engine=1') @('Silent')
    Test-FinishButton '64-bit' 1 @('kanade-engine --await-engine=1') @('Silent', 'Model')
    # Nothing at all can be done with an engine that is not there.
    Test-FinishButton '64-bit' 0 @() @('Profile', 'Engine') @('kanade-engine.exe')
    Test-FinishButton '64-bit' 1 @() @('Profile', 'Engine', 'Model') @('kanade-engine.exe')
    # The scripts do not depend on the shell that runs them.
    Test-FinishButton '32-bit' 0 @('kanade-engine --enable-profile=1') @('Profile')
    Test-FinishButton '32-bit' 1 @() @()
    Test-FinishButton '64-bit' 0 @('kanade-engine --enable-profile=1', 'kanade-engine --stop-previous=1') @('Profile', 'Engine')
    # The file of an older engine can stay in place until Windows restarts. It
    # knows none of the modes, and there is no newer engine to change to yet.
    # Its own setup has enabled the profile.
    Test-FinishButton '64-bit' 0 @('kanade-engine --enable-profile=64', 'kanade-engine --stop-previous=64', 'kanade-engine --await-engine=64') @()
    Test-FinishButton '64-bit' 1 @('kanade-ui models activate=1') @('Model')
    Test-FinishButton '64-bit' 1 @('kanade-ui models activate=1', 'kanade-engine --enable-profile=1') @('Model', 'Profile')
    Test-FinishButton '64-bit' 0 @() @('Settings') @('kanade-ui.exe')
    Write-Output 'The finish button runs every stage and names each one that failed.'

    function Test-ModelScript([string[]]$Answers, [int]$ExitCode, [string]$Message, [int]$Activations, [string]$Options = '', [scriptblock]$Change) {
        $case = New-Case $Answers
        if ($Change) { & $Change $case }
        $run = Invoke-Program $case $shells['64-bit'] "-NoLogo -NoProfile -ExecutionPolicy RemoteSigned -File `"$($case.Product)\enable-tsumugi.ps1`" -Model `"$($case.Model)`" $Options"
        if ($run.ExitCode -ne $ExitCode -or -not (Test-Said $run $Message)) { throw "enable-tsumugi.ps1 ($Answers): exit code $($run.ExitCode), $($run.Output)" }
        $activation = "kanade-ui models activate $($case.Model) --accept-terms $('a' * 64)"
        Assert-Calls $case ($stages[1..2] + @($activation) * $Activations) "enable-tsumugi.ps1 ($Answers)"
    }
    $enabled = 'Tsumugi is qualified and enabled.'
    Test-ModelScript @() 0 $enabled 1
    Test-ModelScript @('serving-after=3') 0 $enabled 1
    # A short limit in place of the 90 seconds, which a test of kanade-engine
    # compares with the limit of the activation command.
    Test-ModelScript @('serving-after=600') 1 'The installed engine did not answer within 3 seconds.' 0 '-StartupSeconds 3'
    Test-ModelScript @() 1 'The supplied GGUF does not match the installed Tsumugi worker.' 0 '' { param($case) Set-Content -LiteralPath $case.Model -Value 'another file' }
    Test-ModelScript @('kanade-ui models activate=1') 1 'The installed engine did not confirm Tsumugi activation.' 1
    Test-ModelScript @('kanade-engine --stop-previous=1') 0 $enabled 1
    Write-Output 'The model script waits for the engine and checks the model before it enables it.'

    function Test-InstallBatch([int]$Setup, [string[]]$Answers, [int]$ExitCode, [string[]]$Hints, [switch]$Model, [switch]$WithoutFile, [switch]$WithoutEngine) {
        $case = New-Case $Answers
        $label = "install.bat (setup $Setup, $Answers, model $Model, without its file $WithoutFile, without the engine $WithoutEngine)"
        if ($WithoutFile) { Remove-Item -LiteralPath $case.Model }
        if ($WithoutEngine) { Remove-Item -LiteralPath (Join-Path $case.Product 'kanade-engine.exe') }
        Copy-Item -LiteralPath (Join-Path $source 'install.bat') -Destination $case.Folder
        Add-Program $windowed (Join-Path $case.Folder 'kanade-ime-x86_64-pc-windows-msvc.exe')
        [IO.File]::WriteAllText((Join-Path $case.Folder 'answers.txt'), "kanade-ime=$Setup")
        $option = if ($Model) { ' --accept-tsumugi-terms' } else { '' }
        $run = Invoke-Program $case (Join-Path $env:SystemRoot "$system\cmd.exe") "/d /c `"`"$($case.Folder)\install.bat`"$option`""
        if ($run.ExitCode -ne $ExitCode) { throw "${label}: exit code $($run.ExitCode), $($run.Output)" }
        foreach ($hint in $profileHint, $engineHint, $silentHint, $modelHint) {
            if ((Test-Said $run $hint) -ne ($hint -in $Hints)) { throw "${label}: $($run.Output)" }
        }
        $expected = if ($Setup -notin 0, 3010 -or $WithoutEngine) { @() } else { $stages }
        if (-not $Setup -and $engineHint -notin $Hints) { $expected += $awaited }
        if ($Model -and -not $WithoutFile -and -not $WithoutEngine -and -not $Setup -and $silentHint -notin $Hints) { $expected += $stages[1..2] + "kanade-ui models activate $($case.Model) --accept-terms $('a' * 64)" }
        Assert-Calls $case $expected $label
    }
    $profileHint = 'Kanade was not added to your input methods.'
    $engineHint = 'The installed conversion engine was not started.'
    $silentHint = 'The conversion engine does not answer'
    $modelHint = 'Bundled Tsumugi model is missing.'
    Test-InstallBatch 0 @() 0 @()
    Test-InstallBatch 3010 @() 3010 @() -Model
    Test-InstallBatch 1603 @() 1603 @()
    Test-InstallBatch 0 @('kanade-engine --enable-profile=1') 1 @($profileHint)
    Test-InstallBatch 3010 @('kanade-engine --enable-profile=1') 1 @($profileHint)
    Test-InstallBatch 0 @('kanade-engine --stop-previous=1') 1 @($engineHint)
    Test-InstallBatch 0 @('kanade-engine --await-engine=1') 1 @($silentHint)
    Test-InstallBatch 0 @('kanade-engine --await-engine=1') 1 @($silentHint) -Model
    # Ended by somebody, which Windows tells with a large number.
    Test-InstallBatch 0 @('kanade-engine --await-engine=1067') 1 @($silentHint)
    Test-InstallBatch 0 @('kanade-engine --await-engine=-1073741819') 1 @($silentHint)
    Test-InstallBatch 0 @('kanade-engine --await-engine=64') 0 @()
    Test-InstallBatch 3010 @('kanade-engine --enable-profile=64', 'kanade-engine --stop-previous=64') 3010 @()
    Test-InstallBatch 0 @() 1 @($profileHint, $engineHint) -Model -WithoutEngine
    Test-InstallBatch 0 @() 0 @() -Model
    Test-InstallBatch 0 @() 2 @($modelHint) -Model -WithoutFile
    Test-InstallBatch 0 @('kanade-engine --enable-profile=1', 'kanade-engine --stop-previous=1') 1 @($profileHint, $engineHint) -Model
    Write-Output 'install.bat runs every stage and returns a failure of any of them.'
} finally {
    # The stand-ins that nobody waited for have little left to do.
    $deadline = [DateTime]::UtcNow.AddSeconds(10)
    while ((Test-Path -LiteralPath $scratch) -and [DateTime]::UtcNow -lt $deadline) {
        Remove-Item -LiteralPath $scratch -Recurse -Force -ErrorAction SilentlyContinue
        Start-Sleep -Milliseconds 100
    }
}
