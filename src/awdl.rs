//! macOS：LatRelay 运行期间关闭 AWDL（隔空投送 / 接力 / 随航用的点对点 Wi-Fi）。
//!
//! AWDL 会周期性切换 Wi-Fi 信道，这台 Mac 上表现为每 0.5 秒一次、最长约 70 ms 的卡顿，
//! 每次都会断音。`ifconfig awdl0 down` 需要管理员权限，系统也可能在需要时把它重新打开，
//! 所以这里不是只关一次，而是用 `osascript … with administrator privileges`（系统密码框）
//! 启动一个 root 守护循环（在 do shell script 的前台运行，osascript 会一直等到它结束；
//! 放到后台的话，提权执行结束时它会被一起结束）：
//!
//! - 每秒检查一次，AWDL 又打开了就再关掉（每次都写系统日志 `latrelay-awdl`）；
//! - LatRelay 进程没了、心跳文件超过 10 秒没更新（再等 3 秒复查一次，给睡眠唤醒时
//!   心跳线程留出追上的时间）、或出现停止文件，就退出；
//! - 退出时（包括被 TERM / INT / HUP）一定执行 `ifconfig awdl0 up` 恢复。
//!
//! 这样无论正常退出、崩溃还是被强杀，AWDL 都会恢复，不会一直关着。
//! 守护脚本是内联传给 root 的，只插入数字（PID）和经过严格字符检查的临时目录路径，
//! root 不会执行任何用户可写的脚本文件；心跳 / 停止文件放在本用户私有的临时目录里，
//! root 只读它们的修改时间、判断是否存在。

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

/// 守护进程的 `$0`，用来在 `ps` / `pgrep` 里认出它。
pub const GUARD_NAME: &str = "latrelay-awdl-guard";
const IFCONFIG: &str = "/sbin/ifconfig";

/// 从 `ifconfig awdl0` 的输出判断接口是否开着（flags 里有 UP）。
/// 不是 awdl0 的输出（没有这个接口）返回 None。
pub fn parse_up(ifconfig_out: &str) -> Option<bool> {
    let first = ifconfig_out.lines().next()?;
    if !first.starts_with("awdl0:") {
        return None;
    }
    let flags = first.split_once('<')?.1.split_once('>')?.0;
    Some(flags.split(',').any(|f| f == "UP"))
}

/// AWDL 当前是否开着；没有 awdl0 接口（或读不到）返回 None。不需要管理员权限。
pub fn is_up() -> Option<bool> {
    let out = Command::new(IFCONFIG).arg("awdl0").output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_up(&String::from_utf8_lossy(&out.stdout))
}

/// 一行 `ps -o args` 是不是守护进程本身（`/bin/sh -c trap … latrelay-awdl-guard`）。
/// 不能只看是否包含名字：任何命令行里提到这个名字的进程（比如正在执行 pgrep 的 shell）都会误中。
fn is_guard_args(args: &str) -> bool {
    let a = args.trim();
    a.starts_with("/bin/sh -c trap ") && a.ends_with(&format!(" {GUARD_NAME}"))
}

/// 守护进程是否在跑（root 进程的参数普通用户也能读到）。
pub fn guard_running() -> bool {
    Command::new("/bin/ps")
        .args(["-axww", "-o", "args="])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().any(is_guard_args))
        .unwrap_or(false)
}

/// 路径只允许这些字符，才能原样插进 root 执行的脚本里。
fn safe_path(p: &str) -> bool {
    !p.is_empty() && p.starts_with('/') && p.chars().all(|c| c.is_ascii_alphanumeric() || "/._-".contains(c))
}

