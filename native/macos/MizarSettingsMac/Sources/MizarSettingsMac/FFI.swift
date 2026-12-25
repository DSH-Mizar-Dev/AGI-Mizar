import AppKit
import SwiftUI

@MainActor
private final class SettingsController {
    static let shared = SettingsController()
    var windowController: NSWindowController?
    var store: SettingsStore?
    var windowDelegate: SettingsWindowDelegate?

    func open(baseURL: URL, token: String, tab: SettingsTab?, theme: String, accent: String) {
        let style = MacOSSettingsStyle.resolve()

        if let controller = windowController, let window = controller.window {
            window.makeKeyAndOrderFront(nil)
            if let store {
                store.baseURL = baseURL
                store.token = token
                store.theme = ["system", "light", "dark", "oled"].contains(theme) ? theme : "system"
                store.accent = AccentName(rawValue: accent) ?? .mizar
                if let tab { storeSyncSelection(store: store, tab: tab) }
            }
            applyAppearance(theme, to: window)
            return
        }

        if #available(macOS 13.0, *) {
            let store = SettingsStore(baseURL: baseURL, token: token, tab: tab, theme: theme, accent: accent)
            self.store = store
            let view = MizarSettingsView(store: store, style: style)
            let window = NSWindow(contentViewController: NSHostingController(rootView: view))
            window.title = "设置"
            window.minSize = NSSize(width: 720, height: 520)
            window.setContentSize(NSSize(width: 840, height: 640))
            window.styleMask = [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView]
            window.titlebarAppearsTransparent = true
            window.titleVisibility = .hidden
            window.toolbarStyle = .unified
            window.appearance = appearance(theme)
            if style == .sequoia15 {
                window.backgroundColor = NSColor.windowBackgroundColor
            }
            let controller = NSWindowController(window: window)
            let delegate = SettingsWindowDelegate { [weak self] in
                self?.store?.disconnect()
                self?.windowController = nil
                self?.store = nil
                self?.windowDelegate = nil
            }
            window.delegate = delegate
            windowDelegate = delegate
            windowController = controller
            controller.showWindow(nil)
            window.makeKeyAndOrderFront(nil)
        } else {
            return
        }
    }

    func storeSyncSelection(store: SettingsStore, tab: SettingsTab) {
        store.selectedTab = tab
    }

    func closeIfFocused() -> Bool {
        guard let window = windowController?.window, window.isKeyWindow else { return false }
        window.close()
        windowController = nil
        return true
    }

    func close() {
        store?.disconnect()
        windowController?.close()
        windowController = nil
        store = nil
        windowDelegate = nil
    }

    func syncAppearance(theme: String, accent: String) {
        guard let store else { return }
        if ["system", "light", "dark", "oled"].contains(theme) {
            store.theme = theme
            if let window = windowController?.window { applyAppearance(theme, to: window) }
        }
        if let accent = AccentName(rawValue: accent) { store.accent = accent }
    }

    private func appearance(_ theme: String) -> NSAppearance? {
        switch theme {
        case "dark", "oled": NSAppearance(named: .darkAqua)
        case "light": NSAppearance(named: .aqua)
        default: nil
        }
    }

    private func applyAppearance(_ theme: String, to window: NSWindow) {
        window.appearance = appearance(theme)
    }
}

@MainActor
private final class SettingsWindowDelegate: NSObject, NSWindowDelegate {
    private let onClose: () -> Void
    init(onClose: @escaping () -> Void) { self.onClose = onClose }
    func windowWillClose(_ notification: Notification) { onClose() }
}

@_cdecl("mizar_settings_is_supported")
public func mizarSettingsIsSupported() -> Bool {
    if #available(macOS 13.0, *) { return true }
    return false
}

@_cdecl("mizar_settings_open")
public func mizarSettingsOpen(
    baseUrl: UnsafePointer<CChar>,
    token: UnsafePointer<CChar>,
    tab: UnsafePointer<CChar>?,
    theme: UnsafePointer<CChar>,
    accent: UnsafePointer<CChar>
) -> Bool {
    guard #available(macOS 13.0, *) else { return false }
    let baseText = String(cString: baseUrl)
    let tokenText = String(cString: token)
    let tabText = tab.map { String(cString: $0) }.flatMap(SettingsTab.init(rawValue:))
    let themeText = String(cString: theme)
    let accentText = String(cString: accent)
    guard let url = URL(string: baseText) else { return false }
    return MainActor.assumeIsolated {
        SettingsController.shared.open(baseURL: url, token: tokenText, tab: tabText, theme: themeText, accent: accentText)
        return true
    }
}

@_cdecl("mizar_settings_close_if_focused")
public func mizarSettingsCloseIfFocused() -> Bool {
    MainActor.assumeIsolated { SettingsController.shared.closeIfFocused() }
}

@_cdecl("mizar_settings_close")
public func mizarSettingsClose() {
    MainActor.assumeIsolated { SettingsController.shared.close() }
}

@_cdecl("mizar_settings_sync_appearance")
public func mizarSettingsSyncAppearance(theme: UnsafePointer<CChar>, accent: UnsafePointer<CChar>) {
    let themeText = String(cString: theme)
    let accentText = String(cString: accent)
    MainActor.assumeIsolated { SettingsController.shared.syncAppearance(theme: themeText, accent: accentText) }
}
