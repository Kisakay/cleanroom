//! Virtualized chronological grid: only the visible rows are drawn.

use eframe::egui::{self, Color32, FontId, Pos2, Rect, Sense, Stroke, Vec2};

use super::{is_jpeg, Collection, Gallery, MenuAction};
use cleanroom_core::catalog::MediaItem;
use cleanroom_core::util;
use crate::ui::common::{self, theme, Shared};

const HEADER_HEIGHT: f32 = 46.0;
const GAP: f32 = 12.0;
const PADDING: f32 = 7.0;
const CAPTION_HEIGHT: f32 = 26.0;
const SELECTED: Color32 = Color32::from_rgb(0x1d, 0x4a, 0x42);
const PICTURE_BG: Color32 = Color32::from_rgb(0x0b, 0x0f, 0x14);

/// Grid row: a day header or a run of thumbnails [start, end).
enum RowKind {
    Header(String),
    Cards(usize, usize),
}

struct GridRow {
    top: f32,
    height: f32,
    kind: RowKind,
}

/// Layout computed once per reload, column width or thumbnail size.
#[derive(Default)]
pub(super) struct GridLayout {
    key: Option<(u64, usize, u32)>,
    rows: Vec<GridRow>,
    height: f32,
}

/// Day of a media item ("2023-05-14"), None if unknown.
fn day_of(item: &MediaItem) -> Option<&str> {
    let value = item.taken.as_deref().filter(|t| !t.is_empty()).or(item.date.as_deref()).unwrap_or("");
    let day = value.get(..10).unwrap_or(value);
    (!day.is_empty()).then_some(day)
}

fn card_height(thumb_width: f32) -> f32 {
    PADDING * 2.0 + thumb_width * 0.75 + CAPTION_HEIGHT
}

impl GridLayout {
    fn ensure(&mut self, items: &[MediaItem], generation: u64, columns: usize, thumb_width: f32) {
        let key = (generation, columns, thumb_width.to_bits());
        if self.key == Some(key) {
            return;
        }
        self.key = Some(key);
        self.rows.clear();
        let row_height = card_height(thumb_width) + GAP;
        let mut top = 0.0;
        let mut start = 0;
        let mut last_day: Option<Option<&str>> = None;
        let flush = |rows: &mut Vec<GridRow>, top: &mut f32, start: usize, end: usize| {
            if end > start {
                rows.push(GridRow { top: *top, height: row_height, kind: RowKind::Cards(start, end) });
                *top += row_height;
            }
        };
        for (index, item) in items.iter().enumerate() {
            let day = day_of(item);
            if last_day != Some(day) {
                flush(&mut self.rows, &mut top, start, index);
                self.rows.push(GridRow { top, height: HEADER_HEIGHT, kind: RowKind::Header(common::long_date(day)) });
                top += HEADER_HEIGHT;
                last_day = Some(day);
                start = index;
            } else if index - start == columns {
                flush(&mut self.rows, &mut top, start, index);
                start = index;
            }
        }
        flush(&mut self.rows, &mut top, start, items.len());
        self.height = top;
    }
}

/// What the user did in the grid during this frame.
#[derive(Default)]
struct GridEvents {
    click: Option<(usize, egui::Modifiers)>,
    open: Option<usize>,
    menu: Option<(MenuAction, Vec<String>)>,
}

