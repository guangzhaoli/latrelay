//! 开机自启（登录时启动并最小化）。
//!
//! - macOS：在 ~/Library/LaunchAgents 写一个 LaunchAgent plist；
//! - Windows：在 HKCU\Software\Microsoft\Windows\CurrentVersion\Run 写一个值。
//!
//! 都是当前用户级别，不需要管理员权限；关闭即删除。注册的是"开启时"本程序的路径，
//! 程序挪了位置需要重新开关一次。

use crate::i18n::tr;
use anyhow::{Context, Result};
use std::path::PathBuf;
#[cfg(any(target_os = "macos", test))]
use std::path::Path;

#[cfg(any(target_os = "macos", test))]
const LABEL: &str = "app.latrelay.LatRelay";

fn exe() -> Result<PathBuf> {
    std::env::current_exe().context(tr("无法确定程序路径", "Cannot determine program path"))
}

#[cfg(any(target_os = "macos", test))]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(any(target_os = "macos", test))]
/// LaunchAgent plist 内容。
pub fn plist_contents(exe: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{}</string>
    <string>--minimized</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>ProcessType</key><string>Interactive</string>
</dict>
</plist>
"#,
        xml_escape(&exe.display().to_string())
    )
}

#[cfg(target_os = "macos")]
fn plist_path() -> Result<PathBuf> {
    let home = dirs::home_dir().context(tr("找不到用户目录", "Home directory not found"))?;
    Ok(home.join("Library/LaunchAgents").join(format!("{LABEL}.plist")))
}

#[cfg(target_os = "macos")]
pub fn is_enabled() -> bool {
    plist_path().map(|p| p.exists()).unwrap_or(false)
}

#[cfg(target_os = "macos")]
pub fn set_enabled(on: bool) -> Result<()> {
    let p = plist_path()?;
    if on {
        write_plist(&p, &exe()?)
    } else {
        match std::fs::remove_file(&p) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).context(tr("删除登录项失败", "Failed to remove login item")),
        }
    }
}

#[cfg(any(target_os = "macos", test))]
/// 写入 plist（单元测试对临时路径调用）。
pub fn write_plist(path: &Path, exe: &Path) -> Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).context(tr("创建 LaunchAgents 目录失败", "Failed to create LaunchAgents folder"))?;
    }
    std::fs::write(path, plist_contents(exe)).context(tr("写入登录项失败", "Failed to write login item"))
}

#[cfg(windows)]
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

#[cfg(windows)]
fn reg(args: &[&str]) -> Result<bool> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let st = std::process::Command::new("reg")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .context(tr("无法运行 reg.exe", "Failed to run reg.exe"))?;
    Ok(st.success())
}

#[cfg(windows)]
pub fn is_enabled() -> bool {
    reg(&["query", RUN_KEY, "/v", "LatRelay"]).unwrap_or(false)
}

#[cfg(windows)]
pub fn set_enabled(on: bool) -> Result<()> {
    if on {
        let cmd = format!("\"{}\" --minimized", exe()?.display());
        if !reg(&["add", RUN_KEY, "/v", "LatRelay", "/t", "REG_SZ", "/d", &cmd, "/f"])? {
            anyhow::bail!("{}", tr("写入注册表启动项失败", "Failed to write registry startup entry"));
        }
    } else if is_enabled() && !reg(&["delete", RUN_KEY, "/v", "LatRelay", "/f"])? {
        anyhow::bail!("{}", tr("删除注册表启动项失败", "Failed to remove registry startup entry"));
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", windows)))]
pub fn is_enabled() -> bool {
    false
}

#[cfg(not(any(target_os = "macos", windows)))]
pub fn set_enabled(_on: bool) -> Result<()> {
    anyhow::bail!("{}", tr("当前系统不支持开机自启", "Launch at login is not supported on this system"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_is_valid_and_escaped() {
        let dir = std::env::temp_dir().join(format!("latrelay_test_{}", std::process::id()));
        let p = dir.join("LaunchAgents").join("x.plist");
        let exe = Path::new("/Applications/A & B/LatRelay.app/Contents/MacOS/LatRelay");
        write_plist(&p, exe).unwrap();
        let s = std::fs::read_to_string(&p).unwrap();
        assert!(s.contains("A &amp; B"));
        assert!(s.contains("<string>--minimized</string>"));
        assert!(s.contains("<key>RunAtLoad</key><true/>"));
        #[cfg(target_os = "macos")]
        {
            let ok = std::process::Command::new("plutil").arg("-lint").arg(&p).status().unwrap().success();
            assert!(ok, "plutil 校验失败");
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
