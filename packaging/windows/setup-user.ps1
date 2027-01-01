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
if (-not (Test-Stage { & (Join-Path $PSScriptRoot 'start-engine.ps1') })) {
    $problems += 'インストールした版の変換エンジンを起動できませんでした。Windows にサインインし直してください。'
}
$text = 'Kanade はインストールされました。'
if ($UseModel) {
    $activated = Test-Stage {
        $model = Join-Path $PSScriptRoot 'models\tsumugi.gguf'
        $process = Start-Process -FilePath $ui -ArgumentList "models activate `"$model`" --accept-terms $AcceptedTerms" -WindowStyle Hidden -PassThru
        try {
            while (-not $process.WaitForExit(100)) { [Windows.Forms.Application]::DoEvents() }
            if ($process.ExitCode -ne 0) { throw 'Model activation failed' }
        } finally { $process.Dispose() }
    }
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
