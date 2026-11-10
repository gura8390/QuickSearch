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
    pub background_release_seconds: u64,
    pub tray_release_seconds: u64,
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
            background_release_seconds: 30,
            tray_release_seconds: 5,
        }
    }
}

pub fn default_data_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("WanWuSearchPreview")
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
const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
#[cfg(windows)]
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

pub fn autostart_enabled() -> bool {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Registry::*;
        let mut bytes = 0;
        let key = wide(RUN_KEY);
        let name = wide(PRODUCT_NAME);
        if RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut bytes,
        ) != 0
        {
            return false;
        }
        let mut data = vec![0u16; (bytes as usize).div_ceil(2)];
        if RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            data.as_mut_ptr().cast(),
            &mut bytes,
        ) != 0
        {
            return false;
        }
        let value = String::from_utf16_lossy(&data)
            .trim_end_matches('\0')
            .to_owned();
        std::env::current_exe().is_ok_and(|exe| value == format!("\"{}\" --tray", exe.display()))
    }
    #[cfg(not(windows))]
    {
        false
    }
}

pub fn write_autostart(enabled: bool) -> Result<()> {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Registry::*;
        let mut handle = std::ptr::null_mut();
        let status = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            wide(RUN_KEY).as_ptr(),
            0,
            std::ptr::null(),
            0,
            KEY_SET_VALUE,
            std::ptr::null(),
            &mut handle,
            std::ptr::null_mut(),
        );
        if status != 0 {
            bail!("无法打开登录启动设置（Windows 错误 {status}）");
        }
        let name = wide(PRODUCT_NAME);
        let status = if enabled {
            let executable = std::env::current_exe().context("无法取得程序路径")?;
            let value = wide(&format!("\"{}\" --tray", executable.display()));
            RegSetValueExW(
                handle,
                name.as_ptr(),
                0,
                REG_SZ,
                value.as_ptr().cast(),
                (value.len() * 2) as u32,
            )
        } else {
            let status = RegDeleteValueW(handle, name.as_ptr());
            if status == 2 { 0 } else { status }
        };
        RegCloseKey(handle);
        if status != 0 {
            bail!("无法更新登录启动设置（Windows 错误 {status}）");
        }
        Ok(())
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
        assert_eq!(read.default_sort, DefaultSort::Natural);
        let mut disabled = read;
        disabled.chinese_phonetic = false;
        disabled.save(dir.path()).unwrap();
        assert!(!AppConfig::load(dir.path()).unwrap().chinese_phonetic);
        std::fs::write(dir.path().join("settings.json"), b"{}").unwrap();
        assert!(AppConfig::load(dir.path()).unwrap().chinese_phonetic);
        assert_eq!(
            AppConfig::load(dir.path()).unwrap().default_sort,
            DefaultSort::Priority
        );
        std::fs::write(dir.path().join("settings.json"), b"bad").unwrap();
        assert!(AppConfig::load(dir.path()).is_err());
    }
}
