//! One clock for the filtered sessions. Keep list order (including keyboard
//! navigation) even when an imported HAR is not sorted by start time.
use egui::text::{LayoutJob, TextFormat, TextWrapping};
use egui::{pos2, vec2, Align2, Color32, FontId, Rect, ScrollArea, Sense, Ui};
use time::OffsetDateTime;

use super::{
    method_color, session_menu, status_color, status_label, SessionAction, Summary, ACCENT, AMBER,
    BLUE, BORDER, MUTED, PURPLE, RED,
};

const ROW: f32 = 27.0;
const MIN_SPAN: f64 = 0.0001;
const PHASES: [(Color32, &str); 8] = [
    (PURPLE, "准备"),
    (MUTED, "调度"),
    (Color32::from_rgb(0xD4, 0xD8, 0x68), "DNS"),
    (AMBER, "TCP"),
    (Color32::from_rgb(0xF5, 0x8E, 0xC3), "TLS"),
    (Color32::from_rgb(0x87, 0xDD, 0x66), "发送"),
    (BLUE, "等待"),
    (ACCENT, "接收"),
];

// Relative seconds avoid the precision loss of converting a UNIX timestamp to f32.
#[derive(Clone, Copy)]
struct Timing {
    start: f64,
    ready: f64,
    headers: f64,
    elapsed: f64,
}

impl Timing {
    fn new(row: &Summary, origin: i128, now: Option<i128>) -> Self {
        let stamp = row.started_at.unix_timestamp_nanos();
        let ready = row.request_ready_after.as_secs_f64();
        let headers = row.response_headers_after.map(|d| d.as_secs_f64());
        // A pending record in an offline archive must never grow with today's clock.
        let elapsed = row.duration.map(|d| d.as_secs_f64()).unwrap_or_else(|| {
            let known = ready.max(headers.unwrap_or_default());
            now.map_or(known, |time| known.max((time - stamp) as f64 * 1e-9))
        });
        Self {
            start: (stamp - origin) as f64 * 1e-9,
            ready: ready.min(elapsed),
            headers: headers.unwrap_or(elapsed).max(ready).min(elapsed),
            elapsed,
        }
    }

    fn boundaries(self, row: &Summary) -> [f64; 8] {
        let mut ends = [self.ready; 8];
        if let Some(net) = row.network {
            let parts = net.parts(std::time::Duration::from_secs_f64(
                (self.headers - self.ready).min(1e16),
            ));
            for (i, part) in parts.iter().take(5).enumerate() {
                ends[i + 1] = (ends[i] + part.as_secs_f64()).min(self.headers);
            }
        }
        ends[6] = self.headers;
        ends[7] = self.elapsed;
        ends
    }

    fn end(self) -> f64 {
        self.start + self.elapsed
    }
}

#[derive(Clone, Copy, Default)]
struct View {
    origin: i128,
    from: f64,
    width: f64,
    last: Option<u64>,
    previous_span: f64,
}

impl View {
    fn fit(&mut self, total: f64) {
        self.from = 0.0;
        self.width = total;
    }

    fn center_on(&mut self, time: f64, width: f64, total: f64) {
        self.width = width.clamp(MIN_SPAN, total);
        self.from = (time - self.width * 0.5).clamp(0.0, total - self.width);
    }

    fn reveal(&mut self, row: Timing, total: f64, focus: bool) {
        let width = if focus {
            row.elapsed * 1.25
        } else {
            self.width.max(row.elapsed * 1.05)
        };
        self.center_on(row.start + row.elapsed / 2.0, width, total);
    }

    fn x(self, t: f64, plot: Rect) -> f32 {
        plot.left() + ((t - self.from) / self.width).clamp(0.0, 1.0) as f32 * plot.width()
    }
}

fn seconds(s: f64) -> String {
    if s >= 3600.0 {
        format!("{:.1} h", s / 3600.0)
    } else if s >= 60.0 {
        format!("{:.1} m", s / 60.0)
    } else if s >= 1.0 {
        format!("{s:.2} s")
    } else if s >= 0.01 || s == 0.0 {
        format!("{:.0} ms", s * 1e3)
    } else if s >= 0.001 {
        format!("{:.2} ms", s * 1e3)
    } else {
        format!("{:.0} µs", s * 1e6)
    }
}

