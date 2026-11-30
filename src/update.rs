//! 检查更新。
//!
//! - 更新源是一个 URL（设置里可改；编译时可用环境变量 `LATRELAY_UPDATE_URL` 预置默认值）：
//!   - GitHub：写 `github:用户名/仓库名`，读 releases/latest；
//!   - 或任意返回 JSON 的地址：`{"version": "0.2.0", "url": "下载页", "notes": "更新说明"}`。
//! - 只在用户点「检查更新」或开启了「启动时检查」时才联网；请求只带通用 User-Agent，
//!   不带设备名或任何本机信息。只提示并打开下载页，不自动下载安装。
//! - 联网用系统自带的 curl（macOS 自带；Windows 10 1803 起自带 curl.exe），不引入 TLS 依赖。
//!
//! 另外，局域网发现报文里带了对方的程序版本：对方版本更新时界面上会提示（不需要联网）。

use crate::i18n::tr;
use anyhow::{Context, Result, bail};
use std::process::Command;

pub const CURRENT: &str = env!("CARGO_PKG_VERSION");

/// 编译时预置的更新源（没有则为空）。
pub fn default_source() -> &'static str {
    option_env!("LATRELAY_UPDATE_URL").unwrap_or("")
}

#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    UpToDate { latest: String },
    Available { version: String, url: String, notes: String },
}

/// "v1.2.3-beta" → (1,2,3)。非数字部分忽略。
pub fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let s = s.trim().trim_start_matches(['v', 'V']);
    let core = s.split(['-', '+', ' ']).next()?;
    let mut it = core.split('.').map(|p| p.parse::<u64>().ok());
    let a = it.next()??;
    let b = it.next().flatten().unwrap_or(0);
    let c = it.next().flatten().unwrap_or(0);
    Some((a, b, c))
}

/// `other` 是否比当前版本新。
pub fn is_newer(other: &str) -> bool {
    match (parse_version(other), parse_version(CURRENT)) {
        (Some(o), Some(c)) => o > c,
        _ => false,
    }
}

/// 把用户填的更新源变成实际请求的 URL。
pub fn resolve(source: &str) -> Result<String> {
    let s = source.trim();
    if let Some(repo) = s.strip_prefix("github:") {
        let repo = repo.trim().trim_matches('/');
        if repo.split('/').count() != 2 || repo.contains(char::is_whitespace) {
            bail!("{}", tr("GitHub 更新源格式应为 github:用户名/仓库名", "GitHub update source should be github:user/repo"));
        }
        return Ok(format!("https://api.github.com/repos/{repo}/releases/latest"));
    }
    if s.starts_with("https://") || s.starts_with("http://") {
        return Ok(s.to_string());
    }
    if s.is_empty() {
        bail!("{}", tr("还没有设置更新源", "No update source set"));
    }
    bail!("{}", tr("更新源应以 https:// 开头，或写成 github:用户名/仓库名", "Update source must start with https:// or be github:user/repo"))
}

/// 解析更新清单（GitHub releases/latest 或简单 JSON）。
pub fn parse_manifest(body: &str) -> Result<Outcome> {
    let v: serde_json::Value = serde_json::from_str(body).context(tr("更新信息不是有效的 JSON", "Update info is not valid JSON"))?;
    let get = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let (version, url, notes) = if v.get("tag_name").is_some() {
        (get("tag_name"), get("html_url"), get("body"))
    } else {
        (get("version"), get("url"), get("notes"))
    };
    if parse_version(&version).is_none() {
        bail!("{}", tr("更新信息里没有可识别的版本号", "No recognizable version in update info"));
    }
    let version = version.trim_start_matches(['v', 'V']).to_string();
    Ok(if is_newer(&version) {
        Outcome::Available { version, url, notes: notes.chars().take(600).collect() }
    } else {
        Outcome::UpToDate { latest: version }
    })
}

