//! Visual treatment of the native main-window controls (澄明原生工具风 0.0.4-p1).

use quick_search::config::ThemeMode;
use std::mem::size_of;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows_sys::Win32::{
    Foundation::{COLORREF, ERROR_SUCCESS, HWND, RECT},
    Graphics::{Dwm::*, Gdi::*},
    System::Registry::{HKEY_CURRENT_USER, RegGetValueW},
    UI::{Controls::*, WindowsAndMessaging::*},
};

const fn rgb(red: u8, green: u8, blue: u8) -> COLORREF {
    red as u32 | (green as u32) << 8 | (blue as u32) << 16
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Palette {
    pub(crate) dark: bool,
    pub(crate) bg_canvas: COLORREF,
    pub(crate) bg_surface: COLORREF,
    pub(crate) bg_control: COLORREF,
    pub(crate) bg_hover: COLORREF,
    pub(crate) bg_pressed: COLORREF,
    pub(crate) bg_disabled: COLORREF,
    pub(crate) bg_selected: COLORREF,
    pub(crate) text_primary: COLORREF,
    pub(crate) text_secondary: COLORREF,
    pub(crate) text_muted: COLORREF,
    pub(crate) text_disabled: COLORREF,
    pub(crate) text_on_accent: COLORREF,
    pub(crate) border_subtle: COLORREF,
    pub(crate) border_control: COLORREF,
    pub(crate) border_strong: COLORREF,
    pub(crate) accent_primary: COLORREF,
    pub(crate) accent_hover: COLORREF,
    pub(crate) accent_pressed: COLORREF,
    pub(crate) accent_subtle: COLORREF,
    pub(crate) focus_ring: COLORREF,
    pub(crate) info_bg: COLORREF,
    pub(crate) info_border: COLORREF,
    pub(crate) info_text: COLORREF,
    #[allow(dead_code)]
    pub(crate) success_text: COLORREF,
    #[allow(dead_code)]
    pub(crate) warning_text: COLORREF,
    #[allow(dead_code)]
    pub(crate) danger_text: COLORREF,
}

pub(crate) const LIGHT: Palette = Palette {
    dark: false,
    bg_canvas: rgb(0xEE, 0xF1, 0xF6),      // #EEF1F6 冷瓷灰画布
    bg_surface: rgb(0xFF, 0xFF, 0xFF),     // #FFFFFF 表面卡片
    bg_control: rgb(0xFF, 0xFF, 0xFF),     // #FFFFFF 控件默认底
    bg_hover: rgb(0xEE, 0xF1, 0xF5),       // #EEF1F5 悬停底
    bg_pressed: rgb(0xE2, 0xE7, 0xEE),     // #E2E7EE 按下底
    bg_disabled: rgb(0xF3, 0xF4, 0xF6),    // #F3F4F6 禁用底
    bg_selected: rgb(0xE6, 0xF1, 0xFB),    // #E6F1FB 选中淡底
    text_primary: rgb(0x14, 0x17, 0x1A),   // #14171A 主文字
    text_secondary: rgb(0x47, 0x50, 0x5A), // #47505A 次文字
    text_muted: rgb(0x63, 0x6D, 0x78),     // #636D78 辅助文字
    text_disabled: rgb(0x9A, 0xA4, 0xB2),  // #9AA4B2 禁用文字
    text_on_accent: rgb(0xFF, 0xFF, 0xFF), // #FFFFFF 强调按钮文字
    border_subtle: rgb(0xE5, 0xE8, 0xEC),  // #E5E8EC 弱边框/禁用边框
    border_control: rgb(0xCF, 0xD5, 0xDD), // #CFD5DD 控件边框
    border_strong: rgb(0x9A, 0xA4, 0xB2),  // #9AA4B2 悬停/按下加强边框
    accent_primary: rgb(0x0F, 0x6C, 0xBD), // #0F6CBD 澄明蓝
    accent_hover: rgb(0x11, 0x5E, 0xA3),   // #115EA3
    accent_pressed: rgb(0x0C, 0x4B, 0x85), // #0C4B85
    accent_subtle: rgb(0xEB, 0xF4, 0xFC),  // #EBF4FC
    focus_ring: rgb(0x0F, 0x6C, 0xBD),     // #0F6CBD 2px 键盘焦点实线
    info_bg: rgb(0xEB, 0xF4, 0xFC),        // #EBF4FC
    info_border: rgb(0xB9, 0xD7, 0xF3),    // #B9D7F3
    info_text: rgb(0x0F, 0x6C, 0xBD),      // #0F6CBD
    success_text: rgb(0x10, 0x7C, 0x10),   // #107C10
    warning_text: rgb(0x9D, 0x5D, 0x00),   // #9D5D00
    danger_text: rgb(0xC4, 0x2B, 0x1C),    // #C42B1C
};

pub(crate) const DARK: Palette = Palette {
    dark: true,
    bg_canvas: rgb(0x18, 0x1A, 0x1F),      // #181A1F 深色画布
    bg_surface: rgb(0x22, 0x25, 0x2C),     // #22252C 深色表面
    bg_control: rgb(0x2A, 0x2E, 0x37),     // #2A2E37 深色控件底
    bg_hover: rgb(0x32, 0x37, 0x43),       // #323743 悬停底
    bg_pressed: rgb(0x3B, 0x41, 0x50),     // #3B4150 按下底
    bg_disabled: rgb(0x20, 0x23, 0x2A),    // #20232A 禁用底
    bg_selected: rgb(0x1F, 0x36, 0x4D),    // #1F364D 选中淡底
    text_primary: rgb(0xF2, 0xF4, 0xF8),   // #F2F4F8 主文字
    text_secondary: rgb(0xAE, 0xB8, 0xC6), // #AEB8C6 次文字
    text_muted: rgb(0x8C, 0x97, 0xA6),     // #8C97A6 辅助文字
    text_disabled: rgb(0x5C, 0x65, 0x73),  // #5C6573 禁用文字
    text_on_accent: rgb(0x0D, 0x11, 0x17), // #0D1117 强调按钮文字
    border_subtle: rgb(0x2F, 0x34, 0x3F),  // #2F343F 弱边框/禁用边框
    border_control: rgb(0x43, 0x4B, 0x5B), // #434B5B 控件边框
    border_strong: rgb(0x66, 0x72, 0x88),  // #667288 悬停/按下加强边框
    accent_primary: rgb(0x4E, 0xA8, 0xF5), // #4EA8F5 深色澄明蓝
    accent_hover: rgb(0x6B, 0xB7, 0xF7),   // #6BB7F7
    accent_pressed: rgb(0x38, 0x92, 0xE0), // #3892E0
    accent_subtle: rgb(0x1D, 0x32, 0x47),  // #1D3247
    focus_ring: rgb(0x6B, 0xB7, 0xF7),     // #6BB7F7 2px 键盘焦点实线
    info_bg: rgb(0x1B, 0x2D, 0x40),        // #1B2D40
    info_border: rgb(0x2C, 0x4E, 0x70),    // #2C4E70
    info_text: rgb(0x5C, 0xB3, 0xFA),      // #5CB3FA
    success_text: rgb(0x5C, 0xC8, 0x64),   // #5CC864
    warning_text: rgb(0xF2, 0xB8, 0x4B),   // #F2B84B
    danger_text: rgb(0xF1, 0x70, 0x7B),    // #F1707B
};

static ACTIVE_DARK: AtomicBool = AtomicBool::new(false);

pub(crate) fn is_windows_dark_theme() -> bool {
    let subkey: Vec<u16> = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let value: Vec<u16> = "AppsUseLightTheme"
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let mut data: u32 = 1;
    let mut size: u32 = size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            value.as_ptr(),
            0x0000_0010, // RRF_RT_REG_DWORD
            null_mut(),
            (&mut data as *mut u32).cast(),
            &mut size,
        )
    };
    status == ERROR_SUCCESS && data == 0
}

