use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const PRODUCT_NAME: &str = "极搜";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultSort {
    #[default]
    Priority,
    Natural,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FontChoice {
    #[default]
    FzGwKai,
    MicrosoftYaHei,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub roots: Vec<PathBuf>,
    pub excluded: Vec<PathBuf>,
    pub include_hidden: bool,
    pub close_to_tray: bool,
    pub start_hidden: bool,
    pub watch_changes: bool,
    pub case_sensitive: bool,
    pub match_path: bool,
    pub regex: bool,
    pub chinese_phonetic: bool,
    pub default_sort: DefaultSort,
    pub ui_motion: bool,
    pub background_release_seconds: u64,
    pub tray_release_seconds: u64,
    pub theme_mode: ThemeMode,
    pub font_choice: FontChoice,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            roots: default_roots(),
            excluded: Vec::new(),
            include_hidden: true,
            close_to_tray: true,
            start_hidden: false,
            watch_changes: true,
            case_sensitive: false,
            match_path: false,
            regex: false,
            chinese_phonetic: true,
            default_sort: DefaultSort::Priority,
            ui_motion: true,
            background_release_seconds: 30,
            tray_release_seconds: 5,
            theme_mode: ThemeMode::System,
            font_choice: FontChoice::FzGwKai,
        }
    }
}

pub fn default_data_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("QuickSearch")
}

pub fn default_roots() -> Vec<PathBuf> {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
        let drives = GetLogicalDrives();
        (0..26)
            .filter_map(|id| {
                if drives & (1 << id) == 0 {
                    return None;
                }
                let root = format!("{}:\\", char::from(b'A' + id));
                let wide: Vec<u16> = root.encode_utf16().chain(Some(0)).collect();
                if GetDriveTypeW(wide.as_ptr()) == 3 {
                    Some(PathBuf::from(root))
                } else {
                    None
                }
            })
            .collect()
    }
    #[cfg(not(windows))]
    {
        vec![PathBuf::from("/")]
    }
}

impl AppConfig {
    pub fn load(dir: &Path) -> Result<Self> {
        let path = dir.join("settings.json");
        match std::fs::read(&path) {
            Ok(data) => serde_json::from_slice(&data)
                .context("设置文件无法解析，请修复或备份后删除 settings.json"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).context("无法读取设置文件"),
        }
    }
    pub fn save(&self, dir: &Path) -> Result<()> {
        if !(1..=3600).contains(&self.background_release_seconds)
            || !(1..=3600).contains(&self.tray_release_seconds)
        {
            bail!("后台与托盘释放等待时间必须在 1 至 3600 秒之间");
        }
        if self.roots.is_empty() {
            bail!("至少需要选择一个索引目录");
        }
        for root in &self.roots {
            if !root.is_absolute() {
                bail!("索引目录必须使用绝对路径：{}", root.display());
            }
            if !root.is_dir() {
                bail!("索引目录不存在或无法访问：{}", root.display());
            }
        }
        std::fs::create_dir_all(dir).context("无法创建设置目录")?;
        let path = dir.join("settings.json");
        let temporary = dir.join(format!("settings-{}.tmp", std::process::id()));
        {
            use std::io::Write;
            let mut file = std::fs::File::create(&temporary).context("无法写入设置临时文件")?;
            file.write_all(&serde_json::to_vec_pretty(self)?)?;
            file.sync_all()?;
        }
        #[cfg(windows)]
        unsafe {
            use windows_sys::Win32::Storage::FileSystem::{
                MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
            };
            let wide = |v: &Path| -> Vec<u16> {
                use std::os::windows::ffi::OsStrExt;
                v.as_os_str().encode_wide().chain(Some(0)).collect()
            };
            if MoveFileExW(
                wide(&temporary).as_ptr(),
                wide(&path).as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            ) == 0
            {
                let error = std::io::Error::last_os_error();
                let _ = std::fs::remove_file(&temporary);
                return Err(error).context("无法保存设置，原设置已保留");
            }
        }
        #[cfg(not(windows))]
        std::fs::rename(&temporary, &path).context("无法保存设置")?;
        Ok(())
    }
}

#[cfg(windows)]
struct ComGuard(bool);

#[cfg(windows)]
impl ComGuard {
    fn init() -> Result<Self> {
        use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_ok() {
            Ok(Self(true))
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self(false))
        } else {
            bail!("无法初始化 Windows COM（{hr:?}）");
        }
    }
}

#[cfg(windows)]
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}

#[cfg(windows)]
fn startup_shortcut_path() -> Result<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_Startup, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    let dir = unsafe {
        match SHGetKnownFolderPath(&FOLDERID_Startup, KF_FLAG_DEFAULT, None) {
            Ok(raw) => {
                let text = raw.to_string().ok();
                CoTaskMemFree(Some(raw.0.cast()));
                text.map(PathBuf::from)
            }
            Err(_) => None,
        }
    }
    .or_else(|| {
        std::env::var_os("APPDATA").map(|appdata| {
            PathBuf::from(appdata)
                .join("Microsoft")
                .join("Windows")
                .join("Start Menu")
                .join("Programs")
                .join("Startup")
        })
    })
    .context("无法定位 Windows 启动文件夹")?;
    Ok(dir.join(format!("{PRODUCT_NAME}.lnk")))
}

#[cfg(windows)]
fn normalize_win_path(path: &Path) -> String {
    path.to_string_lossy()
        .trim()
        .trim_start_matches("\\\\?\\")
        .replace('/', "\\")
        .to_lowercase()
}

