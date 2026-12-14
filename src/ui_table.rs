// Language: en-GB
//! Fixed headers and independent, viewport-edge scrollbars for large result lists.
use eframe::egui::{self, Color32, CursorIcon, Id, Rect, Sense, Stroke, Vec2};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const MAX_LAYOUTS: usize = 32;
const MAX_COLUMNS: usize = 32;
const LAYOUT_STORE: &str = "saved-table-layouts";
const CELL_INSET: f32 = 7.0;
const CELL_TEXT_INSET: f32 = 8.0;
const SORT_ARROW_SIZE: f32 = 10.0;

/// Presentation preferences only. No media names, paths or row selections are saved.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SavedLayout {
    pub widths: Vec<f32>,
    pub manual: Vec<bool>,
    pub sort: Option<(usize, bool)>,
}
pub type SavedLayouts = BTreeMap<String, SavedLayout>;

pub fn validate_saved_layouts(layouts: &SavedLayouts) -> Result<(), String> {
    if layouts.len() > MAX_LAYOUTS {
        return Err("Too many saved table layouts.".into());
    }
    for (key, layout) in layouts {
        if key.is_empty()
            || key.len() > 64
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err("A saved table identifier is invalid.".into());
        }
        if layout.widths.is_empty()
            || layout.widths.len() > MAX_COLUMNS
            || layout.manual.len() != layout.widths.len()
            || layout
                .widths
                .iter()
                .any(|width| !width.is_finite() || !(24.0..=2400.0).contains(width))
            || layout
                .sort
                .is_some_and(|(column, _)| column >= layout.widths.len())
        {
            return Err("A saved table layout is invalid.".into());
        }
    }
    Ok(())
}

#[derive(Clone, Default)]
struct LayoutStore {
    layouts: SavedLayouts,
    dirty: bool,
}

/// Seed once when creating the application. Widgets never perform preference I/O.
pub fn seed_saved_layouts(ctx: &egui::Context, layouts: &SavedLayouts) {
    let layouts = if validate_saved_layouts(layouts).is_ok() {
        layouts.clone()
    } else {
        SavedLayouts::new()
    };
    ctx.data_mut(|data| {
        data.insert_temp(
            Id::new(LAYOUT_STORE),
            LayoutStore {
                layouts,
                dirty: false,
            },
        )
    });
}

/// Return a changed snapshot once for the host's existing preference save path.
pub fn take_changed_layouts(ctx: &egui::Context) -> Option<SavedLayouts> {
    ctx.data_mut(|data| {
        let store = data.get_temp_mut_or_default::<LayoutStore>(Id::new(LAYOUT_STORE));
        if !store.dirty {
            return None;
        }
        store.dirty = false;
        Some(store.layouts.clone())
    })
}

fn saved_layout(ctx: &egui::Context, id: &str) -> Option<SavedLayout> {
    ctx.data_mut(|data| {
        data.get_temp_mut_or_default::<LayoutStore>(Id::new(LAYOUT_STORE))
            .layouts
            .get(id)
            .cloned()
    })
}

fn publish_layout(ctx: &egui::Context, id: &str, layout: Option<SavedLayout>) {
    ctx.data_mut(|data| {
        let store = data.get_temp_mut_or_default::<LayoutStore>(Id::new(LAYOUT_STORE));
        if let Some(layout) = layout {
            if store.layouts.get(id) == Some(&layout) {
                return;
            }
            let mut candidate = store.layouts.clone();
            candidate.insert(id.into(), layout);
            if validate_saved_layouts(&candidate).is_err() {
                return;
            }
            store.layouts = candidate;
            store.dirty = true;
        } else if store.layouts.remove(id).is_some() {
            store.dirty = true;
        }
    });
}

#[derive(Clone)]
pub struct Column {
    pub title: &'static str,
    initial: f32,
    minimum: f32,
    flex: f32,
    select_all: Option<(bool, bool)>,
}
impl Column {
    pub fn new(title: &'static str, initial: f32, minimum: f32, flex: f32) -> Self {
        Self {
            title,
            initial,
            minimum,
            flex,
            select_all: None,
        }
    }
    /// Checkbox columns must retain their complete interaction target even
    /// after loading an older narrow width or dragging to the minimum.
    pub fn selection(ui: &egui::Ui, title: &'static str) -> Self {
        // Egui's unlabelled checkbox has a square minimum based on interaction
        // height; an empty-label checkbox can also include the icon gap.
        let spacing = ui.spacing();
        let checkbox = spacing
            .interact_size
            .y
            .max(spacing.icon_width + spacing.icon_spacing);
        let minimum = (checkbox + CELL_INSET * 2.0 + CELL_TEXT_INSET).ceil();
        let font = egui::TextStyle::Button.resolve(ui.style());
        let heading = ui.fonts_mut(|fonts| {
            fonts
                .layout_no_wrap(title.into(), font, Color32::WHITE)
                .size()
                .x
        });
        let initial =
            (heading + spacing.button_padding.x.max(CELL_TEXT_INSET) * 2.0 + CELL_INSET * 2.0)
                .ceil()
                .max(minimum);
        Self::new(title, initial, initial, 0.0)
    }

    pub fn select_all(ui: &egui::Ui, title: &'static str, checked: usize, rows: usize) -> Self {
        let mut column = Self::selection(ui, title);
        let spacing = ui.spacing();
        let icon = spacing.icon_width + spacing.icon_spacing.max(spacing.item_spacing.x);
        column.minimum = (column.minimum + icon).ceil();
        column.initial = column.minimum;
        column.select_all = Some((checked == rows, checked > 0 && checked < rows));
        column
    }
}

#[derive(Default)]
pub struct TableState {
    widths: Vec<f32>,
    restored: Vec<Option<f32>>,
    manual: Vec<bool>,
    scroll_x: f32,
    reveal: Option<usize>,
    pub sort: Option<(usize, bool)>,
    pub visible_rows: usize,
    layout_key: Option<String>,
}

impl TableState {
    /// Called when following a result from another view. Let the user scroll freely afterwards.
    pub fn reveal_row(&mut self, row: usize) {
        self.scroll_x = 0.0;
        self.reveal = Some(row);
    }

    pub fn first_column_button(&mut self, ui: &mut egui::Ui) {
        if self.scroll_x > 0.5
            && ui
                .button("First Column")
                .on_hover_text("Return to the left edge of the table.")
                .clicked()
        {
            self.scroll_x = 0.0;
            ui.ctx().request_repaint();
        }
    }
}

/// Restore automatic widths and default sorting for one table, retaining rows.
pub fn reset_columns(ctx: &egui::Context, id: &str, state: &mut TableState) {
    *state = TableState {
        layout_key: Some(id.into()),
        ..Default::default()
    };
    publish_layout(ctx, id, None);
    ctx.request_repaint();
}

pub fn reset_columns_button(ui: &mut egui::Ui, id: &str, state: &mut TableState) -> egui::Response {
    let response=ui.button("Reset Columns").on_hover_text("Restore this table's automatic column widths and default sorting. Queue entries are retained.");
    if response.clicked() {
        reset_columns(ui.ctx(), id, state);
    }
    response
}

