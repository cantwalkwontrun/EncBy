// Language: en-GB
//! Compact contextual help remains available by pointer and keyboard.
use eframe::egui::{self, Response, RichText};
use std::hash::Hash;

pub fn info(ui: &mut egui::Ui, id: impl Hash, text: &str) -> Response {
    let summary = text
        .lines()
        .next()
        .unwrap_or("Help")
        .split(". ")
        .next()
        .unwrap_or("Help");
    named_info(ui, id, &format!("Help: {summary}"), text)
}

pub fn named_info(ui: &mut egui::Ui, id: impl Hash, accessible_name: &str, text: &str) -> Response {
    ui.push_id(id, |ui| {
        let response = ui.small_button("?").on_hover_text(text);
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), accessible_name)
        });
        if response.has_focus() {
            egui::Tooltip::for_widget(&response).show(|ui| {
                body(ui, text);
            });
        }
        egui::Popup::menu(&response).show(|ui| {
            body(ui, text);
        });
        response
    })
    .inner
}

pub fn label(ui: &mut egui::Ui, id: impl Hash, caption: &str, text: &str) -> Response {
    ui.horizontal_wrapped(|ui| {
        ui.label(caption).on_hover_text(text);
        named_info(ui, id, &format!("{caption} Help"), text)
    })
    .inner
}

/// Fit a location field beside its buttons when possible. At narrow widths the
/// field takes a full row and `horizontal_wrapped` moves buttons beneath it.
pub fn location_field_width(ui: &egui::Ui, buttons: &[&str], minimum: f32) -> f32 {
    let font = egui::TextStyle::Button.resolve(ui.style());
    let padding = ui.spacing().button_padding.x * 2.0;
    let reserved: f32 = buttons
        .iter()
        .map(|label| {
            ui.fonts_mut(|fonts| {
                fonts
                    .layout_no_wrap((*label).into(), font.clone(), egui::Color32::WHITE)
                    .size()
                    .x
            }) + padding
                + ui.spacing().item_spacing.x
        })
        .sum();
    let available = ui.available_width().max(1.0);
    // TextEdit's desired width is its inner width; reserve its horizontal
    // frame margins and a small rounding allowance before placing buttons.
    let remaining = available - reserved - 10.0;
    if remaining >= minimum {
        remaining
    } else {
        (available - 10.0).max(1.0)
    }
}

/// Use aligned columns when they fit, or stack labels above fields at narrow sizes.
pub fn responsive_form(
    ui: &mut egui::Ui,
    id: impl Hash,
    labels: &[&str],
    maximum: f32,
    contents: impl FnOnce(&mut egui::Ui, bool, f32),
) {
    let font = egui::TextStyle::Body.resolve(ui.style());
    let label = ui.fonts_mut(|fonts| {
        labels
            .iter()
            .map(|label| {
                fonts
                    .layout_no_wrap((*label).into(), font.clone(), egui::Color32::WHITE)
                    .size()
                    .x
            })
            .fold(0.0_f32, f32::max)
    });
    let available = ui.available_width().max(1.0);
    let columns = available - label - 14.0 - 10.0;
    if columns < 100.0 {
        contents(ui, true, (available - 10.0).max(1.0).min(maximum));
    } else {
        egui::Grid::new(id)
            .num_columns(2)
            .spacing([14.0, 8.0])
            .show(ui, |ui| contents(ui, false, columns.min(maximum)));
    }
}

pub fn form_row_end(ui: &mut egui::Ui, stacked: bool) {
    if stacked {
        ui.add_space(4.0);
    } else {
        ui.end_row();
    }
}

fn body(ui: &mut egui::Ui, text: &str) {
    ui.set_max_width((ui.ctx().content_rect().width() - 40.0).clamp(160.0, 440.0));
    for line in text.lines() {
        ui.label(RichText::new(line).color(crate::themes::current(ui.ctx()).text));
    }
}

