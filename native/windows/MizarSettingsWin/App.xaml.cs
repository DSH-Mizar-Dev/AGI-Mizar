using Microsoft.UI.Xaml;
using MizarSettingsWin.Core.Services;

namespace MizarSettingsWin;

public sealed partial class App : Application
{
    private MainWindow? _window;
    private CancellationTokenSource? _pipeLifetime;

    public App()
    {
        InitializeComponent();
    }

    protected override void OnLaunched(LaunchActivatedEventArgs args)
    {
        var launch = SettingsLaunchOptions.Parse(Environment.GetCommandLineArgs().Skip(1));
        var token = Environment.GetEnvironmentVariable("MIZAR_SETTINGS_TOKEN") ?? "";
        _window = new MainWindow(launch, token);
        _window.Activate();
        _window.Closed += (_, _) =>
        {
            _pipeLifetime?.Cancel();
            _pipeLifetime?.Dispose();
            _pipeLifetime = null;
        };

        if (!string.IsNullOrWhiteSpace(launch.PipeName))
        {
            _pipeLifetime = new CancellationTokenSource();
            _ = ListenForCommandsAsync(launch.PipeName, _pipeLifetime.Token);
        }
    }

    private async Task ListenForCommandsAsync(string pipeName, CancellationToken cancellationToken)
    {
        try
        {
            await SingleInstancePipe.ListenAsync(pipeName, command =>
            {
                _window?.DispatcherQueue.TryEnqueue(() =>
                {
                    switch (command)
                    {
                        case PipeCommand.Focus focus:
                            _window?.FocusTab(focus.Tab);
                            _window?.Activate();
                            break;
                        case PipeCommand.Appearance appearance:
                            _window?.ApplyAppearance(appearance.Theme, appearance.Accent);
                            break;
                        case PipeCommand.Close:
                            _window?.Close();
                            break;
                    }
                });
                return Task.CompletedTask;
            }, cancellationToken);
        }
        catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
        {
        }
        catch (IOException error)
        {
            System.Diagnostics.Trace.TraceError($"Settings pipe failed: {error.Message}");
        }
        catch (FormatException error)
        {
            System.Diagnostics.Trace.TraceError($"Invalid settings pipe command: {error.Message}");
        }
    }
}

public sealed record SettingsLaunchOptions(
    string BaseUrl,
    string? Tab,
    string Theme,
    string Accent,
    string? PipeName)
{
    private static readonly HashSet<string> Tabs = new(StringComparer.Ordinal)
    {
        "account", "server", "devices", "approval", "appearance", "startup", "privacy", "about"
    };

    public static SettingsLaunchOptions Parse(IEnumerable<string> args)
    {
        var options = new Dictionary<string, string>(StringComparer.Ordinal);
        using var enumerator = args.GetEnumerator();
        while (enumerator.MoveNext())
        {
            var flag = enumerator.Current;
            if (flag is not ("--base-url" or "--tab" or "--theme" or "--accent" or "--pipe")
                || !enumerator.MoveNext())
            {
                throw new ArgumentException($"Invalid settings argument: {flag}");
            }
            options[flag] = enumerator.Current;
        }

        var tab = options.GetValueOrDefault("--tab");
        if (tab is not null && !Tabs.Contains(tab))
        {
            throw new ArgumentException($"Unknown settings tab: {tab}");
        }
        var theme = options.GetValueOrDefault("--theme", "system");
        if (theme is not ("system" or "light" or "dark" or "oled"))
        {
            throw new ArgumentException($"Unknown theme: {theme}");
        }
        var accent = options.GetValueOrDefault("--accent", "mizar");
        if (accent is not ("mizar" or "indigo" or "emerald" or "coral" or "graphite"))
        {
            throw new ArgumentException($"Unknown accent: {accent}");
        }
        return new SettingsLaunchOptions(
            options.GetValueOrDefault("--base-url", "http://127.0.0.1:64222"),
            tab,
            theme,
            accent,
            options.GetValueOrDefault("--pipe"));
    }
}
