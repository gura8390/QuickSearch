//! Visual treatment of the native main-window controls.

use std::mem::size_of;
use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows_sys::Win32::{
    Foundation::{COLORREF, HWND, RECT},
    Graphics::{Dwm::*, Gdi::*},
    UI::{Controls::*, WindowsAndMessaging::*},
};

const fn rgb(red: u8, green: u8, blue: u8) -> COLORREF {
    red as u32 | (green as u32) << 8 | (blue as u32) << 16
}

pub(crate) const TOP: COLORREF = rgb(242, 246, 252);
pub(crate) const BOTTOM: COLORREF = rgb(235, 242, 250);
pub(crate) const TEXT: COLORREF = rgb(24, 39, 60);
pub(crate) const WHITE: COLORREF = rgb(255, 255, 255);
pub(crate) const LINE: COLORREF = rgb(203, 216, 232);
pub(crate) const BLUE: COLORREF = rgb(23, 91, 191);

pub(crate) fn high_contrast() -> bool {
    let mut settings = HIGHCONTRASTW {
        cbSize: size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            settings.cbSize,
            (&mut settings as *mut HIGHCONTRASTW).cast(),
            0,
        ) != 0
            && settings.dwFlags.contains(HCF_HIGHCONTRASTON)
    }
}

pub(crate) fn system_motion_enabled() -> bool {
    let mut enabled = 0i32;
    unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            (&mut enabled as *mut i32).cast(),
            0,
        ) != 0
            && enabled != 0
    }
}

pub(crate) fn caption(hwnd: HWND, high_contrast: bool) {
    let (background, foreground) = if high_contrast {
        (u32::MAX, u32::MAX)
    } else {
        (BOTTOM, TEXT)
    };
    for (attribute, color) in [
        (DWMWA_CAPTION_COLOR, background),
        (DWMWA_TEXT_COLOR, foreground),
    ] {
        unsafe { DwmSetWindowAttribute(hwnd, attribute as u32, (&color as *const u32).cast(), 4) };
    }
}

pub(crate) fn brush(dc: HDC, color: COLORREF) -> HBRUSH {
    unsafe {
        SetDCBrushColor(dc, color);
        GetStockObject(DC_BRUSH)
    }
}

pub(crate) fn fill(dc: HDC, rect: RECT, color: COLORREF) {
    unsafe { FillRect(dc, &rect, brush(dc, color)) };
}

fn blend(from: COLORREF, to: COLORREF, progress: f32) -> COLORREF {
    let progress = progress.clamp(0., 1.);
    let channel = |shift: u32| {
        let a = ((from >> shift) & 0xff) as f32;
        let b = ((to >> shift) & 0xff) as f32;
        (a + (b - a) * progress).round() as u8
    };
    rgb(channel(0), channel(8), channel(16))
}

pub(crate) fn draw_show_sweep(dc: HDC, bounds: RECT, progress: f32) {
    let width = bounds.right - bounds.left;
    let trail = width / 3;
    let head = bounds.left + ((width + trail) as f32 * progress) as i32;
    for step in 0..8 {
        let left = (head - trail + step * trail / 8).max(bounds.left);
        let right = (head - trail + (step + 1) * trail / 8).min(bounds.right);
        if left < right {
            fill(
                dc,
                RECT {
                    left,
                    right,
                    ..bounds
                },
                blend(LINE, BLUE, (step + 1) as f32 / 10.),
            );
        }
    }
}

pub(crate) fn draw_focus_accent(dc: HDC, bounds: RECT, strength: f32) {
    if strength > 0. {
        let margin = ((bounds.right - bounds.left) as f32 * (1. - strength) * 0.32) as i32;
        fill(
            dc,
            RECT {
                left: bounds.left + margin,
                right: bounds.right - margin,
                ..bounds
            },
            blend(TOP, BLUE, 0.56 * strength),
        );
    }
}

