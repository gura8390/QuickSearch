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

// 澄明原生工具风 · 预览版色板（冷瓷灰画布、白色表面、澄明蓝强调色）。
pub(crate) const TOP: COLORREF = rgb(238, 241, 246); // #EEF1F6 bg_canvas
pub(crate) const BOTTOM: COLORREF = rgb(238, 241, 246); // 扁平画布，无渐变
pub(crate) const TEXT: COLORREF = rgb(16, 24, 40); // #101828 text_primary
pub(crate) const WHITE: COLORREF = rgb(255, 255, 255);
pub(crate) const LINE: COLORREF = rgb(203, 213, 225); // #CBD5E1 border_control
pub(crate) const BLUE: COLORREF = rgb(31, 111, 235); // #1F6FEB accent_primary
pub(crate) const TEXT_SECONDARY: COLORREF = rgb(71, 84, 103); // #475467
pub(crate) const TEXT_MUTED: COLORREF = rgb(107, 122, 144); // #6B7A90
pub(crate) const ACCENT_SUBTLE: COLORREF = rgb(232, 241, 254); // #E8F1FE
pub(crate) const INFO_BG: COLORREF = rgb(235, 244, 252); // #EBF4FC
pub(crate) const INFO_BORDER: COLORREF = rgb(185, 215, 243); // #B9D7F3
pub(crate) const INFO_TEXT: COLORREF = rgb(15, 108, 189); // #0F6CBD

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
            [rgb(21, 87, 192), BLUE, WHITE],
            [rgb(15, 70, 153), BLUE, WHITE],
        ],
        Outline => [
            [WHITE, BLUE, BLUE],
            [rgb(232, 241, 254), BLUE, BLUE],
            [rgb(210, 228, 252), BLUE, BLUE],
        ],
        Secondary => [
            [WHITE, LINE, TEXT],
            [rgb(242, 245, 249), rgb(151, 165, 184), TEXT],
            [rgb(225, 231, 240), rgb(151, 165, 184), TEXT],
        ],
        Link => [
            [TOP, TOP, BLUE],
            [rgb(242, 245, 249), rgb(242, 245, 249), BLUE],
            [rgb(225, 231, 240), rgb(225, 231, 240), BLUE],
        ],
        Category(true) => [
            [rgb(225, 236, 253), BLUE, BLUE],
            [rgb(210, 228, 252), BLUE, BLUE],
            [rgb(195, 217, 250), BLUE, BLUE],
        ],
        Category(false) => [
            [WHITE, LINE, TEXT],
            [rgb(242, 245, 249), rgb(151, 165, 184), TEXT],
            [rgb(225, 231, 240), rgb(151, 165, 184), BLUE],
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
        // 预览版：Win10 式 0px 纯直角，不使用圆角或阴影。
        FillRect(dc, &rect, brush(dc, background));
        FrameRect(dc, &rect, brush(dc, border));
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
