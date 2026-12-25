import SwiftUI

@available(macOS 13.0, *)
public struct AboutTab: View {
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
            AboutBrandHero(version: store.version, accent: store.accent, style: style, fixedPhase: fixedPhase)

            SettingsCardGroup(style: style) {
                SettingsRow("构建") {
                    Text(Bundle.main.infoDictionary?["CFBundleVersion"] as? String ?? store.version)
                        .font(.system(size: 13))
                        .foregroundStyle(.secondary)
                }
                SettingsDivider()
                SettingsRow(updateStatus) {
                    HStack(spacing: 8) {
                        if store.updateInfo?.installable == true {
                            Button("安装并重启") { Task { await store.installUpdate() } }
                                .buttonStyle(.borderedProminent)
                        }
                        Button("检查更新") { Task { await store.checkForUpdates() } }
                            .buttonStyle(.bordered)
                            .disabled(store.busy)
                    }
                }
                if let url = store.updateInfo?.release_url {
                    SettingsDivider()
                    SettingsRow("发布说明") {
                        externalLinkButton("打开", url: url)
                    }
                }
                SettingsDivider()
                SettingsRow("查看源代码") {
                    externalLinkButton("GitHub", url: "https://github.com/DSH-Mizar-Dev/AGI-Mizar")
                }
                SettingsDivider()
                SettingsRow("查看文档站") {
                    externalLinkButton("文档", url: "https://dsh-mizar.shirazu-nagisa.com/")
                }
            }

            SettingsCardGroup(
                "开发者",
                footer: "开发者模式会把本机隧道切到实验中继（dshmizar-1.shirazu-nagisa.com/lab）。非应用调试开发者请不要打开。",
                style: style
            ) {
                SettingsRow(
                    "开发者模式",
                    subtitle: store.developerMode ? "已开启 · 使用实验中继" : "关闭 · 使用当前服务器设置"
                ) {
                    Toggle(
                        "开发者模式",
                        isOn: Binding(
                            get: { store.developerMode },
                            set: { value in Task { await store.setDeveloperMode(value) } }
                        )
                    )
                    .labelsHidden()
                    .toggleStyle(.switch)
                    .controlSize(.small)
                    .tint(accentTint)
                }
            }

            if let error = store.errorMessage { ErrorBanner(message: error) }
        }
    }

    private func externalLinkButton(_ label: String, url: String) -> some View {
        Button {
            store.openExternal(url)
        } label: {
            HStack(spacing: 4) {
                Text(label)
                Image(systemName: "arrow.up.right.square")
                    .font(.system(size: 11))
            }
            .font(.system(size: 12.5))
            .foregroundStyle(.secondary)
        }
        .buttonStyle(.plain)
    }

    private var updateStatus: String {
        guard let update = store.updateInfo else { return "尚未检查" }
        if update.available { return "发现新版本 \(update.latest ?? "")" }
        return update.error ?? "已是最新版本"
    }
}
