//! 通过当前用户的 procfs 识别桌面主进程，不依赖 ps 的输出格式。
use super::Process;
use crate::error::{err, Error, Result};
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
};

pub fn executable() -> Result<String> {
    // 优先使用发行包中的实际二进制，避免命中 PATH 内的同名 CLI。
    [
        "/usr/lib/chatgpt/ChatGPT",
        "/usr/lib/codex/Codex",
        "/opt/ChatGPT/ChatGPT",
        "/opt/Codex/Codex",
    ]
    .into_iter()
    .find(|path| {
        fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
    .map(String::from)
    .ok_or(Error::message("process.errors.codexNotFound"))
}

fn started(stat: &str) -> Option<[u32; 2]> {
    // comm 可含空格和右括号。跳过它后从第 3 字段数到第 22 字段 starttime。
    let ticks: u64 = stat
        .rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()?;
    Some([ticks as u32, (ticks >> 32) as u32])
}

fn desktop_name(exe: &Path) -> bool {
    matches!(
        exe.file_name().and_then(|x| x.to_str()),
        Some("ChatGPT" | "Codex")
    )
}

fn parse(pid: u32, exe: &Path, cmdline: &[u8], start: [u32; 2]) -> Option<Process> {
    if !desktop_name(exe) {
        return None;
    }
    // 内核以 NUL 分隔参数，保留 profile 路径中的空格。
    let args = std::str::from_utf8(cmdline)
        .ok()?
        .split_terminator('\0')
        .map(str::to_owned)
        .collect::<Vec<_>>();
    // Linux 版 ChatGPT 会把整个命令行写回 argv[0]，主进程的 CDP
    // 端口和子进程的 --type 都可能在这里。按长选项边界保留路径内空格。
    let args = if args.len() == 1 && args[0].contains(" --") {
        let mut parts = args[0].split(" --");
        let mut restored = vec![parts.next()?.to_owned()];
        for part in parts {
            match part.split_once(' ') {
                Some((name, value)) if !name.contains('=') => {
                    restored.push(format!("--{name}"));
                    restored.push(value.to_owned());
                }
                _ => restored.push(format!("--{part}")),
            }
        }
        restored
    } else {
        args
    };
    let mut process = super::desktop_process(pid, exe.to_str()?.into(), &args)?;
    process.started = Some(start);
    Some(process)
}

fn inspect(dir: &Path, uid: u32) -> Option<Process> {
    let pid = dir.file_name()?.to_str()?.parse().ok()?;
    if dir.metadata().ok()?.uid() != uid {
        return None;
    }
    let exe = fs::read_link(dir.join("exe")).ok()?;
    // 排除同名程序及 resources/codex 等辅助进程。
    if !desktop_name(&exe) || !exe.parent()?.join("resources/app.asar").is_file() {
        return None;
    }
    let start = started(&fs::read_to_string(dir.join("stat")).ok()?)?;
    parse(pid, &exe, &fs::read(dir.join("cmdline")).ok()?, start)
}

pub fn list() -> Result<Vec<Process>> {
    let uid = fs::metadata("/proc/self").map_err(err)?.uid();
    // 遍历期间退出的进程不影响其他实例的发现。
    Ok(fs::read_dir("/proc")
        .map_err(err)?
        .flatten()
        .filter_map(|entry| inspect(&entry.path(), uid))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    const APP: &str = "/usr/lib/chatgpt/ChatGPT";

    #[test]
    fn distinguishes_main_child_and_cli() {
        let main = parse(42, Path::new(APP), b"ChatGPT\0", [3, 0]).unwrap();
        assert_eq!(
            (main.profile, main.port, main.started),
            (None, None, Some([3, 0]))
        );
        assert!(parse(
            42,
            Path::new(APP),
            b"/usr/lib/chatgpt/ChatGPT --type=zygote --no-zygote-sandbox\0",
            [3, 0]
        )
        .is_none());
        assert!(parse(42, Path::new(APP), b"ChatGPT\0--type=renderer\0", [3, 0]).is_none());
        assert!(parse(
            42,
            Path::new("/usr/lib/chatgpt/resources/codex"),
            b"codex\0",
            [3, 0]
        )
        .is_none());
    }

    #[test]
    fn parses_rewritten_main_title() {
        let p = parse(42, Path::new(APP), b"/usr/lib/chatgpt/ChatGPT --remote-debugging-address=127.0.0.1 --remote-debugging-port=19334\0", [3,0]).unwrap();
        assert_eq!(p.port, Some(19334));
        assert_eq!(p.profile, None);
        let p = parse(
            43,
            Path::new(APP),
            b"ChatGPT --user-data-dir=/tmp/my profile --remote-debugging-port 19335\0",
            [4, 0],
        )
        .unwrap();
        assert_eq!(p.profile.as_deref(), Some("/tmp/my profile"));
        assert_eq!(p.port, Some(19335));
    }

    #[test]
    fn preserves_profile_and_port() {
        for args in [
            b"ChatGPT\0--user-data-dir=/tmp/my profile\0--remote-debugging-port=19334\0".as_slice(),
            b"ChatGPT\0--user-data-dir\0/tmp/my profile\0--remote-debugging-port\x0019334\0",
        ] {
            let p = parse(1, Path::new(APP), args, [1, 0]).unwrap();
            assert_eq!(p.profile.as_deref(), Some("/tmp/my profile"));
            assert_eq!(p.port, Some(19334));
        }
    }

    // 仅在已经登录图形桌面并运行默认实例的主机上显式执行。
    #[test]
    #[ignore = "requires a running Linux desktop instance"]
    fn detects_running_desktop() {
        let installed = executable().unwrap();
        let rows = list().unwrap();
        let mut daily = rows
            .iter()
            .filter(|p| p.executable == installed && p.profile.is_none());
        let main = daily.next().expect("desktop main process");
        assert!(daily.next().is_none());
        println!("Desktop PID {} CDP {:?}", main.pid, main.port);
    }

    #[test]
    fn identifies_reused_pids() {
        let stat = format!("42 (a) b) S {}4294967298 9", "0 ".repeat(18));
        assert_eq!(started(&stat), Some([2, 1]));
        assert_eq!(started("42 (a) S"), None);
    }
}
