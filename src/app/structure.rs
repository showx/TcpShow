use std::collections::{BTreeMap, BTreeSet, HashSet};

use egui::text::{LayoutJob, TextFormat, TextWrapping};
use egui::{vec2, Align2, FontId, Id, Rect, Response, ScrollArea, Sense, Ui};

use super::{
    method_color, session_menu, status_color, status_label, SessionAction, Summary, ACCENT, MUTED,
};

const ROW_HEIGHT: f32 = 26.0;
const OTHERS: &str = "其他主机";

pub(super) fn origin(row: &Summary) -> String {
    format!("{}://{}", row.scheme, row.host).to_ascii_lowercase()
}
const MAX_SEGMENTS: usize = 10;

#[derive(Default)]
struct Node {
    count: usize,
    children: BTreeMap<String, Node>,
    requests: Vec<usize>,
}

impl Node {
    fn build(summaries: &[Summary]) -> Self {
        let mut root = Self::default();
        for (index, request) in summaries.iter().enumerate() {
            let mut node = root.children.entry(origin(request)).or_default();
            node.count += 1;
            let path = request.path.split('?').next().unwrap_or_default();
            // Keep empty segments and the entire tail of an unusually deep path.
            for part in path
                .strip_prefix('/')
                .unwrap_or(path)
                .splitn(MAX_SEGMENTS, '/')
            {
                node = node.children.entry(format!("/{part}")).or_default();
                node.count += 1;
            }
            node.requests.push(index);
        }
        root
    }

    fn flatten(self, parent: Id, depth: usize, rows: &mut Vec<Row>) {
        for (label, group) in self.children {
            // A unique endpoint can be selected directly, without another disclosure.
            let key = parent.with(&label);
            let mut level = depth;
            if depth == 0
                || !label.starts_with('/')
                || group.count > 1
                || !group.children.is_empty()
            {
                rows.push(Row::Group {
                    key,
                    depth,
                    label,
                    count: group.count,
                });
                level += 1;
            }
            for &index in &group.requests {
                rows.push(Row::Request {
                    depth: level,
                    index,
                });
            }
            group.flatten(key, level, rows);
        }
    }
}

enum Row {
    Group {
        key: Id,
        depth: usize,
        label: String,
        count: usize,
    },
    Request {
        depth: usize,
        index: usize,
    },
}

// Show the final segment with its query, even when the query contains slashes.
fn endpoint(path: &str) -> &str {
    let before_query = path.split('?').next().unwrap_or_default();
    let start = before_query
        .match_indices('/')
        .take(MAX_SEGMENTS)
        .last()
        .map_or(0, |(offset, _)| offset);
    &path[start..]
}

impl Row {
    fn group_key(&self) -> Option<Id> {
        match self {
            Row::Group { key, .. } => Some(*key),
            Row::Request { .. } => None,
        }
    }

