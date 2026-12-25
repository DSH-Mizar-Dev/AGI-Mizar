import SwiftUI

@available(macOS 13.0, *)
public struct SettingsDivider: View {
    @Environment(\.colorScheme) private var colorScheme
    public let inset: CGFloat
    public init(inset: CGFloat = 0) { self.inset = inset }
    public var body: some View {
        Rectangle()
            .fill(colorScheme == .dark ? Color.white.opacity(0.08) : Color.black.opacity(0.06))
            .frame(height: 0.5)
            .padding(.leading, inset)
    }
}

@available(macOS 13.0, *)
public struct AvatarBadge: View {
    public let name: String
    public let size: CGFloat
    public init(name: String, size: CGFloat = 36) { self.name = name; self.size = size }
    public var body: some View {
        Circle()
            .fill(
                LinearGradient(
                    colors: [
                        Color(red: 0.22, green: 0.74, blue: 0.98),
                        Color(red: 0.22, green: 0.44, blue: 0.96),
                    ],
                    startPoint: .topLeading,
                    endPoint: .bottomTrailing
                )
            )
            .overlay(
                Text(String(name.prefix(1)).uppercased())
                    .font(.system(size: size * 0.42, weight: .semibold, design: .rounded))
                    .foregroundStyle(.white)
            )
            .frame(width: size, height: size)
    }
}

@available(macOS 13.0, *)
public struct ErrorBanner: View {
    public let message: String
    public init(message: String) { self.message = message }
    public var body: some View {
        Label(message, systemImage: "exclamationmark.triangle.fill")
            .font(.system(size: 12))
            .foregroundStyle(.orange)
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(10)
            .background(.orange.opacity(0.11), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
    }
}

@available(macOS 13.0, *)
public struct FlowTags: View {
    @Environment(\.colorScheme) private var colorScheme
    public let items: [String]
    public let remove: (String) -> Void
    public init(items: [String], remove: @escaping (String) -> Void) { self.items = items; self.remove = remove }
    public var body: some View {
        HStack(spacing: 8) {
            ForEach(items, id: \.self) { item in
                HStack(spacing: 5) {
                    Text(item)
                        .font(.system(size: 11.5, weight: .medium))
                        .lineLimit(1)
                    Button { remove(item) } label: {
                        Image(systemName: "xmark")
                            .font(.system(size: 9, weight: .bold))
                            .foregroundStyle(.secondary)
                    }
                    .buttonStyle(.plain)
                }
                .padding(.horizontal, 9)
                .padding(.vertical, 4)
                .background(
                    colorScheme == .dark ? Color.white.opacity(0.08) : Color.black.opacity(0.06),
                    in: Capsule()
                )
            }
            Spacer(minLength: 0)
        }
        .padding(.vertical, 8)
    }
}
