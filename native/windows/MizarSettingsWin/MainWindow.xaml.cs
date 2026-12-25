using Microsoft.UI;
using Microsoft.UI.Composition.SystemBackdrops;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Media;
using MizarSettingsWin.Core.Models;
using MizarSettingsWin.Core.Services;
using Windows.System;

namespace MizarSettingsWin;

public sealed record SettingsPageContext(
    KernelApiClient Client,
    Action<string, string> ApplyAppearance,
    Func<string> CurrentTheme,
    Func<string> CurrentAccent);

public sealed partial class MainWindow : Window
{
    private readonly KernelApiClient _client;
    private readonly SettingsPageContext _pageContext;
    private readonly SettingsHistory _history = new();
    private readonly IReadOnlyDictionary<string, SettingsTab> _tabs = new Dictionary<string, SettingsTab>
    {
        ["account"] = SettingsTab.Account,
        ["server"] = SettingsTab.Server,
        ["devices"] = SettingsTab.Devices,
        ["approval"] = SettingsTab.Approval,
        ["appearance"] = SettingsTab.Appearance,
        ["startup"] = SettingsTab.Startup,
        ["privacy"] = SettingsTab.Privacy,
        ["about"] = SettingsTab.About
    };
    private StateSnapshot? _snapshot;
    private string _currentTheme;
    private string _currentAccent;
    private bool _isNavigating;
    private readonly CancellationTokenSource _eventLifetime = new();

    public MainWindow(SettingsLaunchOptions launch, string token)
    {
        InitializeComponent();
        Title = "设置";
        ExtendsContentIntoTitleBar = true;
        // Only the title area drags the window so BackButton / ForwardButton remain clickable.
        SetTitleBar(TitleBarDragRegion);
        _currentTheme = launch.Theme;
        _currentAccent = launch.Accent;
        SystemBackdrop = MicaController.IsSupported()
            ? new MicaBackdrop { Kind = MicaKind.BaseAlt }
            : new DesktopAcrylicBackdrop();
        _client = new KernelApiClient(launch.BaseUrl, token);
        _pageContext = new SettingsPageContext(
            _client,
            ApplyAppearance,
            () => _currentTheme,
            () => _currentAccent);

        BackButton.Click += (_, _) => NavigateHistory(_history.Back());
        ForwardButton.Click += (_, _) => NavigateHistory(_history.Forward());

        var searchAccelerator = new KeyboardAccelerator { Key = VirtualKey.F, Modifiers = VirtualKeyModifiers.Control };
        searchAccelerator.Invoked += (_, args) =>
        {
            SearchBox.Focus(FocusState.Programmatic);
            args.Handled = true;
        };
        RootGrid.KeyboardAccelerators.Add(searchAccelerator);

        var closeAccelerator = new KeyboardAccelerator { Key = VirtualKey.W, Modifiers = VirtualKeyModifiers.Control };
        closeAccelerator.Invoked += (_, args) =>
        {
            args.Handled = true;
            Close();
        };
        RootGrid.KeyboardAccelerators.Add(closeAccelerator);

        AddHistoryAccelerator(VirtualKey.Left);
        AddHistoryAccelerator(VirtualKey.Right);
        ApplyAppearance(launch.Theme, launch.Accent);
        _ = LoadAccountAsync();
        _ = _client.WatchEventsAsync(_ =>
        {
            DispatcherQueue.TryEnqueue(() => _ = LoadAccountAsync());
            return Task.CompletedTask;
        }, _eventLifetime.Token);
        Closed += (_, _) =>
        {
            _eventLifetime.Cancel();
            _eventLifetime.Dispose();
            _client.Dispose();
        };

        var initial = launch.Tab ?? "account";
        FocusTab(initial);
    }

    public void FocusTab(string tab)
    {
        if (!_tabs.TryGetValue(tab, out var section))
        {
            return;
        }
        Navigate(section, addHistory: true);
    }

    public void ApplyAppearance(string theme, string accent)
    {
        _currentTheme = theme;
        _currentAccent = accent;
        RootGrid.RequestedTheme = theme switch
        {
            "light" => ElementTheme.Light,
            "dark" or "oled" => ElementTheme.Dark,
            _ => ElementTheme.Default
        };
        if (Enum.TryParse<AccentName>(accent, true, out var accentName))
        {
            var palette = AccentPalette.For(accentName);
            var isDark = theme is "dark" or "oled"
                || (theme == "system" && RootGrid.ActualTheme == ElementTheme.Dark);
            var hex = isDark ? palette.Dark : palette.Light;
            var color = ColorHelper.FromArgb(
                255,
                Convert.ToByte(hex[1..3], 16),
                Convert.ToByte(hex[3..5], 16),
                Convert.ToByte(hex[5..7], 16));
            Application.Current.Resources["MizarAccentBrush"] = new SolidColorBrush(color);
        }
    }

