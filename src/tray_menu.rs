// Language: en-GB
//! Paint native notification menus without changing command routing, item
//! names, keyboard navigation or Windows' high-contrast behaviour.
use super::native::{EXIT, PAUSE, REPORTS, RESUME, SETTINGS, SHOW, STOP};
use crate::themes::Palette;
use eframe::egui::{Color32, pos2};
use std::{
    cell::{Cell, RefCell},
    ptr,
    rc::Rc,
};
use windows_sys::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::*,
    UI::{
        Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
        Controls::*,
        HiDpi::*,
        WindowsAndMessaging::*,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Colours {
    popup: u32,
    text: u32,
    disabled: u32,
    divider: u32,
    selection: u32,
    selected_text: u32,
    icon: u32,
}

fn rgb(c: Color32) -> u32 {
    u32::from_le_bytes([c.r(), c.g(), c.b(), 0])
}

impl From<Palette> for Colours {
    fn from(p: Palette) -> Self {
        let blend = |c: Color32, weight: u16| {
            let a = c.to_array();
            let b = p.popup.to_array();
            let channel =
                |i: usize| ((a[i] as u16 * weight + b[i] as u16 * (100 - weight)) / 100) as u8;
            Color32::from_rgb(channel(0), channel(1), channel(2))
        };
        let dim = blend(p.muted, 84);
        Self {
            popup: rgb(p.popup),
            text: rgb(p.text),
            disabled: rgb(if crate::themes::contrast(dim, p.popup) >= 3.0 {
                dim
            } else {
                p.muted
            }),
            divider: rgb(blend(p.border, 23)),
            selection: rgb(p.selection),
            selected_text: rgb(p.selection_text),
            icon: rgb(if crate::themes::contrast(p.accent, p.popup) >= 3.0 {
                p.accent
            } else {
                p.text
            }),
        }
    }
}
impl Default for Colours {
    fn default() -> Self {
        crate::themes::palette("neon-purple").into()
    }
}

// Round-ended strokes on a 20-unit grid. Map by command so changing a caption
// or moving an action never changes its icon.
fn icon_mask(command: usize, side: i32) -> Vec<u8> {
    #[rustfmt::skip]
    let paths: &[&[(u8, u8)]] = match command {
        SHOW => &[
            &[(4, 3), (16, 3), (18, 5), (18, 15), (16, 17), (4, 17), (2, 15), (2, 5), (4, 3)],
            &[(2, 7), (18, 7)],
            &[(7, 7), (7, 17)],
        ],
        SETTINGS => &[
            &[(3, 6), (6, 6)],
            &[(10, 6), (17, 6)],
            &[(6, 5), (7, 4), (9, 4), (10, 5), (10, 7), (9, 8), (7, 8), (6, 7), (6, 5)],
            &[(3, 14), (10, 14)],
            &[(14, 14), (17, 14)],
            &[(10, 13), (11, 12), (13, 12), (14, 13), (14, 15), (13, 16), (11, 16), (10, 15), (10, 13)],
        ],
        PAUSE => &[&[(7, 4), (7, 16)], &[(13, 4), (13, 16)]],
        RESUME => &[&[(5, 3), (16, 10), (5, 17), (5, 3)]],
        STOP => &[&[(5, 4), (15, 4), (16, 5), (16, 15), (15, 16), (5, 16), (4, 15), (4, 5), (5, 4)]],
        REPORTS => &[
            &[(4, 3), (5, 2), (12, 2), (16, 6), (16, 17), (15, 18), (5, 18), (4, 17), (4, 3)],
            &[(11, 2), (11, 7), (16, 7)],
            &[(7, 10), (13, 10)],
            &[(7, 14), (12, 14)],
        ],
        EXIT => &[&[(5, 5), (15, 15)], &[(15, 5), (5, 15)]],
        _ => return Vec::new(),
    };
    let scale = side as f32 / 20.;
    let radius = scale * if command == PAUSE { 1.2 } else { 0.82 };
    let point = |(x, y): (u8, u8)| pos2(x as f32 * scale, y as f32 * scale);
    let mut mask = vec![0u8; (side * side) as usize];
    for segment in paths.iter().flat_map(|p| p.windows(2)) {
        let a = point(segment[0]);
        let line = point(segment[1]) - a;
        let len_sq = line.length_sq();
        for (i, alpha) in mask.iter_mut().enumerate() {
            let pixel = pos2(
                (i as i32 % side) as f32 + 0.5,
                (i as i32 / side) as f32 + 0.5,
            );
            let t = ((pixel - a).dot(line) / len_sq).clamp(0., 1.);
            let distance = pixel.distance(a + line * t);
            // One physical pixel of antialiasing at any display scale.
            *alpha = (*alpha).max(((radius + 0.5 - distance) * 255.).round() as u8);
        }
    }
    mask
}

fn bitmap_info(width: i32, height: i32) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    }
}

