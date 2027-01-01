# Windows packaging

The release target is x64 Windows, including its x86 application hosts. The release
EXE contains the signed `Kanade.msi`; native ARM64 is not a release target.
`.github/scripts/package-windows.ps1` prepares the conversion dictionary and builds
the Rust engine and both TSF architectures. It stages the dictionary, engine,
settings, optional CPU model worker, pinned project analyzer and notices,
signs the binaries, then builds and signs the MSI and EXE.
`Package.wxs` installs adjacent executables and pairs registration with rollback.
It also adds a Start menu shortcut to the settings application; `build-icon.ps1`
generates the shortcut's icon from `assets/icons/app.png` while packaging.
`merge-manifest.ps1` adds the settings in `kanade-ui.manifest` to the manifest that
GPUI embeds in `kanade-ui.exe`, before signing: Windows 11 24H2 and later then open
no console window when the shortcut starts this console program. It needs `mt.exe`
from the Windows SDK and stops the packaging when a setting is missing afterwards.
Current Microsoft Visual C++ Redistributables for x64 and x86 are prerequisites.

The disposable Windows runner forces an error after registration during both
installation and repair. A failed first installation must leave no registration.
A failed repair must restore both COM views, the shared input profile and its
icon, and the logon task. The runner checks the EXE's uninstall result before
any fallback MSI cleanup. A separate DLL rehearsal checks both registration
orders, both removal orders, all seven TSF categories and repeated removals.
Physical TSF input, AppContainer hosts, upgrades with loaded DLLs, interruption and
repair remain native release gates. See [distribution details](../../docs/distribution.md).

Build `kanade-tip` for `x86_64-pc-windows-msvc`, `i686-pc-windows-msvc`, and `aarch64-pc-windows-msvc` on Windows with the corresponding MSVC tools. Do not run registration from `DllMain`.

For ARM64 Windows, place the x64 and ARM64 implementations beside the forwarder as `kanade_tip_x64.dll` and `kanade_tip_arm64.dll`. Run `build-forwarder.cmd` from the repository root in an ARM64 Developer Command Prompt. The script follows Microsoft's [pure forwarder procedure](https://learn.microsoft.com/en-us/windows/arm/arm64x-build#building-an-arm64x-pure-forwarder-dll). It has not been executed on Windows yet.

`DllRegisterServer` writes HKLM and needs elevation. An installer must install the architecture-specific files, register each required view, create the engine startup entry, and roll back registrations if installation fails. Keep the engine and settings executables beside each other for named-pipe server path validation. Rename loaded DLLs before replacing them during updates.

The MSI registers a Task Scheduler logon trigger named `Kanade IME`. It starts `kanade-engine.exe --supervise` directly in the signing-in user's session at normal priority, including on battery power. Parallel task instances allow concurrent user sessions. The supervisor's per-endpoint mutex handles duplicate starts within a session. The installer embeds the task registration helper so it can remove the task after removing the installed files. The Windows Installer upgrade removes the previous package's Run value.

## Scripts for the signed-in user

Setup registers the input method for every user. Four scripts beside the engine do the rest for the user who is signed in, without elevation:

| Script | What it does |
| --- | --- |
| `setup-user.ps1` | Runs when the user presses the finish button: `enable-profile.ps1`, `start-engine.ps1`, then the activation of the bundled model or the settings window. Waits for the engine through `kanade-engine.exe --await-engine` |
| `enable-profile.ps1` | Adds the Kanade input profile to the input methods of the user, through `kanade-engine.exe --enable-profile` |
| `start-engine.ps1` | Stops engines of a previous version through `kanade-engine.exe --stop-previous`, then starts the supervisor |
| `enable-tsumugi.ps1` | Waits up to 90 seconds for the engine, compares the supplied GGUF with the model that the engine reports and enables it. Only `install.bat --accept-tsumugi-terms` uses it |

`install.bat` calls the last three in turn. Both entry points run every stage whatever became of the others, and say which ones failed and what the user can do. `setup-user.ps1` shows a message box for that, because setup starts it without a window. When every stage succeeds it shows nothing but the settings window, or the message that the model is ready.

The scripts compile nothing. Windows PowerShell compiles C# in `TEMP`, and that fails when the path of that folder has a character outside the system's ANSI code page. They also work from a 32-bit PowerShell, which cannot read the image path of the 64-bit engine. The finish button starts the 64-bit one. See [the design record](../../docs/adr/0043-windows-setup-commands.md).

`--stop-previous` looks at the engine processes that were launched from its own path in the current session. Windows Installer renames an image in use, so a process whose file is now elsewhere runs a previous version. The mode ends those processes, oldest first. With each engine go the workers that it started from the same folder, such as the conversion worker of versions up to 26.12.109. Running setup again with the same file leaves the current processes running. A process that cannot be compared is left running too, and the exit code reports it.

`--await-engine` waits until an engine that runs the installed file says that it handles keys, for up to 90 seconds. Starting the supervisor says nothing of that: it starts an engine that fails again and again, and tells nobody but the log. The finish button opens the settings window first and waits after that. With the model it waits first, and activates nothing if the engine does not answer. `install.bat` waits too, unless setup asked for a restart. See [the design record](../../docs/adr/0056-await-engine.md).

When setup cannot rename the old file, the previous engine stays in place until Windows restarts. That engine does not know the three modes. It returns 64 and changes nothing. The scripts do not treat that as a failure: the setup of that engine has enabled the profile, there is nothing to replace, and no new engine to wait for. A missing engine is a failure.

`.github/scripts/test-windows-setup-scripts.ps1` runs the scripts and `install.bat` against stand-ins for the installed programs and reads the message boxes on a desktop that is never shown. `.github/scripts/test-windows-engine-recovery.ps1` replaces the image of a real, isolated engine and runs the launcher from both Windows PowerShells. It takes the engine to test with `-Engine` and uses `target/debug` by default. `--stop-previous` looks only at processes with its own file name. The tests give their copies another one, so that a defect in the comparison cannot end an installed engine. Keep it that way.

## Release gates

Signed MSI generation and installer custom-action validation remain release gates. Do not distribute a folder of DLLs as an installed IME. Run the application and AppContainer test matrix in `docs/status.md` before distribution.

## EXE setup

The released EXE uses WiX Burn to embed the MSI. `Bundle.wxs` selects the Japanese standard bootstrapper. `package-windows.ps1` signs the MSI, detaches and signs the Burn engine, reattaches it and signs the whole EXE. CI tests the MSI rollback path, installs through the EXE, runs the installed engine with a temporary profile and uninstalls through the EXE. The bootstrapper license is included in the MSI payload.

The Windows MSI includes the locked Tsumugi F16 GGUF. The packaging script accepts `-ModelPath` or `KANADE_TSUMUGI_GGUF` for a local build. It checks the staged bytes against `locks/llm.lock.toml` before creating the embedded cabinet. The Burn install page offers optional consent for this model. Its finish button starts qualification in the installing user's session and confirms activation. Users can also import the model later in Settings.

Each Kanade release carries the model its installers bundle. A build without a copy finds the file among the release assets by the SHA-256 in `locks/llm.lock.toml` and keeps it in `artifacts/models/`, where later builds reuse it.
