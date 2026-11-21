//! 過濾結果的不變式檢查（只在測試時編譯；`mod.rs` 以 `#[cfg(test)]` 宣告）。
//!
//! 介面依計畫書第 5.5 節凍結：[`check_invariants`]、[`assert_invariants`]。
//! 檢查的是提案第 5 節第 3、4 條；**刻意不重用 `stack_trace.rs` 的解析程式**，
//! 獨立實作，避免兩邊犯同一個錯而互相掩蓋。
//!
//! ## 使用方式
//!
//! ```ignore
//! crate::cmds::jvm::invariants::assert_invariants(raw, &filtered);
//! ```
//!
//! `raw` 要用執行器實際交給過濾器的形式：**stdout 後接 stderr**（G13，`src/core/stream.rs`
//! 分開擷取再串接），不是終端上交錯的順序。這樣 stderr 被過濾器整段丟掉時才抓得到。
//! `tests/fixtures/jvm_lab/` 的 fixture 是以 `2>&1` 擷取的交錯版本，用它們測試時要知道這個差異。
//! 完整輸出提示行（`[full output: …]`）不影響檢查，有沒有都可以。
//!
//! ## 規則
//!
//! 比對前每一行先正規化：去掉行尾 `\r` 與 ANSI 色碼；再取「核心」：去掉前後空白、
//! Maven 的 `[ERROR] `／`[WARNING] `／`[INFO] ` 標籤、Spring Boot log 的
//! 「時間戳 等級 PID --- [執行緒] logger :」前綴、行尾的 ` -> [Help N]`。
//! 所以過濾器剝掉這些前綴不算遺失。
//!
//! | 規則名稱 | 內容 |
//! |---|---|
//! | [`WHITELIST`] | 原文中含 `ERROR`、`FAILURE`、`Exception`、`Caused by:`、`BUILD FAILED` 的行（frame 除外），核心必須出現在過濾結果的某一行裡。允許的減少方式：① 重複行（出現一次就算保留，可以帶次數標記）；② [`MAVEN_BOILERPLATE`] 的說明樣板；③ 原文該行所在位置，過濾結果有省略標記（`… +N more`、`… N lines omitted` 這類帶數字的標記）。 |
//! | [`CAUSE_CHAIN`] | 過濾結果中每個保留下來的例外（標頭的核心與原文某個例外相同），`Caused by:`／`Suppressed:` 的序列必須和原文完全一致。整個例外被丟掉不歸這條管（由 WHITELIST 與 ROOT_CAUSE 把關）。 |
//! | [`ROOT_CAUSE`] | 原文中每條例外鏈的根因（主鏈最後一個 `Caused by:`；沒有就是標頭）的完整類別名稱，至少出現在過濾結果一次。`Suppressed:` 底下的 cause 不算主鏈。 |
//! | [`OMISSION_MARKER`] | 保留下來的例外，每一段（標頭或 cause 底下）的 frame：保留的 frame 必須是原文 frame 的子序列；每一處被省略的連續 frame，在同一位置必須有凍結格式的標記 `… N frames omitted (群組)`，而且 N 等於實際省略的數量。原生的 `... N more` 不算過濾器的省略。 |
//!
//! ## 例外的辨識（獨立實作）
//!
//! - 標頭：核心以完整類別名稱開頭、類別名稱以 `Exception`／`Error`／`Throwable`／`Failure`
//!   結尾，後面接 `:`、` at 檔案:行`（Gradle 預設格式）或什麼都沒有。也認 `Exception in thread "…" `。
//! - `Caused by:`／`Suppressed:` 後面是空的時（Gradle `exceptionFormat full`），型別在下一個非空白行。
//! - 標頭或 cause 之後、第一個 frame 之前的非空白行視為多行訊息；空白行之後出現的非 frame 行結束這條鏈。
//! - 已知限制：訊息中間有空白行時，空白行之後的 frame 不會歸到這條鏈（只會少檢查，不會誤報）。

use regex::Regex;
use std::collections::HashMap;
use std::sync::LazyLock;

/// 規則：白名單行不得無聲消失。
pub(crate) const WHITELIST: &str = "whitelist";
/// 規則：保留的例外，cause 鏈完整。
pub(crate) const CAUSE_CHAIN: &str = "cause-chain";
/// 規則：每一種根因例外類型至少出現一次。
pub(crate) const ROOT_CAUSE: &str = "root-cause";
/// 規則：每一處省略的 frame 都有正確的標記。
pub(crate) const OMISSION_MARKER: &str = "omission-marker";

/// 白名單關鍵字（提案第 5 節第 3 條），區分大小寫。
const KEYWORDS: &[&str] = &[
    "ERROR",
    "FAILURE",
    "Exception",
    "Caused by:",
    "BUILD FAILED",
];

