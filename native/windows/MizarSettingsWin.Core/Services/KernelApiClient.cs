using System.Net.WebSockets;
using System.Text;
using System.Text.Json;
using MizarSettingsWin.Core.Models;

namespace MizarSettingsWin.Core.Services;

public sealed class KernelApiClient : IDisposable
{
    private readonly Uri _baseUri;
    private readonly string _token;
    private readonly HttpClient _http;

    public KernelApiClient(string baseUrl, string token, HttpMessageHandler? handler = null)
    {
        if (!Uri.TryCreate(baseUrl, UriKind.Absolute, out var uri)
            || uri.Scheme is not ("http" or "https")
            || !string.IsNullOrEmpty(uri.UserInfo))
        {
            throw new ArgumentException("Kernel URL must be an HTTP(S) origin without credentials.", nameof(baseUrl));
        }
        _baseUri = new Uri(uri.GetLeftPart(UriPartial.Authority) + "/", UriKind.Absolute);
        _token = token ?? throw new ArgumentNullException(nameof(token));
        _http = handler is null
            ? new HttpClient { Timeout = TimeSpan.FromSeconds(10) }
            : new HttpClient(handler) { Timeout = TimeSpan.FromSeconds(10) };
    }

    public Task<StateSnapshot> GetStateAsync(CancellationToken cancellationToken = default) =>
        GetAsync<StateSnapshot>("api/v1/state", cancellationToken);

    public Task<PreferencesDto> GetPreferencesAsync(CancellationToken cancellationToken = default) =>
        GetAsync<PreferencesDto>("api/v1/preferences", cancellationToken);

    public Task<ShellSettingsDto> GetShellSettingsAsync(CancellationToken cancellationToken = default) =>
        GetAsync<ShellSettingsDto>("api/v1/shell/settings", cancellationToken);

    public Task<ShellSettingsDto> PatchShellSettingsAsync(
        ShellSettingsPatchDto patch,
        CancellationToken cancellationToken = default) =>
        PostAsync<ShellSettingsDto>("api/v1/shell/settings", patch, cancellationToken);

    public Task<UpdateInfoDto> GetUpdateAsync(CancellationToken cancellationToken = default) =>
        GetAsync<UpdateInfoDto>("api/v1/shell/update", cancellationToken);

    public Task<UpdateInfoDto> CheckUpdateAsync(CancellationToken cancellationToken = default) =>
        PostAsync<UpdateInfoDto>("api/v1/shell/update/check", new { }, cancellationToken);

    public Task<JsonElement> InstallUpdateAsync(CancellationToken cancellationToken = default) =>
        PostAsync<JsonElement>("api/v1/shell/update/install", new { }, cancellationToken);

    public Task<CommandResponse<T>> CommandAsync<T>(object command, CancellationToken cancellationToken = default) =>
        PostAsync<CommandResponse<T>>("api/v1/command", command, cancellationToken);

    public async Task WatchEventsAsync(
        Func<JsonElement, Task> onEvent,
        CancellationToken cancellationToken)
    {
        while (!cancellationToken.IsCancellationRequested)
        {
            using var socket = new ClientWebSocket();
            try
            {
                await socket.ConnectAsync(BuildWebSocketUri(), cancellationToken).ConfigureAwait(false);
                var buffer = new byte[16 * 1024];
                while (socket.State == WebSocketState.Open && !cancellationToken.IsCancellationRequested)
                {
                    using var message = new MemoryStream();
                    WebSocketReceiveResult result;
                    do
                    {
                        result = await socket.ReceiveAsync(new ArraySegment<byte>(buffer), cancellationToken).ConfigureAwait(false);
                        if (result.MessageType == WebSocketMessageType.Close)
                        {
                            break;
                        }
                        message.Write(buffer, 0, result.Count);
                    }
                    while (!result.EndOfMessage);

                    if (result.MessageType == WebSocketMessageType.Close)
                    {
                        break;
                    }
                    using var document = JsonDocument.Parse(message.ToArray());
                    await onEvent(document.RootElement.Clone()).ConfigureAwait(false);
                }
            }
            catch (WebSocketException)
            {
                await PollUntilReconnectAsync(onEvent, cancellationToken).ConfigureAwait(false);
            }
            catch (HttpRequestException)
            {
                await PollUntilReconnectAsync(onEvent, cancellationToken).ConfigureAwait(false);
            }
            catch (JsonException error)
            {
                System.Diagnostics.Trace.TraceWarning($"Settings event was invalid: {error.Message}");
                await PollUntilReconnectAsync(onEvent, cancellationToken).ConfigureAwait(false);
            }
            catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
            {
                return;
            }
            if (!cancellationToken.IsCancellationRequested)
            {
                try
                {
                    await Task.Delay(TimeSpan.FromSeconds(2), cancellationToken).ConfigureAwait(false);
                }
                catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
                {
                    return;
                }
            }
        }
    }

