use std::cell::Cell;
use std::f64::consts::{FRAC_PI_2, PI, TAU};
use std::rc::Rc;
use std::time::Instant;

use gtk::cairo;
use gtk::prelude::*;
use gtk4 as gtk;

use crate::models::SettingsTab;
use crate::ring_mark::RingMark;

pub fn hero(tab: SettingsTab) -> gtk::Widget {
    let area = gtk::DrawingArea::new();
    area.set_content_width(520);
    area.set_content_height(112);
    area.set_hexpand(true);
    let started = Rc::new(Cell::new(Instant::now()));
    let draw_started = started.clone();
    area.set_draw_func(move |_widget, context, width, height| {
        let enabled = animations_enabled();
        let elapsed = if enabled {
            draw_started.get().elapsed().as_secs_f64()
        } else if matches!(tab, SettingsTab::About) {
            1.4
        } else {
            1.8
        };
        draw_hero(context, width, height, tab, elapsed);
    });
    if matches!(tab, SettingsTab::About) {
        area.set_tooltip_text(Some("点击重播 AGI Mizar 标志动画"));
        let click = gtk::GestureClick::new();
        let replay_started = started.clone();
        let replay_area = area.clone();
        click.connect_released(move |_, _, _, _| {
            replay_started.set(Instant::now());
            replay_area.queue_draw();
        });
        area.add_controller(click);
    }
    area.add_tick_callback(move |widget, _| {
        if animations_enabled() && widget.is_mapped() {
            widget.queue_draw();
        }
        gtk::glib::ControlFlow::Continue
    });
    area.upcast()
}

fn animations_enabled() -> bool {
    gtk::Settings::default()
        .map(|settings| settings.is_gtk_enable_animations())
        .unwrap_or(true)
}

fn rounded_rect(context: &cairo::Context, x: f64, y: f64, width: f64, height: f64, radius: f64) {
    let r = radius.min(width * 0.5).min(height * 0.5).max(0.0);
    context.new_sub_path();
    context.arc(x + width - r, y + r, r, -FRAC_PI_2, 0.0);
    context.arc(x + width - r, y + height - r, r, 0.0, FRAC_PI_2);
    context.arc(x + r, y + height - r, r, FRAC_PI_2, PI);
    context.arc(x + r, y + r, r, PI, PI + FRAC_PI_2);
    context.close_path();
}

fn quad_point(p0: (f64, f64), c: (f64, f64), p1: (f64, f64), t: f64) -> (f64, f64) {
    let mt = 1.0 - t;
    (
        mt * mt * p0.0 + 2.0 * mt * t * c.0 + t * t * p1.0,
        mt * mt * p0.1 + 2.0 * mt * t * c.1 + t * t * p1.1,
    )
}

fn draw_quad_curve(context: &cairo::Context, p0: (f64, f64), c: (f64, f64), p1: (f64, f64)) {
    // Convert quadratic Bezier (p0, c, p1) to cubic Bezier for Cairo.
    let c1 = (
        p0.0 + (2.0 / 3.0) * (c.0 - p0.0),
        p0.1 + (2.0 / 3.0) * (c.1 - p0.1),
    );
    let c2 = (
        p1.0 + (2.0 / 3.0) * (c.0 - p1.0),
        p1.1 + (2.0 / 3.0) * (c.1 - p1.1),
    );
    context.move_to(p0.0, p0.1);
    context.curve_to(c1.0, c1.1, c2.0, c2.1, p1.0, p1.1);
}

