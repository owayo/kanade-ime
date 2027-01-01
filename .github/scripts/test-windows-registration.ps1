# Exercise real x64/x86 registration without building the engine or an installer.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
if (-not $env:GITHUB_ACTIONS) { throw 'Run only on a disposable CI runner' }
. (Join-Path $PSScriptRoot 'windows-brand-icon.ps1')
$class = '{6DAFA84E-C56A-42BE-983E-0D18F3DC5B21}'
$servers = @{
    x64 = @("$env:WINDIR/System32/regsvr32.exe", (Resolve-Path target/x86_64-pc-windows-msvc/release/kanade_tip.dll).Path)
    x86 = @("$env:WINDIR/SysWOW64/regsvr32.exe", (Resolve-Path target/i686-pc-windows-msvc/release/kanade_tip.dll).Path)
}
function Invoke-Registration([string]$Architecture, [bool]$Remove) {
    $server = $servers[$Architecture]
    $start = [System.Diagnostics.ProcessStartInfo]::new()
    $start.FileName = $server[0]
    $start.UseShellExecute = $false
    $start.ArgumentList.Add('/s')
    if ($Remove) { $start.ArgumentList.Add('/u') }
    $start.ArgumentList.Add($server[1])
    $process = [System.Diagnostics.Process]::Start($start)
    try {
        if (-not $process.WaitForExit(30000)) {
            $process.Kill($true)
            throw 'Registration process timed out'
        }
        if ($process.ExitCode -ne 0) {
            throw "Registration failed: architecture=$Architecture remove=$Remove exit=$($process.ExitCode)"
        }
    } finally { $process.Dispose() }
}
function Assert-Registered([bool]$Shared, [string[]]$Architectures = @()) {
    $tip = "Software\Microsoft\CTF\TIP\$class"
    $sharedKeys = @("$tip\LanguageProfile\0x00000411\{A1C81465-D31B-41D4-B7C4-35641955F560}")
    # TSF indexes the class by category and each category by class.
    foreach ($category in @(
        '{34745C63-B2F0-4784-8B67-5E12C8701A31}' # TIP_KEYBOARD
        '{046B8C80-1647-40F7-9B21-B93B81AABC1B}' # DISPLAYATTRIBUTEPROVIDER
        '{364215D9-75BC-11D7-A6EF-00065B84435C}' # TIPCAP_COMLESS
        '{CCF05DD7-4A87-11D7-A6E2-00065B84435C}' # TIPCAP_INPUTMODECOMPARTMENT
        '{49D2F9CF-1F5E-11D7-A6D3-00065B84435C}' # TIPCAP_UIELEMENTENABLED
        '{13A016DF-560B-46CD-947A-4C3AF1E0E35D}' # TIPCAP_IMMERSIVESUPPORT
        '{25504FB4-7BAB-4BC1-9C69-CF81890F0EF5}' # TIPCAP_SYSTRAYSUPPORT
    )) {
        $sharedKeys += "$tip\Category\Category\$category\$class"
        $sharedKeys += "$tip\Category\Item\$class\$category"
    }
    foreach ($architecture in 'x64', 'x86') {
        $view = if ($architecture -eq 'x64') { 'Registry64' } else { 'Registry32' }
        $registry = [Microsoft.Win32.RegistryKey]::OpenBaseKey('LocalMachine', $view)
        try {
            $present = $architecture -in $Architectures
            $comPath = "Software\Classes\CLSID\$class"
            if ($present) { $comPath += '\InprocServer32' }
            $key = $registry.OpenSubKey($comPath)
            try {
                if ([bool]$key -ne $present) { throw "Unexpected COM state in $view" }
                if ($key -and -not (Test-Path $key.GetValue(''))) { throw 'Registered DLL is missing' }
            } finally { if ($key) { $key.Dispose() } }
            foreach ($path in $sharedKeys) {
                $key = $registry.OpenSubKey($path)
                try {
                    if ([bool]$key -ne $Shared) { throw "Unexpected shared TSF state in $view for $path (expected present=$Shared)" }
                } finally { if ($key) { $key.Dispose() } }
            }
        } finally { $registry.Dispose() }
    }
}
# The input profile is shared by both architectures and keeps the icon file of
# the DLL registered last. Windows shows the same brand icon either way only
# if both DLLs hold it at the registered position.
function Assert-BrandIcon([string]$Last) {
    $icon = Get-RegisteredBrandIcon
    if ((Get-Item -LiteralPath $icon.Path).FullName -ine $servers[$Last][1]) {
        throw "The profile's icon file is not the DLL registered last ($Last): $($icon.Path)"
    }
    foreach ($architecture in $servers.Keys) {
        if ((Get-BrandIcon $servers[$architecture][1] $icon.Index).Digest -ne $icon.Digest) {
            throw "The $architecture DLL holds another icon at position $($icon.Index)"
        }
    }
    return $icon
}
Assert-Registered $false
$failure = $null
$cleanupFailure = $null
$orders = @(@('x64', 'x86'), @('x86', 'x64'))
try {
    foreach ($registration in $orders) {
        foreach ($removal in $orders) {
            Invoke-Registration $registration[0] $false
            Assert-Registered $true $registration[0]
            Invoke-Registration $registration[1] $false
            Assert-Registered $true $registration
            $icon = Assert-BrandIcon $registration[1]
            Invoke-Registration $removal[0] $true
            # The first DLL removes the shared TSF state and only its own COM class.
            Assert-Registered $false $removal[1]
            Invoke-Registration $removal[1] $true
            Assert-Registered $false
            # An absent shared TSF registration is a successful no-op in either DLL.
            Invoke-Registration $removal[1] $true
            Assert-Registered $false
            Invoke-Registration $removal[0] $true
            Assert-Registered $false
            Write-Output "Registration ($($registration -join ' then ')) and repeated removal ($($removal -join ' then ')) passed; brand icon at position $($icon.Index) of the $($registration[1]) DLL, sizes $($icon.Sizes -join ', ')"
        }
    }
} catch { $failure = $_ }
finally {
    foreach ($architecture in @('x64', 'x86')) {
        try { Invoke-Registration $architecture $true }
        catch { if (-not $cleanupFailure) { $cleanupFailure = $_ } }
    }
}
if ($failure) { throw $failure }
if ($cleanupFailure) { throw $cleanupFailure }
Assert-Registered $false