/// 生成交给 `do shell script` 的命令（以 root 运行）。路径必须先通过 `safe_path`。
pub fn guard_command(pid: u32, alive: &str, stop: &str) -> Option<String> {
    if !safe_path(alive) || !safe_path(stop) {
        return None;
    }
    // 内层循环里只用双引号；外层用单引号包住交给 sh -c。
    let body = format!(
        "trap \"{IFCONFIG} awdl0 up; /bin/rm -f {stop}; /usr/bin/logger -t latrelay-awdl restored\" EXIT; \
         trap \"exit 0\" TERM INT HUP; \
         /usr/bin/logger -t latrelay-awdl start; n=0; \
         while kill -0 {pid} 2>/dev/null && [ ! -e {stop} ]; do \
         now=$(/bin/date +%s); hb=$(/usr/bin/stat -f %m {alive} 2>/dev/null || echo 0); \
         if [ $((now - hb)) -gt 10 ]; then /bin/sleep 3; \
         now=$(/bin/date +%s); hb=$(/usr/bin/stat -f %m {alive} 2>/dev/null || echo 0); \
         [ $((now - hb)) -gt 10 ] && break; fi; \
         if {IFCONFIG} awdl0 | /usr/bin/head -1 | /usr/bin/grep -q \"<UP\"; then \
         {IFCONFIG} awdl0 down; n=$((n+1)); /usr/bin/logger -t latrelay-awdl \"down $n\"; fi; \
         /bin/sleep 1; done"
    );
    // 前台运行：以管理员身份执行时，do shell script 返回后后台进程会被结束（实测），
    // 所以让 osascript 一直等着守护结束；成功与否由调用方看守护进程是否出现来判断。
    Some(format!("exec /bin/sh -c '{body}' {GUARD_NAME} >/dev/null 2>&1"))
}

/// 把字符串放进 AppleScript 字符串字面量。
fn applescript_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

pub enum StartError {
    /// 用户在密码框点了取消。
    Cancelled,
    Failed(String),
}

/// 运行中的守护。drop 时写停止文件，守护会在 1 秒内恢复 AWDL 并退出。
pub struct Guard {
    stop_flag: Arc<AtomicBool>,
    heartbeat: Option<JoinHandle<()>>,
    stop_path: PathBuf,
    alive_path: PathBuf,
    /// 一直等着守护结束的 osascript。
    osa: Option<std::process::Child>,
}

fn files() -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir();
    (dir.join("latrelay-awdl.alive"), dir.join("latrelay-awdl.stop"))
}

