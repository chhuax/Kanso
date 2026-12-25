//! Windows 的 [`OtpVault`]：用 Windows Hello 保护 MFA 密钥。
//!
//! 文档：<https://learn.microsoft.com/uwp/api/windows.security.credentials.keycredentialmanager>。
//!
//! Windows Hello 的密钥只能签名，不能加解密，而且每次签名都要用户当场确认。所以加密密钥取自
//! “对一段随机数的签名”：随机数随密文保存，解密时重新签一次。这要求同样的输入得到同样的签名，
//! 即 RSA PKCS#1 v1.5；微软文档写的却是带随机盐的 PSS，因此加密时先验证签名格式，不符就报错，
//! 不留下解不开的密文。
//!
//! 系统验证框里只有系统自己的文字，不能写明谁要登录哪台主机，见 [`OtpVault::shows_reason`]。

// 查找系统验证框并把它带到前面需要调用 Win32 API。
#![allow(unsafe_code)]

use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use kanso_types::message::Message;
use kanso_types::secret::SecretString;
use windows::Security::Credentials::{
    KeyCredential, KeyCredentialCreationOption, KeyCredentialManager, KeyCredentialStatus,
};
use windows::Security::Cryptography::Core::{
    AsymmetricAlgorithmNames, AsymmetricKeyAlgorithmProvider, CryptographicEngine,
    CryptographicKey, HashAlgorithmNames, HashAlgorithmProvider, SymmetricAlgorithmNames,
    SymmetricKeyAlgorithmProvider,
};
use windows::Security::Cryptography::CryptographicBuffer;
use windows::Storage::Streams::IBuffer;
use windows::core::{Array, HSTRING, RuntimeType};
use windows_future::{AsyncStatus, IAsyncOperation};
use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, SetForegroundWindow};
use windows_sys::w;

use crate::{OtpRequest, OtpVault, SecretError};

/// 保存的文本：`v1.<随机数>.<nonce>.<tag>.<密文>`，后四段为 base64。
const VERSION: &str = "v1";
const NONCE_LEN: u32 = 12;
const CHALLENGE_LEN: u32 = 32;
/// 查询验证框结果的间隔。
const POLL: Duration = Duration::from_millis(100);

fn other(e: windows::core::Error) -> SecretError {
    SecretError::Other {
        detail: format!("Windows Hello: {e}"),
    }
}

fn malformed() -> SecretError {
    SecretError::Other {
        detail: "malformed MFA key data".into(),
    }
}

/// 用 Windows Hello 保护 MFA 密钥。
pub struct WindowsHelloVault {
    name: HSTRING,
}

impl WindowsHelloVault {
    /// `name` 是 Windows Hello 密钥的名称，**发布后不能改**，否则已保存的 MFA 密钥解不开。
    /// 这台电脑没有设置 Windows Hello（PIN、指纹或人脸）时返回 `None`。
    pub fn new(name: &str) -> Option<Self> {
        // 界面线程是 STA，不能在上面等待 WinRT 的异步结果。
        let supported = thread::spawn(|| {
            KeyCredentialManager::IsSupportedAsync()
                .and_then(|op| op.get())
                .unwrap_or(false)
        })
        .join()
        .unwrap_or(false);
        supported.then(|| Self { name: name.into() })
    }
}

impl OtpVault for WindowsHelloVault {
    fn seal(&self, plain: &SecretString) -> Result<SecretString, SecretError> {
        let prompt = Prompt::default();
        let key = open_or_create(&self.name, &prompt)?;
        let challenge = CryptographicBuffer::GenerateRandom(CHALLENGE_LEN).map_err(other)?;
        let signature = sign(&key, &challenge, &prompt)?;
        if !is_deterministic(&key, &challenge, &signature).map_err(other)? {
            return Err(SecretError::Other {
                detail: "Windows Hello returned an unsupported signature format".into(),
            });
        }
        encrypt(&challenge, &signature, plain).map_err(other)
    }

    fn request(&self, sealed: SecretString, _reason: Message) -> Box<dyn OtpRequest> {
        Box::new(HelloRequest {
            name: self.name.clone(),
            sealed,
            prompt: Prompt::default(),
        })
    }

    fn shows_reason(&self) -> bool {
        false
    }
}

struct HelloRequest {
    name: HSTRING,
    sealed: SecretString,
    prompt: Prompt,
}