impl Gallery {
    pub(super) fn show_grid(&mut self, ui: &mut egui::Ui, shared: &mut Shared) {
        let width = (ui.available_width() - 14.0).max(200.0);
        let columns = ((width / (self.thumb_width + 30.0)) as usize).clamp(2, 10);
        self.layout.ensure(&self.items, self.generation, columns, self.thumb_width);
        let cell_width = width / columns as f32;
        let mut scroll = egui::ScrollArea::vertical().id_salt("gallery-grid").auto_shrink([false, false]);
        if std::mem::take(&mut self.scroll_to_top) {
            scroll = scroll.vertical_scroll_offset(0.0);
        }
        let mut events = GridEvents::default();
        let Gallery { items, thumbs, selected, layout, library, albums, collection, thumb_width, .. } = self;
        let Some(library) = library.as_deref() else { return };
        // A smart album follows its search: nothing is removed from it by hand.
        let in_album = matches!(collection, Collection::Album(id) if albums.iter().any(|(album, _, _)| album == id));
        let output = scroll.show_viewport(ui, |ui, viewport| {
            ui.set_height(layout.height.max(1.0));
            ui.set_width(width);
            let origin = ui.max_rect().min;
            let first = layout.rows.partition_point(|row| row.top + row.height < viewport.min.y);
            for row in &layout.rows[first..] {
                if row.top > viewport.max.y {
                    break;
                }
                match &row.kind {
                    RowKind::Header(text) => {
                        ui.painter().text(origin + egui::vec2(6.0, row.top + 16.0), egui::Align2::LEFT_TOP, text,
                                          FontId::proportional(16.5), theme().text);
                    }
                    RowKind::Cards(start, end) => {
                        for index in *start..*end {
                            let item = &items[index];
                            let column = (index - start) as f32;
                            let rect = Rect::from_min_size(
                                origin + egui::vec2(column * cell_width + GAP / 2.0, row.top + GAP / 2.0),
                                egui::vec2(cell_width - GAP, card_height(*thumb_width)),
                            );
                            let path = util::join_posix(library, &item.path);
                            let texture = thumbs.as_mut().and_then(|thumbs| thumbs.get(&path));
                            let is_selected = selected.contains(&item.path);
                            let response = draw_card(ui, rect, item, texture.as_ref(), is_selected, *thumb_width);
                            if response.clicked() {
                                events.click = Some((index, ui.input(|i| i.modifiers)));
                            }
                            if response.double_clicked() {
                                events.open = Some(index);
                            }
                            response.context_menu(|ui| {
                                let targets: Vec<&MediaItem> = if is_selected {
                                    items.iter().filter(|other| selected.contains(&other.path)).collect()
                                } else {
                                    vec![item]
                                };
                                if let Some(action) = card_menu(ui, &targets, albums, in_album) {
                                    let paths = targets.iter().map(|target| target.path.clone()).collect();
                                    events.menu = Some((action, paths));
                                    ui.close_menu();
                                }
                            });
                        }
                    }
                }
            }
        });
        // Ctrl + mouse wheel: thumbnail size.
        if ui.rect_contains_pointer(output.inner_rect) {
            let zoom = ui.input(|i| i.zoom_delta());
            if zoom != 1.0 {
                self.set_thumb_width(self.thumb_width * zoom);
            }
        }
        let ctx = ui.ctx().clone();
        if let Some((index, modifiers)) = events.click {
            self.click(index, modifiers);
        }
        if let Some(index) = events.open {
            self.open_media(shared, index);
        }
        if let Some((action, targets)) = events.menu {
            self.menu_action(&ctx, shared, action, targets);
        }
    }
}

