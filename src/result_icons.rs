//! A bounded image list for the virtual results table.

use std::{mem::size_of, ptr::null_mut};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows_sys::Win32::{
    Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL},
    UI::{
        Controls::{
            HIMAGELIST, ILC_COLOR32, ILC_MASK, ImageList_Create, ImageList_Destroy,
            ImageList_ReplaceIcon,
        },
        Shell::{
            SHFILEINFOW, SHGFI_ICON, SHGFI_SMALLICON, SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW,
        },
        WindowsAndMessaging::{DestroyIcon, HICON, IDI_APPLICATION, LoadIconW},
    },
};

enum FileIcon {
    Generic,
    Directory,
    Pdf,
    Spreadsheet,
    Document,
    Text,
    Markdown,
}

// Order matches FileIcon. Paths are exemplars for Shell associations.
const ICONS: &[(&str, u32)] = &[
    ("file", FILE_ATTRIBUTE_NORMAL),
    ("directory", FILE_ATTRIBUTE_DIRECTORY),
    ("file.pdf", FILE_ATTRIBUTE_NORMAL),
    ("file.xlsx", FILE_ATTRIBUTE_NORMAL),
    ("file.docx", FILE_ATTRIBUTE_NORMAL),
    ("file.txt", FILE_ATTRIBUTE_NORMAL),
    ("file.md", FILE_ATTRIBUTE_NORMAL),
];

pub(crate) struct ResultIcons {
    handle: HIMAGELIST,
}

impl ResultIcons {
    // Shell association lookup belongs on a worker, away from the window thread.
    pub(crate) fn new(dpi: u32) -> Option<Self> {
        let _com = ShellApartment::initialize()?;
        let size = ((dpi.saturating_mul(16).saturating_add(48)) / 96).clamp(12, 64) as i32;
        let handle =
            unsafe { ImageList_Create(size, size, ILC_COLOR32 | ILC_MASK, ICONS.len() as i32, 1) };
        if handle == 0 {
            return None;
        }
        let icons = Self { handle };
        let generic = ShellIcon::load(ICONS[0].0, ICONS[0].1);
        let fallback = match generic.as_ref() {
            Some(icon) => icon.0,
            None => unsafe { LoadIconW(null_mut(), IDI_APPLICATION) },
        };
        if fallback.is_null() || unsafe { ImageList_ReplaceIcon(handle, -1, fallback) } == -1 {
            return None;
        }
        for &(exemplar, attributes) in &ICONS[1..] {
            let shell_icon = ShellIcon::load(exemplar, attributes);
            let icon = shell_icon.as_ref().map_or(fallback, |icon| icon.0);
            if unsafe { ImageList_ReplaceIcon(handle, -1, icon) } == -1 {
                return None;
            }
        }
        Some(icons)
    }

    pub(crate) fn handle(&self) -> HIMAGELIST {
        self.handle
    }

    pub(crate) fn index(name: &str, is_dir: bool) -> i32 {
        if is_dir {
            return FileIcon::Directory as i32;
        }
        let Some((_, extension)) = name.rsplit_once('.') else {
            return FileIcon::Generic as i32;
        };
        let is = |candidate| extension.eq_ignore_ascii_case(candidate);
        let icon = if is("pdf") {
            FileIcon::Pdf
        } else if is("xls") || is("xlsx") || is("xlsm") || is("ods") || is("csv") {
            FileIcon::Spreadsheet
        } else if is("doc") || is("docx") || is("docm") || is("rtf") || is("odt") {
            FileIcon::Document
        } else if is("txt") || is("log") {
            FileIcon::Text
        } else if is("md") || is("markdown") {
            FileIcon::Markdown
        } else {
            FileIcon::Generic
        };
        icon as i32
    }
}

impl Drop for ResultIcons {
    fn drop(&mut self) {
        unsafe { ImageList_Destroy(self.handle) };
    }
}

struct ShellApartment;

impl ShellApartment {
    fn initialize() -> Option<Self> {
        let status = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if status.is_err() {
            return None;
        }
        Some(Self)
    }
}

impl Drop for ShellApartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

struct ShellIcon(HICON);

impl ShellIcon {
    fn load(exemplar: &str, attributes: u32) -> Option<Self> {
        let path: Vec<_> = exemplar.encode_utf16().chain([0]).collect();
        let mut info = SHFILEINFOW::default();
        let result = unsafe {
            SHGetFileInfoW(
                path.as_ptr(),
                attributes,
                &mut info,
                size_of::<SHFILEINFOW>() as u32,
                SHGFI_ICON | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
            )
        };
        let icon = Self(info.hIcon);
        if result != 0 && !icon.0.is_null() {
            Some(icon)
        } else {
            None
        }
    }
}

impl Drop for ShellIcon {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { DestroyIcon(self.0) };
        }
    }
}
