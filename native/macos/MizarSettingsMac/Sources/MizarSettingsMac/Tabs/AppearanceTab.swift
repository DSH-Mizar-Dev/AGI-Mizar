import SwiftUI

@available(macOS 13.0, *)
public struct AppearanceTab: View {
    @ObservedObject public var store: SettingsStore
    public let style: MacOSSettingsStyle
    public let fixedPhase: Double?
    @Environment(\.colorScheme) private var colorScheme
    @Namespace private var accentSelection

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
            AppearanceDemoCard(theme: store.theme, accent: store.accent, style: style, fixedPhase: fixedPhase)

            SettingsCardGroup("主题", style: style) {
                HStack(spacing: 10) {
                    themeTile("system", title: "跟随系统", symbol: "circle.lefthalf.filled")
                    themeTile("light", title: "浅色", symbol: "sun.max")
                    themeTile("dark", title: "深色", symbol: "moon")
                }
                .padding(.vertical, 12)
            }

            SettingsCardGroup("强调色", style: style) {
                HStack(spacing: 0) {
                    ForEach(AccentName.allCases) { item in
                        let selected = store.accent == item
                        let swatch = colorScheme == .dark ? item.darkColor() : item.lightColor()
                        Button {
                            Task { await store.setAccent(item) }
                        } label: {
                            VStack(spacing: 7) {
                                ZStack {
                                    if selected {
                                        Circle()
                                            .strokeBorder(swatch, lineWidth: 2)
                                            .frame(width: 36, height: 36)
                                            .matchedGeometryEffect(id: "accent-ring", in: accentSelection)
                                    } else {
                                        Color.clear.frame(width: 36, height: 36)
                                    }
                                    Circle()
                                        .fill(swatch)
                                        .frame(width: 26, height: 26)
                                        .overlay(
                                            Circle().strokeBorder(
                                                colorScheme == .dark ? Color.white.opacity(0.14) : Color.black.opacity(0.10),
                                                lineWidth: 0.75
                                            )
                                        )
                                        .overlay {
                                            if selected {
                                                Image(systemName: "checkmark")
                                                    .font(.system(size: 11, weight: .bold))
                                                    .foregroundStyle(
                                                        colorScheme == .dark
                                                            ? Color(red: 16 / 255, green: 18 / 255, blue: 24 / 255)
                                                            : .white
                                                    )
                                            }
                                        }
                                }
                                Text(item.title)
                                    .font(.system(size: 11.5))
                                    .foregroundStyle(selected ? .primary : .secondary)
                            }
                            .frame(maxWidth: .infinity)
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel(item.title)
                    }
                }
                .padding(.vertical, 12)
                .animation(.spring(response: 0.30, dampingFraction: 0.76), value: store.accent)
            }

            if let error = store.errorMessage { ErrorBanner(message: error) }
        }
    }

    private func themeTile(_ value: String, title: String, symbol: String) -> some View {
        let selected = store.theme == value
        return Button {
            Task { await store.setTheme(value) }
        } label: {
            VStack(spacing: 9) {
                ThemePreviewThumbnail(mode: value, accent: accentTint)
                    .frame(height: 68)
                    .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: 8, style: .continuous)
                            .strokeBorder(
                                colorScheme == .dark ? Color.white.opacity(0.12) : Color.black.opacity(0.10),
                                lineWidth: 0.75
                            )
                    )

                HStack(spacing: 5) {
                    Image(systemName: symbol)
                        .font(.system(size: 11.5, weight: .medium))
                    Text(title)
                        .font(.system(size: 12.5, weight: selected ? .medium : .regular))
                }
                .foregroundStyle(.primary)

                Image(systemName: selected ? "checkmark.circle.fill" : "circle")
                    .font(.system(size: 14, weight: .medium))
                    .foregroundStyle(selected ? accentTint : Color.secondary.opacity(0.45))
            }
            .padding(10)
            .frame(maxWidth: .infinity)
            .background(
                colorScheme == .dark ? Color.white.opacity(0.035) : Color.white.opacity(0.75),
                in: RoundedRectangle(cornerRadius: 10, style: .continuous)
            )
            .overlay(
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .strokeBorder(
                        selected ? accentTint : (colorScheme == .dark ? Color.white.opacity(0.09) : Color.black.opacity(0.07)),
                        lineWidth: selected ? 1.75 : 0.75
                    )
            )
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }
}

@available(macOS 13.0, *)
private struct ThemePreviewThumbnail: View {
    let mode: String
    let accent: Color

    var body: some View {
        GeometryReader { proxy in
            if mode == "system" {
                HStack(spacing: 0) {
                    miniPane(dark: false)
                        .frame(width: proxy.size.width * 0.5)
                        .clipped()
                    miniPane(dark: true)
                        .frame(width: proxy.size.width * 0.5)
                        .clipped()
                }
            } else {
                miniPane(dark: mode == "dark")
            }
        }
    }

    private func miniPane(dark: Bool) -> some View {
        let canvas = dark ? Color(red: 28 / 255, green: 28 / 255, blue: 30 / 255) : Color.white
        let sidebar = dark ? Color(red: 38 / 255, green: 38 / 255, blue: 42 / 255) : Color(red: 236 / 255, green: 236 / 255, blue: 239 / 255)
        let card = dark ? Color(red: 48 / 255, green: 48 / 255, blue: 52 / 255) : Color(red: 242 / 255, green: 242 / 255, blue: 245 / 255)
        let bar = dark ? Color.white.opacity(0.16) : Color.black.opacity(0.10)

        return ZStack(alignment: .leading) {
            canvas
            HStack(spacing: 0) {
                VStack(alignment: .leading, spacing: 5) {
                    Capsule().fill(bar).frame(width: 24, height: 3.5)
                    Capsule().fill(accent.opacity(0.85)).frame(width: 26, height: 4)
                    Capsule().fill(bar).frame(width: 20, height: 3.5)
                    Spacer()
                }
                .padding(.top, 10)
                .padding(.horizontal, 7)
                .frame(width: 42)
                .frame(maxHeight: .infinity)
                .background(sidebar)

                VStack(alignment: .leading, spacing: 6) {
                    RoundedRectangle(cornerRadius: 4, style: .continuous)
                        .fill(card)
                        .frame(height: 16)
                    HStack(spacing: 5) {
                        RoundedRectangle(cornerRadius: 4, style: .continuous).fill(card).frame(height: 22)
                        RoundedRectangle(cornerRadius: 4, style: .continuous).fill(card).frame(height: 22)
                    }
                    Spacer()
                }
                .padding(8)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
    }
}
