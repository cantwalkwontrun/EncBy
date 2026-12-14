// Language: en-GB
//! Queue dock sizing. Preferred extents are independent of viewport constraints
//! and only the panel's own resize handle establishes a manual size choice.
use eframe::egui::{self, Id, Rect};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    Bottom,
    Right,
}
impl Axis {
    fn index(self) -> usize {
        match self {
            Self::Bottom => 0,
            Self::Right => 1,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Request {
    pub axis: Axis,
    /// Saved preference, used on first layout or after an explicit reset.
    pub preferred: f32,
    /// Complete available height or width after outer panels are allocated.
    pub available: f32,
    /// Normal viewport cap, for example 68% of the available height.
    pub viewport_limit: f32,
    /// Empty-panel lower bound.
    pub minimum: f32,
    pub rows: usize,
    /// Height of controls, table header, padding and horizontal scrollbar, plus
    /// six rows for Bottom. For Right, a useful compact-table width.
    pub populated_goal: f32,
    /// Height of the same chrome plus two rows for Bottom, or minimum useful
    /// table width for Right. Used only when the selected table is populated.
    pub populated_minimum: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Plan {
    pub axis: Axis,
    pub extent: f32,
    pub minimum: f32,
    pub maximum: f32,
    /// Persist this preferred extent, never the window-clamped panel rectangle.
    pub preferred: f32,
    pub manual: bool,
    pub auto_grew: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct AxisState {
    preferred: Option<f32>,
    manual: bool,
    previous_rows: usize,
}

#[derive(Default)]
pub struct Runtime {
    axes: [AxisState; 2],
}

/// New rows reveal the current list once. Progress updates and page changes do
/// not repeatedly override Hide. Unvisited scopes retain their own baseline.
#[derive(Default)]
pub struct Visibility {
    previous_rows: [usize; 4],
}
impl Visibility {
    pub fn seed(&mut self, rows: [usize; 4]) {
        self.previous_rows = rows;
    }
    pub fn new_results(&mut self, scope: usize) {
        self.previous_rows[scope] = 0;
        self.previous_rows[0] = 0;
    }
    pub fn observe(&mut self, scope: usize, rows: usize, collapsed: bool, queue_tab: bool) -> bool {
        let previous = self.previous_rows[scope];
        self.previous_rows[scope] = rows;
        if rows > previous {
            false
        } else if rows == 0 && previous > 0 && queue_tab {
            true
        } else {
            collapsed
        }
    }
}

fn finite_positive(value: f32, fallback: f32) -> f32 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        fallback
    }
}
fn range(axis: Axis) -> (f32, f32, f32) {
    match axis {
        Axis::Bottom => (140.0, 1600.0, 300.0),
        Axis::Right => (280.0, 2400.0, 520.0),
    }
}

impl Runtime {
    /// Also use after Reset Dock Layout. Optional persisted manual flags can be
    /// restored here; old preferences should default these flags to false.
    pub fn restore(&mut self, axis: Axis, preferred: f32, manual: bool) {
        let (minimum, maximum, default) = range(axis);
        self.axes[axis.index()] = AxisState {
            preferred: Some(finite_positive(preferred, default).clamp(minimum, maximum)),
            manual,
            previous_rows: 0,
        };
    }
    pub fn manual(&self, axis: Axis) -> bool {
        self.axes[axis.index()].manual
    }

    pub fn plan(&mut self, request: Request) -> Plan {
        let (absolute_minimum, absolute_maximum, default) = range(request.axis);
        let state = &mut self.axes[request.axis.index()];
        let mut preferred = state.preferred.unwrap_or_else(|| {
            finite_positive(request.preferred, default).clamp(absolute_minimum, absolute_maximum)
        });
        let mut auto_grew = false;
        // Empty to populated, additional discovered rows and first populated
        // layout can grow an automatic dock. Decreasing rows never shrinks it.
        // The caller's bounded useful-row goal prevents growth for every new
        // item once several rows already fit.
        if !state.manual && request.rows > state.previous_rows {
            let goal = finite_positive(request.populated_goal, preferred)
                .clamp(absolute_minimum, absolute_maximum);
            if goal > preferred {
                preferred = goal;
                auto_grew = true;
            }
        }
        state.preferred = Some(preferred);
        state.previous_rows = request.rows;
        let available = finite_positive(request.available, 1.0).min(100_000.0);
        let base_minimum = finite_positive(request.minimum, absolute_minimum).min(absolute_maximum);
        let content_minimum = if request.rows > 0 {
            finite_positive(request.populated_minimum, base_minimum).max(base_minimum)
        } else {
            base_minimum
        };
        let minimum = content_minimum.min(available);
        // If normal proportional limits would hide the first two rows, permit
        // that minimum while physical space exists. Nothing can exceed the
        // actual available extent, including at high zoom or a small window.
        let maximum = finite_positive(request.viewport_limit, available)
            .max(minimum)
            .min(available);
        let extent = preferred.clamp(minimum, maximum);
        Plan {
            axis: request.axis,
            extent,
            minimum,
            maximum,
            preferred,
            manual: state.manual,
            auto_grew,
        }
    }

    /// Call immediately after the panel's show(). Only the exact egui panel
    /// handle is examined, so table-column resizing and unrelated pointer input
    /// never mark a dock as manually sized. Egui 0.33 uses this handle ID in
    /// both SidePanel and TopBottomPanel; keep this version coupling local.
    pub fn observe_resize(
        &mut self,
        ctx: &egui::Context,
        panel: Id,
        axis: Axis,
        actual_extent: f32,
    ) -> bool {
        let resized = ctx
            .read_response(panel.with("__resize"))
            .is_some_and(|response| response.dragged() || response.drag_stopped());
        if !resized || !actual_extent.is_finite() || actual_extent <= 0.0 {
            return false;
        }
        let (minimum, maximum, _) = range(axis);
        let state = &mut self.axes[axis.index()];
        state.preferred = Some(actual_extent.clamp(minimum, maximum));
        state.manual = true;
        true
    }
    pub fn preferred(&self, axis: Axis) -> Option<f32> {
        self.axes[axis.index()].preferred
    }
}

/// Both egui panel types prefer their stored PanelState over default_height or
/// default_width. Seed the chosen rectangle before show(), but leave a live
/// handle drag entirely to egui. A changed window only clamps Plan.extent and
/// never changes Plan.preferred.
pub fn apply_panel(ctx: &egui::Context, panel: Id, plan: Plan) {
    if ctx
        .read_response(panel.with("__resize"))
        .is_some_and(|response| response.dragged())
    {
        return;
    }
    let available = ctx.available_rect();
    let rect = match plan.axis {
        Axis::Bottom => Rect::from_min_max(
            egui::pos2(available.left(), available.bottom() - plan.extent),
            available.max,
        ),
        Axis::Right => Rect::from_min_max(
            egui::pos2(available.right() - plan.extent, available.top()),
            available.max,
        ),
    };
    ctx.data_mut(|data| data.insert_persisted(panel, egui::containers::panel::PanelState { rect }));
}

/// Call first inside the panel content closure. Empty content otherwise shrinks
/// the frame to its minimum and writes that small rectangle back to PanelState.
pub fn fill_panel(ui: &mut egui::Ui, axis: Axis) {
    let available = ui.available_size();
    match axis {
        Axis::Bottom if available.y.is_finite() => ui.set_min_height(available.y.max(0.0)),
        Axis::Right if available.x.is_finite() => ui.set_min_width(available.x.max(0.0)),
        _ => {}
    }
}

/// Extents for a useful six-row automatic bottom dock and a two-row minimum.
/// Chrome includes toolbar wrapping, the table header, margins and scrollbar.
pub fn bottom_content(rows: usize, chrome: f32, row_height: f32) -> (f32, f32) {
    let chrome = if chrome.is_finite() {
        chrome.max(0.0)
    } else {
        0.0
    };
    let row = finite_positive(row_height, 28.0);
    (
        chrome + rows.min(6) as f32 * row,
        chrome + rows.min(2) as f32 * row,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn empty_startup_and_explicit_show_are_preserved_until_rows_arrive() {
        let mut visibility = Visibility::default();
        assert!(visibility.observe(1, 0, true, true));
        assert!(!visibility.observe(1, 0, false, true));
        assert!(!visibility.observe(1, 42, true, true));
    }
    #[test]
    fn hiding_a_loaded_queue_is_respected_until_additional_rows_or_new_results() {
        let mut visibility = Visibility::default();
        assert!(!visibility.observe(1, 42, true, true));
        assert!(visibility.observe(1, 42, true, true));
        assert!(!visibility.observe(1, 43, true, true));
        visibility.new_results(1);
        assert!(!visibility.observe(1, 12, true, true));
    }
    #[test]
    fn background_scopes_are_not_consumed_and_clearing_keeps_activity_accessible() {
        let mut visibility = Visibility::default();
        assert!(visibility.observe(1, 0, true, true));
        assert!(!visibility.observe(2, 12, true, true));
        assert!(visibility.observe(2, 0, false, true));
        assert!(!visibility.observe(3, 3, true, true));
        assert!(!visibility.observe(3, 0, false, false));
        visibility.seed([20, 10, 5, 5]);
        assert!(visibility.observe(2, 5, true, true));
    }
    fn request(rows: usize) -> Request {
        let (goal, minimum) = bottom_content(rows, 130.0, 30.0);
        Request {
            axis: Axis::Bottom,
            preferred: 140.0,
            available: 800.0,
            viewport_limit: 544.0,
            minimum: 140.0,
            rows,
            populated_goal: goal,
            populated_minimum: minimum,
        }
    }
    #[test]
    fn loading_rows_grows_once_to_a_useful_goal_and_never_shrinks_on_removal() {
        let mut runtime = Runtime::default();
        assert_eq!(runtime.plan(request(0)).extent, 140.0);
        let populated = runtime.plan(request(80));
        assert_eq!(populated.extent, 310.0);
        assert!(populated.auto_grew);
        assert!(!runtime.plan(request(81)).auto_grew);
        assert_eq!(runtime.plan(request(1)).extent, 310.0);
        assert_eq!(runtime.plan(request(0)).preferred, 310.0);
    }
    #[test]
    fn genuine_manual_sizes_remain_preferred_when_more_rows_arrive() {
        let mut runtime = Runtime::default();
        runtime.restore(Axis::Bottom, 260.0, true);
        let plan = runtime.plan(request(200));
        assert_eq!(plan.extent, 260.0);
        assert!(plan.manual);
        assert!(!plan.auto_grew);
        runtime.restore(Axis::Bottom, 140.0, false);
        assert_eq!(runtime.plan(request(200)).preferred, 310.0);
    }
    #[test]
    fn window_constraints_never_overwrite_preferred_sizes_or_other_axis() {
        let mut runtime = Runtime::default();
        runtime.restore(Axis::Bottom, 470.0, true);
        runtime.restore(Axis::Right, 830.0, true);
        let mut small = request(80);
        small.available = 220.0;
        small.viewport_limit = 150.0;
        let plan = runtime.plan(small);
        assert_eq!(plan.extent, 190.0);
        assert_eq!(plan.preferred, 470.0);
        assert_eq!(runtime.plan(request(80)).extent, 470.0);
        assert_eq!(runtime.preferred(Axis::Right), Some(830.0));
    }
    #[test]
    fn proportional_limits_yield_to_two_rows_when_physically_possible() {
        let mut runtime = Runtime::default();
        let mut r = request(80);
        r.available = 210.0;
        r.viewport_limit = 130.0;
        let p = runtime.plan(r);
        assert_eq!(p.minimum, 190.0);
        assert_eq!(p.maximum, 190.0);
        assert_eq!(p.extent, 190.0);
        r.available = 120.0;
        let p = runtime.plan(r);
        assert_eq!(p.extent, 120.0);
        assert_eq!(p.preferred, 310.0);
    }
    #[test]
    fn nonfinite_inputs_and_large_libraries_stay_bounded() {
        let mut runtime = Runtime::default();
        let mut r = request(usize::MAX);
        r.preferred = f32::NAN;
        r.available = f32::INFINITY;
        r.viewport_limit = f32::NAN;
        r.populated_goal = f32::INFINITY;
        let p = runtime.plan(r);
        assert!(p.extent.is_finite());
        assert!(p.extent > 0.0);
        assert!(p.preferred.is_finite());
        assert_eq!(bottom_content(usize::MAX, 130.0, 30.0), (310.0, 190.0));
    }
    #[test]
    fn applying_panel_state_overrides_the_stale_default_and_empty_content_holds_size() {
        let ctx = egui::Context::default();
        let panel = Id::new("generated-dock-sizing-test");
        let mut runtime = Runtime::default();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 800.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input.clone(), |ctx| {
            egui::TopBottomPanel::bottom(panel)
                .default_height(140.0)
                .show(ctx, |ui| {
                    fill_panel(ui, Axis::Bottom);
                    ui.label("Generated fixture");
                });
        });
        let _ = ctx.run(input, |ctx| {
            let plan = runtime.plan(request(80));
            apply_panel(ctx, panel, plan);
            egui::TopBottomPanel::bottom(panel)
                .default_height(140.0)
                .height_range(plan.minimum..=plan.maximum)
                .show(ctx, |ui| {
                    fill_panel(ui, Axis::Bottom);
                    ui.label("Generated fixture");
                });
        });
        assert!(
            (egui::containers::panel::PanelState::load(&ctx, panel)
                .unwrap()
                .size()
                .y
                - 310.0)
                .abs()
                < 1.0
        );
        assert!(!runtime.observe_resize(&ctx, panel, Axis::Bottom, 150.0));
        assert!(!runtime.manual(Axis::Bottom));
    }
    #[test]
    fn only_the_exact_resize_handle_records_a_persistable_manual_choice() {
        let ctx = egui::Context::default();
        let panel = Id::new("generated-manual-dock-test");
        let mut runtime = Runtime::default();
        runtime.restore(Axis::Bottom, 310.0, false);
        let handle = Rect::from_min_size(egui::pos2(100.0, 100.0), egui::vec2(30.0, 30.0));
        let mut observed = false;
        // Egui hit-tests the preceding pass. Register the real handle before
        // sending input, as a visible application does before the first drag.
        let warmup = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 800.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(warmup, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.interact(handle, panel.with("__resize"), egui::Sense::drag());
                assert!(!runtime.observe_resize(ctx, panel, Axis::Bottom, 999.0));
            });
        });
        for (position, pressed) in [
            (egui::pos2(110.0, 110.0), Some(true)),
            (egui::pos2(110.0, 170.0), None),
            (egui::pos2(110.0, 170.0), Some(false)),
        ] {
            let mut input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 800.0),
                )),
                ..Default::default()
            };
            input.events.push(egui::Event::PointerMoved(position));
            if let Some(pressed) = pressed {
                input.events.push(egui::Event::PointerButton {
                    pos: position,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.interact(handle, panel.with("__resize"), egui::Sense::drag());
                    assert!(!runtime.observe_resize(
                        ctx,
                        Id::new("another-panel"),
                        Axis::Bottom,
                        999.0
                    ));
                    observed |= runtime.observe_resize(ctx, panel, Axis::Bottom, 420.0);
                });
            });
        }
        assert!(observed);
        assert!(runtime.manual(Axis::Bottom));
        assert_eq!(runtime.preferred(Axis::Bottom), Some(420.0));
        // The app persists these two values. A fresh runtime must retain them
        // instead of treating a subsequent population event as permission to grow.
        let mut reopened = Runtime::default();
        reopened.restore(
            Axis::Bottom,
            runtime.preferred(Axis::Bottom).unwrap(),
            runtime.manual(Axis::Bottom),
        );
        assert_eq!(reopened.plan(request(1000)).preferred, 420.0);
    }
    #[test]
    fn collapse_and_expand_reseed_the_expanded_panel_instead_of_using_a_stale_small_rectangle() {
        let ctx = egui::Context::default();
        let expanded = Id::new("generated-expanded-dock");
        let collapsed = Id::new("generated-collapsed-dock");
        let available = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 800.0));
        ctx.data_mut(|data| {
            data.insert_persisted(
                expanded,
                egui::containers::panel::PanelState {
                    rect: Rect::from_min_max(egui::pos2(0.0, 660.0), available.max),
                },
            )
        });
        let mut runtime = Runtime::default();
        runtime.restore(Axis::Bottom, 420.0, true);
        let input = egui::RawInput {
            screen_rect: Some(available),
            ..Default::default()
        };
        let _ = ctx.run(input.clone(), |ctx| {
            egui::TopBottomPanel::bottom(collapsed)
                .exact_height(38.0)
                .show(ctx, |ui| {
                    ui.label("Generated collapsed fixture");
                });
        });
        let _ = ctx.run(input, |ctx| {
            let plan = runtime.plan(request(80));
            apply_panel(ctx, expanded, plan);
            egui::TopBottomPanel::bottom(expanded)
                .default_height(140.0)
                .height_range(plan.minimum..=plan.maximum)
                .show(ctx, |ui| {
                    fill_panel(ui, Axis::Bottom);
                    ui.label("Generated expanded fixture");
                });
        });
        assert!(
            (egui::containers::panel::PanelState::load(&ctx, expanded)
                .unwrap()
                .size()
                .y
                - 420.0)
                .abs()
                < 1.0
        );
        assert_eq!(runtime.preferred(Axis::Bottom), Some(420.0));
        assert!(runtime.manual(Axis::Bottom));
    }
}
