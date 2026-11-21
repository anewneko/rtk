//! 過濾結果的不變式檢查（只在測試時編譯；`mod.rs` 以 `#[cfg(test)]` 宣告）。
//!
//! **骨架階段（WP-2S）**：`check_invariants` 一律回傳空的（沒有違反）。實作由 WP-2D 負責，
//! 介面依計畫書第 5.5 節凍結。`Violation` 的欄位不在凍結範圍內，WP-2D 可以調整。
//!
//! 實作要點（WP-2D，提案第 5 節第 3、4 條）：
//! - 白名單行（含 `ERROR`、`FAILURE`、`Exception`、`Caused by:`、`BUILD FAILED`）只能以三種
//!   允許的方式減少：重複行合併並標示次數、已知說明樣板、超過上限的 `+N more` 標記。
//! - 每個保留的例外，`Caused by:` 鏈完整；原文每一種根因例外類型至少出現一次；
//!   每處省略都有標記。
//! - `raw` 要用執行器實際交給過濾器的形式（stdout 後接 stderr，見 G13）。
//! - 刻意不重用 WP-2A 的解析程式，獨立實作。

/// 一筆不變式違反。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Violation {
    /// 違反的規則名稱
    pub rule: &'static str,
    /// 可讀的說明（哪一行、缺了什麼）
    pub detail: String,
}

/// 比對原文與過濾結果，回傳所有違反。
///
/// 骨架：一律回傳空的。
pub(crate) fn check_invariants(_raw: &str, _filtered: &str) -> Vec<Violation> {
    Vec::new()
}

/// 有任何違反就 panic，並印出可讀的報告。
pub(crate) fn assert_invariants(raw: &str, filtered: &str) {
    let violations = check_invariants(raw, filtered);
    if !violations.is_empty() {
        let report = violations
            .iter()
            .map(|v| format!("- [{}] {}", v.rule, v.detail))
            .collect::<Vec<_>>()
            .join("\n");
        panic!("{} invariant violation(s):\n{}", violations.len(), report);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skeleton_reports_no_violations() {
        let raw =
            "java.lang.IllegalStateException: boom\n\tat com.example.lab.Foo.bar(Foo.java:10)\n";
        assert!(check_invariants(raw, "").is_empty());
        assert_invariants(raw, raw);
    }
}
