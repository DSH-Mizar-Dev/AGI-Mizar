// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "MizarSettingsMac",
    platforms: [.macOS(.v12)],
    products: [
        .library(name: "MizarSettingsMac", type: .static, targets: ["MizarSettingsMac"]),
        .executable(name: "MizarSettingsSnapshot", targets: ["MizarSettingsSnapshot"]),
    ],
    targets: [
        .target(
            name: "MizarSettingsMac",
            path: "Sources/MizarSettingsMac"
        ),
        .executableTarget(
            name: "MizarSettingsSnapshot",
            dependencies: ["MizarSettingsMac"],
            path: "Sources/MizarSettingsSnapshot"
        ),
        .testTarget(
            name: "MizarSettingsMacTests",
            dependencies: ["MizarSettingsMac"],
            path: "Tests/MizarSettingsMacTests"
        ),
    ]
)
