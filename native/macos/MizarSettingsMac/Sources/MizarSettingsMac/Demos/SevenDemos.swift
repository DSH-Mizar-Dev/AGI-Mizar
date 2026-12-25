import SwiftUI

@available(macOS 13.0, *)
private struct DemoHeaderCard<Stage: View>: View {
    @Environment(\.colorScheme) private var colorScheme
    let title: String
    let subtitle: String
    let icon: String
    let badgeColors: [Color]
    let style: MacOSSettingsStyle
    @ViewBuilder let stage: Stage

    var body: some View {
        HStack(spacing: 14) {
            SidebarGlyphBadge(symbol: icon, colors: badgeColors, size: 36, cornerRadius: 9)
            VStack(alignment: .leading, spacing: 3) {
                Text(title)
                    .font(.system(size: 15, weight: .semibold))
                    .foregroundStyle(.primary)
                Text(subtitle)
                    .font(.system(size: 12))
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
            }
            Spacer(minLength: 8)
            stage
                .frame(width: 156, height: 92)
                .background(stageFill, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .strokeBorder(stageBorder, lineWidth: 0.5)
                )
                .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 14)
        .background(cardFill, in: RoundedRectangle(cornerRadius: style == .tahoe26 ? 12 : 10, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: style == .tahoe26 ? 12 : 10, style: .continuous)
                .strokeBorder(cardBorder, lineWidth: style == .tahoe26 ? 0.5 : 1)
        )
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

    private var cardBorder: Color {
        if style == .tahoe26 {
            return colorScheme == .dark ? Color.white.opacity(0.08) : Color.black.opacity(0.055)
        }
        return colorScheme == .dark ? Color.white.opacity(0.11) : Color.black.opacity(0.10)
    }

    private var stageFill: Color {
        colorScheme == .dark ? Color.white.opacity(0.035) : Color.black.opacity(0.032)
    }

    private var stageBorder: Color {
        colorScheme == .dark ? Color.white.opacity(0.09) : Color.black.opacity(0.06)
    }
}

@available(macOS 13.0, *)
private func demoPhase(_ date: Date, period: Double = 5.5, fixed: Double?, reduced: Bool) -> Double {
    if let fixed { return min(max(fixed, 0), 1) }
    if reduced { return 0.42 }
    return date.timeIntervalSinceReferenceDate.truncatingRemainder(dividingBy: period) / period
}

private func quadPoint(_ p0: CGPoint, _ c: CGPoint, _ p1: CGPoint, t: CGFloat) -> CGPoint {
    let mt = 1 - t
    let x = mt * mt * p0.x + 2 * mt * t * c.x + t * t * p1.x
    let y = mt * mt * p0.y + 2 * mt * t * c.y + t * t * p1.y
    return CGPoint(x: x, y: y)
}

// MARK: - 1. Appearance

@available(macOS 13.0, *)
public struct AppearanceDemoCard: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.colorScheme) private var colorScheme
    public let theme: String
    public let accent: AccentName
    public let style: MacOSSettingsStyle
    public let fixedPhase: Double?

    public init(
        theme: String = "system",
        accent: AccentName = .mizar,
        style: MacOSSettingsStyle = .tahoe26,
        fixedPhase: Double? = nil
    ) {
        self.theme = theme
        self.accent = accent
        self.style = style
        self.fixedPhase = fixedPhase
    }

    public var body: some View {
        TimelineView(.animation(minimumInterval: 1.0 / 120.0, paused: reduceMotion || fixedPhase != nil)) { context in
            let phase = demoPhase(context.date, period: 6.0, fixed: fixedPhase, reduced: reduceMotion)
            DemoHeaderCard(
                title: "适合此刻的外观",
                subtitle: "主题与强调色会同步到所有窗口。",
                icon: "paintpalette.fill",
                badgeColors: [Color(red: 0.20, green: 0.64, blue: 1.0), Color(red: 0.0, green: 0.48, blue: 1.0)],
                style: style
            ) {
                Canvas { ctx, size in
                    let winRect = CGRect(x: 12, y: 10, width: size.width - 24, height: size.height - 20)
                    let isSystem = theme == "system"
                    let showDark = theme == "dark" || theme == "oled"
                    if isSystem {
                        drawMiniWindow(&ctx, in: winRect, dark: false, accent: accent.lightColor(), pulse: phase)
                        let sweep = CGFloat(0.25 + 0.55 * (0.5 + 0.5 * sin(phase * .pi * 2 - .pi / 2)))
                        let cutX = winRect.minX + winRect.width * sweep
                        var clipPath = Path()
                        clipPath.move(to: CGPoint(x: cutX + 12, y: winRect.minY))
                        clipPath.addLine(to: CGPoint(x: winRect.maxX, y: winRect.minY))
                        clipPath.addLine(to: CGPoint(x: winRect.maxX, y: winRect.maxY))
                        clipPath.addLine(to: CGPoint(x: cutX - 12, y: winRect.maxY))
                        clipPath.closeSubpath()
                        ctx.drawLayer { layer in
                            layer.clip(to: clipPath)
                            drawMiniWindow(&layer, in: winRect, dark: true, accent: accent.darkColor(), pulse: phase)
                        }
                        var beam = Path()
                        beam.move(to: CGPoint(x: cutX + 12, y: winRect.minY))
                        beam.addLine(to: CGPoint(x: cutX - 12, y: winRect.maxY))
                        ctx.stroke(beam, with: .color(.white.opacity(0.45)), lineWidth: 1)
                    } else {
                        drawMiniWindow(
                            &ctx,
                            in: winRect,
                            dark: showDark,
                            accent: showDark ? accent.darkColor() : accent.lightColor(),
                            pulse: phase
                        )
                    }
                }
            }
        }
    }

    private func drawMiniWindow(_ ctx: inout GraphicsContext, in rect: CGRect, dark: Bool, accent: Color, pulse: Double) {
        let winBg = dark ? Color(red: 28 / 255, green: 28 / 255, blue: 30 / 255) : Color.white
        let sideBg = dark ? Color(red: 36 / 255, green: 36 / 255, blue: 40 / 255) : Color(red: 236 / 255, green: 236 / 255, blue: 239 / 255)
        let cardBg = dark ? Color(red: 44 / 255, green: 44 / 255, blue: 48 / 255) : Color(red: 243 / 255, green: 243 / 255, blue: 246 / 255)
        let inkMid = dark ? Color.white.opacity(0.24) : Color.black.opacity(0.18)
        let inkSoft = dark ? Color.white.opacity(0.11) : Color.black.opacity(0.08)

        let outer = Path(roundedRect: rect, cornerRadius: 8)
        ctx.fill(outer, with: .color(winBg))

        ctx.drawLayer { layer in
            layer.clip(to: outer)
            let sideRect = CGRect(x: rect.minX, y: rect.minY, width: 34, height: rect.height)
            layer.fill(Path(sideRect), with: .color(sideBg))

            // Sidebar rows with middle highlighted pill
            layer.fill(Path(roundedRect: CGRect(x: rect.minX + 6, y: rect.minY + 14, width: 20, height: 4), cornerRadius: 2), with: .color(inkMid))
            layer.fill(Path(roundedRect: CGRect(x: rect.minX + 4, y: rect.minY + 25, width: 26, height: 9), cornerRadius: 4.5), with: .color(accent.opacity(0.24)))
            layer.fill(Path(roundedRect: CGRect(x: rect.minX + 7, y: rect.minY + 27.5, width: 20, height: 4), cornerRadius: 2), with: .color(accent))
            layer.fill(Path(roundedRect: CGRect(x: rect.minX + 6, y: rect.minY + 40, width: 17, height: 4), cornerRadius: 2), with: .color(inkMid))

            // Content card with 3x3 heatmap dots
            let groupRect = CGRect(x: rect.minX + 44, y: rect.minY + 12, width: rect.width - 54, height: 32)
            layer.fill(Path(roundedRect: groupRect, cornerRadius: 6), with: .color(cardBg))
            for row in 0..<3 {
                for col in 0..<3 {
                    let dotRect = CGRect(
                        x: groupRect.minX + 8 + CGFloat(col * 8),
                        y: groupRect.minY + 7 + CGFloat(row * 7),
                        width: 4.5,
                        height: 4.5
                    )
                    let bright = (row == 0 && col == 0) || (row == 1 && col == 1)
                    layer.fill(Path(roundedRect: dotRect, cornerRadius: 1.5), with: .color(bright ? accent.opacity(0.65) : inkMid))
                }
            }

            // Accent primary CTA pill
            let ctaWidth: CGFloat = 34 + CGFloat(sin(pulse * .pi * 2)) * 2
            layer.fill(
                Path(roundedRect: CGRect(x: rect.minX + 44, y: rect.maxY - 19, width: ctaWidth, height: 9), cornerRadius: 4.5),
                with: .color(accent)
            )
        }
        ctx.stroke(outer, with: .color(inkSoft), lineWidth: 0.75)
    }
}