pub fn text_width(ui: &egui::Ui, text: &str) -> f32 {
    ui.fonts_mut(|fonts| {
        fonts
            .layout_no_wrap(
                text.into(),
                egui::TextStyle::Body.resolve(ui.style()),
                Color32::WHITE,
            )
            .size()
            .x
    }) + 32.0
}

// Preserve the distinguishing episode number and extension even in narrow docks.
fn fit_filename(ui: &egui::Ui, text: &str, available: f32) -> String {
    if text_width(ui, text) <= available {
        return text.to_owned();
    }
    let offsets: Vec<_> = text
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(text.len()))
        .collect();
    let candidate = |n: usize| {
        let head = n * 2 / 5;
        format!(
            "{}…{}",
            &text[..offsets[head]],
            &text[offsets[offsets.len() - 1 - (n - head)]..]
        )
    };
    let (mut lo, mut hi) = (0, offsets.len() - 1);
    while lo + 1 < hi {
        let mid = (lo + hi) / 2;
        if text_width(ui, &candidate(mid)) <= available {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let result = candidate(lo);
    if let Some((stem, ext)) = text.rsplit_once('.')
        && lo - lo * 2 / 5 < ext.chars().count() + 3
    {
        // Keep both the distinguishing end of the stem and the container.
        let tail = stem.chars().rev().take(lo + 3).collect::<Vec<_>>();
        for n in (1..=tail.len()).rev() {
            let suffix = tail[..n].iter().rev().collect::<String>();
            let short = format!("…{suffix}.{ext}");
            if text_width(ui, &short) - 16.0 <= available {
                return short;
            }
            if n <= 2 {
                let compact = format!("{suffix}.{ext}");
                if text_width(ui, &compact) - 16.0 <= available {
                    return compact;
                }
            }
        }
        if let Some(last) = tail.first() {
            let compact = format!("{last}.{ext}");
            if text_width(ui, &compact) - 22.0 <= available {
                return compact;
            }
            return format!("{last}·{}", ext.chars().last().unwrap_or_default());
        }
    }
    result
}

pub fn filename_cell(
    ui: &mut egui::Ui,
    selected: bool,
    text: &str,
    path: &std::path::Path,
) -> egui::Response {
    let cell = ui.max_rect();
    let visible = cell.intersect(ui.clip_rect());
    // Only shorten a cell which begins in view. Horizontal scrolling must still reveal the rest.
    let width = if visible.left() <= cell.left() + 0.5 && visible.width() >= 50.0 {
        visible.width()
    } else {
        cell.width()
    };
    let short = fit_filename(ui, text, width);
    let response = selectable_cell(ui, selected, short);
    let full = path.display().to_string();
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            response.enabled(),
            selected,
            &full,
        )
    });
    if response.has_focus() && !response.hovered() {
        egui::Tooltip::for_widget(&response).show(|ui| {
            ui.label(&full);
        });
    }
    response.on_hover_text(full)
}

/// Keep selection backgrounds and hit targets aligned to the table column,
/// independently of text length. The column inset and the text padding inside
/// its selection highlight serve different purposes.
pub fn selectable_cell(
    ui: &mut egui::Ui,
    selected: bool,
    text: impl Into<egui::WidgetText>,
) -> egui::Response {
    // The table has already inset ordinary cell contents. Selection backgrounds
    // and hit targets still occupy the full cell, with text inset inside them.
    let bounds = ui.max_rect();
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(bounds).layout(
        egui::Layout::left_to_right(egui::Align::Center).with_main_align(egui::Align::Min),
    ));
    child.set_clip_rect(ui.clip_rect());
    child.spacing_mut().button_padding.x = CELL_TEXT_INSET;
    child.add(
        egui::Button::selectable(selected, text)
            .truncate()
            .min_size(bounds.size()),
    )
}

fn resolved_widths(columns: &[Column], state: &TableState, available: f32) -> Vec<f32> {
    let mut widths: Vec<_> = columns
        .iter()
        .enumerate()
        .map(|(index, column)| {
            state
                .widths
                .get(index)
                .copied()
                .filter(|n| n.is_finite())
                .unwrap_or(column.initial)
                .clamp(column.minimum, 2400.0)
        })
        .collect();
    let excess = (widths.iter().sum::<f32>() - available).max(0.0);
    if excess > 0.0 {
        // Viewport constraints affect this frame only. Preserve preferred
        // widths so widening the window restores the original proportions.
        let capacity: Vec<_> = columns
            .iter()
            .enumerate()
            .map(|(index, column)| {
                if state.manual.get(index).copied().unwrap_or(false) {
                    0.0
                } else {
                    (widths[index] - column.minimum).max(0.0)
                }
            })
            .collect();
        let total = capacity.iter().sum::<f32>();
        if total > 0.0 {
            let reduction = excess.min(total);
            for (index, column) in columns.iter().enumerate() {
                widths[index] =
                    (widths[index] - reduction * capacity[index] / total).max(column.minimum);
            }
        }
    }
    let spare = (available - widths.iter().sum::<f32>()).max(0.0);
    let weight: f32 = columns
        .iter()
        .enumerate()
        .filter(|(index, _)| !state.manual.get(*index).copied().unwrap_or(false))
        .map(|(_, column)| column.flex)
        .sum();
    if weight > 0.0 {
        for (index, column) in columns.iter().enumerate() {
            if !state.manual.get(index).copied().unwrap_or(false) {
                widths[index] += spare * column.flex / weight;
            }
        }
    }
    widths
}

/// Content widths are measured only when a divider is double-clicked, not on
/// every repaint of a large library. The cell callback is virtualised by row.
fn fit_column(state: &mut TableState, index: usize, current: f32, fitted: f32) {
    if state.restored[index].is_none() {
        state.restored[index] = Some(current);
    }
    state.widths[index] = fitted;
    state.manual[index] = true;
}

