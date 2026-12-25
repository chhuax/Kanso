//! 基于时间的一次性验证码（TOTP，RFC 6238），以及识别服务器是不是在要它。

use data_encoding::BASE32_NOPAD;
use hmac::{Hmac, KeyInit, Mac};
use kanso_ssh::KbdRound;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Algorithm {
    Sha1,
    Sha256,
    Sha512,
}

/// 解析好的 MFA 密钥。
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct OtpKey {
    secret: Vec<u8>,
    algorithm: Algorithm,
    digits: u32,
    /// 验证码的有效期（秒）。
    pub period: u64,
}

impl OtpKey {
    /// 接受 base32 密钥（忽略空格、短横线和大小写）或 `otpauth://totp/` 链接；其他内容返回 `None`。
    pub fn parse(text: &str) -> Option<OtpKey> {
        let text = text.trim();
        let mut key = OtpKey {
            secret: Vec::new(),
            algorithm: Algorithm::Sha1,
            digits: 6,
            period: 30,
        };
        let is_uri = text
            .get(..10)
            .is_some_and(|p| p.eq_ignore_ascii_case("otpauth://"));
        if !is_uri {
            key.secret = base32(text)?;
            return Some(key);
        }
        let (kind, query) = text[10..].split_once('?')?;
        if !kind.split('/').next()?.eq_ignore_ascii_case("totp") {
            return None;
        }
        for (name, value) in query.split('&').filter_map(|p| p.split_once('=')) {
            match name.to_ascii_lowercase().as_str() {
                "secret" => key.secret = base32(&value.replace("%3D", "").replace("%3d", ""))?,
                "algorithm" => {
                    key.algorithm = match value.to_ascii_uppercase().as_str() {
                        "SHA1" => Algorithm::Sha1,
                        "SHA256" => Algorithm::Sha256,
                        "SHA512" => Algorithm::Sha512,
                        _ => return None,
                    }
                }
                "digits" => key.digits = value.parse().ok().filter(|d| (6..=8).contains(d))?,
                "period" => key.period = value.parse().ok().filter(|p| (1..=300).contains(p))?,
                _ => {}
            }
        }
        (!key.secret.is_empty()).then_some(key)
    }

    /// 某个时刻（Unix 秒）的验证码。
    pub fn code(&self, unix_secs: u64) -> String {
        let counter = (unix_secs / self.period).to_be_bytes();
        let mac = match self.algorithm {
            Algorithm::Sha1 => sign::<Hmac<sha1::Sha1>>(&self.secret, &counter),
            Algorithm::Sha256 => sign::<Hmac<sha2::Sha256>>(&self.secret, &counter),
            Algorithm::Sha512 => sign::<Hmac<sha2::Sha512>>(&self.secret, &counter),
        };
        let at = usize::from(mac[mac.len() - 1] & 0x0f);
        let word = [mac[at] & 0x7f, mac[at + 1], mac[at + 2], mac[at + 3]];
        let value = u32::from_be_bytes(word) % 10u32.pow(self.digits);
        format!("{value:0width$}", width = self.digits as usize)
    }
}

fn sign<M: Mac + KeyInit>(secret: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = <M as KeyInit>::new_from_slice(secret).expect("HMAC 接受任意长度的密钥");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn base32(text: &str) -> Option<Vec<u8>> {
    let clean: String = text
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '-' | '='))
        .collect::<String>()
        .to_ascii_uppercase();
    BASE32_NOPAD
        .decode(clean.as_bytes())
        .ok()
        .filter(|b| !b.is_empty())
}

/// 这一轮是否在要验证器生成的验证码：只有一个问题，且文字里明确提到验证码。
///
/// 宁可漏认（用户照旧手动输入），不能把验证码填进别的问题。短信和邮件验证码不是由密钥生成的，要排除。
pub(crate) fn asks_for_code(round: &KbdRound) -> bool {
    let [question] = round.questions.as_slice() else {
        return false;
    };
    let text = format!("{} {} {}", round.name, round.instruction, question.text).to_lowercase();
    let words: Vec<&str> = text.split(|c: char| !c.is_ascii_alphanumeric()).collect();
    if ["短信", "邮件", "邮箱"].iter().any(|w| text.contains(w))
        || words.iter().any(|w| matches!(*w, "sms" | "email"))
    {
        return false;
    }
    [
        "verification code",
        "authentication code",
        "authenticator",
        "one-time",
        "验证码",
        "动态码",
        "动态口令",
        "动态密码",
    ]
    .iter()
    .any(|w| text.contains(w))
        || words
            .iter()
            .any(|w| matches!(*w, "mfa" | "otp" | "totp" | "2fa"))
}

