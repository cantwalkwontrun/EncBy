// Language: en-GB
//! Paint native notification menus without changing command routing, item
//! names, keyboard navigation or Windows' high-contrast behaviour.
use crate::themes::Palette;
use eframe::egui::Color32;
use std::{cell::RefCell, ptr, rc::Rc};
use windows_sys::Win32::{
    Foundation::{POINT, RECT},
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
    accent: u32,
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
        let dim = blend(p.muted, 80);
        Self {
            popup: rgb(p.popup),
            text: rgb(p.text),
            disabled: rgb(if crate::themes::contrast(dim, p.popup) >= 3.0 {
                dim
            } else {
                p.muted
            }),
            divider: rgb(blend(p.border, 65)),
            selection: rgb(p.selection),
            selected_text: rgb(p.selection_text),
            accent: rgb(p.accent),
        }
    }
}
impl Default for Colours {
    fn default() -> Self {
        crate::themes::palette("neon-purple").into()
    }
}

struct Row {
    label: Vec<u16>,
    width: u32,
    height: u32,
}

pub(super) struct Paint {
    colours: Colours,
    font: HFONT,
    background: HBRUSH,
    inset: i32,
    rows: Vec<Row>,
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

impl Paint {
    pub(super) fn new(
        colours: Colours,
        x: i32,
        y: i32,
        entries: [(usize, &str); 10],
    ) -> Option<Rc<Self>> {
        let mut contrast = HIGHCONTRASTW {
            cbSize: size_of::<HIGHCONTRASTW>() as u32,
            ..Default::default()
        };
        let point = POINT { x, y };
        let (mut dpi, mut vertical) = (0, 0);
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
            let monitor = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
            if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut vertical) != 0 {
                dpi = GetDpiForSystem();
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
            let mut paint = Self {
                colours,
                font: CreateFontIndirectW(&metrics.lfMenuFont),
                background: CreateSolidBrush(colours.popup),
                inset: px(14),
                rows: Vec::with_capacity(entries.len()),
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
            for (id, caption) in entries {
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
                        (size.right + 2 * paint.inset).max(px(176)),
                        px(30).max(size.bottom + px(10)),
                    )
                };
                paint.rows.push(Row {
                    label,
                    width: width as u32,
                    height: height as u32,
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
        let unit = (self.inset / 7).max(1);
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
                let area = RECT {
                    left: rect.left + unit * 2,
                    right: rect.right - unit * 2,
                    top: rect.top + 1,
                    bottom: rect.bottom - 1,
                };
                fill(area, c.selection);
                fill(
                    RECT {
                        right: area.left + unit,
                        ..area
                    },
                    c.accent,
                );
            }
            let mut text = RECT {
                left: rect.left + self.inset,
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
pub(super) unsafe fn handle_message(message: u32, data: isize) -> bool {
    if data == 0 || !matches!(message, WM_MEASUREITEM | WM_DRAWITEM) {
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
        item.CtlType == ODT_MENU && row(item.itemData).is_some_and(|r| paint.draw(r, item))
    }
}
