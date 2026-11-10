# 极搜

版本 `1.14`。独立的 Windows 文件名索引与搜索应用。

本版在托盘中保留唤醒进程。搜索窗口在后台默认等待 30 秒，最小化或隐藏到托盘默认等待 5 秒，之后保存状态并释放搜索进程。可在设置中调整等待时间。重新打开时恢复查询并校验索引。

从 GitHub Releases 下载对应版别的 Windows x64 便携包。解压后按随包使用说明操作。

1.1.1 更新主窗口和结果列表，修复无关文件变化引起的重复搜索，并缩小精确父目录查询的扫描范围。

## 1.1.2 更新

搜索框下方增加全部、应用程序、EXE、文件夹、其他文件。切换分类会保留关键词。应用程序来自 Windows 注册的启动入口。支持自然名称排序与同名结果按修改时间排序，并可校验并复用持久化索引。

## 1.14 更新

在设置中选择默认结果排序。优先级排序依次列出应用程序／EXE、文档、其他文件、文件夹，组内按自然名称排列。自然语言排序跨类型比较名称。名称列或 Ctrl+1 可切换到跨类型排序，窗口菜单中的“恢复默认排序”可回到设置选择。

## 构建与测试

需要 PowerShell 7、Rust 1.95 或更高版本、MSVC x64 工具和含 `rc.exe` 的 Windows SDK。在 PowerShell 7 中从仓库根目录运行下列命令。Cargo 包版本为 `1.14.0`，依赖由 `Cargo.lock` 锁定。

```powershell
.\scripts\build.ps1 -Task test
.\scripts\build.ps1 -Task build
```

如 SDK 或 Visual Studio 未自动定位，给脚本传 `-SdkLibraryRoot` 或 `-VisualStudioRoot`。生成的程序位于 `.build/release/WanWuSearch.exe`。

## 许可

自有源码按 MIT 授权。拼音数据许可见 `assets/pinyin-data-license.txt`，依赖使用各自许可证。发布包附第三方许可。

原版 Everything 的比较数据永久封存。发布源码中的标记保留该边界。
