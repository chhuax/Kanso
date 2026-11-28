//! 显示设置在 GPUI 一侧的生效状态：终端 / 界面字体、字号、行距，以及"强制浅色 / 深色"。
//!
//! 设置模型（`kanso_gpui::app::settings`）改变后由外壳调用 [`apply`] 写进这里，
//! 终端元素、度量与各控件在绘制时读取。放成全局状态是为了不改动既有的 `base_font()` / `measure()` 调用点，
//! 也让控件库里"跟随窗口外观"的那几行统一改成 [`window_appearance`]。

use std::sync::RwLock;
use std::sync::atomic::{AtomicU8, Ordering};

use gpui::{Font, FontFallbacks, FontFeatures, FontStyle, FontWeight, Window, WindowAppearance};
use kanso_gpui::app::i18n::{self, LanguageSetting};
use kanso_gpui::app::settings::{DisplaySettings, ThemeMode};
use kanso_gpui::widgets::style::Appearance;

/// 界面字体的缺省值（Windows 11 自带，中文显示正常）。
#[cfg(windows)]
pub(crate) const DEFAULT_UI_FONT: &str = "Microsoft YaHei UI";
/// 终端字体的缺省值。
#[cfg(windows)]
const DEFAULT_TERMINAL_FONT: &str = "Cascadia Mono";
/// Linux 使用发行版提供的字体，不内置字体文件。
#[cfg(target_os = "linux")]
pub(crate) const DEFAULT_UI_FONT: &str = "DejaVu Sans";
#[cfg(target_os = "linux")]
const DEFAULT_TERMINAL_FONT: &str = "DejaVu Sans Mono";
/// macOS 使用系统字体与 Menlo。
#[cfg(target_os = "macos")]
pub(crate) const DEFAULT_UI_FONT: &str = ".SystemUIFont";
#[cfg(target_os = "macos")]
const DEFAULT_TERMINAL_FONT: &str = "Menlo";

struct State {
    term_family: String,
    nerd: Option<String>,
    term_size: f32,
    line_height: f32,
    ui_family: String,
    ui_size: f32,
    /// 最低对比度保护的目标比值；关闭为 `None`。
    min_contrast: Option<f64>,
}

static STATE: RwLock<State> = RwLock::new(State {
    term_family: String::new(),
    nerd: None,
    term_size: DisplaySettings::DEFAULT_FONT_SIZE as f32,
    line_height: 1.2,
    ui_family: String::new(),
    ui_size: DisplaySettings::DEFAULT_UI_FONT_SIZE as f32,
    min_contrast: None,
});

/// 0 跟随系统，1 强制浅色，2 强制深色。
static FORCED: AtomicU8 = AtomicU8::new(0);

/// 写入最新设置。`nerd` 是用于图标回退的已安装 Nerd Font（没有为 `None`）。
pub(crate) fn apply(display: &DisplaySettings, mode: ThemeMode, nerd: Option<String>) {
    FORCED.store(
        match mode {
            ThemeMode::System => 0,
            ThemeMode::Light => 1,
            ThemeMode::Dark => 2,
        },
        Ordering::Relaxed,
    );
    let mut s = STATE.write().unwrap_or_else(|e| e.into_inner());
    s.term_family = display.font_family.trim().to_owned();
    s.nerd = nerd;
    s.term_size = display.font_size as f32;
    s.line_height = display.line_height as f32;
    s.ui_family = display.ui_font_family.trim().to_owned();
    s.ui_size = display.ui_font_size as f32;
    s.min_contrast = (display.minimum_contrast_enabled && display.minimum_contrast_ratio > 1.0)
        .then_some(display.minimum_contrast_ratio);
}

fn read() -> std::sync::RwLockReadGuard<'static, State> {
    STATE.read().unwrap_or_else(|e| e.into_inner())
}

/// 终端字号（逻辑像素）。
pub(crate) fn terminal_font_size() -> f32 {
    read().term_size
}

/// 最低对比度保护的目标比值；关闭时为 `None`（terminal.md §15）。
pub(crate) fn min_contrast() -> Option<f64> {
    read().min_contrast
}

/// 行距倍数。
pub(crate) fn line_height() -> f32 {
    read().line_height
}

/// 界面字体族。
pub(crate) fn ui_font_family() -> String {
    let s = read();
    if s.ui_family.is_empty() {
        DEFAULT_UI_FONT.to_owned()
    } else {
        s.ui_family.clone()
    }
}

/// 界面字号。
pub(crate) fn ui_font_size() -> f32 {
    read().ui_size
}

