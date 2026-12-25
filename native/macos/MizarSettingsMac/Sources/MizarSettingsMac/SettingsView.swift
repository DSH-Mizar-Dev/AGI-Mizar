import AppKit
import SwiftUI

@available(macOS 13.0, *)
public struct MizarSettingsView: View {
    @ObservedObject public var store: SettingsStore
    public let style: MacOSSettingsStyle
    public let fixedPhase: Double?
    @Environment(\.colorScheme) private var colorScheme
    @State private var search = ""
    @State private var history: SettingsHistory
    @State private var compactTitle = false
    @FocusState private var searchFocused: Bool

    public init(store: SettingsStore, style: MacOSSettingsStyle, fixedPhase: Double? = nil) {
        self.store = store
        self.style = style
        self.fixedPhase = fixedPhase
        self._history = State(initialValue: SettingsHistory(initial: store.selectedTab))
    }

    private var groups: [[SettingsTab]] {
        [
            [.server, .devices, .approval],
            [.appearance, .startup],
            [.privacy, .about],
        ]
    }

    private var visibleTabs: [SettingsTab] {
        SettingsTab.allCases.filter { SettingsSearch.matches($0, query: search) }
    }

    public var body: some View {
        HStack(spacing: 0) {
            sidebarColumn
            detailColumn
        }
        .frame(minWidth: 720, minHeight: 520)
        .ignoresSafeArea(.container, edges: .top)
        .task {
            if !store.isSnapshotMock { await store.refresh() }
        }
        .onChange(of: store.selectedTab) { next in
            if history.current != next { history.navigate(next) }
            compactTitle = false
        }
        .onReceive(NotificationCenter.default.publisher(for: .settingsNavigate)) { note in
            if let tab = note.object as? SettingsTab { store.selectedTab = tab }
        }
        .onChange(of: store.theme) { theme in
            applyWindowAppearance(theme)
        }
        .onAppear { applyWindowAppearance(store.theme) }
        .background {
            Button("") { searchFocused = true }.keyboardShortcut("f", modifiers: .command).hidden()
        }
    }

    private var sidebarColumn: some View {
        sidebar
            .frame(width: 218)
            .frame(maxHeight: .infinity)
            .background { sidebarBackdrop.ignoresSafeArea(.all, edges: .top) }
            .overlay(alignment: .trailing) {
                Rectangle()
                    .fill(
                        style == .sequoia15
                            ? Color(nsColor: .separatorColor)
                            : Color.primary.opacity(colorScheme == .dark ? 0.08 : 0.07)
                    )
                    .frame(width: style == .sequoia15 ? 1 : 0.5)
                    .ignoresSafeArea(.all, edges: .top)
            }
    }

    @ViewBuilder private var sidebarBackdrop: some View {
        ZStack {
            NativeSidebarEffect()
            if style == .tahoe26 {
                (colorScheme == .dark
                    ? Color(red: 33 / 255, green: 33 / 255, blue: 36 / 255).opacity(0.92)
                    : Color(red: 238 / 255, green: 238 / 255, blue: 240 / 255).opacity(0.90))
            } else {
                (colorScheme == .dark
                    ? Color(red: 36 / 255, green: 36 / 255, blue: 38 / 255).opacity(0.94)
                    : Color(red: 235 / 255, green: 235 / 255, blue: 238 / 255).opacity(0.92))
            }
        }
    }

    private var detailColumn: some View {
        detail
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .background(detailCanvas.ignoresSafeArea(.all, edges: .top))
    }

