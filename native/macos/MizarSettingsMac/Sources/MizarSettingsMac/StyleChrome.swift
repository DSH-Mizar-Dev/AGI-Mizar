import AppKit
import SwiftUI

public enum MacOSSettingsStyle: String, Sendable {
    case tahoe26
    case sequoia15

    public static func resolve(environment: [String: String] = ProcessInfo.processInfo.environment) -> MacOSSettingsStyle {
        switch environment["MIZAR_MACOS_SETTINGS_STYLE"]?.lowercased() {
        case "15", "sequoia": return .sequoia15
        case "26", "tahoe": return .tahoe26
        default:
            #if compiler(>=6.2)
            if #available(macOS 26.0, *) {
                return .tahoe26
            }
            #endif
            return .sequoia15
        }
    }
}

@available(macOS 13.0, *)
public struct SettingsCardGroup<Content: View>: View {
    @Environment(\.colorScheme) private var colorScheme
    private let title: String?
    private let description: String?
    private let footer: String?
    private let content: Content
    private let style: MacOSSettingsStyle

    public init(
        _ title: String? = nil,
        description: String? = nil,
        footer: String? = nil,
        style: MacOSSettingsStyle,
        @ViewBuilder content: () -> Content
    ) {
        self.title = title
        self.description = description
        self.footer = footer
        self.style = style
        self.content = content()
    }

    public var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if title != nil || description != nil {
                VStack(alignment: .leading, spacing: 2) {
                    if let title {
                        Text(title)
                            .font(.system(size: 12, weight: .semibold))
                            .foregroundStyle(.secondary)
                    }
                    if let description {
                        Text(description)
                            .font(.system(size: 11.5))
                            .foregroundStyle(.secondary)
                    }
                }
                .padding(.horizontal, 8)
            }
            VStack(spacing: 0) { content }
                .padding(.horizontal, 14)
                .background(cardFill, in: RoundedRectangle(cornerRadius: cornerRadius, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
                        .strokeBorder(cardStroke, lineWidth: style == .tahoe26 ? 0.5 : 1)
                )
            if let footer {
                Text(footer)
                    .font(.system(size: 11.5))
                    .foregroundStyle(.secondary)
                    .padding(.horizontal, 8)
                    .padding(.top, 1)
            }
        }
    }

    private var cornerRadius: CGFloat {
        style == .tahoe26 ? 12 : 10
    }

    private var cardFill: Color {
        if style == .tahoe26 {
            return colorScheme == .dark
                ? Color(red: 38 / 255, green: 38 / 255, blue: 41 / 255)
                : Color(red: 245 / 255, green: 245 / 255, blue: 247 / 255)
        }
        return colorScheme == .dark
            ? Color(red: 43 / 255, green: 43 / 255, blue: 46 / 255)
            : Color(red: 236 / 255, green: 236 / 255, blue: 239 / 255).opacity(0.72)
    }

    private var cardStroke: Color {
        if style == .tahoe26 {
            return colorScheme == .dark ? Color.white.opacity(0.08) : Color.black.opacity(0.055)
        }
        return colorScheme == .dark ? Color.white.opacity(0.11) : Color.black.opacity(0.10)
    }
}

@available(macOS 13.0, *)
public struct SettingsRow<Content: View>: View {
    public let title: String
    public let subtitle: String?
    public let icon: String?
    public let boxedIcon: Bool
    @ViewBuilder public let content: Content

    public init(
        _ title: String,
        subtitle: String? = nil,
        icon: String? = nil,
        boxedIcon: Bool = false,
        @ViewBuilder content: () -> Content
    ) {
        self.title = title
        self.subtitle = subtitle
        self.icon = icon
        self.boxedIcon = boxedIcon
        self.content = content()
    }

