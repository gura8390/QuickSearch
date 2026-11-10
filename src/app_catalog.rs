use anyhow::{Context, Result};
use std::{
    collections::HashSet,
    ffi::OsString,
    os::windows::ffi::OsStringExt,
    path::{Component, Path, PathBuf, Prefix},
    ptr::{null, null_mut},
};
use windows::{
    Win32::{
        System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize},
        UI::Shell::{
            BHID_EnumItems, FOLDERID_AppsFolder, IEnumShellItems, IShellItem, KF_FLAG_DEFAULT,
            SHCreateItemFromParsingName, SHGetKnownFolderItem, SIGDN, SIGDN_DESKTOPABSOLUTEPARSING,
            SIGDN_NORMALDISPLAY,
        },
    },
    core::w,
};
use windows_sys::Win32::{
    Foundation::ERROR_SUCCESS,
    System::Registry::{
        HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY,
        KEY_WOW64_64KEY, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW,
        RegGetValueW, RegOpenKeyExW,
    },
};

#[derive(Debug)]
pub(crate) struct AppEntry {
    pub(crate) name: String,
    pub(crate) target: PathBuf,
    pub(crate) location: Option<PathBuf>,
}

struct Apartment;

impl Apartment {
    fn initialize() -> Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
            .ok()
            .context("无法初始化 Windows 应用目录")?;
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

/// Discover launch entries from the Windows Shell and the App Paths
/// registrations. Call from an STA worker, away from the window thread.
pub(crate) fn discover() -> Result<Vec<AppEntry>> {
    let mut entries = shell_apps()?;
    let mut locations = HashSet::new();
    let mut targets = HashSet::new();
    entries.retain(|entry| {
        if let Some(path) = &entry.location {
            locations.insert(path_key(path));
        }
        targets.insert(path_key(&entry.target))
    });

    let mut aliases = HashSet::new();
    for hive in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        for view in [KEY_WOW64_64KEY, KEY_WOW64_32KEY] {
            let Some(app_paths) = AppPaths::open(hive, view) else {
                continue;
            };
            for (alias, path) in app_paths.entries() {
                // Per-user registrations take precedence over machine entries
                // with the same alias. Do not merge independent Shell titles.
                if aliases.insert(alias) && locations.insert(path_key(&path)) {
                    let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) else {
                        continue;
                    };
                    entries.push(AppEntry {
                        name: name.to_owned(),
                        target: path.clone(),
                        location: Some(path),
                    });
                }
            }
        }
    }
    entries.sort_unstable_by(|left, right| {
        left.name
            .cmp(&right.name)
            .then_with(|| left.target.cmp(&right.target))
    });
    Ok(entries)
}

fn shell_apps() -> Result<Vec<AppEntry>> {
    let _apartment = Apartment::initialize()?;
    let folder: IShellItem = unsafe {
        SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None)
            .or_else(|_| SHCreateItemFromParsingName(w!("shell:AppsFolder"), None))
    }
    .context("无法读取 Windows 应用目录")?;
    let iterator: IEnumShellItems =
        unsafe { folder.BindToHandler(None, &BHID_EnumItems) }.context("无法枚举 Windows 应用")?;

    let mut entries = Vec::new();
    loop {
        let mut slot = [None];
        unsafe { iterator.Next(&mut slot, None) }.context("Windows 应用目录枚举中断")?;
        let Some(item) = slot[0].take() else {
            break;
        };
        let Some(name) = shell_name(&item, SIGDN_NORMALDISPLAY) else {
            continue;
        };
        let Some(id) = shell_name(&item, SIGDN_DESKTOPABSOLUTEPARSING) else {
            continue;
        };
        if let Some(entry) = shell_entry(name, &id) {
            entries.push(entry);
        }
    }
    Ok(entries)
}

fn shell_name(item: &IShellItem, form: SIGDN) -> Option<String> {
    let value = unsafe { item.GetDisplayName(form) }.ok()?;
    if value.is_null() {
        return None;
    }
    let text = unsafe { value.to_string() };
    unsafe { CoTaskMemFree(Some(value.0.cast())) };
    text.ok().filter(|text| !text.trim().is_empty())
}