/// 允許整行丟掉的 Maven 說明樣板（比對核心）。`[Help N] <網址>` 與
/// `See <路徑> for the individual test results.` 含可變部分，由 [`BOILERPLATE_RE`] 處理。
pub(crate) const MAVEN_BOILERPLATE: &[&str] = &[
    "To see the full stack trace of the errors, re-run Maven with the -e switch.",
    "Re-run Maven using the -X switch to enable full debug logging.",
    "For more information about the errors and possible solutions, please read the following articles:",
    "See dump files (if any exist) [date].dump, [date]-jvmRun[N].dump and [date].dumpstream.",
];

static ANSI_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").unwrap());
static TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:\[(?:ERROR|WARNING|WARN|INFO|DEBUG)\]\s*)+").unwrap());
/// `2026-11-20T22:08:04.502+08:00 ERROR 18460 --- [lab] [  main] o.s.boot.SpringApplication : `
static SPRING_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}[.,]\d+\S*\s+(?:ERROR|WARN|INFO|DEBUG|TRACE)\s+\d+\s+---\s+(?:\[[^\]]*\]\s*)*\S+\s*:(?:\s|$)",
    )
    .unwrap()
});
static HELP_SUFFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*->\s*\[Help \d+\]$").unwrap());
static BOILERPLATE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:->\s*)?\[Help \d+\](?:\s+\S+)?|See .+ for the individual test results\.)$")
        .unwrap()
});
/// frame（套在核心上）：`at 類別.方法(位置)`，可接 logback 的 ` ~[jar:版本]`。
static FRAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^at ([^\s()]+\([^()]*\))(?:\s+~?\[[^\]]*\])?$").unwrap());
/// Java 原生 `... N more` 與 logback `... N common frames omitted`：不是過濾器的省略。
static NATIVE_MORE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\.\.\. \d+ (?:more|common frames omitted)$").unwrap());
/// 凍結的 frame 省略標記（計畫 5.1）。
static FRAME_MARKER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^… (\d+) frames omitted \([a-z]+(?:, [a-z]+)*\)$").unwrap());
/// 一般的省略標記：帶數字的 `…`、`+N more`、`N … omitted`。
static GAP_MARKER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"…\s*\+?\d+|\+\d+ more\b|\b\d+ (?:[\w-]+ )*omitted\b").unwrap());
static EXC_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"^(?:Exception in thread "[^"]*" )?((?:[A-Za-z_$][\w$]*\.)+[A-Z][\w$]*(?:Exception|Error|Throwable|Failure))(?::(?:\s.*)?|\s+at\s+\S+)?$"#,
    )
    .unwrap()
});
static CAUSED_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^Caused by:\s*(.*)$").unwrap());
static SUPPRESSED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Suppressed:\s*(.*)$").unwrap());

/// 一筆不變式違反。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Violation {
    /// 違反的規則名稱：[`WHITELIST`]、[`CAUSE_CHAIN`]、[`ROOT_CAUSE`]、[`OMISSION_MARKER`]
    pub rule: &'static str,
    /// 可讀的說明（哪一行、缺了什麼）
    pub detail: String,
}

impl Violation {
    fn new(rule: &'static str, detail: String) -> Self {
        Self { rule, detail }
    }
}

// ── 正規化 ──────────────────────────────────────────────────────────────

struct Line {
    /// 去掉 `\r` 與 ANSI 的原行
    text: String,
    /// 見檔頭「規則」
    core: String,
    /// 前導空白寬度（tab 算 4）
    indent: usize,
}

fn lines_of(text: &str) -> Vec<Line> {
    text.lines()
        .map(|l| {
            let text = ANSI_RE
                .replace_all(l.trim_end_matches('\r'), "")
                .into_owned();
            let indent = text
                .chars()
                .take_while(|c| c.is_whitespace())
                .map(|c| if c == '\t' { 4 } else { 1 })
                .sum();
            Line {
                core: core_of(&text),
                indent,
                text,
            }
        })
        .collect()
}

fn core_of(text: &str) -> String {
    let t = text.trim();
    let t = TAG_RE.replace(t, "");
    let t = SPRING_PREFIX_RE.replace(t.trim(), "");
    let t = HELP_SUFFIX_RE.replace(t.trim(), "");
    t.trim().to_string()
}

fn short(s: &str) -> String {
    const MAX: usize = 120;
    if s.chars().count() <= MAX {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(MAX).collect::<String>())
    }
}

// ── 例外鏈解析 ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Header,
    CausedBy,
    Suppressed,
}

#[derive(Debug)]
enum Item {
    /// frame 的 `類別.方法(位置)`，不含縮排與 logback 後綴
    Frame(String),
    /// 凍結格式標記的 N
    Marker(usize),
}

#[derive(Debug)]
struct Entry {
    kind: Kind,
    /// 完整類別名稱
    ty: String,
    /// 比對用：例外的「類型: 訊息」（不含 `Caused by:`）
    key: String,
    indent: usize,
    /// 0 起算的行號
    line: usize,
    items: Vec<Item>,
}