pub(super) fn show(
    ui: &mut Ui,
    rows: &[Summary],
    selected: Option<u64>,
    baseline: Option<super::compare::Base>,
    follow: bool,
    locate: bool,
    live: bool,
) -> Option<SessionAction> {
    let origin = rows
        .iter()
        .map(|r| r.started_at.unix_timestamp_nanos())
        .min()?;
    let now = live.then(|| OffsetDateTime::now_utc().unix_timestamp_nanos());
    let timing = |r: &Summary| Timing::new(r, origin, now);
    let total = rows
        .iter()
        .map(|r| timing(r).end())
        .fold(MIN_SPAN, f64::max);
    let current = selected.and_then(|id| rows.iter().position(|r| r.id == id));
    let id = ui.make_persistent_id(("timeline-view", live));
    let mut view = ui.data_mut(|d| d.get_temp::<View>(id)).unwrap_or_default();
    // A zero stored width means the entire changing time range is visible.
    if view.origin != origin || view.width == 0.0 || view.width >= total {
        view.origin = origin;
        view.fit(total);
    } else {
        view.from = view.from.min(total - view.width);
        if follow
            && (view.last != rows.last().map(|r| r.id)
                || (view.from + view.width - view.previous_span).abs() < MIN_SPAN * 0.1)
        {
            view.from = total - view.width;
        }
    }
    view.last = rows.last().map(|r| r.id);
    view.previous_span = total;
    let mut target = locate.then_some(current).flatten();
    if let Some(index) = target {
        view.reveal(timing(&rows[index]), total, false);
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;
        ui.spacing_mut().button_padding.x = 5.0;
        for (color, name) in PHASES {
            ui.colored_label(color, egui::RichText::new(format!("● {name}")).small());
        }
        ui.separator();
        let center = view.from + view.width * 0.5;
        if ui.small_button("放大").clicked() {
            view.center_on(center, view.width / 2.0, total);
        }
        if ui.small_button("缩小").clicked() {
            view.center_on(center, view.width * 2.0, total);
        }
        if ui
            .add_enabled(current.is_some(), egui::Button::new("聚焦").small())
            .on_hover_text("放大到所选请求的时间段")
            .clicked()
        {
            if let Some(index) = current {
                view.reveal(timing(&rows[index]), total, true);
                target = current;
            }
        }
        if ui.small_button("全览").clicked() {
            view.fit(total);
        }
        if ui.available_width() > 114.0 {
            ui.weak(format!("共 {}", seconds(total)));
        }
    });
    if view.width < total {
        pan(ui, &mut view, total);
    }

    let width = (ui.available_width() - 10.0).max(200.0);
    let column = (width * 0.38).clamp(110.0, 300.0);
    let (axis, _) = ui.allocate_exact_size(vec2(width, 18.0), Sense::hover());
    let plot = Rect::from_min_max(axis.min + vec2(column, 0.0), axis.max - vec2(58.0, 0.0));
    let steps = (plot.width() / 90.0).floor().clamp(1.0, 6.0) as usize;
    let font = FontId::monospace(11.0);
    let title = if view.from > 0.0 {
        format!("起点 +{}", seconds(view.from))
    } else {
        "请求".to_owned()
    };
    ui.painter().text(
        axis.left_center(),
        Align2::LEFT_CENTER,
        title,
        FontId::proportional(12.0),
        MUTED,
    );
    ui.painter().text(
        axis.right_center(),
        Align2::RIGHT_CENTER,
        "耗时",
        FontId::proportional(12.0),
        MUTED,
    );
    for i in 0..=steps {
        let align = if i == 0 {
            Align2::LEFT_CENTER
        } else if i == steps {
            Align2::RIGHT_CENTER
        } else {
            Align2::CENTER_CENTER
        };
        let x = plot.left() + plot.width() * i as f32 / steps as f32;
        ui.painter().text(
            pos2(x, axis.center().y),
            align,
            seconds(view.width * i as f64 / steps as f64),
            font.clone(),
            MUTED,
        );
    }

    let mut action = None;
    ui.spacing_mut().item_spacing.y = 0.0;
    ScrollArea::vertical()
        .id_salt(("timeline-rows", live))
        .auto_shrink([false, false])
        .stick_to_bottom(follow)
        .show_rows(ui, ROW, rows.len(), |ui, range| {
            if let Some(index) = target {
                let offset = (index as f32 - range.start as f32) * ROW;
                let pos = ui.next_widget_position() + vec2(0.0, offset);
                ui.scroll_to_rect(Rect::from_min_size(pos, vec2(width, ROW)), None);
            }
            for index in range {
                let row = &rows[index];
                let time = timing(row);
                let (_, rect) = ui.allocate_space(vec2(width, ROW));
                let active = current == Some(index);
                let response = ui.interact(rect, id.with(row.id), Sense::click());
                let p = ui.painter_at(rect);
                if active || response.hovered() || response.context_menu_opened() {
                    p.rect_filled(
                        rect,
                        3,
                        ui.style()
                            .interact_selectable(&response, active)
                            .weak_bg_fill,
                    );
                } else if index % 2 == 1 {
                    p.rect_filled(rect, 0, ui.visuals().faint_bg_color);
                }
                let label = row_label(row, column - 8.0, ui.visuals().text_color());
                response.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::SelectableLabel,
                        ui.is_enabled(),
                        active,
                        &label.text,
                    )
                });
                let galley = p.layout_job(label);
                p.galley(
                    rect.left_center() - vec2(0.0, galley.size().y * 0.5),
                    galley,
                    MUTED,
                );
                let area = Rect::from_min_max(
                    pos2(plot.left(), rect.top()),
                    pos2(plot.right(), rect.bottom()),
                );
                paint_bar(&p, area, view, time, row, steps);
                let elapsed = if row.duration.is_none() && !live {
                    "…".into()
                } else {
                    seconds(time.elapsed)
                };
                p.text(
                    rect.right_center(),
                    Align2::RIGHT_CENTER,
                    elapsed,
                    font.clone(),
                    if active { ACCENT } else { MUTED },
                );
                if response.clicked() {
                    action = Some(SessionAction::Select(row.id));
                    if response.double_clicked()
                        || time.start > view.from + view.width
                        || time.end() < view.from
                    {
                        view.reveal(time, total, response.double_clicked());
                    }
                }
                response.context_menu(|ui| {
                    action = session_menu(ui, row, baseline);
                });
                response.on_hover_ui(|ui| tooltip(ui, row, time, live));
            }
        });
    if view.width >= total {
        view.width = 0.0;
    }
    ui.data_mut(|d| d.insert_temp(id, view));
    action
}

