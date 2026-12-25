import AppKit
import Combine
import Foundation

@MainActor
public final class SettingsStore: ObservableObject {
    @Published public var baseURL: URL
    @Published public var token: String
    @Published public var theme = "system"
    @Published public var accent: AccentName = .mizar
    @Published public var snapshot: [String: Any] = [:]
    @Published public var stateSnapshot: StateSnapshot?
    @Published public var accountInfo: [String: Any] = [:]
    @Published public var accountDesktops: [[String: Any]] = []
    @Published public var shellSettings = ShellSettingsResponse(launch_at_login: false, show_dock_icon: true, tray_menu_only: false, available: false)
    @Published public var updateInfo: UpdateInfoResponse?
    @Published public var serverPrefs: [String: Any] = ["mode": "official", "origin": "", "hasPin": false]
    @Published public var relayStatus: [String: Any] = [:]
    @Published public var developerMode = false
    @Published public var modelState: [String: Any] = [:]
    @Published public var errorMessage: String?
    @Published public var busy = false
    @Published public var probeResult: [String: Any]?
    @Published public var loginIdentifier = ""
    @Published public var loginPassword = ""
    @Published public var cloudEndpoint = ""
    @Published public var cloudModel = ""
    @Published public var cloudAPIKey = ""
    @Published public var excludeInput = ""
    @Published public var selectedTab: SettingsTab = .account
    public private(set) var isSnapshotMock = false

    private var socket: URLSessionWebSocketTask?
    private var streamTask: Task<Void, Never>?
    private var pollTask: Task<Void, Never>?

    public init(baseURL: URL, token: String, tab: SettingsTab? = nil, theme: String = "system", accent: String = "mizar") {
        self.baseURL = baseURL
        self.token = token
        self.selectedTab = tab ?? .account
        self.theme = Self.validTheme(theme) ? theme : "system"
        self.accent = AccentName(rawValue: accent) ?? .mizar
    }

    deinit {
        streamTask?.cancel()
        pollTask?.cancel()
        socket?.cancel(with: .goingAway, reason: nil)
    }

    public static func snapshotMock(tab: SettingsTab, theme: String, accent: String) -> SettingsStore {
        let store = SettingsStore(
            baseURL: URL(string: "http://127.0.0.1:1")!,
            token: "snapshot",
            tab: tab,
            theme: theme,
            accent: accent
        )
        store.isSnapshotMock = true
        store.snapshot = [
            "version": "0.3.2", "platform": "macos",
            "devices": [
                ["id": "phone", "name": "Shirazu's iPhone", "model": "iPhone 16 Pro", "online": true, "lastSeenMs": Date().timeIntervalSince1970 * 1000 - 35_000],
            ],
            "model": ["active": ["version": "2.1"], "runtime": ["state": "ready"], "download": NSNull()],
            "dataset": ["enabled": true, "excludedProjects": ["private-finance", "secret-keys"]],
            "server": ["mode": "official", "origin": "", "hasPin": false],
            "narrator": ["tier": "mizarllm", "cloudEndpoint": "", "cloudModel": "", "hasCloudKey": false],
        ]
        store.accountInfo = [
            "user": [
                "username": "shirazu", "email": "shirazu@mizar.dev", "plan": "paid",
                "paidUntil": Date().timeIntervalSince1970 * 1000 + 86_400_000 * 90,
                "devices": [
                    ["id": "desktop-current", "name": "MacBook Pro", "model": "MacBook Pro", "platform": "macos", "current": true, "lastSeenAt": Date().timeIntervalSince1970 * 1000],
                    ["id": "desktop-studio", "name": "Mac Studio", "model": "Mac Studio", "platform": "macos", "current": false, "lastSeenAt": Date().timeIntervalSince1970 * 1000 - 90_000],
                ],
            ],
        ]
        store.accountDesktops = [
            ["deviceId": "desktop-current", "name": "MacBook Pro", "online": true],
            ["deviceId": "desktop-studio", "name": "Mac Studio", "online": true],
        ]
        store.shellSettings = ShellSettingsResponse(launch_at_login: true, show_dock_icon: true, tray_menu_only: false, available: true)
        store.updateInfo = UpdateInfoResponse(current: "0.3.2", latest: "0.3.2", available: false, installable: false, release_url: "https://github.com/DSH-Mizar-Dev/AGI-Mizar/releases", error_code: nil, error: nil, supported: true)
        store.relayStatus = ["connected": true, "hint": "官方中继 · 延迟 28 ms"]
        store.developerMode = false
        store.modelState = ["active": ["version": "2.1"], "runtime": ["state": "ready"], "download": NSNull()]
        return store
    }