#[derive(Debug)]
struct Chain {
    entries: Vec<Entry>,
}

impl Chain {
    fn header(&self) -> &Entry {
        &self.entries[0]
    }

    fn seq(&self) -> Vec<(Kind, &str)> {
        self.entries[1..]
            .iter()
            .map(|e| (e.kind, e.key.as_str()))
            .collect()
    }

    /// 主鏈最後一個 cause 的類型；`Suppressed:` 底下（縮排不小於它）的 cause 不算。
    fn root_type(&self) -> &str {
        let mut root = self.header();
        let mut suppressed_indent: Option<usize> = None;
        for e in &self.entries[1..] {
            match e.kind {
                Kind::Suppressed => {
                    suppressed_indent.get_or_insert(e.indent);
                }
                Kind::CausedBy => match suppressed_indent {
                    Some(s) if e.indent >= s => {}
                    _ => {
                        suppressed_indent = None;
                        root = e;
                    }
                },
                Kind::Header => {}
            }
        }
        &root.ty
    }
}

fn exc_type(s: &str) -> Option<String> {
    EXC_RE.captures(s).map(|c| c[1].to_string())
}

fn parse_chains(lines: &[Line]) -> Vec<Chain> {
    let mut chains = Vec::new();
    let mut cur: Option<Chain> = None;
    let mut prev_blank = false;
    let mut i = 0;
    while i < lines.len() {
        let c = lines[i].core.as_str();
        if let Some(chain) = cur.as_mut() {
            if c.is_empty() {
                prev_blank = true;
                i += 1;
                continue;
            }
            let cause = CAUSED_RE
                .captures(c)
                .map(|m| (Kind::CausedBy, m[1].trim().to_string()))
                .or_else(|| {
                    SUPPRESSED_RE
                        .captures(c)
                        .map(|m| (Kind::Suppressed, m[1].trim().to_string()))
                });
            let entry = chain.entries.last_mut().expect("chain has a header");
            if let Some(m) = FRAME_RE.captures(c) {
                entry.items.push(Item::Frame(m[1].to_string()));
            } else if let Some(m) = FRAME_MARKER_RE.captures(c) {
                entry
                    .items
                    .push(Item::Marker(m[1].parse().expect("digits")));
            } else if NATIVE_MORE_RE.is_match(c) {
            } else if let Some((kind, mut rest)) = cause {
                let start = i;
                if rest.is_empty() {
                    // Gradle exceptionFormat full：型別在下一個非空白行
                    if let Some(j) = (i + 1..lines.len()).find(|&j| !lines[j].core.is_empty()) {
                        rest = lines[j].core.clone();
                        i = j;
                    }
                }
                let ty = exc_type(&rest)
                    .unwrap_or_else(|| rest.split_whitespace().next().unwrap_or("").to_string());
                chain.entries.push(Entry {
                    kind,
                    ty,
                    key: rest,
                    indent: lines[start].indent,
                    line: start,
                    items: Vec::new(),
                });
            } else if !prev_blank && entry.items.is_empty() && !EXC_RE.is_match(c) {
                // 多行訊息的後續行
            } else {
                chains.extend(cur.take());
                continue; // 這一行交給下面「鏈外」的處理
            }
            prev_blank = false;
            i += 1;
            continue;
        }

        if let Some(ty) = exc_type(c) {
            cur = Some(Chain {
                entries: vec![Entry {
                    kind: Kind::Header,
                    ty,
                    key: c.to_string(),
                    indent: lines[i].indent,
                    line: i,
                    items: Vec::new(),
                }],
            });
        }
        prev_blank = c.is_empty();
        i += 1;
    }
    chains.extend(cur);
    chains
}

// ── 規則 ────────────────────────────────────────────────────────────────

fn is_whitelisted(line: &Line) -> bool {
    !line.core.is_empty()
        && !FRAME_RE.is_match(&line.core)
        && !NATIVE_MORE_RE.is_match(&line.core)
        && KEYWORDS.iter().any(|k| line.text.contains(k))
}

fn is_boilerplate(core: &str) -> bool {
    MAVEN_BOILERPLATE.contains(&core) || BOILERPLATE_RE.is_match(core)
}

fn is_gap_marker(line: &Line) -> bool {
    !NATIVE_MORE_RE.is_match(&line.core) && GAP_MARKER_RE.is_match(&line.core)
}