/// 终端字体：用户指定的族优先，缺字形时回退到已安装的 Nerd Font 和平台字体。
pub(crate) fn terminal_font() -> Font {
    let s = read();
    let mut fallbacks: Vec<String> = Vec::new();
    if let Some(n) = &s.nerd
        && *n != s.term_family
    {
        fallbacks.push(n.clone());
    }
    let family = if s.term_family.is_empty() {
        DEFAULT_TERMINAL_FONT.to_owned()
    } else {
        fallbacks.push(DEFAULT_TERMINAL_FONT.to_owned());
        s.term_family.clone()
    };
    #[cfg(windows)]
    let platform_fonts = ["Consolas", "Microsoft YaHei UI", "Segoe UI Symbol"];
    #[cfg(target_os = "linux")]
    let platform_fonts = [
        "DejaVu Sans Mono",
        "Noto Sans CJK SC",
        "Noto Sans Symbols 2",
    ];
    // 不显式列出 "PingFang SC"：macOS 存在 PingFangUI.ttc 与 PingFang.ttc 两份字形表不同
    // 但 PostScript 名同为 PingFangSC-Regular 的字体，显式指定会命中 PingFangUI.ttc，
    // 与其他文本走系统默认回退命中的 PingFang.ttc 在 GPUI 按 PostScript 名缓存时碰撞导致中文错字。
    #[cfg(target_os = "macos")]
    let platform_fonts = ["SF Mono", "Menlo", "Apple Symbols"];
    fallbacks.extend(platform_fonts.into_iter().map(str::to_owned));
    Font {
        family: family.into(),
        features: FontFeatures::default(),
        fallbacks: Some(FontFallbacks::from_fonts(fallbacks)),
        weight: FontWeight::NORMAL,
        style: FontStyle::Normal,
    }
}

/// 系统当前是否深色（不看用户的强制选择）。
pub(crate) fn system_is_dark(window: &Window) -> bool {
    !matches!(
        window.appearance(),
        WindowAppearance::Light | WindowAppearance::VibrantLight
    )
}

/// 当前生效的外观：用户强制了浅色 / 深色就用它，否则跟随窗口（系统）外观。
pub(crate) fn window_appearance(window: &Window) -> Appearance {
    match FORCED.load(Ordering::Relaxed) {
        1 => Appearance::Light,
        2 => Appearance::Dark,
        _ if system_is_dark(window) => Appearance::Dark,
        _ => Appearance::Light,
    }
}

/// 当前生效的外观是否深色。
pub(crate) fn effective_dark(window: &Window) -> bool {
    window_appearance(window) == Appearance::Dark
}

/// 系统的界面语言偏好（BCP 47，按偏好顺序，如 `zh-CN`、`en-US`）；取不到返回空。
/// 语言设置选“跟随系统”时交给 `LanguageSetting::resolve`。
#[cfg(windows)]
#[allow(unsafe_code)] // Win32 语言列表 API；缓冲区由本函数分配并限定长度。
pub(crate) fn system_languages() -> Vec<String> {
    use windows_sys::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};
    let mut count = 0u32;
    let mut len = 0u32;
    // 第一次只问需要多大的缓冲区。
    // SAFETY: 传入的指针都指向局部变量；缓冲区为空时 API 只写 `count` 与 `len`。
    let ok = unsafe {
        GetUserPreferredUILanguages(
            MUI_LANGUAGE_NAME,
            &mut count,
            std::ptr::null_mut(),
            &mut len,
        )
    };
    if ok == 0 || len == 0 {
        return Vec::new();
    }
    let mut buf = vec![0u16; len as usize];
    // SAFETY: `buf` 有 `len` 个 u16，API 写入不超过 `len`。
    let ok = unsafe {
        GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, buf.as_mut_ptr(), &mut len)
    };
    if ok == 0 {
        return Vec::new();
    }
    // 结果是以两个 0 结尾的多字符串（每个语言以 0 结尾）。
    buf.split(|c| *c == 0)
        .filter(|s| !s.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

/// macOS 上从 Finder / Launchpad 启动 `.app` 时通常没有 `LANG`/`LC_ALL`，
/// 优先读 CoreFoundation 的系统首选语言列表，取不到再回退 POSIX 环境变量。
#[cfg(target_os = "macos")]
#[allow(unsafe_code)] // CoreFoundation 只有 C 接口；所有权由 CFArray::wrap_under_create_rule 托管。
pub(crate) fn system_languages() -> Vec<String> {
    use core_foundation::array::CFArray;
    use core_foundation::base::TCFType;
    use core_foundation::string::CFString;
    use core_foundation_sys::locale::CFLocaleCopyPreferredLanguages;

    // SAFETY: CFLocaleCopyPreferredLanguages 按 Create Rule 返回新建的 CFArray<CFString>，
    // 判空后立即交由 CFArray::wrap_under_create_rule 在离开作用域时自动释放。
    let raw = unsafe { CFLocaleCopyPreferredLanguages() };
    if !raw.is_null() {
        let langs: CFArray<CFString> = unsafe { CFArray::wrap_under_create_rule(raw) };
        let list: Vec<String> = langs
            .iter()
            .map(|s| s.to_string())
            .filter(|s| !s.trim().is_empty())
            .collect();
        if !list.is_empty() {
            return list;
        }
    }
    posix_system_languages()
}

/// Linux 等其他 Unix 平台按 POSIX 语言环境变量取界面语言。
#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) fn system_languages() -> Vec<String> {
    posix_system_languages()
}

