//! Spring Boot 啟動 log 過濾器，stack trace 交給 [`StackTraceFolder`]。
//!
//! **骨架階段（WP-2S）**：所有函式都原樣回傳輸入，行為零變化。實作由 WP-4A 負責，
//! 介面依計畫書第 5.3 節凍結。
//!
//! 實作要點（WP-4A，提案第 4.3 節）：
//! - 連續重複的行合併並標示次數。
//! - `APPLICATION FAILED TO START` 的 `Description:`／`Action:` 完整保留。

// 骨架階段還沒有呼叫端；WP-4M／WP-4G 接入後移除。
#![allow(dead_code)]

use super::stack_trace::{FoldOptions, StackTraceFolder};

/// 判斷一行是不是 Spring Boot 的 log 行。
///
/// 骨架：一律回傳 `false`。
pub fn is_spring_log_line(_line: &str) -> bool {
    false
}

/// 串流過濾器：一行一行餵入，回傳可以立即輸出的行。
pub struct SpringLogFilter<'a> {
    folder: StackTraceFolder<'a>,
}

impl<'a> SpringLogFilter<'a> {
    pub fn new(opts: FoldOptions<'a>) -> Self {
        Self {
            folder: StackTraceFolder::new(opts),
        }
    }

    /// 餵入一行，回傳可以立即輸出的行（零到多行）。
    ///
    /// 骨架：直接交給 folder（folder 骨架原樣回傳）。
    pub fn feed_line(&mut self, line: &str) -> Vec<String> {
        self.folder.feed_line(line)
    }

    /// 輸入結束，回傳仍在緩衝中的行。
    pub fn finish(&mut self) -> Vec<String> {
        self.folder.finish()
    }
}

/// 整段文字的便利函式。
///
/// 骨架：原樣回傳輸入（含結尾換行）。
pub fn filter_spring_log(text: &str, _opts: &FoldOptions) -> String {
    text.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG: &str = "2026-11-21T10:00:00.000+08:00  INFO 1234 --- [lab] [           main] c.e.lab.LabApplication                   : Starting LabApplication\n\
***************************\n\
APPLICATION FAILED TO START\n\
***************************\n\
\n\
Description:\n\
\n\
Parameter 0 of constructor required a bean that could not be found.\n";

    fn opts(pkgs: &[String]) -> FoldOptions<'_> {
        FoldOptions {
            user_packages: pkgs,
            max_frames_per_segment: 10,
        }
    }

    #[test]
    fn skeleton_filter_spring_log_is_identity() {
        assert_eq!(filter_spring_log(LOG, &opts(&[])), LOG);
        assert_eq!(filter_spring_log("", &opts(&[])), "");
    }

    #[test]
    fn skeleton_filter_streams_lines_unchanged() {
        let mut filter = SpringLogFilter::new(opts(&[]));
        let mut out = Vec::new();
        for line in LOG.lines() {
            out.extend(filter.feed_line(line));
        }
        out.extend(filter.finish());
        assert_eq!(out, LOG.lines().collect::<Vec<_>>());
    }

    #[test]
    fn skeleton_is_spring_log_line_is_false() {
        assert!(!is_spring_log_line(LOG.lines().next().unwrap_or_default()));
    }
}
