//! Spring Boot 啟動 log 過濾器，stack trace 交給 [`StackTraceFolder`]。
//!
//! 介面依計畫書第 5.3 節凍結，改簽名前要先問協調者。規則照提案第 4.3 節。
//!
//! ## 管線
//!
//! 每一行依序經過三段：**分類**（保留、丟棄或改寫）→ [`StackTraceFolder`]（折疊 frame）→
//! **去重**（連續相同的行收成一行）。分類是逐行判斷的，不追蹤「哪些行屬於哪一筆 log」：
//!
//! | 輸入 | 處理 |
//! |---|---|
//! | Spring Boot log 行，等級 `WARN`／`ERROR` | 保留，前綴改寫成 `等級 logger: 訊息`（去掉時間戳、PID、應用名稱與執行緒）。訊息原文不動 |
//! | Spring Boot log 行，等級 `INFO` | 丟棄；`Started … in …` 與 `… started on port …` 例外，照上一列改寫後保留 |
//! | Spring Boot log 行，等級 `DEBUG`／`TRACE` | 丟棄 |
//! | Spring Boot banner（`  .   ____` 到 `:: Spring Boot ::`） | 丟棄 |
//! | `CONDITIONS EVALUATION REPORT` 整段 | 丟棄（見下方「condition report」） |
//! | `Error starting ApplicationContext. To display the condition …` | 丟棄（Spring 的固定提示） |
//! | 空白行 | 夾在兩個保留的行之間時保留，夾在省略處時併入省略 |
//! | 其他所有行 | 原樣保留：stack trace、`APPLICATION FAILED TO START` 報告、MockMvc 傾印、建置工具自己的行 |
//!
//! 「其他所有行原樣保留」是刻意的：認不得的格式（自訂 log pattern、JSON log）一律不動，
//! 最壞只是省得少；`APPLICATION FAILED TO START` 的 `Description:`／`Action:` 段落因此完整保留。
//! INFO 行之後的續行（多行訊息、附帶的 stack）也照這條保留，寧可多留。
//!
//! ## 省略標記
//!
//! 每一段連續被丟棄的行（中間的空白行不算）在原位置換成一行
//! `{縮排}… {n} lines omitted ({種類})`，例如 `… 9 lines omitted (banner, INFO)`。
//! `n` 只算非空白行；種類依出現順序列出：`banner`、`INFO`、`DEBUG`、`TRACE`、`conditions report`。
//! 縮排取該段被丟棄的行中最淺的一行。被丟棄的行即使含 `ERROR`、`Exception` 等白名單字樣
//! （condition report 的 `PersistenceExceptionTranslationAutoConfiguration` 這類類別名稱），
//! 也是以這個帶數字、在原位置的標記交代，符合提案第 5 節第 3 條（計畫第 5.5 節）。
//!
//! ## condition report
//!
//! 由一行全是 `=` 的分隔線加上 `CONDITIONS EVALUATION REPORT` 開始。之後縮排比標題深的行、
//! 空白行、`Positive matches:` 等四個段落標題與它們的分隔線都屬於報告；遇到其他行
//! （例如下一行 log）就結束。測試失敗時 Spring 直接印到 stderr（沒有 log 前綴）；
//! `debug` 模式時是 `ConditionEvaluationReportLogger` 的 INFO 訊息續行，兩種都認得。
//!
//! ## 去重
//!
//! 連續完全相同的行（改寫前綴之後比較，所以只差在時間戳的 log 也算相同）收成一行，
//! 行尾加 ` (×N)`。frame、`... N more` 與空白行不去重：frame 交給 folder，
//! 而且改寫 frame 行會破壞「保留的 frame 是原文子序列」的不變式。
//!
//! ## 前綴與換行
//!
//! - 行首的空白（Gradle testLogging 轉印時的 4 格縮排）保留在輸出行上；log 前綴判斷先略過它。
//! - 行尾的 `\r`（Windows CRLF）在保留與改寫的行上都保留；新產生的標記沒有 `\r`。
//! - `mvnd` 的 `[module] ` 前綴等由呼叫端剝除與加回（計畫第 5.1 節）。

// 還沒有正式呼叫端；WP-4M／WP-4G 接入後移除。
#![allow(dead_code)]

use super::stack_trace::{FoldOptions, StackTraceFolder};
use regex::Regex;
use std::sync::LazyLock;

