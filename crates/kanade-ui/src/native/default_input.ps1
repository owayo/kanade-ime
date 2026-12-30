param([string]$tip)
$ErrorActionPreference = 'Stop'
Import-Module (Join-Path $PSHOME 'Modules/International/International.psd1')
$enabled = Get-WinUserLanguageList | ForEach-Object { $_.InputMethodTips }
if ($enabled -notcontains $tip) { exit 1 }
Set-WinDefaultInputMethodOverride -InputTip $tip
if ((Get-WinDefaultInputMethodOverride).InputMethodTip -eq $tip) { exit 0 }
exit 3
