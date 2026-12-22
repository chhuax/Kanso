//! 本机持久化 MCP 令牌的读写与解析。
//!
//! 优先级（向后兼容）：
//! 1. 环境变量 `KANSO_MCP_TOKEN`（非空时优先使用）；
//! 2. Kanso 在本机 MCP 运行目录同步维护的 `0600` 令牌文件（`kanso.token`）。
//!
//! 两端共用此模块，确保路径、格式与权限规则一致，且绝不在错误信息中输出任何令牌明文。

use std::env::VarError;
use std::fmt;
#[cfg(not(windows))]
use std::fs::OpenOptions;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::TOKEN_ENV;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 解析客户端令牌失败的原因。展示文本不含任何令牌内容。
#[derive(Debug)]
pub enum TokenError {
    /// 未设置 `KANSO_MCP_TOKEN`（或为空），且本机令牌文件不存在或内容为空。
    Missing {
        /// 尝试回退读取的本机令牌文件路径。
        path: PathBuf,
    },
    /// 未设置 `KANSO_MCP_TOKEN`（或为空），读取本机令牌文件时遇到 I/O 错误。
    Io {
        /// 尝试回退读取的本机令牌文件路径。
        path: PathBuf,
        /// 底层错误。
        source: io::Error,
    },
    /// 环境变量 `KANSO_MCP_TOKEN` 不是合法 UTF-8。
    InvalidEnv,
}

impl fmt::Display for TokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TokenError::Missing { path } => write!(
                f,
                "Invalid or missing Kanso MCP token: {TOKEN_ENV} is not set and local token file {} was not found or is empty. Ask the user to enable MCP in Kanso Settings → MCP or set {TOKEN_ENV}.",
                path.display()
            ),
            TokenError::Io { path, source } => write!(
                f,
                "Invalid or missing Kanso MCP token: {TOKEN_ENV} is not set and failed to read local token file {}: {source}.",
                path.display()
            ),
            TokenError::InvalidEnv => write!(
                f,
                "Invalid or missing Kanso MCP token: {TOKEN_ENV} is not valid UTF-8."
            ),
        }
    }
}

impl std::error::Error for TokenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            TokenError::Io { source, .. } => Some(source),
            TokenError::Missing { .. } | TokenError::InvalidEnv => None,
        }
    }
}

/// 按当前进程环境变量 `KANSO_MCP_TOKEN` 与本机令牌文件解析客户端令牌。
pub fn resolve_from_env(token_path: &Path) -> Result<String, TokenError> {
    match std::env::var(TOKEN_ENV) {
        Ok(value) => resolve(Some(&value), token_path),
        Err(VarError::NotPresent) => resolve(None, token_path),
        Err(VarError::NotUnicode(_)) => Err(TokenError::InvalidEnv),
    }
}

/// 按给定的环境变量值与本机令牌文件路径解析客户端令牌。
///
/// `env_token` 非空时直接返回；为 `None` 或空字符串时回退读取 `token_path`（去掉首尾空白）。
pub fn resolve(env_token: Option<&str>, token_path: &Path) -> Result<String, TokenError> {
    if let Some(token) = env_token
        && !token.is_empty()
    {
        return Ok(token.to_owned());
    }
    match fs::read_to_string(token_path) {
        Ok(content) => {
            let trimmed = content.trim();
            if trimmed.is_empty() {
                Err(TokenError::Missing {
                    path: token_path.to_path_buf(),
                })
            } else {
                Ok(trimmed.to_owned())
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(TokenError::Missing {
            path: token_path.to_path_buf(),
        }),
        Err(source) => Err(TokenError::Io {
            path: token_path.to_path_buf(),
            source,
        }),
    }
}

/// 原子地把当前令牌写入本机文件（Unix 上确保目录 `0700`、文件 `0600`；Windows 上使用仅当前用户 SID 的保护型 DACL）。
///
/// 先写同目录临时文件再改名替换，避免并发启动的 `kanso-mcp` 读到半截内容。
pub fn write_file(token_path: &Path, token: &str) -> io::Result<()> {
    let parent = token_path
        .parent()
        .ok_or_else(|| io::Error::other("token path has no parent directory"))?;
    ensure_dir(parent)?;

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".kanso.token.{}.{seq}.tmp", std::process::id()));
    let write_res = (|| -> io::Result<()> {
        let mut file = create_restricted_file(&tmp_path)?;
        file.write_all(token.as_bytes())?;
        file.write_all(b"\n")?;
        file.flush()?;
        drop(file);
        fs::rename(&tmp_path, token_path)
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

/// 清理本机令牌文件；文件已不存在时忽略。
pub fn remove_file(token_path: &Path) {
    let _ = fs::remove_file(token_path);
}

fn create_restricted_file(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        Ok(file)
    }
    #[cfg(windows)]
    {
        crate::windows::create_restricted_file(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        OpenOptions::new().write(true).create_new(true).open(path)
    }
}

fn ensure_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
    }
    #[cfg(windows)]
    {
        crate::windows::create_restricted_dir(dir)
    }
    #[cfg(not(any(unix, windows)))]
    {
        fs::create_dir_all(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_token_takes_precedence_over_local_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kanso.token");
        write_file(&path, "file-token").unwrap();

        let resolved = resolve(Some("env-token"), &path).unwrap();
        assert_eq!(resolved, "env-token");
    }

    #[test]
    fn falls_back_to_local_file_when_env_missing_or_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kanso.token");
        write_file(&path, "file-token-123").unwrap();

        assert_eq!(resolve(None, &path).unwrap(), "file-token-123");
        assert_eq!(resolve(Some(""), &path).unwrap(), "file-token-123");
    }

    #[test]
    fn errors_when_both_env_and_local_file_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kanso.token");

        for env_val in [None, Some("")] {
            let err = resolve(env_val, &path).unwrap_err();
            assert!(matches!(err, TokenError::Missing { .. }));
            let msg = err.to_string();
            assert!(msg.contains("Invalid or missing Kanso MCP token"), "{msg}");
            assert!(msg.contains(TOKEN_ENV), "{msg}");
        }
    }

    #[test]
    fn errors_when_local_file_is_empty_or_whitespace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kanso.token");
        fs::write(&path, "  \n\t\r\n").unwrap();

        let err = resolve(None, &path).unwrap_err();
        assert!(matches!(err, TokenError::Missing { .. }));
    }

    #[test]
    fn write_file_updates_atomically_and_remove_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("mcp");
        let path = nested.join("kanso.token");

        write_file(&path, "first-token").unwrap();
        assert_eq!(resolve(None, &path).unwrap(), "first-token");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
            let file_mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }

        write_file(&path, "second-token").unwrap();
        assert_eq!(resolve(None, &path).unwrap(), "second-token");

        remove_file(&path);
        assert!(!path.exists());
    }
}
