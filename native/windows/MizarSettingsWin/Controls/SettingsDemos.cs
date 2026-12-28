using Microsoft.UI;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;
using Microsoft.UI.Xaml.Shapes;
using MizarSettingsWin.Core.Models;
using Windows.Foundation;
using Windows.UI;
using Windows.UI.ViewManagement;
using ShapePath = Microsoft.UI.Xaml.Shapes.Path;

namespace MizarSettingsWin.Controls;

public static class SettingsDemos
{
    private const double StageWidth = 188;
    private const double StageHeight = 96;

    public static FrameworkElement Create(SettingsTab tab) => tab switch
    {
        SettingsTab.Appearance => CreateAppearanceDemo(),
        SettingsTab.Startup => CreateStartupDemo(),
        SettingsTab.Approval => CreateApprovalDemo(),
        SettingsTab.Server => CreateServerDemo(),
        SettingsTab.Devices => CreateDevicesDemo(),
        SettingsTab.Privacy => CreatePrivacyDemo(),
        SettingsTab.About => CreateAboutRingMarkDemo(),
        SettingsTab.Account => CreateAccountDemo(),
        _ => CreateAccountDemo()
    };

    private static bool AnimationsEnabled() => new UISettings().AnimationsEnabled;

    private static Border WrapStage(Canvas canvas) => new()
    {
        Width = StageWidth,
        Height = StageHeight,
        CornerRadius = new CornerRadius(8),
        Background = new SolidColorBrush(Color.FromArgb(16, 128, 128, 140)),
        BorderBrush = new SolidColorBrush(Color.FromArgb(30, 128, 128, 140)),
        BorderThickness = new Thickness(1),
        Child = canvas
    };

    private static SolidColorBrush AccentBrush(byte alpha = 255)
    {
        if (Application.Current?.Resources.TryGetValue("MizarAccentBrush", out var resource) == true
            && resource is SolidColorBrush brush)
        {
            var c = brush.Color;
            return new SolidColorBrush(Color.FromArgb(alpha, c.R, c.G, c.B));
        }
        return new SolidColorBrush(Color.FromArgb(alpha, 10, 120, 174));
    }

    private static void AttachAnimation(FrameworkElement host, Action<double> onTick)
    {
        if (!AnimationsEnabled())
        {
            onTick(0.42);
            return;
        }
        var timer = new DispatcherTimer { Interval = TimeSpan.FromMilliseconds(33) };
        var start = DateTimeOffset.UtcNow;
        timer.Tick += (_, _) =>
        {
            if (!host.IsLoaded)
            {
                return;
            }
            var elapsed = (DateTimeOffset.UtcNow - start).TotalSeconds;
            onTick(elapsed);
        };
        host.Loaded += (_, _) =>
        {
            start = DateTimeOffset.UtcNow;
            onTick(0);
            timer.Start();
        };
        host.Unloaded += (_, _) => timer.Stop();
    }

    private static Point QuadPoint(Point p0, Point c, Point p1, double t)
    {
        var mt = 1.0 - t;
        return new Point(
            mt * mt * p0.X + 2 * mt * t * c.X + t * t * p1.X,
            mt * mt * p0.Y + 2 * mt * t * c.Y + t * t * p1.Y);
    }

    private static ShapePath BuildQuadCurve(Point start, Point control, Point end, Brush stroke, double thickness, bool dashed = false)
    {
        var figure = new PathFigure { StartPoint = start, IsClosed = false };
        figure.Segments.Add(new QuadraticBezierSegment { Point1 = control, Point2 = end });
        var geometry = new PathGeometry();
        geometry.Figures.Add(figure);
        var path = new ShapePath
        {
            Data = geometry,
            Stroke = stroke,
            StrokeThickness = thickness
        };
        if (dashed)
        {
            path.StrokeDashArray = new DoubleCollection { 3, 3 };
        }
        return path;
    }