    public var version: String { stateSnapshot?.version ?? snapshot["version"] as? String ?? updateInfo?.current ?? "未知" }
    public var serverMode: String { (snapshot["server"] as? [String: Any])?["mode"] as? String ?? serverPrefs["mode"] as? String ?? "official" }
    public var serverConnected: Bool { relayStatus["connected"] as? Bool ?? false }
    public var datasetEnabled: Bool { (snapshot["dataset"] as? [String: Any])?["enabled"] as? Bool ?? false }
    public var excludedProjects: [String] { (snapshot["dataset"] as? [String: Any])?["excludedProjects"] as? [String] ?? [] }
    public var narrator: [String: Any] { snapshot["narrator"] as? [String: Any] ?? [:] }
    public var devices: [[String: Any]] { snapshot["devices"] as? [[String: Any]] ?? [] }
    public var model: [String: Any] { snapshot["model"] as? [String: Any] ?? modelState }
    public var accountUser: [String: Any]? { accountInfo["user"] as? [String: Any] }

    private static func validTheme(_ value: String) -> Bool { ["system", "light", "dark", "oled"].contains(value) }

    private func endpoint(_ path: String) -> URL {
        var url = baseURL
        for component in path.split(separator: "/") { url.appendPathComponent(String(component)) }
        return url
    }

    private func request(_ path: String, method: String = "GET", body: Data? = nil) async throws -> (Data, HTTPURLResponse) {
        var request = URLRequest(url: endpoint(path))
        request.httpMethod = method
        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        request.setValue("application/json", forHTTPHeaderField: "Accept")
        if let body {
            request.httpBody = body
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        }
        let (data, response) = try await URLSession.shared.data(for: request)
        guard let http = response as? HTTPURLResponse else { throw URLError(.badServerResponse) }
        guard (200..<300).contains(http.statusCode) else {
            let detail = (try? JSONSerialization.jsonObject(with: data) as? [String: Any])?["error"] as? String
            throw NSError(domain: "MizarSettingsHTTP", code: http.statusCode, userInfo: [NSLocalizedDescriptionKey: detail ?? "HTTP \(http.statusCode)"])
        }
        return (data, http)
    }

    @discardableResult
    private func command(_ op: String, fields: [String: Any] = [:]) async throws -> [String: Any] {
        var payload = fields
        payload["op"] = op
        let body = try JSONSerialization.data(withJSONObject: payload)
        let (data, _) = try await request("/api/v1/command", method: "POST", body: body)
        let response = try JSONSerialization.jsonObject(with: data) as? [String: Any] ?? [:]
        guard response["ok"] as? Bool == true else {
            let error = response["error"] as? [String: Any]
            throw NSError(domain: "MizarSettingsCommand", code: 1, userInfo: [NSLocalizedDescriptionKey: error?["message"] as? String ?? "Kernel command failed"])
        }
        return response["value"] as? [String: Any] ?? [:]
    }

