using System.Net.Http;
using System.Text.Json;
using CommunityToolkit.WinUI.Controls;
using Microsoft.UI;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;
using Microsoft.UI.Xaml.Navigation;
using Microsoft.UI.Xaml.Shapes;
using MizarSettingsWin.Controls;
using MizarSettingsWin.Core.Models;
using MizarSettingsWin.Core.Services;

namespace MizarSettingsWin.Pages;

public sealed partial class AccountPage : Page
{
    public AccountPage() => InitializeComponent();

    protected override async void OnNavigatedTo(NavigationEventArgs e)
    {
        base.OnNavigatedTo(e);
        if (!SettingsPageSupport.TryResolveContext(e.Parameter, out var context)) return;
        var client = context.Client;
        ContentPanel.Children.Clear();
        ContentPanel.Children.Add(SettingsPageSupport.Hero(SettingsTab.Account));

        var avatar = new PersonPicture { DisplayName = "Mizar", Width = 64, Height = 64 };
        var nameBlock = new TextBlock { Text = "正在读取账户状态…", FontWeight = Microsoft.UI.Text.FontWeights.SemiBold };
        var detailBlock = new TextBlock { Text = "等待内核返回账户信息", Opacity = 0.72, FontSize = 12 };
        var profileRow = new StackPanel
        {
            Orientation = Orientation.Horizontal,
            Spacing = 12,
            Children =
            {
                avatar,
                new StackPanel { VerticalAlignment = VerticalAlignment.Center, Spacing = 2, Children = { nameBlock, detailBlock } }
            }
        };
        ContentPanel.Children.Add(SettingsPageSupport.Card("当前账户", "登录状态与订阅信息", profileRow));

        async Task RefreshAccountAsync()
        {
            try
            {
                var response = await client.CommandAsync<AccountResponse>(new { op = "account" });
                if (response.Value?.User is { } user)
                {
                    avatar.DisplayName = user.Username;
                    nameBlock.Text = user.Username;
                    detailBlock.Text = string.IsNullOrWhiteSpace(user.Email)
                        ? $"计划：{user.Plan}"
                        : $"{user.Email} · {user.Plan}";
                }
                else
                {
                    avatar.DisplayName = "Mizar";
                    nameBlock.Text = "尚未登录";
                    detailBlock.Text = "登录后可同步多端设备与云端服务";
                }
            }
            catch (HttpRequestException error)
            {
                nameBlock.Text = "账户状态不可用";
                detailBlock.Text = error.Message;
            }
            catch (JsonException error)
            {
                nameBlock.Text = "账户响应无效";
                detailBlock.Text = error.Message;
            }
        }

        var identifier = new TextBox { Header = "邮箱或用户名", PlaceholderText = "name@example.com" };
        var password = new PasswordBox { Header = "密码" };
        var login = new Button { Content = "登录" };
        login.Click += async (_, _) =>
        {
            if (await SettingsPageSupport.SendCommandAsync(this, client, new
            {
                op = "account_login",
                identifier = identifier.Text.Trim(),
                password = password.Password
            }))
            {
                password.Password = "";
                await RefreshAccountAsync();
            }
        };
        ContentPanel.Children.Add(SettingsPageSupport.Card("登录 AGI Mizar", "账户凭据由本机内核发送给账户服务", new StackPanel
        {
            Spacing = 10,
            Children = { identifier, password, login }
        }));

        var logout = new Button { Content = "退出登录", Foreground = new SolidColorBrush(Colors.Red) };
        logout.Click += async (_, _) =>
        {
            var confirm = await SettingsPageSupport.ConfirmAsync(this, "退出登录", "确定要退出当前账户吗？");
            if (confirm == ContentDialogResult.Primary
                && await SettingsPageSupport.SendCommandAsync(this, client, new { op = "account_logout" }))
            {
                await RefreshAccountAsync();
            }
        };
        ContentPanel.Children.Add(SettingsPageSupport.Card("账户操作", "退出后本机将清除登录状态", logout));

        await RefreshAccountAsync();
    }
}

public sealed partial class ServerPage : Page
{
    public ServerPage() => InitializeComponent();