    private async Task LoadAccountAsync()
    {
        try
        {
            _snapshot = await _client.GetStateAsync();
            var account = await _client.CommandAsync<AccountResponse>(new { op = "account" });
            var displayName = account.Value?.User?.Username ?? "未登录";
            AccountName.Text = displayName;
            AccountPicture.DisplayName = account.Value?.User?.Username ?? "Mizar";
            AccountStatus.Text = $"{account.Value?.User?.Plan ?? "账户"} · {_snapshot.Platform} · {_snapshot.Version}";
        }
        catch (HttpRequestException error)
        {
            AccountStatus.Text = "内核暂不可用";
            System.Diagnostics.Trace.TraceError($"Could not load settings state: {error.Message}");
        }
        catch (System.Text.Json.JsonException error)
        {
            AccountStatus.Text = "内核响应格式错误";
            System.Diagnostics.Trace.TraceError($"Could not decode settings state: {error.Message}");
        }
    }

    private void OnNavigationSelectionChanged(
        NavigationView sender,
        NavigationViewSelectionChangedEventArgs args)
    {
        if (_isNavigating)
        {
            return;
        }
        if (args.SelectedItem is NavigationViewItem item && item.Tag is string key
            && _tabs.TryGetValue(key, out var tab))
        {
            Navigate(tab, addHistory: true);
        }
    }

    private void OnAccountHeaderClick(object sender, RoutedEventArgs e) =>
        Navigate(SettingsTab.Account, addHistory: true);

    private void OnSearchTextChanged(AutoSuggestBox sender, AutoSuggestBoxTextChangedEventArgs args)
    {
        if (args.Reason != AutoSuggestionBoxTextChangeReason.UserInput)
        {
            return;
        }
        var query = sender.Text;
        var hasQuery = !string.IsNullOrWhiteSpace(query);
        AccountHeader.Visibility = SettingsSearch.Matches(SettingsTab.Account, query)
            ? Visibility.Visible
            : Visibility.Collapsed;
        SeparatorGroup1.Visibility = hasQuery ? Visibility.Collapsed : Visibility.Visible;
        SeparatorGroup2.Visibility = hasQuery ? Visibility.Collapsed : Visibility.Visible;
        foreach (var item in Navigation.MenuItems.OfType<NavigationViewItem>())
        {
            if (Enum.TryParse<SettingsTab>(item.Tag?.ToString(), true, out var tab))
            {
                item.Visibility = SettingsSearch.Matches(tab, query)
                    ? Visibility.Visible
                    : Visibility.Collapsed;
            }
        }
    }

    private void AddHistoryAccelerator(VirtualKey key)
    {
        var accelerator = new KeyboardAccelerator { Key = key, Modifiers = VirtualKeyModifiers.Menu };
        accelerator.Invoked += (_, args) =>
        {
            NavigateHistory(key == VirtualKey.Left ? _history.Back() : _history.Forward());
            args.Handled = true;
        };
        RootGrid.KeyboardAccelerators.Add(accelerator);
    }

    private void Navigate(SettingsTab tab, bool addHistory)
    {
        if (addHistory)
        {
            _history.Navigate(tab);
        }
        PageFrame.Navigate(tab switch
        {
            SettingsTab.Account => typeof(Pages.AccountPage),
            SettingsTab.Server => typeof(Pages.ServerPage),
            SettingsTab.Devices => typeof(Pages.DevicesPage),
            SettingsTab.Approval => typeof(Pages.ApprovalModelPage),
            SettingsTab.Appearance => typeof(Pages.AppearancePage),
            SettingsTab.Startup => typeof(Pages.StartupPage),
            SettingsTab.Privacy => typeof(Pages.PrivacyPage),
            SettingsTab.About => typeof(Pages.AboutPage),
            _ => throw new ArgumentOutOfRangeException(nameof(tab))
        }, _pageContext);
        BackButton.IsEnabled = _history.CanGoBack;
        ForwardButton.IsEnabled = _history.CanGoForward;
        _isNavigating = true;
        Navigation.SelectedItem = Navigation.MenuItems
            .OfType<NavigationViewItem>()
            .FirstOrDefault(item => string.Equals(item.Tag?.ToString(), tab.ToString(), StringComparison.OrdinalIgnoreCase));
        _isNavigating = false;
    }

    private void NavigateHistory(SettingsTab? tab)
    {
        if (tab is { } destination)
        {
            Navigate(destination, addHistory: false);
        }
    }
}