/// 原文與過濾結果都恰好出現一次的核心當錨點，取過濾結果行號遞增的最長子序列，
/// 得到 (原文行號, 過濾結果行號) 的單調對應。
fn anchors(raw: &[Line], filtered: &[Line]) -> Vec<(usize, usize)> {
    fn singles(lines: &[Line]) -> HashMap<&str, Option<usize>> {
        let mut m: HashMap<&str, Option<usize>> = HashMap::new();
        for (i, l) in lines.iter().enumerate() {
            if !l.core.is_empty() {
                m.entry(l.core.as_str())
                    .and_modify(|v| *v = None)
                    .or_insert(Some(i));
            }
        }
        m
    }
    let raw_once = singles(raw);
    let filt_once = singles(filtered);
    let pairs: Vec<(usize, usize)> = raw
        .iter()
        .enumerate()
        .filter_map(|(ri, l)| {
            let fi = (*filt_once.get(l.core.as_str())?)?;
            raw_once.get(l.core.as_str())?.map(|_| (ri, fi))
        })
        .collect();

    // 最長遞增子序列（依 fi），O(n log n)
    let mut tails: Vec<usize> = Vec::new(); // pairs 的索引
    let mut prev: Vec<Option<usize>> = vec![None; pairs.len()];
    for (k, &(_, fi)) in pairs.iter().enumerate() {
        let pos = tails.partition_point(|&t| pairs[t].1 < fi);
        prev[k] = pos.checked_sub(1).map(|p| tails[p]);
        if pos == tails.len() {
            tails.push(k);
        } else {
            tails[pos] = k;
        }
    }
    let mut out = Vec::with_capacity(tails.len());
    let mut k = tails.last().copied();
    while let Some(i) = k {
        out.push(pairs[i]);
        k = prev[i];
    }
    out.reverse();
    out
}

fn check_whitelist(raw: &[Line], filtered: &[Line], out: &mut Vec<Violation>) {
    let joined = filtered
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let mut anchor_map: Option<Vec<(usize, usize)>> = None;
    for (ri, line) in raw.iter().enumerate() {
        if !is_whitelisted(line) || is_boilerplate(&line.core) || joined.contains(&line.core) {
            continue;
        }
        let anchors = anchor_map.get_or_insert_with(|| anchors(raw, filtered));
        let p = anchors.partition_point(|&(a, _)| a < ri);
        let from = if p == 0 { 0 } else { anchors[p - 1].1 + 1 };
        let to = anchors.get(p).map_or(filtered.len(), |&(_, f)| f);
        if !filtered[from..to.max(from)].iter().any(is_gap_marker) {
            out.push(Violation::new(
                WHITELIST,
                format!(
                    "raw line {} dropped without an omission marker: `{}`",
                    ri + 1,
                    short(&line.core)
                ),
            ));
        }
    }
}

/// 檢查一段 frame：保留的 frame 是原文的子序列，每處省略都有數量正確的標記。
fn frame_problems(raw: &[Item], filtered: &[Item]) -> Vec<String> {
    let raw: Vec<&str> = raw
        .iter()
        .filter_map(|it| match it {
            Item::Frame(f) => Some(f.as_str()),
            Item::Marker(_) => None,
        })
        .collect();
    fn settle(gap: usize, pending: usize, at: &str, problems: &mut Vec<String>) {
        if gap > 0 && pending == 0 {
            problems.push(format!("{gap} frame(s) omitted without a marker {at}"));
        } else if gap != pending {
            problems.push(format!(
                "marker says {pending} frame(s) omitted but {gap} were {at}"
            ));
        }
    }
    let mut problems = Vec::new();
    let mut r = 0;
    let mut pending = 0usize;
    for it in filtered {
        match it {
            Item::Marker(n) => pending += n,
            Item::Frame(f) => match raw[r..].iter().position(|x| x == f) {
                Some(k) => {
                    settle(
                        k,
                        pending,
                        &format!("before `at {}`", short(f)),
                        &mut problems,
                    );
                    pending = 0;
                    r += k + 1;
                }
                None => problems.push(format!(
                    "frame `at {}` is not in the original (or out of order)",
                    short(f)
                )),
            },
        }
    }
    settle(
        raw.len() - r,
        pending,
        "at the end of the segment",
        &mut problems,
    );
    problems
}

fn check_chains(raw_chains: &[Chain], filt_chains: &[Chain], out: &mut Vec<Violation>) {
    let mut by_header: HashMap<&str, Vec<&Chain>> = HashMap::new();
    for c in raw_chains {
        by_header
            .entry(c.header().key.as_str())
            .or_default()
            .push(c);
    }

    for fc in filt_chains {
        let Some(candidates) = by_header.get(fc.header().key.as_str()) else {
            continue; // 標頭被改寫或不在原文：不歸這兩條規則管
        };
        let where_ = format!(
            "exception `{}` (filtered line {})",
            short(&fc.header().key),
            fc.header().line + 1
        );
        let seq = fc.seq();
        let same: Vec<&&Chain> = candidates.iter().filter(|c| c.seq() == seq).collect();
        if same.is_empty() {
            let expected = candidates[0].seq();
            let missing: Vec<String> = expected
                .iter()
                .filter(|e| !seq.contains(e))
                .map(|(_, k)| format!("`{}`", short(k)))
                .collect();
            out.push(Violation::new(
                CAUSE_CHAIN,
                format!(
                    "{where_}: {} cause/suppressed entries, original has {}; missing: {}",
                    seq.len(),
                    expected.len(),
                    if missing.is_empty() {
                        "none (order or extra entries differ)".to_string()
                    } else {
                        missing.join(", ")
                    }
                ),
            ));
            continue;
        }

        // 同一個例外在原文可能出現多次（Maven 常印 2～3 次）：取問題最少的那一份比對。
        let best = same
            .iter()
            .map(|rc| {
                rc.entries
                    .iter()
                    .zip(&fc.entries)
                    .flat_map(|(re, fe)| {
                        frame_problems(&re.items, &fe.items)
                            .into_iter()
                            .map(move |p| format!("in `{}`: {p}", short(&fe.key)))
                    })
                    .collect::<Vec<_>>()
            })
            .min_by_key(Vec::len)
            .unwrap_or_default();
        out.extend(
            best.into_iter()
                .map(|p| Violation::new(OMISSION_MARKER, format!("{where_} {p}"))),
        );
    }
}