pub(crate) fn draw_result_accent(dc: HDC, mut bounds: RECT, progress: f32) {
    let remaining = 1. - progress;
    let advance = 1. - remaining * remaining * remaining;
    bounds.right = bounds.left + ((bounds.right - bounds.left) as f32 * advance) as i32;
    let strength = (progress * 6.).min(1.) * (remaining * 2.).min(1.);
    fill(dc, bounds, blend(WHITE, BLUE, 0.77 * strength));
}

#[derive(Clone, Copy)]
pub(crate) enum Button {
    Primary,
    Outline,
    Secondary,
    Link,
    Category(bool),
}

pub(crate) fn button_level(draw: &NMCUSTOMDRAW) -> u8 {
    if draw.uItemState & CDIS_SELECTED != 0 {
        2
    } else if draw.uItemState & CDIS_HOT != 0 {
        1
    } else {
        0
    }
}

pub(crate) fn draw_button(draw: &NMCUSTOMDRAW, style: Button, font: HFONT, dpi: u32, level: f32) {
    use Button::*;

    let dc = draw.hdc;
    let rect = draw.rc;
    let [idle, hot, pressed] = match style {
        Primary => [
            [BLUE, BLUE, WHITE],
            [rgb(21, 80, 174), BLUE, WHITE],
            [rgb(13, 66, 154), BLUE, WHITE],
        ],
        Outline => [
            [rgb(247, 250, 255), BLUE, BLUE],
            [rgb(220, 233, 250), BLUE, BLUE],
            [rgb(207, 225, 249), BLUE, BLUE],
        ],
        Secondary => [
            [rgb(247, 250, 255), LINE, TEXT],
            [rgb(222, 233, 247), rgb(154, 177, 208), TEXT],
            [rgb(209, 224, 243), rgb(125, 166, 222), TEXT],
        ],
        Link => [
            [TOP, TOP, BLUE],
            [rgb(222, 233, 247), rgb(222, 233, 247), BLUE],
            [rgb(209, 224, 243), rgb(209, 224, 243), BLUE],
        ],
        Category(true) => [
            [rgb(225, 238, 255), rgb(125, 166, 222), BLUE],
            [rgb(215, 232, 253), BLUE, BLUE],
            [rgb(204, 224, 250), BLUE, BLUE],
        ],
        Category(false) => [
            [rgb(247, 250, 255), LINE, TEXT],
            [rgb(234, 242, 252), rgb(154, 177, 208), TEXT],
            [rgb(221, 235, 252), rgb(125, 166, 222), BLUE],
        ],
    };
    let [background, border, foreground] = if level <= 1. {
        std::array::from_fn(|i| blend(idle[i], hot[i], level))
    } else {
        std::array::from_fn(|i| blend(hot[i], pressed[i], level - 1.))
    };

    unsafe {
        let saved = SaveDC(dc);
        if saved == 0 {
            return;
        }
        let radius = (7 * dpi / 96).max(1) as i32;
        SelectObject(dc, brush(dc, background));
        SelectObject(dc, GetStockObject(DC_PEN));
        SetDCPenColor(dc, border);
        RoundRect(
            dc,
            rect.left,
            rect.top,
            rect.right,
            rect.bottom,
            radius,
            radius,
        );
        if !font.is_null() {
            SelectObject(dc, font);
        }
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, foreground);
        let mut label = [0u16; 48];
        let len = GetWindowTextW(draw.hdr.hwndFrom, label.as_mut_ptr(), label.len() as i32);
        let mut text_rect = rect;
        DrawTextW(
            dc,
            label.as_mut_ptr(),
            len,
            &mut text_rect,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        if draw.uItemState & CDIS_FOCUS != 0 {
            let mut focus = rect;
            let inset = (3 * dpi / 96).max(2) as i32;
            InflateRect(&mut focus, -inset, -inset);
            DrawFocusRect(dc, &focus);
        }
        RestoreDC(dc, saved);
    }
}