/// Render the table and return a change to its select-all checkbox, if present.
pub fn show(
    ui: &mut egui::Ui,
    id: &str,
    columns: &[Column],
    state: &mut TableState,
    rows: usize,
    mut autofit: impl FnMut(&egui::Ui, usize) -> f32,
    mut cell: impl FnMut(&mut egui::Ui, usize, usize),
) -> Option<bool> {
    let reveal = state.reveal.take();
    let layout_key = id;
    if state.layout_key.as_deref() != Some(layout_key) {
        if state.layout_key.is_some() {
            *state = Default::default();
        }
        state.layout_key = Some(layout_key.into());
        if let Some(saved) = saved_layout(ui.ctx(), layout_key) {
            if saved.widths.len() == columns.len() {
                state.widths = saved
                    .widths
                    .iter()
                    .zip(columns)
                    .map(|(width, column)| width.clamp(column.minimum, 2400.0))
                    .collect();
                state.manual = saved.manual;
                state.restored = vec![None; columns.len()];
                state.sort = saved.sort;
                ui.ctx().request_repaint();
            } else {
                publish_layout(ui.ctx(), layout_key, None);
            }
        }
    }
    if state.widths.len() != columns.len() {
        state.widths = columns.iter().map(|column| column.initial).collect();
        state.restored = vec![None; columns.len()];
        state.manual = vec![false; columns.len()];
    }
    let id = Id::new(id);
    let scrollbar = ui.spacing().scroll.allocated_width();
    let bounds = ui.available_rect_before_wrap();
    let table_width = (bounds.right().min(ui.clip_rect().right()) - bounds.left()).max(0.0);
    let available = (table_width - scrollbar).max(0.0);
    let widths = resolved_widths(columns, state, available);
    let total: f32 = widths.iter().sum();
    let overflow = total - available;
    let scrolls_horizontally = overflow > 0.5;
    // Egui retains the old offset when an axis is disabled after a resize.
    let horizontal_limit = if scrolls_horizontally { overflow } else { 0.0 };
    state.scroll_x = state.scroll_x.clamp(0.0, horizontal_limit);
    let compact = ui.available_height() < 160.0;
    let text_height = ui
        .text_style_height(&egui::TextStyle::Body)
        .max(ui.text_style_height(&egui::TextStyle::Button));
    let control_height = ui
        .spacing()
        .interact_size
        .y
        .max(text_height + ui.spacing().button_padding.y * 2.0);
    let header_height = (text_height + if compact { 12.0 } else { 16.0 }).max(control_height);
    let row_height = (text_height + if compact { 9.0 } else { 14.0 }).max(control_height);
    // At high zoom the short dock puts selection and queue actions in View
    // and Actions. Reserve a row and a scroll bar before fitting the header.
    let hide_header = layout_key.starts_with("shared-video-results-")
        && rows > 0
        && ui.available_height()
            < header_height + row_height + scrollbar + 2.0 * ui.spacing().item_spacing.y + 8.0;
    let header = if hide_header {
        Rect::from_min_size(bounds.min, Vec2::new(table_width, 0.0))
    } else {
        ui.allocate_space(Vec2::new(table_width, header_height)).1
    };
    let header = header.with_max_x(header.left() + available);
    let clip = header.intersect(ui.clip_rect());
    let mut x = header.left() - state.scroll_x;
    let mut selection_changed = None;
    let mut reset_requested = false;
    if !hide_header {
        for (index, column) in columns.iter().enumerate() {
            let rect = Rect::from_min_size(
                egui::pos2(x, header.top()),
                Vec2::new(widths[index], header_height),
            );
            {
                let content = Rect::from_min_size(
                    egui::pos2(rect.left() + CELL_INSET, rect.top()),
                    Vec2::new((widths[index] - CELL_INSET * 2.0).max(1.0), header_height),
                );
                let mut header_ui = ui.new_child(
                    egui::UiBuilder::new().max_rect(content).layout(
                        egui::Layout::left_to_right(egui::Align::Center)
                            .with_main_align(egui::Align::Min),
                    ),
                );
                let ui = &mut header_ui;
                ui.set_clip_rect(clip.intersect(content));
                ui.spacing_mut().button_padding.x = CELL_TEXT_INSET;
                if let Some((mut checked, mixed)) = column.select_all {
                    ui.add_space(CELL_TEXT_INSET);
                    let response = ui
                        .add(
                            crate::themes::Checkbox::new(&mut checked, column.title)
                                .indeterminate(mixed),
                        )
                        .on_hover_text("Select or clear all videos in this view.");
                    response.widget_info(|| {
                        let label = "Select all videos in this view";
                        if mixed && !response.changed() {
                            egui::WidgetInfo::labeled(
                                egui::WidgetType::Checkbox,
                                response.enabled(),
                                label,
                            )
                        } else {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::Checkbox,
                                response.enabled(),
                                checked,
                                label,
                            )
                        }
                    });
                    if response.changed() {
                        selection_changed = Some(checked);
                    }
                } else {
                    let sort_order = state.sort.filter(|(selected, _)| *selected == index);
                    let arrow_id = id.with("sort-arrow");
                    let button = if sort_order.is_some() {
                        egui::Button::new((
                            column.title,
                            egui::Atom::custom(arrow_id, Vec2::splat(SORT_ARROW_SIZE)),
                        ))
                    } else {
                        egui::Button::new(column.title)
                    }
                    .frame(true)
                    .frame_when_inactive(false)
                    .truncate()
                    .min_size(content.size())
                    .atom_ui(ui);
                    if let (Some((_, ascending)), Some(arrow)) = (sort_order, button.rect(arrow_id))
                    {
                        let centre = arrow.center();
                        let rise = if ascending { 2.5 } else { -2.5 };
                        let points = [
                            centre + egui::vec2(-4.0, rise),
                            centre + egui::vec2(0.0, -rise),
                            centre + egui::vec2(4.0, rise),
                        ];
                        let colour = crate::themes::current(ui.ctx()).accent;
                        ui.painter().add(egui::Shape::line(
                            points.to_vec(),
                            Stroke::new(1.5_f32, colour),
                        ));
                    }
                    let response = button.response.on_hover_text("Click to sort. Drag the right divider to resize; double-click it to fit the contents or restore the previous width. Right-click, or focus this header and press Shift+F10, for column actions.");
                    if let Some((_, ascending)) = sort_order {
                        response.widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::WidgetType::Button,
                                response.enabled(),
                                format!(
                                    "{} (sorted {})",
                                    column.title,
                                    if ascending { "ascending" } else { "descending" }
                                ),
                            )
                        });
                    }
                    if response.clicked() {
                        let ascending =
                            !matches!(state.sort,Some((selected,true)) if selected==index);
                        state.sort = Some((index, ascending));
                    }
                    let keyboard_menu = response.has_focus()
                        && ui.input_mut(|input| {
                            input.consume_key(egui::Modifiers::SHIFT, egui::Key::F10)
                        });
                    let open = if response.secondary_clicked() || keyboard_menu {
                        Some(egui::SetOpenCommand::Bool(true))
                    } else if response.clicked() {
                        Some(egui::SetOpenCommand::Bool(false))
                    } else {
                        None
                    };
                    egui::Popup::menu(&response).open_memory(open).show(|ui| {
                        if ui.button("Fit Column to Contents").clicked() {
                            fit_column(
                                state,
                                index,
                                widths[index],
                                autofit(ui, index)
                                    .max(
                                        text_width(ui, column.title)
                                            + SORT_ARROW_SIZE
                                            + ui.spacing().item_spacing.x,
                                    )
                                    .clamp(column.minimum, 2400.0),
                            );
                            ui.close();
                        }
                        if ui
                            .add_enabled(
                                state.restored[index].is_some(),
                                egui::Button::new("Restore Previous Width"),
                            )
                            .clicked()
                        {
                            if let Some(previous) = state.restored[index].take() {
                                state.widths[index] = previous;
                                state.manual[index] = true;
                            }
                            ui.close();
                        }
                        ui.separator();
                        if ui.button("Reset Columns").clicked() {
                            reset_requested = true;
                            ui.close();
                        }
                    });
                }
            }
            let divider = Rect::from_min_max(
                egui::pos2(rect.right() - 4.0, rect.top()),
                egui::pos2(rect.right() + 4.0, rect.bottom()),
            );
            if divider.intersects(clip) {
                let response = ui
                    .interact(
                        divider.intersect(clip),
                        id.with(("divider", index)),
                        Sense::click_and_drag(),
                    )
                    .on_hover_cursor(CursorIcon::ResizeHorizontal);
                if response.double_clicked() {
                    if let Some(previous) = state.restored[index].take() {
                        state.widths[index] = previous;
                    } else {
                        fit_column(
                            state,
                            index,
                            widths[index],
                            autofit(ui, index)
                                .max(
                                    text_width(ui, column.title)
                                        + SORT_ARROW_SIZE
                                        + ui.spacing().item_spacing.x,
                                )
                                .clamp(column.minimum, 2400.0),
                        );
                    }
                    state.manual[index] = true;
                } else if response.dragged() {
                    state.widths[index] =
                        (widths[index] + response.drag_delta().x).clamp(column.minimum, 2400.0);
                    state.manual[index] = true;
                    state.restored[index] = None;
                }
                let active = response.hovered() || response.dragged();
                let half_height = (rect.height() * 0.5 - 4.0).max(0.0);
                let length = if active {
                    half_height
                } else {
                    half_height.min(6.0)
                };
                let colour = if active {
                    ui.visuals().hyperlink_color
                } else {
                    ui.visuals().widgets.noninteractive.bg_stroke.color
                };
                ui.painter().with_clip_rect(clip).vline(
                    rect.right(),
                    rect.center().y - length..=rect.center().y + length,
                    Stroke::new(if active { 2.0_f32 } else { 1.0_f32 }, colour),
                );
            }
            x += widths[index];
        }
        ui.separator();
    }
    let height = ui.available_height().max(1.0);
    let mut visible_rows = 0;
    let previous_spacing = ui.spacing().item_spacing.y;
    ui.spacing_mut().item_spacing.y = 0.0;
    use egui::scroll_area::{ScrollBarVisibility, ScrollSource};
    let mut body = egui::ScrollArea::new([scrolls_horizontally, true])
        .id_salt(id.with("body"))
        .auto_shrink([false, false])
        .min_scrolled_width(0.0)
        .min_scrolled_height(0.0)
        .max_width(table_width)
        .max_height(height)
        .scroll_source(ScrollSource::SCROLL_BAR | ScrollSource::MOUSE_WHEEL)
        .scroll_bar_visibility(ScrollBarVisibility::AlwaysVisible)
        .horizontal_scroll_offset(state.scroll_x);
    if let Some(row) = reveal.filter(|row| *row < rows) {
        body = body.vertical_scroll_offset(row as f32 * row_height);
    }
    let output = body.show_rows(ui, row_height, rows, |ui, range| {
        ui.set_min_width(total);
        let clip = ui.clip_rect();
        ui.set_clip_rect(
            clip.with_min_x(clip.left().max(header.left()))
                .with_max_x(clip.right().min(header.right())),
        );
        ui.spacing_mut().item_spacing.y = 0.0;
        for row in range {
            let (rect, _) = ui.allocate_exact_size(Vec2::new(total, row_height), Sense::hover());
            if rect.intersect(ui.clip_rect()).height() >= row_height * 0.9 {
                visible_rows += 1;
            }
            if row % 2 == 1 {
                ui.painter()
                    .rect_filled(rect, 0.0, ui.visuals().faint_bg_color);
            }
            let mut left = rect.left();
            for (column, width) in widths.iter().enumerate() {
                let cell_rect = Rect::from_min_size(
                    egui::pos2(left + CELL_INSET, rect.top()),
                    Vec2::new((width - CELL_INSET * 2.0).max(1.0), row_height),
                );
                {
                    let mut cell_ui = ui.new_child(
                        egui::UiBuilder::new().max_rect(cell_rect).layout(
                            egui::Layout::left_to_right(egui::Align::Center)
                                .with_main_align(egui::Align::Min),
                        ),
                    );
                    let ui = &mut cell_ui;
                    ui.set_clip_rect(ui.clip_rect().intersect(cell_rect));
                    ui.set_min_size(cell_rect.size());
                    ui.set_max_size(cell_rect.size());
                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                    ui.add_space(CELL_TEXT_INSET);
                    cell(ui, row, column);
                }
                left += width;
            }
        }
    });
    ui.spacing_mut().item_spacing.y = previous_spacing;
    let scroll_x = output.state.offset.x.clamp(0.0, horizontal_limit);
    if (state.scroll_x - scroll_x).abs() > 0.5 {
        ui.ctx().request_repaint();
    }
    state.scroll_x = scroll_x;
    state.visible_rows = visible_rows;
    if reset_requested {
        reset_columns(ui.ctx(), layout_key, state);
    } else if state.sort.is_some()
        || state.manual.iter().any(|manual| *manual)
        || saved_layout(ui.ctx(), layout_key).is_some()
    {
        publish_layout(
            ui.ctx(),
            layout_key,
            Some(SavedLayout {
                widths: state.widths.clone(),
                manual: state.manual.clone(),
                sort: state.sort,
            }),
        );
    }
    selection_changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::themes::Checkbox;
    #[test]
    fn selection_text_has_inner_padding_without_reducing_the_hit_target() {
        let context = egui::Context::default();
        let mut response_rect = Rect::NOTHING;
        let output = context.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400.0, 120.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let bounds =
                        Rect::from_min_size(egui::pos2(12.0, 12.0), egui::vec2(220.0, 36.0));
                    let mut child = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(bounds)
                            .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    );
                    response_rect = selectable_cell(&mut child, true, "Generated video").rect;
                    assert!((response_rect.width() - bounds.width()).abs() < 0.1);
                });
            },
        );
        fn text_left(shape: &egui::Shape) -> Option<f32> {
            match shape {
                egui::Shape::Text(text) if text.galley.job.text == "Generated video" => {
                    Some(text.pos.x)
                }
                egui::Shape::Vec(shapes) => shapes.iter().find_map(text_left),
                _ => None,
            }
        }
        let left = output
            .shapes
            .iter()
            .find_map(|shape| text_left(&shape.shape))
            .expect("Selection text was painted");
        assert!(
            left >= response_rect.left() + 7.5,
            "The text must have room inside the highlight"
        );
    }

    #[test]
    fn ordinary_cell_text_aligns_with_the_padded_header() {
        let context = egui::Context::default();
        let mut state = TableState::default();
        let output = context.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400.0, 200.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    show(
                        ui,
                        "ordinary-alignment",
                        &[Column::new("Size", 150.0, 80.0, 1.0)],
                        &mut state,
                        1,
                        |_, _| 150.0,
                        |ui, _, _| {
                            ui.label("117.74 MiB");
                        },
                    );
                });
            },
        );
        let positions: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some((text.galley.job.text.as_str(), text.pos.x)),
                _ => None,
            })
            .collect();
        let header = positions
            .iter()
            .find(|(text, _)| *text == "Size")
            .unwrap()
            .1;
        let body = positions
            .iter()
            .find(|(text, _)| *text == "117.74 MiB")
            .unwrap()
            .1;
        assert!(
            (header - body).abs() < 1.0,
            "Ordinary text and headings must share the same inset"
        );
    }

    #[test]
    fn column_fit_is_available_from_a_keyboard_context_menu() {
        let context = egui::Context::default();
        crate::themes::apply(&context, "high-contrast");
        let mut state = TableState::default();
        let mut time = 0.0;
        let mut frame = |events: Vec<egui::Event>| {
            time += 0.1;
            let _ = context.run(
                egui::RawInput {
                    time: Some(time),
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(640.0, 360.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        show(
                            ui,
                            "keyboard-column-fit",
                            &[Column::new("Video", 120.0, 60.0, 0.0)],
                            &mut state,
                            1,
                            |_, _| 380.0,
                            |ui, _, _| {
                                ui.label("Generated content");
                            },
                        );
                    });
                },
            );
        };
        let key = |key, modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        frame(vec![]);
        frame(vec![key(egui::Key::Tab, Default::default())]);
        frame(vec![key(egui::Key::F10, egui::Modifiers::SHIFT)]);
        frame(vec![key(egui::Key::ArrowDown, Default::default())]);
        frame(vec![key(egui::Key::Enter, Default::default())]);
        frame(vec![]);
        assert_eq!(state.widths[0], 380.0);
        assert_eq!(state.restored[0], Some(120.0));
    }
    #[test]
    fn larger_controls_fit_their_rows_in_compact_and_full_tables() {
        for zoom in [1.0, 2.0] {
            for height in [130.0, 400.0] {
                let ctx = egui::Context::default();
                ctx.set_zoom_factor(zoom);
                ctx.style_mut(|style| {
                    style
                        .text_styles
                        .insert(egui::TextStyle::Body, egui::FontId::proportional(14.0));
                    style
                        .text_styles
                        .insert(egui::TextStyle::Button, egui::FontId::proportional(14.0));
                    style.spacing.button_padding = egui::vec2(16.0, 11.0);
                    style.spacing.interact_size = egui::vec2(44.0, 36.0);
                });
                let mut state = TableState::default();
                let mut controls = 0;
                let _=ctx.run(egui::RawInput{screen_rect:Some(Rect::from_min_size(egui::Pos2::ZERO,Vec2::new(800.0,height))),..Default::default()},|ctx|{
                egui::CentralPanel::default().show(ctx,|ui|{
                    show(ui,"larger-controls",&[Column::new("Select",65.0,55.0,0.0),Column::new("Video",200.0,100.0,1.0)],&mut state,8,|_,_|200.0,|ui,_,column|{
                        let bounds=ui.max_rect();
                        let response=if column==0{let mut checked=false;ui.add(Checkbox::new(&mut checked,""))}else{selectable_cell(ui,false,"Generated video")};
                        assert!(bounds.expand(0.1).contains_rect(response.rect),"Control clipped at zoom {zoom}, height {height}: {:?} in {bounds:?}",response.rect);
                        controls+=1;
                    });
                });
            });
                assert!(controls > 0);
            }
        }
    }

    #[test]
    fn selection_columns_keep_full_checkbox_targets_at_saved_and_dragged_minimums() {
        for zoom in [1.0, 2.0] {
            for title in ["Use", "Select"] {
                let ctx = egui::Context::default();
                ctx.set_zoom_factor(zoom);
                ctx.style_mut(|style| {
                    style.spacing.interact_size = egui::vec2(44.0, 36.0);
                    style.spacing.button_padding = egui::vec2(16.0, 11.0);
                    style.spacing.icon_width = 20.0;
                });
                seed_saved_layouts(
                    &ctx,
                    &SavedLayouts::from([(
                        "selection-minimum".into(),
                        SavedLayout {
                            widths: vec![24.0, 120.0],
                            manual: vec![true, false],
                            sort: None,
                        },
                    )]),
                );
                let mut state = TableState::default();
                let mut minimum = 0.0;
                let mut draw = |time: f64, events: Vec<egui::Event>, state: &mut TableState| {
                    let _=ctx.run(egui::RawInput{time:Some(time),screen_rect:Some(Rect::from_min_size(egui::Pos2::ZERO,Vec2::new(640.0,300.0))),events,..Default::default()},|ctx|{
                    egui::CentralPanel::default().show(ctx,|ui|{
                        let selection=Column::selection(ui,title);minimum=selection.minimum;
                        show(ui,"selection-minimum",&[selection,Column::new("Video",120.0,80.0,1.0)],state,2,|_,_|24.0,|ui,_,column|{
                            if column==0 {
                                let bounds=ui.max_rect();let mut checked=false;
                                let response=if title=="Use"{ui.add(Checkbox::without_text(&mut checked))}else{ui.add(Checkbox::new(&mut checked,""))};
                                assert!(bounds.expand(0.1).contains_rect(response.rect),"Checkbox clipped at {title}, zoom {zoom}: {:?} in {bounds:?}",response.rect);
                            }else{ui.label("Generated video");}
                        });
                    });
                });
                };
                draw(0.0, vec![], &mut state);
                let before = state.widths[0];
                let divider = egui::pos2(8.0 + before, 25.0);
                draw(1.0, pointer(divider, true), &mut state);
                draw(
                    1.1,
                    vec![egui::Event::PointerMoved(egui::pos2(-80.0, 25.0))],
                    &mut state,
                );
                draw(1.2, pointer(egui::pos2(-80.0, 25.0), false), &mut state);
                drop(draw);
                assert_eq!(
                    before, minimum,
                    "Saved narrow widths must be clamped to the active target size"
                );
                assert_eq!(
                    state.widths[0], minimum,
                    "Dragging must not narrow the checkbox target"
                );
                assert_eq!(
                    take_changed_layouts(&ctx).unwrap()["selection-minimum"].widths[0],
                    minimum
                );
            }
        }
    }

    #[test]
    fn saved_column_choices_round_trip_across_contexts_and_reset_without_rows() {
        let ctx = egui::Context::default();
        let mut state = TableState::default();
        frame(&ctx, &mut state, 0.0, vec![]);
        let start = egui::pos2(128.0, 25.0);
        let end = egui::pos2(188.0, 25.0);
        frame(&ctx, &mut state, 1.0, pointer(start, true));
        frame(&ctx, &mut state, 1.1, vec![egui::Event::PointerMoved(end)]);
        frame(&ctx, &mut state, 1.2, pointer(end, false));
        let sort = egui::pos2(50.0, 25.0);
        frame(&ctx, &mut state, 2.0, pointer(sort, true));
        frame(&ctx, &mut state, 2.1, pointer(sort, false));
        let saved =
            take_changed_layouts(&ctx).expect("User changes must be offered to preference storage");
        assert!(take_changed_layouts(&ctx).is_none());
        assert!((saved["interaction-test"].widths[0] - 180.0).abs() < 2.0);
        assert!(saved["interaction-test"].manual[0]);
        assert_eq!(saved["interaction-test"].sort, Some((0, true)));
        let encoded = serde_json::to_vec(&saved).unwrap();
        let decoded: SavedLayouts = serde_json::from_slice(&encoded).unwrap();
        let reopened = egui::Context::default();
        seed_saved_layouts(&reopened, &decoded);
        let mut restored = TableState::default();
        frame(&reopened, &mut restored, 0.0, vec![]);
        assert_eq!(restored.widths, state.widths);
        assert_eq!(restored.manual, state.manual);
        assert_eq!(restored.sort, state.sort);
        assert!(
            take_changed_layouts(&reopened).is_none(),
            "Restoration alone must not dirty preferences"
        );
        reset_columns(&reopened, "interaction-test", &mut restored);
        assert!(take_changed_layouts(&reopened).unwrap().is_empty());
        frame(&reopened, &mut restored, 1.0, vec![]);
        assert_eq!(restored.widths, vec![120.0, 100.0]);
        assert_eq!(restored.manual, vec![false, false]);
        assert_eq!(restored.sort, None);
    }

    #[test]
    fn saved_layouts_reject_unbounded_or_mismatched_values() {
        let valid = SavedLayout {
            widths: vec![120.0, 90.0],
            manual: vec![true, false],
            sort: Some((1, false)),
        };
        assert!(
            validate_saved_layouts(&SavedLayouts::from([(
                "generated-table".into(),
                valid.clone()
            )]))
            .is_ok()
        );
        for width in [f32::NAN, f32::INFINITY, 0.0, -1.0, 23.0, 2401.0] {
            let mut invalid = valid.clone();
            invalid.widths[0] = width;
            assert!(
                validate_saved_layouts(&SavedLayouts::from([("generated-table".into(), invalid)]))
                    .is_err()
            );
        }
        for invalid in [
            SavedLayout {
                manual: vec![],
                ..valid.clone()
            },
            SavedLayout {
                sort: Some((2, true)),
                ..valid.clone()
            },
            SavedLayout {
                widths: vec![100.0; MAX_COLUMNS + 1],
                manual: vec![false; MAX_COLUMNS + 1],
                sort: None,
            },
        ] {
            assert!(
                validate_saved_layouts(&SavedLayouts::from([("generated-table".into(), invalid)]))
                    .is_err()
            );
        }
        for key in ["", "../table", "table/name"] {
            assert!(
                validate_saved_layouts(&SavedLayouts::from([(key.into(), valid.clone())])).is_err()
            );
        }
        let too_many = (0..=MAX_LAYOUTS)
            .map(|index| (format!("table-{index}"), valid.clone()))
            .collect();
        assert!(validate_saved_layouts(&too_many).is_err());
        let ctx = egui::Context::default();
        seed_saved_layouts(&ctx, &too_many);
        let mut state = TableState::default();
        frame(&ctx, &mut state, 0.0, vec![]);
        assert_eq!(state.widths, vec![120.0, 100.0]);
        assert!(take_changed_layouts(&ctx).is_none());
    }

    #[test]
    fn summary_and_technical_views_restore_independent_column_sets() {
        let ctx = egui::Context::default();
        let layouts = SavedLayouts::from([
            (
                "summary".into(),
                SavedLayout {
                    widths: vec![180.0, 110.0],
                    manual: vec![true, false],
                    sort: Some((1, true)),
                },
            ),
            (
                "technical".into(),
                SavedLayout {
                    widths: vec![200.0, 120.0, 150.0],
                    manual: vec![false, true, true],
                    sort: Some((2, false)),
                },
            ),
        ]);
        seed_saved_layouts(&ctx, &layouts);
        let mut state = TableState::default();
        for id in ["summary", "technical", "summary"] {
            let columns: Vec<_> = layouts[id]
                .widths
                .iter()
                .map(|_| Column::new("Column", 100.0, 50.0, 1.0))
                .collect();
            let _ = ctx.run(Default::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    show(ui, id, &columns, &mut state, 0, |_, _| 100.0, |_, _, _| {});
                });
            });
            assert_eq!(state.widths, layouts[id].widths);
            assert_eq!(state.manual, layouts[id].manual);
            assert_eq!(state.sort, layouts[id].sort);
        }
        assert!(take_changed_layouts(&ctx).is_none());
    }
    fn selection_frame(
        context: &egui::Context,
        state: &mut TableState,
        time: f64,
        events: Vec<egui::Event>,
    ) -> (Vec<Rect>, bool, Vec<(String, f32)>) {
        let mut rects = Vec::new();
        let mut clicked = false;
        let output=context.run(egui::RawInput {time:Some(time),screen_rect:Some(Rect::from_min_size(egui::Pos2::ZERO,Vec2::new(640.0,360.0))),events,..Default::default()},|ctx| {
            egui::CentralPanel::default().show(ctx,|ui| {
                show(ui,"selection-alignment-test",&[Column::new("Video",220.0,80.0,1.0)],state,3,|_,_|220.0,|ui,row,_| {
                    let padding=ui.spacing().button_padding;
                    let response=selectable_cell(ui,row!=1,["Short", "A much longer generated title that must be clipped to the available column width", "Medium"][row]);
                    assert_eq!(ui.spacing().button_padding,padding,"A selection cell must not change menu or neighbouring button padding");
                    rects.push(response.rect);if row==0 && response.clicked(){clicked=true;}
                });
            });
        });
        let text = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some((text.galley.job.text.clone(), text.pos.x)),
                _ => None,
            })
            .collect();
        (rects, clicked, text)
    }
    #[test]
    fn selected_cells_and_headers_align_and_the_full_cell_is_clickable() {
        for zoom in [1.0, 2.0] {
            let ctx = egui::Context::default();
            ctx.set_zoom_factor(zoom);
            let mut state = TableState::default();
            let (rects, _, texts) = selection_frame(&ctx, &mut state, 0.0, vec![]);
            assert_eq!(rects.len(), 3);
            for rect in &rects[1..] {
                assert!((rect.left() - rects[0].left()).abs() < 0.5);
                assert!(
                    (rect.right() - rects[0].right()).abs() < 0.5,
                    "Selection width must not depend on title length"
                );
            }
            let header = texts.iter().find(|(text, _)| text == "Video").unwrap().1;
            let body = texts.iter().find(|(text, _)| text == "Short").unwrap().1;
            assert!(
                (header - body).abs() < 1.0,
                "Header ({header}) and cell ({body}) text must share a left edge"
            );
            let click = egui::pos2(rects[0].right() - 2.0, rects[0].center().y);
            selection_frame(&ctx, &mut state, 1.0, pointer(click, true));
            let (_, clicked, _) = selection_frame(&ctx, &mut state, 1.05, pointer(click, false));
            assert!(clicked, "The whole selected cell should be clickable");
        }
    }
    #[test]
    fn flexible_columns_fill_space_and_manual_widths_remain_fixed() {
        let columns = [
            Column::new("A", 100.0, 50.0, 1.0),
            Column::new("B", 100.0, 50.0, 1.0),
        ];
        let state = TableState::default();
        assert_eq!(resolved_widths(&columns, &state, 400.0), vec![200.0, 200.0]);
        let state = TableState {
            widths: vec![125.0, 100.0],
            manual: vec![true, false],
            ..Default::default()
        };
        assert_eq!(resolved_widths(&columns, &state, 400.0), vec![125.0, 275.0]);
        assert_eq!(resolved_widths(&columns, &state, 100.0), vec![125.0, 50.0]);
    }
    #[test]
    fn automatic_columns_shrink_proportionally_but_keep_their_minimums() {
        let columns = [
            Column::new("Video", 200.0, 100.0, 1.0),
            Column::new("Status", 100.0, 50.0, 0.0),
        ];
        let state = TableState::default();
        assert_eq!(resolved_widths(&columns, &state, 225.0), vec![150.0, 75.0]);
        assert_eq!(resolved_widths(&columns, &state, 150.0), vec![100.0, 50.0]);
        assert_eq!(
            resolved_widths(&columns, &state, 120.0),
            vec![100.0, 50.0],
            "A viewport smaller than all minimums retains horizontal scrolling"
        );
        assert_eq!(
            resolved_widths(&columns, &state, 600.0),
            vec![500.0, 100.0],
            "Existing weighted expansion is retained"
        );
    }
    #[test]
    fn responsive_widths_keep_manual_choices_and_restore_after_repeated_resizes() {
        let columns = [
            Column::new("Video", 180.0, 50.0, 1.0),
            Column::new("Status", 160.0, 50.0, 1.0),
        ];
        let state = TableState {
            widths: vec![180.0, 160.0],
            manual: vec![true, false],
            ..Default::default()
        };
        for (available, expected) in [
            (280.0, vec![180.0, 100.0]),
            (200.0, vec![180.0, 50.0]),
            (500.0, vec![180.0, 320.0]),
            (280.0, vec![180.0, 100.0]),
            (500.0, vec![180.0, 320.0]),
        ] {
            assert_eq!(resolved_widths(&columns, &state, available), expected);
        }
        assert_eq!(
            state.widths,
            vec![180.0, 160.0],
            "Temporary shrink must not overwrite stored preferred widths"
        );
        let manual = TableState {
            manual: vec![true, true],
            ..state
        };
        assert_eq!(
            resolved_widths(&columns, &manual, 100.0),
            vec![180.0, 160.0]
        );
    }
    fn measured_frame(
        context: &egui::Context,
        state: &mut TableState,
        time: f64,
        events: Vec<egui::Event>,
    ) -> (usize, usize) {
        let mut cells = 0;
        let mut measurements = 0;
        let _ = context.run(
            egui::RawInput {
                time: Some(time),
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(640.0, 400.0),
                )),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    show(
                        ui,
                        "interaction-test",
                        &[
                            Column::new("Name", 120.0, 50.0, 0.0),
                            Column::new("Size", 100.0, 50.0, 0.0),
                        ],
                        state,
                        100_000,
                        |_, column| {
                            measurements += 1;
                            [300.0, 130.0][column]
                        },
                        |ui, row, _| {
                            ui.label(row.to_string());
                            cells += 1;
                        },
                    );
                });
            },
        );
        (cells, measurements)
    }
    fn frame(
        context: &egui::Context,
        state: &mut TableState,
        time: f64,
        events: Vec<egui::Event>,
    ) -> usize {
        measured_frame(context, state, time, events).0
    }
    fn pointer(position: egui::Pos2, pressed: bool) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(position),
            egui::Event::PointerButton {
                pos: position,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    }
    #[test]
    fn headers_sort_and_rows_are_virtualised_in_a_bounded_viewport() {
        let context = egui::Context::default();
        let mut state = TableState::default();
        let cells = frame(&context, &mut state, 0.0, vec![]);
        assert!(cells > 0 && cells < 100);
        let position = egui::pos2(50.0, 25.0);
        frame(&context, &mut state, 1.0, pointer(position, true));
        frame(&context, &mut state, 1.05, pointer(position, false));
        assert_eq!(state.sort, Some((0, true)));
        frame(&context, &mut state, 2.0, pointer(position, true));
        frame(&context, &mut state, 2.05, pointer(position, false));
        assert_eq!(state.sort, Some((0, false)));
    }
    #[test]
    fn horizontal_scroll_resets_before_rendering_when_the_columns_fit() {
        let context = egui::Context::default();
        let mut state = TableState {
            scroll_x: 310.0,
            ..Default::default()
        };
        let draw = |width, state: &mut TableState| {
            let mut positions = Vec::new();
            let _ = context.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(width, 300.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let outer_left = ui.available_rect_before_wrap().left();
                        let columns = [
                            Column::new("Select", 140.0, 120.0, 0.0),
                            Column::new("Name", 660.0, 620.0, 1.0),
                        ];
                        show(
                            ui,
                            "resize-scroll",
                            &columns,
                            state,
                            1,
                            |_, _| 660.0,
                            |ui, _, column| {
                                if column == 0 {
                                    positions.push((
                                        outer_left,
                                        ui.max_rect().left(),
                                        ui.clip_rect(),
                                    ));
                                }
                            },
                        );
                    });
                },
            );
            positions[0]
        };
        let (_, narrow_left, narrow_clip) = draw(480.0, &mut state);
        assert!(state.scroll_x > 0.0);
        assert!(narrow_left < narrow_clip.left());
        let (outer_left, first_cell_left, clip) = draw(1080.0, &mut state);
        assert_eq!(state.scroll_x, 0.0);
        assert!((first_cell_left - outer_left - CELL_INSET).abs() < 1.0);
        assert!((clip.left()..=clip.right()).contains(&first_cell_left));
    }

    #[test]
    fn following_a_link_reveals_a_distant_row_and_releases_scroll_control() {
        let ctx = egui::Context::default();
        let mut table = TableState::default();
        let draw = |state: &mut TableState, target: usize| {
            let mut visible = false;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(420.0, 220.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        show(
                            ui,
                            "follow-link",
                            &[Column::new("Name", 800.0, 800.0, 0.0)],
                            state,
                            150,
                            |_, _| 800.0,
                            |ui, index, _| {
                                let label = ui.label("Test");
                                if index == target && ui.clip_rect().contains(label.rect.center()) {
                                    visible = true;
                                }
                            },
                        );
                    });
                },
            );
            visible
        };
        assert!(!draw(&mut table, 100));
        table.scroll_x = 120.0;
        table.reveal_row(100);
        assert!(draw(&mut table, 100));
        assert_eq!(table.scroll_x, 0.0);
        assert!(table.reveal.is_none());
        table.reveal_row(0);
        assert!(draw(&mut table, 0));
    }

    #[test]
    fn wide_table_uses_its_scrollbar_and_can_return_to_first_column() {
        let context = egui::Context::default();
        context.style_mut(|style| style.spacing.scroll.floating = false);
        let mut state = TableState {
            sort: Some((1, true)),
            ..Default::default()
        };
        let draw = |time, events, state: &mut TableState| {
            let mut scrollbar = Id::NULL;
            let output = context.run(
                egui::RawInput {
                    time: Some(time),
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(480.0, 380.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        state.first_column_button(ui);
                        let body = Id::new("wide-queue").with("body");
                        scrollbar = ui.make_persistent_id(Id::new(body)).with(0_usize);
                        show(
                            ui,
                            "wide-queue",
                            &[
                                Column::new("Name", 600.0, 600.0, 0.0),
                                Column::new("Details", 480.0, 480.0, 0.0),
                            ],
                            state,
                            60,
                            |_, _| 600.0,
                            |ui, _, _| {
                                ui.label("Generated media");
                            },
                        );
                    });
                },
            );
            (output, context.read_response(scrollbar).unwrap().rect)
        };
        let (_, bar) = draw(0.0, vec![], &mut state);
        let start = egui::pos2(240.0, 125.0);
        let beyond_left = egui::pos2(-300.0, 125.0);
        draw(1.0, pointer(start, true), &mut state);
        draw(
            1.1,
            vec![egui::Event::PointerMoved(beyond_left)],
            &mut state,
        );
        draw(1.2, pointer(beyond_left, false), &mut state);
        assert_eq!(state.scroll_x, 0.0, "Dragging a row must not pan the table");

        let bar_start = egui::pos2(bar.left() + 12.0, bar.center().y);
        let beyond_right = egui::pos2(1200.0, bar.center().y);
        draw(2.0, pointer(bar_start, true), &mut state);
        draw(
            2.1,
            vec![egui::Event::PointerMoved(beyond_right)],
            &mut state,
        );
        draw(2.2, pointer(beyond_right, false), &mut state);
        assert!(
            (580.0..680.0).contains(&state.scroll_x),
            "{}",
            state.scroll_x
        );

        let (output, _) = draw(3.0, vec![], &mut state);
        let first_column = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.job.text == "First Column" => {
                    Some(text.pos + text.galley.size() * 0.5)
                }
                _ => None,
            })
            .expect("The first-column control remains on screen");
        draw(3.1, pointer(first_column, true), &mut state);
        draw(3.2, pointer(first_column, false), &mut state);
        assert_eq!(state.scroll_x, 0.0);
        assert_eq!(state.sort, Some((1, true)));
        assert_eq!(state.widths, [600.0, 480.0]);
    }

    #[test]
    fn sort_indicators_are_drawn_in_both_directions_and_announced() {
        for ascending in [true, false] {
            let context = egui::Context::default();
            context.enable_accesskit();
            context.style_mut(|style| {
                style
                    .text_styles
                    .insert(egui::TextStyle::Button, egui::FontId::monospace(20.0));
            });
            let mut state = TableState {
                sort: Some((0, ascending)),
                ..Default::default()
            };
            let output = context.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    show(
                        ui,
                        "sort-indicator",
                        &[Column::new("Name", 145.0, 110.0, 0.0)],
                        &mut state,
                        1,
                        |_, _| 145.0,
                        |ui, _, _| {
                            ui.label("Generated media");
                        },
                    );
                });
            });
            let clip_and_arrow = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Path(path) if path.points.len() == 3 => {
                        Some((shape.clip_rect, path))
                    }
                    _ => None,
                })
                .expect("Draw the direction marker independently of the font");
            let (clip, arrow) = clip_and_arrow;
            assert!(arrow.points.iter().all(|point| clip.contains(*point)));
            assert_eq!(arrow.points[0].y, arrow.points[2].y);
            assert_eq!(ascending, arrow.points[1].y < arrow.points[0].y);
            let label = if ascending {
                "Name (sorted ascending)"
            } else {
                "Name (sorted descending)"
            };
            assert!(
                output
                    .platform_output
                    .accesskit_update
                    .unwrap()
                    .nodes
                    .iter()
                    .any(|(_, node)| node.label() == Some(label))
            );
        }
    }

    #[test]
    fn divider_drag_and_repeated_double_click_fit_then_restore() {
        let context = egui::Context::default();
        let mut state = TableState::default();
        frame(&context, &mut state, 0.0, vec![]);
        let start = egui::pos2(128.0, 25.0);
        let end = egui::pos2(188.0, 25.0);
        frame(&context, &mut state, 1.0, pointer(start, true));
        frame(
            &context,
            &mut state,
            1.1,
            vec![egui::Event::PointerMoved(end)],
        );
        frame(&context, &mut state, 1.2, pointer(end, false));
        assert!(
            (state.widths[0] - 180.0).abs() < 2.0,
            "dragged width {}",
            state.widths[0]
        );
        for (offset, expected) in [(3.0, 300.0), (5.0, 180.0)] {
            let position = egui::pos2(8.0 + state.widths[0], 25.0);
            frame(&context, &mut state, offset, pointer(position, true));
            frame(
                &context,
                &mut state,
                offset + 0.05,
                pointer(position, false),
            );
            frame(&context, &mut state, offset + 0.1, pointer(position, true));
            frame(
                &context,
                &mut state,
                offset + 0.15,
                pointer(position, false),
            );
            assert!(
                (state.widths[0] - expected).abs() < 2.0,
                "fitted width {}",
                state.widths[0]
            );
        }
    }

    #[test]
    fn large_tables_measure_only_the_column_explicitly_fitted() {
        let context = egui::Context::default();
        let mut state = TableState::default();
        for time in [0.0, 1.0, 2.0] {
            let (cells, measurements) = measured_frame(&context, &mut state, time, vec![]);
            assert!(cells > 0 && cells < 100);
            assert_eq!(
                measurements, 0,
                "An ordinary repaint must not measure the complete library"
            );
        }
        for (time, expected) in [(4.0, 1), (6.0, 0)] {
            let position = egui::pos2(8.0 + state.widths[0], 25.0);
            let mut measured = 0;
            for (offset, pressed) in [(0.0, true), (0.05, false), (0.1, true), (0.15, false)] {
                measured += measured_frame(
                    &context,
                    &mut state,
                    time + offset,
                    pointer(position, pressed),
                )
                .1;
            }
            assert_eq!(
                measured, expected,
                "Only fitting, not restoration, measures content"
            );
        }
    }
}

#[test]
fn narrow_filename_keeps_episode_and_extension() {
    let _ = egui::Context::default().run(Default::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let a = fit_filename(ui, "Summer trip · 日本 - Chapter 01.mp4", 130.0);
            let b = fit_filename(ui, "Summer trip · 日本 - Chapter 02.mp4", 130.0);
            assert_ne!(a, b);
            assert!(a.ends_with("01.mp4") && b.ends_with("02.mp4"));
            for width in [65., 90., 106.] {
                assert_ne!(
                    fit_filename(ui, "Summer trip · 日本 - Chapter 01.mp4", width),
                    fit_filename(ui, "Summer trip · 日本 - Chapter 02.mp4", width)
                );
            }
            for width in [65., 90., 106.] {
                assert_ne!(
                    fit_filename(ui, "A long title 01.mp4", width),
                    fit_filename(ui, "A long title 01.mkv", width)
                );
            }
            assert_eq!(fit_filename(ui, "short.mkv", 200.0), "short.mkv");
        });
    });
}
