namespace MizarSettingsWin.Core.Models;

public enum SettingsTab
{
    Account,
    Server,
    Devices,
    Approval,
    Appearance,
    Startup,
    Privacy,
    About
}

public static class SettingsTabExtensions
{
    public static string Title(this SettingsTab tab) => tab switch
    {
        SettingsTab.Account => "账户",
        SettingsTab.Server => "服务器",
        SettingsTab.Devices => "设备与连接",
        SettingsTab.Approval => "叙事与审批模型",
        SettingsTab.Appearance => "外观",
        SettingsTab.Startup => "启动与窗口",
        SettingsTab.Privacy => "数据与隐私",
        SettingsTab.About => "关于",
        _ => throw new ArgumentOutOfRangeException(nameof(tab))
    };

    public static string Subtitle(this SettingsTab tab) => tab switch
    {
        SettingsTab.Account => "管理你的 AGI Mizar 账户与订阅状态",
        SettingsTab.Server => "官方服务或自建中继，连接状态实时可见",
        SettingsTab.Devices => "在线设备沿着安全连接汇入本机",
        SettingsTab.Approval => "长过程汇总成手机上清楚的一句话",
        SettingsTab.Appearance => "主题与强调色会同步到所有窗口",
        SettingsTab.Startup => "启动方式、托盘与关闭行为各自独立",
        SettingsTab.Privacy => "敏感信息留在本机，可排除项目不进入共享",
        SettingsTab.About => "版本更新、开发者选项与项目链接",
        _ => throw new ArgumentOutOfRangeException(nameof(tab))
    };
}

public enum AccentName
{
    Mizar,
    Indigo,
    Emerald,
    Coral,
    Graphite
}

public readonly record struct AccentPalette(string Light, string Dark)
{
    public static AccentPalette For(AccentName accent) => accent switch
    {
        AccentName.Mizar => new("#0A78AE", "#38BDF8"),
        AccentName.Indigo => new("#5856D6", "#A5A3FF"),
        AccentName.Emerald => new("#0F8C6B", "#45D6A7"),
        AccentName.Coral => new("#DB594D", "#FF9587"),
        AccentName.Graphite => new("#5C6470", "#C5C9D0"),
        _ => throw new ArgumentOutOfRangeException(nameof(accent))
    };

    public static string DisplayName(AccentName accent) => accent switch
    {
        AccentName.Mizar => "Mizar 蓝",
        AccentName.Indigo => "靛蓝",
        AccentName.Emerald => "翡翠绿",
        AccentName.Coral => "珊瑚红",
        AccentName.Graphite => "石墨灰",
        _ => throw new ArgumentOutOfRangeException(nameof(accent))
    };
}

public static class SettingsSearch
{
    private static readonly IReadOnlyDictionary<SettingsTab, string[]> Aliases =
        new Dictionary<SettingsTab, string[]>
        {
            [SettingsTab.Account] = ["account", "账户", "登录", "sign in", "邮箱", "subscription", "订阅"],
            [SettingsTab.Server] = ["server", "服务器", "official", "官方", "self-hosted", "自建", "relay"],
            [SettingsTab.Devices] = ["devices", "设备", "desktop", "桌面端", "phone", "手机", "连接", "connection"],
            [SettingsTab.Approval] = ["approval", "叙事", "审批", "模型", "Mizarllm", "Lite", "cloud", "云端"],
            [SettingsTab.Appearance] = ["appearance", "外观", "theme", "主题", "accent", "浅色", "深色", "颜色"],
            [SettingsTab.Startup] = ["startup", "启动", "login", "开机", "Dock", "tray", "托盘"],
            [SettingsTab.Privacy] = ["privacy", "隐私", "data", "数据", "shared", "共享", "exclude", "排除"],
            [SettingsTab.About] = ["about", "关于", "version", "版本", "update", "更新", "developer", "开发者"]
        };

    public static bool Matches(SettingsTab tab, string? query)
    {
        var needle = query?.Trim();
        return string.IsNullOrEmpty(needle) ||
               Aliases[tab].Any(alias => alias.Contains(needle, StringComparison.OrdinalIgnoreCase));
    }
}

public sealed class SettingsHistory
{
    private readonly List<SettingsTab> _entries;
    private int _cursor;

    public SettingsHistory(SettingsTab initial = SettingsTab.Account)
    {
        _entries = [initial];
    }

    public SettingsTab Current => _entries[_cursor];
    public bool CanGoBack => _cursor > 0;
    public bool CanGoForward => _cursor + 1 < _entries.Count;

    public void Navigate(SettingsTab tab)
    {
        if (tab == Current)
        {
            return;
        }
        _entries.RemoveRange(_cursor + 1, _entries.Count - _cursor - 1);
        _entries.Add(tab);
        _cursor = _entries.Count - 1;
    }

    public SettingsTab? Back()
    {
        if (!CanGoBack)
        {
            return null;
        }
        return _entries[--_cursor];
    }

    public SettingsTab? Forward()
    {
        if (!CanGoForward)
        {
            return null;
        }
        return _entries[++_cursor];
    }
}

public readonly record struct RingPoint(double X, double Y);
public readonly record struct RingArc(RingPoint Start, RingPoint End, double Radius)
{
    public double StartAngleRadians(RingPoint center) =>
        Math.Atan2(Start.Y - center.Y, Start.X - center.X);

    public double SweepRadians(RingPoint center)
    {
        var start = StartAngleRadians(center);
        var end = Math.Atan2(End.Y - center.Y, End.X - center.X);
        var sweep = (end - start) % (Math.PI * 2);
        return sweep < 0 ? sweep + Math.PI * 2 : sweep;
    }

    public double SweepDegrees => SweepRadians(RingMark.Geometry.Center) * (180.0 / Math.PI);

    public RingPoint PointAt(RingPoint center, double fraction)
    {
        var angle = StartAngleRadians(center) + SweepRadians(center) * Math.Clamp(fraction, 0.0, 1.0);
        return new RingPoint(
            center.X + Radius * Math.Cos(angle),
            center.Y + Radius * Math.Sin(angle));
    }
}

public sealed record RingMark(
    RingPoint Center,
    double Radius,
    double StrokeWidth,
    IReadOnlyList<RingArc> Arcs,
    RingPoint Dot,
    double DotRadius)
{
    public static RingMark Geometry { get; } = new(
        new RingPoint(8, 8),
        6.16,
        1.376,
        [
            new RingArc(new RingPoint(8, 1.84), new RingPoint(12.2, 12.5), 6.16),
            new RingArc(new RingPoint(10.11, 13.79), new RingPoint(5.99, 13.82), 6.16),
            new RingArc(new RingPoint(3.96, 12.65), new RingPoint(2.11, 9.8), 6.16),
            new RingArc(new RingPoint(1.87, 7.36), new RingPoint(2.46, 5.3), 6.16)
        ],
        new RingPoint(4.04, 3.28),
        0.688);

    public static double[] StaggeredProgress(double elapsedSeconds, double durationSeconds)
    {
        var duration = Math.Max(durationSeconds, double.Epsilon);
        return Enumerable.Range(0, 4)
            .Select(index => Math.Clamp((elapsedSeconds - index * duration * 0.12) / duration, 0, 1))
            .ToArray();
    }
}
