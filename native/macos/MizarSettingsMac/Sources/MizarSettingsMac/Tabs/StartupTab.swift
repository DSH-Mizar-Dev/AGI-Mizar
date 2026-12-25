import SwiftUI

@available(macOS 13.0, *)
public struct StartupTab: View {
    @ObservedObject public var store: SettingsStore
    public let style: MacOSSettingsStyle
    public let fixedPhase: Double?
    @Environment(\.colorScheme) private var colorScheme

    private var accentTint: Color {
        colorScheme == .dark ? store.accent.darkColor() : store.accent.lightColor()
    }

    public init(store: SettingsStore, style: MacOSSettingsStyle, fixedPhase: Double? = nil) {
        self.store = store
        self.style = style
        self.fixedPhase = fixedPhase
    }

    public var body: some View {
        VStack(spacing: 16) {
            StartupDemoCard(
                launch: store.shellSettings.launch_at_login,
                dock: store.shellSettings.show_dock_icon,
                tray: store.shellSettings.tray_menu_only,
                style: style,
                fixedPhase: fixedPhase
            )
            SettingsCardGroup(
                footer: store.shellSettings.available ? nil : "这三个开关由桌面窗口负责（仅桌面窗口可用）。",
                style: style
            ) {
                toggleRow("开机静默启动", subtitle: "登录 macOS 后直接在后台启动，不弹出窗口。", key: "launch_at_login", value: store.shellSettings.launch_at_login)
                SettingsDivider()
                toggleRow("在程序坞显示图标", subtitle: "关闭后只在菜单栏留一个图标，程序坞里不再有它。", key: "show_dock_icon", value: store.shellSettings.show_dock_icon)
                SettingsDivider()
                toggleRow("点击托盘只打开快捷菜单", subtitle: "关闭时点击菜单栏图标会唤出主窗口。", key: "tray_menu_only", value: store.shellSettings.tray_menu_only)
            }
            if let error = store.errorMessage { ErrorBanner(message: error) }
        }
    }

    private func toggleRow(_ title: String, subtitle: String, key: String, value: Bool) -> some View {
        SettingsRow(title, subtitle: subtitle) {
            Toggle(
                title,
                isOn: Binding(
                    get: { value },
                    set: { changed in Task { await store.setShellSetting(key, value: changed) } }
                )
            )
            .labelsHidden()
            .toggleStyle(.switch)
            .controlSize(.small)
            .tint(accentTint)
            .disabled(!store.shellSettings.available)
        }
    }
}