// MARK: - 2. Startup

@available(macOS 13.0, *)
public struct StartupDemoCard: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.colorScheme) private var colorScheme
    public let launch: Bool
    public let dock: Bool
    public let tray: Bool
    public let style: MacOSSettingsStyle
    public let fixedPhase: Double?

    public init(
        launch: Bool = true,
        dock: Bool = true,
        tray: Bool = false,
        style: MacOSSettingsStyle = .tahoe26,
        fixedPhase: Double? = nil
    ) {
        self.launch = launch
        self.dock = dock
        self.tray = tray
        self.style = style
        self.fixedPhase = fixedPhase
    }

    public var body: some View {
        TimelineView(.animation(minimumInterval: 1.0 / 120.0, paused: reduceMotion || fixedPhase != nil)) { context in
            let phase = demoPhase(context.date, period: 5.0, fixed: fixedPhase, reduced: reduceMotion)
            DemoHeaderCard(
                title: "从启动到窗口",
                subtitle: "启动方式、托盘与关闭行为各自独立。",
                icon: "macwindow.on.rectangle",
                badgeColors: [Color(red: 1.0, green: 0.68, blue: 0.16), Color(red: 0.98, green: 0.46, blue: 0.06)],
                style: style
            ) {
                Canvas { ctx, size in
                    let isDark = colorScheme == .dark
                    let screenBg = isDark ? Color(red: 28 / 255, green: 28 / 255, blue: 30 / 255) : Color.white
                    let panelBg = isDark ? Color(red: 42 / 255, green: 42 / 255, blue: 46 / 255) : Color(red: 241 / 255, green: 242 / 255, blue: 246 / 255)
                    let stroke = isDark ? Color.white.opacity(0.14) : Color.black.opacity(0.10)
                    let ink = isDark ? Color.white.opacity(0.32) : Color.black.opacity(0.24)
                    let accent = Color(red: 0.04, green: 0.52, blue: 1.0)

                    let screen = CGRect(x: 12, y: 10, width: size.width - 24, height: size.height - 20)
                    let screenPath = Path(roundedRect: screen, cornerRadius: 8)
                    ctx.fill(screenPath, with: .color(screenBg))
                    ctx.stroke(screenPath, with: .color(stroke), lineWidth: 0.75)

                    // Top macOS menu bar divider
                    var barLine = Path()
                    barLine.move(to: CGPoint(x: screen.minX, y: screen.minY + 12))
                    barLine.addLine(to: CGPoint(x: screen.maxX, y: screen.minY + 12))
                    ctx.stroke(barLine, with: .color(stroke), lineWidth: 0.6)

                    // Status icon + pulse ring at top-right of menu bar
                    let statusCenter = CGPoint(x: screen.maxX - 14, y: screen.minY + 6)
                    let pulseR = CGFloat(4.5 + 3.5 * ((phase * 1.4).truncatingRemainder(dividingBy: 1.0)))
                    ctx.stroke(
                        Path(ellipseIn: CGRect(x: statusCenter.x - pulseR, y: statusCenter.y - pulseR, width: pulseR * 2, height: pulseR * 2)),
                        with: .color(accent.opacity(0.55)),
                        lineWidth: 1.1
                    )
                    ctx.fill(Path(ellipseIn: CGRect(x: statusCenter.x - 2.2, y: statusCenter.y - 2.2, width: 4.4, height: 4.4)), with: .color(accent))

                    // Main window (dimmed/compact when launchAtLogin silent mode is on during first half)
                    let silentDim = launch && phase < 0.45
                    let winW: CGFloat = silentDim ? 46 : 64
                    let winH: CGFloat = silentDim ? 24 : 34
                    let winRect = CGRect(
                        x: screen.midX - winW / 2 - (tray ? 10 : 0),
                        y: screen.midY - winH / 2 + 1,
                        width: winW,
                        height: winH
                    )
                    let winPath = Path(roundedRect: winRect, cornerRadius: 6)
                    ctx.fill(winPath, with: .color(panelBg.opacity(silentDim ? 0.5 : 1.0)))
                    ctx.stroke(winPath, with: .color(stroke.opacity(silentDim ? 0.5 : 1.0)), lineWidth: 0.75)
                    ctx.fill(Path(roundedRect: CGRect(x: winRect.minX + 8, y: winRect.minY + 8, width: winW * 0.48, height: 3.5), cornerRadius: 1.75), with: .color(ink))
                    ctx.fill(Path(roundedRect: CGRect(x: winRect.minX + 8, y: winRect.minY + 15, width: winW * 0.65, height: 3), cornerRadius: 1.5), with: .color(ink.opacity(0.6)))

                    // Tray quick menu popover (independent of launchAtLogin!)
                    if tray {
                        let popRect = CGRect(x: screen.maxX - 38, y: screen.minY + 15, width: 30, height: 30)
                        let popPath = Path(roundedRect: popRect, cornerRadius: 5)
                        ctx.fill(popPath, with: .color(panelBg))
                        ctx.stroke(popPath, with: .color(accent.opacity(0.45)), lineWidth: 0.75)
                        for idx in 0..<3 {
                            ctx.fill(
                                Path(roundedRect: CGRect(x: popRect.minX + 5, y: popRect.minY + 6 + CGFloat(idx * 7), width: 20, height: 3), cornerRadius: 1.5),
                                with: .color(idx == 0 ? accent.opacity(0.75) : ink)
                            )
                        }
                    }

                    // Bottom Dock bar + active Dock indicator
                    let dockRect = CGRect(x: screen.midX - 28, y: screen.maxY - 9, width: 56, height: 5)
                    ctx.fill(Path(roundedRect: dockRect, cornerRadius: 2.5), with: .color(panelBg))
                    if dock {
                        ctx.fill(Path(roundedRect: CGRect(x: screen.midX - 5, y: screen.maxY - 8.5, width: 10, height: 4), cornerRadius: 2), with: .color(accent))
                    }
                }
            }
        }
    }
}

