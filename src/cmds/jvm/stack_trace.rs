//! Java 例外 stack trace 折疊（`JavaStackTraceFolder`），Maven、Gradle、Spring log 共用。
//!
//! 介面依計畫書第 5.1 節凍結，改簽名或標記格式前要先問協調者。
//!
//! ## 規則（提案第 4.2 節）
//!
//! - 連續的 frame（`at …` 行）構成一段。例外標頭、`Caused by:`、`Suppressed:`、
//!   `... N more`、`... N common frames omitted`（logback）與其他所有非 frame 行一律原樣、
//!   依序輸出。
//! - 每段的第一個 frame 一律保留（丟出位置）。
//! - 使用者套件的 frame 全部保留。`user_packages` 為空時是保守模式：只折疊
//!   [`KNOWN_PREFIXES`] 認得的框架 frame，不認得的 frame 也保留（可能是使用者程式）。
//! - 連續 2 個以上可折疊的 frame 收成一行標記；只有 1 個時原樣保留，標記不會比較短。
//! - 單段上限 `max_frames_per_segment`：計算的是該段折疊後的可見行數（保留的 frame
//!   加標記）。超過時保留頭尾、中段收成一個標記。**最底層的 cause 不套用上限**。
//!   「最底層」的判斷：該段之後第一個非空白、非 `... N more` 的行不是 `Caused by:`。
//!   後面接 `Suppressed:` 或輸入結束時也視為最底層，寧可多留。
//!   上限為 0 表示不設上限。
//!
//! ## 格式
//!
//! - 省略標記（凍結）：`{縮排}… {n} frames omitted ({群組})`，例如
//!   `\t… 42 frames omitted (spring, tomcat)`。縮排取被取代的第一個 frame；
//!   原行以 `\r` 結尾（CRLF 輸入）時標記也加上 `\r`。
//! - 群組依固定順序列出：`spring`、`tomcat`、`hibernate`、`junit`、`jdk`、`cglib`、`other`。
//!   不在對照表內的 frame（包括被上限收進中段的使用者 frame）歸 `other`。
//! - frame 的類別名稱會先去掉 class loader／module 前綴：`java.base/`、`app//`
//!   （Gradle `exceptionFormat full`）、`my.module@1.0/` 等。
//! - `\tat` 與空白縮排可以混用（Gradle 轉印 Spring log 時是 4 個空白加 tab）。
//! - 前綴處理：`mvnd` 的 `[module] ` 前綴、log 時間戳等由呼叫端剝除與加回，
//!   folder 只處理純 stack trace 文字。

use regex::Regex;
use std::sync::LazyLock;

/// 折疊選項。
#[derive(Debug, Clone, Copy)]
pub struct FoldOptions<'a> {
    /// 使用者套件前綴；空的話就用保守模式（只折疊已知框架前綴）
    pub user_packages: &'a [String],
    /// 單段 frame 的上限，超過就折疊中段；最底層的 cause 永不截斷
    pub max_frames_per_segment: usize,
}

/// `at <類別.方法>(<位置>)`，後面可接 logback 的 ` ~[jar:版本]`。
/// 要求方法名稱後緊接括號，避免把一般文字中的 `at least …` 誤認成 frame。
static FRAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\s*)at ([^\s(]+)\([^)]*\)(?:\s.*)?$").unwrap());

/// Java 原生的 `... N more` 與 logback 的 `... N common frames omitted`。
static MORE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\.\.\. \d+ (?:more|common frames omitted)$").unwrap());

/// 省略標記的群組，順序就是標記內的列出順序。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Group {
    Spring,
    Tomcat,
    Hibernate,
    Junit,
    Jdk,
    Cglib,
    Other,
}

impl Group {
    fn name(self) -> &'static str {
        match self {
            Group::Spring => "spring",
            Group::Tomcat => "tomcat",
            Group::Hibernate => "hibernate",
            Group::Junit => "junit",
            Group::Jdk => "jdk",
            Group::Cglib => "cglib",
            Group::Other => "other",
        }
    }
}