fn check_root_causes(raw_chains: &[Chain], filtered: &[Line], out: &mut Vec<Violation>) {
    let mut seen: Vec<&str> = Vec::new();
    for c in raw_chains {
        let ty = c.root_type();
        if !ty.is_empty() && !seen.contains(&ty) {
            seen.push(ty);
        }
    }
    for ty in seen {
        if !filtered.iter().any(|l| l.text.contains(ty)) {
            out.push(Violation::new(
                ROOT_CAUSE,
                format!("root cause type `{ty}` does not appear in the filtered output"),
            ));
        }
    }
}

/// 比對原文與過濾結果，回傳所有違反。規則見檔頭。
pub(crate) fn check_invariants(raw: &str, filtered: &str) -> Vec<Violation> {
    let raw_lines = lines_of(raw);
    let filt_lines = lines_of(filtered);
    let raw_chains = parse_chains(&raw_lines);
    let filt_chains = parse_chains(&filt_lines);

    let mut out = Vec::new();
    check_whitelist(&raw_lines, &filt_lines, &mut out);
    check_chains(&raw_chains, &filt_chains, &mut out);
    check_root_causes(&raw_chains, &filt_lines, &mut out);
    out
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

    fn rules(raw: &str, filtered: &str) -> Vec<&'static str> {
        check_invariants(raw, filtered)
            .into_iter()
            .map(|v| v.rule)
            .collect()
    }

    fn details(raw: &str, filtered: &str) -> String {
        check_invariants(raw, filtered)
            .iter()
            .map(|v| format!("[{}] {}", v.rule, v.detail))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 三層的鏈：頂層有 3 個框架 frame，最底層 cause 是使用者例外。
    const TRACE: &str = "\
java.lang.IllegalStateException: top
\tat com.example.lab.A.a(A.java:1)
\tat org.springframework.B.b(B.java:2)
\tat org.springframework.C.c(C.java:3)
\tat org.junit.D.d(D.java:4)
Caused by: java.io.IOException: middle
\tat com.example.lab.E.e(E.java:5)
\t... 4 more
Caused by: com.example.lab.RootException: root
\tat com.example.lab.F.f(F.java:6)
\t... 5 more
";

    // ── 正規化 ────────────────────────────────────────────────────────────

    #[test]
    fn core_strips_prefixes_cr_and_ansi() {
        let raw = [
            "[ERROR] BUILD FAILURE\r",
            "\x1b[1;31m[ERROR]\x1b[m Tests run: 1",
            "2026-11-20T22:08:04.502+08:00 ERROR 18460 --- [lab] [           main] o.s.boot.SpringApplication               : Application run failed",
            "[ERROR] Failed to execute goal x -> [Help 1]",
            "2026-11-20T22:08:04.479+08:00  INFO 18460 --- [lab] [           main] .s.b.a.l.ConditionEvaluationReportLogger : ",
            "\tat a.B.c(B.java:1)\r",
        ]
        .join("\n");
        let cores: Vec<String> = lines_of(&raw).into_iter().map(|l| l.core).collect();
        assert_eq!(
            cores,
            [
                "BUILD FAILURE",
                "Tests run: 1",
                "Application run failed",
                "Failed to execute goal x",
                "",
                "at a.B.c(B.java:1)"
            ]
        );
    }

    #[test]
    fn identical_output_has_no_violations() {
        assert!(check_invariants(TRACE, TRACE).is_empty());
        assert!(check_invariants("", "").is_empty());
        let crlf_ansi = TRACE
            .replace('\n', "\r\n")
            .replace("top", "\x1b[31mtop\x1b[0m");
        assert!(
            check_invariants(TRACE, &crlf_ansi).is_empty(),
            "{}",
            details(TRACE, &crlf_ansi)
        );
    }

    // ── WHITELIST ─────────────────────────────────────────────────────────

    #[test]
    fn whitelist_line_dropped_silently_is_reported() {
        let raw = "[INFO] Building lab\n[ERROR] Tests run: 3, Failures: 1 <<< FAILURE!\n[ERROR] BUILD FAILURE\n";
        assert!(
            check_invariants(
                raw,
                "Tests run: 3, Failures: 1 <<< FAILURE!\nBUILD FAILURE\n"
            )
            .is_empty()
        );
        let v = check_invariants(raw, "Tests run: 3, Failures: 1 <<< FAILURE!\n");
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].rule, WHITELIST);
        assert!(v[0].detail.contains("raw line 3") && v[0].detail.contains("BUILD FAILURE"));
        // 不含關鍵字的行可以無聲丟掉；關鍵字區分大小寫
        assert!(check_invariants("[INFO] Building lab\nsome error here\n", "").is_empty());
    }

    #[test]
    fn whitelist_allows_dedup_with_count() {
        let raw = "ERROR connection refused\nERROR connection refused\nERROR connection refused\n";
        assert!(check_invariants(raw, "ERROR connection refused (×3)\n").is_empty());
    }

    #[test]
    fn whitelist_allows_maven_boilerplate() {
        let raw = "\
[ERROR] Failed to execute goal org.apache.maven.plugins:maven-surefire-plugin:3.5.6:test (default-test) on project lab: There are test failures.
[ERROR]
[ERROR] See D:\\lab\\target\\surefire-reports for the individual test results.
[ERROR] See dump files (if any exist) [date].dump, [date]-jvmRun[N].dump and [date].dumpstream.
[ERROR] -> [Help 1]
[ERROR]
[ERROR] To see the full stack trace of the errors, re-run Maven with the -e switch.
[ERROR] Re-run Maven using the -X switch to enable full debug logging.
[ERROR]
[ERROR] For more information about the errors and possible solutions, please read the following articles:
[ERROR] [Help 1] http://cwiki.apache.org/confluence/display/MAVEN/MojoFailureException
";
        let filtered = "Failed to execute goal org.apache.maven.plugins:maven-surefire-plugin:3.5.6:test (default-test) on project lab: There are test failures.\n";
        assert!(
            check_invariants(raw, filtered).is_empty(),
            "{}",
            details(raw, filtered)
        );
        // 說明樣板以外的行照樣要保留
        assert_eq!(rules(raw, ""), [WHITELIST]);
    }

    #[test]
    fn whitelist_allows_marker_at_the_same_position_only() {
        let raw = "start\nERROR a\nERROR b\nERROR c\nend\n";
        assert!(check_invariants(raw, "start\nERROR a\n… +2 more\nend\n").is_empty());
        assert!(check_invariants(raw, "start\nERROR a\n… 2 lines omitted\nend\n").is_empty());
        // 標記不在被丟掉的位置：b、c 各一筆
        assert_eq!(
            rules(raw, "start\nERROR a\nend\n… +2 more\n"),
            [WHITELIST, WHITELIST]
        );
        // 原生的 `... N common frames omitted` 不算過濾器的標記
        assert_eq!(
            rules(raw, "start\nERROR a\n\t... 2 common frames omitted\nend\n"),
            [WHITELIST, WHITELIST]
        );
    }

    #[test]
    fn whitelist_ignores_frames_and_stripped_prefixes() {
        let raw = "\
2026-11-20T22:08:04.502+08:00 ERROR 18460 --- [lab] [           main] o.s.boot.SpringApplication               : Application run failed
[ERROR] Failed to execute goal x -> [Help 1]
\tat com.example.lab.web.LabExceptionHandler.handle(LabExceptionHandler.java:9)
";
        // frame 的省略歸 OMISSION_MARKER 管；這裡沒有例外標頭，所以不檢查
        let filtered = "ERROR Application run failed\nFailed to execute goal x\n";
        assert!(
            check_invariants(raw, filtered).is_empty(),
            "{}",
            details(raw, filtered)
        );
    }

    // ── CAUSE_CHAIN ───────────────────────────────────────────────────────

    #[test]
    fn missing_middle_cause_is_reported() {
        let filtered = TRACE.replace(
            "Caused by: java.io.IOException: middle\n\tat com.example.lab.E.e(E.java:5)\n\t... 4 more\n",
            "… +3 more\n",
        );
        let v = check_invariants(TRACE, &filtered);
        assert_eq!(
            v.iter().map(|v| v.rule).collect::<Vec<_>>(),
            [CAUSE_CHAIN],
            "{v:?}"
        );
        assert!(v[0].detail.contains("java.io.IOException: middle"), "{v:?}");
        assert!(v[0].detail.contains("filtered line 1"), "{v:?}");
    }

    #[test]
    fn dropped_suppressed_is_reported() {
        let raw = "\
java.lang.IllegalStateException: top
\tat com.example.lab.A.a(A.java:1)
\tSuppressed: java.io.IOException: close failed
\t\tat com.example.lab.S.s(S.java:1)
Caused by: java.lang.RuntimeException: root
\tat com.example.lab.R.r(R.java:2)
";
        let filtered = "\
java.lang.IllegalStateException: top
\tat com.example.lab.A.a(A.java:1)
Caused by: java.lang.RuntimeException: root
\tat com.example.lab.R.r(R.java:2)
";
        assert_eq!(rules(raw, filtered), [WHITELIST, CAUSE_CHAIN]);
    }

    #[test]
    fn gradle_full_format_cause_on_next_line() {
        let raw = "\
    java.lang.IllegalStateException: persisting order 42 failed
        at app//com.example.lab.A.a(A.java:1)

        Caused by:
        java.io.UncheckedIOException: journal write failed
            at app//com.example.lab.B.b(B.java:2)
            ... 1 more

            Caused by:
            java.io.IOException: append failed
                at app//com.example.lab.C.c(C.java:3)
                ... 2 more
";
        let chains = parse_chains(&lines_of(raw));
        assert_eq!(chains.len(), 1);
        assert_eq!(
            chains[0].seq(),
            [
                (
                    Kind::CausedBy,
                    "java.io.UncheckedIOException: journal write failed"
                ),
                (Kind::CausedBy, "java.io.IOException: append failed"),
            ]
        );
        assert!(check_invariants(raw, raw).is_empty());
        let cut = &raw[..raw.find("\n\n            Caused by:").expect("cut point") + 1];
        let v = rules(raw, cut);
        assert!(v.contains(&CAUSE_CHAIN) && v.contains(&ROOT_CAUSE), "{v:?}");
    }

    #[test]
    fn dropping_a_whole_exception_is_not_a_chain_violation() {
        let raw = format!("{TRACE}[ERROR] BUILD FAILURE\n");
        let v = rules(&raw, "[ERROR] BUILD FAILURE\n");
        assert!(
            !v.contains(&CAUSE_CHAIN) && !v.contains(&OMISSION_MARKER),
            "{v:?}"
        );
        assert!(v.contains(&WHITELIST) && v.contains(&ROOT_CAUSE), "{v:?}");
    }

    // ── ROOT_CAUSE ────────────────────────────────────────────────────────

    #[test]
    fn each_distinct_root_cause_type_must_appear() {
        let second = "\
java.lang.IllegalArgumentException: other
\tat com.example.lab.G.g(G.java:7)
Caused by: java.lang.NumberFormatException: For input string: \"x\"
\tat java.lang.Integer.parseInt(Integer.java:1)
";
        let raw = format!("{TRACE}{second}{TRACE}");
        // 第二條鏈整段換成標記：WHITELIST 有標記可抵，但根因類型消失
        let filtered = format!("{TRACE}… +4 more\n{TRACE}");
        let v = check_invariants(&raw, &filtered);
        assert_eq!(v.len(), 1, "{v:?}");
        assert_eq!(v[0].rule, ROOT_CAUSE);
        assert!(v[0].detail.contains("java.lang.NumberFormatException"));
        // 根因只出現在別處（例如摘要行）也算出現
        let filtered = format!("{TRACE}… +4 more (java.lang.NumberFormatException)\n{TRACE}");
        assert!(check_invariants(&raw, &filtered).is_empty());
    }

    #[test]
    fn root_cause_skips_suppressed_causes_and_reads_gradle_default_format() {
        let raw = "\
java.lang.IllegalStateException: top
\tat com.example.lab.A.a(A.java:1)
\tSuppressed: java.io.IOException: close failed
\t\tat com.example.lab.S.s(S.java:1)
\tCaused by: java.io.EOFException: eof
\t\tat com.example.lab.T.t(T.java:1)
Caused by: java.lang.RuntimeException: root
\tat com.example.lab.R.r(R.java:2)
";
        let chains = parse_chains(&lines_of(raw));
        assert_eq!(chains.len(), 1);
        assert_eq!(chains[0].root_type(), "java.lang.RuntimeException");

        let raw = include_str!("../../../tests/fixtures/jvm_lab/gradlew_test_deep_cause_raw.txt");
        let chains = parse_chains(&lines_of(raw));
        assert_eq!(chains.len(), 1);
        assert_eq!(
            chains[0].header().ty,
            "com.example.lab.order.OrderProcessingException"
        );
        assert_eq!(chains[0].entries.len(), 5);
        assert_eq!(
            chains[0].root_type(),
            "com.example.lab.order.LabDataException"
        );
    }

    // ── OMISSION_MARKER ───────────────────────────────────────────────────

    #[test]
    fn omitted_frames_need_a_marker_with_the_right_count() {
        let marked = TRACE.replace(
            "\tat org.springframework.B.b(B.java:2)\n\tat org.springframework.C.c(C.java:3)\n\tat org.junit.D.d(D.java:4)\n",
            "\t… 3 frames omitted (spring, junit)\n",
        );
        assert!(
            check_invariants(TRACE, &marked).is_empty(),
            "{}",
            details(TRACE, &marked)
        );

        let silent = TRACE.replace(
            "\tat org.springframework.C.c(C.java:3)\n\tat org.junit.D.d(D.java:4)\n",
            "",
        );
        let v = check_invariants(TRACE, &silent);
        assert_eq!(v.len(), 1, "{v:?}");
        assert_eq!(v[0].rule, OMISSION_MARKER);
        assert!(
            v[0].detail.contains("2 frame(s) omitted without a marker"),
            "{v:?}"
        );

        let wrong = marked.replace("… 3 frames", "… 2 frames");
        let v = check_invariants(TRACE, &wrong);
        assert_eq!(v.len(), 1, "{v:?}");
        assert!(
            v[0].detail.contains("marker says 2 frame(s) omitted but 3"),
            "{v:?}"
        );
    }

    #[test]
    fn marker_must_sit_where_the_frames_were() {
        let raw = "\
java.lang.RuntimeException: x
\tat com.example.lab.A.a(A.java:1)
\tat org.junit.B.b(B.java:2)
\tat org.junit.C.c(C.java:3)
\tat com.example.lab.D.d(D.java:4)
";
        let ok = "\
java.lang.RuntimeException: x
\tat com.example.lab.A.a(A.java:1)
\t… 2 frames omitted (junit)
\tat com.example.lab.D.d(D.java:4)
";
        assert!(check_invariants(raw, ok).is_empty());
        let misplaced = "\
java.lang.RuntimeException: x
\tat com.example.lab.A.a(A.java:1)
\tat com.example.lab.D.d(D.java:4)
\t… 2 frames omitted (junit)
";
        assert_eq!(rules(raw, misplaced), [OMISSION_MARKER, OMISSION_MARKER]);
    }

    #[test]
    fn invented_or_reordered_frames_are_reported() {
        let raw = "java.lang.RuntimeException: x\n\tat a.B.b(B.java:1)\n\tat a.C.c(C.java:2)\n";
        let swapped = "java.lang.RuntimeException: x\n\tat a.C.c(C.java:2)\n\tat a.B.b(B.java:1)\n";
        let v = details(raw, swapped);
        assert!(v.contains("not in the original (or out of order)"), "{v}");
    }

    #[test]
    fn native_more_lines_and_logback_suffix_are_not_omissions() {
        let raw = "\
org.springframework.beans.BeanInstantiationException: Failed
\tat org.springframework.A.a(A.java:1) ~[spring-beans-6.2.19.jar:6.2.19]
\tat org.springframework.B.b(B.java:2) ~[spring-beans-6.2.19.jar:6.2.19]
\t... 106 common frames omitted
";
        let filtered = "\
org.springframework.beans.BeanInstantiationException: Failed
\tat org.springframework.A.a(A.java:1)
\tat org.springframework.B.b(B.java:2)
";
        assert!(
            check_invariants(raw, filtered).is_empty(),
            "{}",
            details(raw, filtered)
        );
    }

    // ── 真實 fixture（WP-1A）──────────────────────────────────────────────

    fn jvm_lab_fixtures() -> Vec<(String, String)> {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/jvm_lab");
        let mut out: Vec<(String, String)> = std::fs::read_dir(&dir)
            .expect("jvm_lab fixtures")
            .filter_map(|e| {
                let path = e.expect("dir entry").path();
                let name = path.file_name()?.to_str()?.to_string();
                name.ends_with("_raw.txt").then(|| {
                    let text = std::fs::read_to_string(&path).expect("utf-8 fixture");
                    (name, text)
                })
            })
            .collect();
        out.sort();
        assert!(
            out.len() >= 20,
            "expected the WP-1A fixtures, found {}",
            out.len()
        );
        out
    }

    #[test]
    fn fixtures_are_consistent_with_themselves() {
        for (name, raw) in jvm_lab_fixtures() {
            assert!(
                check_invariants(&raw, &raw).is_empty(),
                "{name}: {}",
                details(&raw, &raw)
            );
        }
    }

    #[test]
    fn fixture_chains_are_parsed() {
        let raw = include_str!("../../../tests/fixtures/jvm_lab/mvn_test_springboot_fail_raw.txt");
        let chains = parse_chains(&lines_of(raw));
        let roots: Vec<&str> = chains.iter().map(Chain::root_type).collect();
        // Spring logger、TestContextManager、Surefire 各印一次，都追到同一個根因
        assert_eq!(
            roots
                .iter()
                .filter(|r| **r == "com.example.lab.broken.LabConfigException")
                .count(),
            3,
            "{roots:?}"
        );
        // 刪掉根因那一行：三條鏈都少一個 cause，根因類型消失
        let cut: String = raw
            .split_inclusive('\n')
            .filter(|l| !l.contains("LabConfigException"))
            .collect();
        let v = rules(raw, &cut);
        assert_eq!(v.iter().filter(|r| **r == CAUSE_CHAIN).count(), 3, "{v:?}");
        assert!(v.contains(&ROOT_CAUSE), "{v:?}");
    }
}
