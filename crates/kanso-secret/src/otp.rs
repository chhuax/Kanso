//! MFA 密钥的保护：加密后才写进 [`crate::SecretStore`]，解密必须由用户当场确认。

use kanso_types::message::Message;
use kanso_types::secret::SecretString;

use crate::SecretError;

/// 保护 MFA 密钥的能力；平台不支持时宿主不提供，对应功能整个隐藏。
pub trait OtpVault: Send + Sync + 'static {
    /// 加密，返回可以写进凭据存储的文本。Windows 上要用户确认，会阻塞到有结果。
    fn seal(&self, plain: &SecretString) -> Result<SecretString, SecretError>;

    /// 准备一次解密；`reason` 显示在系统的验证框里。此时还不弹框。
    fn request(&self, sealed: SecretString, reason: Message) -> Box<dyn OtpRequest>;

    /// 系统验证框是否显示 `reason`。不显示时，别人发起的登录要先由宿主自己说明是谁、登录哪里。
    fn shows_reason(&self) -> bool;
}

/// 一次等待用户确认的解密。
pub trait OtpRequest: Send + Sync {
    /// 弹出系统验证框并阻塞到有结果。用户拒绝或被取消返回 [`SecretError::AccessDenied`]。
    fn wait(&self) -> Result<SecretString, SecretError>;

    /// 关闭验证框，让 `wait` 尽快返回。可以在任意线程调用，重复调用无害。
    fn cancel(&self);
}