// MARK: - 3. Approval Model

@available(macOS 13.0, *)
public struct ApprovalModelDemoCard: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.colorScheme) private var colorScheme
    public let tier: String
    public let style: MacOSSettingsStyle
    public let fixedPhase: Double?

    public init(tier: String = "mizarllm", style: MacOSSettingsStyle = .tahoe26, fixedPhase: Double? = nil) {
        self.tier = tier
        self.style = style
        self.fixedPhase = fixedPhase
    }

    public var body: some View {
        TimelineView(.animation(minimumInterval: 1.0 / 120.0, paused: reduceMotion || fixedPhase != nil)) { context in
            let phase = demoPhase(context.date, period: 4.5, fixed: fixedPhase, reduced: reduceMotion)
            DemoHeaderCard(
                title: "从过程到结论",
                subtitle: "长过程汇总成手机上清楚的一句话。",
                icon: "brain.head.profile",
                badgeColors: [Color(red: 0.72, green: 0.42, blue: 0.98), Color(red: 0.58, green: 0.26, blue: 0.86)],
                style: style
            ) {
                Canvas { ctx, size in
                    let isDark = colorScheme == .dark
                    let coreColor: Color = tier == "mizarllm_lite" ? .orange : tier == "cloud" ? .purple : Color(red: 0.16, green: 0.64, blue: 0.92)
                    let ink = isDark ? Color.white.opacity(0.28) : Color.black.opacity(0.22)
                    let cardBg = isDark ? Color(red: 36 / 255, green: 36 / 255, blue: 40 / 255) : Color.white
                    let stroke = isDark ? Color.white.opacity(0.14) : Color.black.opacity(0.09)

                    // Left process lines
                    let widths: [CGFloat] = [18, 26, 22, 29, 20]
                    for (idx, w) in widths.enumerated() {
                        let y = 18 + CGFloat(idx * 13)
                        let active = idx == Int(phase * 5) % 5
                        ctx.fill(
                            Path(roundedRect: CGRect(x: 12, y: y, width: w, height: 3.5), cornerRadius: 1.75),
                            with: .color(active ? coreColor.opacity(0.75) : ink)
                        )
                    }

                    // Center concentric inference node
                    let center = CGPoint(x: size.width * 0.50, y: size.height * 0.50)
                    let ringPulse = CGFloat(1.0 + 0.08 * sin(phase * .pi * 2))
                    ctx.stroke(
                        Path(ellipseIn: CGRect(x: center.x - 19 * ringPulse, y: center.y - 19 * ringPulse, width: 38 * ringPulse, height: 38 * ringPulse)),
                        with: .color(coreColor.opacity(0.18)),
                        lineWidth: 1.2
                    )
                    ctx.stroke(
                        Path(ellipseIn: CGRect(x: center.x - 13, y: center.y - 13, width: 26, height: 26)),
                        with: .color(coreColor.opacity(0.38)),
                        lineWidth: 1.2
                    )
                    ctx.fill(
                        Path(roundedRect: CGRect(x: center.x - 8, y: center.y - 8, width: 16, height: 16), cornerRadius: 5),
                        with: .color(coreColor)
                    )

                    // Right mini phone summary card
                    let phone = CGRect(x: size.width - 42, y: 20, width: 30, height: 52)
                    let phonePath = Path(roundedRect: phone, cornerRadius: 7)
                    ctx.fill(phonePath, with: .color(cardBg))
                    ctx.stroke(phonePath, with: .color(stroke), lineWidth: 0.75)
                    ctx.fill(Path(roundedRect: CGRect(x: phone.minX + 6, y: phone.minY + 12, width: 18, height: 3.5), cornerRadius: 1.75), with: .color(coreColor))
                    ctx.fill(Path(roundedRect: CGRect(x: phone.minX + 6, y: phone.minY + 20, width: 13, height: 3), cornerRadius: 1.5), with: .color(ink))
                    var check = Path()
                    check.move(to: CGPoint(x: phone.midX - 3.5, y: phone.maxY - 12))
                    check.addLine(to: CGPoint(x: phone.midX - 0.5, y: phone.maxY - 9))
                    check.addLine(to: CGPoint(x: phone.midX + 4.5, y: phone.maxY - 15))
                    ctx.stroke(check, with: .color(.green), style: StrokeStyle(lineWidth: 1.8, lineCap: .round, lineJoin: .round))
                }
            }
        }
    }
}