impl OtpRequest for HelloRequest {
    fn wait(&self) -> Result<SecretString, SecretError> {
        let sealed = Sealed::parse(self.sealed.expose()).ok_or_else(malformed)?;
        let opened = self
            .prompt
            .run(KeyCredentialManager::OpenAsync(&self.name).map_err(other)?)?;
        check(opened.Status().map_err(other)?)?;
        let key = opened.Credential().map_err(other)?;
        let signature = sign(&key, &sealed.challenge, &self.prompt)?;
        decrypt(&sealed, &signature)
    }

    fn cancel(&self) {
        self.prompt.cancel();
    }
}

/// 正在等待的系统操作；取消后不再开始新的操作。
#[derive(Default)]
struct Prompt(Mutex<PromptState>);

#[derive(Default)]
struct PromptState {
    cancelled: bool,
    cancel: Option<Box<dyn Fn() + Send>>,
}

impl Prompt {
    fn state(&self) -> std::sync::MutexGuard<'_, PromptState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn cancel(&self) {
        let mut state = self.state();
        state.cancelled = true;
        if let Some(cancel) = state.cancel.take() {
            cancel();
        }
    }

    /// 等到有结果。验证框会出现在其他窗口后面（Windows 的已知问题，Chromium 也这样处理），
    /// 所以等待期间找到它并带到前面。
    fn run<T: RuntimeType + 'static>(&self, op: IAsyncOperation<T>) -> Result<T, SecretError> {
        {
            let mut state = self.state();
            let handle = op.clone();
            if state.cancelled {
                let _ = handle.Cancel();
                return Err(SecretError::AccessDenied);
            }
            state.cancel = Some(Box::new(move || {
                let _ = handle.Cancel();
            }));
        }
        let mut raised = false;
        while op.Status().map_err(other)? == AsyncStatus::Started {
            // 系统不一定会响应取消；调用方已经放弃，不再等它。
            if self.state().cancelled {
                return Err(SecretError::AccessDenied);
            }
            raised = raised || raise_dialog();
            thread::sleep(POLL);
        }
        let mut state = self.state();
        state.cancel = None;
        if state.cancelled {
            return Err(SecretError::AccessDenied);
        }
        op.GetResults().map_err(other)
    }
}

/// 把系统验证框带到前面；还没有出现时返回 `false`。
fn raise_dialog() -> bool {
    // SAFETY: 类名是以 0 结尾的静态字符串，标题允许为空；返回的句柄只传给 SetForegroundWindow，
    // 窗口已经关闭时它只是失败。
    unsafe {
        let hwnd = FindWindowW(w!("Credential Dialog Xaml Host"), std::ptr::null());
        !hwnd.is_null() && SetForegroundWindow(hwnd) != 0
    }
}

fn check(status: KeyCredentialStatus) -> Result<(), SecretError> {
    match status {
        KeyCredentialStatus::Success => Ok(()),
        KeyCredentialStatus::UserCanceled | KeyCredentialStatus::UserPrefersPassword => {
            Err(SecretError::AccessDenied)
        }
        KeyCredentialStatus::SecurityDeviceLocked => Err(SecretError::Unavailable {
            detail: "Windows Hello is locked".into(),
        }),
        // 例如用户重置过 PIN，原来的密钥已经不在了。
        KeyCredentialStatus::NotFound => Err(SecretError::Other {
            detail: "Windows Hello key not found".into(),
        }),
        s => Err(SecretError::Other {
            detail: format!("Windows Hello status {}", s.0),
        }),
    }
}

fn open_or_create(name: &HSTRING, prompt: &Prompt) -> Result<KeyCredential, SecretError> {
    let mut result = prompt.run(KeyCredentialManager::OpenAsync(name).map_err(other)?)?;
    if result.Status().map_err(other)? == KeyCredentialStatus::NotFound {
        // 不覆盖已有的密钥：其他会话的 MFA 密钥也靠它解密。
        let create = KeyCredentialManager::RequestCreateAsync(
            name,
            KeyCredentialCreationOption::FailIfExists,
        );
        result = prompt.run(create.map_err(other)?)?;
    }
    check(result.Status().map_err(other)?)?;
    result.Credential().map_err(other)
}

fn sign(key: &KeyCredential, data: &IBuffer, prompt: &Prompt) -> Result<IBuffer, SecretError> {
    let result = prompt.run(key.RequestSignAsync(data).map_err(other)?)?;
    check(result.Status().map_err(other)?)?;
    result.Result().map_err(other)
}