fn draw_hero(context: &cairo::Context, width: i32, height: i32, tab: SettingsTab, elapsed: f64) {
    let w = f64::from(width.max(1));
    let h = f64::from(height.max(1));
    let dark = adw::StyleManager::default().is_dark();

    // Backdrop card container
    if dark {
        context.set_source_rgba(1.0, 1.0, 1.0, 0.055);
    } else {
        context.set_source_rgba(0.08, 0.20, 0.32, 0.05);
    }
    rounded_rect(
        context,
        4.0,
        4.0,
        (w - 8.0).max(0.0),
        (h - 8.0).max(0.0),
        12.0,
    );
    let _ = context.fill();

    // Centered stage frame (176x88)
    let stage_w = 180.0_f64.min((w - 24.0).max(120.0));
    let stage_h = 88.0_f64.min((h - 20.0).max(64.0));
    let stage_x = (w - stage_w) * 0.5;
    let stage_y = (h - stage_h) * 0.5;
    let _ = context.save();
    context.translate(stage_x, stage_y);

    match tab {
        SettingsTab::Appearance => draw_appearance(context, stage_w, stage_h, elapsed),
        SettingsTab::Startup => draw_startup(context, stage_w, stage_h, elapsed, dark),
        SettingsTab::Approval => draw_approval(context, stage_w, stage_h, elapsed, dark),
        SettingsTab::Server => draw_server(context, stage_w, stage_h, elapsed, dark),
        SettingsTab::Devices => draw_devices(context, stage_w, stage_h, elapsed, dark),
        SettingsTab::Privacy => draw_privacy(context, stage_w, stage_h, elapsed, dark),
        SettingsTab::About => draw_ring_mark(context, stage_w, stage_h, elapsed),
        SettingsTab::Account => draw_account(context, stage_w, stage_h, elapsed),
    }

    let _ = context.restore();
}

fn draw_appearance(context: &cairo::Context, w: f64, h: f64, elapsed: f64) {
    let phase = elapsed.rem_euclid(5.5) / 5.5;
    let win_x = 12.0;
    let win_y = 8.0;
    let win_w = w - 24.0;
    let win_h = h - 16.0;

    let draw_window = |dark_half: bool| {
        if dark_half {
            context.set_source_rgb(0.11, 0.11, 0.13);
        } else {
            context.set_source_rgb(0.99, 0.99, 1.0);
        }
        rounded_rect(context, win_x, win_y, win_w, win_h, 8.0);
        let _ = context.fill();

        // Sidebar
        if dark_half {
            context.set_source_rgb(0.15, 0.15, 0.18);
        } else {
            context.set_source_rgb(0.92, 0.93, 0.95);
        }
        rounded_rect(context, win_x + 1.0, win_y + 1.0, 38.0, win_h - 2.0, 6.0);
        let _ = context.fill();

        // Active sidebar pill
        if dark_half {
            context.set_source_rgb(0.22, 0.74, 0.97);
        } else {
            context.set_source_rgb(0.04, 0.47, 0.68);
        }
        rounded_rect(context, win_x + 7.0, win_y + 24.0, 26.0, 8.0, 4.0);
        let _ = context.fill();

        // 3x3 heatmap dots
        for row in 0..3 {
            for col in 0..3 {
                let bright = row == col;
                if bright {
                    if dark_half {
                        context.set_source_rgba(0.22, 0.74, 0.97, 0.85);
                    } else {
                        context.set_source_rgba(0.04, 0.47, 0.68, 0.85);
                    }
                } else if dark_half {
                    context.set_source_rgba(1.0, 1.0, 1.0, 0.24);
                } else {
                    context.set_source_rgba(0.0, 0.0, 0.0, 0.18);
                }
                rounded_rect(
                    context,
                    win_x + 52.0 + f64::from(col) * 10.0,
                    win_y + 13.0 + f64::from(row) * 9.0,
                    5.5,
                    5.5,
                    1.5,
                );
                let _ = context.fill();
            }
        }

        // Accent CTA pill
        let cta_w = 38.0 + (phase * TAU).sin() * 3.5;
        if dark_half {
            context.set_source_rgb(0.22, 0.74, 0.97);
        } else {
            context.set_source_rgb(0.04, 0.47, 0.68);
        }
        rounded_rect(context, win_x + 52.0, win_y + win_h - 18.0, cta_w, 9.0, 4.5);
        let _ = context.fill();
    };

    draw_window(false);

    let sweep = 0.25 + 0.50 * (0.5 + 0.5 * (phase * TAU - FRAC_PI_2).sin());
    let cut_x = win_x + win_w * sweep;
    let _ = context.save();
    context.move_to(cut_x + 12.0, win_y);
    context.line_to(win_x + win_w, win_y);
    context.line_to(win_x + win_w, win_y + win_h);
    context.line_to(cut_x - 12.0, win_y + win_h);
    context.close_path();
    context.clip();
    draw_window(true);
    let _ = context.restore();

    context.set_source_rgba(1.0, 1.0, 1.0, 0.55);
    context.set_line_width(1.2);
    context.move_to(cut_x + 12.0, win_y);
    context.line_to(cut_x - 12.0, win_y + win_h);
    let _ = context.stroke();
}