// MARK: - 4. Server Topology

@available(macOS 13.0, *)
public struct ServerTopologyDemoCard: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.colorScheme) private var colorScheme
    public let mode: String
    public let connected: Bool
    public let probeOK: Bool?
    public let style: MacOSSettingsStyle
    public let fixedPhase: Double?

    public init(
        mode: String = "official",
        connected: Bool = false,
        probeOK: Bool? = nil,
        style: MacOSSettingsStyle = .tahoe26,
        fixedPhase: Double? = nil
    ) {
        self.mode = mode
        self.connected = connected
        self.probeOK = probeOK
        self.style = style
        self.fixedPhase = fixedPhase
    }

    public var body: some View {
        TimelineView(.animation(minimumInterval: 1.0 / 120.0, paused: reduceMotion || fixedPhase != nil)) { context in
            let phase = demoPhase(context.date, period: 4.2, fixed: fixedPhase, reduced: reduceMotion)
            DemoHeaderCard(
                title: "设备之间的最短路径",
                subtitle: "官方服务或自建中继，连接状态实时可见。",
                icon: "server.rack",
                badgeColors: [Color(red: 0.44, green: 0.45, blue: 0.98), Color(red: 0.34, green: 0.34, blue: 0.84)],
                style: style
            ) {
                Canvas { ctx, size in
                    let isDark = colorScheme == .dark
                    let nodeBg = isDark ? Color(red: 40 / 255, green: 40 / 255, blue: 44 / 255) : Color.white
                    let stroke = isDark ? Color.white.opacity(0.16) : Color.black.opacity(0.11)
                    let coreColor: Color = probeOK == false ? .orange : (mode == "selfHosted" ? .indigo : Color(red: 0.16, green: 0.64, blue: 0.92))

                    let left = CGPoint(x: 24, y: size.height * 0.5)
                    let right = CGPoint(x: size.width - 24, y: size.height * 0.5)
                    let center = CGPoint(x: size.width * 0.5, y: size.height * 0.5)

                    // Dual bezier relay arcs
                    let topCtrl = CGPoint(x: center.x, y: 14)
                    let botCtrl = CGPoint(x: center.x, y: size.height - 14)
                    var topArc = Path()
                    topArc.move(to: left)
                    topArc.addQuadCurve(to: right, control: topCtrl)
                    var botArc = Path()
                    botArc.move(to: right)
                    botArc.addQuadCurve(to: left, control: botCtrl)

                    ctx.stroke(topArc, with: .color(stroke), lineWidth: 1.1)
                    ctx.stroke(botArc, with: .color(stroke), lineWidth: 1.1)

                    // Flowing packets
                    let pTop = quadPoint(left, topCtrl, right, t: CGFloat(phase))
                    let pBot = quadPoint(right, botCtrl, left, t: CGFloat((phase + 0.5).truncatingRemainder(dividingBy: 1.0)))
                    ctx.fill(Path(ellipseIn: CGRect(x: pTop.x - 2.5, y: pTop.y - 2.5, width: 5, height: 5)), with: .color(coreColor))
                    ctx.fill(Path(ellipseIn: CGRect(x: pBot.x - 2.5, y: pBot.y - 2.5, width: 5, height: 5)), with: .color(coreColor.opacity(0.8)))

                    // Central relay core
                    ctx.fill(Path(ellipseIn: CGRect(x: center.x - 14, y: center.y - 14, width: 28, height: 28)), with: .color(coreColor.opacity(0.18)))
                    ctx.stroke(Path(ellipseIn: CGRect(x: center.x - 10, y: center.y - 10, width: 20, height: 20)), with: .color(coreColor.opacity(0.42)), lineWidth: 1)
                    ctx.fill(Path(ellipseIn: CGRect(x: center.x - 5.5, y: center.y - 5.5, width: 11, height: 11)), with: .color(coreColor))

                    // Left desktop capsule & right phone capsule
                    let leftRect = CGRect(x: 10, y: center.y - 7, width: 24, height: 14)
                    ctx.fill(Path(roundedRect: leftRect, cornerRadius: 5), with: .color(nodeBg))
                    ctx.stroke(Path(roundedRect: leftRect, cornerRadius: 5), with: .color(stroke), lineWidth: 0.85)

                    let rightRect = CGRect(x: size.width - 30, y: center.y - 9, width: 18, height: 18)
                    ctx.fill(Path(roundedRect: rightRect, cornerRadius: 5), with: .color(nodeBg))
                    ctx.stroke(Path(roundedRect: rightRect, cornerRadius: 5), with: .color(stroke), lineWidth: 0.85)
                }
            }
        }
    }
}