pub(crate) fn resolve_dark(mode: ThemeMode) -> bool {
    match mode {
        ThemeMode::Dark => true,
        ThemeMode::Light => false,
        ThemeMode::System => is_windows_dark_theme(),
    }
}

pub(crate) fn set_active_theme(mode: ThemeMode) -> Palette {
    let dark = resolve_dark(mode);
    ACTIVE_DARK.store(dark, Ordering::Release);
    if dark { DARK } else { LIGHT }
}

pub(crate) fn palette() -> Palette {
    if ACTIVE_DARK.load(Ordering::Acquire) {
        DARK
    } else {
        LIGHT
    }
}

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

/// 统一设置 Win11 纯直角外框（DWMWCP_DONOTROUND）、深浅标题栏（DWMWA_USE_IMMERSIVE_DARK_MODE）与标题栏配色。
pub(crate) fn apply_window_chrome(hwnd: HWND, high_contrast: bool) {
    let p = palette();
    // Win11 窗口外框纯直角：DWMWA_WINDOW_CORNER_PREFERENCE (33) = DWMWCP_DONOTROUND (1)
    let corner: u32 = DWMWCP_DONOTROUND as u32;
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            (&corner as *const u32).cast(),
            4,
        );
    }
    let dark_mode: i32 = if !high_contrast && p.dark { 1 } else { 0 };
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            (&dark_mode as *const i32).cast(),
            4,
        );
    }
    let (background, foreground) = if high_contrast {
        (u32::MAX, u32::MAX)
    } else {
        (p.bg_canvas, p.text_primary)
    };
    for (attribute, color) in [
        (DWMWA_CAPTION_COLOR, background),
        (DWMWA_TEXT_COLOR, foreground),
    ] {
        unsafe {
            let _ = DwmSetWindowAttribute(hwnd, attribute as u32, (&color as *const u32).cast(), 4);
        }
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

fn draw_solid_rect_border(dc: HDC, rect: RECT, thickness: i32, color: COLORREF) {
    let t = thickness.max(1);
    fill(
        dc,
        RECT {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: (rect.top + t).min(rect.bottom),
        },
        color,
    );
    fill(
        dc,
        RECT {
            left: rect.left,
            top: (rect.bottom - t).max(rect.top),
            right: rect.right,
            bottom: rect.bottom,
        },
        color,
    );
    fill(
        dc,
        RECT {
            left: rect.left,
            top: rect.top,
            right: (rect.left + t).min(rect.right),
            bottom: rect.bottom,
        },
        color,
    );
    fill(
        dc,
        RECT {
            left: (rect.right - t).max(rect.left),
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        },
        color,
    );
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
    let p = palette();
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
                blend(p.border_control, p.accent_primary, (step + 1) as f32 / 10.),
            );
        }
    }
}