fn shell_entry(name: String, id: &str) -> Option<AppEntry> {
    let path = Path::new(id);
    let location = if path.is_absolute() {
        if !local_file(path, &["exe", "lnk"]) {
            return None;
        }
        Some(path.to_owned())
    } else {
        if let Some((protocol, _)) = id.split_once(':') {
            // A Start shortcut can be an app protocol, for example a Steam
            // game. Web and file links open documents, not registered apps.
            if !registered_app_protocol(protocol) {
                return None;
            }
        } else if id.contains(['/', '\\']) || id.chars().any(char::is_control) {
            return None;
        }
        None
    };
    Some(AppEntry {
        name,
        target: PathBuf::from(format!(r"shell:AppsFolder\{id}")),
        location,
    })
}

fn registered_app_protocol(protocol: &str) -> bool {
    if protocol.is_empty()
        || protocol.len() > 64
        || !protocol.as_bytes()[0].is_ascii_alphabetic()
        || !protocol
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"+-.".contains(&byte))
        || ["http", "https", "file", "shell"]
            .iter()
            .any(|excluded| protocol.eq_ignore_ascii_case(excluded))
    {
        return false;
    }
    let protocol: Vec<_> = protocol.encode_utf16().chain([0]).collect();
    let mut bytes = 0;
    unsafe {
        RegGetValueW(
            HKEY_CLASSES_ROOT,
            protocol.as_ptr(),
            w!("URL Protocol").as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            null_mut(),
            &mut bytes,
        ) == ERROR_SUCCESS
    }
}

fn local_file(path: &Path, extensions: &[&str]) -> bool {
    path.is_absolute()
        && matches!(
            path.components().next(),
            Some(Component::Prefix(prefix))
                if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        )
        && path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                extensions
                    .iter()
                    .any(|candidate| ext.eq_ignore_ascii_case(candidate))
            })
        && path.is_file()
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

struct AppPaths(HKEY);

impl AppPaths {
    fn open(hive: HKEY, view: u32) -> Option<Self> {
        let mut key = null_mut();
        let status = unsafe {
            RegOpenKeyExW(
                hive,
                w!(r"Software\Microsoft\Windows\CurrentVersion\App Paths").as_ptr(),
                0,
                KEY_READ | view,
                &mut key,
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        Some(Self(key))
    }

    fn entries(&self) -> Vec<(String, PathBuf)> {
        let mut entries = Vec::new();
        for index in 0..4096 {
            // A registry subkey name can contain at most 255 UTF-16 units.
            let mut name = [0u16; 256];
            let mut length = name.len() as u32;
            let status = unsafe {
                RegEnumKeyExW(
                    self.0,
                    index,
                    name.as_mut_ptr(),
                    &mut length,
                    null(),
                    null_mut(),
                    null_mut(),
                    null_mut(),
                )
            };
            if status != ERROR_SUCCESS {
                break;
            }
            let Some(path) = self.executable(&name) else {
                continue;
            };
            entries.push((
                String::from_utf16_lossy(&name[..length as usize]).to_lowercase(),
                path,
            ));
        }
        entries
    }

    fn executable(&self, subkey: &[u16]) -> Option<PathBuf> {
        let read = |data, size| unsafe {
            RegGetValueW(
                self.0,
                subkey.as_ptr(),
                null(),
                RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
                null_mut(),
                data,
                size,
            )
        };
        let mut bytes = 0;
        if read(null_mut(), &mut bytes) != ERROR_SUCCESS
            || !(2..=65_536).contains(&bytes)
            || !bytes.is_multiple_of(2)
        {
            return None;
        }
        let mut value = vec![0u16; bytes as usize / 2];
        if read(value.as_mut_ptr().cast(), &mut bytes) != ERROR_SUCCESS {
            return None;
        }
        let value = OsString::from_wide(&value[..value.iter().position(|&unit| unit == 0)?]);
        let value = value.to_str()?.trim();
        let path = Path::new(
            value
                .strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'))
                .unwrap_or(value),
        );
        local_file(path, &["exe"]).then(|| path.to_owned())
    }
}

impl Drop for AppPaths {
    fn drop(&mut self) {
        unsafe { RegCloseKey(self.0) };
    }
}