/// 已知框架前綴對照表。保守模式只折疊這些；比對時取第一個相符的，所以較長的前綴放前面。
const KNOWN_PREFIXES: &[(&str, Group)] = &[
    ("org.springframework.cglib.", Group::Cglib),
    ("net.sf.cglib.", Group::Cglib),
    ("org.springframework.", Group::Spring),
    ("org.apache.catalina.", Group::Tomcat),
    ("org.apache.coyote.", Group::Tomcat),
    ("org.apache.tomcat.", Group::Tomcat),
    ("jakarta.servlet.", Group::Tomcat),
    ("javax.servlet.", Group::Tomcat),
    ("org.hibernate.", Group::Hibernate),
    ("org.junit.", Group::Junit),
    ("junit.", Group::Junit),
    ("org.opentest4j.", Group::Junit),
    ("java.", Group::Jdk),
    ("javax.", Group::Jdk),
    ("jdk.", Group::Jdk),
    ("sun.", Group::Jdk),
    ("com.sun.", Group::Jdk),
    // 測試執行器、建置工具與常見函式庫：一定不是使用者程式，但不屬於上面的群組。
    ("org.apache.maven.", Group::Other),
    ("org.gradle.", Group::Other),
    ("worker.org.gradle.", Group::Other),
    ("org.mockito.", Group::Other),
    ("net.bytebuddy.", Group::Other),
    ("org.assertj.", Group::Other),
    ("org.aspectj.", Group::Other),
    ("org.eclipse.jetty.", Group::Other),
    ("io.undertow.", Group::Other),
    ("io.netty.", Group::Other),
    ("reactor.", Group::Other),
    ("com.fasterxml.jackson.", Group::Other),
    ("com.zaxxer.hikari.", Group::Other),
    ("kotlin.", Group::Other),
    ("kotlinx.", Group::Other),
    ("groovy.", Group::Other),
    ("org.codehaus.groovy.", Group::Other),
];

fn known_group(class: &str) -> Option<Group> {
    KNOWN_PREFIXES
        .iter()
        .find(|(prefix, _)| class.starts_with(prefix))
        .map(|&(_, group)| group)
}

/// 去掉 frame 的 class loader／module 前綴，回傳 `套件.類別.方法`。
///
/// Java 9+ 的格式是 `[loader/][module[@version]/]類別.方法`，最多兩段。
/// 含 `$` 的段落是類別名稱的一部分（例如 hidden class `Foo$$Lambda/0x…`），不再往下剝。
fn frame_class(head: &str) -> &str {
    let mut rest = head;
    for _ in 0..2 {
        match rest.find('/') {
            Some(i) if !rest[..i].contains('$') => rest = &rest[i + 1..],
            _ => break,
        }
    }
    rest
}

fn is_frame(trimmed_end: &str) -> bool {
    FRAME_RE.is_match(trimmed_end)
}

fn is_caused_by(trimmed_end: &str) -> bool {
    trimmed_end.trim_start().starts_with("Caused by:")
}

/// 串流狀態機：一行一行餵入，回傳可以立即輸出的行。
pub struct StackTraceFolder<'a> {
    opts: FoldOptions<'a>,
    /// 目前這一段的 frame（原行，含可能的 `\r`）。
    frames: Vec<String>,
    /// 段落後的 `... N more` 與空白行。要等到下一個有內容的行，才知道這段是不是最底層。
    trailer: Vec<String>,
}

impl<'a> StackTraceFolder<'a> {
    pub fn new(opts: FoldOptions<'a>) -> Self {
        Self {
            opts,
            frames: Vec::new(),
            trailer: Vec::new(),
        }
    }

    /// 餵入一行，回傳可以立即輸出的行（零到多行）。
    /// 不屬於 stack trace 的行原樣、依序回傳。
    pub fn feed_line(&mut self, line: &str) -> Vec<String> {
        let t = line.trim_end();

        if is_frame(t) {
            // `... N more` 之後又出現 frame：前一段已經結束，下一個不是 `Caused by:`。
            let out = if self.trailer.is_empty() {
                Vec::new()
            } else {
                self.flush(true)
            };
            self.frames.push(line.to_string());
            return out;
        }

        if self.frames.is_empty() {
            return vec![line.to_string()];
        }

        if t.trim_start().is_empty() || MORE_RE.is_match(t) {
            self.trailer.push(line.to_string());
            return Vec::new();
        }

        let mut out = self.flush(!is_caused_by(t));
        out.push(line.to_string());
        out
    }

    /// 輸入結束，回傳仍在緩衝中的行。
    pub fn finish(&mut self) -> Vec<String> {
        if self.frames.is_empty() {
            return std::mem::take(&mut self.trailer);
        }
        self.flush(true)
    }

    fn flush(&mut self, is_bottom: bool) -> Vec<String> {
        let frames = std::mem::take(&mut self.frames);
        let mut out = self.fold_segment(&frames, is_bottom);
        out.append(&mut self.trailer);
        out
    }

    fn is_user(&self, class: &str) -> bool {
        self.opts.user_packages.iter().any(|pkg| {
            let pkg = pkg.trim().trim_end_matches('.');
            !pkg.is_empty()
                && class.starts_with(pkg)
                && matches!(class.as_bytes().get(pkg.len()), None | Some(b'.' | b'$'))
        })
    }