    private static FrameworkElement CreateAppearanceDemo()
    {
        var canvas = new Canvas { Width = StageWidth, Height = StageHeight };
        var lightCard = new Border
        {
            Width = 156,
            Height = 74,
            CornerRadius = new CornerRadius(7),
            Background = new SolidColorBrush(Colors.White),
            BorderBrush = new SolidColorBrush(Color.FromArgb(38, 0, 0, 0)),
            BorderThickness = new Thickness(1)
        };
        Canvas.SetLeft(lightCard, 16);
        Canvas.SetTop(lightCard, 11);
        canvas.Children.Add(lightCard);

        var darkOverlay = new Border
        {
            Width = 78,
            Height = 74,
            CornerRadius = new CornerRadius(0, 7, 7, 0),
            Background = new SolidColorBrush(Color.FromArgb(245, 28, 28, 32))
        };
        Canvas.SetLeft(darkOverlay, 94);
        Canvas.SetTop(darkOverlay, 11);
        canvas.Children.Add(darkOverlay);

        var sidebar = new Rectangle
        {
            Width = 36,
            Height = 72,
            RadiusX = 5,
            RadiusY = 5,
            Fill = new SolidColorBrush(Color.FromArgb(30, 128, 128, 140))
        };
        Canvas.SetLeft(sidebar, 17);
        Canvas.SetTop(sidebar, 12);
        canvas.Children.Add(sidebar);

        var activePill = new Rectangle
        {
            Width = 26,
            Height = 8,
            RadiusX = 4,
            RadiusY = 4,
            Fill = AccentBrush()
        };
        Canvas.SetLeft(activePill, 22);
        Canvas.SetTop(activePill, 34);
        canvas.Children.Add(activePill);

        for (var row = 0; row < 3; row++)
        {
            for (var col = 0; col < 3; col++)
            {
                var dot = new Rectangle
                {
                    Width = 5,
                    Height = 5,
                    RadiusX = 1.5,
                    RadiusY = 1.5,
                    Fill = (row == col) ? AccentBrush(215) : new SolidColorBrush(Color.FromArgb(90, 128, 128, 140))
                };
                Canvas.SetLeft(dot, 64 + col * 9);
                Canvas.SetTop(dot, 22 + row * 8);
                canvas.Children.Add(dot);
            }
        }

        var cta = new Rectangle
        {
            Width = 40,
            Height = 9,
            RadiusX = 4.5,
            RadiusY = 4.5,
            Fill = AccentBrush()
        };
        Canvas.SetLeft(cta, 64);
        Canvas.SetTop(cta, 64);
        canvas.Children.Add(cta);

        var beam = new Rectangle
        {
            Width = 1.5,
            Height = 74,
            Fill = new SolidColorBrush(Color.FromArgb(145, 255, 255, 255))
        };
        Canvas.SetTop(beam, 11);
        canvas.Children.Add(beam);

        var host = WrapStage(canvas);
        AttachAnimation(host, elapsed =>
        {
            var phase = (elapsed % 5.5) / 5.5;
            var sweep = 0.28 + 0.44 * (0.5 + 0.5 * Math.Sin(phase * Math.PI * 2 - Math.PI / 2));
            var cutX = 16 + 156 * sweep;
            Canvas.SetLeft(darkOverlay, cutX);
            darkOverlay.Width = Math.Max(0, 172 - cutX);
            Canvas.SetLeft(beam, cutX - 0.75);
            cta.Width = 36 + Math.Sin(phase * Math.PI * 2) * 4;
            activePill.Fill = AccentBrush();
            cta.Fill = AccentBrush();
        });
        return host;
    }