    protected override async void OnNavigatedTo(NavigationEventArgs e)
    {
        base.OnNavigatedTo(e);
        if (!SettingsPageSupport.TryResolveContext(e.Parameter, out var context)) return;
        var client = context.Client;
        ContentPanel.Children.Clear();
        ContentPanel.Children.Add(SettingsPageSupport.Hero(SettingsTab.Server));

        var mode = new RadioButtons { Header = "连接模式", ItemsSource = new[] { "官方服务器", "自建服务器" }, SelectedIndex = 0 };
        var origin = new TextBox { Header = "服务器地址", PlaceholderText = "https://relay.example.com" };
        var pin = new PasswordBox { Header = "服务器 PIN（留空保留已保存 PIN）" };
        var statusBar = new InfoBar { IsOpen = false, Severity = InfoBarSeverity.Informational };

        var apply = new Button { Content = "检测并切换" };
        apply.Click += async (_, _) =>
        {
            var pinValue = string.IsNullOrEmpty(pin.Password) ? null : pin.Password;
            var probe = await SettingsPageSupport.SendAsync<ServerProbeResult>(this, client, new Dictionary<string, object?>
            {
                ["op"] = "server_probe",
                ["origin"] = origin.Text.Trim(),
                ["pin"] = pinValue
            });
            if (probe?.Ok == true)
            {
                var saved = await SettingsPageSupport.SendCommandAsync(this, client, new Dictionary<string, object?>
                {
                    ["op"] = "set_server_prefs",
                    ["mode"] = "selfHosted",
                    ["origin"] = origin.Text.Trim(),
                    ["pin"] = pinValue
                });
                if (saved)
                {
                    mode.SelectedIndex = 1;
                    statusBar.Severity = InfoBarSeverity.Success;
                    statusBar.Message = $"已切换到自建服务器：{origin.Text.Trim()}";
                    statusBar.IsOpen = true;
                }
            }
            else if (probe is not null)
            {
                statusBar.Severity = InfoBarSeverity.Warning;
                statusBar.Message = probe.Message ?? probe.Error ?? "自建服务器检测未通过";
                statusBar.IsOpen = true;
            }
        };

        var official = new Button { Content = "使用官方服务器" };
        official.Click += async (_, _) =>
        {
            if (await SettingsPageSupport.SendCommandAsync(this, client, new
            {
                op = "set_server_prefs",
                mode = "official",
                origin = "",
                pin = ""
            }))
            {
                mode.SelectedIndex = 0;
                statusBar.Severity = InfoBarSeverity.Success;
                statusBar.Message = "已切换到官方服务器";
                statusBar.IsOpen = true;
            }
        };

        var buttons = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8, Children = { apply, official } };
        ContentPanel.Children.Add(statusBar);
        ContentPanel.Children.Add(SettingsPageSupport.Card("服务器", "切换官方或自建 relay", new StackPanel
        {
            Spacing = 10,
            Children = { mode, origin, pin, buttons }
        }));

        try
        {
            var state = await client.GetStateAsync();
            mode.SelectedIndex = string.Equals(state.Server.Mode, "selfHosted", StringComparison.OrdinalIgnoreCase) ? 1 : 0;
            origin.Text = state.Server.Origin;
            if (state.Server.HasPin)
            {
                pin.PlaceholderText = "已配置 PIN（留空保持不变）";
            }
        }
        catch (HttpRequestException error)
        {
            statusBar.Severity = InfoBarSeverity.Error;
            statusBar.Message = $"无法读取服务器配置：{error.Message}";
            statusBar.IsOpen = true;
        }
        catch (JsonException error)
        {
            statusBar.Severity = InfoBarSeverity.Error;
            statusBar.Message = $"服务器配置格式无效：{error.Message}";
            statusBar.IsOpen = true;
        }
    }
}

public sealed partial class DevicesPage : Page
{
    public DevicesPage() => InitializeComponent();

