@echo off
setlocal
set "PSModulePath=%SystemRoot%\System32\WindowsPowerShell\v1.0\Modules;%PSModulePath%"
set "display="
set "headOption="
if /i "%~1"=="--accept-tsumugi-terms" (
    set "display=/passive"
    set "headOption=-Passive"
)
if exist "%~dp0.git" goto checkout
set "setup="
set "KANADE_DIR=%~dp0"
for /f "delims=" %%F in ('powershell.exe -NoProfile -NonInteractive -Command "Get-ChildItem -LiteralPath $env:KANADE_DIR -File -Filter 'kanade-ime-*.exe' | Where-Object Name -Match '^kanade-ime-([0-9]+\.[0-9]+\.[0-9]+(-preview\.[0-9]+)?-)?x86_64-pc-windows-msvc\.exe$' | Select-Object -ExpandProperty Name"') do (
    if defined setup (
        echo Multiple installers found. Keep only the intended EXE beside install.bat.
        exit /b 2
    )
    set "setup=%~dp0%%F"
)
if not exist "%setup%" set "setup=%~dp0artifacts\release\kanade-ime-x86_64-pc-windows-msvc.exe"
if not exist "%setup%" (
    echo Kanade Setup was not found. Place the Windows release EXE beside install.bat
    echo or build it with .github\scripts\package-windows.ps1.
    exit /b 2
)
start "" /wait "%setup%" /install %display% /norestart
goto installed
:checkout
powershell.exe -NoLogo -NoProfile -ExecutionPolicy RemoteSigned -File "%~dp0packaging\windows\install-head.ps1" %headOption%
:installed
set "status=%errorlevel%"
if "%status%"=="3010" echo Kanade is installed. Restart Windows to finish.
if not "%status%"=="0" if not "%status%"=="3010" exit /b %status%
rem Every stage runs whatever became of the others. The last lines name what is left to do.
set "profileFailed="
set "engineFailed="
powershell.exe -NoLogo -NoProfile -ExecutionPolicy RemoteSigned -File "%ProgramW6432%\Kanade\enable-profile.ps1"
if errorlevel 1 set "profileFailed=1"
powershell.exe -NoLogo -NoProfile -ExecutionPolicy RemoteSigned -File "%ProgramW6432%\Kanade\start-engine.ps1"
if errorlevel 1 set "engineFailed=1"
rem The supervisor says nothing of an engine that fails to start. After 3010 the new
rem one may not be in place yet, and 64 comes from an engine that is older than this.
set "engineSilent="
if "%status%"=="0" if not defined engineFailed (
    echo Waiting for the conversion engine.
    start "" /wait "%ProgramW6432%\Kanade\kanade-engine.exe" --await-engine
    if errorlevel 1 if not errorlevel 64 set "engineSilent=1"
    if errorlevel 65 set "engineSilent=1"
    rem A crash has a negative code here.
    if not errorlevel 0 set "engineSilent=1"
)
set "model="
if "%status%"=="0" (
    echo Kanade IME is installed. Restart apps that were open during the update.
    echo For apps in the system tray, choose Quit before reopening them.
    echo Select Kanade in the Japanese input methods.
    if /i "%~1"=="--accept-tsumugi-terms" set "model=%ProgramW6432%\Kanade\models\tsumugi.gguf"
)
rem It would only wait once more for an engine that does not answer or is not there.
if defined engineSilent set "model="
if not exist "%ProgramW6432%\Kanade\kanade-engine.exe" set "model="
if defined model if exist "%model%" (
    powershell.exe -NoLogo -NoProfile -ExecutionPolicy RemoteSigned -File "%ProgramW6432%\Kanade\enable-tsumugi.ps1" -Model "%model%"
    if errorlevel 1 set "status=1"
) else (
    echo Bundled Tsumugi model is missing. Repair the installation.
    set "status=2"
)
if defined profileFailed (
    echo Kanade was not added to your input methods. Add it to the Japanese keyboards in the Windows language settings.
    set "status=1"
)
if defined engineFailed (
    echo The installed conversion engine was not started. Sign out of Windows and sign in again.
    set "status=1"
)
if defined engineSilent (
    echo The conversion engine does not answer, so nothing can be converted. Sign out of Windows and sign in again.
    echo If that does not help, open the Kanade settings, which tell a reason they know of.
    set "status=1"
)
exit /b %status%