fn quiet(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

/// 联网检查（阻塞，最多约 10 秒）：请在后台线程调用。
pub fn check(source: &str) -> Result<Outcome> {
    let url = resolve(source)?;
    let out = quiet(
        Command::new("curl")
            .args(["-fsSL", "--max-time", "10", "--proto", "=https,http"])
            .args(["-A", concat!("LatRelay-update-check/", env!("CARGO_PKG_VERSION"))])
            .args(["-H", "Accept: application/json"])
            .arg(&url),
    )
    .output()
    .context(tr("无法运行 curl", "Failed to run curl"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!(tf!("获取更新信息失败：{}", "Failed to fetch update info: {}", err.trim().trim_start_matches("curl: ")));
    }
    parse_manifest(&String::from_utf8_lossy(&out.stdout))
}

/// 用系统浏览器打开下载页（只接受 http/https）。
pub fn open_url(url: &str) -> Result<()> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        bail!(tf!("不是网页地址：{url}", "Not a web address: {url}"));
    }
    #[cfg(target_os = "macos")]
    let mut c = Command::new("open");
    #[cfg(windows)]
    let mut c = {
        let mut c = Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler");
        c
    };
    #[cfg(not(any(target_os = "macos", windows)))]
    let mut c = Command::new("xdg-open");
    quiet(c.arg(url)).spawn().context(tr("无法打开浏览器", "Failed to open browser"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(parse_version("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_version("0.10"), Some((0, 10, 0)));
        assert_eq!(parse_version("2.0.0-beta.1"), Some((2, 0, 0)));
        assert_eq!(parse_version("abc"), None);
        assert!(is_newer("999.0.0"));
        assert!(!is_newer(CURRENT));
        assert!(!is_newer("0.0.1"));
    }

    #[test]
    fn resolve_sources() {
        assert_eq!(resolve("github:me/latrelay").unwrap(), "https://api.github.com/repos/me/latrelay/releases/latest");
        assert!(resolve("github:bad").is_err());
        assert!(resolve("").is_err());
        assert!(resolve("ftp://x").is_err());
        assert_eq!(resolve(" https://example.com/u.json ").unwrap(), "https://example.com/u.json");
    }

    #[test]
    fn manifests() {
        let gh = r#"{"tag_name":"v999.1.0","html_url":"https://github.com/x/y/releases/tag/v999.1.0","body":"修复若干问题"}"#;
        match parse_manifest(gh).unwrap() {
            Outcome::Available { version, url, notes } => {
                assert_eq!(version, "999.1.0");
                assert!(url.contains("releases"));
                assert_eq!(notes, "修复若干问题");
            }
            o => panic!("{o:?}"),
        }
        let simple = format!(r#"{{"version":"{CURRENT}","url":"https://e.com"}}"#);
        assert_eq!(parse_manifest(&simple).unwrap(), Outcome::UpToDate { latest: CURRENT.into() });
        assert!(parse_manifest("not json").is_err());
        assert!(parse_manifest(r#"{"name":"x"}"#).is_err());
    }

    /// 起一个本地 HTTP 服务，走一遍真实的 curl 请求。
    #[test]
    fn check_against_local_server() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let th = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut req = [0u8; 2048];
            let n = s.read(&mut req).unwrap();
            let req = String::from_utf8_lossy(&req[..n]).to_string();
            let body = r#"{"version":"999.0.0","url":"https://example.com/dl","notes":"新版本"}"#;
            write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            req
        });
        let r = check(&format!("http://127.0.0.1:{port}/latest.json")).unwrap();
        let req = th.join().unwrap();
        assert!(matches!(r, Outcome::Available { ref version, .. } if version == "999.0.0"), "{r:?}");
        assert!(req.contains("User-Agent: LatRelay-update-check/"), "{req}");
        // 请求里不应带设备名等本机信息
        assert!(!req.contains(&crate::net::default_device_name()));
    }
}
