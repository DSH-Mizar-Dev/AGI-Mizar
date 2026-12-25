import SwiftUI

@available(macOS 13.0, *)
public struct ServerTab: View {
    @ObservedObject public var store: SettingsStore
    public let style: MacOSSettingsStyle
    public let fixedPhase: Double?
    @State private var mode = "official"
    @State private var origin = ""
    @State private var pin = ""
    @State private var probing = false

    public init(store: SettingsStore, style: MacOSSettingsStyle, fixedPhase: Double? = nil) {
        self.store = store
        self.style = style
        self.fixedPhase = fixedPhase
    }

    public var body: some View {
        VStack(spacing: 16) {
            ServerTopologyDemoCard(
                mode: mode,
                connected: store.serverConnected,
                probeOK: store.probeResult?["ok"] as? Bool,
                style: style,
                fixedPhase: fixedPhase
            )

            SettingsCardGroup(
                "选择服务器",
                footer: "切换服务器会重新连接，手机与 Agent 互联可能需要重新配对。",
                style: style
            ) {
                SettingsRow("服务器模式") {
                    Picker("服务器模式", selection: Binding(
                        get: { mode },
                        set: { selected in
                            mode = selected
                            if selected == "official" {
                                Task {
                                    await store.saveServer(mode: "official")
                                    await store.refresh()
                                }
                            }
                        }
                    )) {
                        Text("官方服务器").tag("official")
                        Text("自建服务器").tag("selfHosted")
                    }
                    .labelsHidden()
                    .pickerStyle(.segmented)
                    .frame(width: 204)
                }
            }

            if mode == "selfHosted" {
                SettingsCardGroup("自建服务器", description: "输入兼容的 Mizar Relay 地址。", style: style) {
                    TextField("服务器地址，例如 https://relay.example.com", text: $origin)
                        .textFieldStyle(.roundedBorder)
                        .padding(.top, 10)
                        .padding(.bottom, 6)
                    SecureField("服务器 PIN（可选）", text: $pin)
                        .textFieldStyle(.roundedBorder)
                        .padding(.bottom, 8)
                    HStack {
                        if let probe = store.probeResult {
                            Label(
                                probe["ok"] as? Bool == true ? "服务器可用" : (probe["message"] as? String ?? "连接失败"),
                                systemImage: probe["ok"] as? Bool == true ? "checkmark.circle.fill" : "exclamationmark.triangle.fill"
                            )
                            .font(.system(size: 12))
                            .foregroundStyle(probe["ok"] as? Bool == true ? .green : .orange)
                        }
                        Spacer()
                        Button(probing ? "正在检测…" : "检测并切换") {
                            probing = true
                            Task {
                                if await store.probeServer(origin: origin, pin: pin) {
                                    await store.saveServer(mode: "selfHosted", origin: origin, pin: pin)
                                    await store.refresh()
                                }
                                probing = false
                            }
                        }
                        .buttonStyle(.borderedProminent)
                        .disabled(probing || origin.trimmingCharacters(in: .whitespaces).isEmpty)
                    }
                    .padding(.bottom, 10)
                }
            }

            if let error = store.errorMessage { ErrorBanner(message: error) }
        }
        .onAppear {
            mode = store.serverMode
            origin = store.serverPrefs["origin"] as? String ?? ""
        }
    }
}