fn draw_startup(context: &cairo::Context, w: f64, h: f64, elapsed: f64, dark: bool) {
    let phase = elapsed.rem_euclid(4.8) / 4.8;
    let sx = 12.0;
    let sy = 8.0;
    let sw = w - 24.0;
    let sh = h - 16.0;

    if dark {
        context.set_source_rgb(0.12, 0.12, 0.14);
    } else {
        context.set_source_rgb(0.99, 0.99, 1.0);
    }
    rounded_rect(context, sx, sy, sw, sh, 8.0);
    let _ = context.fill();

    // Top bar divider
    context.set_source_rgba(0.5, 0.55, 0.62, 0.28);
    context.set_line_width(0.8);
    context.move_to(sx, sy + 12.0);
    context.line_to(sx + sw, sy + 12.0);
    let _ = context.stroke();

    // Status icon + pulse ring
    let cx = sx + sw - 14.0;
    let cy = sy + 6.0;
    let pulse = 4.0 + 3.5 * (phase * 1.5).rem_euclid(1.0);
    context.set_source_rgba(0.04, 0.47, 0.68, 0.55);
    context.set_line_width(1.1);
    context.new_sub_path();
    context.arc(cx, cy, pulse, 0.0, TAU);
    let _ = context.stroke();
    context.set_source_rgb(0.04, 0.47, 0.68);
    context.new_sub_path();
    context.arc(cx, cy, 2.3, 0.0, TAU);
    let _ = context.fill();

    // Main window shrinking in silent mode
    let silent = phase < 0.45;
    let win_w = if silent { 48.0 } else { 66.0 };
    let win_h = if silent { 24.0 } else { 34.0 };
    let win_x = sx + (sw - win_w) * 0.44;
    let win_y = sy + 18.0 + (36.0 - win_h) * 0.5;
    context.set_source_rgba(0.45, 0.50, 0.58, if silent { 0.22 } else { 0.34 });
    rounded_rect(context, win_x, win_y, win_w, win_h, 6.0);
    let _ = context.fill();

    // Tray quick-menu card
    let pop_x = sx + sw - 38.0;
    let pop_y = sy + 16.0;
    context.set_source_rgba(0.04, 0.47, 0.68, 0.18 + 0.12 * (phase * TAU).sin());
    rounded_rect(context, pop_x, pop_y, 30.0, 28.0, 5.0);
    let _ = context.fill();

    // Bottom dock bar + active indicator
    context.set_source_rgba(0.5, 0.55, 0.62, 0.25);
    rounded_rect(context, sx + sw * 0.5 - 30.0, sy + sh - 9.0, 60.0, 5.0, 2.5);
    let _ = context.fill();
    context.set_source_rgb(0.04, 0.47, 0.68);
    rounded_rect(context, sx + sw * 0.5 - 6.0, sy + sh - 8.5, 12.0, 4.0, 2.0);
    let _ = context.fill();
}