    fn show(&self, ui: &mut Ui, tree: &Structure, summaries: &[Summary]) -> Response {
        let (_, rect) = ui.allocate_space(vec2(ui.available_width(), ROW_HEIGHT));
        let mut job = LayoutJob {
            break_on_newline: false,
            ..Default::default()
        };
        let mut append = |text: &str, gap, font, color| {
            // Bound text layout for very long request targets.
            let text = &text[..text.floor_char_boundary(2048)];
            job.append(text, gap, TextFormat::simple(font, color));
        };
        let mono = FontId::monospace(13.0);
        let label = FontId::proportional(14.0);
        let normal = ui.visuals().text_color();
        let (id, depth, badge, active) = match self {
            Row::Group {
                key,
                depth,
                label: name,
                count,
            } => {
                let arrow = if tree.expanded.contains(key) {
                    "▼"
                } else {
                    "▶"
                };
                append(arrow, 0.0, FontId::proportional(11.0), MUTED);
                if tree.focused.contains(name) {
                    append("★", 5.0, label.clone(), ACCENT);
                }
                append(
                    name,
                    7.0,
                    label,
                    if !name.starts_with('/') {
                        ACCENT
                    } else {
                        normal
                    },
                );
                (*key, *depth, count.to_string(), false)
            }
            Row::Request { index, depth } => {
                let s = &summaries[*index];
                append(
                    &format!("{:<6}", s.method),
                    0.0,
                    mono.clone(),
                    method_color(&s.method),
                );
                append(&status_label(s), 6.0, mono.clone(), status_color(s));
                append(endpoint(&s.path), 10.0, label, normal);
                (
                    Id::new(("structure-request", s.id)),
                    *depth,
                    format!("#{}", s.id),
                    tree.selection == Some(s.id),
                )
            }
        };
        let response = ui.interact(rect, id, Sense::click());
        response.widget_info(|| {
            let (kind, selected) = match self {
                Row::Group { .. } => (
                    egui::WidgetType::CollapsingHeader,
                    tree.expanded.contains(&id),
                ),
                Row::Request { .. } => (egui::WidgetType::SelectableLabel, active),
            };
            egui::WidgetInfo::selected(kind, ui.is_enabled(), selected, &job.text)
        });
        let p = ui.painter_at(rect);
        if active || response.hovered() || response.has_focus() || response.context_menu_opened() {
            let fill = ui
                .style()
                .interact_selectable(&response, active)
                .weak_bg_fill;
            p.rect_filled(rect, 4, fill);
        }
        let right = rect.right_center() - vec2(12.0, 0.0);
        let end = p.text(right, Align2::RIGHT_CENTER, badge, mono, MUTED);
        let indent = (rect.width() / 40.0).min(15.0);
        let left = rect.left_center() + vec2(6.0 + depth as f32 * indent, 0.0);
        job.wrap = TextWrapping::truncate_at_width((end.left() - left.x - 8.0).max(1.0));
        let galley = p.layout_job(job);
        p.galley(
            Align2::LEFT_CENTER.anchor_size(left, galley.size()).min,
            galley,
            normal,
        );
        response
    }
}

#[derive(Default)]
pub(super) struct Structure {
    pub(super) focused: BTreeSet<String>,
    pub(super) only: bool,
    dirty: bool,
    focus_changed: bool,
    ids: Vec<u64>,
    rows: Vec<Row>,
    hosts: usize,
    expanded: HashSet<Id>,
    visible: Vec<usize>,
    selection: Option<u64>,
}

impl Structure {
    pub(super) fn with_focus(focused: BTreeSet<String>, only: bool) -> Self {
        Self {
            focused,
            only,
            ..Default::default()
        }
    }

    pub(super) fn focus(&mut self, name: String) {
        if !self.focused.remove(&name) {
            self.focused.insert(name);
        }
        if self.focused.is_empty() {
            self.only = false;
        }
        // Keep the previous id mapping valid until the next layout pass.
        self.focus_changed = true;
    }

    pub(super) fn invalidate(&mut self) {
        self.dirty = true;
    }

    fn sync(&mut self, summaries: &[Summary]) {
        // Header and streaming body updates leave the hierarchy unchanged.
        let dirty = std::mem::take(&mut self.dirty);
        if !std::mem::take(&mut self.focus_changed)
            && self.ids.len() == summaries.len()
            && (!dirty || self.ids.iter().copied().eq(summaries.iter().map(|s| s.id)))
        {
            return;
        }
        let was_visible = self.selected_row().is_some();
        self.ids = summaries.iter().map(|s| s.id).collect();
        let mut root = Node::build(summaries);
        self.hosts = root.children.len();
        if !self.focused.is_empty() {
            let (keep, other): (BTreeMap<_, _>, BTreeMap<_, _>) = root
                .children
                .into_iter()
                .partition(|(name, _)| self.focused.contains(name));
            root.children = keep;
            if !other.is_empty() {
                root.children.insert(
                    OTHERS.into(),
                    Node {
                        count: other.values().map(|node| node.count).sum(),
                        children: other,
                        requests: Vec::new(),
                    },
                );
            }
        }
        self.rows.clear();
        root.flatten(Id::new("structure"), 0, &mut self.rows);
        self.expanded = self
            .rows
            .iter()
            .filter_map(Row::group_key)
            .filter(|key| self.expanded.contains(key))
            .collect();
        if was_visible {
            // A second request to a previously unique endpoint adds a parent.
            self.expand_selection();
        }
        self.refresh_visible();
    }