// MARK: - 5. Devices Mesh

@available(macOS 13.0, *)
public struct DevicesMeshDemoCard: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.colorScheme) private var colorScheme
    public let onlineCount: Int
    public let connected: Bool
    public let style: MacOSSettingsStyle
    public let fixedPhase: Double?

    public init(
        onlineCount: Int = 3,
        connected: Bool = true,
        style: MacOSSettingsStyle = .tahoe26,
        fixedPhase: Double? = nil
    ) {
        self.onlineCount = onlineCount
        self.connected = connected
        self.style = style
        self.fixedPhase = fixedPhase
    }

    public var body: some View {
        TimelineView(.animation(minimumInterval: 1.0 / 120.0, paused: reduceMotion || fixedPhase != nil)) { context in
            let phase = demoPhase(context.date, period: 4.6, fixed: fixedPhase, reduced: reduceMotion)
            DemoHeaderCard(
                title: "设备互联状态",
                subtitle: "在线设备沿着安全连接汇入本机。",
                icon: "laptopcomputer.and.iphone",
                badgeColors: [Color(red: 0.25, green: 0.84, blue: 0.42), Color(red: 0.14, green: 0.70, blue: 0.30)],
                style: style
            ) {
                Canvas { ctx, size in
                    let isDark = colorScheme == .dark
                    let nodeBg = isDark ? Color(red: 40 / 255, green: 40 / 255, blue: 44 / 255) : Color.white
                    let stroke = isDark ? Color.white.opacity(0.18) : Color.black.opacity(0.14)
                    let hubColor = Color(red: 0.22, green: 0.74, blue: 0.98)
                    let center = CGPoint(x: size.width * 0.5, y: size.height * 0.5)

                    let endpoints: [(CGPoint, Bool, CGSize)] = [
                        (CGPoint(x: 24, y: 20), connected && onlineCount >= 1, CGSize(width: 22, height: 13)),
                        (CGPoint(x: size.width - 24, y: 20), connected && onlineCount >= 2, CGSize(width: 22, height: 13)),
                        (CGPoint(x: 26, y: size.height - 20), connected && onlineCount >= 3, CGSize(width: 12, height: 18)),
                        (CGPoint(x: size.width - 26, y: size.height - 20), connected && onlineCount >= 4, CGSize(width: 12, height: 18)),
                    ]

                    for (idx, item) in endpoints.enumerated() {
                        let ctrl = CGPoint(x: (item.0.x + center.x) * 0.5, y: item.0.y)
                        var arc = Path()
                        arc.move(to: item.0)
                        arc.addQuadCurve(to: center, control: ctrl)
                        if item.1 {
                            ctx.stroke(arc, with: .color(Color.green.opacity(0.45)), lineWidth: 1.1)
                            let t = CGFloat((phase + Double(idx) * 0.25).truncatingRemainder(dividingBy: 1.0))
                            let pt = quadPoint(item.0, ctrl, center, t: t)
                            ctx.fill(Path(ellipseIn: CGRect(x: pt.x - 2.2, y: pt.y - 2.2, width: 4.4, height: 4.4)), with: .color(.green))
                        } else {
                            ctx.stroke(arc, with: .color(stroke), style: StrokeStyle(lineWidth: 1, dash: [3, 3]))
                        }
                    }

                    // Central hub
                    ctx.fill(Path(ellipseIn: CGRect(x: center.x - 13, y: center.y - 13, width: 26, height: 26)), with: .color(hubColor.opacity(0.20)))
                    ctx.stroke(Path(ellipseIn: CGRect(x: center.x - 9, y: center.y - 9, width: 18, height: 18)), with: .color(hubColor.opacity(0.45)), lineWidth: 1)
                    ctx.fill(Path(ellipseIn: CGRect(x: center.x - 4.5, y: center.y - 4.5, width: 9, height: 9)), with: .color(hubColor))

                    // Corner device capsules
                    for item in endpoints {
                        let rect = CGRect(
                            x: item.0.x - item.2.width / 2,
                            y: item.0.y - item.2.height / 2,
                            width: item.2.width,
                            height: item.2.height
                        )
                        let path = Path(roundedRect: rect, cornerRadius: 4)
                        ctx.fill(path, with: .color(nodeBg))
                        ctx.stroke(path, with: .color(stroke), lineWidth: 0.85)
                        if item.1 {
                            ctx.fill(Path(ellipseIn: CGRect(x: rect.maxX - 3, y: rect.minY - 2, width: 5, height: 5)), with: .color(.green))
                        }
                    }
                }
            }
        }
    }
}