    private static FrameworkElement CreateStartupDemo()
    {
        var canvas = new Canvas { Width = StageWidth, Height = StageHeight };
        var screen = new Border
        {
            Width = 156,
            Height = 74,
            CornerRadius = new CornerRadius(7),
            Background = new SolidColorBrush(Color.FromArgb(22, 128, 128, 140)),
            BorderBrush = new SolidColorBrush(Color.FromArgb(52, 128, 128, 140)),
            BorderThickness = new Thickness(1)
        };
        Canvas.SetLeft(screen, 16);
        Canvas.SetTop(screen, 11);
        canvas.Children.Add(screen);

        var windowCard = new Border
        {
            Width = 66,
            Height = 36,
            CornerRadius = new CornerRadius(6),
            Background = new SolidColorBrush(Color.FromArgb(50, 128, 128, 140)),
            BorderBrush = new SolidColorBrush(Color.FromArgb(75, 128, 128, 140)),
            BorderThickness = new Thickness(1)
        };
        Canvas.SetLeft(windowCard, 52);
        Canvas.SetTop(windowCard, 27);
        canvas.Children.Add(windowCard);

        var trayPopup = new Border
        {
            Width = 32,
            Height = 28,
            CornerRadius = new CornerRadius(5),
            Background = new SolidColorBrush(Color.FromArgb(44, 128, 128, 140)),
            BorderBrush = AccentBrush(145),
            BorderThickness = new Thickness(1)
        };
        Canvas.SetLeft(trayPopup, 130);
        Canvas.SetTop(trayPopup, 41);
        canvas.Children.Add(trayPopup);

        var taskbar = new Rectangle
        {
            Width = 154,
            Height = 10,
            RadiusX = 3,
            RadiusY = 3,
            Fill = new SolidColorBrush(Color.FromArgb(42, 128, 128, 140))
        };
        Canvas.SetLeft(taskbar, 17);
        Canvas.SetTop(taskbar, 74);
        canvas.Children.Add(taskbar);

        var pinBadge = new Rectangle
        {
            Width = 14,
            Height = 4,
            RadiusX = 2,
            RadiusY = 2,
            Fill = AccentBrush()
        };
        Canvas.SetLeft(pinBadge, 87);
        Canvas.SetTop(pinBadge, 77);
        canvas.Children.Add(pinBadge);

        var trayPulse = new Ellipse
        {
            Width = 10,
            Height = 10,
            Stroke = AccentBrush(160),
            StrokeThickness = 1.2
        };
        var trayDot = new Ellipse
        {
            Width = 5,
            Height = 5,
            Fill = AccentBrush()
        };
        Canvas.SetLeft(trayDot, 152.5);
        Canvas.SetTop(trayDot, 76.5);
        canvas.Children.Add(trayPulse);
        canvas.Children.Add(trayDot);

        var host = WrapStage(canvas);
        AttachAnimation(host, elapsed =>
        {
            var phase = (elapsed % 4.8) / 4.8;
            var silent = phase < 0.45;
            windowCard.Width = silent ? 50 : 68;
            windowCard.Height = silent ? 26 : 36;
            windowCard.Opacity = silent ? 0.52 : 1.0;
            Canvas.SetLeft(windowCard, silent ? 60 : 50);
            Canvas.SetTop(windowCard, silent ? 32 : 26);

            var r = 4.5 + 3.5 * ((phase * 1.5) % 1.0);
            trayPulse.Width = r * 2;
            trayPulse.Height = r * 2;
            Canvas.SetLeft(trayPulse, 155 - r);
            Canvas.SetTop(trayPulse, 79 - r);
            trayPopup.Opacity = 0.65 + 0.35 * Math.Sin(phase * Math.PI * 2);
            pinBadge.Fill = AccentBrush();
            trayDot.Fill = AccentBrush();
        });
        return host;
    }