fn draw_approval(context: &cairo::Context, w: f64, h: f64, elapsed: f64, dark: bool) {
    let phase = elapsed.rem_euclid(4.5) / 4.5;
    let active_idx = (phase * 5.0) as usize % 5;
    let widths = [20.0, 30.0, 24.0, 32.0, 22.0];
    for (idx, bar_w) in widths.into_iter().enumerate() {
        let y = 14.0 + idx as f64 * 13.0;
        if idx == active_idx {
            context.set_source_rgba(0.04, 0.47, 0.68, 0.90);
        } else if dark {
            context.set_source_rgba(1.0, 1.0, 1.0, 0.25);
        } else {
            context.set_source_rgba(0.0, 0.0, 0.0, 0.20);
        }
        rounded_rect(context, 12.0, y, bar_w, 3.8, 1.9);
        let _ = context.fill();
    }

    let cx = w * 0.5;
    let cy = h * 0.5;
    let scale = 1.0 + 0.09 * (phase * TAU).sin();
    context.set_source_rgba(0.04, 0.47, 0.68, 0.24);
    context.set_line_width(1.3);
    context.new_sub_path();
    context.arc(cx, cy, 19.0 * scale, 0.0, TAU);
    let _ = context.stroke();
    context.set_source_rgba(0.04, 0.47, 0.68, 0.48);
    context.new_sub_path();
    context.arc(cx, cy, 13.0, 0.0, TAU);
    let _ = context.stroke();
    context.set_source_rgb(0.04, 0.47, 0.68);
    rounded_rect(context, cx - 8.0, cy - 8.0, 16.0, 16.0, 5.0);
    let _ = context.fill();

    // Right mini phone summary card + green checkmark
    let px = w - 44.0;
    let py = 16.0;
    if dark {
        context.set_source_rgb(0.18, 0.18, 0.21);
    } else {
        context.set_source_rgb(1.0, 1.0, 1.0);
    }
    rounded_rect(context, px, py, 32.0, 56.0, 7.0);
    let _ = context.fill();
    context.set_source_rgb(0.04, 0.47, 0.68);
    rounded_rect(context, px + 6.0, py + 12.0, 20.0, 3.8, 1.9);
    let _ = context.fill();
    context.set_source_rgb(0.14, 0.74, 0.36);
    context.set_line_width(2.0);
    context.set_line_cap(cairo::LineCap::Round);
    context.set_line_join(cairo::LineJoin::Round);
    context.move_to(px + 11.0, py + 41.0);
    context.line_to(px + 15.0, py + 45.0);
    context.line_to(px + 22.0, py + 37.0);
    let _ = context.stroke();
}

fn draw_server(context: &cairo::Context, w: f64, h: f64, elapsed: f64, dark: bool) {
    let phase = elapsed.rem_euclid(4.0) / 4.0;
    let left = (26.0, h * 0.5);
    let right = (w - 26.0, h * 0.5);
    let center = (w * 0.5, h * 0.5);
    let top_ctrl = (center.0, 10.0);
    let bot_ctrl = (center.0, h - 10.0);

    context.set_source_rgba(0.45, 0.52, 0.62, 0.42);
    context.set_line_width(1.2);
    draw_quad_curve(context, left, top_ctrl, right);
    let _ = context.stroke();
    draw_quad_curve(context, right, bot_ctrl, left);
    let _ = context.stroke();

    let p_top = quad_point(left, top_ctrl, right, phase);
    let p_bot = quad_point(right, bot_ctrl, left, (phase + 0.5).rem_euclid(1.0));
    context.set_source_rgb(0.04, 0.47, 0.68);
    context.new_sub_path();
    context.arc(p_top.0, p_top.1, 2.8, 0.0, TAU);
    let _ = context.fill();
    context.set_source_rgba(0.04, 0.47, 0.68, 0.8);
    context.new_sub_path();
    context.arc(p_bot.0, p_bot.1, 2.8, 0.0, TAU);
    let _ = context.fill();

    // Central relay hub
    context.set_source_rgba(0.04, 0.47, 0.68, 0.20);
    context.new_sub_path();
    context.arc(center.0, center.1, 14.0, 0.0, TAU);
    let _ = context.fill();
    context.set_source_rgb(0.04, 0.47, 0.68);
    context.new_sub_path();
    context.arc(center.0, center.1, 5.5, 0.0, TAU);
    let _ = context.fill();

    // Endpoints
    if dark {
        context.set_source_rgb(0.20, 0.20, 0.23);
    } else {
        context.set_source_rgb(1.0, 1.0, 1.0);
    }
    rounded_rect(context, 10.0, center.1 - 8.0, 26.0, 16.0, 5.0);
    let _ = context.fill();
    rounded_rect(context, w - 30.0, center.1 - 10.0, 18.0, 20.0, 5.0);
    let _ = context.fill();
}