/// 按 POSIX 语言环境变量取界面语言。
#[cfg(unix)]
fn posix_system_languages() -> Vec<String> {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(|key| std::env::var(key).ok())
        .find(|value| !value.trim().is_empty())
        .map(|value| value.split(':').filter_map(posix_locale).collect())
        .unwrap_or_default()
}

/// `zh_CN.UTF-8` → `zh-CN`；`C`、`POSIX` 与空值不算偏好。
#[cfg(unix)]
fn posix_locale(value: &str) -> Option<String> {
    let base = value.split(['.', '@']).next()?;
    let mut parts = base.split(['_', '-']);
    let language = parts.next()?.to_ascii_lowercase();
    if language.is_empty() || language == "c" || language == "posix" {
        return None;
    }
    let mut tag = language;
    if let Some(region) = parts.next().filter(|region| !region.is_empty()) {
        tag.push('-');
        tag.push_str(&region.to_ascii_uppercase());
    }
    Some(tag)
}

/// 按设置里的语言选项算出实际界面语言并写进全局。
pub(crate) fn apply_language(setting: LanguageSetting) {
    let system = system_languages();
    let refs: Vec<&str> = system.iter().map(String::as_str).collect();
    i18n::set_lang(setting.resolve(&refs));
}

/// 原生标题栏使用同一套外观色；只更新当前窗口，不改 Windows 全局主题。
#[cfg(windows)]
#[allow(unsafe_code)] // DWM 只有原生 API；句柄与参数生命周期由本函数限定。
pub(crate) fn apply_titlebar(window: &Window) {
    use kanso_gpui::widgets::style::color;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Graphics::Dwm::{
        DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute,
    };
    let handle = HasWindowHandle::window_handle(window).expect("GPUI 窗口持有原生句柄");
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        unreachable!("Windows 前端只使用 Win32 窗口");
    };
    let appearance = window_appearance(window);
    let colorref = |name| {
        let c = color(name, appearance);
        u32::from(c.r) | (u32::from(c.g) << 8) | (u32::from(c.b) << 16)
    };
    for (attribute, value) in [
        (
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            u32::from(appearance == Appearance::Dark),
        ),
        (DWMWA_CAPTION_COLOR, colorref("bg.sidebar")),
        (DWMWA_TEXT_COLOR, colorref("text.primary")),
    ] {
        // 句柄由当前 Window 借出，数值在调用期间有效；三个属性都接收 32 位值。
        let result = unsafe {
            DwmSetWindowAttribute(
                handle.hwnd.get() as _,
                attribute as _,
                (&value as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            )
        };
        if result < 0 {
            super::log(&format!(
                "标题栏外观更新失败：{attribute} HRESULT={result:#x}"
            ));
        }
    }
}

/// Linux / macOS 标题栏由系统或应用内透明标题栏负责。
#[cfg(not(windows))]
pub(crate) fn apply_titlebar(_window: &Window) {}

#[cfg(all(test, unix))]
mod tests {
    use super::posix_locale;

    #[test]
    fn posix_locale_becomes_bcp47() {
        assert_eq!(posix_locale("zh_CN.UTF-8").as_deref(), Some("zh-CN"));
        assert_eq!(posix_locale("en_US").as_deref(), Some("en-US"));
        assert_eq!(posix_locale("zh@euro").as_deref(), Some("zh"));
        assert_eq!(posix_locale("C"), None);
        assert_eq!(posix_locale("POSIX"), None);
        assert_eq!(posix_locale(""), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_terminal_font_omits_explicit_pingfang() {
        let font = super::terminal_font();
        let list = font.fallbacks.expect("应配置平台回退字体");
        assert!(
            !list
                .fallback_list()
                .iter()
                .any(|f| f.eq_ignore_ascii_case("PingFang SC")),
            "macOS 回退列表不应显式包含 PingFang SC，避免与 PingFang.ttc 同名碰撞"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_system_languages_returns_non_empty() {
        assert!(!super::system_languages().is_empty());
    }
}
