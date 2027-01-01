param([ValidateSet(0, 1)][int]$UseModel = 0, [ValidatePattern('^[0-9a-f]{64}$')][string]$AcceptedTerms)
$ErrorActionPreference = 'Stop'
if ($UseModel -and -not $AcceptedTerms) { throw 'The accepted model terms are required.' }
$ui = Join-Path $PSScriptRoot 'kanade-ui.exe'
$title = 'Kanade インストーラー'

# Setup starts this script without a window, so an error that only ends it is
# never seen. Every stage runs whatever became of the others, and the user is
# told which ones failed and what to do. The causes show only in a console.
$problems = @()
function Test-Stage([scriptblock]$Stage) {
    try { & $Stage | Out-Null; $true } catch { Write-Warning $_; $false }
}
function Wait-Process($Process) {
    try {
        while (-not $Process.WaitForExit(100)) { if ($window) { [Windows.Forms.Application]::DoEvents() } }
        $Process.ExitCode
    } finally { $Process.Dispose() }
}
# The installed engine has been started, and that is all that is known of it.
# It waits for itself here for as long as it may take to start.
function Wait-Engine {
    $code = Wait-Process (Start-Process -FilePath (Join-Path $PSScriptRoot 'kanade-engine.exe') -ArgumentList '--await-engine' -PassThru)
    # 64 is the answer of an engine from before this mode, as in start-engine.ps1.
    if ($code -notin 0, 64) { throw "The conversion engine does not answer (exit code $code)." }
}

$window = $null
if ($UseModel) {
    Add-Type -AssemblyName System.Windows.Forms
    [Windows.Forms.Application]::EnableVisualStyles()
    $window = [Windows.Forms.Form]::new()
    $window.Text = $title
    $window.StartPosition = 'CenterScreen'
    $window.FormBorderStyle = 'FixedDialog'
    $window.ControlBox = $false
    $window.ClientSize = [Drawing.Size]::new(380, 90)
    $label = [Windows.Forms.Label]::new()
    $label.SetBounds(18, 16, 344, 24)
    $label.Text = 'AI 変換に使うモデルを検証しています。'
    $bar = [Windows.Forms.ProgressBar]::new()
    $bar.SetBounds(18, 49, 344, 15)
    $bar.Style = 'Marquee'
    $window.Controls.AddRange(@($label, $bar))
    $window.Show()
    $window.Refresh()
}

if (-not (Test-Stage { & (Join-Path $PSScriptRoot 'enable-profile.ps1') })) {
    $problems += '日本語の入力方式に Kanade を追加できませんでした。Windows の言語設定で、日本語のキーボードに Kanade を追加してください。'
}
$started = Test-Stage { & (Join-Path $PSScriptRoot 'start-engine.ps1') }
if (-not $started) {
    $problems += 'インストールした版の変換エンジンを起動できませんでした。Windows にサインインし直してください。'
}
$silent = '変換エンジンが応答しないため、日本語を変換できません。Windows にサインインし直してください。直らないときは、スタートメニューの「Kanade の設定」を開き、表示される理由を確認してください。'
$text = 'Kanade はインストールされました。'
if ($UseModel) {
    # An engine of the previous version that could not be stopped still takes
    # the model, and there is no new one to wait for. The activation waits for
    # an engine as well, and would only wait once more for one that is silent,
    # or in vain for one that is not there.
    $served = if ($started) { Test-Stage { Wait-Engine } } else { Test-Path -LiteralPath (Join-Path $PSScriptRoot 'kanade-engine.exe') -PathType Leaf }
    if ($started -and -not $served) { $problems += $silent }
    $activated = $served -and (Test-Stage {
        $model = Join-Path $PSScriptRoot 'models\tsumugi.gguf'
        $process = Start-Process -FilePath $ui -ArgumentList "models activate `"$model`" --accept-terms $AcceptedTerms" -WindowStyle Hidden -PassThru
        if ((Wait-Process $process) -ne 0) { throw 'Model activation failed' }
    })
    if (-not $activated) {
        $problems += 'AI 変換の準備を確認できませんでした。Kanade の設定の「入力・変換」で状態を確認してください。'
    } elseif ($problems) {
        $text = 'AI 変換の準備ができました。'
    } else {
        $text = 'AI 変換の準備ができました。日本語の入力方式で Kanade を選んでください。'
    }
} else {
    if (-not (Test-Stage { Start-Process -FilePath $ui })) {
        $problems += '設定画面を開けませんでした。スタートメニューの「Kanade の設定」から開いてください。'
    }
    # The window does not wait for this. A slow disk can hold up the first start.
    if ($started -and -not (Test-Stage { Wait-Engine })) { $problems += $silent }
    # The settings window says that setup is complete.
    if (-not $problems) { return }
    Add-Type -AssemblyName System.Windows.Forms
    [Windows.Forms.Application]::EnableVisualStyles()
}

$icon = if ($problems) { 'Warning' } else { 'None' }
# Without a window of this script there is the one of the settings, which opens
# about now and must not cover the message. The type has no name for MB_TOPMOST.
$options = [Enum]::ToObject([Windows.Forms.MessageBoxOptions], $(if ($window) { 0 } else { 0x40000 }))
[void][Windows.Forms.MessageBox]::Show($window, (@($text) + $problems -join "`n`n"), $title, 'OK', $icon, 'Button1', $options)
if ($window) { $window.Dispose() }
if ($problems) { exit 1 }
