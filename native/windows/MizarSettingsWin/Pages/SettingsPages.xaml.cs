using System.Net.Http;
using System.Text.Json;
using CommunityToolkit.WinUI.Controls;
using Microsoft.UI;
using Microsoft.UI.Text;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;
using Microsoft.UI.Xaml.Navigation;
using Microsoft.UI.Xaml.Shapes;
using MizarSettingsWin.Controls;
using MizarSettingsWin.Core.Models;
using MizarSettingsWin.Core.Services;
using Windows.UI;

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
        ContentPanel.Children.Add(SettingsPageSupport.PageTitle(SettingsTab.Account));
        ContentPanel.Children.Add(SettingsPageSupport.HeroBanner(SettingsTab.Account, "\uE77B"));

        var avatar = new PersonPicture { DisplayName = "Mizar", Width = 56, Height = 56 };
        var nameBlock = new TextBlock { Text = "正在读取账户状态…", FontSize = 18, FontWeight = FontWeights.SemiBold };
        var detailBlock = new TextBlock { Text = "等待内核返回账户信息", FontSize = 13, Opacity = 0.72 };
        var planBadgeText = new TextBlock { Text = "同步中", FontSize = 12, FontWeight = FontWeights.SemiBold };
        var planBadge = SettingsPageSupport.PillBadge(planBadgeText);

        var profileCard = new Border
        {
            CornerRadius = new CornerRadius(8),
            Padding = new Thickness(20, 16, 20, 16),
            Margin = new Thickness(0, 0, 0, 8),
            Background = SettingsPageSupport.CardSurfaceBrush(),
            BorderBrush = SettingsPageSupport.CardBorderBrush(),
            BorderThickness = new Thickness(1),
            Child = new Grid
            {
                ColumnDefinitions =
                {
                    new ColumnDefinition { Width = GridLength.Auto },
                    new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) },
                    new ColumnDefinition { Width = GridLength.Auto }
                },
                ColumnSpacing = 16,
                Children =
                {
                    avatar,
                    SettingsPageSupport.SetCol(new StackPanel
                    {
                        VerticalAlignment = VerticalAlignment.Center,
                        Spacing = 3,
                        Children = { nameBlock, detailBlock }
                    }, 1),
                    SettingsPageSupport.SetCol(planBadge, 2)
                }
            }
        };
        ContentPanel.Children.Add(profileCard);

        ContentPanel.Children.Add(SettingsPageSupport.SectionTitle("账户管理"));

        var loginExpander = new SettingsExpander
        {
            Header = "登录或切换 AGI Mizar 账户",
            Description = "凭据仅发送至本机内核并与账户服务通信",
            HeaderIcon = SettingsPageSupport.Icon("\uE8D7"),
            IsExpanded = false
        };

        var identifier = new TextBox { PlaceholderText = "name@example.com", Width = 280 };
        var password = new PasswordBox { PlaceholderText = "输入密码", Width = 280 };
        var loginBtn = SettingsPageSupport.AccentButton("登录");

        loginExpander.Items.Add(new SettingsCard
        {
            Header = "邮箱或用户名",
            Description = "用于识别你的 AGI Mizar 账户",
            Content = identifier
        });
        loginExpander.Items.Add(new SettingsCard
        {
            Header = "密码",
            Description = "不会以明文保存在设置界面中",
            Content = password
        });
        loginExpander.Items.Add(new SettingsCard
        {
            Header = "提交登录",
            Description = "验证后立即同步多端设备与订阅权益",
            Content = loginBtn
        });
        ContentPanel.Children.Add(loginExpander);

        var logoutBtn = new Button { Content = "退出登录", Foreground = new SolidColorBrush(Color.FromArgb(255, 220, 38, 38)) };
        ContentPanel.Children.Add(SettingsPageSupport.Card(
            "退出当前账户",
            "退出后本机将清除登录状态，不会删除本地会话记录",
            "\uF3B1",
            logoutBtn));

        async Task RefreshAccountAsync()
        {
            try
            {
                var response = await client.CommandAsync<AccountResponse>(new { op = "account" });
                if (response.Value?.User is { } user)
                {
                    avatar.DisplayName = user.Username;
                    nameBlock.Text = user.Username;
                    detailBlock.Text = string.IsNullOrWhiteSpace(user.Email) ? "已登录 AGI Mizar 账户" : user.Email;
                    planBadgeText.Text = string.IsNullOrWhiteSpace(user.Plan) ? "已登录" : user.Plan;
                    loginExpander.IsExpanded = false;
                    logoutBtn.IsEnabled = true;
                }
                else
                {
                    avatar.DisplayName = "Mizar";
                    nameBlock.Text = "尚未登录";
                    detailBlock.Text = "登录后可同步多端设备与云端中继服务";
                    planBadgeText.Text = "未登录";
                    loginExpander.IsExpanded = true;
                    logoutBtn.IsEnabled = false;
                }
            }
            catch (HttpRequestException error)
            {
                nameBlock.Text = "账户状态不可用";
                detailBlock.Text = error.Message;
                planBadgeText.Text = "离线";
            }
            catch (JsonException error)
            {
                nameBlock.Text = "账户响应无效";
                detailBlock.Text = error.Message;
                planBadgeText.Text = "异常";
            }
        }

        loginBtn.Click += async (_, _) =>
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

        logoutBtn.Click += async (_, _) =>
        {
            var confirm = await SettingsPageSupport.ConfirmAsync(this, "退出登录", "确定要退出当前账户吗？");
            if (confirm == ContentDialogResult.Primary
                && await SettingsPageSupport.SendCommandAsync(this, client, new { op = "account_logout" }))
            {
                await RefreshAccountAsync();
            }
        };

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
        ContentPanel.Children.Add(SettingsPageSupport.PageTitle(SettingsTab.Server));
        ContentPanel.Children.Add(SettingsPageSupport.HeroBanner(SettingsTab.Server, "\uE968"));

        var statusBar = new InfoBar { IsOpen = false, Severity = InfoBarSeverity.Informational, Margin = new Thickness(0, 0, 0, 8) };
        ContentPanel.Children.Add(statusBar);

        ContentPanel.Children.Add(SettingsPageSupport.SectionTitle("中继连接"));

        var modeCombo = new ComboBox
        {
            Width = 200,
            ItemsSource = new[] { "官方服务器", "自建服务器" },
            SelectedIndex = 0
        };
        ContentPanel.Children.Add(SettingsPageSupport.Card(
            "服务器模式",
            "选择官方托管中继或接入你自己的自建 relay",
            "\uE774",
            modeCombo));

        var selfHostExpander = new SettingsExpander
        {
            Header = "自建服务器配置",
            Description = "输入 HTTPS 中继地址与可选 PIN，检测通过后生效",
            HeaderIcon = SettingsPageSupport.Icon("\uE839"),
            IsExpanded = true
        };

        var origin = new TextBox { PlaceholderText = "https://relay.example.com", Width = 280 };
        var pin = new PasswordBox { PlaceholderText = "可选 PIN（留空保留已保存项）", Width = 280 };
        var apply = SettingsPageSupport.AccentButton("检测并切换");
        var official = new Button { Content = "切回官方服务器" };

        selfHostExpander.Items.Add(new SettingsCard
        {
            Header = "服务器地址",
            Description = "完整的 HTTPS Origin，例如 https://relay.example.com",
            Content = origin
        });
        selfHostExpander.Items.Add(new SettingsCard
        {
            Header = "服务器 PIN",
            Description = "若中继开启访问口令，请在此填写；留空保持不变",
            Content = pin
        });
        selfHostExpander.Items.Add(new SettingsCard
        {
            Header = "验证与应用",
            Description = "先探测协议版本与可达性，再保存偏好",
            Content = new StackPanel
            {
                Orientation = Orientation.Horizontal,
                Spacing = 8,
                Children = { apply, official }
            }
        });
        ContentPanel.Children.Add(selfHostExpander);

        var hydrating = true;
        modeCombo.SelectionChanged += async (_, _) =>
        {
            if (hydrating) return;
            if (modeCombo.SelectedIndex == 0)
            {
                if (await SettingsPageSupport.SendCommandAsync(this, client, new
                {
                    op = "set_server_prefs",
                    mode = "official",
                    origin = "",
                    pin = ""
                }))
                {
                    statusBar.Severity = InfoBarSeverity.Success;
                    statusBar.Message = "已切换到官方服务器";
                    statusBar.IsOpen = true;
                }
            }
            else
            {
                selfHostExpander.IsExpanded = true;
            }
        };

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
                    hydrating = true;
                    modeCombo.SelectedIndex = 1;
                    hydrating = false;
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
                hydrating = true;
                modeCombo.SelectedIndex = 0;
                hydrating = false;
                statusBar.Severity = InfoBarSeverity.Success;
                statusBar.Message = "已切换到官方服务器";
                statusBar.IsOpen = true;
            }
        };

        try
        {
            var state = await client.GetStateAsync();
            var isSelfHost = string.Equals(state.Server.Mode, "selfHosted", StringComparison.OrdinalIgnoreCase);
            modeCombo.SelectedIndex = isSelfHost ? 1 : 0;
            selfHostExpander.IsExpanded = isSelfHost || string.IsNullOrWhiteSpace(state.Server.Origin);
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
        finally
        {
            hydrating = false;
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
        ContentPanel.Children.Add(SettingsPageSupport.PageTitle(SettingsTab.Devices));
        ContentPanel.Children.Add(SettingsPageSupport.HeroBanner(SettingsTab.Devices, "\uE772"));

        ContentPanel.Children.Add(SettingsPageSupport.SectionTitle("连接概览"));
        var relayDot = new Ellipse { Width = 8, Height = 8, Fill = new SolidColorBrush(Colors.Gray), VerticalAlignment = VerticalAlignment.Center };
        var relayLabel = new TextBlock { Text = "检测中…", VerticalAlignment = VerticalAlignment.Center };
        var refreshBtn = new Button { Content = "刷新连接状态" };
        var relayCard = SettingsPageSupport.Card(
            "中继隧道状态",
            "本机桌面端与中继服务器的实时连接",
            "\uE839",
            new StackPanel
            {
                Orientation = Orientation.Horizontal,
                Spacing = 12,
                VerticalAlignment = VerticalAlignment.Center,
                Children =
                {
                    new StackPanel { Orientation = Orientation.Horizontal, Spacing = 6, VerticalAlignment = VerticalAlignment.Center, Children = { relayDot, relayLabel } },
                    refreshBtn
                }
            });
        ContentPanel.Children.Add(relayCard);

        ContentPanel.Children.Add(SettingsPageSupport.SectionTitle("已连接设备"));
        var devicesList = new StackPanel { Spacing = 4 };
        ContentPanel.Children.Add(devicesList);

        async Task ReloadDevicesAsync()
        {
            devicesList.Children.Clear();
            try
            {
                var state = await client.GetStateAsync();
                devicesList.Children.Add(SettingsPageSupport.Card(
                    "AGI Mizar 桌面端",
                    $"当前设备 · {state.Platform} · v{state.Version}",
                    "\uE7F4",
                    SettingsPageSupport.StatusPill("本机在线", Color.FromArgb(255, 10, 120, 174))));

                foreach (var device in state.Devices)
                {
                    var subtitle = device.Online
                        ? (device.LiveActivity ? "在线 · 实时活动已开启" : "在线")
                        : "离线";
                    var forgetBtn = new Button { Content = "移除" };
                    var deviceCard = SettingsPageSupport.Card(
                        device.Name,
                        subtitle,
                        "\uE8EA",
                        new StackPanel
                        {
                            Orientation = Orientation.Horizontal,
                            Spacing = 10,
                            VerticalAlignment = VerticalAlignment.Center,
                            Children =
                            {
                                SettingsPageSupport.StatusPill(
                                    device.Online ? "在线" : "离线",
                                    device.Online ? Color.FromArgb(255, 22, 163, 74) : Color.FromArgb(255, 120, 124, 134)),
                                forgetBtn
                            }
                        });
                    forgetBtn.Click += async (_, _) =>
                    {
                        if (await SettingsPageSupport.ConfirmAsync(this, "移除设备", $"确定移除“{device.Name}”吗？")
                            == ContentDialogResult.Primary
                            && await SettingsPageSupport.SendCommandAsync(this, client, new { op = "device_forget", id = device.Id }))
                        {
                            devicesList.Children.Remove(deviceCard);
                        }
                    };
                    devicesList.Children.Add(deviceCard);
                }

                var relay = await client.CommandAsync<RelayStatusResponse>(new { op = "relay_status" });
                var connected = relay.Value?.Connected == true;
                relayDot.Fill = new SolidColorBrush(connected ? Color.FromArgb(255, 22, 163, 74) : Color.FromArgb(255, 234, 88, 12));
                relayLabel.Text = relay.Value?.State ?? (connected ? "已连接" : "未连接");
            }
            catch (HttpRequestException error)
            {
                devicesList.Children.Add(new InfoBar { IsOpen = true, Severity = InfoBarSeverity.Error, Message = error.Message });
            }
            catch (JsonException error)
            {
                devicesList.Children.Add(new InfoBar { IsOpen = true, Severity = InfoBarSeverity.Error, Message = error.Message });
            }
        }

        refreshBtn.Click += async (_, _) => await ReloadDevicesAsync();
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
        ContentPanel.Children.Add(SettingsPageSupport.PageTitle(SettingsTab.Approval));
        ContentPanel.Children.Add(SettingsPageSupport.HeroBanner(SettingsTab.Approval, "\uE9D9"));

        ContentPanel.Children.Add(SettingsPageSupport.SectionTitle("模型方案"));

        var currentTier = "mizarllm";
        var tierCombo = new ComboBox
        {
            Width = 220,
            ItemsSource = new[] { "Mizarllm（本地推荐）", "Mizarllm Lite（轻量本地）", "云端模型（自定义接口）" },
            SelectedIndex = 0
        };
        ContentPanel.Children.Add(SettingsPageSupport.Card(
            "审批与叙事模型",
            "决定本地运行时或外部 OpenAI 兼容模型负责摘要与判定",
            "\uE99A",
            tierCombo));

        var cloudExpander = new SettingsExpander
        {
            Header = "云端模型配置",
            Description = "仅在选用云端模型时生效；API key 不会从内核回显",
            HeaderIcon = SettingsPageSupport.Icon("\uE753"),
            IsExpanded = false
        };
        var endpoint = new TextBox { PlaceholderText = "https://api.example.com/v1", Width = 280 };
        var model = new TextBox { PlaceholderText = "model-id", Width = 280 };
        var key = new PasswordBox { PlaceholderText = "留空保留已保存密钥", Width = 280 };
        var keyCard = new SettingsCard
        {
            Header = "API key",
            Description = "尚未配置 API key",
            Content = key
        };
        var cloudSave = SettingsPageSupport.AccentButton("保存云端模型");
        var clearKey = new Button { Content = "清除密钥" };

        cloudExpander.Items.Add(new SettingsCard
        {
            Header = "Cloud endpoint",
            Description = "兼容 OpenAI Chat Completions 的接口根地址",
            Content = endpoint
        });
        cloudExpander.Items.Add(new SettingsCard
        {
            Header = "Cloud model",
            Description = "接口请求中使用的模型 ID",
            Content = model
        });
        cloudExpander.Items.Add(keyCard);
        cloudExpander.Items.Add(new SettingsCard
        {
            Header = "保存或重置密钥",
            Description = "留空提交时将保留现有密钥",
            Content = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8, Children = { cloudSave, clearKey } }
        });
        ContentPanel.Children.Add(cloudExpander);

        var localExpander = new SettingsExpander
        {
            Header = "本地模型管理",
            Description = "检查可用版本、下载或回滚本机 Mizarllm 运行时",
            HeaderIcon = SettingsPageSupport.Icon("\uE7F8"),
            IsExpanded = true
        };
        var runtimeStatus = new TextBlock { Text = "读取中…", VerticalAlignment = VerticalAlignment.Center };
        var version = new TextBox { PlaceholderText = "版本号（可选）", Width = 140 };
        var checkBtn = SettingsPageSupport.CommandButton(this, client, "检查更新", new { op = "model_check" });
        var downloadBtn = SettingsPageSupport.AccentButton("下载");
        var cancelBtn = SettingsPageSupport.CommandButton(this, client, "取消下载", new { op = "model_cancel" });
        var rollbackBtn = SettingsPageSupport.CommandButton(this, client, "回滚", new { op = "model_rollback" });

        localExpander.Items.Add(new SettingsCard
        {
            Header = "本地运行时状态",
            Description = "llama.cpp 本地侧车进程状态",
            Content = runtimeStatus
        });
        localExpander.Items.Add(new SettingsCard
        {
            Header = "版本操作",
            Description = "检查、下载或回退到上一个可用模型版本",
            Content = new StackPanel
            {
                Orientation = Orientation.Horizontal,
                Spacing = 8,
                Children = { version, checkBtn, downloadBtn, cancelBtn, rollbackBtn }
            }
        });
        ContentPanel.Children.Add(localExpander);

        downloadBtn.Click += async (_, _) => await SettingsPageSupport.SendAsync(this, client, new
        {
            op = "model_download",
            version = version.Text.Trim()
        });

        tierCombo.SelectionChanged += async (_, _) =>
        {
            var nextTier = tierCombo.SelectedIndex switch { 1 => "mizarllm_lite", 2 => "cloud", _ => "mizarllm" };
            cloudExpander.IsExpanded = nextTier == "cloud";
            if (string.Equals(nextTier, currentTier, StringComparison.OrdinalIgnoreCase)) return;
            currentTier = nextTier;
            await SettingsPageSupport.SendAsync(this, client, new { op = "set_narrator_prefs", tier = nextTier });
        };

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
                currentTier = "cloud";
                tierCombo.SelectedIndex = 2;
                if (!string.IsNullOrEmpty(key.Password))
                {
                    key.Password = "";
                    keyCard.Description = "已保存新的 API key（留空将保持不变）";
                }
            }
        };

        clearKey.Click += async (_, _) =>
        {
            if (await SettingsPageSupport.ConfirmAsync(this, "清除 API key", "确定要清除已保存的云端模型密钥吗？")
                == ContentDialogResult.Primary
                && await SettingsPageSupport.SendCommandAsync(this, client, new Dictionary<string, object?>
                {
                    ["op"] = "set_narrator_prefs",
                    ["tier"] = currentTier,
                    ["cloud_api_key"] = ""
                }))
            {
                keyCard.Description = "尚未配置 API key";
            }
        };

        try
        {
            var state = await client.GetStateAsync();
            currentTier = state.Narrator.Tier;
            tierCombo.SelectedIndex = currentTier switch
            {
                "mizarllm_lite" => 1,
                "cloud" => 2,
                _ => 0
            };
            cloudExpander.IsExpanded = currentTier == "cloud";
            endpoint.Text = state.Narrator.CloudEndpoint;
            model.Text = state.Narrator.CloudModel;
            keyCard.Description = state.Narrator.CloudApiKeySet
                ? "已配置 API key（留空将保持不变）"
                : "尚未配置 API key";
            var rtState = state.Model.Runtime.ValueKind == JsonValueKind.Object
                && state.Model.Runtime.TryGetProperty("state", out var stateEl)
                ? stateEl.GetString() ?? "未知"
                : "就绪";
            runtimeStatus.Text = rtState == "running" ? "运行中" : rtState;
        }
        catch (HttpRequestException error)
        {
            ContentPanel.Children.Insert(2, new InfoBar { IsOpen = true, Severity = InfoBarSeverity.Error, Message = error.Message });
        }
        catch (JsonException error)
        {
            ContentPanel.Children.Insert(2, new InfoBar { IsOpen = true, Severity = InfoBarSeverity.Error, Message = error.Message });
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
        ContentPanel.Children.Add(SettingsPageSupport.PageTitle(SettingsTab.Appearance));
        ContentPanel.Children.Add(SettingsPageSupport.HeroBanner(SettingsTab.Appearance, "\uE790"));

        ContentPanel.Children.Add(SettingsPageSupport.SectionTitle("个性化"));

        // Use the live window state first so Named Pipe `appearance:` updates are never overwritten by stale preferences.
        var currentTheme = context.CurrentTheme();
        var currentAccent = context.CurrentAccent();

        var themeCombo = new ComboBox
        {
            Width = 180,
            ItemsSource = new[] { "跟随系统", "浅色", "深色" },
            SelectedIndex = currentTheme switch { "light" => 1, "dark" or "oled" => 2, _ => 0 }
        };

        var previewBorders = new Dictionary<string, Border>(StringComparer.OrdinalIgnoreCase);
        var swatchButtons = new Dictionary<string, Border>(StringComparer.OrdinalIgnoreCase);

        void RefreshSelectionVisuals()
        {
            var accentBrush = SettingsPageSupport.CurrentAccentBrush();
            var subtleBorder = new SolidColorBrush(Color.FromArgb(40, 128, 128, 140));
            foreach (var (key, border) in previewBorders)
            {
                var selected = string.Equals(key, currentTheme, StringComparison.OrdinalIgnoreCase)
                    || (key == "dark" && currentTheme == "oled");
                border.BorderBrush = selected ? accentBrush : subtleBorder;
                border.BorderThickness = new Thickness(selected ? 2 : 1);
            }
            foreach (var (key, border) in swatchButtons)
            {
                var selected = string.Equals(key, currentAccent, StringComparison.OrdinalIgnoreCase);
                border.BorderBrush = selected ? accentBrush : subtleBorder;
                border.BorderThickness = new Thickness(selected ? 2 : 1);
            }
        }

        async Task ApplyThemeSelectionAsync(string theme, bool notifyKernel)
        {
            if (string.Equals(theme, currentTheme, StringComparison.OrdinalIgnoreCase))
            {
                RefreshSelectionVisuals();
                return;
            }
            currentTheme = theme;
            themeCombo.SelectedIndex = theme switch { "light" => 1, "dark" or "oled" => 2, _ => 0 };
            context.ApplyAppearance(currentTheme, currentAccent);
            RefreshSelectionVisuals();
            if (notifyKernel)
            {
                await SettingsPageSupport.SendAsync(this, client, new { op = "set_theme", theme });
            }
        }

        themeCombo.SelectionChanged += async (_, _) =>
        {
            var selected = themeCombo.SelectedIndex switch { 1 => "light", 2 => "dark", _ => "system" };
            await ApplyThemeSelectionAsync(selected, notifyKernel: true);
        };

        ContentPanel.Children.Add(SettingsPageSupport.Card(
            "选择模式",
            "在浅色、深色或跟随 Windows 系统主题之间切换",
            "\uE793",
            themeCombo));

        var previewsPanel = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 12 };
        foreach (var (name, key) in new[] { ("跟随系统", "system"), ("浅色", "light"), ("深色", "dark") })
        {
            var thumb = SettingsPageSupport.BuildThemeThumbnail(key);
            var caption = new TextBlock
            {
                Text = name,
                FontSize = 12,
                HorizontalAlignment = HorizontalAlignment.Center,
                Margin = new Thickness(0, 6, 0, 0)
            };
            var cardBorder = new Border
            {
                CornerRadius = new CornerRadius(8),
                Padding = new Thickness(6),
                BorderThickness = new Thickness(1),
                Child = new StackPanel { Children = { thumb, caption } }
            };
            previewBorders[key] = cardBorder;

            var btn = new Button
            {
                Padding = new Thickness(0),
                Background = new SolidColorBrush(Colors.Transparent),
                BorderThickness = new Thickness(0),
                CornerRadius = new CornerRadius(8),
                Content = cardBorder
            };
            btn.Click += async (_, _) => await ApplyThemeSelectionAsync(key, notifyKernel: true);
            previewsPanel.Children.Add(btn);
        }
        ContentPanel.Children.Add(SettingsPageSupport.Card(
            "主题预览",
            "点击缩略图即时预览并应用",
            "\uE7F4",
            previewsPanel));

        var swatchesPanel = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8 };
        foreach (var accent in Enum.GetValues<AccentName>())
        {
            var key = accent.ToString().ToLowerInvariant();
            var palette = AccentPalette.For(accent);
            var chipBorder = new Border
            {
                CornerRadius = new CornerRadius(6),
                Padding = new Thickness(10, 6, 12, 6),
                BorderThickness = new Thickness(1),
                Child = new StackPanel
                {
                    Orientation = Orientation.Horizontal,
                    Spacing = 7,
                    Children =
                    {
                        new Ellipse { Width = 13, Height = 13, Fill = SettingsPageSupport.BrushFromHex(palette.Light) },
                        new TextBlock { Text = AccentPalette.DisplayName(accent), FontSize = 13, VerticalAlignment = VerticalAlignment.Center }
                    }
                }
            };
            swatchButtons[key] = chipBorder;

            var btn = new Button
            {
                Padding = new Thickness(0),
                Background = new SolidColorBrush(Colors.Transparent),
                BorderThickness = new Thickness(0),
                CornerRadius = new CornerRadius(6),
                Content = chipBorder
            };
            btn.Click += async (_, _) =>
            {
                currentAccent = key;
                context.ApplyAppearance(currentTheme, currentAccent);
                RefreshSelectionVisuals();
                await SettingsPageSupport.SendAsync(this, client, new { op = "set_accent", accent = currentAccent });
            };
            swatchesPanel.Children.Add(btn);
        }
        ContentPanel.Children.Add(SettingsPageSupport.Card(
            "强调色",
            "同步应用到原生设置窗与桌面主窗口",
            "\uE790",
            swatchesPanel));

        RefreshSelectionVisuals();

        // Sync initial preferences only if the host hasn't explicitly pushed a newer appearance over pipe.
        try
        {
            var prefs = await client.GetPreferencesAsync();
            if (string.Equals(currentTheme, "system", StringComparison.OrdinalIgnoreCase)
                && !string.IsNullOrWhiteSpace(prefs.Theme))
            {
                currentTheme = prefs.Theme;
                currentAccent = prefs.Accent;
                themeCombo.SelectedIndex = currentTheme switch { "light" => 1, "dark" or "oled" => 2, _ => 0 };
                context.ApplyAppearance(currentTheme, currentAccent);
                RefreshSelectionVisuals();
            }
        }
        catch (HttpRequestException) { }
        catch (JsonException) { }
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
        ContentPanel.Children.Add(SettingsPageSupport.PageTitle(SettingsTab.Startup));
        ContentPanel.Children.Add(SettingsPageSupport.HeroBanner(SettingsTab.Startup, "\uE7E8"));

        ContentPanel.Children.Add(SettingsPageSupport.SectionTitle("行为与托盘"));
        try
        {
            var settings = await client.GetShellSettingsAsync();
            if (!settings.Available)
            {
                ContentPanel.Children.Add(new InfoBar
                {
                    IsOpen = true,
                    Severity = InfoBarSeverity.Informational,
                    Message = "这些开关仅在桌面 shell 模式中生效。",
                    Margin = new Thickness(0, 0, 0, 8)
                });
            }
            AddToggle(client, "开机静默启动", "登录 Windows 后在后台自动启动内核与托盘", "\uE7E8", settings.LaunchAtLogin, settings.Available, value => new ShellSettingsPatchDto { LaunchAtLogin = value });
            AddToggle(client, "在任务栏显示图标", "关闭时仅保留系统托盘图标", "\uE737", settings.ShowDockIcon, settings.Available, value => new ShellSettingsPatchDto { ShowDockIcon = value });
            AddToggle(client, "点击托盘只打开快捷菜单", "开启后左键托盘图标不会直接拉起主窗口", "\uE712", settings.TrayMenuOnly, settings.Available, value => new ShellSettingsPatchDto { TrayMenuOnly = value });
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
        string description,
        string glyph,
        bool initial,
        bool available,
        Func<bool, ShellSettingsPatchDto> patch)
    {
        var toggle = new ToggleSwitch { IsOn = initial, IsEnabled = available, OnContent = "开", OffContent = "关" };
        toggle.Toggled += async (_, _) => await SettingsPageSupport.RunAsync(
            this, () => client.PatchShellSettingsAsync(patch(toggle.IsOn)));
        ContentPanel.Children.Add(SettingsPageSupport.Card(title, description, glyph, toggle));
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
        ContentPanel.Children.Add(SettingsPageSupport.PageTitle(SettingsTab.Privacy));
        ContentPanel.Children.Add(SettingsPageSupport.HeroBanner(SettingsTab.Privacy, "\uE72E"));

        StateSnapshot state;
        try
        {
            state = await client.GetStateAsync();
        }
        catch (HttpRequestException error)
        {
            ContentPanel.Children.Add(new InfoBar { IsOpen = true, Severity = InfoBarSeverity.Error, Message = $"无法读取隐私设置：{error.Message}" });
            return;
        }
        catch (JsonException error)
        {
            ContentPanel.Children.Add(new InfoBar { IsOpen = true, Severity = InfoBarSeverity.Error, Message = $"内核响应无效：{error.Message}" });
            return;
        }

        ContentPanel.Children.Add(SettingsPageSupport.SectionTitle("数据共享"));

        var share = new ToggleSwitch { IsOn = state.Dataset.Enabled, OnContent = "开", OffContent = "关" };
        share.Toggled += async (_, _) => await SettingsPageSupport.SendAsync(this, client, new
        {
            op = "dataset_share",
            enabled = share.IsOn
        });
        ContentPanel.Children.Add(SettingsPageSupport.Card(
            "匿名共享会话数据",
            "仅共享脱敏后的交互结构，绝不包含账户信息、密钥或明文凭据",
            "\uE72E",
            share));

        var excludeExpander = new SettingsExpander
        {
            Header = "永不共享的项目",
            Description = "列表中的项目目录仅留在本机，永远不会进入共享管道",
            HeaderIcon = SettingsPageSupport.Icon("\uE8F1"),
            IsExpanded = true
        };

        var input = new TextBox { PlaceholderText = "输入项目目录名", Width = 220 };
        var addBtn = SettingsPageSupport.AccentButton("添加");
        var addRow = new SettingsCard
        {
            Header = "添加排除项目",
            Description = "支持按工作区目录名精确排除",
            Content = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8, Children = { input, addBtn } }
        };
        excludeExpander.Items.Add(addRow);

        void AppendProjectRow(string project)
        {
            var removeBtn = new Button { Content = "移除" };
            var projectRow = new SettingsCard
            {
                Header = project,
                Description = "已排除，不会参与匿名共享",
                HeaderIcon = SettingsPageSupport.Icon("\uE8B7"),
                Content = removeBtn
            };
            removeBtn.Click += async (_, _) =>
            {
                var updated = state.Dataset.ExcludedProjects.Where(item => item != project).ToArray();
                if (!await SettingsPageSupport.SendCommandAsync(
                    this, client, new { op = "dataset_exclude", projects = updated }))
                {
                    return;
                }
                state = state with { Dataset = state.Dataset with { ExcludedProjects = updated.ToList() } };
                excludeExpander.Items.Remove(projectRow);
            };
            excludeExpander.Items.Add(projectRow);
        }

        foreach (var project in state.Dataset.ExcludedProjects)
        {
            AppendProjectRow(project);
        }

        addBtn.Click += async (_, _) =>
        {
            var project = input.Text.Trim();
            if (string.IsNullOrEmpty(project)) return;
            if (state.Dataset.ExcludedProjects.Contains(project, StringComparer.Ordinal))
            {
                input.Text = "";
                return;
            }
            var updated = state.Dataset.ExcludedProjects.Append(project).ToArray();
            if (!await SettingsPageSupport.SendCommandAsync(
                this, client, new { op = "dataset_exclude", projects = updated }))
            {
                return;
            }
            state = state with { Dataset = state.Dataset with { ExcludedProjects = updated.ToList() } };
            AppendProjectRow(project);
            input.Text = "";
        };

        ContentPanel.Children.Add(excludeExpander);

        var privacyPolicyBtn = SettingsPageSupport.CommandButton(this, client, "打开网页", new
        {
            op = "open_external",
            url = "https://dsh-mizar.shirazu-nagisa.com/privacy"
        });
        ContentPanel.Children.Add(SettingsPageSupport.Card(
            "隐私政策",
            "查看完整的数据采集边界与匿名化处理说明",
            "\uE8A7",
            privacyPolicyBtn));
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
        ContentPanel.Children.Add(SettingsPageSupport.PageTitle(SettingsTab.About));

        var versionText = new TextBlock { Text = "正在读取版本…", FontSize = 13, Opacity = 0.78 };
        var updateSummary = new TextBlock { Text = "检查是否有可用更新", FontSize = 12, Opacity = 0.68 };
        var brandBanner = new Border
        {
            CornerRadius = new CornerRadius(8),
            Padding = new Thickness(24, 20, 24, 20),
            Margin = new Thickness(0, 0, 0, 16),
            Background = SettingsPageSupport.CardSurfaceBrush(),
            BorderBrush = SettingsPageSupport.CardBorderBrush(),
            BorderThickness = new Thickness(1),
            Child = new Grid
            {
                ColumnDefinitions =
                {
                    new ColumnDefinition { Width = GridLength.Auto },
                    new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) }
                },
                ColumnSpacing = 20,
                Children =
                {
                    SettingsDemos.CreateAboutRingMarkDemo(),
                    SettingsPageSupport.SetCol(new StackPanel
                    {
                        VerticalAlignment = VerticalAlignment.Center,
                        Spacing = 4,
                        Children =
                        {
                            new TextBlock { Text = "AGI Mizar", FontSize = 22, FontWeight = FontWeights.Bold },
                            versionText,
                            updateSummary
                        }
                    }, 1)
                }
            }
        };
        ContentPanel.Children.Add(brandBanner);

        ContentPanel.Children.Add(SettingsPageSupport.SectionTitle("更新与诊断"));

        var installButton = SettingsPageSupport.ActionButton(this, "安装并重启", async () =>
            await client.InstallUpdateAsync());
        installButton.IsEnabled = false;

        var checkButton = SettingsPageSupport.AccentButton("检查更新");
        checkButton.Click += async (_, _) => await SettingsPageSupport.RunAsync(this, async () =>
        {
            var info = await client.CheckUpdateAsync();
            installButton.IsEnabled = info.Available && info.Installable;
            updateSummary.Text = info.Available
                ? $"发现新版本 {info.Latest}"
                : "当前已是最新版本";
            await SettingsPageSupport.InfoAsync(this, "软件更新", updateSummary.Text);
        });

        ContentPanel.Children.Add(SettingsPageSupport.Card(
            "软件更新",
            "检查并安装 AGI Mizar Windows 桌面端更新",
            "\uE895",
            new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8, Children = { checkButton, installButton } }));

        var hydrating = true;
        var developerMode = new ToggleSwitch { OnContent = "开", OffContent = "关" };
        developerMode.Toggled += async (_, _) =>
        {
            if (hydrating) return;
            await SettingsPageSupport.SendAsync(this, client, new
            {
                op = "set_developer_mode",
                enabled = developerMode.IsOn
            });
        };
        ContentPanel.Children.Add(SettingsPageSupport.Card(
            "开发者模式",
            "启用实验性中继覆盖与开发诊断选项",
            "\uE943",
            developerMode));

        ContentPanel.Children.Add(SettingsPageSupport.SectionTitle("相关链接"));
        ContentPanel.Children.Add(SettingsPageSupport.Card(
            "GitHub 仓库",
            "https://github.com/DSH-Mizar-Dev/AGI-Mizar",
            "\uE774",
            SettingsPageSupport.CommandButton(this, client, "打开", new { op = "open_external", url = "https://github.com/DSH-Mizar-Dev/AGI-Mizar" })));
        ContentPanel.Children.Add(SettingsPageSupport.Card(
            "文档站",
            "https://dsh-mizar.shirazu-nagisa.com",
            "\uE8F1",
            SettingsPageSupport.CommandButton(this, client, "打开", new { op = "open_external", url = "https://dsh-mizar.shirazu-nagisa.com" })));
        ContentPanel.Children.Add(SettingsPageSupport.Card(
            "发布页",
            "https://github.com/DSH-Mizar-Dev/AGI-Mizar/releases",
            "\uE896",
            SettingsPageSupport.CommandButton(this, client, "打开", new { op = "open_external", url = "https://github.com/DSH-Mizar-Dev/AGI-Mizar/releases" })));

        try
        {
            var state = await client.GetStateAsync();
            versionText.Text = $"版本 {state.Version} · Windows 原生设置 (WinUI 3)";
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

    public static T SetCol<T>(T element, int column) where T : FrameworkElement
    {
        Grid.SetColumn(element, column);
        return element;
    }

    public static FontIcon Icon(string glyph, double size = 18) => new()
    {
        Glyph = glyph,
        FontFamily = new FontFamily("Segoe Fluent Icons"),
        FontSize = size
    };

    public static TextBlock PageTitle(SettingsTab tab) => new()
    {
        Text = tab.Title(),
        FontSize = 28,
        FontWeight = FontWeights.SemiBold,
        Margin = new Thickness(0, 0, 0, 14)
    };

    public static TextBlock SectionTitle(string title) => new()
    {
        Text = title,
        FontSize = 14,
        FontWeight = FontWeights.SemiBold,
        Margin = new Thickness(0, 18, 0, 6)
    };

    public static SolidColorBrush CurrentAccentBrush()
    {
        if (Application.Current?.Resources.TryGetValue("MizarAccentBrush", out var res) == true
            && res is SolidColorBrush brush)
        {
            return brush;
        }
        return BrushFromHex("#0A78AE");
    }

    public static Brush CardSurfaceBrush() =>
        new SolidColorBrush(Color.FromArgb(14, 128, 128, 140));

    public static Brush CardBorderBrush() =>
        new SolidColorBrush(Color.FromArgb(30, 128, 128, 140));

    public static Border HeroBanner(SettingsTab tab, string glyph) => new()
    {
        CornerRadius = new CornerRadius(8),
        Padding = new Thickness(20, 14, 16, 14),
        Margin = new Thickness(0, 0, 0, 8),
        Background = CardSurfaceBrush(),
        BorderBrush = CardBorderBrush(),
        BorderThickness = new Thickness(1),
        Child = new Grid
        {
            ColumnDefinitions =
            {
                new ColumnDefinition { Width = GridLength.Auto },
                new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) },
                new ColumnDefinition { Width = GridLength.Auto }
            },
            ColumnSpacing = 16,
            Children =
            {
                new Border
                {
                    Width = 40,
                    Height = 40,
                    CornerRadius = new CornerRadius(8),
                    VerticalAlignment = VerticalAlignment.Center,
                    Background = new SolidColorBrush(Color.FromArgb(26, 10, 120, 174)),
                    Child = Icon(glyph, 18)
                },
                SetCol(new StackPanel
                {
                    VerticalAlignment = VerticalAlignment.Center,
                    Spacing = 4,
                    Children =
                    {
                        new TextBlock { Text = tab.Title(), FontSize = 15, FontWeight = FontWeights.SemiBold },
                        new TextBlock { Text = tab.Subtitle(), FontSize = 12, Opacity = 0.72, TextWrapping = TextWrapping.Wrap }
                    }
                }, 1),
                SetCol(SettingsDemos.Create(tab), 2)
            }
        }
    };

    public static Border PillBadge(UIElement child) => new()
    {
        CornerRadius = new CornerRadius(12),
        Padding = new Thickness(12, 4, 12, 4),
        VerticalAlignment = VerticalAlignment.Center,
        Background = new SolidColorBrush(Color.FromArgb(28, 10, 120, 174)),
        Child = child
    };

    public static Border StatusPill(string text, Color dotColor) => new()
    {
        CornerRadius = new CornerRadius(12),
        Padding = new Thickness(10, 4, 10, 4),
        VerticalAlignment = VerticalAlignment.Center,
        Background = new SolidColorBrush(Color.FromArgb(24, dotColor.R, dotColor.G, dotColor.B)),
        Child = new StackPanel
        {
            Orientation = Orientation.Horizontal,
            Spacing = 6,
            Children =
            {
                new Ellipse { Width = 7, Height = 7, Fill = new SolidColorBrush(dotColor), VerticalAlignment = VerticalAlignment.Center },
                new TextBlock { Text = text, FontSize = 12, VerticalAlignment = VerticalAlignment.Center }
            }
        }
    };

    public static FrameworkElement BuildThemeThumbnail(string mode)
    {
        var canvas = new Canvas { Width = 96, Height = 58 };
        var isDark = mode == "dark";
        var isSystem = mode == "system";
        var bg = new Border
        {
            Width = 96,
            Height = 58,
            CornerRadius = new CornerRadius(5),
            Background = new SolidColorBrush(isDark ? Color.FromArgb(255, 28, 28, 32) : Color.FromArgb(255, 246, 247, 250)),
            BorderBrush = new SolidColorBrush(Color.FromArgb(35, 128, 128, 140)),
            BorderThickness = new Thickness(1)
        };
        canvas.Children.Add(bg);

        if (isSystem)
        {
            var rightHalf = new Border
            {
                Width = 48,
                Height = 58,
                CornerRadius = new CornerRadius(0, 5, 5, 0),
                Background = new SolidColorBrush(Color.FromArgb(255, 28, 28, 32))
            };
            Canvas.SetLeft(rightHalf, 48);
            canvas.Children.Add(rightHalf);
        }

        var miniWin = new Border
        {
            Width = 62,
            Height = 36,
            CornerRadius = new CornerRadius(4),
            Background = new SolidColorBrush(isDark ? Color.FromArgb(255, 44, 44, 48) : Colors.White),
            BorderBrush = new SolidColorBrush(Color.FromArgb(45, 128, 128, 140)),
            BorderThickness = new Thickness(1)
        };
        Canvas.SetLeft(miniWin, 17);
        Canvas.SetTop(miniWin, 11);
        canvas.Children.Add(miniWin);

        var accentBar = new Rectangle
        {
            Width = 22,
            Height = 6,
            RadiusX = 3,
            RadiusY = 3,
            Fill = CurrentAccentBrush()
        };
        Canvas.SetLeft(accentBar, 24);
        Canvas.SetTop(accentBar, 20);
        canvas.Children.Add(accentBar);

        var neutralBar = new Rectangle
        {
            Width = 38,
            Height = 4,
            RadiusX = 2,
            RadiusY = 2,
            Fill = new SolidColorBrush(Color.FromArgb(95, 128, 128, 140))
        };
        Canvas.SetLeft(neutralBar, 24);
        Canvas.SetTop(neutralBar, 32);
        canvas.Children.Add(neutralBar);

        return canvas;
    }

    public static Button AccentButton(string text)
    {
        var button = new Button { Content = text };
        if (Application.Current?.Resources.TryGetValue("AccentButtonStyle", out var style) == true
            && style is Style accentStyle)
        {
            button.Style = accentStyle;
        }
        return button;
    }

    public static SolidColorBrush BrushFromHex(string hex) => new(
        ColorHelper.FromArgb(
            255,
            Convert.ToByte(hex[1..3], 16),
            Convert.ToByte(hex[3..5], 16),
            Convert.ToByte(hex[5..7], 16)));

    public static SettingsCard Card(string title, string description, string glyph, UIElement content) => new()
    {
        Header = title,
        Description = description,
        HeaderIcon = Icon(glyph),
        Content = content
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