fn pan(ui: &mut Ui, view: &mut View, total: f64) {
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), 15.0), Sense::click_and_drag());
    let track = rect.shrink2(vec2(1.0, 4.0));
    let width = (track.width() * (view.width / total) as f32).max(15.0);
    let travel = track.width() - width;
    let limit = total - view.width;
    if travel > 0.0 {
        if let Some(pos) = response.interact_pointer_pos() {
            let ratio = ((pos.x - track.left() - width * 0.5) / travel).clamp(0.0, 1.0);
            view.from = f64::from(ratio) * limit;
        }
    }
    ui.painter().rect_filled(track, 4, BORDER);
    let x = track.left() + (view.from / limit) as f32 * travel;
    ui.painter().rect_filled(
        Rect::from_min_size(pos2(x, track.top()), vec2(width, track.height())),
        4,
        ACCENT,
    );
    response.on_hover_text("拖动查看其他时间段，双击请求可聚焦");
}

fn row_label(row: &Summary, width: f32, normal: Color32) -> LayoutJob {
    let mut job = LayoutJob {
        break_on_newline: false,
        ..Default::default()
    };
    let mono = FontId::monospace(12.0);
    if width > 230.0 {
        job.append(
            &format!("#{}", row.id),
            0.0,
            TextFormat::simple(mono.clone(), MUTED),
        );
    }
    if width > 164.0 {
        let method = &row.method[..row.method.floor_char_boundary(7)];
        job.append(
            method,
            5.0,
            TextFormat::simple(mono.clone(), method_color(method)),
        );
    }
    let color = if row.status == 101 && !row.has_error {
        BLUE
    } else {
        status_color(row)
    };
    job.append(&status_label(row), 5.0, TextFormat::simple(mono, color));
    let path = row.path.split('?').next().unwrap_or("/");
    let label = if path == "/" { &row.host } else { path };
    job.append(
        &label[..label.floor_char_boundary(256)],
        7.0,
        TextFormat::simple(FontId::proportional(13.0), normal),
    );
    job.wrap = TextWrapping::truncate_at_width(width);
    job
}