    protected override async void OnNavigatedTo(NavigationEventArgs e)
    {
        base.OnNavigatedTo(e);
        if (!SettingsPageSupport.TryResolveContext(e.Parameter, out var context)) return;
        var client = context.Client;
        ContentPanel.Children.Clear();
        ContentPanel.Children.Add(SettingsPageSupport.Hero(SettingsTab.Devices));

        var rows = new StackPanel { Spacing = 8 };
        var relayStatusRow = new StackPanel { Spacing = 6 };
        ContentPanel.Children.Add(SettingsPageSupport.Card("设备与连接", "桌面端与 Mizar 手机端", rows));

        async Task ReloadDevicesAsync()
        {
            rows.Children.Clear();
            relayStatusRow.Children.Clear();
            try
            {
                var state = await client.GetStateAsync();
                foreach (var device in state.Devices)
                {
                    var deviceRow = SettingsPageSupport.InfoRow(
                        device.Name,
                        device.Online ? "在线" : "离线",
                        device.Online ? Colors.SeaGreen : Colors.Gray);
                    var forget = new Button { Content = "移除" };
                    forget.Click += async (_, _) =>
                    {
                        if (await SettingsPageSupport.ConfirmAsync(this, "移除设备", $"确定移除“{device.Name}”吗？")
                            == ContentDialogResult.Primary
                            && await SettingsPageSupport.SendCommandAsync(this, client, new { op = "device_forget", id = device.Id }))
                        {
                            rows.Children.Remove(deviceRow);
                        }
                    };
                    deviceRow.Children.Add(forget);
                    rows.Children.Add(deviceRow);
                }
                rows.Children.Add(SettingsPageSupport.InfoRow("AGI Mizar 桌面端", $"本机 · {state.Platform}", Colors.DodgerBlue));

                var relay = await client.CommandAsync<RelayStatusResponse>(new { op = "relay_status" });
                var connected = relay.Value?.Connected == true;
                relayStatusRow.Children.Add(SettingsPageSupport.InfoRow(
                    connected ? "Relay 已连接" : "Relay 未连接",
                    relay.Value?.State ?? (connected ? "隧道在线" : "等待重连"),
                    connected ? Colors.SeaGreen : Colors.Orange));
            }
            catch (HttpRequestException error)
            {
                rows.Children.Add(new InfoBar { IsOpen = true, Severity = InfoBarSeverity.Error, Message = error.Message });
            }
            catch (JsonException error)
            {
                rows.Children.Add(new InfoBar { IsOpen = true, Severity = InfoBarSeverity.Error, Message = error.Message });
            }
        }

        var refresh = new Button { Content = "刷新连接状态" };
        refresh.Click += async (_, _) => await ReloadDevicesAsync();
        ContentPanel.Children.Add(SettingsPageSupport.Card("连接状态", "本机与 relay 的实时连接状态", new StackPanel
        {
            Spacing = 10,
            Children = { relayStatusRow, refresh }
        }));

        await ReloadDevicesAsync();
    }
}

public sealed partial class ApprovalModelPage : Page
{
    public ApprovalModelPage() => InitializeComponent();

    protected override async void OnNavigatedTo(NavigationEventArgs e)
    {
        base.OnNavigatedTo(e);
        if (!SettingsPageSupport.TryResolveContext(e.Parameter, out var context)) return;
        var client = context.Client;
        ContentPanel.Children.Clear();
        ContentPanel.Children.Add(SettingsPageSupport.Hero(SettingsTab.Approval));

        var hydrating = true;
        var tiers = new RadioButtons { Header = "审批与叙事模型", ItemsSource = new[] { "Mizarllm", "Mizarllm Lite", "云端模型" }, SelectedIndex = 0 };
        tiers.SelectionChanged += async (_, _) =>
        {
            if (hydrating) return;
            var tier = tiers.SelectedIndex switch { 1 => "mizarllm_lite", 2 => "cloud", _ => "mizarllm" };
            await SettingsPageSupport.SendAsync(this, client, new { op = "set_narrator_prefs", tier });
        };
        ContentPanel.Children.Add(SettingsPageSupport.Card("模型选择", "选择本地或云端审批模型", tiers));

        var endpoint = new TextBox { Header = "Cloud endpoint", PlaceholderText = "https://api.example.com/v1" };
        var model = new TextBox { Header = "Cloud model", PlaceholderText = "model-id" };
        var key = new PasswordBox { Header = "API key（留空保留已保存密钥）" };
        var keyStatus = new TextBlock { Text = "API key 不会从内核读回", FontSize = 12, Opacity = 0.72 };

        var cloudSave = new Button { Content = "保存云端模型" };
        cloudSave.Click += async (_, _) =>
        {
            var payload = new Dictionary<string, object?>
            {
                ["op"] = "set_narrator_prefs",
                ["tier"] = "cloud",
                ["cloud_endpoint"] = endpoint.Text.Trim(),
                ["cloud_model"] = model.Text.Trim(),
                ["cloud_api_key"] = string.IsNullOrEmpty(key.Password) ? null : key.Password
            };
            if (await SettingsPageSupport.SendCommandAsync(this, client, payload))
            {
                hydrating = true;
                tiers.SelectedIndex = 2;
                hydrating = false;
                if (!string.IsNullOrEmpty(key.Password))
                {
                    key.Password = "";
                    keyStatus.Text = "已保存新的 API key";
                }
            }
        };

        var clearKey = new Button { Content = "清除密钥" };
        clearKey.Click += async (_, _) =>
        {
            if (await SettingsPageSupport.ConfirmAsync(this, "清除 API key", "确定要清除已保存的云端模型密钥吗？")
                == ContentDialogResult.Primary
                && await SettingsPageSupport.SendCommandAsync(this, client, new Dictionary<string, object?>
                {
                    ["op"] = "set_narrator_prefs",
                    ["tier"] = tiers.SelectedIndex switch { 1 => "mizarllm_lite", 2 => "cloud", _ => "mizarllm" },
                    ["cloud_api_key"] = ""
                }))
            {
                keyStatus.Text = "未配置 API key";
            }
        };

        var cloudButtons = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8, Children = { cloudSave, clearKey } };
        ContentPanel.Children.Add(SettingsPageSupport.Card("云端模型", "兼容 OpenAI 接口的云端推理端点", new StackPanel
        {
            Spacing = 8,
            Children = { endpoint, model, key, keyStatus, cloudButtons }
        }));

