//! macOS 的 [`OtpVault`]：Secure Enclave，实现在 `swift/otp.swift`。

// 本模块要调用 Swift 导出的 C 接口。
#![allow(unsafe_code)]

use std::ffi::{CString, c_char, c_void};

use kanso_types::message::Message;
use kanso_types::secret::SecretString;

use crate::SecretError;
use crate::otp::{OtpRequest, OtpVault};

unsafe extern "C" {
    fn kanso_otp_available() -> bool;
    fn kanso_otp_seal(input: *const u8, length: isize, out: *mut u8, capacity: isize) -> isize;
    fn kanso_otp_context_new() -> *mut c_void;
    fn kanso_otp_context_cancel(context: *mut c_void);
    fn kanso_otp_context_free(context: *mut c_void);
    fn kanso_otp_open(
        context: *mut c_void,
        input: *const u8,
        length: isize,
        reason: *const c_char,
        out: *mut u8,
        capacity: isize,
    ) -> isize;
}

/// 输出缓冲区大小：密钥或 `otpauth://` 链接只有几百字节，加密后也远小于它；放不下会报错。
const BUFFER: usize = 8192;
/// `kanso_otp_open` 表示用户拒绝的返回值。
const DENIED: isize = -2;

/// 基于 Secure Enclave 的 [`OtpVault`]。
pub struct SecureEnclaveVault {
    render: fn(&Message) -> String,
}

impl SecureEnclaveVault {
    /// 本机没有 Secure Enclave 时返回 `None`。`render` 把验证框里的说明翻译成界面语言。
    pub fn new(render: fn(&Message) -> String) -> Option<Self> {
        // SAFETY: 没有参数，只查询硬件能力。
        unsafe { kanso_otp_available() }.then_some(Self { render })
    }
}

impl OtpVault for SecureEnclaveVault {
    fn seal(&self, plain: &SecretString) -> Result<SecretString, SecretError> {
        let input = plain.expose().as_bytes();
        read(|out, capacity| {
            // SAFETY: 两个缓冲区在调用期间有效，长度与实际一致；对方不保留指针。
            unsafe { kanso_otp_seal(input.as_ptr(), input.len() as isize, out, capacity) }
        })
    }

    fn request(&self, sealed: SecretString, reason: Message) -> Box<dyn OtpRequest> {
        let reason = (self.render)(&reason).replace('\0', "");
        Box::new(Request {
            // SAFETY: 返回一个已保留的对象，由 `Drop` 释放一次。
            context: unsafe { kanso_otp_context_new() },
            sealed,
            reason: CString::new(reason).expect("已去掉 NUL"),
        })
    }

    fn shows_reason(&self) -> bool {
        true
    }
}

struct Request {
    context: *mut c_void,
    sealed: SecretString,
    reason: CString,
}

// SAFETY: `context` 是 LAContext，Apple 文档允许在任意线程使用并在另一线程 `invalidate`。
unsafe impl Send for Request {}
unsafe impl Sync for Request {}

impl OtpRequest for Request {
    fn wait(&self) -> Result<SecretString, SecretError> {
        let input = self.sealed.expose().as_bytes();
        read(|out, capacity| {
            // SAFETY: 各指针在调用期间有效；`context` 在 `Drop` 之前一直有效。
            unsafe {
                kanso_otp_open(
                    self.context,
                    input.as_ptr(),
                    input.len() as isize,
                    self.reason.as_ptr(),
                    out,
                    capacity,
                )
            }
        })
    }

    fn cancel(&self) {
        // SAFETY: 同上。
        unsafe { kanso_otp_context_cancel(self.context) }
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        // SAFETY: 与 `kanso_otp_context_new` 配对，只释放一次。
        unsafe { kanso_otp_context_free(self.context) }
    }
}

/// 调用 `f` 填充缓冲区并转成文本，用完清零。
fn read(f: impl FnOnce(*mut u8, isize) -> isize) -> Result<SecretString, SecretError> {
    let mut buf = vec![0u8; BUFFER];
    let n = f(buf.as_mut_ptr(), BUFFER as isize);
    let result = match n {
        DENIED => Err(SecretError::AccessDenied),
        n if n < 0 => Err(SecretError::Other {
            detail: "Secure Enclave operation failed".to_owned(),
        }),
        n => std::str::from_utf8(&buf[..n as usize])
            .map(SecretString::new)
            .map_err(|_| SecretError::Other {
                detail: "decrypted value is not valid UTF-8".to_owned(),
            }),
    };
    buf.fill(0);
    std::hint::black_box(&buf);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 加密不弹框；解密要用户确认，这里先取消，验证它不会放行。虚拟机没有 Secure Enclave 时跳过。
    #[test]
    fn seal_hides_the_key_and_cancelled_request_is_denied() {
        let Some(vault) = SecureEnclaveVault::new(|_| "test".to_owned()) else {
            return;
        };
        let plain = SecretString::new("JBSWY3DPEHPK3PXP");
        // 没设登录密码的机器无法创建这种密钥。
        let Ok(sealed) = vault.seal(&plain) else {
            return;
        };
        assert!(!sealed.expose().contains(plain.expose()));
        let request = vault.request(sealed, Message::UiPassword {});
        request.cancel();
        assert_eq!(request.wait(), Err(SecretError::AccessDenied));
    }
}
