import SwiftUI

@available(macOS 13.0, *)
public struct AccountTab: View {
    @ObservedObject public var store: SettingsStore
    public let style: MacOSSettingsStyle
    @State private var confirmsLogout = false

    public init(store: SettingsStore, style: MacOSSettingsStyle) {
        self.store = store
        self.style = style
    }

    public var body: some View {
        VStack(spacing: 16) {
            if let user = store.accountUser {
                SettingsCardGroup(style: style) {
                    VStack(spacing: 10) {
                        AvatarBadge(name: user["username"] as? String ?? "M", size: 64)
                        VStack(spacing: 3) {
                            Text(user["username"] as? String ?? "账户")
                                .font(.system(size: 18, weight: .bold))
                                .foregroundStyle(.primary)
                            Text(planSummary(user))
                                .font(.system(size: 12.5))
                                .foregroundStyle(.secondary)
                        }
                    }
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 20)
                }

                SettingsCardGroup(
                    "账户信息",
                    footer: "这台电脑已作为设备登录；同一账户下的设备见「设置 → 设备与连接」。",
                    style: style
                ) {
                    SettingsRow("邮箱") {
                        Text(user["email"] as? String ?? "—")
                            .font(.system(size: 13))
                            .foregroundStyle(.secondary)
                    }
                    SettingsDivider()
                    SettingsRow("订阅详情") {
                        Text((user["plan"] as? String) == "paid" ? "付费账户" : "免费账户")
                            .font(.system(size: 13))
                            .foregroundStyle(.secondary)
                    }
                    SettingsDivider()
                    SettingsRow("到期时间") {
                        Text(date(user["paidUntil"]))
                            .font(.system(size: 13))
                            .foregroundStyle(.secondary)
                    }
                }

                SettingsCardGroup(style: style) {
                    Button(role: .destructive) {
                        confirmsLogout = true
                    } label: {
                        Text("退出登录")
                            .font(.system(size: 13, weight: .medium))
                            .foregroundStyle(.red)
                            .frame(maxWidth: .infinity, minHeight: 40)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                }
            } else {
                SettingsCardGroup("登录 AGI Mizar", description: "使用账户凭据同步设备与订阅信息。", style: style) {
                    TextField("邮箱或用户名", text: $store.loginIdentifier)
                        .textFieldStyle(.roundedBorder)
                        .padding(.top, 10)
                        .padding(.bottom, 6)
                    SecureField("密码", text: $store.loginPassword)
                        .textFieldStyle(.roundedBorder)
                        .padding(.bottom, 8)
                    HStack {
                        Spacer()
                        Button(store.busy ? "正在登录…" : "登录") {
                            Task { await store.login() }
                        }
                        .buttonStyle(.borderedProminent)
                        .disabled(store.busy || store.loginIdentifier.isEmpty || store.loginPassword.isEmpty)
                    }
                    .padding(.bottom, 10)
                }
            }

            if store.serverMode == "selfHosted" {
                Label("自建服务器模式下，账户登录和订阅服务不可用。", systemImage: "info.circle")
                    .font(.system(size: 12))
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.horizontal, 4)
            }

            if let error = store.errorMessage { ErrorBanner(message: error) }
        }
        .alert("退出登录？", isPresented: $confirmsLogout) {
            Button("取消", role: .cancel) {}
            Button("退出登录", role: .destructive) { Task { await store.logout() } }
        } message: {
            Text("此设备上的账户会话将被移除。")
        }
    }

    private func planSummary(_ user: [String: Any]) -> String {
        let paid = (user["plan"] as? String) == "paid"
        if paid, let until = user["paidUntil"] as? Double {
            let formatted = Date(timeIntervalSince1970: until / 1000).formatted(date: .numeric, time: .omitted)
            return "付费 · 至 \(formatted)"
        }
        return paid ? "付费账户 · 已连接" : "免费账户"
    }

    private func date(_ value: Any?) -> String {
        guard let timestamp = value as? Double else { return "—" }
        return Date(timeIntervalSince1970: timestamp / 1000).formatted(date: .numeric, time: .omitted)
    }
}