pub(crate) fn draw_focus_accent(dc: HDC, bounds: RECT, strength: f32) {
    let p = palette();
    if strength > 0. {
        let margin = ((bounds.right - bounds.left) as f32 * (1. - strength) * 0.32) as i32;
        fill(
            dc,
            RECT {
                left: bounds.left + margin,
                right: bounds.right - margin,
                ..bounds
            },
            blend(p.bg_canvas, p.accent_primary, 0.56 * strength),
        );
    }
}

pub(crate) fn draw_result_accent(dc: HDC, mut bounds: RECT, progress: f32) {
    let p = palette();
    let remaining = 1. - progress;
    let advance = 1. - remaining * remaining * remaining;
    bounds.right = bounds.left + ((bounds.right - bounds.left) as f32 * advance) as i32;
    let strength = (progress * 6.).min(1.) * (remaining * 2.).min(1.);
    fill(dc, bounds, blend(p.bg_surface, p.accent_primary, 0.77 * strength));
}

#[derive(Clone, Copy)]
pub(crate) enum Button {
    Primary,
    Outline,
    Secondary,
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

/// 五态自绘直角按钮（含 Default / Hover / Pressed / Disabled / 2px 实线 Keyboard Focus）。
pub(crate) fn draw_button(draw: &NMCUSTOMDRAW, style: Button, font: HFONT, dpi: u32, level: f32) {
    use Button::*;
    let p = palette();
    let dc = draw.hdc;
    let rect = draw.rc;
    let disabled = draw.uItemState & CDIS_DISABLED != 0;

    let [background, border, foreground] = if disabled {
        [p.bg_disabled, p.border_subtle, p.text_disabled]
    } else {
        let [idle, hot, pressed] = match style {
            Primary => [
                [p.accent_primary, p.accent_primary, p.text_on_accent],
                [p.accent_hover, p.accent_hover, p.text_on_accent],
                [p.accent_pressed, p.accent_pressed, p.text_on_accent],
            ],
            Outline => [
                [p.bg_control, p.accent_primary, p.accent_primary],
                [p.accent_subtle, p.accent_hover, p.accent_hover],
                [p.bg_selected, p.accent_pressed, p.accent_pressed],
            ],
            Secondary => [
                [p.bg_control, p.border_control, p.text_primary],
                [p.bg_hover, p.border_strong, p.text_primary],
                [p.bg_pressed, p.border_strong, p.text_primary],
            ],
            Category(true) => [
                [p.bg_selected, p.accent_primary, p.accent_primary],
                [p.accent_subtle, p.accent_hover, p.accent_hover],
                [p.bg_pressed, p.accent_pressed, p.accent_pressed],
            ],
            Category(false) => [
                [p.bg_control, p.border_control, p.text_primary],
                [p.bg_hover, p.border_strong, p.text_primary],
                [p.bg_pressed, p.border_strong, p.accent_primary],
            ],
        };
        if level <= 1. {
            std::array::from_fn(|i| blend(idle[i], hot[i], level))
        } else {
            std::array::from_fn(|i| blend(hot[i], pressed[i], level - 1.))
        }
    };

    unsafe {
        let saved = SaveDC(dc);
        if saved == 0 {
            return;
        }
        // 0px 纯直角，无圆角无阴影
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
        if !disabled && draw.uItemState & CDIS_FOCUS != 0 {
            let thickness = (2 * dpi / 96).max(2) as i32;
            let mut focus = rect;
            InflateRect(&mut focus, -1, -1);
            draw_solid_rect_border(dc, focus, thickness, p.focus_ring);
        }
        RestoreDC(dc, saved);
    }
}