    private var sidebar: some View {
        VStack(alignment: .leading, spacing: 8) {
            searchField
            accountRow
            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    ForEach(Array(groups.enumerated()), id: \.offset) { _, group in
                        let items = group.filter { visibleTabs.contains($0) }
                        if !items.isEmpty {
                            VStack(spacing: 2) {
                                ForEach(items) { tab in
                                    sidebarRow(tab)
                                }
                            }
                        }
                    }
                    if visibleTabs.isEmpty {
                        Text("无匹配项")
                            .font(.system(size: 12))
                            .foregroundStyle(.secondary)
                            .frame(maxWidth: .infinity, alignment: .center)
                            .padding(.top, 20)
                    }
                }
                .padding(.top, 4)
                .padding(.bottom, 12)
            }
            .scrollIndicators(.hidden)
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 10)
        .padding(.top, 42)
        .padding(.bottom, 10)
    }

    private var searchField: some View {
        HStack(spacing: 6) {
            Image(systemName: "magnifyingglass")
                .font(.system(size: 12, weight: .medium))
                .foregroundStyle(.secondary)
            TextField("搜索", text: $search)
                .textFieldStyle(.plain)
                .font(.system(size: 12.5))
                .focused($searchFocused)
            if !search.isEmpty {
                Button { search = "" } label: {
                    Image(systemName: "xmark.circle.fill")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                }
                .buttonStyle(.plain)
            }
        }
        .padding(.horizontal, 10)
        .frame(height: 28)
        .background(
            searchFill,
            in: style == .tahoe26
                ? AnyShape(Capsule())
                : AnyShape(RoundedRectangle(cornerRadius: 6.5, style: .continuous))
        )
        .overlay {
            if style == .tahoe26 {
                Capsule().strokeBorder(
                    colorScheme == .dark ? Color.white.opacity(0.09) : Color.black.opacity(0.08),
                    lineWidth: 0.5
                )
            } else {
                RoundedRectangle(cornerRadius: 6.5, style: .continuous)
                    .strokeBorder(Color(nsColor: .separatorColor), lineWidth: 0.75)
            }
        }
        .padding(.bottom, 2)
    }

    private var accountRow: some View {
        let isSelected = store.selectedTab == .account
        let username = store.accountUser?["username"] as? String ?? "AGI Mizar"
        let subtitle: String = {
            guard let user = store.accountUser else { return "登录以同步设备" }
            let plan = (user["plan"] as? String) == "paid" ? "付费账户" : "免费账户"
            return "\(plan) · \(store.serverConnected ? "已连接" : "未连接")"
        }()
        return Button { select(.account) } label: {
            HStack(spacing: 10) {
                AvatarBadge(name: username, size: 36)
                VStack(alignment: .leading, spacing: 1.5) {
                    Text(username)
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(isSelected ? selectionForeground : Color.primary)
                        .lineLimit(1)
                    Text(subtitle)
                        .font(.system(size: 11))
                        .foregroundStyle(isSelected ? selectionForeground.opacity(0.84) : Color.secondary)
                        .lineLimit(1)
                }
                Spacer(minLength: 0)
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 6)
            .frame(maxWidth: .infinity, minHeight: 48)
            .background(
                isSelected ? activeSelection : Color.clear,
                in: RoundedRectangle(cornerRadius: style == .tahoe26 ? 10 : 6, style: .continuous)
            )
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .help("账户")
    }

    private func sidebarRow(_ tab: SettingsTab) -> some View {
        let isSelected = store.selectedTab == tab
        return Button { select(tab) } label: {
            HStack(spacing: 9) {
                SidebarGlyphBadge(symbol: symbol(tab), colors: badgeGradient(tab), size: 20, cornerRadius: 5.5)
                Text(tab.title)
                    .font(.system(size: 13, weight: isSelected ? .medium : .regular))
                    .foregroundStyle(isSelected ? selectionForeground : Color.primary)
                    .lineLimit(1)
                Spacer(minLength: 0)
            }
            .padding(.horizontal, 8)
            .frame(height: 30)
            .background(
                isSelected ? activeSelection : Color.clear,
                in: RoundedRectangle(cornerRadius: style == .tahoe26 ? 8 : 6, style: .continuous)
            )
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .help(tab.title)
    }

    private var detail: some View {
        VStack(spacing: 0) {
            HStack(spacing: 12) {
                SettingsHistoryControls(history: $history, style: style)
                if style == .sequoia15 {
                    Text(store.selectedTab.title)
                        .font(.system(size: 15, weight: .semibold))
                        .foregroundStyle(.primary)
                } else {
                    Text(store.selectedTab.title)
                        .font(.system(size: 14, weight: .semibold))
                        .foregroundStyle(.primary)
                        .opacity(compactTitle ? 1 : 0)
                        .animation(.easeInOut(duration: 0.18), value: compactTitle)
                }
                Spacer()
                if store.busy { ProgressView().controlSize(.small) }
            }
            .padding(.horizontal, 20)
            .padding(.top, 12)
            .padding(.bottom, 10)
            .background(
                style == .tahoe26
                    ? Color.clear
                    : detailCanvas.opacity(0.95)
            )
            .overlay(alignment: .bottom) {
                if style == .sequoia15 {
                    Rectangle()
                        .fill(Color(nsColor: .separatorColor).opacity(0.8))
                        .frame(height: 0.75)
                }
            }

            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    GeometryReader { proxy in
                        Color.clear.preference(
                            key: DetailScrollKey.self,
                            value: proxy.frame(in: .named("settings-detail-scroll")).minY
                        )
                    }
                    .frame(height: 0)
                    selectedTabView
                }
                .padding(.horizontal, 26)
                .padding(.top, style == .tahoe26 ? 6 : 16)
                .padding(.bottom, 28)
                .frame(maxWidth: .infinity, alignment: .leading)
            }
            .coordinateSpace(name: "settings-detail-scroll")
            .onPreferenceChange(DetailScrollKey.self) { compactTitle = $0 < -72 }
            #if compiler(>=6.2)
            .applyTahoeScrollEdge(style: style)
            #endif
        }
    }

    @ViewBuilder private var selectedTabView: some View {
        switch store.selectedTab {
        case .account: AccountTab(store: store, style: style)
        case .server: ServerTab(store: store, style: style, fixedPhase: fixedPhase)
        case .devices: DevicesTab(store: store, style: style, fixedPhase: fixedPhase)
        case .approval: ApprovalModelTab(store: store, style: style, fixedPhase: fixedPhase)
        case .appearance: AppearanceTab(store: store, style: style, fixedPhase: fixedPhase)
        case .startup: StartupTab(store: store, style: style, fixedPhase: fixedPhase)
        case .privacy: PrivacyTab(store: store, style: style, fixedPhase: fixedPhase)
        case .about: AboutTab(store: store, style: style, fixedPhase: fixedPhase)
        }
    }

    private var detailCanvas: Color {
        if style == .tahoe26 {
            return colorScheme == .dark
                ? Color(red: 28 / 255, green: 28 / 255, blue: 30 / 255)
                : Color.white
        }
        return colorScheme == .dark
            ? Color(red: 30 / 255, green: 30 / 255, blue: 33 / 255)
            : Color(red: 244 / 255, green: 244 / 255, blue: 246 / 255)
    }

    private var searchFill: Color {
        if style == .tahoe26 {
            return colorScheme == .dark ? Color.white.opacity(0.085) : Color.black.opacity(0.055)
        }
        return colorScheme == .dark ? Color.white.opacity(0.07) : Color.white.opacity(0.88)
    }

    private var activeSelection: Color {
        if store.accent == .mizar {
            return colorScheme == .dark
                ? Color(red: 10 / 255, green: 132 / 255, blue: 1.0)
                : Color(red: 0 / 255, green: 122 / 255, blue: 1.0)
        }
        return colorScheme == .dark ? store.accent.darkColor() : store.accent.lightColor()
    }

    private var selectionForeground: Color {
        if colorScheme == .dark && store.accent != .mizar {
            return Color(red: 16 / 255, green: 18 / 255, blue: 24 / 255)
        }
        return .white
    }

    private func select(_ tab: SettingsTab) {
        guard tab != store.selectedTab else { return }
        history.navigate(tab)
        store.selectedTab = tab
    }

    private func applyWindowAppearance(_ theme: String) {
        let appearance: NSAppearance?
        if theme == "system" {
            appearance = nil
        } else {
            appearance = NSAppearance(named: theme == "dark" || theme == "oled" ? .darkAqua : .aqua)
        }
        NSApp.keyWindow?.appearance = appearance
    }

    private func symbol(_ tab: SettingsTab) -> String {
        switch tab {
        case .account: "person.crop.circle.fill"
        case .server: "server.rack"
        case .devices: "laptopcomputer.and.iphone"
        case .approval: "brain.head.profile"
        case .appearance: "paintpalette.fill"
        case .startup: "macwindow.on.rectangle"
        case .privacy: "hand.raised.fill"
        case .about: "info.circle.fill"
        }
    }

    private func badgeGradient(_ tab: SettingsTab) -> [Color] {
        switch tab {
        case .account: [Color(red: 0.20, green: 0.65, blue: 1.0), Color(red: 0.0, green: 0.48, blue: 1.0)]
        case .server: [Color(red: 0.44, green: 0.45, blue: 0.98), Color(red: 0.34, green: 0.34, blue: 0.84)]
        case .devices: [Color(red: 0.25, green: 0.84, blue: 0.42), Color(red: 0.14, green: 0.70, blue: 0.30)]
        case .approval: [Color(red: 0.72, green: 0.42, blue: 0.98), Color(red: 0.58, green: 0.26, blue: 0.86)]
        case .appearance: [Color(red: 0.20, green: 0.64, blue: 1.0), Color(red: 0.0, green: 0.48, blue: 1.0)]
        case .startup: [Color(red: 1.0, green: 0.68, blue: 0.16), Color(red: 0.98, green: 0.46, blue: 0.06)]
        case .privacy: [Color(red: 0.24, green: 0.76, blue: 0.98), Color(red: 0.08, green: 0.56, blue: 0.88)]
        case .about: [Color(red: 0.58, green: 0.60, blue: 0.64), Color(red: 0.44, green: 0.46, blue: 0.50)]
        }
    }
}

