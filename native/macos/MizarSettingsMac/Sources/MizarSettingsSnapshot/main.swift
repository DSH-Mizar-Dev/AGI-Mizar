import AppKit
import SwiftUI
import MizarSettingsMac

@main
struct MizarSettingsSnapshot {
    static func main() {
        let args = CommandLine.arguments
        func flag(_ name: String, fallback: String) -> String {
            guard let index = args.firstIndex(of: name), args.indices.contains(index + 1) else { return fallback }
            return args[index + 1]
        }

        let styleArg = flag("--style", fallback: "15")
        let theme = flag("--theme", fallback: "light")
        let accentArg = flag("--accent", fallback: "mizar")
        let tabArg = flag("--tab", fallback: "appearance")
        let phaseArg = Double(flag("--phase", fallback: "0.42")) ?? 0.42
        let out = flag("--out", fallback: "/tmp/mizar-settings.png")

        guard #available(macOS 13.0, *) else {
            fputs("snapshot requires macOS 13 or newer\n", stderr)
            exit(2)
        }

        let app = NSApplication.shared
        app.setActivationPolicy(.accessory)

        let style: MacOSSettingsStyle = styleArg == "26" ? .tahoe26 : .sequoia15
        let tab = SettingsTab(rawValue: tabArg) ?? .appearance
        let store = SettingsStore.snapshotMock(tab: tab, theme: theme, accent: accentArg)
        let width: CGFloat = 840
        let height: CGFloat = 640
        let scale: CGFloat = 2
        let rootView = MizarSettingsView(store: store, style: style, fixedPhase: phaseArg)

        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: width, height: height),
            styleMask: [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView],
            backing: .buffered,
            defer: false
        )
        window.titleVisibility = .hidden
        window.titlebarAppearsTransparent = true
        window.toolbarStyle = .unified
        window.isOpaque = true
        let hostingView = NSHostingView(rootView: rootView)
        hostingView.frame = NSRect(x: 0, y: 0, width: width, height: height)
        window.contentView = hostingView
        window.appearance = theme == "dark" ? NSAppearance(named: .darkAqua) : theme == "light" ? NSAppearance(named: .aqua) : nil
        window.orderFrontRegardless()
        window.layoutIfNeeded()
        hostingView.layoutSubtreeIfNeeded()
        RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.25))
        hostingView.layoutSubtreeIfNeeded()

        guard let contentView = window.contentView,
              let rep = NSBitmapImageRep(
                bitmapDataPlanes: nil,
                pixelsWide: Int(width * scale),
                pixelsHigh: Int(height * scale),
                bitsPerSample: 8,
                samplesPerPixel: 4,
                hasAlpha: true,
                isPlanar: false,
                colorSpaceName: .deviceRGB,
                bytesPerRow: 0,
                bitsPerPixel: 0
              ) else {
            fputs("unable to create snapshot bitmap\n", stderr)
            exit(3)
        }
        // Match logical point size to the 840x640 window so 1680x1280 pixels render at true 2x Retina.
        rep.size = NSSize(width: width, height: height)
        contentView.displayIfNeeded()
        contentView.cacheDisplay(in: contentView.bounds, to: rep)

        guard let data = rep.representation(using: .png, properties: [:]) else {
            fputs("unable to encode PNG\n", stderr)
            exit(4)
        }
        let url = URL(fileURLWithPath: out)
        try? FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        do {
            try data.write(to: url)
            print(url.path)
        } catch {
            fputs("unable to write PNG: \(error)\n", stderr)
            exit(5)
        }
        exit(0)
    }
}
