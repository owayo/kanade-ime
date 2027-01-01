// Stands in for the programs that the Windows setup scripts start: the engine,
// the settings program and the setup itself. It starts, shows and changes
// nothing. Two files in its own folder control and record it, both in UTF-8:
//   answers.txt  "<call>=<exit code>" for each call that is not answered with
//                0, where <call> is the beginning of a line of calls.log.
//                "serving-after=<seconds>" counts from the first status
//                request; before that an engine has no pipe and every request
//                fails. "sha256=<digest>" is the model that the engine reports.
//   calls.log    a line for each run: the program's name and its arguments
using System;
using System.Globalization;
using System.IO;
using System.Threading;

internal static class StandIn
{
    private static readonly string Folder = AppDomain.CurrentDomain.BaseDirectory;

    private static string Answer(string call, string otherwise)
    {
        foreach (string line in File.ReadAllLines(Path.Combine(Folder, "answers.txt")))
        {
            int at = line.LastIndexOf('=');
            if (at > 0 && call.StartsWith(line.Substring(0, at), StringComparison.Ordinal)) return line.Substring(at + 1);
        }
        return otherwise;
    }

    private static bool Serving()
    {
        string path = Path.Combine(Folder, "first-status.txt");
        if (!File.Exists(path)) File.WriteAllText(path, DateTime.UtcNow.Ticks.ToString(CultureInfo.InvariantCulture));
        var first = new DateTime(long.Parse(File.ReadAllText(path), CultureInfo.InvariantCulture), DateTimeKind.Utc);
        double after = double.Parse(Answer("serving-after", "0"), CultureInfo.InvariantCulture);
        return (DateTime.UtcNow - first).TotalSeconds >= after;
    }

    private static int Main(string[] args)
    {
        string call = (Path.GetFileNameWithoutExtension(Environment.GetCommandLineArgs()[0]) + " " + string.Join(" ", args)).Trim();
        for (int attempt = 0; ; attempt++)
        {
            try { File.AppendAllText(Path.Combine(Folder, "calls.log"), call + "\n"); break; }
            // Another program of the same setup may be writing.
            catch (IOException) { if (attempt == 200) throw; Thread.Sleep(10); }
        }
        if (call == "kanade-ui models status")
        {
            if (!Serving()) return 1;
            Console.WriteLine("{\"state\":\"not_installed\",\"catalog\":[{\"id\":\"tsumugi-s-f16\",\"sha256\":\"" + Answer("sha256", "") + "\",\"terms_sha256\":\"" + new string('a', 64) + "\"}]}");
        }
        return int.Parse(Answer(call, "0"), CultureInfo.InvariantCulture);
    }
}