/// 签名是 PKCS#1 v1.5：同样的输入总是得到同样的结果。
fn is_deterministic(
    key: &KeyCredential,
    data: &IBuffer,
    signature: &IBuffer,
) -> windows::core::Result<bool> {
    let public = AsymmetricKeyAlgorithmProvider::OpenAlgorithm(
        &AsymmetricAlgorithmNames::RsaSignPkcs1Sha256()?,
    )?
    .ImportDefaultPublicKeyBlob(&key.RetrievePublicKeyWithDefaultBlobType()?)?;
    CryptographicEngine::VerifySignature(&public, data, signature)
}

struct Sealed {
    challenge: IBuffer,
    nonce: IBuffer,
    tag: IBuffer,
    data: IBuffer,
}

impl Sealed {
    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split('.');
        if parts.next()? != VERSION {
            return None;
        }
        let mut next =
            || CryptographicBuffer::DecodeFromBase64String(&HSTRING::from(parts.next()?)).ok();
        Some(Self {
            challenge: next()?,
            nonce: next()?,
            tag: next()?,
            data: next()?,
        })
    }
}

fn aes_key(signature: &IBuffer) -> windows::core::Result<CryptographicKey> {
    let hash = HashAlgorithmProvider::OpenAlgorithm(&HashAlgorithmNames::Sha256()?)?
        .HashData(signature)?;
    SymmetricKeyAlgorithmProvider::OpenAlgorithm(&SymmetricAlgorithmNames::AesGcm()?)?
        .CreateSymmetricKey(&hash)
}

fn encrypt(
    challenge: &IBuffer,
    signature: &IBuffer,
    plain: &SecretString,
) -> windows::core::Result<SecretString> {
    let nonce = CryptographicBuffer::GenerateRandom(NONCE_LEN)?;
    let data = CryptographicBuffer::CreateFromByteArray(plain.expose().as_bytes())?;
    let out = CryptographicEngine::EncryptAndAuthenticate(
        &aes_key(signature)?,
        &data,
        &nonce,
        None::<&IBuffer>,
    )?;
    let mut text = VERSION.to_owned();
    for part in [
        challenge,
        &nonce,
        &out.AuthenticationTag()?,
        &out.EncryptedData()?,
    ] {
        text.push('.');
        text.push_str(&CryptographicBuffer::EncodeToBase64String(part)?.to_string());
    }
    Ok(SecretString::new(text))
}

fn decrypt(sealed: &Sealed, signature: &IBuffer) -> Result<SecretString, SecretError> {
    let plain = CryptographicEngine::DecryptAndAuthenticate(
        &aes_key(signature).map_err(other)?,
        &sealed.data,
        &sealed.nonce,
        &sealed.tag,
        None::<&IBuffer>,
    )
    .map_err(other)?;
    let mut bytes = Array::<u8>::new();
    CryptographicBuffer::CopyToByteArray(&plain, &mut bytes).map_err(other)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| malformed())?;
    Ok(SecretString::new(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buffer(bytes: &[u8]) -> IBuffer {
        CryptographicBuffer::CreateFromByteArray(bytes).unwrap()
    }

    // 只测加解密：Windows Hello 会弹框，不能在自动测试里调用。
    #[test]
    fn sealed_key_opens_only_with_the_same_signature() {
        let plain = SecretString::new("JBSWY3DPEHPK3PXP");
        let text = encrypt(&buffer(&[7; 32]), &buffer(b"signature"), &plain).unwrap();
        assert!(!text.expose().contains(plain.expose()));

        let sealed = Sealed::parse(text.expose()).unwrap();
        let opened = decrypt(&sealed, &buffer(b"signature")).unwrap();
        assert_eq!(opened.expose(), plain.expose());
        assert!(decrypt(&sealed, &buffer(b"another")).is_err());
    }

    #[test]
    fn malformed_text_is_rejected() {
        for text in ["", "v1", "v1.AAAA.AAAA", "v2.AAAA.AAAA.AAAA.AAAA"] {
            assert!(Sealed::parse(text).is_none(), "{text}");
        }
    }

    #[test]
    fn cancelled_prompt_does_not_start_again() {
        let prompt = Prompt::default();
        prompt.cancel();
        let r = prompt.run(IAsyncOperation::ready(Ok(true)));
        assert!(matches!(r, Err(SecretError::AccessDenied)));
    }
}