/// The picker and saved batch already supply the paths. Rendering the list
/// must not touch the file system, even when the selection is on a network share.
pub fn selected_sources(ui: &mut egui::Ui, selection: &crate::model::SelectedSources) {
    use crate::model::SelectedSources;
    let count = selection.paths().count();
    let noun = match (selection, count) {
        (SelectedSources::Folders(_), 1) => "folder",
        (SelectedSources::Folders(_), _) => "folders",
        (SelectedSources::Videos(_), 1) => "video",
        (SelectedSources::Videos(_), _) => "videos",
        (SelectedSources::Mixed { .. }, _) => "items",
    };
    egui::CollapsingHeader::new(format!("{count} selected {noun}"))
        .id_salt("selected-source-list")
        .show(ui, |ui| {
            let row_height = ui.text_style_height(&egui::TextStyle::Body);
            egui::ScrollArea::vertical()
                .animated(false)
                .max_height(6.0 * (row_height + ui.spacing().item_spacing.y))
                .show_rows(ui, row_height, count, |ui, rows| {
                    for path in selection.paths().skip(rows.start).take(rows.len()) {
                        let name = path
                            .file_name()
                            .unwrap_or_else(|| path.as_os_str())
                            .to_string_lossy();
                        let full_path = path.to_string_lossy();
                        let label = egui::Label::new(name)
                            .truncate()
                            .show_tooltip_when_elided(false)
                            .sense(egui::Sense::focusable_noninteractive());
                        let response = ui.add(label).on_hover_text(full_path.as_ref());
                        response.widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::WidgetType::Label,
                                response.enabled(),
                                full_path.as_ref(),
                            )
                        });
                        if response.gained_focus() {
                            // Keep an adjacent row rendered for both Tab and Shift+Tab.
                            let margin = egui::vec2(0.0, row_height + ui.spacing().item_spacing.y);
                            ui.scroll_to_rect(response.rect.expand2(margin), None);
                        }
                        if response.has_focus() {
                            egui::Tooltip::for_widget(&response).show(|ui| {
                                ui.label(full_path.as_ref());
                            });
                        }
                    }
                });
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn location_fields_and_buttons_fit_or_wrap_without_horizontal_clipping() {
        for zoom in [1.0, 2.0] {
            for width in [800.0, 420.0, 250.0] {
                let ctx = egui::Context::default();
                ctx.set_zoom_factor(zoom);
                let mut bounds = None;
                let mut controls = Vec::new();
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 600.0),
                    )),
                    ..Default::default()
                };
                for _ in 0..2 {
                    controls.clear();
                    let _ = ctx.run(input.clone(), |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            ui.spacing_mut().button_padding = egui::vec2(13.0, 8.0);
                            bounds = Some(ui.available_rect_before_wrap());
                            ui.horizontal_wrapped(|ui| {
                                let field =
                                    location_field_width(ui, &["Browse", "Use Default"], 100.0);
                                let mut value = String::new();
                                controls.push(
                                    ui.add(
                                        egui::TextEdit::singleline(&mut value).desired_width(field),
                                    )
                                    .rect,
                                );
                                controls.push(ui.button("Browse").rect);
                                controls.push(ui.button("Use Default").rect);
                            });
                        });
                    });
                }
                let bounds = bounds.unwrap();
                assert_eq!(controls.len(), 3);
                for control in &controls {
                    assert!(
                        control.left() >= bounds.left() - 0.5
                            && control.right() <= bounds.right() + 0.5,
                        "A location control is clipped at width {width}, zoom {zoom}: {control:?} in {bounds:?}"
                    );
                }
                assert!((controls[0].left() - bounds.left()).abs() < 0.5);
                if width < 300.0 {
                    assert!(
                        controls[1].top() > controls[0].top(),
                        "Buttons should wrap below the field at width {width}, zoom {zoom}: {controls:?}"
                    );
                }
            }
        }
    }
    #[test]
    fn single_browse_button_stays_beside_field_when_space_is_available() {
        for zoom in [1.0, 2.0] {
            let ctx = egui::Context::default();
            ctx.set_zoom_factor(zoom);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(300.0, 500.0),
                )),
                ..Default::default()
            };
            let mut field = None;
            let mut button = None;
            let mut bounds = None;
            for _ in 0..3 {
                let _ = ctx.run(input.clone(), |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.spacing_mut().button_padding = egui::vec2(13.0, 8.0);
                        ui.spacing_mut().item_spacing = egui::vec2(10.0, 9.0);
                        bounds = Some(ui.available_rect_before_wrap());
                        ui.add_enabled_ui(true, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                let width = location_field_width(ui, &["Browse"], 80.0);
                                let mut value = String::new();
                                field = Some(
                                    ui.add(
                                        egui::TextEdit::singleline(&mut value)
                                            .hint_text("Default folder")
                                            .desired_width(width),
                                    )
                                    .rect,
                                );
                                button = Some(ui.button("Browse").rect);
                            });
                        });
                    });
                });
            }
            let field = field.unwrap();
            let button = button.unwrap();
            let bounds = bounds.unwrap();
            assert!(
                button.top() < field.bottom() && button.bottom() > field.top(),
                "Browse should remain on the field row at zoom {zoom}"
            );
            assert!(
                button.right() <= bounds.right() + 0.5,
                "Browse should fit in the available width"
            );
        }
    }
    #[test]
    fn provider_form_fields_stay_aligned_and_stack_in_narrow_windows() {
        for zoom in [1.0, 2.0] {
            for width in [800.0, 420.0, 170.0] {
                let ctx = egui::Context::default();
                ctx.set_zoom_factor(zoom);
                let mut bounds = None;
                let mut fields = Vec::new();
                let mut stacked = false;
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 600.0),
                    )),
                    ..Default::default()
                };
                for _ in 0..2 {
                    fields.clear();
                    let _ = ctx.run(input.clone(), |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            bounds = Some(ui.available_rect_before_wrap());
                            responsive_form(
                                ui,
                                "generated-form",
                                &["Address", "Connection Test Endpoint", "Languages"],
                                430.0,
                                |ui, is_stacked, field_width| {
                                    stacked = is_stacked;
                                    for label in
                                        ["Address", "Connection Test Endpoint", "Languages"]
                                    {
                                        ui.label(label);
                                        let mut value = String::new();
                                        fields.push(
                                            ui.add(
                                                egui::TextEdit::singleline(&mut value)
                                                    .desired_width(field_width),
                                            )
                                            .rect,
                                        );
                                        form_row_end(ui, is_stacked);
                                    }
                                },
                            );
                        });
                    });
                }
                let bounds = bounds.unwrap();
                assert_eq!(fields.len(), 3);
                for field in &fields {
                    assert!(
                        field.left() >= bounds.left() - 0.5
                            && field.right() <= bounds.right() + 0.5,
                        "A form field is clipped at width {width}, zoom {zoom}: {field:?} in {bounds:?}"
                    );
                    assert!(
                        (field.left() - fields[0].left()).abs() < 0.5
                            && (field.right() - fields[0].right()).abs() < 0.5
                    );
                }
                assert_eq!(stacked, width == 170.0);
            }
        }
    }
    #[test]
    fn help_is_an_enabled_focusable_control_without_editing_values() {
        let ctx = egui::Context::default();
        let mut id = None;
        let mut enabled = false;
        let _ = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let response = info(ui, "generated-help", "First sentence.\nSecond sentence.");
                enabled = response.enabled();
                id = Some(response.id);
            });
        });
        assert!(enabled);
        let id = id.unwrap();
        ctx.memory_mut(|memory| memory.request_focus(id));
        let mut focused = false;
        let _ = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                focused =
                    info(ui, "generated-help", "First sentence.\nSecond sentence.").has_focus();
            });
        });
        assert!(focused);
    }

    #[test]
    fn folder_disclosure_opens_by_keyboard_and_announces_full_paths() {
        let ctx = egui::Context::default();
        ctx.style_mut(|style| style.animation_time = 0.0);
        let paths: Vec<std::path::PathBuf> = (1..=11)
            .map(|index| {
                format!(r"C:\generated\a long folder name with a common prefix {index}").into()
            })
            .collect();
        let choices = crate::model::SelectedSources::Folders(paths.clone());
        let frame = |key: Option<egui::Key>, modifiers: egui::Modifiers| {
            let mut input = egui::RawInput {
                modifiers,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(215.0, 240.0),
                )),
                ..Default::default()
            };
            if let Some(key) = key {
                for pressed in [true, false] {
                    input.events.push(egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed,
                        repeat: false,
                        modifiers,
                    });
                }
            }
            ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| selected_sources(ui, &choices));
            })
        };
        let focused = |output: &egui::FullOutput, label: &str| {
            output.platform_output.events.iter().any(|event| {
            matches!(event, egui::output::OutputEvent::FocusGained(info) if info.label.as_deref() == Some(label))
        })
        };
        frame(None, egui::Modifiers::NONE);
        assert!(focused(
            &frame(Some(egui::Key::Tab), egui::Modifiers::NONE),
            "11 selected folders"
        ));
        frame(Some(egui::Key::Enter), egui::Modifiers::NONE);
        frame(None, egui::Modifiers::NONE);
        for (index, path) in paths.iter().enumerate() {
            let mut output = frame(Some(egui::Key::Tab), egui::Modifiers::NONE);
            let label = path.to_str().unwrap();
            // Once the list overflows, egui puts the scrolling surface before its rows.
            if index == 0 && !focused(&output, label) {
                output = frame(Some(egui::Key::Tab), egui::Modifiers::NONE);
            }
            assert!(
                focused(&output, label),
                "Keyboard focus missed {path:?}: {:?}",
                output.platform_output.events
            );
            frame(None, egui::Modifiers::NONE);
        }
        for path in paths.iter().rev().skip(1) {
            let output = frame(Some(egui::Key::Tab), egui::Modifiers::SHIFT);
            let next = frame(None, egui::Modifiers::NONE);
            let label = path.to_str().unwrap();
            assert!(
                focused(&output, label) || focused(&next, label),
                "Reverse focus missed {path:?}: {:?} and {:?}",
                output.platform_output.events,
                next.platform_output.events
            );
        }
    }

    #[test]
    fn focused_help_announces_the_control_instead_of_an_ambiguous_question_mark() {
        let ctx = egui::Context::default();
        let _ = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                label(
                    ui,
                    "frame-rate-help",
                    "Frame Rate",
                    "Maximum output frame rate.",
                );
            });
        });
        let input = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Tab,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let output = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let response = label(
                    ui,
                    "frame-rate-help",
                    "Frame Rate",
                    "Maximum output frame rate.",
                );
                assert!(response.has_focus() && response.enabled());
            });
        });
        assert!(output.platform_output.events.iter().any(|event|matches!(event,
            egui::output::OutputEvent::FocusGained(info) if info.label.as_deref()==Some("Frame Rate Help"))));
    }
}