fn draw_devices(context: &cairo::Context, w: f64, h: f64, elapsed: f64, dark: bool) {
    let phase = elapsed.rem_euclid(4.4) / 4.4;
    let center = (w * 0.5, h * 0.5);
    let endpoints = [
        ((26.0, 20.0), (24.0, 14.0), true),
        ((w - 26.0, 20.0), (24.0, 14.0), true),
        ((28.0, h - 20.0), (14.0, 20.0), true),
        ((w - 28.0, h - 20.0), (14.0, 20.0), false),
    ];
    for (idx, (pos, _, online)) in endpoints.into_iter().enumerate() {
        let ctrl = ((pos.0 + center.0) * 0.5, pos.1);
        if online {
            context.set_source_rgba(0.14, 0.74, 0.36, 0.48);
            context.set_dash(&[], 0.0);
        } else {
            context.set_source_rgba(0.5, 0.55, 0.62, 0.38);
            context.set_dash(&[3.0, 3.0], 0.0);
        }
        context.set_line_width(1.2);
        draw_quad_curve(context, pos, ctrl, center);
        let _ = context.stroke();
        context.set_dash(&[], 0.0);
        if online {
            let t = (phase + idx as f64 * 0.25).rem_euclid(1.0);
            let pt = quad_point(pos, ctrl, center, t);
            context.set_source_rgb(0.14, 0.74, 0.36);
            context.new_sub_path();
            context.arc(pt.0, pt.1, 2.4, 0.0, TAU);
            let _ = context.fill();
        }
    }

    // Center hub
    context.set_source_rgba(0.04, 0.47, 0.68, 0.22);
    context.new_sub_path();
    context.arc(center.0, center.1, 13.0, 0.0, TAU);
    let _ = context.fill();
    context.set_source_rgb(0.04, 0.47, 0.68);
    context.new_sub_path();
    context.arc(center.0, center.1, 5.0, 0.0, TAU);
    let _ = context.fill();

    // Device nodes
    for (pos, size, online) in endpoints {
        if dark {
            context.set_source_rgb(0.20, 0.20, 0.23);
        } else {
            context.set_source_rgb(1.0, 1.0, 1.0);
        }
        rounded_rect(
            context,
            pos.0 - size.0 * 0.5,
            pos.1 - size.1 * 0.5,
            size.0,
            size.1,
            4.0,
        );
        let _ = context.fill();
        if online {
            context.set_source_rgb(0.14, 0.74, 0.36);
            context.new_sub_path();
            context.arc(
                pos.0 + size.0 * 0.5 - 1.0,
                pos.1 - size.1 * 0.5 + 1.0,
                2.5,
                0.0,
                TAU,
            );
            let _ = context.fill();
        }
    }
}