// Windows colours are COLORREF (R,G,B,0), but a 32-bit DIB is B,G,R,0.
fn tint(mask: &[u8], ink: u32, background: u32) -> Vec<[u8; 4]> {
    let ink = ink.to_le_bytes();
    let bg = background.to_le_bytes();
    mask.iter()
        .map(|&coverage| {
            let a = u32::from(coverage);
            let channel = |i: usize| {
                ((u32::from(ink[i]) * a + u32::from(bg[i]) * (255 - a) + 127) / 255) as u8
            };
            [channel(2), channel(1), channel(0), 0]
        })
        .collect()
}

struct Row {
    padding_top: i32,
    padding_bottom: i32,
    icon: Vec<u8>,
    label: Vec<u16>,
    width: u32,
    height: u32,
}

pub(super) struct Paint {
    colours: Colours,
    font: HFONT,
    background: HBRUSH,
    inset: i32,
    corner_diameter: i32,
    icon_size: i32,
    text_inset: i32,
    rows: Vec<Row>,
    rounded: Cell<bool>,
}
impl Drop for Paint {
    fn drop(&mut self) {
        // The menu is destroyed before its brush and all DCs restore their font.
        unsafe {
            if !self.background.is_null() {
                DeleteObject(self.background);
            }
            if !self.font.is_null() {
                DeleteObject(self.font);
            }
        }
    }
}

/// Use the same monitor for layout and drawing, including native fallback menus.
pub(super) struct Placement {
    pub x: i32,
    pub y: i32,
    pub flags: u32,
    pub dpi: u32,
    max_height: u32,
}

impl Placement {
    pub(super) fn at(x: i32, y: i32) -> Self {
        let mut point = POINT { x, y };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let (mut dpi, mut vertical) = (0, 0);
        // SAFETY: The monitor and window are borrowed. Win32 writes only to
        // the sized local structures and buffers passed to each call.
        unsafe {
            let monitor = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
            if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut vertical) != 0 {
                dpi = GetDpiForSystem();
            }
            if GetMonitorInfoW(monitor, &mut info) == 0 {
                return Self {
                    x,
                    y,
                    dpi,
                    flags: 0,
                    max_height: 0,
                };
            }
            // Tray icons in Explorer's overflow panel report a point above
            // the bar. Keep the position along the bar, not the panel's height.
            if let Some(bar) = taskbar_rect(monitor) {
                anchor_to_taskbar(&mut point, &mut info.rcWork, bar);
            }
        }
        Self::within(point, info.rcWork, dpi)
    }

    fn within(point: POINT, work: RECT, dpi: u32) -> Self {
        // The tray callback and the work area are both in screen pixels.
        const GAP: i32 = 7;
        let axis = |value: i32, lo: i32, hi: i32| {
            let inset = GAP.min((hi - lo).max(0) / 2);
            value.clamp(lo + inset, (hi - inset).max(lo + inset))
        };
        let x = axis(point.x, work.left, work.right);
        let y = axis(point.y, work.top, work.bottom);
        let mut flags = 0;
        if x - work.left > work.right - x {
            flags |= TPM_RIGHTALIGN;
        }
        let above = y - work.top;
        let below = work.bottom - y;
        if above > below {
            flags |= TPM_BOTTOMALIGN;
        }
        let max_height = (above.max(below) - GAP).max(1) as u32;
        Self {
            x,
            y,
            dpi,
            flags,
            max_height,
        }
    }

    pub(super) fn origin(&self, themed: bool) -> (i32, i32) {
        // TrackPopupMenu aligns the full window. Align the visible edge of
        // the clipped popup instead. Native high-contrast menus keep their frame.
        let shift = |flag| {
            if !themed {
                0
            } else if self.flags & flag != 0 {
                FRAME_TRIM
            } else {
                -FRAME_TRIM
            }
        };
        (
            self.x + shift(TPM_RIGHTALIGN),
            self.y + shift(TPM_BOTTOMALIGN),
        )
    }

    pub(super) fn limit_height(&self, menu: isize) {
        if self.max_height != 0 {
            let info = MENUINFO {
                cbSize: size_of::<MENUINFO>() as u32,
                fMask: MIM_MAXHEIGHT,
                cyMax: self.max_height,
                ..Default::default()
            };
            // SAFETY: The caller owns this live popup until tracking ends.
            unsafe {
                SetMenuInfo(menu as HMENU, &info);
            }
        }
    }
}

