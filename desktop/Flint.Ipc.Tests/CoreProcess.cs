using System.Diagnostics;

namespace Flint.Ipc.Tests;

/// <summary>
/// A real <c>flint-core.exe</c>, started against a throwaway data directory and a pipe name
/// nobody else uses.
/// </summary>
/// <remarks>
/// The point of these tests is that the two halves genuinely agree on the wire format, so they
/// run the actual binary rather than a stand-in. A fake would only prove this test matches
/// itself.
/// </remarks>
internal sealed class CoreProcess : IDisposable
{
    private readonly string _dataDir;
    private Process? _process;

    private CoreProcess(string pipeName, string dataDir, string? hotkey)
    {
        PipeName = pipeName;
        _dataDir = dataDir;
        Hotkey = hotkey;
    }

    /// <summary>Bare pipe name, as <see cref="FlintClientOptions.PipeName"/> wants it.</summary>
    public string PipeName { get; }

    /// <summary>Shortcut the core registers, or null for its default.</summary>
    public string? Hotkey { get; }

    /// <param name="hotkey">
    /// Overrides the palette shortcut. Tests that inject key presses pass something obscure so
    /// they do not disturb the desktop they run on.
    /// </param>
    public static CoreProcess Start(string label, string? hotkey = null)
    {
        var unique = $"flint-test-{Environment.ProcessId}-{label}-{Guid.NewGuid():N}";
        var dataDir = Path.Combine(Path.GetTempPath(), unique);
        Directory.CreateDirectory(dataDir);

        var core = new CoreProcess(unique, dataDir, hotkey);
        core.Launch();
        return core;
    }

    /// <summary>Starts the core, or restarts it after <see cref="Kill"/>.</summary>
    public void Launch()
    {
        var exe = FindCoreExecutable();

        var info = new ProcessStartInfo(exe)
        {
            UseShellExecute = false,
            CreateNoWindow = true,
            RedirectStandardOutput = true,
            RedirectStandardError = true,
        };

        info.Environment["FLINT_DATA_DIR"] = _dataDir;
        // Without this the test would fight the developer's own running core for the pipe.
        info.Environment["FLINT_PIPE_NAME"] = $@"\\.\pipe\{PipeName}";

        if (Hotkey is not null)
        {
            info.Environment["FLINT_HOTKEY"] = Hotkey;
        }

        _process = Process.Start(info)
            ?? throw new InvalidOperationException($"could not start {exe}");
    }

    public void Kill()
    {
        if (_process is null || _process.HasExited)
        {
            return;
        }

        _process.Kill(entireProcessTree: true);
        _process.WaitForExit(milliseconds: 10_000);
        _process = null;
    }

    public void Dispose()
    {
        Kill();

        try
        {
            Directory.Delete(_dataDir, recursive: true);
        }
        catch (IOException)
        {
            // The core may still be releasing its database files. Temp cleanup is not worth
            // failing a test over.
        }
    }

    /// <summary>
    /// Locates the built core by walking up to the repository root, so the test does not depend
    /// on how deep the test assembly happens to sit.
    /// </summary>
    private static string FindCoreExecutable()
    {
        var overridden = Environment.GetEnvironmentVariable("FLINT_CORE_EXE");
        if (!string.IsNullOrEmpty(overridden))
        {
            return overridden;
        }

        var directory = new DirectoryInfo(AppContext.BaseDirectory);
        while (directory is not null && !File.Exists(Path.Combine(directory.FullName, "Cargo.toml")))
        {
            directory = directory.Parent;
        }

        if (directory is null)
        {
            throw new InvalidOperationException(
                "could not find the repository root (no Cargo.toml above the test assembly)");
        }

        // Prefer debug: that is what `build.ps1 -Task all` produces before running tests.
        foreach (var profile in new[] { "debug", "release" })
        {
            var candidate = Path.Combine(directory.FullName, "target", profile, "flint-core.exe");
            if (File.Exists(candidate))
            {
                return candidate;
            }
        }

        throw new InvalidOperationException(
            $"flint-core.exe is not built under {directory.FullName}\\target; run `cargo build` first");
    }
}