    fn fold_segment(&self, frames: &[String], is_bottom: bool) -> Vec<String> {
        let groups: Vec<Group> = frames
            .iter()
            .map(|f| known_group(class_of(f)).unwrap_or(Group::Other))
            .collect();
        let conservative = self.opts.user_packages.is_empty();
        let keep: Vec<bool> = frames
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let class = class_of(f);
                i == 0 || self.is_user(class) || (conservative && known_group(class).is_none())
            })
            .collect();

        // 每個項目是一段連續的 frame 範圍；長度 1 的是原樣保留的行，2 以上的是標記。
        let mut items: Vec<(usize, usize)> = Vec::new();
        let mut i = 0;
        while i < frames.len() {
            let mut end = i + 1;
            if !keep[i] {
                while end < frames.len() && !keep[end] {
                    end += 1;
                }
            }
            if end - i >= 2 {
                items.push((i, end));
            } else {
                for j in i..end {
                    items.push((j, j + 1));
                }
            }
            i = end;
        }

        let max = self.opts.max_frames_per_segment;
        if !is_bottom && max > 0 && items.len() > max {
            let budget = max - 1; // 留一行給中段標記
            let mut head = budget.div_ceil(2).max(1);
            let mut tail = budget - budget.div_ceil(2);
            if head + tail >= items.len() {
                tail = items.len().saturating_sub(head + 1);
            }
            let is_marker = |(s, e): (usize, usize)| e - s >= 2;
            // 標記緊鄰中段時併進中段，避免兩個標記相連。第 0 項一定是保留的第一個 frame。
            while head > 1 && is_marker(items[head - 1]) {
                head -= 1;
            }
            while tail > 0 && is_marker(items[items.len() - tail]) {
                tail -= 1;
            }
            let mid_start = items[head].0;
            let mid_end = items[items.len() - tail - 1].1;
            if mid_end - mid_start >= 2 {
                let mut capped = items[..head].to_vec();
                capped.push((mid_start, mid_end));
                capped.extend_from_slice(&items[items.len() - tail..]);
                items = capped;
            }
        }

        items
            .into_iter()
            .map(|(s, e)| {
                if e - s == 1 {
                    frames[s].clone()
                } else {
                    marker(&frames[s..e], &groups[s..e])
                }
            })
            .collect()
    }
}

fn class_of(frame_line: &str) -> &str {
    FRAME_RE
        .captures(frame_line.trim_end())
        .and_then(|c| c.get(2))
        .map_or("", |m| frame_class(m.as_str()))
}

fn marker(frames: &[String], groups: &[Group]) -> String {
    let first = &frames[0];
    let indent = &first[..first.len() - first.trim_start().len()];
    let cr = if first.ends_with('\r') { "\r" } else { "" };
    let mut names: Vec<Group> = groups.to_vec();
    names.sort();
    names.dedup();
    let names: Vec<&str> = names.into_iter().map(Group::name).collect();
    format!(
        "{indent}… {} frames omitted ({}){cr}",
        frames.len(),
        names.join(", ")
    )
}

