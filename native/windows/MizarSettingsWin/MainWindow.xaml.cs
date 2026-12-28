using System.Runtime.InteropServices;
using Microsoft.UI;
using Microsoft.UI.Composition.SystemBackdrops;
using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Media;
using MizarSettingsWin.Core.Models;
using MizarSettingsWin.Core.Services;
using Windows.Graphics;
using Windows.System;
using Windows.UI;
using WinRT.Interop;

namespace MizarSettingsWin;

public sealed record SettingsPageContext(
    KernelApiClient Client,
    Action<string, string> ApplyAppearance,
    Func<string> CurrentTheme,
    Func<string> CurrentAccent);

public sealed partial class MainWindow : Window
{
    [DllImport("user32.dll")]
    private static extern uint GetDpiForWindow(IntPtr hwnd);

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
        Title = "AGI Mizar 设置";
        ExtendsContentIntoTitleBar = true;
        SetTitleBar(TitleBarDragRegion);
        ConfigureWindowBounds();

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
        RootGrid.ActualThemeChanged += (_, _) => UpdateTitleBarButtonColors();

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
        _ = _client.WatchEventsAsync(evt =>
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

    private void ConfigureWindowBounds()
    {
        var hwnd = WindowNative.GetWindowHandle(this);
        var dpi = GetDpiForWindow(hwnd);
        var scale = dpi > 0 ? dpi / 96.0 : 1.0;
        var width = (int)Math.Round(1040 * scale);
        var height = (int)Math.Round(720 * scale);
        AppWindow.Resize(new SizeInt32(width, height));

        var displayArea = DisplayArea.GetFromWindowId(AppWindow.Id, DisplayAreaFallback.Primary);
        if (displayArea is not null)
        {
            var workArea = displayArea.WorkArea;
            var x = workArea.X + Math.Max(0, (workArea.Width - width) / 2);
            var y = workArea.Y + Math.Max(0, (workArea.Height - height) / 2);
            AppWindow.Move(new PointInt32(x, y));
        }
    }

    private void UpdateTitleBarButtonColors()
    {
        var titleBar = AppWindow.TitleBar;
        if (titleBar is null)
        {
            return;
        }
        var isDark = _currentTheme is "dark" or "oled"
            || (_currentTheme == "system" && RootGrid.ActualTheme == ElementTheme.Dark);
        titleBar.ButtonBackgroundColor = Colors.Transparent;
        titleBar.ButtonInactiveBackgroundColor = Colors.Transparent;
        if (isDark)
        {
            titleBar.ButtonForegroundColor = Colors.White;
            titleBar.ButtonHoverForegroundColor = Colors.White;
            titleBar.ButtonHoverBackgroundColor = Color.FromArgb(24, 255, 255, 255);
            titleBar.ButtonPressedForegroundColor = Color.FromArgb(200, 255, 255, 255);
            titleBar.ButtonPressedBackgroundColor = Color.FromArgb(16, 255, 255, 255);
            titleBar.ButtonInactiveForegroundColor = Color.FromArgb(140, 255, 255, 255);
        }
        else
        {
            titleBar.ButtonForegroundColor = Color.FromArgb(255, 25, 25, 25);
            titleBar.ButtonHoverForegroundColor = Colors.Black;
            titleBar.ButtonHoverBackgroundColor = Color.FromArgb(16, 0, 0, 0);
            titleBar.ButtonPressedForegroundColor = Color.FromArgb(180, 0, 0, 0);
            titleBar.ButtonPressedBackgroundColor = Color.FromArgb(28, 0, 0, 0);
            titleBar.ButtonInactiveForegroundColor = Color.FromArgb(130, 25, 25, 25);
        }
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
        UpdateTitleBarButtonColors();
        UpdateAccountHeaderHighlight();
    }

    private void UpdateAccountHeaderHighlight()
    {
        if (_history.Current == SettingsTab.Account)
        {
            var isDark = _currentTheme is "dark" or "oled"
                || (_currentTheme == "system" && RootGrid.ActualTheme == ElementTheme.Dark);
            AccountHeader.Background = new SolidColorBrush(
                isDark ? Color.FromArgb(18, 255, 255, 255) : Color.FromArgb(14, 0, 0, 0));
        }
        else
        {
            AccountHeader.Background = new SolidColorBrush(Colors.Transparent);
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
            AccountStatus.Text = account.Value?.User?.Email
                ?? $"{account.Value?.User?.Plan ?? "本地账户"} · v{_snapshot.Version}";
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
        if (tab == SettingsTab.Account)
        {
            // Clear nav-item highlight when Account top card is active
            Navigation.SelectedItem = null;
            foreach (var navItem in Navigation.MenuItems.OfType<NavigationViewItem>())
            {
                navItem.IsSelected = false;
                VisualStateManager.GoToState(navItem, "Normal", false);
            }
        }
        else
        {
            Navigation.SelectedItem = Navigation.MenuItems
                .OfType<NavigationViewItem>()
                .FirstOrDefault(item => string.Equals(item.Tag?.ToString(), tab.ToString(), StringComparison.OrdinalIgnoreCase));
        }
        UpdateAccountHeaderHighlight();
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