        var local = new SettingsExpander
        {
            Header = "本地模型",
            Description = "检查、下载、取消或回滚 Mizarllm 本地模型",
            IsExpanded = true,
            Margin = new Thickness(0, 0, 0, 4)
        };
        var actions = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8 };
        var version = new TextBox { PlaceholderText = "模型版本", Width = 140 };
        actions.Children.Add(version);
        actions.Children.Add(SettingsPageSupport.CommandButton(this, client, "检查", new { op = "model_check" }));
        var download = new Button { Content = "下载" };
        download.Click += async (_, _) => await SettingsPageSupport.SendAsync(this, client, new
        {
            op = "model_download",
            version = version.Text.Trim()
        });
        actions.Children.Add(download);
        actions.Children.Add(SettingsPageSupport.CommandButton(this, client, "取消下载", new { op = "model_cancel" }));
        actions.Children.Add(SettingsPageSupport.CommandButton(this, client, "回滚", new { op = "model_rollback" }));
        local.Items.Add(new SettingsCard { Header = "模型管理", Content = actions });
        ContentPanel.Children.Add(local);

        try
        {
            var state = await client.GetStateAsync();
            tiers.SelectedIndex = state.Narrator.Tier switch
            {
                "mizarllm_lite" => 1,
                "cloud" => 2,
                _ => 0
            };
            endpoint.Text = state.Narrator.CloudEndpoint;
            model.Text = state.Narrator.CloudModel;
            keyStatus.Text = state.Narrator.CloudApiKeySet
                ? "已配置 API key（留空将保持不变）"
                : "尚未配置 API key";
        }
        catch (HttpRequestException error)
        {
            ContentPanel.Children.Insert(1, new InfoBar { IsOpen = true, Severity = InfoBarSeverity.Error, Message = error.Message });
        }
        catch (JsonException error)
        {
            ContentPanel.Children.Insert(1, new InfoBar { IsOpen = true, Severity = InfoBarSeverity.Error, Message = error.Message });
        }
        finally
        {
            hydrating = false;
        }
    }
}

public sealed partial class AppearancePage : Page
{
    public AppearancePage() => InitializeComponent();