    private static FrameworkElement CreateApprovalDemo()
    {
        var canvas = new Canvas { Width = StageWidth, Height = StageHeight };
        var barWidths = new[] { 24.0, 34.0, 28.0, 36.0, 24.0 };
        var bars = new Rectangle[barWidths.Length];
        for (var i = 0; i < barWidths.Length; i++)
        {
            bars[i] = new Rectangle
            {
                Width = barWidths[i],
                Height = 4,
                RadiusX = 2,
                RadiusY = 2,
                Fill = new SolidColorBrush(Color.FromArgb(75, 128, 128, 140))
            };
            Canvas.SetLeft(bars[i], 16);
            Canvas.SetTop(bars[i], 19 + i * 13);
            canvas.Children.Add(bars[i]);
        }

        var outerRing = new Ellipse { Width = 40, Height = 40, Stroke = AccentBrush(70), StrokeThickness = 1.4 };
        var innerRing = new Ellipse { Width = 26, Height = 26, Stroke = AccentBrush(140), StrokeThickness = 1.4 };
        var core = new Rectangle { Width = 16, Height = 16, RadiusX = 5, RadiusY = 5, Fill = AccentBrush() };
        Canvas.SetLeft(innerRing, 81);
        Canvas.SetTop(innerRing, 35);
        Canvas.SetLeft(core, 86);
        Canvas.SetTop(core, 40);
        canvas.Children.Add(outerRing);
        canvas.Children.Add(innerRing);
        canvas.Children.Add(core);

        var phone = new Border
        {
            Width = 34,
            Height = 56,
            CornerRadius = new CornerRadius(7),
            Background = new SolidColorBrush(Color.FromArgb(40, 128, 128, 140)),
            BorderBrush = new SolidColorBrush(Color.FromArgb(75, 128, 128, 140)),
            BorderThickness = new Thickness(1)
        };
        Canvas.SetLeft(phone, 136);
        Canvas.SetTop(phone, 20);
        canvas.Children.Add(phone);

        var summaryBar = new Rectangle { Width = 20, Height = 4, RadiusX = 2, RadiusY = 2, Fill = AccentBrush() };
        Canvas.SetLeft(summaryBar, 143);
        Canvas.SetTop(summaryBar, 32);
        canvas.Children.Add(summaryBar);

        var check = new Polyline
        {
            Points = new PointCollection { new Point(148, 61), new Point(152, 65), new Point(159, 57) },
            Stroke = new SolidColorBrush(Color.FromArgb(255, 34, 197, 94)),
            StrokeThickness = 2,
            StrokeStartLineCap = PenLineCap.Round,
            StrokeEndLineCap = PenLineCap.Round,
            StrokeLineJoin = PenLineJoin.Round
        };
        canvas.Children.Add(check);

        var host = WrapStage(canvas);
        AttachAnimation(host, elapsed =>
        {
            var phase = (elapsed % 4.5) / 4.5;
            var activeIdx = (int)(phase * bars.Length) % bars.Length;
            var accent = AccentBrush(215);
            for (var i = 0; i < bars.Length; i++)
            {
                bars[i].Fill = i == activeIdx ? accent : new SolidColorBrush(Color.FromArgb(75, 128, 128, 140));
            }
            var scale = 1.0 + 0.09 * Math.Sin(phase * Math.PI * 2);
            var size = 40 * scale;
            outerRing.Width = size;
            outerRing.Height = size;
            Canvas.SetLeft(outerRing, 94 - size / 2);
            Canvas.SetTop(outerRing, 48 - size / 2);
            core.Fill = AccentBrush();
            summaryBar.Fill = AccentBrush();
        });
        return host;
    }

