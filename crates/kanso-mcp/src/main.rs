//! `kanso-mcp`：AI 工具以 stdio 启动的转发程序（architecture §16.1）。
//!
//! 连上正在运行的 Kanso 的本机通道，先发一行握手（令牌、控制终端），之后在 stdin/stdout 与
//! 本机通道之间双向转发字节，**不理解 MCP**。连不上时区分"Kanso 未运行"与"MCP 开关关闭"，
//! 对客户端的第一条请求回一个 JSON-RPC 错误后退出（spec/mcp.md §1）。
//!
//! 本程序不读数据库、钥匙串、私钥，也不发起任何网络连接（spec/mcp.md §8）。

use std::process::ExitCode;

#[cfg(any(unix, windows))]
use kanso_mcp::jsonrpc::{
    self, CODE_INVALID_TOKEN, CODE_MCP_DISABLED, CODE_NOT_RUNNING, MSG_DISABLED as DISABLED,
    MSG_NOT_RUNNING as NOT_RUNNING, SERVER_ERROR,
};
#[cfg(any(unix, windows))]
use std::io::{self, BufRead, Read, Write};

#[cfg(windows)]
mod windows_relay;

/// 把 `from` 的数据原样转给 `to`，读到多少写多少并立即 flush，直到 `from` 结束。
///
/// 不能换成 `io::copy`：标准库在 Linux 上会把 fd 到 fd 的拷贝改用 `splice` 等内核拷贝，
/// 从 Unix socket 到 stdout 管道时不会读到一部分就返回，App 回的 initialize 响应会一直卡在这里，
/// AI 工具永远等不到回复（Linux CI 上 `end_to_end_with_real_server` 因此挂住）。
/// MCP 是一问一答的交互协议，每读到一块都必须马上送达。
#[cfg(any(unix, windows))]
fn pump(from: &mut impl Read, to: &mut impl Write) -> io::Result<()> {
    let mut buf = [0u8; 8192];
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => return to.flush(),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        to.write_all(&buf[..n])?;
        to.flush()?;
    }
}

/// 读到客户端第一条带 id 的请求，回一个错误后退出。客户端会把消息显示给用户或 AI。
#[cfg(any(unix, windows))]
fn reply_error(stable_code: &str, message: &str) -> ExitCode {
    // 正常情况下第一行就是 initialize。
    const MAX_LINES_BEFORE_REQUEST: usize = 16;
    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();
    for _ in 0..MAX_LINES_BEFORE_REQUEST {
        let Some(Ok(line)) = lines.next() else { break };
        if let Some(id) = jsonrpc::request_id(&line) {
            let reply = jsonrpc::error_response(&id, SERVER_ERROR, stable_code, message);
            let mut stdout = io::stdout().lock();
            let _ = stdout.write_all(reply.as_bytes());
            let _ = stdout.flush();
            break;
        }
    }
    eprintln!("kanso-mcp: {message}");
    ExitCode::FAILURE
}