    protected override async void OnNavigatedTo(NavigationEventArgs e)
    {
        base.OnNavigatedTo(e);
        if (!SettingsPageSupport.TryResolveContext(e.Parameter, out var context)) return;
        var client = context.Client;
        ContentPanel.Children.Clear();
        ContentPanel.Children.Add(SettingsPageSupport.Hero(SettingsTab.Appearance));

        var hydrating = true;
        var currentTheme = context.CurrentTheme();
        var currentAccent = context.CurrentAccent();

        var themes = new RadioButtons { Header = "主题", ItemsSource = new[] { "跟随系统", "浅色", "深色" }, SelectedIndex = 0 };
        async Task SelectThemeAsync(string theme)
        {
            currentTheme = theme;
            context.ApplyAppearance(currentTheme, currentAccent);
            await SettingsPageSupport.SendAsync(this, client, new { op = "set_theme", theme });
        }

        themes.SelectionChanged += async (_, _) =>
        {
            if (hydrating) return;
            var theme = themes.SelectedIndex switch { 1 => "light", 2 => "dark", _ => "system" };
            await SelectThemeAsync(theme);
        };
        ContentPanel.Children.Add(SettingsPageSupport.Card("主题模式", "跟随系统、浅色或深色", themes));

        var previews = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 12 };
        foreach (var (name, key, background, foreground) in new[]
        {
            ("跟随系统", "system", "#F3F3F3", "#202020"),
            ("浅色", "light", "#FFFFFF", "#202020"),
            ("深色", "dark", "#202020", "#FFFFFF")
        })
        {
            var previewCard = new Button
            {
                Padding = new Thickness(0),
                CornerRadius = new CornerRadius(8),
                Content = new Border
                {
                    Width = 112,
                    Height = 68,
                    Padding = new Thickness(10),
                    CornerRadius = new CornerRadius(7),
                    Background = SettingsPageSupport.BrushFromHex(background),
                    Child = new TextBlock
                    {
                        Text = name,
                        Foreground = SettingsPageSupport.BrushFromHex(foreground),
                        FontWeight = Microsoft.UI.Text.FontWeights.SemiBold
                    }
                }
            };
            previewCard.Click += async (_, _) =>
            {
                hydrating = true;
                themes.SelectedIndex = key switch { "light" => 1, "dark" => 2, _ => 0 };
                hydrating = false;
                await SelectThemeAsync(key);
            };
            previews.Children.Add(previewCard);
        }
        ContentPanel.Children.Add(SettingsPageSupport.Card("主题预览", "点击预览卡片快速切换", previews));

        var swatches = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 10 };
        foreach (var accent in Enum.GetValues<AccentName>())
        {
            var palette = AccentPalette.For(accent);
            var chip = new StackPanel
            {
                Orientation = Orientation.Horizontal,
                Spacing = 6,
                Children =
                {
                    new Ellipse { Width = 12, Height = 12, Fill = SettingsPageSupport.BrushFromHex(palette.Light) },
                    new TextBlock { Text = AccentPalette.DisplayName(accent), VerticalAlignment = VerticalAlignment.Center }
                }
            };
            var button = new Button { Content = chip, Tag = accent };
            button.Click += async (_, _) =>
            {
                currentAccent = accent.ToString().ToLowerInvariant();
                context.ApplyAppearance(currentTheme, currentAccent);
                await SettingsPageSupport.SendAsync(this, client, new { op = "set_accent", accent = currentAccent });
            };
            swatches.Children.Add(button);
        }
        ContentPanel.Children.Add(SettingsPageSupport.Card("强调色", "实时应用到 WinUI 窗口与主窗口", swatches));

        try
        {
            var prefs = await client.GetPreferencesAsync();
            currentTheme = prefs.Theme;
            currentAccent = prefs.Accent;
            themes.SelectedIndex = prefs.Theme switch
            {
                "light" => 1,
                "dark" or "oled" => 2,
                _ => 0
            };
            context.ApplyAppearance(currentTheme, currentAccent);
        }
        catch (HttpRequestException)
        {
            themes.SelectedIndex = currentTheme switch { "light" => 1, "dark" or "oled" => 2, _ => 0 };
        }
        catch (JsonException)
        {
            themes.SelectedIndex = currentTheme switch { "light" => 1, "dark" or "oled" => 2, _ => 0 };
        }
        finally
        {
            hydrating = false;
        }
    }
}

public sealed partial class StartupPage : Page
{
    public StartupPage() => InitializeComponent();

    protected override async void OnNavigatedTo(NavigationEventArgs e)
    {
        base.OnNavigatedTo(e);
        if (!SettingsPageSupport.TryResolveContext(e.Parameter, out var context)) return;
        var client = context.Client;
        ContentPanel.Children.Clear();
        ContentPanel.Children.Add(SettingsPageSupport.Hero(SettingsTab.Startup));
        try
        {
            var settings = await client.GetShellSettingsAsync();
            if (!settings.Available)
            {
                ContentPanel.Children.Add(new InfoBar
                {
                    IsOpen = true,
                    Severity = InfoBarSeverity.Informational,
                    Message = "这些开关仅在桌面 shell 模式中生效。"
                });
            }
            AddToggle(client, "开机静默启动", settings.LaunchAtLogin, settings.Available, value => new ShellSettingsPatchDto { LaunchAtLogin = value });
            AddToggle(client, "在任务栏显示图标", settings.ShowDockIcon, settings.Available, value => new ShellSettingsPatchDto { ShowDockIcon = value });
            AddToggle(client, "点击托盘只打开快捷菜单", settings.TrayMenuOnly, settings.Available, value => new ShellSettingsPatchDto { TrayMenuOnly = value });
        }
        catch (HttpRequestException error)
        {
            ContentPanel.Children.Add(new InfoBar { IsOpen = true, Severity = InfoBarSeverity.Error, Message = error.Message });
        }
        catch (JsonException error)
        {
            ContentPanel.Children.Add(new InfoBar { IsOpen = true, Severity = InfoBarSeverity.Error, Message = error.Message });
        }
    }

