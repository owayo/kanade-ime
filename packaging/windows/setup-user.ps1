param([ValidateSet(0, 1)][int]$UseModel = 0, [ValidatePattern('^[0-9a-f]{64}$')][string]$AcceptedTerms)
$ErrorActionPreference = 'Stop'
$ui = Join-Path $PSScriptRoot 'kanade-ui.exe'
if (-not $UseModel) {
    & (Join-Path $PSScriptRoot 'enable-profile.ps1')
    & (Join-Path $PSScriptRoot 'start-engine.ps1')
    Start-Process -FilePath $ui
    return
}

if (-not $AcceptedTerms) { throw 'The accepted model terms are required.' }

Add-Type -AssemblyName System.Windows.Forms
[Windows.Forms.Application]::EnableVisualStyles()
$window = [Windows.Forms.Form]::new()
$window.Text = 'Kanade インストーラー'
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
$process = $null
try {
    $window.Show()
    $window.Refresh()
    & (Join-Path $PSScriptRoot 'enable-profile.ps1')
    & (Join-Path $PSScriptRoot 'start-engine.ps1')
    $model = Join-Path $PSScriptRoot 'models\tsumugi.gguf'
    $process = Start-Process -FilePath $ui -ArgumentList "models activate `"$model`" --accept-terms $AcceptedTerms" -WindowStyle Hidden -PassThru
    while (-not $process.WaitForExit(100)) { [Windows.Forms.Application]::DoEvents() }
    if ($process.ExitCode -ne 0) { throw 'Model activation failed' }
    [void][Windows.Forms.MessageBox]::Show($window, 'AI 変換の準備ができました。日本語の入力方式で Kanade を選んでください。', $window.Text)
} catch {
    [void][Windows.Forms.MessageBox]::Show($window, 'Kanade はインストールされました。AI 変換の準備を確認できませんでした。Kanade の設定の「入力・変換」で状態を確認してください。', $window.Text)
    exit 1
} finally {
    if ($process) { $process.Dispose() }
    $window.Dispose()
}