/// Media card: thumbnail (or placeholder icon), name, favorite and rating.
fn draw_card(ui: &mut egui::Ui, rect: Rect, item: &MediaItem, texture: Option<&egui::TextureHandle>, selected: bool,
             thumb_width: f32) -> egui::Response {
    let t = theme();
    let response = ui.interact(rect, ui.id().with(("card", &item.path)), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    if !ui.is_rect_visible(rect) {
        return response;
    }
    let painter = ui.painter();
    painter.rect_filled(rect, 12.0, if selected { SELECTED } else { t.panel });
    if selected {
        painter.rect_stroke(rect, 12.0, Stroke::new(2.0_f32, t.accent), egui::StrokeKind::Inside);
    } else if response.hovered() {
        painter.rect_stroke(rect, 12.0, Stroke::new(1.0_f32, t.accent.gamma_multiply(0.5)), egui::StrokeKind::Inside);
    }
    let picture = Rect::from_min_size(rect.min + egui::vec2(PADDING, PADDING),
                                      egui::vec2(rect.width() - PADDING * 2.0, thumb_width * 0.75));
    painter.rect_filled(picture, 9.0, PICTURE_BG);
    match texture {
        Some(texture) => {
            let size = texture.size_vec2();
            let scale = (picture.width() / size.x).min(picture.height() / size.y);
            let shown = Rect::from_center_size(picture.center(), size * scale);
            egui::Image::from_texture(texture).corner_radius(9.0).paint_at(ui, shown);
        }
        None => draw_placeholder(painter, picture.center(), item.is_video()),
    }
    if let Some(rating) = item.rating.filter(|r| *r > 0) {
        let stars = "★".repeat(rating.clamp(0, 5) as usize);
        let galley = painter.layout_no_wrap(stars, FontId::proportional(11.0), t.gold);
        let badge = Rect::from_min_size(picture.right_bottom() - galley.size() - egui::vec2(10.0, 8.0),
                                        galley.size() + egui::vec2(8.0, 4.0));
        painter.rect_filled(badge, 4.0, Color32::from_black_alpha(170));
        painter.galley(badge.min + egui::vec2(4.0, 2.0), galley, t.gold);
    }
    let name = util::posix_name(&item.path);
    let favorite = item.favorite != 0;
    let caption = if favorite { format!("★ {name}") } else { name.to_string() };
    let color = if favorite { t.gold } else { t.text };
    let mut job = egui::text::LayoutJob::single_section(caption, egui::TextFormat {
        font_id: FontId::proportional(12.5),
        color,
        ..Default::default()
    });
    job.wrap = egui::text::TextWrapping {
        max_width: picture.width() - 4.0,
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    let galley = ui.fonts(|fonts| fonts.layout_job(job));
    let y = picture.bottom() + (CAPTION_HEIGHT - galley.size().y) / 2.0;
    ui.painter().galley(egui::pos2(picture.left() + 2.0, y), galley, color);
    response
}

/// Placeholder icon (photo or video).
fn draw_placeholder(painter: &egui::Painter, center: Pos2, video: bool) {
    let accent = theme().accent;
    if video {
        painter.circle_stroke(center, 23.0, Stroke::new(3.0_f32, accent));
        let points = vec![center + egui::vec2(-6.0, -11.0), center + egui::vec2(13.0, 0.0), center + egui::vec2(-6.0, 12.0)];
        painter.add(egui::Shape::convex_polygon(points, accent, Stroke::NONE));
    } else {
        let frame = Rect::from_min_max(center + egui::vec2(-25.0, -18.0), center + egui::vec2(25.0, 19.0));
        painter.rect_stroke(frame, 4.0, Stroke::new(2.0_f32, accent), egui::StrokeKind::Middle);
        painter.circle_filled(center + egui::vec2(-12.5, -7.5), 3.5, accent);
        let mountain = |a: Vec2, b: Vec2, c: Vec2| {
            egui::Shape::convex_polygon(vec![center + a, center + b, center + c], accent, Stroke::NONE)
        };
        painter.add(mountain(egui::vec2(-20.0, 15.0), egui::vec2(-5.0, 1.0), egui::vec2(8.0, 15.0)));
        painter.add(mountain(egui::vec2(-2.0, 15.0), egui::vec2(13.0, -2.0), egui::vec2(21.0, 15.0)));
    }
}

/// Context menu for a thumbnail or the selection.
fn card_menu(ui: &mut egui::Ui, targets: &[&MediaItem], albums: &[(i64, String, i64)], in_album: bool)
             -> Option<MenuAction> {
    let mut action = None;
    let several = targets.len() > 1;
    let suffix = if several { format!(" ({})", targets.len()) } else { String::new() };
    let all_favorite = targets.iter().all(|target| target.favorite != 0);
    let label = if all_favorite { "Remove from Favorites" } else { "Add to Favorites" };
    if ui.button(format!("{label}{suffix}")).clicked() {
        action = Some(MenuAction::SetFavorite(!all_favorite));
    }
    ui.menu_button(format!("Add to album{suffix}"), |ui| {
        for (album, name, _) in albums {
            if ui.button(name).clicked() {
                action = Some(MenuAction::AddToAlbum(*album));
            }
        }
        if !albums.is_empty() {
            ui.separator();
        }
        if ui.button("New album…").clicked() {
            action = Some(MenuAction::NewAlbum);
        }
    });
    if in_album && ui.button(format!("Remove from this album{suffix}")).clicked() {
        action = Some(MenuAction::RemoveFromAlbum);
    }
    ui.menu_button(format!("Rating{suffix}"), |ui| {
        for value in 0..=5 {
            let label = if value == 0 { "No rating".to_string() } else { "★".repeat(value) };
            if ui.button(label).clicked() {
                action = Some(MenuAction::Rate(value as i64));
            }
        }
    });
    if ui.button(format!("Add tags…{suffix}")).clicked() {
        action = Some(MenuAction::AddTags);
    }
    let mut present: Vec<String> = targets.iter().flat_map(|target| target.tag_list()).collect();
    present.sort();
    present.dedup();
    if !present.is_empty() {
        ui.menu_button("Remove tag", |ui| {
            for tag in present {
                if ui.button(&tag).clicked() {
                    action = Some(MenuAction::RemoveTag(tag));
                }
            }
        });
    }
    if !several {
        if ui.button("Caption…").clicked() {
            action = Some(MenuAction::Caption);
        }
        if ui.button("Change date…").clicked() {
            action = Some(MenuAction::ChangeDate);
        }
    }
    if targets.iter().all(|target| is_jpeg(&target.path)) {
        if ui.button(format!("Rotate right (lossless){suffix}")).clicked() {
            action = Some(MenuAction::Rotate(true));
        }
        if ui.button(format!("Rotate left (lossless){suffix}")).clicked() {
            action = Some(MenuAction::Rotate(false));
        }
    }
    if ui.button(format!("Rename by date{suffix}")).clicked() {
        action = Some(MenuAction::Rename);
    }
    if targets.len() == 2 && ui.button("Compare side by side").clicked() {
        action = Some(MenuAction::Compare);
    }
    if ui.button(format!("Export…{suffix}")).clicked() {
        action = Some(MenuAction::Export);
    }
    if !several && ui.button("Copy path").clicked() {
        action = Some(MenuAction::CopyPath);
    }
    ui.separator();
    if !several {
        if ui.button("Show in folder").clicked() {
            action = Some(MenuAction::Reveal);
        }
        if ui.button("Open with…").clicked() {
            action = Some(MenuAction::Open);
        }
    }
    if ui.button(format!("Move to trash…{suffix}")).clicked() {
        action = Some(MenuAction::Delete);
    }
    action
}