    private void AddToggle(
        KernelApiClient client,
        string title,
        bool initial,
        bool available,
        Func<bool, ShellSettingsPatchDto> patch)
    {
        var toggle = new ToggleSwitch { IsOn = initial, IsEnabled = available };
        toggle.Toggled += async (_, _) => await SettingsPageSupport.RunAsync(
            this, () => client.PatchShellSettingsAsync(patch(toggle.IsOn)));
        ContentPanel.Children.Add(SettingsPageSupport.Card(title, "保存到当前桌面 shell 设置", toggle));
    }
}

public sealed partial class PrivacyPage : Page
{
    public PrivacyPage() => InitializeComponent();

    protected override async void OnNavigatedTo(NavigationEventArgs e)
    {
        base.OnNavigatedTo(e);
        if (!SettingsPageSupport.TryResolveContext(e.Parameter, out var context)) return;
        var client = context.Client;
        ContentPanel.Children.Clear();
        ContentPanel.Children.Add(SettingsPageSupport.Hero(SettingsTab.Privacy));
        StateSnapshot state;
        try
        {
            state = await client.GetStateAsync();
        }
        catch (HttpRequestException error)
        {
            ContentPanel.Children.Add(new InfoBar
            {
                IsOpen = true,
                Severity = InfoBarSeverity.Error,
                Message = $"无法读取隐私设置：{error.Message}"
            });
            return;
        }
        catch (JsonException error)
        {
            ContentPanel.Children.Add(new InfoBar
            {
                IsOpen = true,
                Severity = InfoBarSeverity.Error,
                Message = $"内核响应无效：{error.Message}"
            });
            return;
        }
        var share = new ToggleSwitch { IsOn = state.Dataset.Enabled };
        share.Toggled += async (_, _) => await SettingsPageSupport.SendAsync(this, client, new
        {
            op = "dataset_share",
            enabled = share.IsOn
        });
        ContentPanel.Children.Add(SettingsPageSupport.Card("匿名共享会话数据", "不会共享账户信息、消息内容或凭据", share));

        var chips = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 6 };
        void AddProjectChip(string project)
        {
            var chip = new Button { Content = $"{project}  ×", Tag = project };
            chip.Click += async (_, _) =>
            {
                var updated = state.Dataset.ExcludedProjects.Where(item => item != project).ToArray();
                if (!await SettingsPageSupport.SendCommandAsync(
                    this, client, new { op = "dataset_exclude", projects = updated }))
                {
                    return;
                }
                state = state with { Dataset = state.Dataset with { ExcludedProjects = updated.ToList() } };
                chips.Children.Remove(chip);
            };
            chips.Children.Add(chip);
        }
        foreach (var project in state.Dataset.ExcludedProjects)
        {
            AddProjectChip(project);
        }

        var input = new TextBox { PlaceholderText = "输入项目名称" };
        var add = new Button { Content = "添加排除项" };
        add.Click += async (_, _) =>
        {
            var project = input.Text.Trim();
            if (string.IsNullOrEmpty(project))
            {
                return;
            }
            var updated = state.Dataset.ExcludedProjects.Append(project).Distinct().ToArray();
            if (!await SettingsPageSupport.SendCommandAsync(
                this, client, new { op = "dataset_exclude", projects = updated }))
            {
                return;
            }
            state = state with { Dataset = state.Dataset with { ExcludedProjects = updated.ToList() } };
            if (!chips.Children.OfType<Button>().Any(button => Equals(button.Tag, project)))
            {
                AddProjectChip(project);
            }
            input.Text = "";
        };
        var privacyPolicy = new Button { Content = "查看隐私政策" };
        privacyPolicy.Click += async (_, _) => await SettingsPageSupport.SendAsync(this, client, new
        {
            op = "open_external",
            url = "https://dsh-mizar.shirazu-nagisa.com/privacy"
        });
        ContentPanel.Children.Add(SettingsPageSupport.Card("永不共享的项目", "排除列表仅保存在本机", new StackPanel
        {
            Spacing = 8,
            Children = { chips, input, add, privacyPolicy }
        }));
    }
}