    private Uri BuildWebSocketUri()
    {
        var builder = new UriBuilder(_baseUri)
        {
            Scheme = _baseUri.Scheme == "https" ? "wss" : "ws",
            Path = "api/v1/events",
            Query = "token=" + Uri.EscapeDataString(_token)
        };
        return builder.Uri;
    }

    private async Task PollUntilReconnectAsync(
        Func<JsonElement, Task> onEvent,
        CancellationToken cancellationToken)
    {
        try
        {
            var state = await GetStateAsync(cancellationToken).ConfigureAwait(false);
            await onEvent(JsonSerializer.SerializeToElement(state, KernelJson.Options)).ConfigureAwait(false);
        }
        catch (HttpRequestException)
        {
            System.Diagnostics.Trace.TraceWarning("Settings event polling could not reach the loopback kernel.");
        }
        catch (JsonException error)
        {
            System.Diagnostics.Trace.TraceWarning($"Settings polling response was invalid: {error.Message}");
        }
        catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
        {
            return;
        }
        try
        {
            await Task.Delay(TimeSpan.FromSeconds(5), cancellationToken).ConfigureAwait(false);
        }
        catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
        {
        }
    }

    private async Task<T> GetAsync<T>(string path, CancellationToken cancellationToken)
    {
        using var request = new HttpRequestMessage(HttpMethod.Get, new Uri(_baseUri, path));
        request.Headers.Authorization = new System.Net.Http.Headers.AuthenticationHeaderValue("Bearer", _token);
        using var response = await _http.SendAsync(request, cancellationToken).ConfigureAwait(false);
        response.EnsureSuccessStatusCode();
        await using var stream = await response.Content.ReadAsStreamAsync(cancellationToken).ConfigureAwait(false);
        return await JsonSerializer.DeserializeAsync<T>(stream, KernelJson.Options, cancellationToken)
            .ConfigureAwait(false) ?? throw new JsonException("Kernel returned an empty response.");
    }

    private async Task<T> PostAsync<T>(string path, object body, CancellationToken cancellationToken)
    {
        using var request = new HttpRequestMessage(HttpMethod.Post, new Uri(_baseUri, path))
        {
            Content = new StringContent(
                JsonSerializer.Serialize(body, KernelJson.Options),
                Encoding.UTF8,
                "application/json")
        };
        request.Headers.Authorization = new System.Net.Http.Headers.AuthenticationHeaderValue("Bearer", _token);
        using var response = await _http.SendAsync(request, cancellationToken).ConfigureAwait(false);
        response.EnsureSuccessStatusCode();
        await using var stream = await response.Content.ReadAsStreamAsync(cancellationToken).ConfigureAwait(false);
        return await JsonSerializer.DeserializeAsync<T>(stream, KernelJson.Options, cancellationToken)
            .ConfigureAwait(false) ?? throw new JsonException("Kernel returned an empty response.");
    }

    public void Dispose() => _http.Dispose();
}
