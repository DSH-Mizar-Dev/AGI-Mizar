import SwiftUI

@available(macOS 13.0, *)
public struct DevicesTab: View {
    @ObservedObject public var store: SettingsStore
    public let style: MacOSSettingsStyle
    public let fixedPhase: Double?
    @State private var selectedDevice: [String: Any] = [:]
    @State private var selectedIsAccountDevice = false
    @State private var removeDevice = false

    public init(store: SettingsStore, style: MacOSSettingsStyle, fixedPhase: Double? = nil) {
        self.store = store
        self.style = style
        self.fixedPhase = fixedPhase
    }

    private var desktopDevices: [[String: Any]] {
        (store.accountUser?["devices"] as? [[String: Any]] ?? [])
            .filter { ["macos", "windows", "linux"].contains(($0["platform"] as? String ?? "").lowercased()) }
    }

    private var totalOnlineCount: Int {
        let onlineDesktops = desktopDevices.filter {
            (mergedDesktopStatus($0)["online"] as? Bool) ?? ($0["current"] as? Bool ?? false)
        }.count
        let onlinePhones = store.devices.filter { $0["online"] as? Bool == true }.count
        return max(onlineDesktops + onlinePhones, store.serverConnected ? 1 : 0)
    }

    public var body: some View {
        VStack(spacing: 16) {
            DevicesMeshDemoCard(
                onlineCount: totalOnlineCount,
                connected: store.serverConnected,
                style: style,
                fixedPhase: fixedPhase
            )

            SettingsCardGroup("AGI Mizar 桌面端", style: style) {
                let computers = desktopDevices
                if computers.isEmpty {
                    SettingsRow("此设备", subtitle: "账户桌面设备尚未载入", icon: "desktopcomputer", boxedIcon: true) {
                        Circle().fill(store.serverConnected ? .green : .gray).frame(width: 8, height: 8)
                    }
                } else {
                    ForEach(Array(computers.enumerated()), id: \.offset) { index, device in
                        if index > 0 { SettingsDivider(inset: 39) }
                        deviceRow(mergedDesktopStatus(device), current: device["current"] as? Bool == true, accountDevice: true)
                    }
                }
            }

            SettingsCardGroup("Mizar 手机端", style: style) {
                if store.devices.isEmpty {
                    SettingsRow("尚无配对手机", subtitle: "在手机端登录同一账户并完成配对。", icon: "iphone", boxedIcon: true) {
                        EmptyView()
                    }
                } else {
                    ForEach(Array(store.devices.enumerated()), id: \.offset) { index, device in
                        if index > 0 { SettingsDivider(inset: 39) }
                        deviceRow(device, current: false, accountDevice: false)
                    }
                }
            }

            SettingsCardGroup("连接状态", style: style) {
                SettingsRow(store.serverConnected ? "已连接" : "未连接") {
                    HStack(spacing: 8) {
                        Text(store.serverMode == "selfHosted" ? "自建服务器" : "中继由账户决定")
                            .font(.system(size: 12.5))
                            .foregroundStyle(.secondary)
                        Circle()
                            .fill(store.serverConnected ? .green : .gray)
                            .frame(width: 8, height: 8)
                    }
                }
            }

            if let error = store.errorMessage { ErrorBanner(message: error) }
        }
        .confirmationDialog("移除此设备？", isPresented: $removeDevice, titleVisibility: .visible) {
            Button("移除设备", role: .destructive) {
                Task {
                    let id = selectedDevice["id"] as? String ?? selectedDevice["deviceId"] as? String ?? ""
                    await store.perform(
                        selectedIsAccountDevice ? "account_device_remove" : "device_forget",
                        fields: selectedIsAccountDevice ? ["deviceId": id] : ["id": id]
                    )
                    await store.refresh()
                }
            }
        } message: {
            Text("该设备会从当前账户或配对列表中移除。")
        }
    }

    @ViewBuilder private func deviceRow(_ device: [String: Any], current: Bool, accountDevice: Bool) -> some View {
        let model = device["model"] as? String ?? device["platform"] as? String ?? "设备"
        let online = (device["online"] as? Bool) ?? current
        SettingsRow(
            device["name"] as? String ?? "设备",
            subtitle: "\(model) · \(relative(device))",
            icon: accountDevice ? "desktopcomputer" : "iphone",
            boxedIcon: true
        ) {
            HStack(spacing: 10) {
                if current {
                    Text("本机")
                        .font(.system(size: 10.5, weight: .medium))
                        .foregroundStyle(.secondary)
                        .padding(.horizontal, 7)
                        .padding(.vertical, 2.5)
                        .background(Color.primary.opacity(0.08), in: Capsule())
                }
                Circle()
                    .fill(online ? Color.green : Color.secondary.opacity(0.4))
                    .frame(width: 8, height: 8)
                if !current {
                    Menu {
                        Button("移除此设备", role: .destructive) {
                            selectedDevice = device
                            selectedIsAccountDevice = accountDevice
                            removeDevice = true
                        }
                    } label: {
                        Image(systemName: "ellipsis")
                            .font(.system(size: 13, weight: .medium))
                            .foregroundStyle(.secondary)
                            .frame(width: 24, height: 24)
                            .contentShape(Rectangle())
                    }
                    .menuStyle(.borderlessButton)
                    .menuIndicator(.hidden)
                    .fixedSize()
                }
            }
        }
    }

    private func relative(_ device: [String: Any]) -> String {
        let raw = device["lastSeenMs"] as? Double ?? device["last_seen_ms"] as? Double ?? device["lastSeenAt"] as? Double ?? 0
        guard raw > 0 else { return "最近未连接" }
        return Date(timeIntervalSince1970: raw / 1000).formatted(.relative(presentation: .named))
    }

    private func mergedDesktopStatus(_ device: [String: Any]) -> [String: Any] {
        let id = device["id"] as? String ?? ""
        guard let status = store.accountDesktops.first(where: { $0["deviceId"] as? String == id }) else { return device }
        var merged = device
        merged["online"] = status["online"]
        return merged
    }
}
