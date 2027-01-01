// Runs a command on a desktop of its own, which is never shown, and answers the
// message boxes that the command shows there, so that a test can read them.
//   hidden-desktop.exe FILE SECONDS
// The command line is the value of KANADE_TEST_COMMAND. Each message box becomes
// a line of FILE, in UTF-8: its title, "topmost" or "-", and its text, separated
// by tabs, with "|" for a line break. The command has the output and the exit
// code of this program.
using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;

internal static class HiddenDesktop
{
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct StartupInfo
    {
        public int Size;
        public string Reserved, Desktop, Title;
        public int X, Y, Width, Height, Columns, Rows, Fill, Flags;
        public short Show, ReservedSize;
        public IntPtr ReservedData, Input, Output, Error;
    }
    [StructLayout(LayoutKind.Sequential)]
    private struct ProcessInformation { public IntPtr Process, Thread; public int ProcessId, ThreadId; }
    private delegate bool Visit(IntPtr window, IntPtr context);

    [DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern IntPtr CreateDesktopW(string name, IntPtr device, IntPtr mode, int flags, uint access, IntPtr security);
    [DllImport("user32.dll", SetLastError = true)] private static extern bool SetThreadDesktop(IntPtr desktop);
    [DllImport("user32.dll")] private static extern bool EnumWindows(Visit visit, IntPtr context);
    [DllImport("user32.dll")] private static extern bool EnumChildWindows(IntPtr parent, Visit visit, IntPtr context);
    [DllImport("user32.dll")] private static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern int GetClassNameW(IntPtr window, StringBuilder name, int size);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern IntPtr SendMessageTimeoutW(IntPtr window, uint message, IntPtr size, StringBuilder text, uint flags, uint timeout, out IntPtr result);
    [DllImport("user32.dll")] private static extern bool PostMessageW(IntPtr window, uint message, IntPtr wide, IntPtr extra);
    [DllImport("user32.dll")] private static extern int GetWindowLongW(IntPtr window, int index);
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool CreateProcessW(string application, StringBuilder command, IntPtr process, IntPtr thread, bool inherit, uint flags,
        IntPtr environment, string directory, ref StartupInfo startup, out ProcessInformation information);
    [DllImport("kernel32.dll")] private static extern IntPtr GetStdHandle(int which);
    [DllImport("kernel32.dll")] private static extern uint WaitForSingleObject(IntPtr handle, uint milliseconds);
    [DllImport("kernel32.dll")] private static extern bool GetExitCodeProcess(IntPtr handle, out int code);
    [DllImport("kernel32.dll")] private static extern bool TerminateProcess(IntPtr handle, uint code);

    private static string Class(IntPtr window)
    {
        var name = new StringBuilder(256);
        GetClassNameW(window, name, name.Capacity);
        return name.ToString();
    }
    private static string Text(IntPtr window)
    {
        var text = new StringBuilder(4096);
        IntPtr result;
        // WM_GETTEXT, SMTO_ABORTIFHUNG
        SendMessageTimeoutW(window, 0x000D, (IntPtr)text.Capacity, text, 2, 1000, out result);
        return text.ToString();
    }

    private static int Main(string[] args)
    {
        string name = "KanadeTest-" + Guid.NewGuid().ToString("N");
        // GENERIC_ALL. The desktop goes with the last process that uses it.
        IntPtr desktop = CreateDesktopW(name, IntPtr.Zero, IntPtr.Zero, 0, 0x10000000, IntPtr.Zero);
        if (desktop == IntPtr.Zero) throw new Win32Exception();
        var startup = new StartupInfo();
        startup.Size = Marshal.SizeOf(typeof(StartupInfo));
        startup.Desktop = name;
        // STARTF_USESTDHANDLES
        startup.Flags = 0x100;
        startup.Input = GetStdHandle(-10);
        startup.Output = GetStdHandle(-11);
        startup.Error = GetStdHandle(-12);
        ProcessInformation process;
        // CREATE_NO_WINDOW: a console window could open on the desktop of the user.
        if (!CreateProcessW(null, new StringBuilder(Environment.GetEnvironmentVariable("KANADE_TEST_COMMAND")), IntPtr.Zero, IntPtr.Zero,
                true, 0x08000000, IntPtr.Zero, null, ref startup, out process))
            throw new Win32Exception();

        var answered = new HashSet<IntPtr>();
        bool done = false;
        var reader = new Thread(delegate ()
        {
            if (!SetThreadDesktop(desktop)) throw new Win32Exception();
            while (!Volatile.Read(ref done))
            {
                EnumWindows(delegate (IntPtr window, IntPtr context)
                {
                    if (Class(window) != "#32770" || !IsWindowVisible(window) || answered.Contains(window)) return true;
                    string text = "";
                    EnumChildWindows(window, delegate (IntPtr child, IntPtr unused)
                    {
                        if (Class(child) == "Static") text += Text(child);
                        return true;
                    }, IntPtr.Zero);
                    // Its parts may not be there yet.
                    if (text.Length == 0) return true;
                    answered.Add(window);
                    // GWL_EXSTYLE, WS_EX_TOPMOST
                    bool topmost = (GetWindowLongW(window, -20) & 8) != 0;
                    text = text.Replace("\r\n", "|").Replace('\n', '|');
                    File.AppendAllText(args[0], Text(window) + "\t" + (topmost ? "topmost" : "-") + "\t" + text + "\n");
                    // WM_CLOSE answers a message box whose only button is OK.
                    PostMessageW(window, 0x0010, IntPtr.Zero, IntPtr.Zero);
                    return true;
                }, IntPtr.Zero);
                Thread.Sleep(50);
            }
        });
        reader.Start();
        bool ended = WaitForSingleObject(process.Process, uint.Parse(args[1]) * 1000) == 0;
        if (!ended) { TerminateProcess(process.Process, 1); WaitForSingleObject(process.Process, 5000); }
        Volatile.Write(ref done, true);
        reader.Join();
        int code;
        GetExitCodeProcess(process.Process, out code);
        if (!ended) { File.AppendAllText(args[0], "The command did not return.\n"); return 1; }
        return code;
    }
}
