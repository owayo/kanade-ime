param([string]$EngineDirectory = $PSScriptRoot)
$ErrorActionPreference = 'Stop'
$engine = Join-Path $EngineDirectory 'kanade-engine.exe'
if (-not (Test-Path -LiteralPath $engine -PathType Leaf)) { return }
$engine = Get-Item -LiteralPath $engine
$sessionId = (Get-Process -Id $PID).SessionId

# Process.Path retains the launch path even if MSI renamed the in-use file.
# Keep that filter to avoid touching another installation or session.
$running = @(Get-Process -Name kanade-engine -ErrorAction SilentlyContinue | Where-Object {
    $_.SessionId -eq $sessionId -and $_.Path -eq $engine.FullName
} | Sort-Object StartTime)
if ($running.Count) {
    # Compare the files backing the two mappings in the same NT namespace.
    # The installed file's write time records the build, not the upgrade.
    if (-not ('Kanade.EngineImage' -as [type])) {
        Add-Type -Namespace Kanade -Name EngineImage -UsingNamespace System.IO.MemoryMappedFiles -MemberDefinition @'
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern uint K32GetMappedFileName(IntPtr process, IntPtr address,
        System.Text.StringBuilder name, uint capacity);

    public static string NameOf(IntPtr process, IntPtr address) {
        var name = new System.Text.StringBuilder(32768);
        uint size = K32GetMappedFileName(process, address, name, (uint)name.Capacity);
        if (size == 0)
            throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
        if (size >= name.Capacity)
            throw new System.IO.PathTooLongException();
        return name.ToString();
    }

    public static string InstalledName(string path) {
        const MemoryMappedFileAccess read = MemoryMappedFileAccess.Read;
        using (var file = MemoryMappedFile.CreateFromFile(path, System.IO.FileMode.Open, null, 0, read))
        using (var view = file.CreateViewAccessor(0, 1, read))
        using (var self = System.Diagnostics.Process.GetCurrentProcess()) {
            return NameOf(self.Handle, view.SafeMemoryMappedViewHandle.DangerousGetHandle());
        }
    }
'@
    }
    $installed = [Kanade.EngineImage]::InstalledName($engine.FullName)
}

# Stop the oldest process (the supervisor) first so it cannot restart the engine.
foreach ($process in $running) {
    try {
        if ($process.HasExited) { continue }
        $loaded = [Kanade.EngineImage]::NameOf($process.Handle, $process.MainModule.BaseAddress)
        if ($loaded -eq $installed) { continue }
        Stop-Process -InputObject $process
        if (-not $process.WaitForExit(6000)) { throw 'The previous Kanade engine did not stop.' }
    } catch {
        if (-not $process.HasExited) { throw }
    }
}

# The supervisor starts the engine and starts it again whenever it ends. It is
# the engine's own executable, so nothing here stays running. A second
# supervisor for the same user and session exits at once.
Start-Process -FilePath $engine.FullName -ArgumentList '--supervise'
