using System.Text.Json;
using System.Text.Json.Nodes;
using MizarSettingsWin.Core.Models;
using MizarSettingsWin.Core.Services;
using Xunit;

namespace MizarSettingsWin.Core.Tests;

public sealed class SettingsCatalogTests
{
    [Theory]
    [InlineData(SettingsTab.Account, "sign in")]
    [InlineData(SettingsTab.Server, "自建")]
    [InlineData(SettingsTab.Devices, "phone")]
    [InlineData(SettingsTab.Approval, "Mizarllm")]
    [InlineData(SettingsTab.Appearance, "深色")]
    [InlineData(SettingsTab.Startup, "托盘")]
    [InlineData(SettingsTab.Privacy, "exclude")]
    [InlineData(SettingsTab.About, "开发者")]
    public void Search_matches_chinese_and_english_aliases(SettingsTab tab, string query) =>
        Assert.True(SettingsSearch.Matches(tab, query));

    [Fact]
    public void History_moves_both_directions_and_clears_forward_branch()
    {
        var history = new SettingsHistory(SettingsTab.Account);
        history.Navigate(SettingsTab.Server);
        history.Navigate(SettingsTab.Devices);
        Assert.Equal(SettingsTab.Server, history.Back());
        Assert.Equal(SettingsTab.Devices, history.Forward());
        Assert.Equal(SettingsTab.Server, history.Back());
        history.Navigate(SettingsTab.Privacy);
        Assert.False(history.CanGoForward);
        Assert.Equal(SettingsTab.Privacy, history.Current);
    }

    [Fact]
    public void Palette_contains_exact_light_and_dark_tokens()
    {
        Assert.Equal(new AccentPalette("#0A78AE", "#38BDF8"), AccentPalette.For(AccentName.Mizar));
        Assert.Equal(new AccentPalette("#5856D6", "#A5A3FF"), AccentPalette.For(AccentName.Indigo));
        Assert.Equal(new AccentPalette("#0F8C6B", "#45D6A7"), AccentPalette.For(AccentName.Emerald));
        Assert.Equal(new AccentPalette("#DB594D", "#FF9587"), AccentPalette.For(AccentName.Coral));
        Assert.Equal(new AccentPalette("#5C6470", "#C5C9D0"), AccentPalette.For(AccentName.Graphite));
    }

    [Fact]
    public void All_kernel_and_shell_contract_models_round_trip()
    {
        var dtoModels = new object[]
        {
            new StateSnapshot
            {
                Version = "0.3.2",
                Platform = "windows",
                Theme = "dark",
                Devices = [new DeviceStatus { Id = "phone", Name = "Phone", Online = true, LiveActivity = true }],
                Model = new ModelState(),
                Dataset = new DatasetState { Enabled = true, ExcludedProjects = ["private"] },
                Server = new ServerView { Mode = "selfHosted", Origin = "https://relay.example", HasPin = true },
                Narrator = new NarratorPrefs { Tier = "cloud", CloudApiKeySet = true }
            },
            new PreferencesDto("light", "indigo"),
            new ShellSettingsDto { LaunchAtLogin = true, TrayMenuOnly = true, Available = true },
            new ShellSettingsPatchDto { ShowDockIcon = false },
            new UpdateInfoDto { Current = "0.3.2", Latest = "0.3.2", Supported = true },
            new AccountUser
            {
                Id = "u1", Username = "mizar", Plan = "paid",
                Devices = [new AccountDevice { Id = "d1", Name = "PC", Platform = "windows", LastSeenAt = 42 }]
            },
            new AccountResponse { User = new AccountUser { Id = "u1", Username = "mizar" } },
            new AccountDevice { Id = "d1", Name = "PC", Platform = "windows" },
            new AccountDesktop { DeviceId = "d1", Name = "PC", Online = true },
            new DeviceStatus { Id = "d1", Name = "Phone", Online = true },
            new ServerView { Mode = "official" },
            new ServerProbeResult { Ok = true, Protocol = 1 },
            new NarratorPrefs { Tier = "mizarllm_lite" },
            new ModelState(),
            new DatasetState { Enabled = false },
            new DeveloperModeResponse { Enabled = true },
            new RelayStatusResponse { Connected = true, State = "connected" },
            new CommandResponse<AccountUser> { Ok = true, Value = new AccountUser { Id = "u1" } }
        };

        foreach (var model in dtoModels)
        {
            var json = JsonSerializer.Serialize(model, model.GetType(), KernelJson.Options);
            var roundTrip = JsonSerializer.Deserialize(json, model.GetType(), KernelJson.Options);
            Assert.NotNull(roundTrip);
            var roundTripJson = JsonSerializer.Serialize(roundTrip, model.GetType(), KernelJson.Options);
            Assert.True(
                JsonNode.DeepEquals(JsonNode.Parse(json), JsonNode.Parse(roundTripJson)),
                $"JSON round-trip mismatch for {model.GetType().Name}");
        }
    }

    [Fact]
    public void Pipe_commands_parse_and_format_without_accepting_unknown_tabs()
    {
        Assert.Equal(new PipeCommand.Focus("appearance"), SingleInstancePipe.Parse("focus:appearance"));
        Assert.Equal(
            new PipeCommand.Appearance("dark", "coral"),
            SingleInstancePipe.Parse("appearance:dark:coral"));
        Assert.Equal(new PipeCommand.Close(), SingleInstancePipe.Parse("close"));
        Assert.Equal("focus:server", SingleInstancePipe.Format(new PipeCommand.Focus("server")));
        Assert.Equal("agi-mizar-settings-10", SingleInstancePipe.NormalizeName(@"\\.\pipe\agi-mizar-settings-10"));
        Assert.Throws<FormatException>(() => SingleInstancePipe.Parse("focus:unknown"));
        Assert.Throws<FormatException>(() => SingleInstancePipe.Parse("appearance:dark:neon"));
        Assert.Throws<ArgumentException>(() => SingleInstancePipe.NormalizeName(@"\\.\pipe\bad\path"));
    }

    [Fact]
    public void Ringmark_has_four_arcs_and_staggered_trim_progress()
    {
        var mark = RingMark.Geometry;
        Assert.Equal(new RingPoint(8, 8), mark.Center);
        Assert.Equal(4, mark.Arcs.Count);
        Assert.Equal(new RingPoint(8, 1.84), mark.Arcs[0].Start);
        Assert.Equal(new RingPoint(12.2, 12.5), mark.Arcs[0].End);
        Assert.Equal(new RingPoint(4.04, 3.28), mark.Dot);
        Assert.Equal(1.376, mark.StrokeWidth);
        Assert.True(mark.Dot.X < mark.Center.X && mark.Dot.Y < mark.Center.Y);
        Assert.All(mark.Arcs, arc => Assert.InRange(arc.SweepDegrees, 15.0, 150.0));
        Assert.Equal(new[] { 0d, 0d, 0d, 0d }, RingMark.StaggeredProgress(0, 1));
        Assert.All(RingMark.StaggeredProgress(2, 1), value => Assert.Equal(1, value));
        Assert.Equal("叙事与审批模型", SettingsTab.Approval.Title());
        Assert.Equal("Mizar 蓝", AccentPalette.DisplayName(AccentName.Mizar));
    }
}
