//! 使用者套件偵測：決定 stack trace 中哪些 frame 屬於使用者程式碼。
//!
//! **骨架階段（WP-2S）**：一律回傳 [`UserPackages::Unknown`]（保守模式）。實作由 WP-2B 負責，
//! 介面依計畫書第 5.2 節凍結。
//!
//! 實作要點（WP-2B，決策 D3）：
//! - 以自動推斷為主：`pom.xml` 的專案 `groupId`（沒有就用 `<parent>` 的），或
//!   `build.gradle(.kts)` 的 `group`。用 regex，不引入 XML crate；只讀工作目錄最上層的檔案。
//! - 全域 `config.toml` 的 `[jvm] user_packages` 只當備援。

// 骨架階段還沒有呼叫端；WP-3M／WP-3G 接入後移除。
#![allow(dead_code)]

use std::path::Path;

/// 使用者套件前綴的來源。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserPackages {
    /// `config.toml` 的 `[jvm] user_packages`
    Configured(Vec<String>),
    /// `pom.xml` 的 `groupId`／`build.gradle` 的 `group`
    Inferred(Vec<String>),
    /// 推斷不出來，退回保守模式
    Unknown,
}

/// 偵測 `cwd` 這個專案的使用者套件前綴。
///
/// 骨架：一律回傳 [`UserPackages::Unknown`]。
pub fn detect_user_packages(_cwd: &Path) -> UserPackages {
    UserPackages::Unknown
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skeleton_detect_returns_unknown() {
        assert_eq!(detect_user_packages(Path::new(".")), UserPackages::Unknown);
    }
}