fn draw_privacy(context: &cairo::Context, w: f64, h: f64, elapsed: f64, dark: bool) {
    let phase = elapsed.rem_euclid(4.5) / 4.5;
    let beam_x = w * 0.5;
    let card_x = 16.0 + phase * (w - 76.0);
    let card_y = h * 0.5 - 18.0;

    if dark {
        context.set_source_rgb(0.20, 0.20, 0.23);
    } else {
        context.set_source_rgb(1.0, 1.0, 1.0);
    }
    rounded_rect(context, card_x, card_y, 42.0, 36.0, 7.0);
    let _ = context.fill();

    let rows = [(8.0, 24.0, true), (16.0, 18.0, true), (24.0, 26.0, false)];
    for (dy, bw, sensitive) in rows {
        let bx = card_x + 7.0;
        let by = card_y + dy;
        if sensitive {
            // Left of beam: sensitive orange
            let _ = context.save();
            context.rectangle(0.0, 0.0, beam_x, h);
            context.clip();
            context.set_source_rgb(0.96, 0.46, 0.12);
            rounded_rect(context, bx, by, bw, 3.8, 1.9);
            let _ = context.fill();
            let _ = context.restore();

            // Right of beam: redacted neutral
            let _ = context.save();
            context.rectangle(beam_x, 0.0, w - beam_x, h);
            context.clip();
            context.set_source_rgba(0.5, 0.54, 0.60, 0.45);
            rounded_rect(context, bx, by, bw, 3.8, 1.9);
            let _ = context.fill();
            let _ = context.restore();
        } else {
            context.set_source_rgba(0.5, 0.54, 0.60, 0.45);
            rounded_rect(context, bx, by, bw, 3.8, 1.9);
            let _ = context.fill();
        }
    }

    // Vertical green redaction curtain
    context.set_source_rgba(0.14, 0.76, 0.36, 0.22);
    rounded_rect(context, beam_x - 4.5, 10.0, 9.0, h - 20.0, 4.5);
    let _ = context.fill();
    context.set_source_rgb(0.14, 0.76, 0.36);
    rounded_rect(context, beam_x - 1.5, 10.0, 3.0, h - 20.0, 1.5);
    let _ = context.fill();
}

fn draw_account(context: &cairo::Context, w: f64, h: f64, elapsed: f64) {
    let phase = elapsed.rem_euclid(4.0) / 4.0;
    let cx = w * 0.5;
    let cy = h * 0.5;
    let outer_r = 28.0 + (phase * TAU).sin() * 4.0;
    context.set_source_rgba(0.04, 0.47, 0.68, 0.28);
    context.set_line_width(1.4);
    context.new_sub_path();
    context.arc(cx, cy, outer_r, 0.0, TAU);
    let _ = context.stroke();

    context.set_source_rgba(0.04, 0.47, 0.68, 0.18);
    context.new_sub_path();
    context.arc(cx, cy, 20.0, 0.0, TAU);
    let _ = context.fill();

    context.set_source_rgb(0.04, 0.47, 0.68);
    context.new_sub_path();
    context.arc(cx, cy, 10.0, 0.0, TAU);
    let _ = context.fill();
}

fn draw_ring_mark(context: &cairo::Context, w: f64, h: f64, elapsed: f64) {
    let mark = RingMark::geometry();
    let progress = RingMark::staggered_progress(elapsed.min(1.2), 0.72);
    let scale = 4.0;
    let origin_x = (w - 16.0 * scale) * 0.5;
    let origin_y = (h - 16.0 * scale) * 0.5;
    context.set_line_width(mark.stroke_width * scale);
    context.set_line_cap(cairo::LineCap::Round);
    context.set_source_rgb(0.04, 0.47, 0.68);
    for (arc, amount) in mark.arcs.iter().zip(progress) {
        if amount <= 0.005 {
            continue;
        }
        let start = (arc.start.y - mark.center.y).atan2(arc.start.x - mark.center.x);
        let end = (arc.end.y - mark.center.y).atan2(arc.end.x - mark.center.x);
        let sweep = (end - start).rem_euclid(TAU);
        context.new_sub_path();
        context.arc(
            origin_x + mark.center.x * scale,
            origin_y + mark.center.y * scale,
            arc.radius * scale,
            start,
            start + sweep * amount,
        );
        let _ = context.stroke();
    }
    let dot_alpha = ((elapsed - 0.56) / 0.22).clamp(0.0, 1.0);
    context.set_source_rgba(0.04, 0.47, 0.68, dot_alpha);
    context.new_sub_path();
    context.arc(
        origin_x + mark.dot.x * scale,
        origin_y + mark.dot.y * scale,
        mark.dot_radius * scale,
        0.0,
        TAU,
    );
    let _ = context.fill();
}