/// Spring Boot 預設 console 格式：
/// `2026-11-20T22:08:34.704+08:00  WARN 41740 --- [lab] [  main] o.s.Foo : 訊息`。
/// 也認 Spring Boot 2.x 的 `2023-01-01 10:00:00.000  INFO 1234 --- [  main] o.s.Foo : 訊息`。
/// `[…]` 可以有零到多個（應用名稱、執行緒、correlation id），logger 本身可以含 `[`。
static LOG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}[.,]\d+\S*\s+(ERROR|WARN|INFO|DEBUG|TRACE)\s+\d+\s+---\s+(?:\[[^\]]*\]\s*)*([^\s\[]\S*)\s*:(?: (.*))?$",
    )
    .unwrap()
});

/// 要保留的 INFO：啟動完成與連接埠。
static KEEP_INFO_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:Started \S+ in \d|(?:Tomcat|Jetty|Netty|Undertow) started on port)").unwrap()
});

/// banner 第一行：`  .   ____          _            __ _ _`。
static BANNER_START_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\.\s+_{4}\s+_\s+__ _ _\s*$").unwrap());

/// frame 與 Java 原生的 `... N more`：不去重。
static FRAME_LIKE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:at \S+\(|\.\.\. \d+ (?:more|common frames omitted)$)").unwrap()
});

/// banner 最多幾行（含 `:: Spring Boot ::` 行）。預設 banner 是 8 行，超過就不當 banner。
const BANNER_MAX_LINES: usize = 12;

const REPORT_TITLE: &str = "CONDITIONS EVALUATION REPORT";
const REPORT_HEADINGS: &[&str] = &[
    "Positive matches:",
    "Negative matches:",
    "Exclusions:",
    "Unconditional classes:",
];
/// Spring 在 context 啟動失敗、沒開 debug 時印的固定提示（INFO 訊息的續行）。
const REPORT_HINT_PREFIX: &str = "Error starting ApplicationContext. To display the condition";

const KIND_BANNER: &str = "banner";
const KIND_REPORT: &str = "conditions report";

/// 判斷一行是不是 Spring Boot 的 log 行（行首空白與行尾 `\r` 不影響判斷）。
pub fn is_spring_log_line(line: &str) -> bool {
    LOG_RE.is_match(content(line).trim_start())
}

/// 去掉行尾的 `\r`。
fn content(line: &str) -> &str {
    line.strip_suffix('\r').unwrap_or(line)
}

fn leading_ws(s: &str) -> &str {
    &s[..s.len() - s.trim_start().len()]
}

/// 前導空白寬度（tab 算 4）。
fn indent_width(s: &str) -> usize {
    leading_ws(s)
        .chars()
        .map(|c| if c == '\t' { 4 } else { 1 })
        .sum()
}

fn is_rule_of(s: &str, c: char) -> bool {
    let t = s.trim();
    t.len() >= 4 && t.chars().all(|x| x == c)
}

/// 分類時的狀態：banner 與 condition report 需要看後面的行才能確定。
enum State {
    Normal,
    /// 疑似 banner，暫存到 `:: Spring Boot ::` 出現為止
    Banner(Vec<String>),
    /// 一行 `====`，看下一行是不是報告標題
    ReportRule(String),
    /// 報告內；值是標題行的縮排寬度
    Report(usize),
}

/// 串流過濾器：一行一行餵入，回傳可以立即輸出的行。
pub struct SpringLogFilter<'a> {
    folder: StackTraceFolder<'a>,
    state: State,
    /// 還沒決定去留的空白行
    pending_blanks: Vec<String>,
    /// 上一個非空白的行是保留的（決定空白行要不要輸出）
    last_kept: bool,
    /// 目前這段省略的非空白行數
    omitted: usize,
    omitted_kinds: Vec<&'static str>,
    omitted_indent: String,
    /// 去重：暫存的行（不含 `\r`）、是否有 `\r`、出現次數
    held: Option<(String, bool, usize)>,
}

impl<'a> SpringLogFilter<'a> {
    pub fn new(opts: FoldOptions<'a>) -> Self {
        Self {
            folder: StackTraceFolder::new(opts),
            state: State::Normal,
            pending_blanks: Vec::new(),
            last_kept: true,
            omitted: 0,
            omitted_kinds: Vec::new(),
            omitted_indent: String::new(),
            held: None,
        }
    }

    /// 餵入一行，回傳可以立即輸出的行（零到多行）。
    pub fn feed_line(&mut self, line: &str) -> Vec<String> {
        let mut out = Vec::new();
        self.process(line, &mut out);
        out
    }

