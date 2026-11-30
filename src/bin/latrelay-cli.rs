//! Windows 命令行入口：`latrelay-cli.exe <子命令>`。
//!
//! 主程序 `LatRelay.exe` 是窗口程序（双击不弹黑框），cmd 启动它时不会等它结束，
//! 输出重定向也拿不到内容。这个小程序是控制台程序：把参数原样转给同目录下的主程序，
//! 继承本控制台的输入输出并等待它结束，返回同样的退出码。
//!
//! macOS / Linux 的主程序本身就是命令行程序，直接用 `latrelay <子命令>` 即可。

fn main() {
    #[cfg(windows)]
    {
        let exe = std::env::current_exe().expect("cannot locate own executable");
        let main = exe.with_file_name("LatRelay.exe");
        let status = std::process::Command::new(&main)
            .args(std::env::args_os().skip(1))
            .status()
            .unwrap_or_else(|e| {
                eprintln!("failed to start {}: {e}", main.display());
                std::process::exit(127);
            });
        std::process::exit(status.code().unwrap_or(1));
    }
    #[cfg(not(windows))]
    {
        eprintln!("This wrapper is only needed on Windows; run `latrelay <command>` directly.");
        std::process::exit(2);
    }
}
