using System.IO.Pipes;
using System.Text;

namespace MizarSettingsWin.Core.Services;

public abstract record PipeCommand
{
    public sealed record Focus(string Tab) : PipeCommand;
    public sealed record Appearance(string Theme, string Accent) : PipeCommand;
    public sealed record Close : PipeCommand;
}

public static class SingleInstancePipe
{
    private const string WindowsPipePrefix = @"\\.\pipe\";
    private static readonly HashSet<string> Tabs = new(StringComparer.Ordinal)
    {
        "account", "server", "devices", "approval", "appearance", "startup", "privacy", "about"
    };
    private static readonly HashSet<string> Themes = new(StringComparer.Ordinal)
    {
        "system", "light", "dark", "oled"
    };
    private static readonly HashSet<string> Accents = new(StringComparer.Ordinal)
    {
        "mizar", "indigo", "emerald", "coral", "graphite"
    };

    public static PipeCommand Parse(string line)
    {
        ArgumentNullException.ThrowIfNull(line);
        var parts = line.Trim().Split(':');
        if (parts.Length == 2 && parts[0] == "focus" && Tabs.Contains(parts[1]))
        {
            return new PipeCommand.Focus(parts[1]);
        }
        if (parts.Length == 3 && parts[0] == "appearance"
            && Themes.Contains(parts[1])
            && Accents.Contains(parts[2]))
        {
            return new PipeCommand.Appearance(parts[1], parts[2]);
        }
        if (parts.Length == 1 && parts[0] == "close")
        {
            return new PipeCommand.Close();
        }
        throw new FormatException("Unsupported settings pipe command.");
    }

    public static string Format(PipeCommand command) => command switch
    {
        PipeCommand.Focus focus when Tabs.Contains(focus.Tab) => $"focus:{focus.Tab}",
        PipeCommand.Appearance appearance when Themes.Contains(appearance.Theme) && Accents.Contains(appearance.Accent) =>
            $"appearance:{appearance.Theme}:{appearance.Accent}",
        PipeCommand.Close => "close",
        _ => throw new ArgumentException("Invalid settings pipe command.", nameof(command))
    };

    public static string NormalizeName(string pipeName)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(pipeName);
        var name = pipeName.StartsWith(WindowsPipePrefix, StringComparison.OrdinalIgnoreCase)
            ? pipeName[WindowsPipePrefix.Length..]
            : pipeName;
        if (name.Contains('\\') || name.Contains('/'))
        {
            throw new ArgumentException("Named pipe name must not contain path separators.", nameof(pipeName));
        }
        return name;
    }

    public static async Task SendAsync(string pipeName, PipeCommand command, CancellationToken cancellationToken = default)
    {
        await using var pipe = new NamedPipeClientStream(".", NormalizeName(pipeName), PipeDirection.Out, PipeOptions.Asynchronous);
        await pipe.ConnectAsync(750, cancellationToken).ConfigureAwait(false);
        await using var writer = new StreamWriter(pipe, new UTF8Encoding(false), leaveOpen: true);
        await writer.WriteLineAsync(Format(command).AsMemory(), cancellationToken).ConfigureAwait(false);
        await writer.FlushAsync(cancellationToken).ConfigureAwait(false);
    }

    public static async Task ListenAsync(
        string pipeName,
        Func<PipeCommand, Task> onCommand,
        CancellationToken cancellationToken)
    {
        while (!cancellationToken.IsCancellationRequested)
        {
            await using var pipe = new NamedPipeServerStream(
                NormalizeName(pipeName), PipeDirection.In, 1, PipeTransmissionMode.Byte, PipeOptions.Asynchronous);
            await pipe.WaitForConnectionAsync(cancellationToken).ConfigureAwait(false);
            using var reader = new StreamReader(pipe, Encoding.UTF8, false, leaveOpen: true);
            var line = await reader.ReadLineAsync(cancellationToken).ConfigureAwait(false);
            if (!string.IsNullOrWhiteSpace(line))
            {
                await onCommand(Parse(line)).ConfigureAwait(false);
            }
        }
    }
}
