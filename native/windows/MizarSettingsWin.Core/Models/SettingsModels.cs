using System.Text.Json;
using System.Text.Json.Serialization;

namespace MizarSettingsWin.Core.Models;

public sealed record StateSnapshot
{
    public string Version { get; init; } = "";
    public string Platform { get; init; } = "";
    public string Theme { get; init; } = "system";
    public List<DeviceStatus> Devices { get; init; } = [];
    public ModelState Model { get; init; } = new();
    public DatasetState Dataset { get; init; } = new();
    public ServerView Server { get; init; } = new();
    public NarratorPrefs Narrator { get; init; } = new();
    public JsonElement Engines { get; init; } = JsonSerializer.SerializeToElement(Array.Empty<object>());
    public JsonElement Sessions { get; init; } = JsonSerializer.SerializeToElement(Array.Empty<object>());
    public JsonElement Interactions { get; init; } = JsonSerializer.SerializeToElement(Array.Empty<object>());
    public JsonElement Onboarding { get; init; } = JsonSerializer.SerializeToElement(new { done = false });
    public JsonElement DshPlugin { get; init; } = JsonSerializer.SerializeToElement<object?>(null);
    public JsonElement Tools { get; init; } = JsonSerializer.SerializeToElement(Array.Empty<object>());
}

public sealed record PreferencesDto(string Theme, string Accent);

public sealed record ShellSettingsDto
{
    [JsonPropertyName("launch_at_login")]
    public bool LaunchAtLogin { get; init; }

    [JsonPropertyName("show_dock_icon")]
    public bool ShowDockIcon { get; init; }

    [JsonPropertyName("tray_menu_only")]
    public bool TrayMenuOnly { get; init; }

    public bool Available { get; init; }
}

public sealed record ShellSettingsPatchDto
{
    [JsonPropertyName("launch_at_login")]
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
    public bool? LaunchAtLogin { get; init; }

    [JsonPropertyName("show_dock_icon")]
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
    public bool? ShowDockIcon { get; init; }

    [JsonPropertyName("tray_menu_only")]
    [JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)]
    public bool? TrayMenuOnly { get; init; }
}

public sealed record UpdateInfoDto
{
    public string Current { get; init; } = "";
    public string? Latest { get; init; }
    public bool Available { get; init; }
    public bool Installable { get; init; }
    public string? ReleaseUrl { get; init; }
    public string? ErrorCode { get; init; }
    public string? Error { get; init; }
    public bool Supported { get; init; }
}

public sealed record AccountUser
{
    public string Id { get; init; } = "";
    public string Username { get; init; } = "";
    public string? Email { get; init; }
    public string Plan { get; init; } = "";
    public long? PaidUntil { get; init; }
    public List<AccountDevice> Devices { get; init; } = [];
}

public sealed record AccountResponse
{
    public AccountUser? User { get; init; }
}

public sealed record AccountDevice
{
    public string Id { get; init; } = "";
    public string Name { get; init; } = "";
    public string Model { get; init; } = "";
    public string Platform { get; init; } = "";
    public long LoginAt { get; init; }
    public long LastSeenAt { get; init; }
    public bool Current { get; init; }
}

public sealed record AccountDesktop
{
    public string DeviceId { get; init; } = "";
    public string Name { get; init; } = "";
    public string Model { get; init; } = "";
    public string Platform { get; init; } = "";
    public bool Online { get; init; }
    public string? Room { get; init; }
}

public sealed record DeviceStatus
{
    public string Id { get; init; } = "";
    public string Name { get; init; } = "";
    public string? Model { get; init; }
    public bool Online { get; init; }
    public bool LiveActivity { get; init; }
    public long LastSeenMs { get; init; }
}

public sealed record ServerView
{
    public string Mode { get; init; } = "official";
    public string Origin { get; init; } = "";
    public bool HasPin { get; init; }
    public bool? PinRequired { get; init; }
}

public sealed record ServerProbeResult
{
    public bool Ok { get; init; }
    public string? RelayVersion { get; init; }
    public uint? Protocol { get; init; }
    public bool PinRequired { get; init; }
    public bool? PinOk { get; init; }
    public string? Error { get; init; }
    public string? Message { get; init; }
}

public sealed record NarratorPrefs
{
    public string Tier { get; init; } = "mizarllm";
    public string CloudEndpoint { get; init; } = "";
    public string CloudModel { get; init; } = "";
    public bool CloudApiKeySet { get; init; }
}

public sealed record ModelState
{
    public JsonElement Installed { get; init; } = JsonSerializer.SerializeToElement(Array.Empty<object>());
    public JsonElement Active { get; init; } = JsonSerializer.SerializeToElement<object?>(null);
    public JsonElement Previous { get; init; } = JsonSerializer.SerializeToElement<object?>(null);
    public JsonElement Runtime { get; init; } = JsonSerializer.SerializeToElement(new { state = "stopped", port = (int?)null, detail = (string?)null });
    public JsonElement Download { get; init; } = JsonSerializer.SerializeToElement<object?>(null);
}

public sealed record DatasetState
{
    public bool Enabled { get; init; }
    public uint PolicyVersion { get; init; }
    public long? Since { get; init; }
    public List<string> ExcludedProjects { get; init; } = [];
}

public sealed record DeveloperModeResponse
{
    public bool Enabled { get; init; }
}

public sealed record RelayStatusResponse
{
    public bool Connected { get; init; }
    public string? State { get; init; }
}

public sealed record CommandResponse<T>
{
    public bool Ok { get; init; }
    public T? Value { get; init; }
    public ApiError? Error { get; init; }
}

public sealed record ApiError
{
    public string Code { get; init; } = "";
    public string Message { get; init; } = "";
}

public static class KernelJson
{
    public static JsonSerializerOptions Options { get; } = new(JsonSerializerDefaults.Web)
    {
        PropertyNameCaseInsensitive = true
    };
}