    private static FrameworkElement CreateServerDemo()
    {
        var canvas = new Canvas { Width = StageWidth, Height = StageHeight };
        var left = new Point(30, 48);
        var right = new Point(158, 48);
        var topCtrl = new Point(94, 12);
        var botCtrl = new Point(94, 84);
        var arcStroke = new SolidColorBrush(Color.FromArgb(65, 128, 128, 140));

        canvas.Children.Add(BuildQuadCurve(left, topCtrl, right, arcStroke, 1.2));
        canvas.Children.Add(BuildQuadCurve(right, botCtrl, left, arcStroke, 1.2));

        var packetTop = new Ellipse { Width = 6, Height = 6, Fill = AccentBrush() };
        var packetBot = new Ellipse { Width = 6, Height = 6, Fill = AccentBrush(200) };
        canvas.Children.Add(packetTop);
        canvas.Children.Add(packetBot);

        var hubHalo = new Ellipse { Width = 30, Height = 30, Fill = AccentBrush(44) };
        Canvas.SetLeft(hubHalo, 79);
        Canvas.SetTop(hubHalo, 33);
        canvas.Children.Add(hubHalo);

        var hubCore = new Ellipse { Width = 12, Height = 12, Fill = AccentBrush() };
        Canvas.SetLeft(hubCore, 88);
        Canvas.SetTop(hubCore, 42);
        canvas.Children.Add(hubCore);

        var desktop = new Border
        {
            Width = 26,
            Height = 16,
            CornerRadius = new CornerRadius(5),
            Background = new SolidColorBrush(Color.FromArgb(46, 128, 128, 140)),
            BorderBrush = new SolidColorBrush(Color.FromArgb(80, 128, 128, 140)),
            BorderThickness = new Thickness(1)
        };
        Canvas.SetLeft(desktop, 14);
        Canvas.SetTop(desktop, 40);
        canvas.Children.Add(desktop);

        var phone = new Border
        {
            Width = 18,
            Height = 22,
            CornerRadius = new CornerRadius(5),
            Background = new SolidColorBrush(Color.FromArgb(46, 128, 128, 140)),
            BorderBrush = new SolidColorBrush(Color.FromArgb(80, 128, 128, 140)),
            BorderThickness = new Thickness(1)
        };
        Canvas.SetLeft(phone, 152);
        Canvas.SetTop(phone, 37);
        canvas.Children.Add(phone);

        var host = WrapStage(canvas);
        AttachAnimation(host, elapsed =>
        {
            var phase = (elapsed % 4.0) / 4.0;
            var pt1 = QuadPoint(left, topCtrl, right, phase);
            var pt2 = QuadPoint(right, botCtrl, left, (phase + 0.5) % 1.0);
            Canvas.SetLeft(packetTop, pt1.X - 3);
            Canvas.SetTop(packetTop, pt1.Y - 3);
            Canvas.SetLeft(packetBot, pt2.X - 3);
            Canvas.SetTop(packetBot, pt2.Y - 3);
            packetTop.Fill = AccentBrush();
            hubCore.Fill = AccentBrush();
        });
        return host;
    }