/// 这一轮里有没有在要账户密码（一次性密码、动态密码不算）。
pub(crate) fn asks_for_password(round: &KbdRound) -> bool {
    round.questions.iter().any(|q| {
        let text = q.text.to_lowercase();
        ["password", "passphrase", "密码", "口令"]
            .iter()
            .any(|w| text.contains(w))
            && !["one-time", "one time", "otp", "一次性", "动态"]
                .iter()
                .any(|w| text.contains(w))
    })
}

#[cfg(test)]
mod tests {
    use kanso_types::message::Endpoint;
    use kanso_types::prompt::KbdQuestion;

    use super::*;

    /// RFC 6238 附录 B 的测试向量。
    #[test]
    fn rfc6238_vectors() {
        let uri = |secret: &[u8], alg: &str| {
            let secret = BASE32_NOPAD.encode(secret);
            OtpKey::parse(&format!(
                "otpauth://totp/x?secret={secret}&algorithm={alg}&digits=8"
            ))
            .unwrap()
        };
        let digits =
            |n: usize| -> Vec<u8> { b"1234567890".iter().copied().cycle().take(n).collect() };
        let (s1, s256, s512) = (
            uri(&digits(20), "SHA1"),
            uri(&digits(32), "SHA256"),
            uri(&digits(64), "SHA512"),
        );
        for (time, a, b, c) in [
            (59, "94287082", "46119246", "90693936"),
            (1_111_111_109, "07081804", "68084774", "25091201"),
            (20_000_000_000, "65353130", "77737706", "47863826"),
        ] {
            assert_eq!(s1.code(time), a);
            assert_eq!(s256.code(time), b);
            assert_eq!(s512.code(time), c);
        }
    }

    #[test]
    fn parses_keys_and_links() {
        let plain = OtpKey::parse("JBSWY3DPEHPK3PXP").unwrap();
        assert!(plain == OtpKey::parse(" jbsw y3dp-ehpk 3pxp ").unwrap());
        assert!(
            plain == OtpKey::parse("otpauth://totp/A:b?secret=JBSWY3DPEHPK3PXP&issuer=A").unwrap()
        );
        assert_eq!(
            OtpKey::parse("otpauth://totp/x?secret=JBSWY3DPEHPK3PXP&period=60")
                .unwrap()
                .period,
            60
        );
        for bad in [
            "",
            "123456",
            "otpauth://hotp/x?secret=JBSWY3DPEHPK3PXP",
            "otpauth://totp/x?issuer=A",
            "otpauth://totp/x?secret=JBSWY3DPEHPK3PXP&period=0",
            "otpauth://totp/x?secret=JBSWY3DPEHPK3PXP&digits=99",
        ] {
            assert!(OtpKey::parse(bad).is_none(), "{bad}");
        }
    }

    fn round(instruction: &str, questions: &[&str]) -> KbdRound {
        KbdRound {
            endpoint: Endpoint {
                host: "h".into(),
                port: 22,
                via: Vec::new(),
            },
            user: "u".into(),
            name: String::new(),
            instruction: instruction.into(),
            preamble: Vec::new(),
            questions: questions
                .iter()
                .map(|q| KbdQuestion {
                    text: (*q).into(),
                    echo: false,
                })
                .collect(),
        }
    }

    #[test]
    fn tells_account_passwords_from_one_time_passwords() {
        for q in ["Password: ", "(u@h) Password:", "请输入密码："] {
            assert!(asks_for_password(&round("", &[q])), "{q}");
        }
        for q in [
            "One-time password: ",
            "OTP Password:",
            "动态密码：",
            "Code: ",
            "Passcode: ",
        ] {
            assert!(!asks_for_password(&round("", &[q])), "{q}");
        }
        assert!(asks_for_password(&round("", &["Code: ", "Password: "])));
    }

    #[test]
    fn recognizes_only_a_single_code_question() {
        for q in [
            "Verification code: ",
            "[MFA auth]: ",
            "One-time password: ",
            "请输入验证码：",
            "OTP:",
        ] {
            assert!(asks_for_code(&round("", &[q])), "{q}");
        }
        assert!(asks_for_code(&round("Please Enter MFA Code.", &["> "])));
        for q in [
            "Password: ",
            "Choose a host: ",
            "SMS verification code: ",
            "短信验证码：",
            "Desktop: ",
        ] {
            assert!(!asks_for_code(&round("", &[q])), "{q}");
        }
        assert!(!asks_for_code(&round("", &["Password: ", "OTP: "])));
    }
}