    /// 輸入結束，回傳仍在緩衝中的行。
    pub fn finish(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        match std::mem::replace(&mut self.state, State::Normal) {
            State::Normal | State::Report(_) => {}
            State::Banner(buf) => self.replay_banner(buf, &mut out),
            State::ReportRule(rule) => self.classify(&rule, false, &mut out),
        }
        self.flush_omitted(&mut out);
        // 結尾的空白行：前面是保留的行才輸出。
        if self.last_kept {
            for blank in std::mem::take(&mut self.pending_blanks) {
                self.emit_line(&blank, &mut out);
            }
        }
        self.pending_blanks.clear();
        for l in self.folder.finish() {
            self.dedup(l, &mut out);
        }
        self.flush_held(&mut out);
        out
    }

    // ── 分類 ──────────────────────────────────────────────────────────────

    fn process(&mut self, line: &str, out: &mut Vec<String>) {
        let text = content(line);
        match std::mem::replace(&mut self.state, State::Normal) {
            State::Normal => self.classify(line, true, out),
            State::Banner(mut buf) => {
                buf.push(line.to_string());
                if text.trim_start().starts_with(":: Spring Boot ::") {
                    for l in &buf {
                        self.drop_line(l, KIND_BANNER, out);
                    }
                } else if buf.len() >= BANNER_MAX_LINES || is_spring_log_line(line) {
                    self.replay_banner(buf, out);
                } else {
                    self.state = State::Banner(buf);
                }
            }
            State::ReportRule(rule) => {
                if text.trim() == REPORT_TITLE {
                    self.drop_line(&rule, KIND_REPORT, out);
                    self.drop_line(line, KIND_REPORT, out);
                    self.state = State::Report(indent_width(text));
                } else {
                    self.classify(&rule, false, out);
                    self.process(line, out);
                }
            }
            State::Report(base) => {
                let t = text.trim();
                let in_report = t.is_empty()
                    || indent_width(text) > base
                    || REPORT_HEADINGS.contains(&t)
                    || is_rule_of(t, '-')
                    || is_rule_of(t, '=');
                if in_report {
                    self.drop_line(line, KIND_REPORT, out);
                    self.state = State::Report(base);
                } else {
                    self.classify(line, true, out);
                }
            }
        }
    }

    /// banner 不成立：第一行照一般行處理（不再當 banner 開頭），其餘重新分類。
    fn replay_banner(&mut self, buf: Vec<String>, out: &mut Vec<String>) {
        let mut lines = buf.into_iter();
        if let Some(first) = lines.next() {
            self.classify(&first, false, out);
        }
        for l in lines {
            self.process(&l, out);
        }
    }

    fn classify(&mut self, line: &str, detect: bool, out: &mut Vec<String>) {
        let text = content(line);
        let t = text.trim();
        if t.is_empty() {
            self.pending_blanks.push(line.to_string());
            return;
        }
        if detect && BANNER_START_RE.is_match(text) {
            self.state = State::Banner(vec![line.to_string()]);
            return;
        }
        if detect && is_rule_of(t, '=') {
            self.state = State::ReportRule(line.to_string());
            return;
        }
        if t.starts_with(REPORT_HINT_PREFIX) {
            self.drop_line(line, "INFO", out);
            return;
        }
        let indent = leading_ws(text);
        if let Some(caps) = LOG_RE.captures(text.trim_start()) {
            let level = caps.get(1).map_or("", |m| m.as_str());
            let logger = caps.get(2).map_or("", |m| m.as_str());
            let msg = caps.get(3).map_or("", |m| m.as_str()).trim_end();
            let keep = match level {
                "ERROR" | "WARN" => true,
                "INFO" => KEEP_INFO_RE.is_match(msg),
                _ => false,
            };
            if keep {
                let cr = if line.ends_with('\r') { "\r" } else { "" };
                let rewritten = if msg.is_empty() {
                    format!("{indent}{level} {logger}:{cr}")
                } else {
                    format!("{indent}{level} {logger}: {msg}{cr}")
                };
                self.keep_line(&rewritten, out);
            } else {
                let kind = match level {
                    "DEBUG" => "DEBUG",
                    "TRACE" => "TRACE",
                    _ => "INFO",
                };
                self.drop_line(line, kind, out);
            }
            return;
        }
        self.keep_line(line, out);
    }

    fn keep_line(&mut self, line: &str, out: &mut Vec<String>) {
        if self.omitted > 0 {
            // 省略處與下一個保留行之間的空白行併入省略。
            self.pending_blanks.clear();
            self.flush_omitted(out);
        } else {
            for blank in std::mem::take(&mut self.pending_blanks) {
                self.emit_line(&blank, out);
            }
        }
        self.emit_line(line, out);
        self.last_kept = true;
    }