impl Guard {
    /// 弹出系统管理员密码框并启动守护。会阻塞到用户输完密码，请在后台线程里调用。
    pub fn start() -> Result<Guard, StartError> {
        let (alive, stop) = files();
        let (alive_s, stop_s) = (alive.to_string_lossy().into_owned(), stop.to_string_lossy().into_owned());
        let cmd = guard_command(std::process::id(), &alive_s, &stop_s).ok_or_else(|| {
            StartError::Failed(crate::i18n::tr("临时目录路径含有特殊字符，无法安全启动", "Temp directory path has unexpected characters").into())
        })?;
        let _ = std::fs::remove_file(&stop);
        let stop_flag = Arc::new(AtomicBool::new(false));
        // 先开始写心跳，守护第一次检查时文件就已经是新的
        let beat = |p: &PathBuf| {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            let _ = std::fs::write(p, now.to_string());
        };
        beat(&alive);
        let (sf, ap) = (stop_flag.clone(), alive.clone());
        let heartbeat = std::thread::Builder::new()
            .name("awdl-heartbeat".into())
            .spawn(move || {
                while !sf.load(Ordering::Relaxed) {
                    beat(&ap);
                    std::thread::sleep(Duration::from_secs(1));
                }
            })
            .ok();
        let script = format!(
            "do shell script {} with prompt {} with administrator privileges",
            applescript_str(&cmd),
            applescript_str(crate::i18n::tr(
                "LatRelay 要在运行期间关闭 AWDL（隔空投送 / 接力 / 随航），减少 Wi-Fi 周期性卡顿。退出 LatRelay 后会自动恢复。",
                "LatRelay wants to turn off AWDL (AirDrop / Handoff / Sidecar) while it runs, to reduce periodic Wi-Fi stalls. It is restored when LatRelay quits.",
            ))
        );
        let mut guard = Guard { stop_flag, heartbeat, stop_path: stop.clone(), alive_path: alive.clone(), osa: None };
        // 上一个守护还没退干净（它最多 1 秒就会看到停止文件），等它走，免得下面误判成功
        for _ in 0..30 {
            if !guard_running() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = std::fs::remove_file(&stop);
        let mut child = Command::new("/usr/bin/osascript")
            .args(["-e", &script])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| StartError::Failed(e.to_string()))?;
        // 用户可能在密码框前停很久，这里不设超时；守护进程出现即成功，osascript 先退出即失败/取消
        loop {
            if guard_running() {
                guard.osa = Some(child);
                return Ok(guard);
            }
            match child.try_wait() {
                Ok(Some(st)) => {
                    let mut err = String::new();
                    if let Some(mut e) = child.stderr.take() {
                        use std::io::Read;
                        let _ = e.read_to_string(&mut err);
                    }
                    let err = err.trim().to_string();
                    // guard 在这里 drop：停心跳、写停止文件（守护没起来，写了也无害）
                    drop(guard);
                    return Err(if err.contains("-128") {
                        StartError::Cancelled
                    } else if st.success() {
                        StartError::Failed(crate::i18n::tr("后台进程启动后立刻退出了", "The helper exited right after starting").into())
                    } else {
                        StartError::Failed(err)
                    });
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                Err(e) => return Err(StartError::Failed(e.to_string())),
            }
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.stop_path, b"stop");
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.heartbeat.take() {
            let _ = h.join();
        }
        // 心跳文件一删，守护下一轮也会判定超时退出（双保险）
        let _ = std::fs::remove_file(&self.alive_path);
        // 守护 1 秒内看到停止文件退出，osascript 随之返回；最多等 3 秒，不行就不管它
        // （守护照样会退出，osascript 也会跟着结束）
        if let Some(mut c) = self.osa.take() {
            for _ in 0..30 {
                if !matches!(c.try_wait(), Ok(None)) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_interface_flags() {
        let up = "awdl0: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500\n\tstatus: active\n";
        let down = "awdl0: flags=8822<BROADCAST,SMART,SIMPLEX,MULTICAST> mtu 1500\n\tstatus: inactive\n";
        assert_eq!(parse_up(up), Some(true));
        assert_eq!(parse_up(down), Some(false));
        assert_eq!(parse_up("ifconfig: interface awdl0 does not exist"), None);
        assert_eq!(parse_up(""), None);
    }

    #[test]
    fn guard_command_restores_and_rejects_unsafe_paths() {
        let c = guard_command(4242, "/var/folders/ab/x_y/T/latrelay-awdl.alive", "/var/folders/ab/x_y/T/latrelay-awdl.stop").unwrap();
        assert!(c.contains("kill -0 4242"));
        assert!(c.contains("trap \"/sbin/ifconfig awdl0 up;"));
        assert!(c.contains("exit 0\" TERM INT HUP"));
        assert!(c.starts_with("exec /bin/sh -c '"));
        assert!(c.ends_with(&format!("{GUARD_NAME} >/dev/null 2>&1")));
        // 内层不能有单引号，否则会提前结束 sh -c '…'
        let inner = c.split_once("sh -c '").unwrap().1.rsplit_once("' ").unwrap().0;
        assert!(!inner.contains('\''));
        for bad in ["/tmp/a b", "/tmp/a'b", "/tmp/a\"b", "/tmp/$(x)", "/tmp/a;b", "relative/p", "/tmp/a`b`"] {
            assert!(guard_command(1, bad, "/tmp/s").is_none(), "{bad}");
            assert!(guard_command(1, "/tmp/a", bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn recognises_only_the_guard_process() {
        let c = guard_command(42, "/tmp/a", "/tmp/s").unwrap();
        // ps 显示的是 sh 收到的参数：去掉外层的 exec 和单引号、重定向
        let shown = format!("/bin/sh -c {} {GUARD_NAME}", c.split_once("sh -c '").unwrap().1.rsplit_once("' ").unwrap().0);
        assert!(is_guard_args(&shown));
        assert!(!is_guard_args("/bin/zsh -c pgrep -lf latrelay-awdl-guard | head"));
        assert!(!is_guard_args("/usr/bin/pgrep -f latrelay-awdl-guard"));
    }

    #[test]
    fn guard_script_is_valid_sh() {
        let c = guard_command(4242, "/tmp/latrelay-awdl.alive", "/tmp/latrelay-awdl.stop").unwrap();
        // 外层命令和内层循环都只做语法检查（-n），不执行
        let st = Command::new("/bin/sh").args(["-n", "-c", &c]).status().unwrap();
        assert!(st.success());
        let inner = c.split_once("sh -c '").unwrap().1.rsplit_once("' ").unwrap().0;
        let st = Command::new("/bin/sh").args(["-n", "-c", inner]).status().unwrap();
        assert!(st.success());
    }

    /// 以普通用户身份跑真正的守护脚本，验证三种退出路径（停止文件 / 进程没了 / 心跳超时）
    /// 都会退出并执行恢复。普通用户的 ifconfig awdl0 down/up 会因权限失败，不改动系统。
    /// 会往系统日志写几条 latrelay-awdl，所以默认不跑：cargo test -- --ignored guard_exit
    #[test]
    #[ignore]
    fn guard_exit_paths_as_user() {
        let dir = std::env::temp_dir().join(format!("latrelay-awdl-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (alive, stop) = (dir.join("a"), dir.join("s"));
        let (a, s) = (alive.to_str().unwrap(), stop.to_str().unwrap());
        let beat = || std::fs::write(&alive, b"x").unwrap();
        let running = || guard_running();
        let wait_gone = |what: &str| {
            for _ in 0..70 {
                if !running() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            panic!("守护没有退出：{what}");
        };
        assert!(!running(), "已经有一个守护在跑，先停掉再测");
        let start = |pid: u32| {
            Command::new("/bin/sh").args(["-c", &guard_command(pid, a, s).unwrap()]).spawn().unwrap();
            std::thread::sleep(Duration::from_millis(500));
        };

        // 1. 停止文件
        let mut child = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        beat();
        start(child.id());
        assert!(running(), "守护没有起来");
        std::fs::write(&stop, b"stop").unwrap();
        wait_gone("停止文件");
        assert!(!stop.exists(), "退出时应删除停止文件（说明 EXIT trap 跑了）");

        // 2. 被看着的进程没了
        beat();
        start(child.id());
        assert!(running());
        child.kill().unwrap();
        let _ = child.wait();
        wait_gone("进程退出");

        // 3. 心跳过期但在宽限期内恢复（模拟睡眠唤醒：守护先醒，心跳线程稍后才写）：守护应继续运行
        let child2 = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        let set_old = || {
            let old = std::time::SystemTime::now() - Duration::from_secs(20);
            std::fs::File::options().write(true).open(&alive).unwrap().set_modified(old).unwrap();
        };
        set_old();
        start(child2.id());
        std::thread::sleep(Duration::from_millis(1000));
        beat();
        std::thread::sleep(Duration::from_millis(3500));
        assert!(running(), "心跳在宽限期内恢复了，守护不该退出");

        // 4. 心跳过期且一直没恢复：宽限期后退出
        set_old();
        wait_gone("心跳超时");
        let _ = Command::new("/bin/kill").arg(child2.id().to_string()).status();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 不提权地用 osascript 的 do shell script 启动守护，确认 osascript 返回后守护还活着。
    /// cargo test -- --ignored osascript_launch
    #[test]
    #[ignore]
    fn osascript_launch_survives_as_user() {
        let dir = std::env::temp_dir().join(format!("latrelay-awdl-osa-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (alive, stop) = (dir.join("a"), dir.join("s"));
        std::fs::write(&alive, b"x").unwrap();
        let mut child = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        let cmd = guard_command(child.id(), alive.to_str().unwrap(), stop.to_str().unwrap()).unwrap();
        let script = format!("do shell script {}", applescript_str(&cmd));
        let mut osa = Command::new("/usr/bin/osascript").args(["-e", &script]).spawn().unwrap();
        std::thread::sleep(Duration::from_secs(2));
        let running = guard_running();
        let still_waiting = matches!(osa.try_wait(), Ok(None));
        let _ = std::fs::write(&stop, b"stop");
        std::thread::sleep(Duration::from_millis(1500));
        let done = osa.try_wait().unwrap();
        let _ = child.kill();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(running, "守护没有起来");
        assert!(still_waiting, "osascript 应该一直等着守护");
        assert!(done.is_some_and(|s| s.success()), "停止后 osascript 应正常返回：{done:?}");
        assert!(!guard_running());
    }

    #[test]
    fn applescript_escapes_quotes_and_backslashes() {
        assert_eq!(applescript_str(r#"a "b" \c"#), r#""a \"b\" \\c""#);
    }
}