@available(macOS 13.0, *)
public struct SidebarGlyphBadge: View {
    public let symbol: String
    public let colors: [Color]
    public let size: CGFloat
    public let cornerRadius: CGFloat

    public init(symbol: String, colors: [Color], size: CGFloat = 20, cornerRadius: CGFloat = 5.5) {
        self.symbol = symbol
        self.colors = colors
        self.size = size
        self.cornerRadius = cornerRadius
    }

    public var body: some View {
        ZStack {
            RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
                .fill(LinearGradient(colors: colors, startPoint: .top, endPoint: .bottom))
                .overlay(
                    RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
                        .strokeBorder(
                            LinearGradient(
                                colors: [.white.opacity(0.35), .clear],
                                startPoint: .top,
                                endPoint: .bottom
                            ),
                            lineWidth: 0.75
                        )
                )
            Image(systemName: symbol)
                .font(.system(size: size * 0.52, weight: .semibold))
                .foregroundStyle(.white)
        }
        .frame(width: size, height: size)
        .shadow(color: (colors.last ?? .black).opacity(0.20), radius: size >= 32 ? 6 : 1.5, x: 0, y: size >= 32 ? 3 : 0.75)
    }
}

@available(macOS 13.0, *)
private struct DetailScrollKey: PreferenceKey {
    static let defaultValue: CGFloat = 0
    static func reduce(value: inout CGFloat, nextValue: () -> CGFloat) { value = nextValue() }
}

#if compiler(>=6.2)
@available(macOS 13.0, *)
private extension View {
    @ViewBuilder
    func applyTahoeScrollEdge(style: MacOSSettingsStyle) -> some View {
        if #available(macOS 26.0, *), style == .tahoe26 {
            self.scrollEdgeEffectStyle(.soft, for: .top)
        } else {
            self
        }
    }
}
#endif