    fn drop_line(&mut self, line: &str, kind: &'static str, out: &mut Vec<String>) {
        let text = content(line);
        if text.trim().is_empty() {
            // banner／報告內的空白行：不輸出、不計數。
            return;
        }
        if self.omitted == 0 {
            // 新的一段省略：前面保留的行與它之間的空白行照常輸出。
            if self.last_kept {
                for blank in std::mem::take(&mut self.pending_blanks) {
                    self.emit_line(&blank, out);
                }
            }
            self.pending_blanks.clear();
            self.omitted_indent = leading_ws(text).to_string();
        } else {
            self.pending_blanks.clear();
            if indent_width(text) < indent_width(&self.omitted_indent) {
                self.omitted_indent = leading_ws(text).to_string();
            }
        }
        self.omitted += 1;
        if !self.omitted_kinds.contains(&kind) {
            self.omitted_kinds.push(kind);
        }
        self.last_kept = false;
    }

    fn flush_omitted(&mut self, out: &mut Vec<String>) {
        if self.omitted == 0 {
            return;
        }
        let marker = format!(
            "{}… {} {} omitted ({})",
            self.omitted_indent,
            self.omitted,
            if self.omitted == 1 { "line" } else { "lines" },
            self.omitted_kinds.join(", ")
        );
        self.omitted = 0;
        self.omitted_kinds.clear();
        self.emit_line(&marker, out);
    }

    // ── folder 與去重 ─────────────────────────────────────────────────────

    fn emit_line(&mut self, line: &str, out: &mut Vec<String>) {
        for l in self.folder.feed_line(line) {
            self.dedup(l, out);
        }
    }

    fn dedup(&mut self, line: String, out: &mut Vec<String>) {
        let text = content(&line);
        let eligible = !text.trim().is_empty() && !FRAME_LIKE_RE.is_match(text);
        if eligible
            && let Some((held, _, count)) = &mut self.held
            && held == text
        {
            *count += 1;
            return;
        }
        self.flush_held(out);
        if eligible {
            let cr = line.ends_with('\r');
            self.held = Some((text.to_string(), cr, 1));
        } else {
            out.push(line);
        }
    }

    fn flush_held(&mut self, out: &mut Vec<String>) {
        if let Some((text, cr, count)) = self.held.take() {
            let cr = if cr { "\r" } else { "" };
            if count > 1 {
                out.push(format!("{text} (×{count}){cr}"));
            } else {
                out.push(format!("{text}{cr}"));
            }
        }
    }
}