    fn refresh_visible(&mut self) {
        self.visible.clear();
        let mut hidden_from = usize::MAX;
        for (i, row) in self.rows.iter().enumerate() {
            match row {
                Row::Group { depth, key, .. } if *depth < hidden_from => {
                    hidden_from = if self.expanded.contains(key) {
                        usize::MAX
                    } else {
                        depth + 1
                    };
                }
                Row::Request { depth, .. } if *depth < hidden_from => {}
                _ => continue,
            }
            self.visible.push(i);
        }
    }

    fn selected_row(&self) -> Option<usize> {
        let id = self.selection?;
        self.visible.iter().position(
            |&i| matches!(self.rows[i], Row::Request { index, .. } if self.ids[index] == id),
        )
    }

    fn expand_selection(&mut self) {
        let Some(selected) = self.selection else {
            return;
        };
        let mut level = 0;
        for row in self.rows.iter().rev() {
            match row {
                Row::Request { index, depth } if self.ids[*index] == selected => level = *depth,
                Row::Group { key, depth, .. } if *depth < level => {
                    self.expanded.insert(*key);
                    level = *depth;
                    if level == 0 {
                        break;
                    }
                }
                _ => {}
            }
        }
    }

    pub(super) fn move_selection(
        &mut self,
        summaries: &[Summary],
        selected: Option<u64>,
        delta: isize,
    ) -> Option<u64> {
        self.sync(summaries);
        let order: Vec<_> = self
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Request { index, .. } => Some(self.ids[*index]),
                _ => None,
            })
            .collect();
        let last = order.len().checked_sub(1)?;
        let next = order
            .iter()
            .position(|&id| Some(id) == selected)
            .map(|pos| pos.saturating_add_signed(delta).min(last))
            .unwrap_or(if delta > 0 { 0 } else { last });
        Some(order[next])
    }

    pub(super) fn show(
        &mut self,
        ui: &mut Ui,
        summaries: &[Summary],
        selected: Option<u64>,
        reveal: bool,
        baseline: Option<super::compare::Base>,
    ) -> Option<SessionAction> {
        self.sync(summaries);
        let mut locate = reveal || self.selection != selected;
        self.selection = selected;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.weak(format!("{} 个主机", self.hosts));
            if ui.small_button("展开全部").clicked() {
                self.expanded
                    .extend(self.rows.iter().filter_map(Row::group_key));
                self.refresh_visible();
            }
            if ui.small_button("折叠全部").clicked() {
                self.expanded.clear();
                self.refresh_visible();
                locate = false;
            }
            if ui.small_button("定位所选").clicked() {
                locate = true;
            }
        });
        if locate {
            self.expand_selection();
            self.refresh_visible();
        }
        let target = locate.then(|| self.selected_row()).flatten();
        let mut action = None;
        let mut toggle = None;
        ui.spacing_mut().item_spacing.y = 2.0;
        ScrollArea::vertical()
            .id_salt("structure")
            .auto_shrink([false, false])
            .show_rows(ui, ROW_HEIGHT, self.visible.len(), |ui, range| {
                if let Some(target) = target {
                    let stride = ROW_HEIGHT + ui.spacing().item_spacing.y;
                    let offset = (target as f32 - range.start as f32) * stride;
                    let pos = ui.next_widget_position() + vec2(0.0, offset);
                    ui.scroll_to_rect(Rect::from_min_size(pos, vec2(1.0, ROW_HEIGHT)), None);
                }
                for visible in range {
                    let row_index = self.visible[visible];
                    let row = &self.rows[row_index];
                    let response = row.show(ui, self, summaries);
                    match row {
                        Row::Group { key, label, .. } => {
                            if response.clicked() {
                                toggle = Some(*key);
                            }
                            if !label.starts_with('/') && label != OTHERS {
                                response.context_menu(|ui| {
                                    let title = if self.focused.contains(label) {
                                        "取消关注主机"
                                    } else {
                                        "关注主机"
                                    };
                                    if ui.button(title).clicked() {
                                        action = Some(SessionAction::Focus(label.clone()));
                                        ui.close_menu();
                                    }
                                    ui.separator();
                                    let web = label.starts_with("http://")
                                        || label.starts_with("https://");
                                    if web {
                                        ui.weak("匹配此主机的所有路径");
                                        for kind in crate::rules::Kind::ALL {
                                            if ui.button(format!("{}…", kind.label())).clicked() {
                                                action = Some(SessionAction::HostRule(
                                                    label.clone(),
                                                    kind,
                                                ));
                                                ui.close_menu();
                                            }
                                        }
                                        ui.separator();
                                    }
                                    if ui.button("复制主机地址").clicked() {
                                        ui.ctx().copy_text(label.clone());
                                        ui.close_menu();
                                    }
                                    if web && ui.button("为此主机设置 DNS…").clicked() {
                                        if let Some((_, host)) = label.split_once("://") {
                                            action = Some(SessionAction::Dns(host.to_owned()));
                                        }
                                        ui.close_menu();
                                    }
                                    if web && ui.button("为此主机设置网络工具…").clicked()
                                    {
                                        // Every origin has at least one request, even when collapsed.
                                        action =
                                            self.rows[row_index + 1..].iter().find_map(|child| {
                                                match child {
                                                    Row::Request { index, .. } => Some(
                                                        SessionAction::Network(self.ids[*index]),
                                                    ),
                                                    _ => None,
                                                }
                                            });
                                        ui.close_menu();
                                    }
                                });
                            }
                            response.on_hover_ui(|ui| {
                                ui.label(label);
                            });
                        }
                        Row::Request { index, .. } => {
                            let s = &summaries[*index];
                            if response.clicked() {
                                action = Some(SessionAction::Select(s.id));
                            }
                            response.context_menu(|ui| {
                                action = session_menu(ui, s, baseline);
                            });
                            response.on_hover_ui(|ui| {
                                ui.label(format!(
                                    "{} {}://{}{}",
                                    s.method, s.scheme, s.host, s.path
                                ));
                            });
                        }
                    }
                }
            });
        if let Some(key) = toggle {
            if !self.expanded.remove(&key) {
                self.expanded.insert(key);
            }
            self.refresh_visible();
        }
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(id: u64, host: &str, path: &str) -> Summary {
        Summary {
            grpc: false,
            grpc_status: None,
            request_version: http::Version::HTTP_11,
            process: None,
            network: None,
            started_at: time::OffsetDateTime::UNIX_EPOCH,
            request_ready_after: std::time::Duration::ZERO,
            response_headers_after: None,
            id,
            updated: 1,
            scheme: "https".into(),
            host: host.into(),
            path: path.into(),
            method: "GET".into(),
            status: 200,
            has_error: false,
            content_type: String::new(),
            resp_size: 0,
            duration: None,
        }
    }

    #[test]
    fn groups_origins_and_paths_but_keeps_repeated_requests_in_capture_order() {
        let mut rows = [
            request(1, "EXAMPLE", "/api/users?q=/one"),
            request(2, "example", "/api/accounts"),
            request(3, "example", "/api/users?q=/two"),
            request(4, "example:8080", "/api/users"),
            request(5, "example", "/api/users"),
        ];
        rows[4].scheme = "http".into();
        let mut tree = Structure::default();
        tree.sync(&rows);
        assert_eq!(tree.hosts, 3);
        assert_eq!(tree.visible.len(), 3);
        assert!(tree.rows.iter().any(|row| matches!(
            row, Row::Group { label, count: 2, .. } if label == "/users"
        )));
        assert_eq!(endpoint(&rows[0].path), "/users?q=/one");
        assert_eq!(tree.move_selection(&rows, Some(1), -1), Some(2));
        assert_eq!(tree.move_selection(&rows, Some(1), 1), Some(3));
        assert_eq!(tree.move_selection(&rows, Some(3), 1), Some(4));
    }

    #[test]
    fn focus_groups_others_without_discarding_them() {
        let rows = [
            request(1, "a", "/"),
            request(2, "b", "/hello"),
            request(3, "a:8080", "/hello"),
        ];
        let mut tree = Structure::default();
        tree.sync(&rows);
        tree.focus(origin(&rows[1]));
        tree.sync(&rows);
        assert_eq!(tree.visible.len(), 2);
        assert!(matches!(&tree.rows[0],Row::Group{label,..} if label=="https://b"));
        assert!(
            matches!(&tree.rows[tree.visible[1]],Row::Group{label,count:2,..} if label==OTHERS)
        );
        assert_eq!(tree.move_selection(&rows, Some(2), 1), Some(1));
        tree.only = true;
        tree.focus(origin(&rows[1]));
        tree.sync(&rows);
        assert_eq!(tree.visible.len(), 3);
        assert!(!tree.only);
    }

    #[test]
    fn focusing_an_expanded_origin_preserves_selected_row() {
        let rows = [request(1, "a", "/hello"), request(2, "b", "/")];
        let mut tree = Structure::default();
        tree.sync(&rows);
        tree.selection = Some(1);
        tree.expand_selection();
        tree.refresh_visible();
        tree.focus(origin(&rows[0]));
        tree.sync(&rows);
        assert_eq!(tree.selected_row(), Some(1));
        tree.focus(origin(&rows[0]));
        tree.sync(&rows);
        assert_eq!(tree.selected_row(), Some(1));
    }

    #[test]
    fn selection_survives_new_siblings_and_filtering() {
        let mut tree = Structure::default();
        let mut rows = vec![request(1, "a", "/foo/bar"), request(2, "b", "/")];
        tree.sync(&rows);
        tree.selection = Some(1);
        tree.expand_selection();
        tree.refresh_visible();
        assert_eq!(tree.selected_row(), Some(2));
        rows.push(request(3, "a", "/foo/bar?offset=2"));
        tree.invalidate();
        tree.sync(&rows);
        assert_eq!(tree.selected_row(), Some(3));
        assert_eq!(tree.visible.len(), 6);
        tree.invalidate();
        tree.sync(&rows[1..]);
        assert!(tree.selected_row().is_none());
        tree.invalidate();
        tree.sync(&rows[..2]);
        assert!(tree.selected_row().is_some());
        assert_eq!(tree.move_selection(&[], None, 1), None);
    }

    #[test]
    fn bounds_deep_trees_and_preserves_empty_segments() {
        let path = "/segment".repeat(10_000);
        let requests = [request(1, "a", &path), request(2, "a", &path)];
        let mut tree = Structure::default();
        tree.sync(&requests);
        assert_eq!(tree.rows.len(), MAX_SEGMENTS + 3);
        assert_eq!(endpoint(&path), &path[8 * (MAX_SEGMENTS - 1)..]);
        let root = Node::build(&[request(1, "a", "/foo/"), request(2, "a", "/foo//bar")]);
        let empty = &root.children["https://a"].children["/foo"].children["/"];
        assert_eq!(empty.requests, vec![0]);
        assert_eq!(empty.children["/bar"].requests, vec![1]);
    }

    #[test]
    fn scrolls_to_a_request_outside_the_first_viewport() {
        let rows: Vec<_> = (1..=10_000)
            .map(|id| request(id, "example", "/api/users"))
            .collect();
        let mut tree = Structure::default();
        let ctx = egui::Context::default();
        let mut found = false;
        for frame in 0..20 {
            let input = egui::RawInput {
                time: Some(frame as f64 * 0.05),
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(360.0, 400.0))),
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    tree.show(ui, &rows, Some(10_000), frame == 0, None);
                });
            });
            let labels = output.shapes.iter().filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text),
                _ => None,
            });
            assert!(labels.clone().count() < 100);
            if labels
                .into_iter()
                .any(|t| t.galley.text() == "#10000" && (0.0..390.0).contains(&t.pos.y))
            {
                found = true;
                break;
            }
        }
        assert!(found);
    }
}
