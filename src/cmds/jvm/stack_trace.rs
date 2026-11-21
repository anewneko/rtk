//! Java 例外 stack trace 折疊（`JavaStackTraceFolder`），Maven、Gradle、Spring log 共用。
//!
//! **骨架階段（WP-2S）**：所有函式都原樣回傳輸入，行為零變化。實作由 WP-2A 負責，
//! 介面依計畫書第 5.1 節凍結，改簽名或標記格式前要先問協調者。
//!
//! 實作要點（WP-2A）：
//! - 串流狀態機：標頭 → frames → `Caused by:`／`Suppressed:` → `... N more`。
//! - 省略標記格式（凍結）：`{縮排}… {n} frames omitted ({群組})`，例如
//!   `\t… 42 frames omitted (spring, tomcat)`。使用 Unicode `…`，與 RTK 的 `… +N more`
//!   一致，也和 Java 原生的 `... 42 more`（三個 ASCII 點）區分開。
//! - 群組名稱取自固定的前綴對照表：`spring`、`tomcat`、`hibernate`、`junit`、`jdk`、
//!   `cglib`、`other`。
//! - 最底層的 cause 永不截斷。
//! - 前綴處理：`mvnd` 的 `[module] ` 前綴、log 時間戳等由呼叫端剝除與加回，
//!   folder 只處理純 stack trace 文字。
//! - Gradle `exceptionFormat full`：frame 前綴是 `at app//…`，判斷套件前先去掉 `app//`。

// 骨架階段還沒有呼叫端；WP-3M／WP-3G 接入後移除。
#![allow(dead_code)]

/// 折疊選項。
#[derive(Debug, Clone, Copy)]
pub struct FoldOptions<'a> {
    /// 使用者套件前綴；空的話就用保守模式（只折疊已知框架前綴）
    pub user_packages: &'a [String],
    /// 單段 frame 的上限，超過就折疊中段；最底層的 cause 永不截斷
    pub max_frames_per_segment: usize,
}

/// 串流狀態機：一行一行餵入，回傳可以立即輸出的行。
pub struct StackTraceFolder<'a> {
    // WP-2A 實作時會讀取。
    opts: FoldOptions<'a>,
}

impl<'a> StackTraceFolder<'a> {
    pub fn new(opts: FoldOptions<'a>) -> Self {
        Self { opts }
    }

    /// 餵入一行，回傳可以立即輸出的行（零到多行）。
    /// 不屬於 stack trace 的行原樣、依序回傳。
    ///
    /// 骨架：原樣回傳這一行。
    pub fn feed_line(&mut self, line: &str) -> Vec<String> {
        vec![line.to_string()]
    }

    /// 輸入結束，回傳仍在緩衝中的行。
    ///
    /// 骨架：沒有緩衝，回傳空的。
    pub fn finish(&mut self) -> Vec<String> {
        Vec::new()
    }
}

/// 整段文字的便利函式。
///
/// 骨架：原樣回傳輸入（含結尾換行）。
pub fn fold_all(text: &str, _opts: &FoldOptions) -> String {
    text.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRACE: &str = "java.lang.IllegalStateException: boom\n\
\tat com.example.lab.Foo.bar(Foo.java:10)\n\
\tat org.springframework.Baz.qux(Baz.java:20)\n\
Caused by: java.lang.RuntimeException: root\n\
\t... 2 more\n";

    fn opts(pkgs: &[String]) -> FoldOptions<'_> {
        FoldOptions {
            user_packages: pkgs,
            max_frames_per_segment: 10,
        }
    }

    #[test]
    fn skeleton_fold_all_is_identity() {
        let pkgs = vec!["com.example.lab".to_string()];
        assert_eq!(fold_all(TRACE, &opts(&pkgs)), TRACE);
        assert_eq!(fold_all("", &opts(&[])), "");
    }

    #[test]
    fn skeleton_folder_streams_lines_unchanged() {
        let pkgs: Vec<String> = Vec::new();
        let mut folder = StackTraceFolder::new(opts(&pkgs));
        let mut out = Vec::new();
        for line in TRACE.lines() {
            out.extend(folder.feed_line(line));
        }
        out.extend(folder.finish());
        assert_eq!(out, TRACE.lines().collect::<Vec<_>>());
    }
}