/// 整段文字的便利函式。
///
/// 以 `\n` 切行，行尾的 `\r` 留在行內，所以 CRLF 輸入中原樣保留的行不變；
/// 結尾換行與輸入一致。
// 凍結介面（計畫第 5.1 節）。WP-4G 之後沒有正式呼叫端（Maven／Gradle／Spring 都用串流的
// `StackTraceFolder`），只剩測試在用；保留給之後的處理器。
#[allow(dead_code)]
pub fn fold_all(text: &str, opts: &FoldOptions) -> String {
    if text.is_empty() {
        return String::new();
    }
    let body = text.strip_suffix('\n').unwrap_or(text);
    let mut folder = StackTraceFolder::new(*opts);
    let mut out: Vec<String> = Vec::new();
    for line in body.split('\n') {
        out.extend(folder.feed_line(line));
    }
    out.extend(folder.finish());
    let mut result = out.join("\n");
    if text.ends_with('\n') {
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

    fn opts(pkgs: &[String], max: usize) -> FoldOptions<'_> {
        FoldOptions {
            user_packages: pkgs,
            max_frames_per_segment: max,
        }
    }

    fn fold(text: &str, pkgs: &[String], max: usize) -> String {
        fold_all(text, &opts(pkgs, max))
    }

    fn count_tokens(s: &str) -> usize {
        s.split_whitespace().count()
    }

    fn lines_matching(text: &str, pred: impl Fn(&str) -> bool) -> Vec<&str> {
        text.lines().filter(|l| pred(l)).collect()
    }

    // ── 輔助函式 ────────────────────────────────────────────────────────

    #[test]
    fn frame_class_strips_loader_and_module() {
        assert_eq!(
            frame_class("java.base/java.util.ArrayList.forEach"),
            "java.util.ArrayList.forEach"
        );
        assert_eq!(
            frame_class("app//com.example.lab.Foo.bar"),
            "com.example.lab.Foo.bar"
        );
        assert_eq!(frame_class("my.mod@1.0/com.x.Y.z"), "com.x.Y.z");
        assert_eq!(
            frame_class("com.example.lab.Foo.bar"),
            "com.example.lab.Foo.bar"
        );
        // hidden class 的 `/0x…` 是類別名稱的一部分
        assert_eq!(
            frame_class("java.base/java.lang.invoke.LambdaForm$DMH/0x01.invoke"),
            "java.lang.invoke.LambdaForm$DMH/0x01.invoke"
        );
        assert_eq!(
            frame_class("com.example.lab.Foo$$Lambda/0x01.run"),
            "com.example.lab.Foo$$Lambda/0x01.run"
        );
    }

    #[test]
    fn frame_detection() {
        assert!(is_frame("\tat com.x.Y.z(Y.java:1)"));
        assert!(is_frame("        at app//com.x.Y.z(Y.java:1)"));
        assert!(is_frame("\tat com.x.Y.z(Native Method)"));
        assert!(is_frame("\tat com.x.Y$$Gen.z(<generated>) ~[classes/:na]"));
        assert!(is_frame("    \tat org.x.Y.z(Y.java:1) ~[x-1.jar:1]"));
        assert!(!is_frame("    at least one retry (configured)"));
        assert!(!is_frame("Caused by: java.lang.X: at foo(bar)"));
        assert!(!is_frame("\t... 3 more"));
    }

    #[test]
    fn user_package_needs_a_boundary() {
        let pkgs = pkgs();
        let folder = StackTraceFolder::new(opts(&pkgs, 0));
        assert!(folder.is_user("com.example.lab.Foo.bar"));
        assert!(folder.is_user("com.example.lab"));
        assert!(!folder.is_user("com.example.labs.Foo.bar"));
        let dotted = vec!["com.example.lab.".to_string(), String::new()];
        let folder = StackTraceFolder::new(opts(&dotted, 0));
        assert!(folder.is_user("com.example.lab.Foo.bar"));
        assert!(!folder.is_user("org.other.Foo.bar"));
    }

    // ── 原樣輸出 ────────────────────────────────────────────────────────

    #[test]
    fn empty_input() {
        assert_eq!(fold("", &pkgs(), 10), "");
        assert_eq!(fold("\n", &pkgs(), 10), "\n");
        let mut folder = StackTraceFolder::new(opts(&[], 10));
        assert!(folder.finish().is_empty());
    }

    #[test]
    fn text_without_stack_trace_is_unchanged() {
        let text = "[INFO] BUILD SUCCESS\n\n    at least one test (see above)\n\t... 3 more\nCaused by: nothing\r\nlast line";
        assert_eq!(fold(text, &pkgs(), 2), text);
        assert_eq!(fold(text, &[], 2), text);
    }

    // ── 規則：標頭、第一個 frame、使用者 frame、連續框架 frame ─────────────

    #[test]
    fn folds_framework_runs_and_keeps_header_first_and_user_frames() {
        let input = "\
java.lang.IllegalStateException: boom
\tat org.springframework.beans.A.a(A.java:1)
\tat org.springframework.beans.B.b(B.java:2)
\tat org.apache.catalina.C.c(C.java:3)
\tat com.example.lab.Service.run(Service.java:10)
\tat java.base/java.lang.reflect.Method.invoke(Method.java:580)
\tat org.junit.D.d(D.java:4)
\tat org.junit.E.e(E.java:5)
";
        let expected = "\
java.lang.IllegalStateException: boom
\tat org.springframework.beans.A.a(A.java:1)
\t… 2 frames omitted (spring, tomcat)
\tat com.example.lab.Service.run(Service.java:10)
\t… 3 frames omitted (junit, jdk)
";
        assert_eq!(fold(input, &pkgs(), 0), expected);
    }

    #[test]
    fn single_framework_frame_is_kept_verbatim() {
        let input = "\
java.lang.RuntimeException: x
\tat com.example.lab.A.a(A.java:1)
\tat org.springframework.B.b(B.java:2)
\tat com.example.lab.C.c(C.java:3)
";
        assert_eq!(fold(input, &pkgs(), 0), input);
    }

    #[test]
    fn user_mode_folds_unknown_libraries_as_other() {
        let input = "\
java.lang.RuntimeException: x
\tat com.example.lab.A.a(A.java:1)
\tat com.acme.lib.B.b(B.java:2)
\tat io.netty.C.c(C.java:3)
";
        let expected = "\
java.lang.RuntimeException: x
\tat com.example.lab.A.a(A.java:1)
\t… 2 frames omitted (other)
";
        assert_eq!(fold(input, &pkgs(), 0), expected);
    }

    #[test]
    fn conservative_mode_keeps_unknown_frames() {
        let input = "\
java.lang.RuntimeException: x
\tat org.springframework.A.a(A.java:1)
\tat org.springframework.B.b(B.java:2)
\tat org.springframework.C.c(C.java:3)
\tat com.acme.app.D.d(D.java:4)
\tat jdk.internal.E.e(E.java:5)
\tat java.lang.F.f(F.java:6)
";
        let expected = "\
java.lang.RuntimeException: x
\tat org.springframework.A.a(A.java:1)
\t… 2 frames omitted (spring)
\tat com.acme.app.D.d(D.java:4)
\t… 2 frames omitted (jdk)
";
        assert_eq!(fold(input, &[], 0), expected);
    }

    #[test]
    fn cglib_prefix_wins_over_spring() {
        let input = "\
java.lang.RuntimeException: x
\tat com.example.lab.A.a(A.java:1)
\tat org.springframework.cglib.proxy.MethodProxy.invokeSuper(MethodProxy.java:258)
\tat org.springframework.context.X.intercept(X.java:400)
";
        assert!(fold(input, &pkgs(), 0).contains("\t… 2 frames omitted (spring, cglib)"));
    }

    // ── 規則：Caused by／Suppressed／... N more 一律保留 ─────────────────

    #[test]
    fn keeps_cause_chain_suppressed_and_more_lines() {
        let input = "\
java.lang.IllegalStateException: top
\tat org.springframework.A.a(A.java:1)
\tat org.springframework.B.b(B.java:2)
\tat org.springframework.C.c(C.java:3)
\tSuppressed: java.io.IOException: close failed
\t\tat org.hibernate.S.s(S.java:1)
\t\tat org.hibernate.T.t(T.java:2)
\t\tat org.hibernate.U.u(U.java:3)
\t\t... 3 more
Caused by: java.lang.RuntimeException: middle
\tat com.example.lab.M.m(M.java:5)
\t... 3 more
Caused by: com.example.lab.RootException: root
\tat org.springframework.R.r(R.java:9)
\t... 106 common frames omitted
";
        let expected = "\
java.lang.IllegalStateException: top
\tat org.springframework.A.a(A.java:1)
\t… 2 frames omitted (spring)
\tSuppressed: java.io.IOException: close failed
\t\tat org.hibernate.S.s(S.java:1)
\t\t… 2 frames omitted (hibernate)
\t\t... 3 more
Caused by: java.lang.RuntimeException: middle
\tat com.example.lab.M.m(M.java:5)
\t... 3 more
Caused by: com.example.lab.RootException: root
\tat org.springframework.R.r(R.java:9)
\t... 106 common frames omitted
";
        assert_eq!(fold(input, &pkgs(), 0), expected);
    }

    // ── 規則：單段上限，最底層 cause 不截斷 ───────────────────────────────

    /// 一段交錯的 frame：使用者 frame 之間夾單一框架 frame，所以不會被一般規則折疊。
    fn interleaved(indent: &str, n: usize) -> String {
        (0..n)
            .map(|i| {
                if i % 2 == 0 {
                    format!("{indent}at com.example.lab.U{i}.u(U.java:{i})\n")
                } else {
                    format!("{indent}at org.springframework.S{i}.s(S.java:{i})\n")
                }
            })
            .collect()
    }

    #[test]
    fn cap_folds_middle_of_non_bottom_segment() {
        let input = format!(
            "java.lang.RuntimeException: top\n{}Caused by: java.lang.Error: root\n\tat com.example.lab.R.r(R.java:1)\n",
            interleaved("\t", 11)
        );
        let out = fold(&input, &pkgs(), 5);
        let expected = "\
java.lang.RuntimeException: top
\tat com.example.lab.U0.u(U.java:0)
\tat org.springframework.S1.s(S.java:1)
\t… 7 frames omitted (spring, other)
\tat org.springframework.S9.s(S.java:9)
\tat com.example.lab.U10.u(U.java:10)
Caused by: java.lang.Error: root
\tat com.example.lab.R.r(R.java:1)
";
        assert_eq!(out, expected);
    }

    #[test]
    fn cap_never_truncates_bottom_cause() {
        let input = format!(
            "java.lang.RuntimeException: top\n\tat com.example.lab.A.a(A.java:1)\nCaused by: java.lang.Error: root\n{}\t... 4 more\n",
            interleaved("\t", 11)
        );
        assert_eq!(fold(&input, &pkgs(), 5), input);
    }

    #[test]
    fn cap_merges_adjacent_markers_into_the_middle() {
        // 保留、折疊、保留、折疊……：中段兩側的標記要併進中段，不能出現兩個相連的標記。
        let mut seg = String::new();
        for i in 0..6 {
            seg.push_str(&format!("\tat com.example.lab.U{i}.u(U.java:{i})\n"));
            seg.push_str(&format!("\tat org.junit.A{i}.a(A.java:1)\n"));
            seg.push_str(&format!("\tat org.junit.B{i}.b(B.java:2)\n"));
        }
        let input = format!("java.lang.X: top\n{seg}Caused by: java.lang.Y: root\n");
        let out = fold(&input, &pkgs(), 4);
        let frames: Vec<&str> = out
            .lines()
            .skip(1)
            .take_while(|l| l.starts_with('\t'))
            .collect();
        assert!(frames.len() <= 4, "{out}");
        assert!(
            !frames
                .windows(2)
                .any(|w| w[0].contains('…') && w[1].contains('…')),
            "{out}"
        );
        assert_eq!(frames[0], "\tat com.example.lab.U0.u(U.java:0)");
        assert!(out.ends_with("Caused by: java.lang.Y: root\n"));
    }

    #[test]
    fn bottom_detection_looks_past_blank_lines() {
        // Gradle exceptionFormat full：段落與 `Caused by:` 之間隔一個空白行。
        let input = format!(
            "    java.lang.RuntimeException: top\n{}\n        Caused by:\n        java.lang.Error: root\n{}",
            interleaved("        ", 9),
            interleaved("            ", 9)
        );
        let out = fold(&input, &pkgs(), 3);
        let blocks: Vec<&str> = out.split("Caused by:").collect();
        assert!(
            blocks[0].contains("frames omitted"),
            "top segment is capped: {out}"
        );
        assert!(
            !blocks[1].contains("frames omitted"),
            "root is never capped: {out}"
        );
        assert!(
            blocks[0].ends_with("\n\n        "),
            "blank line kept: {out:?}"
        );
    }

    // ── 邊界情況 ────────────────────────────────────────────────────────

    #[test]
    fn truncated_stack_at_end_of_input() {
        let input = "\
java.lang.RuntimeException: x
\tat com.example.lab.A.a(A.java:1)
\tat org.junit.B.b(B.java:2)
\tat org.junit.C.c(C.java:3)";
        let expected = "\
java.lang.RuntimeException: x
\tat com.example.lab.A.a(A.java:1)
\t… 2 frames omitted (junit)";
        assert_eq!(fold(input, &pkgs(), 0), expected);
    }

    #[test]
    fn orphan_frames_without_header_are_folded_too() {
        let input = "\tat org.junit.A.a(A.java:1)\n\tat org.junit.B.b(B.java:2)\n\tat org.junit.C.c(C.java:3)\n";
        assert_eq!(
            fold(input, &pkgs(), 0),
            "\tat org.junit.A.a(A.java:1)\n\t… 2 frames omitted (junit)\n"
        );
    }

    #[test]
    fn windows_line_endings() {
        let input = "java.lang.X: boom\r\n\tat com.example.lab.A.a(A.java:1)\r\n\tat org.junit.B.b(B.java:2)\r\n\tat org.junit.C.c(C.java:3)\r\n\t... 2 more\r\nBUILD FAILURE\r\n";
        let expected = "java.lang.X: boom\r\n\tat com.example.lab.A.a(A.java:1)\r\n\t… 2 frames omitted (junit)\r\n\t... 2 more\r\nBUILD FAILURE\r\n";
        assert_eq!(fold(input, &pkgs(), 0), expected);
    }

    #[test]
    fn mixed_tab_and_space_indentation() {
        let input = "\
    java.lang.X: boom
    \tat com.example.lab.A.a(A.java:1)
        at org.springframework.B.b(B.java:2)
    \tat org.springframework.C.c(C.java:3)
";
        let expected = "\
    java.lang.X: boom
    \tat com.example.lab.A.a(A.java:1)
        … 2 frames omitted (spring)
";
        assert_eq!(fold(input, &pkgs(), 0), expected);
    }

    #[test]
    fn gradle_app_prefix_is_stripped_before_package_check() {
        let input = "\
    org.opentest4j.AssertionFailedError: expected: <1050> but was: <950>
        at app//org.junit.jupiter.api.AssertionFailureBuilder.build(AssertionFailureBuilder.java:151)
        at app//org.junit.jupiter.api.AssertionFailureBuilder.buildAndThrow(AssertionFailureBuilder.java:132)
        at app//org.junit.jupiter.api.AssertEquals.failNotEqual(AssertEquals.java:197)
        at app//com.example.lab.fail.single.PriceRoundingTest.discountRoundsHalfUp(PriceRoundingTest.java:20)
";
        let expected = "\
    org.opentest4j.AssertionFailedError: expected: <1050> but was: <950>
        at app//org.junit.jupiter.api.AssertionFailureBuilder.build(AssertionFailureBuilder.java:151)
        … 2 frames omitted (junit)
        at app//com.example.lab.fail.single.PriceRoundingTest.discountRoundsHalfUp(PriceRoundingTest.java:20)
";
        assert_eq!(fold(input, &pkgs(), 0), expected);
    }

    #[test]
    fn frame_after_more_line_starts_a_new_segment() {
        let input = "\
java.lang.X: a
\tat org.junit.A.a(A.java:1)
\t... 1 more
\tat org.junit.B.b(B.java:2)
\tat org.junit.C.c(C.java:3)
\tat org.junit.D.d(D.java:4)
";
        let expected = "\
java.lang.X: a
\tat org.junit.A.a(A.java:1)
\t... 1 more
\tat org.junit.B.b(B.java:2)
\t… 2 frames omitted (junit)
";
        assert_eq!(fold(input, &pkgs(), 0), expected);
    }

    #[test]
    fn streaming_matches_fold_all_and_emits_non_trace_lines_immediately() {
        let pkgs = pkgs();
        let input = "\
before
java.lang.X: boom
\tat org.junit.A.a(A.java:1)
\tat org.junit.B.b(B.java:2)
\tat org.junit.C.c(C.java:3)

after";
        let mut folder = StackTraceFolder::new(opts(&pkgs, 10));
        assert_eq!(folder.feed_line("before"), vec!["before"]);
        let mut out = vec!["before".to_string()];
        for line in input.lines().skip(1) {
            out.extend(folder.feed_line(line));
        }
        out.extend(folder.finish());
        assert_eq!(out.join("\n"), fold(input, &pkgs, 10));
    }

    // ── 真實 fixture（WP-1A）──────────────────────────────────────────

    const CAUSE_TYPES: &[&str] = &[
        "OrderProcessingException",
        "IllegalStateException",
        "UncheckedIOException",
        "IOException",
        "LabDataException",
    ];

    fn assert_structure_kept(raw: &str, out: &str) {
        let is_structural = |l: &str| {
            let t = l.trim_start();
            t.starts_with("Caused by:")
                || t.starts_with("Suppressed:")
                || MORE_RE.is_match(l.trim_end())
                || (!t.is_empty() && !is_frame(l.trim_end()))
        };
        assert_eq!(
            lines_matching(raw, is_structural),
            lines_matching(out, |l| is_structural(l)
                && !l.trim_start().starts_with("… ")),
            "non-frame lines must survive unchanged and in order"
        );
        let user_frames = |t: &str| {
            lines_matching(t, |l| {
                is_frame(l.trim_end()) && class_of(l).starts_with(LAB)
            })
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
        };
        assert_eq!(
            user_frames(raw),
            user_frames(out),
            "user frames are all kept"
        );
    }

    /// fixture 是 Windows 上擷取的 CRLF 原檔（`.gitattributes` 設 `-text`）；
    /// 精確比對前先把輸出的 `\r\n` 換成 `\n`，`\r` 的保留另由 `windows_line_endings` 驗證。
    fn lf(s: &str) -> String {
        s.replace("\r\n", "\n")
    }

    #[test]
    fn fixture_mvn_deep_cause_chain() {
        let raw = include_str!("../../../tests/fixtures/jvm_lab/mvn_test_deep_cause_raw.txt");
        let out = lf(&fold(raw, &pkgs(), 10));
        let raw = &lf(raw);
        assert_structure_kept(raw, &out);
        assert_invariants(raw, &out);
        for ty in CAUSE_TYPES {
            assert!(out.contains(ty), "{ty} missing");
        }
        assert_eq!(out.matches("Caused by:").count(), 4);
        // 頂層：3 個 jdk frame 收成一行，前面的使用者 frame 保留
        assert!(
            out.contains("\t… 3 frames omitted (jdk)\nCaused by: java.lang.IllegalStateException")
        );
    }

    #[test]
    fn fixture_gradle_deep_cause_chain_full_format() {
        let raw = include_str!(
            "../../../tests/fixtures/jvm_lab/gradlew_test_deep_cause_testlogging_raw.txt"
        );
        let out = fold(raw, &pkgs(), 10);
        assert_structure_kept(raw, &out);
        assert_invariants(raw, &out);
        for ty in CAUSE_TYPES {
            assert!(out.contains(ty), "{ty} missing");
        }
        // 全是使用者 frame，沒有可省略的東西
        assert_eq!(out, raw);
    }

    #[test]
    fn fixture_gradle_single_fail_keeps_assertion_and_user_frame() {
        let raw = include_str!(
            "../../../tests/fixtures/jvm_lab/gradlew_test_single_fail_testlogging_raw.txt"
        );
        let out = lf(&fold(raw, &pkgs(), 10));
        let raw = &lf(raw);
        assert_structure_kept(raw, &out);
        assert_invariants(raw, &out);
        assert!(out.contains("org.opentest4j.AssertionFailedError: discounted total should round half up ==> expected: <1050> but was: <950>"));
        assert!(out.contains("        … 4 frames omitted (junit)\n"));
    }

    /// 回傳 (stack trace 部分的節省率, 整個檔案的節省率)。
    ///
    /// 20% 門檻只套在 stack trace 部分（原文的 frame 行 vs 輸出的 frame 行加標記行）：
    /// 這些 fixture 大半是 Spring INFO log 與 condition report，那些不歸 folder 處理，
    /// 整個檔案的節省率由接入的 WP（3M／3G／4x）負責。
    fn assert_spring_fixture(raw: &str, pkgs: &[String]) -> (f64, f64) {
        let out = lf(&fold(raw, pkgs, 10));
        let raw = &lf(raw);
        assert_structure_kept(raw, &out);
        assert_invariants(raw, &out);
        assert!(
            out.contains("LabConfigException: missing required property 'lab.payment.api-key'")
        );

        let is_marker = |l: &str| l.trim_start().starts_with("… ");
        let trace_tokens =
            |t: &str| count_tokens(&lines_matching(t, |l| is_frame(l) || is_marker(l)).join("\n"));
        let pct = |a: usize, b: usize| 100.0 - b as f64 / a as f64 * 100.0;
        let trace = pct(trace_tokens(raw), trace_tokens(&out));
        let whole = pct(count_tokens(raw), count_tokens(&out));
        assert!(
            trace >= 20.0,
            "expected ≥20% savings on stack traces, got {trace:.1}%"
        );
        assert!(whole > 0.0);
        (trace, whole)
    }

    #[test]
    fn fixture_mvn_springboot_fail_savings() {
        let raw = include_str!("../../../tests/fixtures/jvm_lab/mvn_test_springboot_fail_raw.txt");
        let user = assert_spring_fixture(raw, &pkgs());
        let conservative = assert_spring_fixture(raw, &[]);
        eprintln!(
            "mvn springboot (trace%, whole%): user {user:.1?} conservative {conservative:.1?}"
        );
    }

    #[test]
    fn fixture_gradle_springboot_fail_savings() {
        let raw = include_str!(
            "../../../tests/fixtures/jvm_lab/gradlew_test_springboot_fail_testlogging_raw.txt"
        );
        let user = assert_spring_fixture(raw, &pkgs());
        let conservative = assert_spring_fixture(raw, &[]);
        eprintln!(
            "gradle springboot (trace%, whole%): user {user:.1?} conservative {conservative:.1?}"
        );
    }

    /// 性質測試（提案第 6 節）：每個 WP-1A fixture、使用者／保守模式、不同上限，
    /// `fold_all` 的輸出都要通過不變式檢查。上限 3 會讓中段標記真的出現。
    #[test]
    fn every_fixture_passes_invariants() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/jvm_lab");
        let mut checked = 0;
        for entry in std::fs::read_dir(&dir).expect("jvm_lab fixtures") {
            let path = entry.expect("dir entry").path();
            if !path.to_string_lossy().ends_with("_raw.txt") {
                continue;
            }
            let raw = std::fs::read_to_string(&path).expect("utf-8 fixture");
            for pkgs in [pkgs(), Vec::new()] {
                for max in [0, 3, 10] {
                    let out = fold(&raw, &pkgs, max);
                    let result = std::panic::catch_unwind(|| assert_invariants(&raw, &out));
                    assert!(
                        result.is_ok(),
                        "{} (user_packages {pkgs:?}, max {max})",
                        path.display()
                    );
                }
            }
            checked += 1;
        }
        assert!(
            checked >= 20,
            "expected the WP-1A fixtures, found {checked}"
        );
    }

    /// 反向確認不變式檢查在真實輸出上不是空轉：弄壞 folder 的輸出，檢查器要抓到。
    #[test]
    fn invariants_catch_broken_fold_output() {
        use crate::cmds::jvm::invariants::{CAUSE_CHAIN, OMISSION_MARKER, check_invariants};
        let raw = include_str!("../../../tests/fixtures/jvm_lab/mvn_test_springboot_fail_raw.txt");
        let out = fold(raw, &pkgs(), 10);
        let rules = |broken: &str| -> Vec<&'static str> {
            check_invariants(raw, broken)
                .into_iter()
                .map(|v| v.rule)
                .collect()
        };
        let is_marker = |l: &str| l.trim_start().starts_with("… ");

        // 刪掉所有標記
        let no_markers: String = out
            .split_inclusive('\n')
            .filter(|l| !is_marker(l))
            .collect();
        let v = rules(&no_markers);
        assert!(
            !v.is_empty() && v.iter().all(|r| *r == OMISSION_MARKER),
            "{v:?}"
        );

        // 標記的數字少 1
        let off_by_one = MARKER_NUM_RE.replace_all(&out, |c: &regex::Captures| {
            format!("… {} frames", c[1].parse::<usize>().expect("digits") - 1)
        });
        assert!(rules(&off_by_one).contains(&OMISSION_MARKER));

        // 刪掉一個 `Caused by:` 段落的標頭行
        let no_cause: String = out
            .split_inclusive('\n')
            .filter(|l| !l.starts_with("Caused by: java.lang.IllegalStateException: payment"))
            .collect();
        assert!(rules(&no_cause).contains(&CAUSE_CHAIN));
    }

    static MARKER_NUM_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"… (\d+) frames").unwrap());
}