// MARK: - 6. Privacy Shield

@available(macOS 13.0, *)
public struct PrivacyShieldDemoCard: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.colorScheme) private var colorScheme
    public let enabled: Bool
    public let style: MacOSSettingsStyle
    public let fixedPhase: Double?

    public init(enabled: Bool = true, style: MacOSSettingsStyle = .tahoe26, fixedPhase: Double? = nil) {
        self.enabled = enabled
        self.style = style
        self.fixedPhase = fixedPhase
    }

    public var body: some View {
        TimelineView(.animation(minimumInterval: 1.0 / 120.0, paused: reduceMotion || fixedPhase != nil)) { context in
            let phase = demoPhase(context.date, period: 4.5, fixed: fixedPhase, reduced: reduceMotion)
            DemoHeaderCard(
                title: "敏感信息留在本机",
                subtitle: "可排除的项目不会进入共享数据。",
                icon: "hand.raised.fill",
                badgeColors: [Color(red: 0.24, green: 0.76, blue: 0.98), Color(red: 0.08, green: 0.56, blue: 0.88)],
                style: style
            ) {
                Canvas { ctx, size in
                    let isDark = colorScheme == .dark
                    let cardBg = isDark ? Color(red: 46 / 255, green: 46 / 255, blue: 52 / 255) : Color.white
                    let stroke = isDark ? Color.white.opacity(0.16) : Color.black.opacity(0.10)
                    let neutralBar = isDark ? Color.white.opacity(0.28) : Color.black.opacity(0.22)
                    let beamX = size.width * 0.50

                    // Card position gliding across the beam (or rebounding left when disabled)
                    let travel: CGFloat = enabled
                        ? (20 + CGFloat(phase) * (size.width - 74))
                        : (26 + CGFloat(sin(phase * .pi * 2)) * 8)
                    let cardRect = CGRect(x: travel, y: size.height * 0.5 - 17, width: 38, height: 34)
                    let cardPath = Path(roundedRect: cardRect, cornerRadius: 7)
                    ctx.fill(cardPath, with: .color(cardBg))
                    ctx.stroke(cardPath, with: .color(stroke), lineWidth: 0.85)

                    // Left side of beam: sensitive orange stripes; right side of beam: redacted clean grey
                    let rows: [(CGFloat, CGFloat, Bool)] = [(8, 22, true), (15.5, 16, true), (23, 24, false)]
                    for (dy, w, sensitive) in rows {
                        let barRect = CGRect(x: cardRect.minX + 6, y: cardRect.minY + dy, width: w, height: 3.5)
                        let barPath = Path(roundedRect: barRect, cornerRadius: 1.75)
                        if sensitive && enabled {
                            // Unredacted left of beam
                            ctx.drawLayer { layer in
                                layer.clip(to: Path(CGRect(x: 0, y: 0, width: beamX, height: size.height)))
                                layer.fill(barPath, with: .color(.orange))
                            }
                            // Redacted right of beam
                            ctx.drawLayer { layer in
                                layer.clip(to: Path(CGRect(x: beamX, y: 0, width: size.width - beamX, height: size.height)))
                                layer.fill(barPath, with: .color(neutralBar))
                            }
                        } else {
                            ctx.fill(barPath, with: .color(sensitive ? .orange.opacity(0.75) : neutralBar))
                        }
                    }

                    // Local redaction vertical laser curtain
                    let beamColor: Color = enabled ? Color(red: 0.19, green: 0.82, blue: 0.35) : Color.secondary.opacity(0.45)
                    ctx.fill(
                        Path(roundedRect: CGRect(x: beamX - 4, y: 12, width: 8, height: size.height - 24), cornerRadius: 4),
                        with: .color(beamColor.opacity(enabled ? 0.18 : 0.08))
                    )
                    ctx.fill(
                        Path(roundedRect: CGRect(x: beamX - 1.5, y: 12, width: 3, height: size.height - 24), cornerRadius: 1.5),
                        with: .color(beamColor)
                    )
                    ctx.fill(
                        Path(roundedRect: CGRect(x: beamX - 4.5, y: 10, width: 9, height: 3.5), cornerRadius: 1.75),
                        with: .color(beamColor)
                    )
                }
            }
        }
    }
}