    public var body: some View {
        HStack(spacing: 11) {
            if let icon {
                if boxedIcon {
                    Image(systemName: icon)
                        .font(.system(size: 13, weight: .medium))
                        .foregroundStyle(.secondary)
                        .frame(width: 28, height: 28)
                        .background(Color.primary.opacity(0.065), in: RoundedRectangle(cornerRadius: 7, style: .continuous))
                } else {
                    Image(systemName: icon)
                        .font(.system(size: 13, weight: .medium))
                        .foregroundStyle(.secondary)
                        .frame(width: 18)
                }
            }
            VStack(alignment: .leading, spacing: 2) {
                Text(title)
                    .font(.system(size: 13))
                    .foregroundStyle(.primary)
                if let subtitle, !subtitle.isEmpty {
                    Text(subtitle)
                        .font(.system(size: 11.5))
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            Spacer(minLength: 12)
            content
        }
        .frame(minHeight: 40)
        .padding(.vertical, 6)
    }
}

@available(macOS 13.0, *)
public struct NativeSidebarEffect: NSViewRepresentable {
    public init() {}
    public func makeNSView(context: Context) -> NSVisualEffectView {
        let view = NSVisualEffectView()
        view.material = .sidebar
        view.blendingMode = .behindWindow
        view.state = .followsWindowActiveState
        return view
    }
    public func updateNSView(_ nsView: NSVisualEffectView, context: Context) {}
}

@available(macOS 13.0, *)
public struct SettingsHistoryControls: View {
    @Environment(\.colorScheme) private var colorScheme
    @Binding public var history: SettingsHistory
    public let style: MacOSSettingsStyle

    public init(history: Binding<SettingsHistory>, style: MacOSSettingsStyle) {
        self._history = history
        self.style = style
    }

    @ViewBuilder public var body: some View {
        if style == .tahoe26 {
            tahoeCapsule
        } else {
            sequoiaSegmented
        }
    }

    @ViewBuilder private var tahoeCapsule: some View {
        #if compiler(>=6.2)
        if #available(macOS 26.0, *) {
            GlassEffectContainer {
                historyButtons
                    .background(
                        Capsule().fill(
                            colorScheme == .dark
                                ? Color.white.opacity(0.06)
                                : Color.white.opacity(0.82)
                        )
                    )
                    .glassEffect(.regular.interactive(), in: .capsule)
                    .overlay(
                        Capsule().strokeBorder(
                            colorScheme == .dark ? Color.white.opacity(0.14) : Color.black.opacity(0.08),
                            lineWidth: 0.5
                        )
                    )
                    .shadow(
                        color: Color.black.opacity(colorScheme == .dark ? 0.28 : 0.07),
                        radius: 4,
                        x: 0,
                        y: 1
                    )
            }
        } else {
            fallbackCapsule
        }
        #else
        fallbackCapsule
        #endif
    }

    private var fallbackCapsule: some View {
        historyButtons
            .background(.regularMaterial, in: Capsule())
            .overlay(
                Capsule().strokeBorder(
                    colorScheme == .dark ? Color.white.opacity(0.14) : Color.black.opacity(0.09),
                    lineWidth: 0.5
                )
            )
            .shadow(color: Color.black.opacity(colorScheme == .dark ? 0.25 : 0.06), radius: 3, x: 0, y: 1)
    }

    private var sequoiaSegmented: some View {
        historyButtons
            .background(
                RoundedRectangle(cornerRadius: 6, style: .continuous)
                    .fill(colorScheme == .dark ? Color.white.opacity(0.07) : Color.white.opacity(0.85))
            )
            .overlay(
                RoundedRectangle(cornerRadius: 6, style: .continuous)
                    .strokeBorder(Color(nsColor: .separatorColor), lineWidth: 0.75)
            )
    }

    private var historyButtons: some View {
        HStack(spacing: 0) {
            Button {
                if history.goBack() {
                    NotificationCenter.default.post(name: .settingsNavigate, object: history.current)
                }
            } label: {
                Image(systemName: "chevron.left")
                    .font(.system(size: 11.5, weight: .semibold))
                    .foregroundStyle(history.back.isEmpty ? Color.secondary.opacity(0.45) : Color.primary)
                    .frame(width: 30, height: 26)
                    .contentShape(Rectangle())
            }
            .disabled(history.back.isEmpty)
            .keyboardShortcut("[", modifiers: .command)
            .accessibilityLabel("后退")

            Rectangle()
                .fill(Color.primary.opacity(colorScheme == .dark ? 0.14 : 0.10))
                .frame(width: 0.75, height: 14)

            Button {
                if history.goForward() {
                    NotificationCenter.default.post(name: .settingsNavigate, object: history.current)
                }
            } label: {
                Image(systemName: "chevron.right")
                    .font(.system(size: 11.5, weight: .semibold))
                    .foregroundStyle(history.forward.isEmpty ? Color.secondary.opacity(0.45) : Color.primary)
                    .frame(width: 30, height: 26)
                    .contentShape(Rectangle())
            }
            .disabled(history.forward.isEmpty)
            .keyboardShortcut("]", modifiers: .command)
            .accessibilityLabel("前进")
        }
        .buttonStyle(.plain)
    }
}

extension Notification.Name {
    static let settingsNavigate = Notification.Name("MizarSettingsNavigate")
}