fn paint_bar(p: &egui::Painter, area: Rect, view: View, time: Timing, row: &Summary, steps: usize) {
    let y = area.center().y;
    for i in 0..=steps {
        let x = area.left() + area.width() * i as f32 / steps as f32;
        p.vline(x, area.y_range(), (1.0, BORDER));
    }
    if time.end() < view.from || time.start > view.from + view.width {
        let (pos, align, arrow) = if time.end() < view.from {
            (area.left_center(), Align2::LEFT_CENTER, "◀")
        } else {
            (area.right_center(), Align2::RIGHT_CENTER, "▶")
        };
        p.text(pos, align, arrow, FontId::proportional(10.0), MUTED);
        return;
    }
    let mut left = view.x(time.start, area);
    let start_x = left;
    for (i, end) in time.boundaries(row).into_iter().enumerate() {
        let right = view.x(time.start + end, area);
        if right > left {
            p.rect_filled(
                Rect::from_min_max(pos2(left, y - 5.0), pos2(right, y + 5.0)),
                0,
                PHASES[i].0,
            );
        }
        left = right;
    }
    if row.has_error || row.duration.is_none() || left - start_x < 2.0 {
        let color = if row.has_error {
            RED
        } else if row.duration.is_none() {
            AMBER
        } else {
            status_color(row)
        };
        p.circle_filled(pos2(left, y), 2.7, color);
    }
}

