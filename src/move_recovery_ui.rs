// Language: en-GB
use crate::backend::move_recovery::{Review, Status};
use crate::themes::Checkbox;
use eframe::egui;
use std::collections::BTreeSet;

#[derive(Default)]
pub(super) struct MoveReturnView {
    open: bool,
    pub(super) working: bool,
    review: Option<Review>,
    error: Option<String>,
    selected: BTreeSet<String>,
    focused: Option<usize>,
}
pub(super) enum Request {
    Retry(Review),
    Stop,
}
impl MoveReturnView {
    pub(super) fn start(&mut self, retry: bool) {
        if retry {
            self.open = true;
            self.working = true;
            self.error = None;
        } else {
            *self = Self {
                open: true,
                working: true,
                ..Self::default()
            };
        }
    }
    pub(super) fn include_unselected(&self, review: &mut Review) {
        if !review.retried {
            return;
        }
        if let Some(previous) = self
            .review
            .as_ref()
            .filter(|previous| previous.work == review.work)
        {
            let ids: BTreeSet<_> = review.rows.iter().map(|row| row.id.clone()).collect();
            review.rows.extend(
                previous
                    .rows
                    .iter()
                    .filter(|row| !ids.contains(&row.id))
                    .cloned(),
            );
            review
                .rows
                .sort_by(|a, b| a.source.cmp(&b.source).then(a.id.cmp(&b.id)));
            for warning in &previous.warnings {
                if !review.warnings.contains(warning) {
                    review.warnings.push(warning.clone());
                }
            }
        }
    }
    pub(super) fn accept(&mut self, result: std::result::Result<Review, String>) {
        self.working = false;
        match result {
            Ok(review) => {
                self.selected = review
                    .rows
                    .iter()
                    .filter(|row| row.status.retryable())
                    .map(|row| row.id.clone())
                    .collect();
                self.focused = review
                    .rows
                    .iter()
                    .position(|row| {
                        matches!(row.status, Status::StillPending | Status::NeedsReview)
                    })
                    .or_else(|| (!review.rows.is_empty()).then_some(0));
                self.review = Some(review);
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
    }
    pub(super) fn show(&mut self, ctx: &egui::Context, busy: bool) -> Option<Request> {
        if !self.open {
            return None;
        }
        let screen = ctx.content_rect();
        let width = (screen.width() - 40.0).clamp(100.0, 760.0);
        let height = (screen.height() - 72.0).clamp(120.0, 620.0);
        let mut request = None;
        let mut close = false;
        let window = egui::Window::new("Pending Original Returns")
            .id(egui::Id::new("pending-original-returns"))
            .collapsible(false)
            .resizable(false)
            .constrain_to(screen)
            .default_width(width);
        window.open(&mut self.open).show(ctx,|ui|{
            ui.set_width(width);
            let footer=ui.spacing().interact_size.y*2.0+ui.spacing().item_spacing.y*4.0;
            egui::ScrollArea::vertical().id_salt("original-return-details").min_scrolled_height(0.0)
                .max_height((height-footer).max(36.0)).show(ui,|ui| {
                if let Some(error)=&self.error {ui.colored_label(crate::themes::current(ui.ctx()).warning,error);}
                if self.working {ui.label("Checking original return records…");return;}
                let Some(review)=&self.review else{return;};
                ui.strong(review.summary());
                if !review.retried && !review.rows.is_empty(){
                    ui.label("Retry checks the protected original and its recorded destination before returning the verified video or restoring the original.");
                }
                if !review.warnings.is_empty() {
                    egui::CollapsingHeader::new(format!("Review notes ({})",review.warnings.len())).default_open(review.warnings.len()<=3).show(ui,|ui|{
                        for warning in &review.warnings {ui.add(egui::Label::new(warning).wrap());}
                    });
                }
                if review.rows.is_empty(){return;}
                let row_height=ui.spacing().interact_size.y.max(28.0);
                ui.horizontal_wrapped(|ui|{
                    if ui.button("Select Pending").clicked(){self.selected=review.rows.iter().filter(|row|row.status.retryable()).map(|row|row.id.clone()).collect();}
                    if ui.button("Clear Selection").clicked(){self.selected.clear();}
                });
                egui::ScrollArea::vertical().id_salt("original-return-rows").max_height((height*0.40).max(row_height))
                    .min_scrolled_height(row_height).show_rows(ui,row_height,review.rows.len(),|ui,range|{
                    for index in range {
                        let row=&review.rows[index];
                        ui.horizontal(|ui|{
                            let mut checked=self.selected.contains(&row.id);
                            let response=ui.add_enabled(row.status.retryable(),Checkbox::without_text(&mut checked));
                            let name=row.source.file_name().unwrap_or(row.source.as_os_str()).to_string_lossy();
                            response.widget_info(||egui::WidgetInfo::selected(egui::WidgetType::Checkbox,response.enabled(),checked,format!("Retry return for {name}")));
                            if response.changed(){if checked {self.selected.insert(row.id.clone());}else{self.selected.remove(&row.id);}}
                            let label=format!("{} · {}",row.status.label(),name);
                            if ui.add(egui::Button::selectable(self.focused==Some(index),label).truncate()).on_hover_text(row.source.display().to_string()).clicked() {
                                self.focused=Some(index);
                            }
                        });
                    }
                });
                if let Some(row)=self.focused.and_then(|index|review.rows.get(index)){
                    ui.separator();
                    for (label,path) in [("Original",&row.source),("Recorded output",&row.output)] {
                        ui.add(egui::Label::new(format!("{label} · {}",path.display())).wrap());
                    }
                    ui.add(egui::Label::new(&row.reason).wrap());
                }
            });
            ui.separator();
            ui.horizontal_wrapped(|ui|{
                if self.working {
                    if ui.add_enabled(busy,egui::Button::new("Stop")).clicked(){request=Some(Request::Stop);}
                } else if let Some(review)=&self.review {
                    let count=self.selected.len();
                    if ui.add_enabled(!busy&&count>0,egui::Button::new(format!("Retry Selected Returns ({count})"))).clicked() {
                        let rows=review.rows.iter().filter(|row|row.status.retryable()&&self.selected.contains(&row.id)).cloned().collect();
                        request=Some(Request::Retry(Review{work:review.work.clone(),rows,..Default::default()}));
                    }
                }
                if ui.button("Close").clicked(){close=true;}
            });
        });
        if close {
            self.open = false;
        }
        request
    }
}
