//! 界面语言：中文 / English。
//!
//! 用法：译文就近写在调用处，`tr("连接", "Connect")` 返回 `&'static str`；
//! 带参数的用 `tf!("已连接 {} 台", "{} connected", n)`。语言是全局的，切换后下一帧生效。

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Language {
    /// 跟随系统
    Auto,
    Zh,
    /// 默认英文
    #[default]
    En,
}

static EN: AtomicBool = AtomicBool::new(true);

/// 系统语言是不是中文。
fn system_is_zh() -> bool {
    sys_locale::get_locale().is_some_and(|l| l.to_ascii_lowercase().starts_with("zh"))
}

pub fn set(lang: Language) {
    let en = match lang {
        Language::Auto => !system_is_zh(),
        Language::Zh => false,
        Language::En => true,
    };
    EN.store(en, Ordering::Relaxed);
}

#[inline]
pub fn is_en() -> bool {
    EN.load(Ordering::Relaxed)
}

#[inline]
pub fn tr(zh: &'static str, en: &'static str) -> &'static str {
    if is_en() { en } else { zh }
}

/// 带格式参数的翻译：`tf!("中文 {}", "English {}", x)`。
#[macro_export]
macro_rules! tf {
    ($zh:literal, $en:literal $(, $arg:expr)* $(,)?) => {
        if $crate::i18n::is_en() { format!($en $(, $arg)*) } else { format!($zh $(, $arg)*) }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch() {
        set(Language::En);
        assert_eq!(tr("连接", "Connect"), "Connect");
        assert_eq!(tf!("{} 台", "{} devices", 3), "3 devices");
        set(Language::Zh);
        assert_eq!(tr("连接", "Connect"), "连接");
        assert_eq!(tf!("{} 台", "{} devices", 3), "3 台");
    }
}
