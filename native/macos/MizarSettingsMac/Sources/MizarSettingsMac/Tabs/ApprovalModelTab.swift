import SwiftUI

@available(macOS 13.0, *)
public struct ApprovalModelTab: View {
    @ObservedObject public var store: SettingsStore
    public let style: MacOSSettingsStyle
    public let fixedPhase: Double?
    @Environment(\.colorScheme) private var colorScheme
    @State private var tier = "mizarllm"

    public init(store: SettingsStore, style: MacOSSettingsStyle, fixedPhase: Double? = nil) {
        self.store = store
        self.style = style
        self.fixedPhase = fixedPhase
    }

    public var body: some View {
        VStack(spacing: 16) {
            ApprovalModelDemoCard(tier: tier, style: style, fixedPhase: fixedPhase)

            SettingsCardGroup("叙事模型", style: style) {
                HStack(spacing: 10) {
                    modelChoice("mizarllm", title: "Mizarllm", subtitle: "本地端侧标准版", detail: "延迟稳定，隐私完全留在本地")
                    modelChoice("mizarllm_lite", title: "Mizarllm Lite", subtitle: "本地端侧轻量化", detail: "显著降低内存与算力占用")
                    modelChoice("cloud", title: "云端模型", subtitle: "OpenAI 兼容接口", detail: "可填写 Endpoint、Model 与 API Key")
                }
                .padding(.vertical, 12)
            }

            if tier == "cloud" {
                SettingsCardGroup("云端模型", style: style) {
                    TextField("Endpoint", text: $store.cloudEndpoint)
                        .textFieldStyle(.roundedBorder)
                        .padding(.top, 10)
                        .padding(.bottom, 6)
                    TextField("Model", text: $store.cloudModel)
                        .textFieldStyle(.roundedBorder)
                        .padding(.bottom, 6)
                    SecureField("API Key（留空保留已保存的密钥）", text: $store.cloudAPIKey)
                        .textFieldStyle(.roundedBorder)
                        .padding(.bottom, 8)
                    HStack {
                        Spacer()
                        Button("保存配置") {
                            Task {
                                await store.setNarrator(
                                    tier: tier,
                                    endpoint: store.cloudEndpoint,
                                    model: store.cloudModel,
                                    apiKey: store.cloudAPIKey.isEmpty ? nil : store.cloudAPIKey
                                )
                                store.cloudAPIKey = ""
                            }
                        }
                        .buttonStyle(.borderedProminent)
                    }
                    .padding(.bottom, 10)
                }
            }

            SettingsCardGroup(
                "本地模型",
                description: "供 Mizarllm 与 Mizarllm Lite 使用。可检查更新、下载、取消或回滚。",
                style: style
            ) {
                let active = store.model["active"] as? [String: Any]
                let activeVersion = active?["version"] as? String
                let download = store.model["download"] as? [String: Any]
                let hasPrevious = (store.model["previous"] as? [String: Any]) != nil

                SettingsRow("模型") {
                    Text(activeVersion.map { "Mizarllm v\($0)" } ?? "尚未安装")
                        .font(.system(size: 13))
                        .foregroundStyle(.secondary)
                }
                SettingsDivider()
                SettingsRow("运行状态") {
                    HStack(spacing: 6) {
                        statusDot
                        Text(runtimeLabel)
                            .font(.system(size: 13))
                            .foregroundStyle(.primary)
                    }
                }
                if let download {
                    SettingsDivider()
                    SettingsRow("下载进度", subtitle: download["state"] as? String) {
                        ProgressView(
                            value: download["done"] as? Double ?? 0,
                            total: max(download["total"] as? Double ?? 1, 1)
                        )
                        .frame(width: 120)
                    }
                }
                SettingsDivider()
                SettingsRow(download != nil ? "正在下载模型权重…" : "可检查是否有新版本。") {
                    HStack(spacing: 8) {
                        if download != nil {
                            Button("取消") { Task { await store.perform("model_cancel") } }
                                .buttonStyle(.bordered)
                        } else {
                            if hasPrevious {
                                Button("回滚") { Task { await store.perform("model_rollback") } }
                                    .buttonStyle(.bordered)
                            }
                            if activeVersion == nil {
                                Button("下载模型") { Task { await store.perform("model_download", fields: ["version": "latest"]) } }
                                    .buttonStyle(.borderedProminent)
                            }
                            Button("检查模型更新") { Task { await store.perform("model_check") } }
                                .buttonStyle(.bordered)
                        }
                    }
                }
            }

            if let error = store.errorMessage { ErrorBanner(message: error) }
        }
        .onAppear {
            tier = store.narrator["tier"] as? String ?? "mizarllm"
            store.cloudEndpoint = store.narrator["cloudEndpoint"] as? String ?? ""
            store.cloudModel = store.narrator["cloudModel"] as? String ?? ""
        }
    }

    private var runtime: String { (store.model["runtime"] as? [String: Any])?["state"] as? String ?? "stopped" }
    private var runtimeLabel: String {
        switch runtime {
        case "ready": "就绪"
        case "starting": "启动中"
        case "failed": "失败"
        default: "已停止"
        }
    }
    private var statusDot: some View {
        Circle()
            .fill(runtime == "ready" ? Color.green : runtime == "failed" ? Color.red : Color.secondary)
            .frame(width: 8, height: 8)
    }

    private func modelChoice(_ value: String, title: String, subtitle: String, detail: String) -> some View {
        let selected = tier == value
        return Button {
            tier = value
            Task { await store.setNarrator(tier: value) }
        } label: {
            VStack(alignment: .leading, spacing: 5) {
                HStack(alignment: .top) {
                    Text(title)
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(.primary)
                    Spacer(minLength: 4)
                    if selected {
                        Image(systemName: "checkmark.circle.fill")
                            .font(.system(size: 15))
                            .foregroundStyle(accentTint)
                    }
                }
                Text(subtitle)
                    .font(.system(size: 11.5))
                    .foregroundStyle(.secondary)
                Text(detail)
                    .font(.system(size: 11))
                    .foregroundStyle(.secondary.opacity(0.85))
                    .lineLimit(2)
                    .fixedSize(horizontal: false, vertical: true)
            }
            .padding(11)
            .frame(maxWidth: .infinity, minHeight: 84, alignment: .topLeading)
            .background(
                colorScheme == .dark ? Color.white.opacity(0.035) : Color.white.opacity(0.82),
                in: RoundedRectangle(cornerRadius: 10, style: .continuous)
            )
            .overlay(
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .strokeBorder(
                        selected ? accentTint : (colorScheme == .dark ? Color.white.opacity(0.10) : Color.black.opacity(0.08)),
                        lineWidth: selected ? 1.75 : 0.75
                    )
            )
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }

    private var accentTint: Color {
        colorScheme == .dark ? store.accent.darkColor() : store.accent.lightColor()
    }
}