#[cfg(unix)]
mod unix {
    #[cfg(target_os = "macos")]
    use std::ffi::CStr;
    use std::io::{self, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    #[cfg(debug_assertions)]
    use std::path::PathBuf;
    use std::process::ExitCode;

    use kanso_mcp::paths::McpPaths;
    use kanso_mcp::{DIRECT_BUNDLE_ID, hello, token};

    use super::{
        CODE_INVALID_TOKEN, CODE_MCP_DISABLED, CODE_NOT_RUNNING, DISABLED, NOT_RUNNING, pump,
        reply_error,
    };

    pub fn main() -> ExitCode {
        let paths = match paths() {
            Ok(p) => p,
            Err(e) => {
                eprintln!("kanso-mcp: {e}");
                return reply_error(CODE_NOT_RUNNING, NOT_RUNNING);
            }
        };
        match UnixStream::connect(&paths.socket) {
            Ok(stream) => relay(stream, &paths.token),
            Err(_) if app_running(&paths.lock) => reply_error(CODE_MCP_DISABLED, DISABLED),
            Err(_) => reply_error(CODE_NOT_RUNNING, NOT_RUNNING),
        }
    }

    /// 产品构建只按 Direct 的 bundle id 推出路径。
    /// Debug 构建允许用 `KANSO_MCP_DIR` 指向测试用的目录，Release 构建忽略它：
    /// 能改写本程序环境变量的程序本来就能直接冒充客户端，这个开关不增加风险，但也没有理由留在正式版里。
    fn paths() -> io::Result<McpPaths> {
        #[cfg(debug_assertions)]
        if let Some(dir) = std::env::var_os("KANSO_MCP_DIR") {
            return Ok(McpPaths::in_dir(&PathBuf::from(dir), DIRECT_BUNDLE_ID));
        }
        McpPaths::for_bundle(DIRECT_BUNDLE_ID)
    }

    fn relay(mut stream: UnixStream, token_path: &Path) -> ExitCode {
        let token = match token::resolve_from_env(token_path) {
            Ok(token) => token,
            Err(e) => {
                // 不占用服务端握手连接槽，直接回复客户端明确错误。
                drop(stream);
                return reply_error(CODE_INVALID_TOKEN, &e.to_string());
            }
        };
        let (tty, tty_dev) = controlling_tty();
        let line = hello::encode(&token, tty.as_deref(), tty_dev);
        if stream.write_all(line.as_bytes()).is_err() {
            return reply_error(CODE_NOT_RUNNING, NOT_RUNNING);
        }
        let Ok(mut upstream) = stream.try_clone() else {
            return reply_error(CODE_NOT_RUNNING, NOT_RUNNING);
        };
        // stdin → socket 放在另一个线程；stdin 结束时半关闭写方向，让 App 知道客户端不会再发了。
        std::thread::spawn(move || {
            let _ = pump(&mut io::stdin().lock(), &mut upstream);
            let _ = upstream.shutdown(std::net::Shutdown::Write);
        });
        // socket → stdout。
        match pump(&mut stream, &mut io::stdout().lock()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        }
    }

    /// App 是否在运行：它从启动起就一直持有单实例锁（architecture §16.1）。
    /// 能拿到锁说明没有在运行；拿到后立即随文件关闭而释放，不改动任何文件。
    ///
    /// 用共享锁（`LOCK_SH`）探测：App 持有排他锁时共享锁照样 EWOULDBLOCK，判断不变；
    /// 多个转发程序同时探测互不冲突，只有探测期间 App 才可能短暂撞上（`LOCK_EX` 与共享锁互斥），
    /// 所以 App 侧 `start` 遇到 `Another` 时必须重新尝试加锁，不能把这次碰撞当作永久结果。
    #[allow(unsafe_code)]
    fn app_running(lock: &Path) -> bool {
        // 锁文件不存在（从没运行过）也视为未运行；不创建它。
        let Ok(file) = std::fs::File::open(lock) else {
            return false;
        };
        // SAFETY: `file` 持有有效的文件描述符，flock 只作用于它；文件在本函数结束时关闭，锁随之释放。
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
        rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK)
    }

    /// 本进程控制终端的设备路径（如 `/dev/ttys003`）与设备号；没有控制终端时都为 `None`。
    ///
    /// stdin/stdout 是与 AI 工具之间的管道，所以打开 `/dev/tty` 取控制终端，而不是看 stdin。
    /// 注意 `/dev/tty` 只是"当前控制终端"的别名：对它调 `ttyname` 得到的永远是字面的 `/dev/tty`，
    /// 与 App 里本地标签的 `/dev/ttysNNN` 不可能相等。所以必须取设备号（`st_rdev`）才能比对，
    /// 设备名则由设备号反查，只作为日志与旧版 App 的退路。
    fn controlling_tty() -> (Option<String>, Option<u64>) {
        use std::os::unix::fs::MetadataExt;
        // 带 O_NOCTTY：只是查询，不能让本进程因此获得控制终端。
        let Ok(tty) = std::fs::File::options()
            .read(true)
            .custom_flags(libc::O_NOCTTY)
            .open("/dev/tty")
        else {
            return (None, None);
        };
        // fstat 打开的 `/dev/tty` 得到的是真实终端的设备号，不是别名本身的。
        let Ok(meta) = tty.metadata() else {
            return (None, None);
        };
        let dev = meta.rdev();
        (device_path(dev), Some(dev))
    }

    /// 由终端设备号反查 `/dev/<name>` 路径。只在 macOS 上实现：Linux 的 `/dev/pts/N` 没有对应的反查接口，
    /// 不发 `tty`，App 只按设备号比较即可。
    #[cfg(target_os = "macos")]
    #[allow(unsafe_code)]
    fn device_path(dev: u64) -> Option<String> {
        let dev = libc::dev_t::try_from(dev).ok()?;
        // SAFETY: devname 返回指向静态缓冲区的指针或 NULL；本程序此刻只有主线程调用它，
        // 下面立即复制出来，不保留指针。
        let name = unsafe { libc::devname(dev, libc::S_IFCHR) };
        if name.is_null() {
            return None;
        }
        // SAFETY: 非空时指向以 NUL 结尾的字符串。
        let name = unsafe { CStr::from_ptr(name) }.to_string_lossy();
        // 查不到时 devname 返回 "??" 或形如 "#C0x…" 的占位串，不是真实设备名。
        if name.is_empty() || name == "??" || name.starts_with('#') {
            return None;
        }
        Some(format!("/dev/{name}"))
    }

    #[cfg(not(target_os = "macos"))]
    fn device_path(_dev: u64) -> Option<String> {
        None
    }
}

fn main() -> ExitCode {
    #[cfg(unix)]
    {
        unix::main()
    }
    #[cfg(windows)]
    {
        windows_relay::main()
    }
    #[cfg(not(any(unix, windows)))]
    {
        eprintln!("kanso-mcp: unsupported platform");
        ExitCode::FAILURE
    }
}