public sealed partial class AboutPage : Page
{
    public AboutPage() => InitializeComponent();

    protected override async void OnNavigatedTo(NavigationEventArgs e)
    {
        base.OnNavigatedTo(e);
        if (!SettingsPageSupport.TryResolveContext(e.Parameter, out var context)) return;
        var client = context.Client;
        ContentPanel.Children.Clear();
        ContentPanel.Children.Add(SettingsPageSupport.Hero(SettingsTab.About));

        var versionText = new TextBlock { Text = "正在读取版本信息…", VerticalAlignment = VerticalAlignment.Center };
        var updateSummary = new TextBlock { Text = "检查是否有可用更新", FontSize = 12, Opacity = 0.72 };
        ContentPanel.Children.Add(SettingsPageSupport.Card("AGI Mizar", "原生 Windows 设置", new StackPanel
        {
            Spacing = 4,
            Children = { versionText, updateSummary }
        }));

        var installButton = SettingsPageSupport.ActionButton(this, "安装并重启", async () =>
            await client.InstallUpdateAsync());
        installButton.IsEnabled = false;

        var checkButton = SettingsPageSupport.ActionButton(this, "检查更新", async () =>
        {
            var info = await client.CheckUpdateAsync();
            installButton.IsEnabled = info.Available && info.Installable;
            updateSummary.Text = info.Available
                ? $"发现新版本 {info.Latest}"
                : "当前已是最新版本";
            await SettingsPageSupport.InfoAsync(this, "更新", updateSummary.Text);
        });

        ContentPanel.Children.Add(SettingsPageSupport.Card("软件更新", "检查并安装桌面端更新", new StackPanel
        {
            Orientation = Orientation.Horizontal,
            Spacing = 8,
            Children = { checkButton, installButton }
        }));

        var hydrating = true;
        var developerMode = new ToggleSwitch();
        developerMode.Toggled += async (_, _) =>
        {
            if (hydrating) return;
            await SettingsPageSupport.SendAsync(this, client, new
            {
                op = "set_developer_mode",
                enabled = developerMode.IsOn
            });
        };
        ContentPanel.Children.Add(SettingsPageSupport.Card("开发者模式", "启用实验性中继覆盖与诊断选项", developerMode));

        var links = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8 };
        links.Children.Add(SettingsPageSupport.CommandButton(this, client, "GitHub", new
        {
            op = "open_external",
            url = "https://github.com/DSH-Mizar-Dev/AGI-Mizar"
        }));
        links.Children.Add(SettingsPageSupport.CommandButton(this, client, "文档站", new
        {
            op = "open_external",
            url = "https://dsh-mizar.shirazu-nagisa.com"
        }));
        links.Children.Add(SettingsPageSupport.CommandButton(this, client, "发布页", new
        {
            op = "open_external",
            url = "https://github.com/DSH-Mizar-Dev/AGI-Mizar/releases"
        }));
        ContentPanel.Children.Add(SettingsPageSupport.Card("项目链接", "源码、文档与发行说明", links));

        try
        {
            var state = await client.GetStateAsync();
            versionText.Text = $"版本 {state.Version} · {state.Platform}";
            var dev = await client.CommandAsync<DeveloperModeResponse>(new { op = "developer_mode" });
            developerMode.IsOn = dev.Value?.Enabled == true;
            var update = await client.GetUpdateAsync();
            installButton.IsEnabled = update.Available && update.Installable;
            updateSummary.Text = update.Available
                ? $"可用更新：{update.Latest}"
                : update.Supported ? "当前已是最新版本" : "当前安装不支持自动更新";
        }
        catch (HttpRequestException error)
        {
            versionText.Text = $"无法读取版本：{error.Message}";
        }
        catch (JsonException error)
        {
            versionText.Text = $"响应解析失败：{error.Message}";
        }
        finally
        {
            hydrating = false;
        }
    }
}