/// 整段文字的便利函式。以 `\n` 切行（`\r` 留在行內），保留結尾換行的有無。
pub fn filter_spring_log(text: &str, opts: &FoldOptions) -> String {
    if text.is_empty() {
        return String::new();
    }
    let body = text.strip_suffix('\n').unwrap_or(text);
    let mut filter = SpringLogFilter::new(*opts);
    let mut out: Vec<String> = Vec::new();
    for line in body.split('\n') {
        out.extend(filter.feed_line(line));
    }
    out.extend(filter.finish());
    let mut result = out.join("\n");
    if text.ends_with('\n') && !result.is_empty() {
        result.push('\n');
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmds::jvm::invariants::assert_invariants;

    const LAB: &str = "com.example.lab";

    fn pkgs() -> Vec<String> {
        vec![LAB.to_string()]
    }

    fn opts(pkgs: &[String]) -> FoldOptions<'_> {
        FoldOptions {
            user_packages: pkgs,
            max_frames_per_segment: 10,
        }
    }

    fn filter(text: &str) -> String {
        filter_spring_log(text, &opts(&pkgs())).replace("\r\n", "\n")
    }

    fn count_tokens(s: &str) -> usize {
        s.split_whitespace().count()
    }

    fn savings(raw: &str, filtered: &str) -> f64 {
        100.0 - count_tokens(filtered) as f64 / count_tokens(raw) as f64 * 100.0
    }

    fn log(level: &str, logger: &str, msg: &str) -> String {
        format!(
            "2026-11-20T22:08:34.704+08:00 {level:>5} 41740 --- [lab] [           main] {logger:<40} : {msg}"
        )
    }

    // ── is_spring_log_line ────────────────────────────────────────────────

    #[test]
    fn recognizes_boot3_and_boot2_formats() {
        assert!(is_spring_log_line(&log(
            "INFO",
            "c.e.lab.LabApplication",
            "Starting"
        )));
        assert!(is_spring_log_line(
            "2023-01-01 10:00:00.000  INFO 1234 --- [           main] c.e.Foo : Starting"
        ));
        // 沒有應用名稱、logger 含 `[`、訊息是空的、CRLF、Gradle 的縮排
        assert!(is_spring_log_line(
            "2026-11-20T22:08:34.674+08:00  INFO 41740 --- [           main] o.a.c.c.C.[Tomcat].[localhost].[/]       : Initializing"
        ));
        assert!(is_spring_log_line(&format!(
            "    {}\r",
            log("ERROR", "o.s.b.d.LoggingFailureAnalysisReporter", "")
        )));
    }

    #[test]
    fn rejects_non_log_lines() {
        for line in [
            "",
            "[INFO] BUILD SUCCESS",
            "Description:",
            "java.lang.IllegalStateException: boom",
            "\tat com.example.lab.Foo.bar(Foo.java:1)",
            "> Task :bootRun",
            "22:08:34.704 [main] INFO  c.e.Foo - plain logback",
        ] {
            assert!(!is_spring_log_line(line), "{line}");
        }
    }

    // ── 分類 ──────────────────────────────────────────────────────────────

    #[test]
    fn drops_info_keeps_warn_error_with_short_prefix() {
        let raw = [
            log("INFO", "c.e.lab.LabApplication", "Starting LabApplication"),
            log(
                "WARN",
                "c.e.lab.startup.OneShotRunner",
                "lab: shutting down",
            ),
            log("DEBUG", "o.s.Foo", "noise"),
            log(
                "ERROR",
                "o.s.boot.SpringApplication",
                "Application run failed",
            ),
        ]
        .join("\n");
        assert_eq!(
            filter(&raw),
            "… 1 line omitted (INFO)\n\
             WARN c.e.lab.startup.OneShotRunner: lab: shutting down\n\
             … 1 line omitted (DEBUG)\n\
             ERROR o.s.boot.SpringApplication: Application run failed"
        );
    }

    #[test]
    fn keeps_started_and_port_info() {
        let raw = [
            log(
                "INFO",
                "o.s.b.w.embedded.tomcat.TomcatWebServer",
                "Tomcat initialized with port 0 (http)",
            ),
            log(
                "INFO",
                "o.s.b.w.embedded.tomcat.TomcatWebServer",
                "Tomcat started on port 52735 (http) with context path '/'",
            ),
            log(
                "INFO",
                "com.example.lab.LabApplication",
                "Started LabApplication in 0.862 seconds (process running for 1.022)",
            ),
        ]
        .join("\n");
        assert_eq!(
            filter(&raw),
            "… 1 line omitted (INFO)\n\
             INFO o.s.b.w.embedded.tomcat.TomcatWebServer: Tomcat started on port 52735 (http) with context path '/'\n\
             INFO com.example.lab.LabApplication: Started LabApplication in 0.862 seconds (process running for 1.022)"
        );
    }

    #[test]
    fn drops_banner() {
        let raw = "\
[INFO] Attaching agents: []

  .   ____          _            __ _ _
 /\\\\ / ___'_ __ _ _(_)_ __  __ _ \\ \\ \\ \\
( ( )\\___ | '_ | '_| | '_ \\/ _` | \\ \\ \\ \\
 \\\\/  ___)| |_)| | | | | || (_| |  ) ) ) )
  '  |____| .__|_| |_|_| |_\\__, | / / / /
 =========|_|==============|___/=/_/_/_/

 :: Spring Boot ::               (v3.5.16)