fn taskbar_rect(monitor: HMONITOR) -> Option<RECT> {
    use windows_sys::core::w;
    for class in [w!("Shell_TrayWnd"), w!("Shell_SecondaryTrayWnd")] {
        let mut window = ptr::null_mut();
        // SAFETY: Both class names are static, null-terminated strings. All
        // window handles are borrowed and the output rectangle is local.
        unsafe {
            loop {
                window = FindWindowExW(ptr::null_mut(), window, class, ptr::null());
                if window.is_null() {
                    break;
                }
                let mut bar = RECT::default();
                if MonitorFromWindow(window, MONITOR_DEFAULTTONULL) == monitor
                    && GetWindowRect(window, &mut bar) != 0
                    && bar.right > bar.left
                    && bar.bottom > bar.top
                {
                    return Some(bar);
                }
            }
        }
    }
    None
}

// A raised auto-hide bar can overlap the work area. Reserve it once, then
// let Placement::within apply the same physical gap for all four edges.
fn anchor_to_taskbar(point: &mut POINT, work: &mut RECT, bar: RECT) {
    if bar.right - bar.left > bar.bottom - bar.top {
        if bar.top <= work.top && bar.bottom < work.bottom {
            work.top = work.top.max(bar.bottom);
            point.y = work.top;
        } else if bar.bottom >= work.bottom && bar.top > work.top {
            work.bottom = work.bottom.min(bar.top);
            point.y = work.bottom;
        }
    } else if bar.left <= work.left && bar.right < work.right {
        work.left = work.left.max(bar.right);
        point.x = work.left;
    } else if bar.right >= work.right && bar.left > work.left {
        work.right = work.right.min(bar.left);
        point.x = work.right;
    }
}

impl Paint {
    pub(super) fn new(
        colours: Colours,
        dpi: u32,
        entries: [(usize, &str); 10],
    ) -> Option<Rc<Self>> {
        let mut contrast = HIGHCONTRASTW {
            cbSize: size_of::<HIGHCONTRASTW>() as u32,
            ..Default::default()
        };
        unsafe {
            if SystemParametersInfoW(
                SPI_GETHIGHCONTRAST,
                contrast.cbSize,
                ptr::from_mut(&mut contrast).cast(),
                0,
            ) == 0
                || contrast.dwFlags & HCF_HIGHCONTRASTON != 0
            {
                return None;
            }
        }
        Self::for_dpi(colours, dpi, entries).map(Rc::new)
    }

