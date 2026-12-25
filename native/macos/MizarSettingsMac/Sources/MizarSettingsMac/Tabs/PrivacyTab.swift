import SwiftUI

@available(macOS 13.0, *)
public struct PrivacyTab: View {
    @ObservedObject public var store: SettingsStore
    public let style: MacOSSettingsStyle
    public let fixedPhase: Double?
    @Environment(\.colorScheme) private var colorScheme
    @State private var excludes: [String] = []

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
            PrivacyShieldDemoCard(enabled: store.datasetEnabled, style: style, fixedPhase: fixedPhase)

            SettingsCardGroup(style: style) {
                SettingsRow(
                    "匿名共享会话数据",
                    subtitle: "共享最近 12 个月的会话轮次，上传前会在本机去掉账户、设备名、路径、邮箱和密钥。只用于训练 Mizarllm。"
                ) {
                    Toggle(
                        "匿名共享会话数据",
                        isOn: Binding(
                            get: { store.datasetEnabled },
                            set: { value in Task { await store.setDatasetSharing(value) } }
                        )
                    )
                    .labelsHidden()
                    .toggleStyle(.switch)
                    .controlSize(.small)
                    .tint(accentTint)
                }
                SettingsDivider()
                SettingsRow(store.datasetEnabled ? "已开启：后台匿名分享中" : "已关闭：不再上传") {
                    Button {
                        store.openExternal("https://dsh-mizar.shirazu-nagisa.com/privacy/")
                    } label: {
                        HStack(spacing: 4) {
                            Text("查看隐私政策")
                            Image(systemName: "arrow.up.right.square")
                                .font(.system(size: 11))
                        }
                        .font(.system(size: 12.5, weight: .medium))
                        .foregroundStyle(accentTint)
                    }
                    .buttonStyle(.plain)
                }
            }

            SettingsCardGroup(
                "永不共享的项目",
                description: "按项目名匹配会话的工作目录；这些项目的轮次不会上传。",
                footer: "关闭会立即停止上传。已上传的数据已经无法与你的账户对应，不能单独删除。",
                style: style
            ) {
                if excludes.isEmpty {
                    Text("暂未添加排除项目")
                        .font(.system(size: 12.5))
                        .foregroundStyle(.secondary)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(.vertical, 9)
                } else {
                    FlowTags(items: excludes) { item in
                        excludes.removeAll { $0 == item }
                        Task { await store.updateExcludes(excludes) }
                    }
                }
                SettingsDivider()
                HStack(spacing: 8) {
                    TextField("输入项目名，例如 my-secret-project", text: $store.excludeInput)
                        .textFieldStyle(.roundedBorder)
                        .onSubmit(addExclude)
                    Button("添加", action: addExclude)
                        .buttonStyle(.bordered)
                        .disabled(store.excludeInput.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }
                .padding(.vertical, 9)
            }

            if let error = store.errorMessage { ErrorBanner(message: error) }
        }
        .onAppear { excludes = store.excludedProjects }
    }

    private func addExclude() {
        let value = store.excludeInput.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !value.isEmpty, !excludes.contains(value) else { return }
        excludes.append(value)
        store.excludeInput = ""
        Task { await store.updateExcludes(excludes) }
    }
}