";
        let raw = format!("{raw}{}\n", log("WARN", "c.e.Foo", "careful"));
        assert_eq!(
            filter(&raw),
            "[INFO] Attaching agents: []\n\n… 7 lines omitted (banner)\nWARN c.e.Foo: careful\n"
        );
    }

    #[test]
    fn banner_start_without_banner_end_is_kept() {
        // 第一行像 banner，但後面不是：全部照一般行處理。
        let raw = "  .   ____          _            __ _ _\nsomething else\n";
        assert_eq!(filter(raw), raw);
        // 輸入在 banner 中途結束
        let raw = "  .   ____          _            __ _ _\n /\\\\ / ___'_ __\n";
        assert_eq!(filter(raw), raw);
    }

    #[test]
    fn keeps_application_failed_to_start_report_whole() {
        let report = "\n\
***************************
APPLICATION FAILED TO START
***************************

Description:

Parameter 0 of constructor in com.example.lab.broken.ReportScheduler required a bean of type 'com.example.lab.broken.ReportSink' that could not be found.


Action:

Consider defining a bean of type 'com.example.lab.broken.ReportSink' in your configuration.
";
        let raw = format!(
            "{}\n{}\n\nError starting ApplicationContext. To display the condition evaluation report re-run your application with 'debug' enabled.\n{}\n{report}",
            log(
                "INFO",
                "o.apache.catalina.core.StandardService",
                "Stopping service [Tomcat]"
            ),
            log("INFO", ".s.b.a.l.ConditionEvaluationReportLogger", ""),
            log("ERROR", "o.s.b.d.LoggingFailureAnalysisReporter", ""),
        );
        assert_eq!(
            filter(&raw),
            format!(
                "… 3 lines omitted (INFO)\nERROR o.s.b.d.LoggingFailureAnalysisReporter:\n{report}"
            )
        );
        assert_invariants(&raw, &filter(&raw));
    }

    #[test]
    fn drops_conditions_report_with_counted_marker() {
        let raw = format!(
            "{}\n\n\n\n============================\nCONDITIONS EVALUATION REPORT\n============================\n\n\n\
Positive matches:\n-----------------\n\n   AopAutoConfiguration matched:\n      - @ConditionalOnBooleanProperty matched (OnPropertyCondition)\n\n\
Negative matches:\n-----------------\n\n   PersistenceExceptionTranslationAutoConfiguration:\n      Did not match:\n         - @ConditionalOnClass did not find required class (OnClassCondition)\n\n\n\
Exclusions:\n-----------\n\n    None\n\n\nUnconditional classes:\n----------------------\n\n    org.springframework.boot.autoconfigure.ssl.SslAutoConfiguration\n\n\n\n{}\n",
            log(
                "WARN",
                "o.s.w.c.s.GenericWebApplicationContext",
                "Exception encountered during context initialization"
            ),
            log("ERROR", "o.s.b.d.LoggingFailureAnalysisReporter", ""),
        );
        let out = filter(&raw);
        assert_eq!(
            out,
            "WARN o.s.w.c.s.GenericWebApplicationContext: Exception encountered during context initialization\n\n\n\n\
… 18 lines omitted (conditions report)\n\
ERROR o.s.b.d.LoggingFailureAnalysisReporter:\n"
        );
        assert_invariants(&raw, &out);
    }

    #[test]
    fn equals_rule_not_followed_by_report_is_kept() {
        let raw = "=========\nnot a report\n";
        assert_eq!(filter(raw), raw);
        assert_eq!(filter("=========\n"), "=========\n");
    }

    #[test]
    fn report_ends_at_unindented_line() {
        let raw = "====\nCONDITIONS EVALUATION REPORT\n====\n\n   Foo matched:\nMockHttpServletRequest:\n";
        assert_eq!(
            filter(raw),
            "… 4 lines omitted (conditions report)\nMockHttpServletRequest:\n"
        );
    }

    #[test]
    fn non_log_lines_pass_through() {
        let raw = "[INFO] BUILD SUCCESS\n> Task :bootRun\nMockHttpServletRequest:\n      HTTP Method = GET\n";
        assert_eq!(filter(raw), raw);
    }

    // ── 空白行、去重、換行 ──────────────────────────────────────────────

    #[test]
    fn blank_lines_inside_omission_are_absorbed() {
        let raw = format!(
            "kept\n\n{}\n\n{}\n\nnext\n",
            log("INFO", "a.B", "x"),
            log("INFO", "a.B", "y")
        );
        assert_eq!(filter(&raw), "kept\n\n… 2 lines omitted (INFO)\nnext\n");
    }

    #[test]
    fn trailing_omission_gets_marker() {
        let raw = format!("kept\n{}\n\n", log("INFO", "a.B", "x"));
        assert_eq!(filter(&raw), "kept\n… 1 line omitted (INFO)\n");
    }

    #[test]
    fn consecutive_duplicates_collapse_with_count() {
        // 只差時間戳的 WARN 也算重複。
        let warn = |ts: &str| {
            format!("2026-11-20T22:08:{ts}+08:00  WARN 1 --- [main] c.e.Pool : connection refused")
        };
        let raw = format!(
            "{}\n{}\n{}\nretry\nretry\nother\n",
            warn("01.000"),
            warn("02.000"),
            warn("03.000")
        );
        let out = filter(&raw);
        assert_eq!(
            out,
            "WARN c.e.Pool: connection refused (×3)\nretry (×2)\nother\n"
        );
        assert_invariants(&raw, &out);
    }

    #[test]
    fn frames_and_blank_lines_are_not_deduplicated() {
        let raw = "java.lang.StackOverflowError\n\tat com.example.lab.R.f(R.java:3)\n\tat com.example.lab.R.f(R.java:3)\n\tat com.example.lab.R.f(R.java:3)\n\na\n\n\nb\n";
        assert_eq!(filter(raw), raw);
    }

    #[test]
    fn stack_after_error_is_folded() {
        let raw = format!(
            "{}\n\njava.lang.IllegalStateException: boom\n\
\tat org.springframework.context.support.A.a(A.java:1) ~[spring-context-6.2.19.jar:6.2.19]\n\
\tat org.springframework.context.support.A.b(A.java:2) ~[spring-context-6.2.19.jar:6.2.19]\n\
\tat org.springframework.context.support.A.c(A.java:3) ~[spring-context-6.2.19.jar:6.2.19]\n\
\tat com.example.lab.LabApplication.main(LabApplication.java:10) ~[classes/:na]\n\
Caused by: com.example.lab.LabConfigException: bad\n\
\tat com.example.lab.Config.load(Config.java:5) ~[classes/:na]\n\
\t... 4 common frames omitted\n",
            log(
                "ERROR",
                "o.s.boot.SpringApplication",
                "Application run failed"
            )
        );
        let out = filter(&raw);
        assert_eq!(
            out,
            "ERROR o.s.boot.SpringApplication: Application run failed\n\njava.lang.IllegalStateException: boom\n\
\tat org.springframework.context.support.A.a(A.java:1) ~[spring-context-6.2.19.jar:6.2.19]\n\
\t… 2 frames omitted (spring)\n\
\tat com.example.lab.LabApplication.main(LabApplication.java:10) ~[classes/:na]\n\
Caused by: com.example.lab.LabConfigException: bad\n\
\tat com.example.lab.Config.load(Config.java:5) ~[classes/:na]\n\
\t... 4 common frames omitted\n"
        );
        assert_invariants(&raw, &out);
    }

    #[test]
    fn keeps_indent_and_crlf() {
        let raw = format!(
            "    {}\r\n    {}\r\n    Description:\r\n",
            log("INFO", "a.B", "x"),
            log("ERROR", "a.B", "y")
        );
        assert_eq!(
            filter_spring_log(&raw, &opts(&pkgs())),
            "    … 1 line omitted (INFO)\n    ERROR a.B: y\r\n    Description:\r\n"
        );
    }

    #[test]
    fn empty_and_trailing_newline() {
        assert_eq!(filter_spring_log("", &opts(&[])), "");
        assert_eq!(filter("a"), "a");
        assert_eq!(filter("a\n"), "a\n");
        // 全部丟掉時只剩標記
        assert_eq!(
            filter(&format!("{}\n", log("INFO", "a.B", "x"))),
            "… 1 line omitted (INFO)\n"
        );
    }

    #[test]
    fn streaming_matches_whole_text() {
        let raw = include_str!("../../../tests/fixtures/jvm_lab/mvn_test_startup_fail_raw.txt");
        let pk = pkgs();
        let mut f = SpringLogFilter::new(opts(&pk));
        let mut out = Vec::new();
        for line in raw.strip_suffix('\n').unwrap_or(raw).split('\n') {
            out.extend(f.feed_line(line));
        }
        out.extend(f.finish());
        let mut streamed = out.join("\n");
        streamed.push('\n');
        assert_eq!(streamed, filter_spring_log(raw, &opts(&pk)));
    }

    // ── fixture ───────────────────────────────────────────────────────────

    /// golden 比對用：使用者模式，`\r\n` 換成 `\n`（fixture 是 CRLF）。
    fn golden(raw: &str) -> String {
        filter(raw)
    }

    #[test]
    fn fixture_mvn_spring_boot_run_fail() {
        let raw = include_str!("../../../tests/fixtures/jvm_lab/mvn_spring_boot_run_fail_raw.txt");
        let out = golden(raw);
        // 原文的 `Description:` 到 `Action:` 段落逐字出現在輸出中。
        let start = raw.find("***************************").expect("report");
        let end = raw.find("[INFO] ------------------------------------------------------------------------\r\n[ERROR] BUILD FAILURE").expect("footer");
        let report = raw[start..end].replace("\r\n", "\n");
        assert!(out.contains(&report), "report not kept verbatim:\n{out}");
        assert!(!out.contains("Starting LabApplication"));
        assert!(!out.contains(":: Spring Boot ::"));
        assert!(out.contains("[INFO] Attaching agents: []\n\n… 14 lines omitted (banner, INFO)\n"));
        assert!(out.contains("WARN ConfigServletWebServerApplicationContext: Exception encountered during context initialization"));
        assert!(out.contains("[ERROR] BUILD FAILURE"));
        assert_invariants(raw, &filter_spring_log(raw, &opts(&pkgs())));
        let s = savings(raw, &out);
        eprintln!("savings {s:.1}%");
        assert!(s >= 20.0, "savings {s:.1}%");
    }

    #[test]
    fn fixture_gradle_bootrun_fail() {
        let raw = include_str!("../../../tests/fixtures/jvm_lab/gradlew_bootrun_fail_raw.txt");
        let out = golden(raw);
        let start = raw.find("***************************").expect("report");
        let end = raw.find("FAILURE: Build failed").expect("footer");
        let report = raw[start..end].replace("\r\n", "\n");
        assert!(out.contains(&report), "report not kept verbatim:\n{out}");
        assert!(out.contains("BUILD FAILED in 1s"));
        assert_invariants(raw, &filter_spring_log(raw, &opts(&pkgs())));
        let s = savings(raw, &out);
        eprintln!("savings {s:.1}%");
        assert!(s >= 20.0, "savings {s:.1}%");
    }

    #[test]
    fn fixture_gradle_bootrun_ok_golden() {
        let raw = include_str!("../../../tests/fixtures/jvm_lab/gradlew_bootrun_ok_raw.txt");
        assert_eq!(
            golden(raw),
            "> Task :compileJava UP-TO-DATE\n\
> Task :processResources UP-TO-DATE\n\
> Task :classes UP-TO-DATE\n\
> Task :resolveMainClassName UP-TO-DATE\n\
\n\
> Task :bootRun\n\
\n\
… 14 lines omitted (banner, INFO)\n\
INFO o.s.b.w.embedded.tomcat.TomcatWebServer: Tomcat started on port 52735 (http) with context path '/'\n\
INFO com.example.lab.LabApplication: Started LabApplication in 0.862 seconds (process running for 1.022)\n\
WARN com.example.lab.startup.OneShotRunner: lab: oneshot profile active, shutting down after startup\n\
… 2 lines omitted (INFO)\n\
BUILD SUCCESSFUL in 1s\n\
4 actionable tasks: 1 executed, 3 up-to-date\n"
        );
        let s = savings(raw, &golden(raw));
        eprintln!("savings {s:.1}%");
        assert!(s >= 20.0, "savings {s:.1}%");
    }

    #[test]
    fn fixture_mvn_spring_boot_run_ok() {
        let raw = include_str!("../../../tests/fixtures/jvm_lab/mvn_spring_boot_run_ok_raw.txt");
        let out = golden(raw);
        assert!(out.contains("Started LabApplication in"));
        assert!(out.contains("started on port"));
        assert!(out.contains("[INFO] BUILD SUCCESS"));
        assert_invariants(raw, &filter_spring_log(raw, &opts(&pkgs())));
        let s = savings(raw, &out);
        eprintln!("savings {s:.1}%");
        assert!(s >= 20.0, "savings {s:.1}%");
    }

    /// Spring 測試失敗的大型 fixture：condition report 收成標記，例外鏈完整，不變式通過。
    #[test]
    fn fixture_spring_test_failures_pass_invariants() {
        let fixtures = [
            include_str!("../../../tests/fixtures/jvm_lab/mvn_test_startup_fail_raw.txt"),
            include_str!("../../../tests/fixtures/jvm_lab/mvn_test_springboot_fail_raw.txt"),
            include_str!(
                "../../../tests/fixtures/jvm_lab/gradlew_test_startup_fail_testlogging_raw.txt"
            ),
            include_str!(
                "../../../tests/fixtures/jvm_lab/gradlew_test_springboot_fail_testlogging_raw.txt"
            ),
        ];
        let pk = pkgs();
        for raw in fixtures {
            for p in [&pk[..], &[]] {
                for max in [0, 3, 10] {
                    let o = FoldOptions {
                        user_packages: p,
                        max_frames_per_segment: max,
                    };
                    let out = filter_spring_log(raw, &o);
                    assert_invariants(raw, &out);
                }
            }
            let out = filter(raw);
            assert!(!out.contains("Positive matches:"), "report not dropped");
            assert!(
                out.contains("conditions report") || !raw.contains(REPORT_TITLE),
                "report not dropped:\n{}",
                out.lines().take(80).collect::<Vec<_>>().join("\n")
            );
            let s = savings(raw, &out);
            for m in out.lines().filter(|l| l.contains(" omitted (")) {
                eprintln!("  {m}");
            }
            eprintln!("savings {s:.1}%");
            assert!(s >= 20.0, "savings {s:.1}%");
        }
    }

    /// G13：執行器交給過濾器的是 stdout 後接 stderr。把 fixture 拆成兩半重組後一樣通過。
    #[test]
    fn invariants_hold_for_reordered_input() {
        let raw = include_str!("../../../tests/fixtures/jvm_lab/mvn_test_startup_fail_raw.txt");
        let lines: Vec<&str> = raw.split('\n').collect();
        let mid = lines.len() / 2;
        let reordered = format!("{}\n{}", lines[mid..].join("\n"), lines[..mid].join("\n"));
        assert_invariants(&reordered, &filter_spring_log(&reordered, &opts(&pkgs())));
    }
}