    pub(super) fn for_dpi(
        colours: Colours,
        dpi: u32,
        entries: [(usize, &str); 10],
    ) -> Option<Self> {
        let dpi = dpi.clamp(96, 768);
        let px = |n: i32| (n * dpi as i32 + 48) / 96;
        let mut metrics = NONCLIENTMETRICSW {
            cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
            ..Default::default()
        };
        unsafe {
            if SystemParametersInfoForDpi(
                SPI_GETNONCLIENTMETRICS,
                metrics.cbSize,
                ptr::from_mut(&mut metrics).cast(),
                0,
                dpi,
            ) == 0
            {
                return None;
            }
            // Keep Windows' chosen family and honour larger accessibility fonts.
            if metrics.lfMenuFont.lfHeight < 0 {
                metrics.lfMenuFont.lfHeight = metrics.lfMenuFont.lfHeight.min(-px(14));
            }
            let mut paint = Self {
                colours,
                font: CreateFontIndirectW(&metrics.lfMenuFont),
                background: CreateSolidBrush(colours.popup),
                inset: px(13),
                corner_diameter: px(22),
                icon_size: px(18),
                text_inset: px(43),
                rows: Vec::with_capacity(entries.len()),
                rounded: Cell::new(false),
            };
            if paint.font.is_null() || paint.background.is_null() {
                return None;
            }
            let dc = CreateCompatibleDC(ptr::null_mut());
            if dc.is_null() {
                return None;
            }
            let old = SelectObject(dc, paint.font);
            let mut ok = !old.is_null();
            for (index, (id, caption)) in entries.iter().copied().enumerate() {
                let label: Vec<_> = caption.replace("&&", "&").encode_utf16().collect();
                let mut size = RECT::default();
                let (width, height) = if id == 0 {
                    (0, px(9))
                } else {
                    ok &= DrawTextW(
                        dc,
                        label.as_ptr(),
                        label.len() as i32,
                        &mut size,
                        DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
                    ) != 0;
                    (
                        (size.right + paint.text_inset + paint.inset).max(px(254)),
                        px(34).max(size.bottom + px(12)),
                    )
                };
                let padding_top = if index == 0 { px(4) } else { 0 };
                let padding_bottom = if index + 1 == entries.len() { px(4) } else { 0 };
                paint.rows.push(Row {
                    padding_top,
                    padding_bottom,
                    icon: icon_mask(id, paint.icon_size),
                    label,
                    width: width as u32,
                    height: (height + padding_top + padding_bottom) as u32,
                });
            }
            SelectObject(dc, old);
            DeleteDC(dc);
            ok.then_some(paint)
        }
    }

    pub(super) fn attach(&self, handle: isize) -> bool {
        let menu = handle as HMENU;
        let info = MENUINFO {
            cbSize: size_of::<MENUINFO>() as u32,
            fMask: MIM_BACKGROUND | MIM_STYLE,
            dwStyle: MNS_NOCHECK,
            hbrBack: self.background,
            ..Default::default()
        };
        if unsafe { SetMenuInfo(menu, &info) } == 0 {
            return false;
        }
        self.rows.iter().enumerate().all(|(index, row)| {
            // Retain the strings and command IDs from AppendMenuW. Use only
            // bounded indices in itemData, never application pointers.
            let item = MENUITEMINFOW {
                cbSize: size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_FTYPE | MIIM_DATA,
                fType: MFT_OWNERDRAW
                    | if row.label.is_empty() {
                        MFT_SEPARATOR
                    } else {
                        0
                    },
                dwItemData: index + 1,
                ..Default::default()
            };
            unsafe { SetMenuItemInfoW(menu, index as u32, 1, &item) != 0 }
        })
    }

    fn round_popup(&self, window: HWND) {
        if window.is_null() || self.rounded.get() {
            return;
        }
        let mut rect = RECT::default();
        let mut name = [0u16; 16];
        // SAFETY: Only shape the native popup on this tray thread. The drawing
        // DC can also be a memory DC, in which case WM_ENTERIDLE supplies the HWND.
        unsafe {
            if !super::native::on_tray_thread(window as isize)
                || GetClassNameW(window, name.as_mut_ptr(), name.len() as i32) != 6
                || !name[..6].iter().copied().eq("#32768".encode_utf16())
                || GetWindowRect(window, &mut rect) == 0
            {
                return;
            }
            let width = rect.right - rect.left;
            let height = rect.bottom - rect.top;
            if width <= 0 || height <= 0 {
                return;
            }
            let region = popup_region(width, height, self.corner_diameter);
            if !region.is_null() {
                // SetWindowRgn may synchronously dispatch another paint. On
                // success Windows owns the region for the popup's lifetime.
                self.rounded.set(true);
                if SetWindowRgn(window, region, 1) == 0 {
                    self.rounded.set(false);
                    DeleteObject(region);
                }
            }
        }
    }