#[cfg(windows)]
fn autostart_shortcut_enabled_at(shortcut: &Path, expected_exe: &Path) -> bool {
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, CoCreateInstance, IPersistFile, STGM_READ,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, SLGP_RAWPATH, ShellLink};
    use windows::core::{HSTRING, Interface};

    if !shortcut.is_file() {
        return false;
    }
    let Ok(_com) = ComGuard::init() else {
        return false;
    };
    unsafe {
        let Ok(link): windows::core::Result<IShellLinkW> =
            CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
        else {
            return false;
        };
        let Ok(file): windows::core::Result<IPersistFile> = link.cast() else {
            return false;
        };
        if file
            .Load(&HSTRING::from(shortcut.as_os_str()), STGM_READ)
            .is_err()
        {
            return false;
        }
        let mut target_buf = vec![0u16; 1024];
        if link
            .GetPath(&mut target_buf, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)
            .is_err()
        {
            return false;
        }
        let target_len = target_buf
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(target_buf.len());
        let target = PathBuf::from(String::from_utf16_lossy(&target_buf[..target_len]));

        let mut args_buf = vec![0u16; 512];
        if link.GetArguments(&mut args_buf).is_err() {
            return false;
        }
        let args_len = args_buf
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(args_buf.len());
        let args = String::from_utf16_lossy(&args_buf[..args_len]);

        normalize_win_path(&target) == normalize_win_path(expected_exe) && args.trim() == "--tray"
    }
}

#[cfg(windows)]
fn write_autostart_shortcut_at(shortcut: &Path, executable: &Path, enabled: bool) -> Result<()> {
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, IPersistFile};
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    use windows::core::{HSTRING, Interface, w};

    if !enabled {
        match std::fs::remove_file(shortcut) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error).context("无法删除启动文件夹中的快捷方式"),
        }
    }
    if let Some(parent) = shortcut.parent() {
        std::fs::create_dir_all(parent).context("无法访问 Windows 启动文件夹")?;
    }
    let _com = ComGuard::init()?;
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
            .context("无法创建启动快捷方式对象")?;
        let exe_h = HSTRING::from(executable.as_os_str());
        link.SetPath(&exe_h).context("无法设置启动快捷方式目标路径")?;
        link.SetArguments(w!("--tray"))
            .context("无法设置启动快捷方式参数")?;
        if let Some(work_dir) = executable.parent() {
            link.SetWorkingDirectory(&HSTRING::from(work_dir.as_os_str()))
                .context("无法设置启动快捷方式工作目录")?;
        }
        link.SetIconLocation(&exe_h, 0)
            .context("无法设置启动快捷方式图标")?;
        link.SetDescription(w!("极搜"))
            .context("无法设置启动快捷方式说明")?;
        let file: IPersistFile = link.cast().context("无法获取快捷方式保存接口")?;
        file.Save(&HSTRING::from(shortcut.as_os_str()), true)
            .context("无法保存启动文件夹快捷方式")?;
    }
    Ok(())
}

pub fn autostart_enabled() -> bool {
    #[cfg(windows)]
    {
        let Ok(shortcut) = startup_shortcut_path() else {
            return false;
        };
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        autostart_shortcut_enabled_at(&shortcut, &exe)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

pub fn write_autostart(enabled: bool) -> Result<()> {
    #[cfg(windows)]
    {
        let shortcut = startup_shortcut_path()?;
        let executable = std::env::current_exe().context("无法取得程序路径")?;
        write_autostart_shortcut_at(&shortcut, &executable, enabled)
    }
    #[cfg(not(windows))]
    {
        if enabled {
            bail!("当前系统不支持 Windows 登录启动");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn config_persistence_and_bad_json() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = AppConfig {
            roots: vec![dir.path().to_path_buf()],
            regex: true,
            close_to_tray: false,
            default_sort: DefaultSort::Natural,
            ..Default::default()
        };
        cfg.save(dir.path()).unwrap();
        let read = AppConfig::load(dir.path()).unwrap();
        assert!(read.regex);
        assert!(!read.close_to_tray);
        assert!(read.chinese_phonetic);
        assert!(read.ui_motion);
        assert_eq!(read.default_sort, DefaultSort::Natural);
        let mut disabled = read;
        disabled.chinese_phonetic = false;
        disabled.ui_motion = false;
        disabled.save(dir.path()).unwrap();
        let persisted = AppConfig::load(dir.path()).unwrap();
        assert!(!persisted.chinese_phonetic);
        assert!(!persisted.ui_motion);
        std::fs::write(dir.path().join("settings.json"), b"{}").unwrap();
        let legacy = AppConfig::load(dir.path()).unwrap();
        assert!(legacy.chinese_phonetic);
        assert!(legacy.ui_motion);
        assert_eq!(legacy.default_sort, DefaultSort::Priority);
        std::fs::write(dir.path().join("settings.json"), b"bad").unwrap();
        assert!(AppConfig::load(dir.path()).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn autostart_shortcut_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let shortcut = dir.path().join("极搜.lnk");
        let exe = std::env::current_exe().unwrap();
        let other = dir.path().join("other.exe");

        assert!(!autostart_shortcut_enabled_at(&shortcut, &exe));
        write_autostart_shortcut_at(&shortcut, &exe, true).unwrap();
        assert!(shortcut.is_file());
        assert!(autostart_shortcut_enabled_at(&shortcut, &exe));
        assert!(!autostart_shortcut_enabled_at(&shortcut, &other));

        write_autostart_shortcut_at(&shortcut, &exe, false).unwrap();
        assert!(!shortcut.exists());
        assert!(!autostart_shortcut_enabled_at(&shortcut, &exe));
        // 再次禁用已不存在的快捷方式应静默成功。
        write_autostart_shortcut_at(&shortcut, &exe, false).unwrap();
    }
}
