import XCTest
@testable import MizarSettingsMac

final class MizarSettingsMacTests: XCTestCase {
    func testSearchMatchingAliases() {
        XCTAssertTrue(SettingsSearch.matches(.appearance, query: "深色"))
        XCTAssertTrue(SettingsSearch.matches(.approval, query: "mizarllm"))
        XCTAssertFalse(SettingsSearch.matches(.server, query: "隐私"))
        let aliases: [(SettingsTab, String)] = [
            (.account, "subscription"), (.server, "self-hosted"), (.devices, "phone"),
            (.approval, "cloud"), (.appearance, "theme"), (.startup, "tray"),
            (.privacy, "exclude"), (.about, "developer"),
        ]
        for (tab, query) in aliases {
            XCTAssertTrue(SettingsSearch.matches(tab, query: query), "\(query) should match \(tab)")
        }
    }

    func testHistoryStack() {
        var history = SettingsHistory(initial: .account)
        history.navigate(.appearance)
        history.navigate(.privacy)
        XCTAssertTrue(history.goBack())
        XCTAssertEqual(history.current, .appearance)
        XCTAssertTrue(history.goForward())
        XCTAssertEqual(history.current, .privacy)
    }

    func testKernelJSONDecoding() throws {
        let preferences = try JSONDecoder().decode(PreferencesResponse.self, from: Data(#"{"theme":"dark","accent":"emerald"}"#.utf8))
        XCTAssertEqual(preferences.theme, "dark")
        XCTAssertEqual(preferences.accent, "emerald")
        let shell = try JSONDecoder().decode(ShellSettingsResponse.self, from: Data(#"{"launch_at_login":true,"show_dock_icon":false,"tray_menu_only":true,"available":true}"#.utf8))
        XCTAssertTrue(shell.launch_at_login)
        XCTAssertFalse(shell.show_dock_icon)
    }

    @MainActor
    func testSnapshotMockUsesOfflineRepresentativeState() {
        let store = SettingsStore.snapshotMock(tab: .devices, theme: "dark", accent: "indigo")
        XCTAssertTrue(store.isSnapshotMock)
        XCTAssertEqual(store.version, "0.3.2")
        XCTAssertEqual(store.accountUser?["username"] as? String, "shirazu")
        XCTAssertEqual(store.devices.count, 1)
        XCTAssertEqual(store.accountDesktops.count, 2)
        XCTAssertTrue(store.datasetEnabled)
    }

    func testStyleResolution() {
        XCTAssertEqual(MacOSSettingsStyle.resolve(environment: ["MIZAR_MACOS_SETTINGS_STYLE": "15"]), .sequoia15)
        XCTAssertEqual(MacOSSettingsStyle.resolve(environment: ["MIZAR_MACOS_SETTINGS_STYLE": "26"]), .tahoe26)
    }

    func testAccentPaletteTokens() {
        XCTAssertEqual(AccentName.allCases.count, 5)
        XCTAssertEqual(AccentName.mizar.rawValue, "mizar")
        XCTAssertEqual(AccentName.graphite.rawValue, "graphite")
    }
}