    fn draw(&self, row: &Row, item: &DRAWITEMSTRUCT) -> bool {
        let dc = item.hDC;
        let rect = item.rcItem;
        let c = self.colours;
        let disabled = item.itemState & (ODS_DISABLED | ODS_GRAYED) != 0;
        let selected = !disabled && item.itemState & (ODS_SELECTED | ODS_HOTLIGHT) != 0;
        let saved = unsafe { SaveDC(dc) };
        if saved == 0 {
            return false;
        }
        let fill = |area: RECT, colour| unsafe {
            SetDCBrushColor(dc, colour);
            FillRect(dc, &area, GetStockObject(DC_BRUSH));
        };
        fill(rect, c.popup);
        let rect = RECT {
            top: rect.top + row.padding_top,
            bottom: rect.bottom - row.padding_bottom,
            ..rect
        };
        let unit = (self.inset / 6).max(1);
        if row.label.is_empty() {
            let y = (rect.top + rect.bottom) / 2;
            fill(
                RECT {
                    left: rect.left + self.inset,
                    right: rect.right - self.inset,
                    top: y,
                    bottom: y + 1,
                },
                c.divider,
            );
        } else {
            if selected {
                // The stock brush and pen are restored with the saved DC below.
                unsafe {
                    SelectObject(dc, GetStockObject(DC_BRUSH));
                    SelectObject(dc, GetStockObject(NULL_PEN));
                    SetDCBrushColor(dc, c.selection);
                    RoundRect(
                        dc,
                        rect.left + 3 * unit,
                        rect.top + unit,
                        rect.right - 3 * unit,
                        rect.bottom - unit,
                        self.inset,
                        self.inset,
                    );
                }
            }
            let mut text = RECT {
                left: rect.left + self.text_inset,
                right: rect.right - self.inset,
                ..rect
            };
            let foreground = if disabled {
                c.disabled
            } else if selected {
                c.selected_text
            } else {
                c.text
            };
            if !row.icon.is_empty() {
                let side = self.icon_size;
                let ink = if selected || disabled {
                    foreground
                } else {
                    c.icon
                };
                let pixels = tint(&row.icon, ink, if selected { c.selection } else { c.popup });
                // SAFETY: pixels is a top-down, tightly packed side x side BGRA
                // bitmap. GDI consumes it synchronously while the buffer is live.
                unsafe {
                    SetDIBitsToDevice(
                        dc,
                        rect.left + self.inset,
                        (rect.top + rect.bottom - side) / 2,
                        side as u32,
                        side as u32,
                        0,
                        0,
                        0,
                        side as u32,
                        pixels.as_ptr().cast(),
                        &bitmap_info(side, side),
                        DIB_RGB_COLORS,
                    );
                }
            }
            unsafe {
                SelectObject(dc, self.font);
                SetBkMode(dc, TRANSPARENT as i32);
                SetTextColor(dc, foreground);
                DrawTextW(
                    dc,
                    row.label.as_ptr(),
                    row.label.len() as i32,
                    &mut text,
                    DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
                );
            }
        }
        unsafe {
            RestoreDC(dc, saved);
        }
        true
    }
}

// Windows draws a one-pixel outline outside the owner-drawn rows, even
// when MIM_BACKGROUND is set. Crop only that outline in physical pixels.
const FRAME_TRIM: i32 = 1;

fn popup_region(width: i32, height: i32, diameter: i32) -> HRGN {
    // GDI excludes the final row and column of a rounded rectangle.
    unsafe {
        CreateRoundRectRgn(
            FRAME_TRIM,
            FRAME_TRIM,
            width + 1 - FRAME_TRIM,
            height + 1 - FRAME_TRIM,
            diameter,
            diameter,
        )
    }
}