// MARK: - 7. About Brand Hero (Exact RingMark)

@available(macOS 13.0, *)
public struct AboutBrandHero: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.colorScheme) private var colorScheme
    @State private var progress: CGFloat = 1
    public let version: String
    public let accent: AccentName
    public let style: MacOSSettingsStyle
    public let fixedPhase: Double?

    public init(
        version: String = "0.3.2",
        accent: AccentName = .mizar,
        style: MacOSSettingsStyle = .tahoe26,
        fixedPhase: Double? = nil
    ) {
        self.version = version
        self.accent = accent
        self.style = style
        self.fixedPhase = fixedPhase
    }

    public var body: some View {
        let effectiveProgress: CGFloat = {
            if let fixedPhase {
                // Show complete iconic RingMark in snapshots (unless explicitly testing early draw < 0.2).
                return fixedPhase >= 0.35 ? 1.0 : CGFloat(max(fixedPhase / 0.35, 0))
            }
            return reduceMotion ? 1.0 : progress
        }()
        let tint = colorScheme == .dark ? accent.darkColor() : accent.lightColor()

        Button {
            guard !reduceMotion else { return }
            progress = 0
            withAnimation(.easeOut(duration: 0.72)) {
                progress = 1
            }
        } label: {
            VStack(spacing: 10) {
                ZStack {
                    RoundedRectangle(cornerRadius: 16, style: .continuous)
                        .fill(
                            colorScheme == .dark
                                ? Color(red: 46 / 255, green: 46 / 255, blue: 50 / 255)
                                : Color(red: 236 / 255, green: 236 / 255, blue: 240 / 255)
                        )
                        .overlay(
                            RoundedRectangle(cornerRadius: 16, style: .continuous)
                                .strokeBorder(
                                    colorScheme == .dark ? Color.white.opacity(0.10) : Color.black.opacity(0.06),
                                    lineWidth: 0.75
                                )
                        )
                    ExactRingMarkCanvas(progress: effectiveProgress, tint: tint)
                        .frame(width: 40, height: 40)
                }
                .frame(width: 64, height: 64)

                VStack(spacing: 3) {
                    Text("AGI Mizar")
                        .font(.system(size: 18, weight: .bold))
                        .foregroundStyle(.primary)
                    Text("版本 \(version)")
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                }
            }
            .frame(maxWidth: .infinity)
            .padding(.vertical, 20)
            .background(heroFill, in: RoundedRectangle(cornerRadius: style == .tahoe26 ? 12 : 10, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: style == .tahoe26 ? 12 : 10, style: .continuous)
                    .strokeBorder(heroStroke, lineWidth: style == .tahoe26 ? 0.5 : 1)
            )
        }
        .buttonStyle(.plain)
        .accessibilityLabel("AGI Mizar，点击重新播放标志动画")
        .onAppear {
            guard fixedPhase == nil, !reduceMotion else { return }
            progress = 0
            withAnimation(.easeOut(duration: 0.72)) {
                progress = 1
            }
        }
    }

    private var heroFill: Color {
        if style == .tahoe26 {
            return colorScheme == .dark
                ? Color(red: 38 / 255, green: 38 / 255, blue: 41 / 255)
                : Color(red: 245 / 255, green: 245 / 255, blue: 247 / 255)
        }
        return colorScheme == .dark
            ? Color(red: 43 / 255, green: 43 / 255, blue: 46 / 255)
            : Color(red: 236 / 255, green: 236 / 255, blue: 239 / 255).opacity(0.72)
    }

    private var heroStroke: Color {
        if style == .tahoe26 {
            return colorScheme == .dark ? Color.white.opacity(0.08) : Color.black.opacity(0.055)
        }
        return colorScheme == .dark ? Color.white.opacity(0.11) : Color.black.opacity(0.10)
    }
}