fn tooltip(ui: &mut Ui, row: &Summary, time: Timing, live: bool) {
    ui.set_max_width(460.0);
    ui.strong(format!(
        "#{}  {}  {}",
        row.id,
        row.method,
        status_label(row)
    ));
    let path = &row.path[..row.path.floor_char_boundary(1024)];
    ui.label(format!("{}://{}{path}", row.scheme, row.host));
    let end = match row.duration {
        Some(_) => format!("共 {}", seconds(time.elapsed)),
        None if live => format!("进行中 · {}", seconds(time.elapsed)),
        None => "快照未记录完成时间".into(),
    };
    ui.weak(format!("开始 +{}  ·  {end}", seconds(time.start)));
    if let Some(p) = &row.process {
        ui.weak(format!("{}  ·  PID {}", p.name, p.pid));
    }
    if row.network.is_some_and(|net| net.reused == Some(true)) {
        ui.weak("复用已有连接");
    }
    let mut left = 0.;
    for ((color, label), right) in PHASES.into_iter().zip(time.boundaries(row)) {
        if right > left {
            let name = if label == "接收" && row.status == 101 {
                "WebSocket 连接"
            } else {
                label
            };
            ui.colored_label(color, format!("{name}  {}", seconds(right - left)));
        }
        left = right;
    }
    ui.weak("双击聚焦该请求，右键打开会话菜单");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn row(id: u64, start_ms: i64) -> Summary {
        Summary {
            grpc: false,
            grpc_status: None,
            request_version: http::Version::HTTP_11,
            process: None,
            network: None,
            started_at: OffsetDateTime::UNIX_EPOCH + time::Duration::milliseconds(start_ms),
            request_ready_after: Duration::from_millis(20),
            response_headers_after: Some(Duration::from_millis(70)),
            duration: Some(Duration::from_millis(100)),
            id,
            updated: 1,
            scheme: "https".into(),
            method: "GET".into(),
            status: 200,
            has_error: false,
            host: "api.test".into(),
            path: format!("/row{id}"),
            content_type: "text/plain".into(),
            resp_size: 30,
        }
    }

    #[test]
    fn phase_boundaries_share_a_clock_and_archive_endpoints_are_frozen() {
        let mut req = row(1, 125);
        let origin = row(2, 100).started_at.unix_timestamp_nanos();
        let t = Timing::new(&req, origin, None);
        assert!((t.start - 0.025).abs() < 1e-9);
        assert!((t.end() - 0.125).abs() < 1e-9);
        assert!((t.headers - t.ready - 0.050).abs() < 1e-9);
        assert!((t.elapsed - t.headers - 0.030).abs() < 1e-9);
        req.duration = None;
        let live = Timing::new(&req, origin, Some(625_000_000));
        assert_eq!(live.elapsed, 0.5);
        let frozen = Timing::new(&req, origin, None);
        assert_eq!(frozen.elapsed, 0.07);
        req.response_headers_after = None;
        assert_eq!(Timing::new(&req, origin, None).elapsed, 0.020);
        req.duration = Some(Duration::ZERO);
        let zero = Timing::new(&req, origin, None);
        assert_eq!((zero.ready, zero.headers, zero.elapsed), (0.0, 0.0, 0.0));
    }

    #[test]
    fn network_segments_are_monotonic_and_cannot_outgrow_headers() {
        let mut req = row(1, 0);
        let ms = Duration::from_millis;
        req.network = Some(crate::store::NetworkTiming {
            before: ms(2),
            dns: Some(ms(3)),
            tcp: Some(ms(5)),
            tls: Some(ms(10)),
            send: Some(ms(9)),
            ..Default::default()
        });
        let t = Timing::new(&req, 0, None);
        assert_eq!(
            t.boundaries(&req).map(|v| (v * 1e3).round() as u64),
            [20, 22, 25, 30, 40, 49, 70, 100]
        );
        req.network.as_mut().unwrap().tls = Some(Duration::MAX);
        let ends = t.boundaries(&req);
        assert!(ends.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(ends[5], t.headers);
    }

    #[test]
    fn focus_and_clipping_handle_extreme_time_ranges() {
        let mut view = View::default();
        let t = Timing::new(&row(1, 900_000), 0, None);
        view.reveal(t, 905.0, true);
        let plot = Rect::from_min_size(pos2(24.0, 0.0), vec2(200.0, 20.0));
        assert_eq!(view.x(0.0, plot), 24.0);
        assert_eq!(view.x(904.0, plot), 224.0);
        assert!((view.x(t.end(), plot) - view.x(t.start, plot) - 160.0).abs() < 0.01);
        view.center_on(0.0, 0.0, MIN_SPAN);
        assert_eq!((view.from, view.width), (0.0, MIN_SPAN));
    }

    #[test]
    fn compact_waterfall_keeps_controls_visible_and_rows_clickable() {
        use egui::{Event, Modifiers, PointerButton, Pos2, RawInput};
        let ctx = egui::Context::default();
        super::super::install_fonts(&ctx);
        super::super::apply_style(&ctx);
        let rows = [row(1, 0), row(2, 25), row(3, 1000)];
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(360.0, 320.0));
        let mut result = None;
        let mut frame = |events| {
            let input = RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            ctx.run(input, |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| {
                        if let Some(action) = show(ui, &rows, Some(2), None, false, false, false) {
                            result = Some(action);
                        }
                    });
            })
        };
        for _ in 0..3 {
            frame(Vec::new());
        }
        let visible = |output: &egui::FullOutput, name: &str| {
            let text = output
                .shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.text().contains(name) => Some(t),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing {name}"));
            let rect = Rect::from_min_size(text.pos, text.galley.size());
            assert!(screen.contains_rect(rect), "{name} outside screen {rect:?}");
            rect.center()
        };
        let mut click = |pos| {
            for pressed in [false, true, false] {
                frame(vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed,
                        modifiers: Modifiers::NONE,
                    },
                ]);
            }
            frame(Vec::new())
        };
        let first = click(pos2(2.0, 2.0));
        visible(&first, "全览");
        let focused = click(visible(&first, "聚焦"));
        visible(&focused, "125 ms");
        let fit = click(visible(&focused, "全览"));
        visible(&fit, "1.10 s");
        click(visible(&fit, "/row3"));
        assert!(matches!(result, Some(SessionAction::Select(3))));
    }
}