// TrackPopupMenu runs a nested message pump on the icon thread. Keep its
// drawing snapshot independent of updates to the live worker state.
thread_local! {
    static ACTIVE: RefCell<Option<Rc<Paint>>> = const { RefCell::new(None) };
}

pub(super) fn during_popup<T>(paint: Option<Rc<Paint>>, popup: impl FnOnce() -> T) -> T {
    let previous = ACTIVE.replace(paint);
    let result = popup();
    ACTIVE.set(previous);
    result
}

/// The caller forwards only system menu messages from the native window procedure.
pub(super) unsafe fn handle_message(message: u32, kind: usize, data: isize) -> bool {
    if message == WM_ENTERIDLE && kind == MSGF_MENU as usize {
        if let Some(paint) = ACTIVE.with_borrow(Clone::clone) {
            paint.round_popup(data as HWND);
        }
        return false;
    }
    if kind != 0 || data == 0 || !matches!(message, WM_MEASUREITEM | WM_DRAWITEM) {
        return false;
    }
    let Some(paint) = ACTIVE.with_borrow(Clone::clone) else {
        return false;
    };
    let row = |key: usize| paint.rows.get(key.wrapping_sub(1));
    if message == WM_MEASUREITEM {
        let item = unsafe { &mut *(data as *mut MEASUREITEMSTRUCT) };
        if item.CtlType != ODT_MENU {
            return false;
        }
        let Some(size) = row(item.itemData) else {
            return false;
        };
        item.itemWidth = size.width;
        item.itemHeight = size.height;
        true
    } else {
        let item = unsafe { &*(data as *const DRAWITEMSTRUCT) };
        item.CtlType == ODT_MENU
            && row(item.itemData).is_some_and(|r| {
                // SAFETY: Windows supplies the DC for this owner-draw notification.
                paint.round_popup(unsafe { WindowFromDC(item.hDC) });
                paint.draw(r, item)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tray::{
        TrayState,
        native::{entries, menu_action},
    };
    use image::{Rgb, RgbImage};

    // Render the actual owner-draw callback into a memory DC without opening
    // a popup, adding a tray icon, or interacting with any running instance.
    fn render(state: &TrayState, dpi: u32, hover: usize) -> RgbImage {
        let paint = Paint::for_dpi(state.colours, dpi, entries(state)).unwrap();
        let width = paint.rows.iter().map(|row| row.width).max().unwrap();
        let height = paint.rows.iter().map(|row| row.height).sum::<u32>();
        let mut bits = ptr::null_mut();
        // SAFETY: the memory DC owns no user resources. Restore its old bitmap
        // and copy the pixels before releasing the test DIB.
        let image = unsafe {
            let dc = CreateCompatibleDC(ptr::null_mut());
            assert!(!dc.is_null());
            let bitmap = CreateDIBSection(
                dc,
                &bitmap_info(width as i32, height as i32),
                DIB_RGB_COLORS,
                &mut bits,
                ptr::null_mut(),
                0,
            );
            assert!(!bitmap.is_null());
            let prior = SelectObject(dc, bitmap);
            assert!(!prior.is_null());
            let mut top = 0;
            for ((id, _), row) in entries(state).into_iter().zip(&paint.rows) {
                let bottom = top + row.height as i32;
                let mut flags = if id == hover { ODS_SELECTED } else { 0 };
                if menu_action(id, state).is_none() {
                    flags |= ODS_DISABLED;
                }
                let item = DRAWITEMSTRUCT {
                    hDC: dc,
                    itemState: flags,
                    rcItem: RECT {
                        left: 0,
                        top,
                        right: width as i32,
                        bottom,
                    },
                    ..Default::default()
                };
                assert!(paint.draw(row, &item));
                top = bottom;
            }
            GdiFlush();
            let pixels = std::slice::from_raw_parts(
                bits.cast::<[u8; 4]>(),
                width as usize * height as usize,
            );
            let image = RgbImage::from_fn(width, height, |x, y| {
                let [b, g, r, _] = pixels[(y * width + x) as usize];
                Rgb([r, g, b])
            });
            SelectObject(dc, prior);
            DeleteObject(bitmap);
            DeleteDC(dc);
            image
        };
        let mut top = 0;
        let mut seen = std::collections::HashSet::new();
        for ((id, _), row) in entries(state).into_iter().zip(&paint.rows) {
            if id != 0 {
                assert!(seen.insert(&row.icon));
                let disabled = menu_action(id, state).is_none();
                let foreground = if disabled {
                    paint.colours.disabled
                } else if id == hover {
                    paint.colours.selected_text
                } else {
                    paint.colours.icon
                };
                let [r, g, b, _] = foreground.to_le_bytes();
                let y = top
                    + ((row.height as i32 + row.padding_top - row.padding_bottom - paint.icon_size)
                        / 2) as u32;
                let icon = image::imageops::crop_imm(
                    &image,
                    paint.inset as u32,
                    y,
                    paint.icon_size as u32,
                    paint.icon_size as u32,
                );
                assert!(
                    icon.to_image().pixels().any(|p| p.0 == [r, g, b]),
                    "missing icon for {id} at {dpi} DPI"
                );
            }
            top += row.height;
        }
        assert_eq!(seen.len(), 7);
        image
    }

    #[test]
    fn popup_region_removes_the_native_outline_and_rounds_all_corners() {
        for dpi in [96, 120, 144, 192] {
            let paint = Paint::for_dpi(
                TrayState::default().colours,
                dpi,
                entries(&TrayState::default()),
            )
            .unwrap();
            let width = paint.rows.iter().map(|r| r.width).max().unwrap() as i32;
            let height = paint.rows.iter().map(|r| r.height).sum::<u32>() as i32;
            // SAFETY: This test owns the region and never passes it to Windows for adoption.
            unsafe {
                let region = popup_region(width, height, paint.corner_diameter);
                assert!(!region.is_null());
                let mut bounds = RECT::default();
                assert_eq!(GetRgnBox(region, &mut bounds), COMPLEXREGION);
                assert_eq!(
                    (bounds.left, bounds.top, bounds.right, bounds.bottom),
                    (1, 1, width - 1, height - 1)
                );
                for x in [1, width - 2] {
                    for y in [1, height - 2] {
                        assert_eq!(PtInRegion(region, x, y), 0);
                        assert_ne!(PtInRegion(region, width / 2, y), 0);
                        assert_ne!(PtInRegion(region, x, height / 2), 0);
                    }
                }
                assert_ne!(DeleteObject(region), 0);
            }
        }
    }

    #[test]
    fn menu_keeps_seven_screen_pixels_clear_at_every_scale() {
        for left in [-1920, 0, 1920] {
            for dpi in [96, 120, 144, 192] {
                let gap = 7;
                let work = RECT {
                    left,
                    top: -200,
                    right: left + 1920,
                    bottom: 832,
                };
                let menu = Placement::within(
                    POINT {
                        x: left + 1919,
                        y: 857,
                    },
                    work,
                    dpi,
                );
                assert_eq!((menu.x, menu.y), (work.right - gap, work.bottom - gap));
                assert_eq!(menu.flags, TPM_RIGHTALIGN | TPM_BOTTOMALIGN);
                assert_eq!(menu.origin(false), (menu.x, menu.y));
                let (x, y) = menu.origin(true);
                assert_eq!(work.right - (x - FRAME_TRIM), 7);
                assert_eq!(work.bottom - (y - FRAME_TRIM), 7);
                assert_eq!(menu.y - menu.max_height as i32, work.top + gap);
            }
        }
    }

    #[test]
    fn overflow_panel_height_never_adds_to_the_taskbar_gap() {
        for left in [-2560, 0, 2560] {
            for dpi in [96, 120, 144, 192, 288] {
                let bar = RECT {
                    left,
                    top: 1392,
                    right: left + 2560,
                    bottom: 1440,
                };
                for offset in [18, -48, -134, -250, -800] {
                    let mut point = POINT {
                        x: left + 2370,
                        y: bar.top + offset,
                    };
                    let mut work = RECT {
                        left,
                        top: 0,
                        right: bar.right,
                        bottom: bar.top,
                    };
                    anchor_to_taskbar(&mut point, &mut work, bar);
                    let menu = Placement::within(point, work, dpi);
                    assert_eq!(menu.x, left + 2370);
                    assert_eq!(bar.top - menu.y, 7);
                    assert_eq!(menu.flags, TPM_BOTTOMALIGN | TPM_RIGHTALIGN);
                }
            }
        }
    }

    #[test]
    fn raised_auto_hide_bars_are_excluded_once_on_all_four_edges() {
        let screen = RECT {
            left: 0,
            top: 0,
            right: 1200,
            bottom: 800,
        };
        for (bar, mut point, expected) in [
            (
                RECT {
                    bottom: 48,
                    ..screen
                },
                POINT { x: 1100, y: 12 },
                (1100, 55, TPM_RIGHTALIGN),
            ),
            (
                RECT { top: 752, ..screen },
                POINT { x: 100, y: 765 },
                (100, 745, TPM_BOTTOMALIGN),
            ),
            (
                RECT {
                    right: 64,
                    ..screen
                },
                POINT { x: 12, y: 600 },
                (71, 600, TPM_BOTTOMALIGN),
            ),
            (
                RECT {
                    left: 1136,
                    ..screen
                },
                POINT { x: 1170, y: 120 },
                (1129, 120, TPM_RIGHTALIGN),
            ),
        ] {
            let mut work = screen;
            anchor_to_taskbar(&mut point, &mut work, bar);
            anchor_to_taskbar(&mut point, &mut work, bar);
            let menu = Placement::within(point, work, 96);
            assert_eq!((menu.x, menu.y, menu.flags), expected);
        }
    }

    #[test]
    fn tray_follows_the_selected_palette_including_custom_themes() {
        let ctx = eframe::egui::Context::default();
        let custom = crate::themes::CustomTheme::from_builtin("custom-test", "Test", "forest-dark");
        for name in ["firefly-inspired", "midnight-blue", &custom.id] {
            crate::themes::apply_saved(&ctx, name, std::slice::from_ref(&custom));
            let palette = crate::themes::current(&ctx);
            let colours = Colours::from(palette);
            assert_eq!(colours.popup, rgb(palette.popup));
            assert_eq!(colours.icon, rgb(palette.accent));
            assert_eq!(colours.selection, rgb(palette.selection));
            assert_eq!(colours.selected_text, rgb(palette.selection_text));
        }
        let mut low_contrast = crate::themes::current(&ctx);
        low_contrast.accent = low_contrast.popup;
        assert_eq!(Colours::from(low_contrast).icon, rgb(low_contrast.text));
    }

    #[test]
    fn icons_follow_command_availability_and_theme_at_multiple_scales() {
        for (theme, _) in crate::themes::CHOICES {
            let colours = crate::themes::palette(theme).into();
            for dpi in [96, 120, 144, 192] {
                let idle = TrayState {
                    colours,
                    ..Default::default()
                };
                let active = TrayState {
                    colours,
                    busy: true,
                    can_pause: true,
                    ..Default::default()
                };
                let left = render(&idle, dpi, PAUSE);
                let right = render(&active, dpi, SHOW);
                let paused = TrayState {
                    paused: true,
                    ..active
                };
                render(&paused, dpi, RESUME);
                if let Some(dir) = std::env::var_os("ENCBY_TRAY_PREVIEW_DIR") {
                    let gap = dpi / 8;
                    let mut preview =
                        RgbImage::new(left.width() + right.width() + gap, left.height());
                    image::imageops::replace(&mut preview, &left, 0, 0);
                    image::imageops::replace(&mut preview, &right, (left.width() + gap).into(), 0);
                    preview
                        .save(std::path::Path::new(&dir).join(format!("{theme}-{dpi}.png")))
                        .unwrap();
                }
            }
        }
    }
}