    private static FrameworkElement CreateDevicesDemo()
    {
        var canvas = new Canvas { Width = StageWidth, Height = StageHeight };
        var center = new Point(94, 48);
        var green = new SolidColorBrush(Color.FromArgb(255, 34, 197, 94));
        var greenSoft = new SolidColorBrush(Color.FromArgb(120, 34, 197, 94));
        var endpoints = new (Point Pos, double W, double H, bool Online)[]
        {
            (new Point(30, 22), 24, 14, true),
            (new Point(158, 22), 24, 14, true),
            (new Point(32, 74), 14, 20, true),
            (new Point(156, 74), 14, 20, false)
        };
        var packets = new List<(Ellipse Dot, Point Start, Point Ctrl, int Index)>();
        for (var i = 0; i < endpoints.Length; i++)
        {
            var item = endpoints[i];
            var ctrl = new Point((item.Pos.X + center.X) * 0.5, item.Pos.Y);
            canvas.Children.Add(BuildQuadCurve(
                item.Pos,
                ctrl,
                center,
                item.Online ? greenSoft : new SolidColorBrush(Color.FromArgb(65, 128, 128, 140)),
                1.2,
                dashed: !item.Online));
            if (item.Online)
            {
                var dot = new Ellipse { Width = 5, Height = 5, Fill = green };
                canvas.Children.Add(dot);
                packets.Add((dot, item.Pos, ctrl, i));
            }
        }

        var hubHalo = new Ellipse { Width = 28, Height = 28, Fill = AccentBrush(52) };
        Canvas.SetLeft(hubHalo, center.X - 14);
        Canvas.SetTop(hubHalo, center.Y - 14);
        canvas.Children.Add(hubHalo);

        var hubCore = new Ellipse { Width = 10, Height = 10, Fill = AccentBrush() };
        Canvas.SetLeft(hubCore, center.X - 5);
        Canvas.SetTop(hubCore, center.Y - 5);
        canvas.Children.Add(hubCore);

        foreach (var item in endpoints)
        {
            var node = new Border
            {
                Width = item.W,
                Height = item.H,
                CornerRadius = new CornerRadius(4),
                Background = new SolidColorBrush(Color.FromArgb(46, 128, 128, 140)),
                BorderBrush = new SolidColorBrush(Color.FromArgb(80, 128, 128, 140)),
                BorderThickness = new Thickness(1)
            };
            Canvas.SetLeft(node, item.Pos.X - item.W / 2);
            Canvas.SetTop(node, item.Pos.Y - item.H / 2);
            canvas.Children.Add(node);
            if (item.Online)
            {
                var led = new Ellipse { Width = 5, Height = 5, Fill = green };
                Canvas.SetLeft(led, item.Pos.X + item.W / 2 - 3);
                Canvas.SetTop(led, item.Pos.Y - item.H / 2 - 2);
                canvas.Children.Add(led);
            }
        }

        var host = WrapStage(canvas);
        AttachAnimation(host, elapsed =>
        {
            var phase = (elapsed % 4.4) / 4.4;
            foreach (var (dot, start, ctrl, idx) in packets)
            {
                var t = (phase + idx * 0.25) % 1.0;
                var pt = QuadPoint(start, ctrl, center, t);
                Canvas.SetLeft(dot, pt.X - 2.5);
                Canvas.SetTop(dot, pt.Y - 2.5);
            }
            hubCore.Fill = AccentBrush();
        });
        return host;
    }

    private static FrameworkElement CreatePrivacyDemo()
    {
        var canvas = new Canvas { Width = StageWidth, Height = StageHeight };
        var card = new Border
        {
            Width = 44,
            Height = 36,
            CornerRadius = new CornerRadius(7),
            Background = new SolidColorBrush(Color.FromArgb(48, 128, 128, 140)),
            BorderBrush = new SolidColorBrush(Color.FromArgb(80, 128, 128, 140)),
            BorderThickness = new Thickness(1)
        };
        Canvas.SetTop(card, 30);
        canvas.Children.Add(card);

        var orange = new SolidColorBrush(Color.FromArgb(240, 249, 115, 22));
        var neutral = new SolidColorBrush(Color.FromArgb(120, 128, 128, 140));
        var line1 = new Rectangle { Width = 26, Height = 4, RadiusX = 2, RadiusY = 2, Fill = orange };
        var line2 = new Rectangle { Width = 18, Height = 4, RadiusX = 2, RadiusY = 2, Fill = orange };
        var line3 = new Rectangle { Width = 28, Height = 4, RadiusX = 2, RadiusY = 2, Fill = neutral };
        Canvas.SetTop(line1, 38);
        Canvas.SetTop(line2, 46);
        Canvas.SetTop(line3, 54);
        canvas.Children.Add(line1);
        canvas.Children.Add(line2);
        canvas.Children.Add(line3);

        var beamGlow = new Rectangle
        {
            Width = 10,
            Height = 72,
            RadiusX = 5,
            RadiusY = 5,
            Fill = new SolidColorBrush(Color.FromArgb(46, 34, 197, 94))
        };
        Canvas.SetLeft(beamGlow, 89);
        Canvas.SetTop(beamGlow, 12);
        canvas.Children.Add(beamGlow);

        var beamCore = new Rectangle
        {
            Width = 3,
            Height = 72,
            RadiusX = 1.5,
            RadiusY = 1.5,
            Fill = new SolidColorBrush(Color.FromArgb(255, 34, 197, 94))
        };
        Canvas.SetLeft(beamCore, 92.5);
        Canvas.SetTop(beamCore, 12);
        canvas.Children.Add(beamCore);

        var host = WrapStage(canvas);
        AttachAnimation(host, elapsed =>
        {
            var phase = (elapsed % 4.5) / 4.5;
            var x = 18 + phase * 108;
            Canvas.SetLeft(card, x);
            Canvas.SetLeft(line1, x + 7);
            Canvas.SetLeft(line2, x + 7);
            Canvas.SetLeft(line3, x + 7);
            var redacted = x + 22 >= 94;
            line1.Fill = redacted ? neutral : orange;
            line2.Fill = redacted ? neutral : orange;
        });
        return host;
    }

