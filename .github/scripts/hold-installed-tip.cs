// Disposable installer rehearsal. Keep the installed TIP loaded in a GUI process.
using System;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;
using System.Threading;
using System.Windows.Forms;

internal static class InstallerTestEditor
{
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern IntPtr LoadLibrary(string path);

    [STAThread]
    private static int Main(string[] args)
    {
        string log = args[1];
        try
        {
            using (var ready = EventWaitHandle.OpenExisting(args[0]))
            {
                File.AppendAllText(log, "Loading installed TIP\n");
                string tip = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.ProgramFiles),
                                          "Kanade", "kanade_tip.dll");
                if (LoadLibrary(tip) == IntPtr.Zero)
                    throw new Win32Exception(Marshal.GetLastWin32Error());

                File.AppendAllText(log, "Loaded TIP, creating window\n");
                using (var form = new Form())
                {
                    form.Text = "Installer test editor";
                    form.ShowInTaskbar = false;
                    form.Shown += delegate { ready.Set(); };
                    File.AppendAllText(log, "Entering window message loop\n");
                    Application.Run(form);
                }
            }
            return 0;
        }
        catch (Exception error)
        {
            File.AppendAllText(log, error.ToString());
            return 1;
        }
    }
}
