param([switch]$Unsigned, [string]$ModelPath = $env:KANADE_TSUMUGI_GGUF)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
function Run-Native([scriptblock]$Command) {
    & $Command
    if ($LASTEXITCODE -ne 0) { throw "Native packaging command failed ($LASTEXITCODE)" }
}
function Run-Wix([scriptblock]$Command) {
    # WiX 4 targets .NET 6; permit current SDK runtimes when 6 is absent.
    $previousRollForward = $env:DOTNET_ROLL_FORWARD
    try {
        $env:DOTNET_ROLL_FORWARD = 'Major'
        Run-Native $Command
    } finally { $env:DOTNET_ROLL_FORWARD = $previousRollForward }
}

Run-Native { rustup target add i686-pc-windows-msvc x86_64-pc-windows-msvc }
# A clean checkout has the conversion dictionary only in compressed form.
Run-Native { cargo xtask prepare }
Run-Native { cargo build --release --locked --target x86_64-pc-windows-msvc -p kanade-engine -p kanade-ui -p kanade-llm -p kanade-indexer -p kanade-tip --features kanade-ui/native,kanade-llm/llama }
Run-Native { cargo build --release --locked --target i686-pc-windows-msvc -p kanade-tip }
Run-Native { cargo build --release --locked --target x86_64-pc-windows-msvc -p xtask --bin kanade-installer }
Run-Native { cargo xtask stage-windows }
$payload = (Resolve-Path artifacts/windows/payload).Path
Copy-Item packaging/windows/WIX-LICENSE.txt (Join-Path $payload WIX-LICENSE.txt)
# Before signing: the Start menu must open the settings without a console window.
& packaging/windows/merge-manifest.ps1 -Program (Join-Path $payload kanade-ui.exe) -Manifest packaging/windows/kanade-ui.manifest

function Sign-File([string]$Path) {
    if ($Unsigned) { return }
    if (-not $env:WINDOWS_CERT_THUMBPRINT) { throw 'A signing certificate is required' }
    $cert = Get-Item "Cert:\CurrentUser\My\$env:WINDOWS_CERT_THUMBPRINT"
    $result = Set-AuthenticodeSignature -FilePath $Path -Certificate $cert -HashAlgorithm SHA256 -TimestampServer 'http://timestamp.digicert.com'
    if ($result.Status -ne 'Valid') { throw 'Authenticode signing failed' }
}
Get-ChildItem $payload -Recurse -File | Where-Object { $_.Extension -in '.exe', '.dll' } | ForEach-Object { Sign-File $_.FullName }
Copy-Item target/x86_64-pc-windows-msvc/release/kanade-installer.exe artifacts/windows/kanade-installer.exe
Sign-File (Resolve-Path artifacts/windows/kanade-installer.exe).Path
$modelArgs = @()
if ($ModelPath) { $modelArgs = @('--model', $ModelPath) }
Run-Native { python .github/scripts/bundled_model.py (Join-Path $payload models) @modelArgs }
foreach ($script in 'start-engine.ps1', 'setup-user.ps1', 'enable-profile.ps1', 'enable-tsumugi.ps1') {
    Copy-Item (Join-Path packaging/windows $script) $payload
}
Run-Native { python .github/scripts/bundled_dictionary.py $payload }
Run-Native { python .github/scripts/windows-payload.py }
Run-Native { python .github/scripts/installer_consent.py windows (Join-Path $payload kanade-ui.exe) artifacts/windows }
& packaging/windows/build-icon.ps1 -Source assets/icons/app.png -Destination artifacts/windows/Kanade.ico
Run-Native { dotnet tool install wix --version 4.0.6 --tool-path artifacts/wix }
Run-Wix { ./artifacts/wix/wix.exe extension add --global WixToolset.Bal.wixext/4.0.6 }
$version = (Get-Content artifacts/windows/version.txt -Raw).Trim()
Run-Wix { ./artifacts/wix/wix.exe build packaging/windows/Package.wxs artifacts/windows/Payload.wxs -arch x64 -d "Version=$version" -o artifacts/windows/Kanade.msi }
Sign-File (Resolve-Path artifacts/windows/Kanade.msi).Path
Run-Wix { ./artifacts/wix/wix.exe build packaging/windows/Bundle.wxs -i artifacts/windows -ext WixToolset.Bal.wixext -arch x64 -d "Version=$version" -o artifacts/windows/KanadeSetup.exe }
New-Item -ItemType Directory -Force artifacts/release | Out-Null
$destination = 'artifacts/release/kanade-ime-x86_64-pc-windows-msvc.exe'
if ($Unsigned) {
    Copy-Item artifacts/windows/KanadeSetup.exe $destination
} else {
    Run-Wix { ./artifacts/wix/wix.exe burn detach artifacts/windows/KanadeSetup.exe -engine artifacts/windows/BurnEngine.exe }
    Sign-File (Resolve-Path artifacts/windows/BurnEngine.exe).Path
    Run-Wix { ./artifacts/wix/wix.exe burn reattach artifacts/windows/KanadeSetup.exe -engine artifacts/windows/BurnEngine.exe -o $destination }
    Sign-File (Resolve-Path $destination).Path
}
Remove-Item artifacts/release/kanade-ime-x86_64-pc-windows-msvc.zip -Force -ErrorAction SilentlyContinue