    public static FrameworkElement CreateAboutRingMarkDemo()
    {
        var mark = RingMark.Geometry;
        var canvas = new Canvas { Width = 64, Height = 64 };
        var scale = 4.0;
        var arcEntries = new List<(RingArc Arc, PathFigure Figure, ArcSegment Segment, ShapePath Shape)>();
        foreach (var arc in mark.Arcs)
        {
            var start = new Point(arc.Start.X * scale, arc.Start.Y * scale);
            var end = new Point(arc.End.X * scale, arc.End.Y * scale);
            var segment = new ArcSegment
            {
                Point = end,
                Size = new Size(arc.Radius * scale, arc.Radius * scale),
                SweepDirection = SweepDirection.Clockwise,
                IsLargeArc = arc.SweepDegrees > 180
            };
            var figure = new PathFigure { StartPoint = start, IsClosed = false };
            figure.Segments.Add(segment);
            var geometry = new PathGeometry();
            geometry.Figures.Add(figure);
            var shape = new ShapePath
            {
                Data = geometry,
                Stroke = AccentBrush(),
                StrokeThickness = mark.StrokeWidth * scale,
                StrokeStartLineCap = PenLineCap.Round,
                StrokeEndLineCap = PenLineCap.Round
            };
            canvas.Children.Add(shape);
            arcEntries.Add((arc, figure, segment, shape));
        }

        var dot = new Ellipse
        {
            Width = mark.DotRadius * 2 * scale,
            Height = mark.DotRadius * 2 * scale,
            Fill = AccentBrush()
        };
        Canvas.SetLeft(dot, (mark.Dot.X - mark.DotRadius) * scale);
        Canvas.SetTop(dot, (mark.Dot.Y - mark.DotRadius) * scale);
        canvas.Children.Add(dot);

        var button = new Button
        {
            Padding = new Thickness(12, 12, 12, 12),
            CornerRadius = new CornerRadius(14),
            Background = new SolidColorBrush(Color.FromArgb(18, 128, 128, 140)),
            BorderBrush = new SolidColorBrush(Color.FromArgb(30, 128, 128, 140)),
            BorderThickness = new Thickness(1),
            Content = canvas
        };
        ToolTipService.SetToolTip(button, "点击重播 AGI Mizar 标志动画");

        var startTime = DateTimeOffset.UtcNow;
        var timer = new DispatcherTimer { Interval = TimeSpan.FromMilliseconds(16) };

        void RenderFrame(double elapsed)
        {
            var brush = AccentBrush();
            var progress = AnimationsEnabled()
                ? RingMark.StaggeredProgress(elapsed, 0.72)
                : new[] { 1.0, 1.0, 1.0, 1.0 };
            for (var i = 0; i < arcEntries.Count; i++)
            {
                var (arc, _, segment, shape) = arcEntries[i];
                var amount = progress[i];
                shape.Stroke = brush;
                shape.Opacity = amount > 0.01 ? 1.0 : 0.0;
                var endPt = arc.PointAt(mark.Center, Math.Max(amount, 0.01));
                segment.Point = new Point(endPt.X * scale, endPt.Y * scale);
                segment.IsLargeArc = arc.SweepDegrees * amount > 180;
            }
            dot.Fill = brush;
            dot.Opacity = AnimationsEnabled()
                ? Math.Clamp((elapsed - 0.56) / 0.22, 0.0, 1.0)
                : 1.0;
            if (elapsed >= 1.15)
            {
                timer.Stop();
            }
        }

        void Replay()
        {
            startTime = DateTimeOffset.UtcNow;
            RenderFrame(AnimationsEnabled() ? 0 : 1.2);
            if (AnimationsEnabled())
            {
                timer.Start();
            }
        }

        timer.Tick += (_, _) => RenderFrame((DateTimeOffset.UtcNow - startTime).TotalSeconds);
        button.Click += (_, _) => Replay();
        button.Loaded += (_, _) => Replay();
        button.Unloaded += (_, _) => timer.Stop();
        return button;
    }

