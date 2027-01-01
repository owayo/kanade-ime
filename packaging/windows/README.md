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

During setup, `start-engine.ps1` checks the engine processes launched from this installation in the current session. It compares the mapped image paths with the installed file's mapped path. If an update renamed the previous image, the launcher stops processes still using it, oldest first, before starting the supervisor. Running setup again with the same file leaves the current processes running.

Signed MSI generation and installer custom-action validation remain release gates. Do not distribute a folder of DLLs as an installed IME. Run the application and AppContainer test matrix in `docs/status.md` before distribution.

## EXE setup

The released EXE uses WiX Burn to embed the MSI. `Bundle.wxs` selects the Japanese standard bootstrapper. `package-windows.ps1` signs the MSI, detaches and signs the Burn engine, reattaches it and signs the whole EXE. CI tests the MSI rollback path, installs through the EXE, runs the installed engine with a temporary profile and uninstalls through the EXE. The bootstrapper license is included in the MSI payload.

The Windows MSI includes the locked Tsumugi F16 GGUF. The packaging script accepts `-ModelPath` or `KANADE_TSUMUGI_GGUF` for a local build. It checks the staged bytes against `locks/llm.lock.toml` before creating the embedded cabinet. The Burn install page offers optional consent for this model. Its finish button starts qualification in the installing user's session and confirms activation. Users can also import the model later in Settings.

Each Kanade release carries the model its installers bundle. A build without a copy finds the file among the release assets by the SHA-256 in `locks/llm.lock.toml` and keeps it in `artifacts/models/`, where later builds reuse it.