    public func refresh() async {
        await refreshKernelState()
        async let preferencesRequest = request("/api/v1/preferences")
        async let shellRequest = request("/api/v1/shell/settings")
        async let updateRequest = request("/api/v1/shell/update")
        if let (data, _) = try? await preferencesRequest,
           let value = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
            let themeValue = value["theme"] as? String ?? "system"
            theme = Self.validTheme(themeValue) ? themeValue : "system"
            accent = AccentName(rawValue: value["accent"] as? String ?? "") ?? .mizar
        }
        if let (data, _) = try? await shellRequest,
           let settings = try? JSONDecoder().decode(ShellSettingsResponse.self, from: data) { shellSettings = settings }
        if let (data, _) = try? await updateRequest,
           let update = try? JSONDecoder().decode(UpdateInfoResponse.self, from: data) { updateInfo = update }
        do {
            accountInfo = try await command("account")
            let desktops = try await command("account_desktops")
            accountDesktops = desktops["desktops"] as? [[String: Any]] ?? []
            serverPrefs = try await command("server_prefs")
            relayStatus = try await command("relay_status")
            let developer = try await command("developer_mode")
            developerMode = developer["enabled"] as? Bool ?? false
            modelState = try await command("model_state")
        } catch {
            errorMessage = error.localizedDescription
        }
        startEventStream()
    }

    private func refreshKernelState() async {
        do {
            let (data, _) = try await request("/api/v1/state")
            stateSnapshot = try? JSONDecoder().decode(StateSnapshot.self, from: data)
            snapshot = try JSONSerialization.jsonObject(with: data) as? [String: Any] ?? [:]
            modelState = snapshot["model"] as? [String: Any] ?? modelState
            serverPrefs = snapshot["server"] as? [String: Any] ?? serverPrefs
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    private func startEventStream() {
        guard streamTask == nil else { return }
        var components = URLComponents(url: baseURL, resolvingAgainstBaseURL: false)
        components?.scheme = baseURL.scheme == "https" ? "wss" : "ws"
        components?.path = "/api/v1/events"
        components?.queryItems = [URLQueryItem(name: "token", value: token)]
        guard let url = components?.url else { return }
        let task = URLSession.shared.webSocketTask(with: url)
        socket = task
        task.resume()
        streamTask = Task { [weak self] in
            while !Task.isCancelled {
                do {
                    _ = try await task.receive()
                    await self?.refreshKernelState()
                } catch {
                    task.cancel(with: .goingAway, reason: nil)
                    self?.socket = nil
                    self?.streamTask = nil
                    self?.startPollingFallback()
                    return
                }
            }
        }
    }

    private func startPollingFallback() {
        guard pollTask == nil else { return }
        pollTask = Task { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(nanoseconds: 4_000_000_000)
                await self?.refreshKernelState()
            }
        }
    }

    public func disconnect() {
        streamTask?.cancel()
        pollTask?.cancel()
        streamTask = nil
        pollTask = nil
        socket?.cancel(with: .goingAway, reason: nil)
        socket = nil
    }

    public func perform(_ op: String, fields: [String: Any] = [:]) async {
        busy = true
        errorMessage = nil
        defer { busy = false }
        do {
            _ = try await command(op, fields: fields)
            await refreshKernelState()
        } catch { errorMessage = error.localizedDescription }
    }

    public func setTheme(_ value: String) async {
        guard Self.validTheme(value) else { return }
        theme = value
        NSApp.keyWindow?.appearance = value == "system" ? nil : NSAppearance(named: value == "dark" || value == "oled" ? .darkAqua : .aqua)
        await perform("set_theme", fields: ["theme": value == "oled" ? "dark" : value])
    }

    public func setAccent(_ value: AccentName) async {
        accent = value
        await perform("set_accent", fields: ["accent": value.rawValue])
    }

    public func setShellSetting(_ key: String, value: Bool) async {
        do {
            let (data, _) = try await request("/api/v1/shell/settings", method: "POST", body: JSONSerialization.data(withJSONObject: [key: value]))
            shellSettings = try JSONDecoder().decode(ShellSettingsResponse.self, from: data)
            errorMessage = nil
        } catch { errorMessage = error.localizedDescription }
    }

    public func checkForUpdates() async {
        do {
            let (data, _) = try await request("/api/v1/shell/update/check", method: "POST", body: Data("{}".utf8))
            updateInfo = try JSONDecoder().decode(UpdateInfoResponse.self, from: data)
        } catch { errorMessage = error.localizedDescription }
    }

    public func installUpdate() async {
        do { _ = try await request("/api/v1/shell/update/install", method: "POST", body: Data("{}".utf8)) }
        catch { errorMessage = error.localizedDescription }
    }

    public func probeServer(origin: String, pin: String) async -> Bool {
        do {
            var fields: [String: Any] = ["origin": origin]
            if !pin.isEmpty { fields["pin"] = pin }
            probeResult = try await command("server_probe", fields: fields)
            return probeResult?["ok"] as? Bool == true
        } catch {
            errorMessage = error.localizedDescription
            return false
        }
    }

    public func saveServer(mode: String, origin: String = "", pin: String = "") async {
        var fields: [String: Any] = ["mode": mode, "origin": origin]
        if !pin.isEmpty { fields["pin"] = pin }
        await perform("set_server_prefs", fields: fields)
        serverPrefs = (try? await command("server_prefs")) ?? serverPrefs
    }

    public func setNarrator(tier: String, endpoint: String? = nil, model: String? = nil, apiKey: String? = nil) async {
        var fields: [String: Any] = ["tier": tier]
        if let endpoint { fields["cloud_endpoint"] = endpoint }
        if let model { fields["cloud_model"] = model }
        if let apiKey { fields["cloud_api_key"] = apiKey }
        await perform("set_narrator_prefs", fields: fields)
    }

    public func login() async {
        busy = true
        errorMessage = nil
        defer { busy = false }
        do {
            accountInfo = try await command("account_login", fields: ["identifier": loginIdentifier, "password": loginPassword])
            loginPassword = ""
            let desktops = try await command("account_desktops")
            accountDesktops = desktops["desktops"] as? [[String: Any]] ?? []
            await refreshKernelState()
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    public func logout() async {
        busy = true
        errorMessage = nil
        defer { busy = false }
        do {
            _ = try await command("account_logout")
            accountInfo = [:]
            accountDesktops = []
            await refreshKernelState()
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    public func setDatasetSharing(_ enabled: Bool) async { await perform("dataset_share", fields: ["enabled": enabled]) }
    public func updateExcludes(_ projects: [String]) async { await perform("dataset_exclude", fields: ["projects": projects]) }
    public func setDeveloperMode(_ enabled: Bool) async {
        do {
            _ = try await command("set_developer_mode", fields: ["enabled": enabled])
            developerMode = enabled
            errorMessage = nil
        } catch {
            errorMessage = error.localizedDescription
        }
    }
    public func openExternal(_ text: String) {
        guard let url = URL(string: text), ["https", "http"].contains(url.scheme?.lowercased() ?? "") else { return }
        NSWorkspace.shared.open(url)
    }

    public func snapshotValue(_ path: [String], from root: [String: Any]? = nil) -> Any? {
        var current: Any? = root ?? snapshot
        for component in path { current = (current as? [String: Any])?[component] }
        return current
    }

    public static func display(_ value: Any?) -> String {
        guard let value, !(value is NSNull) else { return "—" }
        if let string = value as? String { return string }
        return String(describing: value)
    }
}