    private static FrameworkElement CreateAccountDemo()
    {
        var canvas = new Canvas { Width = StageWidth, Height = StageHeight };
        var idCard = new Border
        {
            Width = 112,
            Height = 58,
            CornerRadius = new CornerRadius(8),
            Background = new SolidColorBrush(Color.FromArgb(36, 128, 128, 140)),
            BorderBrush = new SolidColorBrush(Color.FromArgb(65, 128, 128, 140)),
            BorderThickness = new Thickness(1)
        };
        Canvas.SetLeft(idCard, 38);
        Canvas.SetTop(idCard, 19);
        canvas.Children.Add(idCard);

        var avatarHalo = new Ellipse { Width = 34, Height = 34, Fill = AccentBrush(46) };
        var avatarCore = new Ellipse { Width = 22, Height = 22, Fill = AccentBrush() };
        Canvas.SetLeft(avatarHalo, 48);
        Canvas.SetTop(avatarHalo, 31);
        Canvas.SetLeft(avatarCore, 54);
        Canvas.SetTop(avatarCore, 37);
        canvas.Children.Add(avatarHalo);
        canvas.Children.Add(avatarCore);

        var bar1 = new Rectangle { Width = 44, Height = 5, RadiusX = 2.5, RadiusY = 2.5, Fill = AccentBrush(195) };
        var bar2 = new Rectangle { Width = 32, Height = 4, RadiusX = 2, RadiusY = 2, Fill = new SolidColorBrush(Color.FromArgb(95, 128, 128, 140)) };
        var bar3 = new Rectangle { Width = 22, Height = 4, RadiusX = 2, RadiusY = 2, Fill = new SolidColorBrush(Color.FromArgb(200, 34, 197, 94)) };
        Canvas.SetLeft(bar1, 90);
        Canvas.SetTop(bar1, 34);
        Canvas.SetLeft(bar2, 90);
        Canvas.SetTop(bar2, 44);
        Canvas.SetLeft(bar3, 90);
        Canvas.SetTop(bar3, 54);
        canvas.Children.Add(bar1);
        canvas.Children.Add(bar2);
        canvas.Children.Add(bar3);

        var orbitDot = new Ellipse { Width = 6, Height = 6, Fill = AccentBrush() };
        canvas.Children.Add(orbitDot);

        var host = WrapStage(canvas);
        AttachAnimation(host, elapsed =>
        {
            var angle = (elapsed % 4.5) / 4.5 * Math.PI * 2;
            Canvas.SetLeft(orbitDot, 65 + Math.Cos(angle) * 20 - 3);
            Canvas.SetTop(orbitDot, 48 + Math.Sin(angle) * 20 - 3);
            avatarCore.Fill = AccentBrush();
            orbitDot.Fill = AccentBrush();
        });
        return host;
    }
}
