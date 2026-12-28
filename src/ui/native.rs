//! DPI-aware GDI primitives for the tray thread. No graphics runtime stays resident.
use eframe::egui::Color32;
use windows::{
    Win32::{
        Foundation::{COLORREF, HINSTANCE, RECT},
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::*,
    },
    core::{PCWSTR, w},
};

pub(super) fn rgb(color: Color32) -> COLORREF {
    COLORREF(u32::from_le_bytes([color.r(), color.g(), color.b(), 0]))
}

pub(super) fn scaled(n: i32, dpi: u32) -> i32 {
    (n * dpi as i32 + 48) / 96
}

pub(super) struct Canvas {
    pub dc: HDC,
    pub dpi: u32,
    pub bounds: RECT,
}

impl Canvas {
    pub fn px(&self, n: i32) -> i32 {
        scaled(n, self.dpi)
    }

    pub fn fill(&self, rect: RECT, color: Color32) {
        unsafe {
            let brush = CreateSolidBrush(rgb(color));
            FillRect(self.dc, &rect, brush);
            let _ = DeleteObject(brush.into());
        }
    }

    pub fn surface(&self, rect: RECT, round: i32, bg: Color32, edge: Color32) {
        let dc = self.dc;
        unsafe {
            let saved = SaveDC(dc);
            SelectObject(dc, GetStockObject(DC_BRUSH));
            SelectObject(dc, GetStockObject(DC_PEN));
            SetDCBrushColor(dc, rgb(bg));
            SetDCPenColor(dc, rgb(edge));
            let _ = RoundRect(
                dc,
                rect.left,
                rect.top,
                rect.right,
                rect.bottom,
                self.px(round * 2),
                self.px(round * 2),
            );
            let _ = RestoreDC(dc, saved);
        }
    }

    pub fn mark(&self, left: i32, top: i32, size: i32) {
        unsafe {
            let Ok(module) = GetModuleHandleW(None) else {
                return;
            };
            let side = self.px(size);
            if let Ok(handle) = LoadImageW(
                Some(HINSTANCE(module.0)),
                // MAKEINTRESOURCEW(1) refers to the executable's icon group.
                PCWSTR(std::ptr::without_provenance(1)),
                IMAGE_ICON,
                side,
                side,
                LR_DEFAULTCOLOR,
            ) {
                let icon = HICON(handle.0);
                let _ = DrawIconEx(
                    self.dc,
                    self.bounds.left + self.px(left),
                    self.bounds.top + self.px(top),
                    icon,
                    side,
                    side,
                    0,
                    None,
                    DI_NORMAL,
                );
                let _ = DestroyIcon(icon);
            }
        }
    }

    pub fn label(&self, text: &str, at: (i32, i32), size: i32, weight: i32, color: Color32) {
        self.text(
            text,
            at,
            size,
            weight,
            color,
            DT_SINGLELINE | DT_END_ELLIPSIS,
        );
    }

    pub fn paragraph(&self, text: &str, at: (i32, i32), color: Color32) {
        self.text(
            text,
            at,
            14,
            400,
            color,
            DT_WORDBREAK | DT_END_ELLIPSIS | DT_EDITCONTROL,
        );
    }

    fn text(
        &self,
        text: &str,
        (x, y): (i32, i32),
        size: i32,
        weight: i32,
        color: Color32,
        flags: DRAW_TEXT_FORMAT,
    ) {
        let dc = self.dc;
        let family = if text.starts_with('\u{e000}')
            || text
                .chars()
                .next()
                .is_some_and(|c| ('\u{e700}'..='\u{f8ff}').contains(&c))
        {
            w!("Segoe MDL2 Assets")
        } else {
            w!("Segoe UI")
        };
        unsafe {
            let font = CreateFontW(
                -self.px(size),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                0,
                family,
            );
            let saved = SaveDC(dc);
            SelectObject(dc, font.into());
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(dc, rgb(color));
            let mut rect = RECT {
                left: self.bounds.left + self.px(x),
                top: self.bounds.top + self.px(y),
                right: self.bounds.right - self.px(12),
                bottom: self.bounds.bottom - self.px(6),
            };
            let mut wide: Vec<_> = text.encode_utf16().collect();
            DrawTextW(dc, &mut wide, &mut rect, flags | DT_NOPREFIX);
            let _ = RestoreDC(dc, saved);
            let _ = DeleteObject(font.into());
        }
    }
}
