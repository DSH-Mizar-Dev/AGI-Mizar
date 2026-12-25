import Foundation
import SwiftUI

public enum SettingsTab: String, CaseIterable, Identifiable, Sendable {
    case account, server, devices, approval, appearance, startup, privacy, about
    public var id: String { rawValue }
    public var title: String {
        switch self {
        case .account: "账户"
        case .server: "服务器"
        case .devices: "设备与连接"
        case .approval: "叙事与审批模型"
        case .appearance: "外观"
        case .startup: "启动与窗口"
        case .privacy: "数据与隐私"
        case .about: "关于"
        }
    }
}

public enum AccentName: String, CaseIterable, Sendable, Identifiable {
    case mizar, indigo, emerald, coral, graphite
    public var id: String { rawValue }
    public var title: String {
        switch self {
        case .mizar: "Mizar"
        case .indigo: "Indigo"
        case .emerald: "Emerald"
        case .coral: "Coral"
        case .graphite: "Graphite"
        }
    }
    public func lightColor() -> Color {
        switch self {
        case .mizar: Color(red: 10/255, green: 120/255, blue: 174/255)
        case .indigo: Color(red: 88/255, green: 86/255, blue: 214/255)
        case .emerald: Color(red: 15/255, green: 140/255, blue: 107/255)
        case .coral: Color(red: 219/255, green: 89/255, blue: 77/255)
        case .graphite: Color(red: 92/255, green: 100/255, blue: 112/255)
        }
    }
    public func darkColor() -> Color {
        switch self {
        case .mizar: Color(red: 56/255, green: 189/255, blue: 248/255)
        case .indigo: Color(red: 165/255, green: 163/255, blue: 255/255)
        case .emerald: Color(red: 69/255, green: 214/255, blue: 167/255)
        case .coral: Color(red: 255/255, green: 149/255, blue: 135/255)
        case .graphite: Color(red: 197/255, green: 201/255, blue: 208/255)
        }
    }
}

public struct ShellSettingsResponse: Codable, Equatable, Sendable {
    public var launch_at_login: Bool
    public var show_dock_icon: Bool
    public var tray_menu_only: Bool
    public var available: Bool
}

public struct PreferencesResponse: Codable, Equatable, Sendable {
    public var theme: String
    public var accent: String
}

public struct StateSnapshot: Decodable, Sendable {
    public var version: String
    public var platform: String
    public var devices: [JSONValue]
    public var model: JSONValue
    public var dataset: JSONValue
    public var server: JSONValue
    public var narrator: JSONValue?
}

public indirect enum JSONValue: Decodable, Sendable {
    case object([String: JSONValue])
    case array([JSONValue])
    case string(String)
    case number(Double)
    case bool(Bool)
    case null

    public init(from decoder: Decoder) throws {
        let container = try decoder.singleValueContainer()
        if container.decodeNil() { self = .null }
        else if let value = try? container.decode(Bool.self) { self = .bool(value) }
        else if let value = try? container.decode(Double.self) { self = .number(value) }
        else if let value = try? container.decode(String.self) { self = .string(value) }
        else if let value = try? container.decode([String: JSONValue].self) { self = .object(value) }
        else if let value = try? container.decode([JSONValue].self) { self = .array(value) }
        else { throw DecodingError.dataCorruptedError(in: container, debugDescription: "Unsupported JSON value") }
    }
}

public struct UpdateInfoResponse: Codable, Equatable, Sendable {
    public var current: String
    public var latest: String?
    public var available: Bool
    public var installable: Bool
    public var release_url: String?
    public var error_code: String?
    public var error: String?
    public var supported: Bool
}

public enum SettingsSearch {
    public static func matches(_ tab: SettingsTab, query: String) -> Bool {
        let needle = query.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !needle.isEmpty else { return true }
        let keywords: [String]
        switch tab {
        case .account: keywords = ["account", "账户", "登录", "sign in", "邮箱", "subscription", "订阅"]
        case .server: keywords = ["server", "服务器", "official", "官方", "self-hosted", "自建", "relay"]
        case .devices: keywords = ["devices", "设备", "desktop", "桌面端", "phone", "手机", "连接"]
        case .approval: keywords = ["approval", "叙事", "审批", "模型", "mizarllm", "lite", "cloud"]
        case .appearance: keywords = ["appearance", "外观", "theme", "主题", "accent", "浅色", "深色"]
        case .startup: keywords = ["startup", "启动", "login", "开机", "dock", "tray", "托盘"]
        case .privacy: keywords = ["privacy", "隐私", "data", "数据", "shared", "共享", "exclude", "排除"]
        case .about: keywords = ["about", "关于", "version", "版本", "update", "更新", "developer", "开发者"]
        }
        return ([tab.rawValue, tab.title] + keywords).contains { $0.lowercased().contains(needle) }
    }
}

public struct SettingsHistory {
    private(set) var back: [SettingsTab] = []
    private(set) var forward: [SettingsTab] = []
    public var current: SettingsTab

    public init(initial: SettingsTab = .account) {
        current = initial
    }

    public mutating func navigate(_ tab: SettingsTab) {
        guard tab != current else { return }
        back.append(current)
        forward.removeAll()
        current = tab
    }

    public mutating func goBack() -> Bool {
        guard let previous = back.popLast() else { return false }
        forward.append(current)
        current = previous
        return true
    }

    public mutating func goForward() -> Bool {
        guard let next = forward.popLast() else { return false }
        back.append(current)
        current = next
        return true
    }
}