/// Exact RingMark from `ui/src/icons.tsx` (`viewBox 0 0 16 16`, center `(8, 8)`, radius `6.16`,
/// 4 clockwise arcs + 10-o'clock dot at `(4.04, 3.28)` radius `0.688`).
@available(macOS 13.0, *)
private struct ExactRingMarkCanvas: View {
    var progress: CGFloat
    var tint: Color

    var body: some View {
        GeometryReader { proxy in
            let scale = min(proxy.size.width, proxy.size.height) / 16.0
            let dotAlpha = min(max((progress - 0.72) / 0.22, 0), 1)
            let dotDiameter = 1.376 * scale * (0.7 + 0.3 * dotAlpha)
            ZStack {
                ExactRingMarkArcs(progress: progress)
                    .stroke(tint, style: StrokeStyle(lineWidth: 1.376 * scale, lineCap: .round))
                Circle()
                    .fill(tint)
                    .frame(width: dotDiameter, height: dotDiameter)
                    .offset(x: (4.04 - 8.0) * scale, y: (3.28 - 8.0) * scale)
                    .opacity(dotAlpha)
            }
            .frame(width: proxy.size.width, height: proxy.size.height)
        }
    }
}

@available(macOS 13.0, *)
private struct ExactRingMarkArcs: Shape {
    var progress: CGFloat

    var animatableData: CGFloat {
        get { progress }
        set { progress = newValue }
    }

    func path(in rect: CGRect) -> Path {
        var result = Path()
        let scale = min(rect.width, rect.height) / 16.0
        let center = CGPoint(x: rect.midX, y: rect.midY)
        let radius = 6.16 * scale
        let arcs: [(start: Double, end: Double)] = [
            (-90.0, 46.97),
            (69.98, 109.05),
            (130.98, 163.01),
            (185.96, 205.98),
        ]
        for (index, arc) in arcs.enumerated() {
            let segStart = CGFloat(index) * 0.16
            let segSpan: CGFloat = 0.38
            let local = min(max((progress - segStart) / segSpan, 0), 1)
            guard local > 0.01 else { continue }
            let endDeg = arc.start + (arc.end - arc.start) * Double(local)
            let startRad = arc.start * .pi / 180.0
            result.move(to: CGPoint(
                x: center.x + radius * CGFloat(cos(startRad)),
                y: center.y + radius * CGFloat(sin(startRad))
            ))
            result.addArc(
                center: center,
                radius: radius,
                startAngle: .degrees(arc.start),
                endAngle: .degrees(endDeg),
                clockwise: false
            )
        }
        return result
    }
}