internal static class SettingsPageSupport
{
    public static bool TryResolveContext(object? parameter, out SettingsPageContext context)
    {
        if (parameter is SettingsPageContext resolved)
        {
            context = resolved;
            return true;
        }
        if (parameter is KernelApiClient client)
        {
            context = new SettingsPageContext(client, (_, _) => { }, () => "system", () => "mizar");
            return true;
        }
        context = null!;
        return false;
    }

    public static SolidColorBrush BrushFromHex(string hex) => new(
        ColorHelper.FromArgb(
            255,
            Convert.ToByte(hex[1..3], 16),
            Convert.ToByte(hex[3..5], 16),
            Convert.ToByte(hex[5..7], 16)));

    public static SettingsCard Card(string title, string description, UIElement content) => new()
    {
        Header = title,
        Description = description,
        Content = content,
        Margin = new Thickness(0, 0, 0, 4)
    };

    public static SettingsCard Hero(SettingsTab tab) =>
        Card(tab.Title(), tab.Subtitle(), SettingsDemos.Create(tab));

    public static StackPanel InfoRow(string title, string subtitle, Windows.UI.Color color) => new()
    {
        Orientation = Orientation.Horizontal,
        Spacing = 12,
        Children =
        {
            new Ellipse
            {
                Width = 9,
                Height = 9,
                Fill = new SolidColorBrush(color),
                VerticalAlignment = VerticalAlignment.Center
            },
            new StackPanel
            {
                Children =
                {
                    new TextBlock { Text = title },
                    new TextBlock { Text = subtitle, Opacity = 0.72, FontSize = 12 }
                }
            }
        }
    };

    public static Button CommandButton(Page page, KernelApiClient client, string title, object command)
    {
        var button = new Button { Content = title };
        button.Click += async (_, _) => await SendAsync(page, client, command);
        return button;
    }

    public static Button ActionButton(Page page, string title, Func<Task> action)
    {
        var button = new Button { Content = title };
        button.Click += async (_, _) => await RunAsync(page, action);
        return button;
    }

    public static async Task RunAsync(Page page, Func<Task> action)
    {
        try { await action(); }
        catch (HttpRequestException error) { await InfoAsync(page, "请求失败", error.Message); }
        catch (JsonException error) { await InfoAsync(page, "响应无效", error.Message); }
    }

    public static async Task<T?> SendAsync<T>(Page page, KernelApiClient client, object command)
    {
        try
        {
            var response = await client.CommandAsync<T>(command);
            if (!response.Ok)
            {
                await InfoAsync(page, "操作失败", response.Error?.Message ?? "内核未能完成该操作。");
            }
            return response.Value;
        }
        catch (HttpRequestException error)
        {
            await InfoAsync(page, "无法连接内核", error.Message);
            return default;
        }
        catch (JsonException error)
        {
            await InfoAsync(page, "内核响应无效", error.Message);
            return default;
        }
    }

    public static async Task SendAsync(Page page, KernelApiClient client, object command) =>
        _ = await SendAsync<JsonElement>(page, client, command);

    public static async Task<bool> SendCommandAsync(Page page, KernelApiClient client, object command)
    {
        try
        {
            var response = await client.CommandAsync<JsonElement>(command);
            if (!response.Ok)
            {
                await InfoAsync(page, "操作失败", response.Error?.Message ?? "内核未能完成该操作。");
            }
            return response.Ok;
        }
        catch (HttpRequestException error)
        {
            await InfoAsync(page, "无法连接内核", error.Message);
            return false;
        }
        catch (JsonException error)
        {
            await InfoAsync(page, "内核响应无效", error.Message);
            return false;
        }
    }

    public static async Task<ContentDialogResult> ConfirmAsync(Page page, string title, string message)
    {
        if (page.XamlRoot is null)
        {
            return ContentDialogResult.None;
        }
        var dialog = new ContentDialog
        {
            XamlRoot = page.XamlRoot,
            Title = title,
            Content = message,
            PrimaryButtonText = "确定",
            CloseButtonText = "取消",
            DefaultButton = ContentDialogButton.Close
        };
        return await dialog.ShowAsync();
    }

    public static async Task InfoAsync(Page page, string title, string message)
    {
        if (page.XamlRoot is null)
        {
            return;
        }
        var dialog = new ContentDialog
        {
            XamlRoot = page.XamlRoot,
            Title = title,
            Content = message,
            CloseButtonText = "关闭"
        };
        await dialog.ShowAsync();
    }
}
