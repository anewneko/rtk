//! Gradle XML 測試報告（G8）：Gradle 預設格式沒有印出的失敗訊息，從
//! `build/test-results/<task>/TEST-*.xml` 補上。
//!
//! ## 什麼時候讀 XML
//!
//! 只在過濾結果裡有失敗的測試事件（`Class > method() FAILED`），而且它底下的區塊**缺少細節**
//! 時才讀：區塊是空的（`showExceptions false`），或每一行都是 Gradle 預設格式
//! （`exceptionFormat short`）的 `Type at File.java:20`／`Caused by: Type at File.java:17`，
//! 沒有訊息。`exceptionFormat full` 已經印出訊息與 stack，不讀。
//!
//! 只讀這次建置寫出的報告：修改時間不早於命令開始的時間（[`TestReports::new`] 在執行前
//! 呼叫）。舊報告的訊息可能已經過時，不能拿來補。
//!
//! ## 去哪裡找
//!
//! 專案目錄是工作目錄，或 `-p`／`--project-dir` 指定的目錄（從 `gradle_tokens` 取值，相對路徑
//! 以工作目錄為準）。搜尋 `<專案>/build/test-results/*/TEST-*.xml` 與一層子專案
//! `<專案>/<子專案>/build/test-results/*/TEST-*.xml`。自訂 `reports.junitXml.outputLocation`
//! 或更深的子專案找不到，結果是不補（等於原樣輸出）。
//!
//! 檔名是 `TEST-<完整類別名稱>.xml`，只解析類別名稱含有事件類別名（`PriceRoundingTest`）的檔案。
//! 對應測試案例：`classname` 的某一段（以 `.`、`$` 分段）等於事件的第一段，而且 `name` 等於
//! 事件的最後一段（或第一段之後的全部，以 ` > ` 連接）。對不到就不補該測試。
//!
//! ## 補什麼、補多少
//!
//! 過濾結果要經過執行器的 never-worse 檢查：加上完整輸出提示後，token 估計不得超過原文，
//! 否則改印原文，補的東西連同過濾一起作廢。預設格式的原文很短（jvm_lab 的情境只有 0.7～1.4 KB，
//! 過濾後剩約 200 位元組的空間），所以依序試三層，取第一個放得下的（所有測試用同一層）：
//!
//! 1. **stack**：失敗區塊之後空一行，補上 `<failure>`／`<error>` 的本文（`app//`、
//!    `java.base@21/` 這類 class loader／module 前綴先去掉），frame 交給 `StackTraceFolder`
//!    折疊，縮排 4 格。空行讓它和上面的預設格式區塊分開，不會被讀成同一條鏈的多行訊息。
//! 2. **messages**：主鏈（標頭與各層 `Caused by:`，不含 `Suppressed:`）每個例外的訊息，
//!    放在預設格式中**同型別那一行的正下方**，多縮排 2 格。型別已經在那一行，不重複。
//! 3. **root cause**：同上，只放主鏈最後一個有訊息的例外（通常就是根因）。
//!
//! 每層先試附上來源行（`[test report: build/test-results/test]`；第 2、3 層加
//! `; stack traces omitted`），放不下再試不附，然後才降到下一層。訊息比來源行有用。
//! 三層都放不下時不補。區塊是空的時沒有型別行可以掛，第 2、3 層改成在事件之後補
//! `Type: message` 行。
//!
//! ## 失敗時
//!
//! 找不到報告、讀檔或解析失敗、對不到測試案例，都回傳原本的過濾結果，不報錯（never blocks）。

use super::stack_trace::{FoldOptions, StackTraceFolder};
use crate::core::arg_tokenizer::{Token, TokenKind, before_dashdash};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use regex::Regex;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Room left for the runner's full-output hint (`[full output: rtk recall <hash> (N lines)]`,
/// about 55 bytes) when weighing the enriched output against the raw one.
const HINT_ALLOWANCE: usize = 64;

/// A failed test event: `PriceRoundingTest > discountRoundsHalfUp() FAILED`. Task lines
/// (`> Task :test FAILED`) start with `> ` and are excluded by the caller.
static FAILED_EVENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\S.*? > .+) FAILED$").unwrap());
/// Gradle's default (`short`) exception format: type and location, no message.
static SHORT_EXCEPTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s+(?:Caused by: )?[\w$.]+ at \S.*$").unwrap());
/// A stack frame or Java's own `... N more`.
static FRAME_OR_MORE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:at \S+\(.*\)|\.\.\. \d+ more)\s*$").unwrap());
/// The class loader / module prefix of a frame: `app//`, `java.base@21.0.9/`, `java.base/`.
static FRAME_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\s*at )(?:[^\s/(]*/){1,2}([^\s/(]+\()").unwrap());

/// Where this run's XML reports are, and which of them this run wrote.
pub(super) struct TestReports {
    /// The Gradle project directory; `None` when the working directory is unknown.
    root: Option<PathBuf>,
    /// When the command started: older reports belong to an earlier run.
    since: SystemTime,
}

impl TestReports {
    /// Call before the build runs. `tokens` are the command's `gradle_tokens`.
    pub(super) fn new(tokens: &[Token<'_>]) -> Self {
        // Down to the whole second: some file systems keep modification times in seconds,
        // so a report written within the start's second would otherwise look older.
        let now = SystemTime::now();
        let since = now
            .duration_since(UNIX_EPOCH)
            .map_or(now, |d| UNIX_EPOCH + Duration::from_secs(d.as_secs()));
        let root = crate::core::user_dirs::current_dir()
            .ok()
            .map(|cwd| project_dir(tokens, &cwd));
        Self { root, since }
    }

    /// `filtered` (the test filter's output for `raw`) with the failure details from the XML
    /// reports added where Gradle printed none. Unchanged whenever there is nothing to add or
    /// the reports cannot be read.
    pub(super) fn enrich(&self, raw: &str, filtered: String, opts: FoldOptions<'_>) -> String {
        let events = short_failures(&filtered);
        if events.is_empty() {
            return filtered;
        }
        let Some(root) = &self.root else {
            return filtered;
        };
        let files = report_files(root, self.since);
        if files.is_empty() {
            return filtered;
        }
        enrich_from(raw, filtered, &events, &files, root, opts)
    }
}

/// The project directory: the last `-p`/`--project-dir` before `--`, relative to `cwd`.
fn project_dir(tokens: &[Token<'_>], cwd: &Path) -> PathBuf {
    let dir = before_dashdash(tokens)
        .iter()
        .filter(|t| match t.kind {
            TokenKind::Long => t.text == "project-dir",
            TokenKind::Short => t.text == "p",
            TokenKind::Positional | TokenKind::DashDash => false,
        })
        .filter_map(|t| t.value(tokens))
        .next_back();
    match dir {
        Some(dir) => cwd.join(dir),
        None => cwd.to_path_buf(),
    }
}

// ── Failed events without details ────────────────────────────────────────────

/// A failed test whose block in the filtered output has no message.
#[derive(Debug, PartialEq)]
struct ShortFailure {
    /// Index of the block's first line; past `after_line` when the block is empty.
    block_start: usize,
    /// Index of the block's last line in the filtered output: details go after it.
    after_line: usize,
    /// The event's ` > `-separated parts: class first, test name last.
    parts: Vec<String>,
}

fn short_failures(filtered: &str) -> Vec<ShortFailure> {
    let lines: Vec<&str> = filtered.lines().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let event = (!line.starts_with("> "))
            .then(|| FAILED_EVENT.captures(line))
            .flatten();
        let Some(event) = event else {
            i += 1;
            continue;
        };
        let start = i + 1;
        let mut end = start;
        while end < lines.len() && lines[end].starts_with([' ', '\t']) {
            end += 1;
        }
        let block = &lines[start..end];
        let short = block
            .iter()
            .all(|l| l.trim().is_empty() || SHORT_EXCEPTION.is_match(l));
        if short {
            out.push(ShortFailure {
                block_start: start,
                after_line: end - 1,
                parts: event[1].split(" > ").map(str::to_string).collect(),
            });
        }
        i = end;
    }
    out
}

// ── Report files ─────────────────────────────────────────────────────────────

/// `TEST-*.xml` files under `<root>/build/test-results/*/` and
/// `<root>/<subproject>/build/test-results/*/` modified at or after `since`.
fn report_files(root: &Path, since: SystemTime) -> Vec<PathBuf> {
    let mut bases = vec![root.to_path_buf()];
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || name == "build" {
                continue;
            }
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                bases.push(entry.path());
            }
        }
    }

    let mut files = Vec::new();
    for base in bases {
        let Ok(tasks) = std::fs::read_dir(base.join("build").join("test-results")) else {
            continue;
        };
        for task in tasks.flatten() {
            let Ok(reports) = std::fs::read_dir(task.path()) else {
                continue;
            };
            for report in reports.flatten() {
                let name = report.file_name();
                let name = name.to_string_lossy();
                if !(name.starts_with("TEST-") && name.ends_with(".xml")) {
                    continue;
                }
                let fresh = report
                    .metadata()
                    .and_then(|m| m.modified())
                    .is_ok_and(|modified| modified >= since);
                if fresh {
                    files.push(report.path());
                }
            }
        }
    }
    files.sort();
    files
}

/// The class name a report file is for: `TEST-com.x.FooTest.xml` → `com.x.FooTest`.
fn report_class(path: &Path) -> Option<&str> {
    path.file_name()?
        .to_str()?
        .strip_prefix("TEST-")?
        .strip_suffix(".xml")
}

/// Whether `simple` is one of the `.`/`$`-separated parts of a class name.
fn class_has_part(class: &str, simple: &str) -> bool {
    class.split(['.', '$']).any(|p| p == simple)
}

// ── XML parsing ──────────────────────────────────────────────────────────────

/// A failed test case from a report.
#[derive(Debug)]
struct ReportCase {
    classname: String,
    name: String,
    /// The `<failure>`/`<error>` text (the stack trace), or its `message` when it has none.
    details: String,
}

fn attr(start: &BytesStart<'_>, key: &str) -> Option<String> {
    start
        .attributes()
        .flatten()
        .find(|a| a.key.local_name().as_ref() == key)
        .and_then(|a| {
            a.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .ok()
                .map(|v| v.into_owned())
        })
}

fn push_content(event: &Event<'_>, out: &mut String) {
    match event {
        Event::Text(text) => out.push_str(&text.xml10_content()),
        Event::CData(cdata) => out.push_str(&cdata.xml10_content()),
        Event::GeneralRef(reference) => {
            if let Ok(Some(ch)) = reference.resolve_char_ref() {
                out.push(ch);
            } else if let Some(resolved) = quick_xml::escape::resolve_predefined_entity(reference) {
                out.push_str(resolved);
            } else {
                out.push('&');
                out.push_str(reference);
                out.push(';');
            }
        }
        _ => {}
    }
}

/// The failed test cases of one JUnit XML report. `None` when the XML is malformed.
fn parse_report(content: &str) -> Option<Vec<ReportCase>> {
    let mut reader = Reader::from_str(content);
    reader.config_mut().allow_dangling_amp = true;
    let mut cases = Vec::new();
    // The open test case: classname, name, details once a failure was read.
    let mut case: Option<(String, String, Option<String>)> = None;
    // Inside `<failure>`/`<error>`: its `message`, and the text read so far.
    let mut failure: Option<(Option<String>, String)> = None;
    loop {
        let event = reader.read_event().ok()?;
        match &event {
            Event::Start(e) | Event::Empty(e) => {
                let empty = matches!(event, Event::Empty(_));
                match e.local_name().as_ref() {
                    "testcase" if !empty => {
                        case = Some((
                            attr(e, "classname").unwrap_or_default(),
                            attr(e, "name").unwrap_or_default(),
                            None,
                        ));
                    }
                    "failure" | "error" => {
                        if let Some((_, _, details @ None)) = &mut case {
                            let message = attr(e, "message");
                            if empty {
                                *details = message;
                            } else {
                                failure = Some((message, String::new()));
                            }
                        }
                    }
                    _ => {}
                }
            }
            Event::End(e) => match e.local_name().as_ref() {
                "failure" | "error" => {
                    if let (Some((message, text)), Some((_, _, details))) =
                        (failure.take(), &mut case)
                    {
                        *details = if text.trim().is_empty() {
                            message
                        } else {
                            Some(text)
                        };
                    }
                }
                "testcase" => {
                    if let Some((classname, name, Some(details))) = case.take() {
                        cases.push(ReportCase {
                            classname,
                            name,
                            details,
                        });
                    }
                }
                _ => {}
            },
            Event::Eof => break,
            _ => {
                if let Some((_, text)) = &mut failure {
                    push_content(&event, text);
                }
            }
        }
    }
    Some(cases)
}

/// The report text as lines fit for the terminal: control characters (an ANSI escape in an
/// assertion message) dropped, a CR read as a line break, frame prefixes removed.
fn detail_lines(details: &str) -> Vec<String> {
    let text = crate::core::utils::sanitize_for_terminal(
        &details.replace("\r\n", "\n").replace('\r', "\n"),
    );
    text.trim_end()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| FRAME_PREFIX.replace(l, "$1$2").into_owned())
        .collect()
}

// ── Rendering ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq)]
enum Level {
    Stack,
    Messages,
    RootCause,
}

/// The type of a default-format line, and its indentation.
static SHORT_PARTS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\s+)(?:Caused by: )?([\w$.]+) at \S").unwrap());
static TYPE_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[\w$.]+$").unwrap());

/// One exception of a report's main chain: the header, then each `Caused by:`.
#[derive(Debug, PartialEq)]
struct ChainLink {
    ty: String,
    /// The message: the rest of the header line, then any lines up to the first frame.
    message: Vec<String>,
}

/// The main chain. A suppressed exception (indented, after a frame) and its causes are not
/// part of it.
fn main_chain(lines: &[String]) -> Vec<ChainLink> {
    let mut chain: Vec<ChainLink> = Vec::new();
    let mut in_link = false;
    for line in lines {
        if FRAME_OR_MORE.is_match(line) {
            in_link = false;
            continue;
        }
        let head = if chain.is_empty() {
            Some(line.as_str())
        } else {
            line.strip_prefix("Caused by: ")
        };
        if let Some(head) = head {
            let (ty, message) = match head.split_once(": ") {
                Some((ty, message)) if TYPE_NAME.is_match(ty) => (ty, Some(message)),
                _ => (head.trim(), None),
            };
            chain.push(ChainLink {
                ty: ty.to_string(),
                message: message.into_iter().map(str::to_string).collect(),
            });
            in_link = true;
        } else if in_link && let Some(link) = chain.last_mut() {
            link.message.push(line.clone());
        }
    }
    chain
}

/// Indents a report line under the failure block: 4 spaces, a leading tab as 4 more.
fn indent(line: &str) -> String {
    match line.strip_prefix('\t') {
        Some(rest) => format!("        {rest}"),
        None => format!("    {line}"),
    }
}

/// A failed test with its report text.
struct Found<'a> {
    event: &'a ShortFailure,
    file: &'a Path,
    lines: Vec<String>,
}

/// The lines to add for one test at `level`, each run with the filtered line it goes after.
///
/// - `Stack`: after the block, a blank line, then the whole report text, folded.
/// - `Messages`: each exception's message right under its own `Type at File:N` line, two
///   spaces deeper. The type is already on that line, so it is not repeated.
/// - `RootCause`: the same, for the last exception of the chain that has a message.
///
/// When Gradle printed no block (`showExceptions false`) there is no line to put a message
/// under: `Messages`/`RootCause` add the `Type: message` lines after the event instead.
fn insertions(
    found: &Found<'_>,
    base: &[&str],
    level: Level,
    opts: FoldOptions<'_>,
) -> Vec<(usize, Vec<String>)> {
    let event = found.event;
    if level == Level::Stack {
        let mut folder = StackTraceFolder::new(opts);
        let mut folded = Vec::new();
        for line in &found.lines {
            folded.extend(folder.feed_line(line));
        }
        folded.extend(folder.finish());
        let mut add = vec![String::new()];
        add.extend(folded.iter().map(|l| indent(l)));
        return vec![(event.after_line, add)];
    }

    let chain = main_chain(&found.lines);
    let mut links: Vec<usize> = (0..chain.len())
        .filter(|&k| !chain[k].message.is_empty())
        .collect();
    if event.block_start > event.after_line {
        if level == Level::RootCause {
            links.drain(..links.len().saturating_sub(1));
        }
        let mut add = Vec::new();
        for k in links {
            let cause = if k == 0 { "" } else { "Caused by: " };
            let link = &chain[k];
            add.push(format!("    {cause}{}: {}", link.ty, link.message[0]));
            add.extend(link.message[1..].iter().map(|m| format!("    {m}")));
        }
        return vec![(event.after_line, add)];
    }

    // Pair each default-format line with the next chain link of the same type.
    let mut mapped: Vec<(usize, usize, usize)> = Vec::new(); // (line, indent, link)
    let mut cursor = 0;
    for (j, line) in base
        .iter()
        .enumerate()
        .take(event.after_line + 1)
        .skip(event.block_start)
    {
        let Some(caps) = SHORT_PARTS.captures(line) else {
            continue;
        };
        if let Some(k) = chain[cursor..].iter().position(|l| l.ty == caps[2]) {
            mapped.push((j, caps[1].len(), cursor + k));
            cursor += k + 1;
        }
    }
    mapped.retain(|(_, _, k)| links.contains(k));
    if level == Level::RootCause {
        mapped.drain(..mapped.len().saturating_sub(1));
    }
    mapped
        .into_iter()
        .map(|(j, width, k)| {
            let pad = " ".repeat(width + 2);
            let lines = chain[k].message.iter().map(|m| format!("{pad}{m}"));
            (j, lines.collect())
        })
        .collect()
}

/// Where the reports came from, relative to the project: `build/test-results/test`.
fn source_note(files: &[&Path], root: &Path, level: Level) -> String {
    let mut dirs: Vec<String> = Vec::new();
    for file in files {
        let dir = file.parent().unwrap_or(file);
        let rel = dir.strip_prefix(root).unwrap_or(dir);
        let rel = rel.to_string_lossy().replace('\\', "/");
        if !dirs.contains(&rel) {
            dirs.push(rel);
        }
    }
    let omitted = if level == Level::Stack {
        ""
    } else {
        "; stack traces omitted"
    };
    format!("[test report: {}{omitted}]", dirs.join(", "))
}

/// The levels to try, most information first. A level's details matter more than the note
/// naming their source, so each level is also tried without the note before the next.
const ATTEMPTS: &[(Level, bool)] = &[
    (Level::Stack, true),
    (Level::Messages, true),
    (Level::Messages, false),
    (Level::RootCause, true),
    (Level::RootCause, false),
];

fn enrich_from(
    raw: &str,
    filtered: String,
    events: &[ShortFailure],
    files: &[PathBuf],
    root: &Path,
    opts: FoldOptions<'_>,
) -> String {
    // Parse only the reports for the failed classes, each once.
    let mut parsed: HashMap<&Path, Vec<ReportCase>> = HashMap::new();
    for file in files {
        let Some(class) = report_class(file) else {
            continue;
        };
        if !events.iter().any(|e| class_has_part(class, &e.parts[0])) {
            continue;
        }
        let cases = std::fs::read_to_string(file)
            .ok()
            .and_then(|content| parse_report(&content));
        if let Some(cases) = cases {
            parsed.insert(file.as_path(), cases);
        }
    }

    let mut found: Vec<Found<'_>> = Vec::new();
    let mut used: Vec<(&Path, usize)> = Vec::new();
    for event in events {
        let class = &event.parts[0];
        let last = &event.parts[event.parts.len() - 1];
        let rest = event.parts[1..].join(" > ");
        let hit = files.iter().find_map(|file| {
            let cases = parsed.get(file.as_path())?;
            cases.iter().enumerate().find_map(|(i, c)| {
                let fits = class_has_part(&c.classname, class)
                    && (c.name == *last || c.name == rest)
                    && !used.contains(&(file.as_path(), i));
                fits.then_some((file.as_path(), i))
            })
        });
        if let Some((file, i)) = hit {
            used.push((file, i));
            let lines = detail_lines(&parsed[file][i].details);
            if !lines.is_empty() {
                found.push(Found { event, file, lines });
            }
        }
    }
    if found.is_empty() {
        return filtered;
    }

    let budget = raw.len().saturating_sub(HINT_ALLOWANCE);
    let base: Vec<&str> = filtered.lines().collect();
    let sources: Vec<&Path> = found.iter().map(|f| f.file).collect();
    for &(level, note) in ATTEMPTS {
        let mut after: BTreeMap<usize, Vec<String>> = BTreeMap::new();
        for f in &found {
            for (line, add) in insertions(f, &base, level, opts) {
                after.entry(line).or_default().extend(add);
            }
        }
        if after.values().all(|add| add.is_empty()) {
            continue;
        }
        let mut out: Vec<String> = Vec::with_capacity(base.len() + 16);
        for (i, line) in base.iter().enumerate() {
            out.push(line.to_string());
            if let Some(add) = after.remove(&i) {
                out.extend(add);
            }
        }
        if note {
            out.push(source_note(&sources, root, level));
        }
        let text = out.join("\n");
        if text.len() < budget {
            return text;
        }
    }
    filtered
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::arg_tokenizer::{Dialect, Flag, Grammar, ValueSpec, tokenize_grammar};
    use crate::core::test_isolation::tempdir;

    const MAX_FRAMES: usize = 10;

    fn lab() -> Vec<String> {
        vec!["com.example.lab".to_string()]
    }

    fn opts(user_packages: &[String]) -> FoldOptions<'_> {
        FoldOptions {
            user_packages,
            max_frames_per_segment: MAX_FRAMES,
        }
    }

    fn lab_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/jvm_lab")
    }

    fn lab_fixture(name: &str) -> String {
        std::fs::read_to_string(lab_dir().join(name)).expect("fixture")
    }

    /// The jvm_lab fixtures were captured with `2>&1`; the runner hands the filter stdout then
    /// stderr (G13). Same as `gradlew_cmd`'s test helper: move the final stdout line
    /// `N actionable tasks` in front of Gradle's stderr part.
    fn runner_order(raw: &str) -> String {
        let lines: Vec<&str> = raw.lines().collect();
        let Some(last) = lines.iter().rposition(|l| l.contains("actionable task")) else {
            return raw.to_string();
        };
        let Some(start) = lines[..last].iter().position(|l| {
            (l.contains("tests completed") || l.contains("test completed")) && !l.starts_with(' ')
                || l.starts_with("FAILURE:")
        }) else {
            return raw.to_string();
        };
        let mut out: Vec<&str> = lines[..start].to_vec();
        out.push(lines[last]);
        out.extend(&lines[start..last]);
        out.extend(&lines[last + 1..]);
        out.join("\n") + "\n"
    }

    /// A project directory holding the `gradle_test_results/<scenario>` reports as
    /// `build/test-results/test/`, freshly written.
    fn project_with(scenario: &str) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempdir();
        let root = tmp.path().join("project");
        let dir = root.join("build").join("test-results").join("test");
        std::fs::create_dir_all(&dir).expect("create report dir");
        let src = lab_dir().join("gradle_test_results").join(scenario);
        // Not `fs::copy`: on Windows it keeps the source's modification time, and the
        // reports must look freshly written.
        for entry in std::fs::read_dir(&src).expect("scenario dir").flatten() {
            let content = std::fs::read(entry.path()).expect("read report");
            std::fs::write(dir.join(entry.file_name()), content).expect("write report");
        }
        (tmp, root)
    }

    fn reports_at(root: &Path, since: SystemTime) -> TestReports {
        TestReports {
            root: Some(root.to_path_buf()),
            since,
        }
    }

    /// A moment safely before the copies were written.
    fn before() -> SystemTime {
        SystemTime::now() - Duration::from_secs(60)
    }

    /// The `filter_test` output (runner order, `com.example.lab`) for the default-format
    /// fixtures, as `gradlew_cmd`'s golden tests pin it. `filter_test` is private to
    /// `gradlew_cmd`, so the enrichment is tested on its output.
    const TAIL: &str = "4 actionable tasks: 1 executed, 3 up-to-date
{summary}
FAILURE: Build failed with an exception.
* What went wrong:
Execution failed for task ':test'.
> There were failing tests. See the report at: file:///D:/Project/Proposals/java-fixture-lab/build/reports/tests/test/index.html
BUILD FAILED in {secs}s";

    fn filtered(blocks: &str, summary: &str, secs: u32) -> String {
        blocks.to_string()
            + &TAIL
                .replace("{summary}", summary)
                .replace("{secs}", &secs.to_string())
    }

    fn single_filtered() -> String {
        filtered(
            "\
PriceRoundingTest > discountRoundsHalfUp() FAILED
    org.opentest4j.AssertionFailedError at PriceRoundingTest.java:20
",
            "3 tests completed, 1 failed",
            1,
        )
    }

    fn multi_filtered() -> String {
        filtered(
            "\
InventoryTest > cannotReserveMoreThanAvailable() FAILED
    org.opentest4j.AssertionFailedError at InventoryTest.java:23
ShippingPlannerTest > korea() FAILED
    java.lang.IllegalStateException at ShippingPlannerTest.java:19
SkuParserTest > unknownAlias() FAILED
    java.lang.NullPointerException at SkuParserTest.java:20
",
            "6 tests completed, 3 failed",
            1,
        )
    }

    fn deep_cause_filtered() -> String {
        filtered(
            "\
DeepCauseTest > emptyPayloadIsRejectedGracefully() FAILED
    com.example.lab.order.OrderProcessingException at DeepCauseTest.java:17
        Caused by: java.lang.IllegalStateException at DeepCauseTest.java:17
            Caused by: java.io.UncheckedIOException at DeepCauseTest.java:17
                Caused by: java.io.IOException at DeepCauseTest.java:17
                    Caused by: com.example.lab.order.LabDataException at DeepCauseTest.java:17
",
            "1 test completed, 1 failed",
            1,
        )
    }

    fn springboot_filtered() -> String {
        filtered(
            "\
BrokenInitContextTest > contextLoads() FAILED
    java.lang.IllegalStateException at DefaultCacheAwareContextLoaderDelegate.java:180
        Caused by: org.springframework.beans.factory.BeanCreationException at ConstructorResolver.java:657
            Caused by: org.springframework.beans.BeanInstantiationException at SimpleInstantiationStrategy.java:200
                Caused by: java.lang.IllegalStateException at PaymentGatewayConfig.java:22
                    Caused by: com.example.lab.broken.LabConfigException at PaymentGatewayConfig.java:29
GreetingRegressionTest > greetingIsInformal() FAILED
    java.lang.AssertionError at GreetingRegressionTest.java:23
",
            "2 tests completed, 2 failed",
            3,
        )
    }

    fn startup_filtered() -> String {
        filtered(
            "\
MissingBeanStartupTest > contextLoads() FAILED
    java.lang.IllegalStateException at DefaultCacheAwareContextLoaderDelegate.java:180
        Caused by: org.springframework.beans.factory.UnsatisfiedDependencyException at ConstructorResolver.java:804
            Caused by: org.springframework.beans.factory.NoSuchBeanDefinitionException at DefaultListableBeanFactory.java:2322
",
            "1 test completed, 1 failed",
            2,
        )
    }

    /// (raw fixture, report scenario, filtered output) for every default-format failure.
    fn scenarios() -> Vec<(&'static str, &'static str, String)> {
        vec![
            (
                "gradlew_test_single_fail_raw.txt",
                "single",
                single_filtered(),
            ),
            ("gradlew_test_multi_fail_raw.txt", "multi", multi_filtered()),
            (
                "gradlew_test_deep_cause_raw.txt",
                "cause",
                deep_cause_filtered(),
            ),
            (
                "gradlew_test_springboot_fail_raw.txt",
                "context",
                springboot_filtered(),
            ),
            (
                "gradlew_test_startup_fail_raw.txt",
                "startup",
                startup_filtered(),
            ),
        ]
    }

    fn enrich(raw_fixture: &str, scenario: &str, filtered: String) -> String {
        let (_tmp, root) = project_with(scenario);
        let raw = runner_order(&lab_fixture(raw_fixture));
        reports_at(&root, before()).enrich(&raw, filtered, opts(&lab()))
    }

    // ── Detection ─────────────────────────────────────────────────────────────

    #[test]
    fn short_failures_finds_default_format_blocks() {
        let found = short_failures(&multi_filtered());
        let parts: Vec<&[String]> = found.iter().map(|f| f.parts.as_slice()).collect();
        assert_eq!(
            parts,
            [
                ["InventoryTest", "cannotReserveMoreThanAvailable()"],
                ["ShippingPlannerTest", "korea()"],
                ["SkuParserTest", "unknownAlias()"],
            ]
        );
        assert_eq!(found[0].after_line, 1);
        assert_eq!(found[2].after_line, 5);
    }

    #[test]
    fn short_failures_takes_the_whole_cause_chain_and_an_empty_block() {
        let found = short_failures(&deep_cause_filtered());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].after_line, 5);

        // `showExceptions false`: the event has no block at all.
        let found = short_failures("FooTest > bar() FAILED\n1 test completed, 1 failed");
        assert_eq!(found[0].after_line, 0);
        assert_eq!(found[0].parts, ["FooTest", "bar()"]);
    }

    #[test]
    fn short_failures_skips_full_format_and_task_lines() {
        let full = "\
PriceRoundingTest > discountRoundsHalfUp() FAILED
    org.opentest4j.AssertionFailedError: discounted total should round half up ==> expected: <1050> but was: <950>
        at app//org.junit.jupiter.api.AssertionFailureBuilder.build(AssertionFailureBuilder.java:151)
> Task :test FAILED";
        assert!(short_failures(full).is_empty());
    }

    // ── Report parsing ────────────────────────────────────────────────────────

    #[test]
    fn parse_report_reads_failures_and_decodes_entities() {
        let xml =
            std::fs::read_to_string(lab_dir().join(
                "gradle_test_results/multi/TEST-com.example.lab.fail.multi.SkuParserTest.xml",
            ))
            .expect("fixture");
        let cases = parse_report(&xml).expect("well-formed");
        assert_eq!(cases.len(), 1, "the passing case is not a failure");
        assert_eq!(
            cases[0].classname,
            "com.example.lab.fail.multi.SkuParserTest"
        );
        assert_eq!(cases[0].name, "unknownAlias()");
        assert!(cases[0].details.starts_with(
            "java.lang.NullPointerException: Cannot invoke \"String.toUpperCase()\" because \"resolved\" is null\n\tat com.example.lab.parsing.SkuParser.normalize"
        ));
    }

    #[test]
    fn parse_report_handles_error_elements_and_message_only_failures() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuite name="com.x.FooTest">
  <testcase name="a()" classname="com.x.FooTest"><error message="boom &amp; bust" type="java.lang.RuntimeException"/></testcase>
  <testcase name="b()" classname="com.x.FooTest"><failure message="only a message"></failure></testcase>
  <testcase name="c()" classname="com.x.FooTest"><skipped/></testcase>
  <system-out><![CDATA[<failure>not xml</failure>]]></system-out>
</testsuite>"#;
        let cases = parse_report(xml).expect("well-formed");
        let got: Vec<(&str, &str)> = cases
            .iter()
            .map(|c| (c.name.as_str(), c.details.as_str()))
            .collect();
        assert_eq!(got, [("a()", "boom & bust"), ("b()", "only a message")]);
    }

    #[test]
    fn parse_report_rejects_malformed_xml() {
        assert!(parse_report("<testsuite><testcase name=\"a\"></testsuite>").is_none());
    }

    #[test]
    fn detail_lines_strip_frame_prefixes_and_control_characters() {
        let lines = detail_lines(
            "x.Boom: \x1b[31mred\x1b[0m\r\n\tat app//com.x.Y.z(Y.java:1)\n\tat java.base@21.0.9/java.lang.T.r(T.java:2)\n\tat java.base/java.util.A.f(A.java:3)\n\tat com.x.Y.w(Y.java:4)\n",
        );
        assert_eq!(
            lines,
            [
                "x.Boom: red",
                "\tat com.x.Y.z(Y.java:1)",
                "\tat java.lang.T.r(T.java:2)",
                "\tat java.util.A.f(A.java:3)",
                "\tat com.x.Y.w(Y.java:4)",
            ]
        );
    }

    #[test]
    fn project_dir_follows_dash_p() {
        const FLAGS: &[Flag] = &[Flag::pair("p", "project-dir").takes(ValueSpec::value())];
        const GRAMMAR: Grammar = Grammar::new(Dialect::Posix, &[FLAGS]);
        let cwd = Path::new("/work");
        let dir = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            project_dir(&tokenize_grammar(&args, &GRAMMAR), cwd)
        };
        assert_eq!(dir(&["test"]), cwd);
        assert_eq!(dir(&["-p", "app", "test"]), cwd.join("app"));
        assert_eq!(dir(&["--project-dir=lib", "test"]), cwd.join("lib"));
        assert_eq!(dir(&["-papp", "-p", "other", "test"]), cwd.join("other"));
    }

    #[test]
    fn report_files_finds_subprojects_and_skips_stale_reports() {
        let tmp = tempdir();
        let root = tmp.path().join("project");
        for dir in [
            "build/test-results/test",
            "app/build/test-results/testDebugUnitTest",
        ] {
            std::fs::create_dir_all(root.join(dir)).expect("create dir");
        }
        std::fs::write(
            root.join("build/test-results/test/TEST-a.ATest.xml"),
            "<x/>",
        )
        .unwrap();
        std::fs::write(root.join("build/test-results/test/other.xml"), "<x/>").unwrap();
        std::fs::write(
            root.join("app/build/test-results/testDebugUnitTest/TEST-b.BTest.xml"),
            "<x/>",
        )
        .unwrap();

        let files = report_files(&root, before());
        let names: Vec<&str> = files.iter().filter_map(|f| report_class(f)).collect();
        assert_eq!(names, ["b.BTest", "a.ATest"]);

        let later = SystemTime::now() + Duration::from_secs(3600);
        assert!(report_files(&root, later).is_empty());
    }

    // ── Enrichment: goldens (runner order; the runner appends the full-output hint) ──

    fn tail(summary: &str, secs: u32) -> String {
        TAIL.replace("{summary}", summary)
            .replace("{secs}", &secs.to_string())
    }

    const NOTE_OMITTED: &str = "\n[test report: build/test-results/test; stack traces omitted]";

    /// One assertion failure: its message under its line, with the source note. The whole
    /// stack does not fit: the raw output is only 708 bytes.
    #[test]
    fn test_golden_single_fail() {
        assert_eq!(
            enrich(
                "gradlew_test_single_fail_raw.txt",
                "single",
                single_filtered()
            ),
            "\
PriceRoundingTest > discountRoundsHalfUp() FAILED
    org.opentest4j.AssertionFailedError at PriceRoundingTest.java:20
      discounted total should round half up ==> expected: <1050> but was: <950>
"
            .to_string()
                + &tail("3 tests completed, 1 failed", 1)
                + NOTE_OMITTED
        );
    }

    /// Three messages fit only without the note.
    #[test]
    fn test_golden_multi_fail() {
        assert_eq!(
            enrich("gradlew_test_multi_fail_raw.txt", "multi", multi_filtered()),
            "\
InventoryTest > cannotReserveMoreThanAvailable() FAILED
    org.opentest4j.AssertionFailedError at InventoryTest.java:23
      reserving 5 of 1 available units must be rejected ==> expected: <false> but was: <true>
ShippingPlannerTest > korea() FAILED
    java.lang.IllegalStateException at ShippingPlannerTest.java:19
      no carrier configured for region KR
SkuParserTest > unknownAlias() FAILED
    java.lang.NullPointerException at SkuParserTest.java:20
      Cannot invoke \"String.toUpperCase()\" because \"resolved\" is null
"
            .to_string()
                + &tail("6 tests completed, 3 failed", 1)
        );
    }

    /// Five messages do not fit; the root cause's does.
    #[test]
    fn test_golden_deep_cause() {
        assert_eq!(
            enrich(
                "gradlew_test_deep_cause_raw.txt",
                "cause",
                deep_cause_filtered()
            ),
            "\
DeepCauseTest > emptyPayloadIsRejectedGracefully() FAILED
    com.example.lab.order.OrderProcessingException at DeepCauseTest.java:17
        Caused by: java.lang.IllegalStateException at DeepCauseTest.java:17
            Caused by: java.io.UncheckedIOException at DeepCauseTest.java:17
                Caused by: java.io.IOException at DeepCauseTest.java:17
                    Caused by: com.example.lab.order.LabDataException at DeepCauseTest.java:17
                      checksum mismatch for order 42: empty payload
"
            .to_string()
                + &tail("1 test completed, 1 failed", 1)
                + NOTE_OMITTED
        );
    }

    /// Spring's top message (the whole test context configuration) is far too long; each
    /// test's root cause fits.
    #[test]
    fn test_golden_springboot_fail() {
        assert_eq!(
            enrich(
                "gradlew_test_springboot_fail_raw.txt",
                "context",
                springboot_filtered()
            ),
            "\
BrokenInitContextTest > contextLoads() FAILED
    java.lang.IllegalStateException at DefaultCacheAwareContextLoaderDelegate.java:180
        Caused by: org.springframework.beans.factory.BeanCreationException at ConstructorResolver.java:657
            Caused by: org.springframework.beans.BeanInstantiationException at SimpleInstantiationStrategy.java:200
                Caused by: java.lang.IllegalStateException at PaymentGatewayConfig.java:22
                    Caused by: com.example.lab.broken.LabConfigException at PaymentGatewayConfig.java:29
                      missing required property 'lab.payment.api-key'
GreetingRegressionTest > greetingIsInformal() FAILED
    java.lang.AssertionError at GreetingRegressionTest.java:23
      Response content expected:<Hi, Lab> but was:<Hello, Lab>
"
            .to_string()
                + &tail("2 tests completed, 2 failed", 3)
                + NOTE_OMITTED
        );
    }

    #[test]
    fn test_golden_startup_fail() {
        assert_eq!(
            enrich("gradlew_test_startup_fail_raw.txt", "startup", startup_filtered()),
            "\
MissingBeanStartupTest > contextLoads() FAILED
    java.lang.IllegalStateException at DefaultCacheAwareContextLoaderDelegate.java:180
        Caused by: org.springframework.beans.factory.UnsatisfiedDependencyException at ConstructorResolver.java:804
            Caused by: org.springframework.beans.factory.NoSuchBeanDefinitionException at DefaultListableBeanFactory.java:2322
              No qualifying bean of type 'com.example.lab.broken.ReportSink' available: expected at least 1 bean which qualifies as autowire candidate. Dependency annotations: {}
"
            .to_string()
                + &tail("1 test completed, 1 failed", 2)
        );
    }

    /// With room to spare (a long build log around the failure), the whole folded stack goes
    /// after the block, set off by a blank line.
    #[test]
    fn the_whole_stack_goes_in_when_there_is_room() {
        let (_tmp, root) = project_with("single");
        let noise = "> Task :lib:compileJava UP-TO-DATE\n".repeat(40);
        let raw = noise + &runner_order(&lab_fixture("gradlew_test_single_fail_raw.txt"));
        let out = reports_at(&root, before()).enrich(&raw, single_filtered(), opts(&lab()));
        assert_eq!(
            out,
            "\
PriceRoundingTest > discountRoundsHalfUp() FAILED
    org.opentest4j.AssertionFailedError at PriceRoundingTest.java:20

    org.opentest4j.AssertionFailedError: discounted total should round half up ==> expected: <1050> but was: <950>
        at org.junit.jupiter.api.AssertionFailureBuilder.build(AssertionFailureBuilder.java:151)
        … 4 frames omitted (junit)
        at com.example.lab.fail.single.PriceRoundingTest.discountRoundsHalfUp(PriceRoundingTest.java:20)
        … 3 frames omitted (jdk)
"
            .to_string()
                + &tail("3 tests completed, 1 failed", 1)
                + "\n[test report: build/test-results/test]"
        );
        crate::cmds::jvm::invariants::assert_invariants(&raw, &out);
    }

    /// Every scenario: the filtered lines all stay, the raw output's information survives,
    /// and the result leaves room for the hint under the raw output's size.
    #[test]
    fn every_scenario_keeps_the_filtered_lines_within_budget() {
        for (raw_fixture, scenario, filtered) in scenarios() {
            let raw = runner_order(&lab_fixture(raw_fixture));
            let out = enrich(raw_fixture, scenario, filtered.clone());
            assert_ne!(out, filtered, "{scenario}: nothing added");
            assert!(
                out.len() + HINT_ALLOWANCE < raw.len(),
                "{scenario}: {} + hint vs raw {}",
                out.len(),
                raw.len()
            );
            crate::cmds::jvm::invariants::assert_invariants(&raw, &out);
            let mut kept = out.lines();
            for line in filtered.lines() {
                assert!(
                    kept.any(|l| l == line),
                    "{scenario}: lost or moved {line:?}"
                );
            }
        }
    }

    // ── Chain and insertions ──────────────────────────────────────────────────

    const CHAIN: &str = "a.Top: top\n\tat a.X.f(X.java:1)\n\tSuppressed: a.Side: side\n\t\tat a.X.g(X.java:2)\n\t\tCaused by: a.SideCause: no\nCaused by: a.Mid\n\t... 1 more\nCaused by: a.Root: root\nsecond line\n\tat a.X.h(X.java:3)\n";

    fn link(ty: &str, message: &[&str]) -> ChainLink {
        ChainLink {
            ty: ty.to_string(),
            message: message.iter().map(|m| m.to_string()).collect(),
        }
    }

    #[test]
    fn main_chain_skips_suppressed_exceptions() {
        assert_eq!(
            main_chain(&detail_lines(CHAIN)),
            [
                link("a.Top", &["top"]),
                link("a.Mid", &[]),
                link("a.Root", &["root", "second line"]),
            ]
        );
    }

    fn insert(filtered: &str, level: Level) -> Vec<(usize, Vec<String>)> {
        let events = short_failures(filtered);
        let base: Vec<&str> = filtered.lines().collect();
        let found = Found {
            event: &events[0],
            file: Path::new("TEST-a.FooTest.xml"),
            lines: detail_lines(CHAIN),
        };
        insertions(&found, &base, level, opts(&[]))
    }

    #[test]
    fn messages_go_under_their_own_lines() {
        let filtered = "\
FooTest > bar() FAILED
    a.Top at FooTest.java:1
        Caused by: a.Mid at FooTest.java:1
            Caused by: a.Root at FooTest.java:1";
        let s = |v: &[&str]| v.iter().map(|l| l.to_string()).collect::<Vec<_>>();
        assert_eq!(
            insert(filtered, Level::Messages),
            [
                (1, s(&["      top"])),
                (3, s(&["              root", "              second line"])),
            ]
        );
        assert_eq!(
            insert(filtered, Level::RootCause),
            [(3, s(&["              root", "              second line"]))]
        );
    }

    /// `showExceptions false`: no line to put a message under, so the headers go after the
    /// event.
    #[test]
    fn an_empty_block_gets_the_headers() {
        let filtered = "FooTest > bar() FAILED\n1 test completed, 1 failed";
        let s = |v: &[&str]| v.iter().map(|l| l.to_string()).collect::<Vec<_>>();
        assert_eq!(
            insert(filtered, Level::Messages),
            [(
                0,
                s(&[
                    "    a.Top: top",
                    "    Caused by: a.Root: root",
                    "    second line"
                ])
            )]
        );
        assert_eq!(
            insert(filtered, Level::RootCause),
            [(0, s(&["    Caused by: a.Root: root", "    second line"]))]
        );
    }

    // ── Fallbacks: the filtered output, unchanged ─────────────────────────────

    #[test]
    fn no_reports_leaves_the_output_unchanged() {
        let tmp = tempdir();
        let raw = runner_order(&lab_fixture("gradlew_test_single_fail_raw.txt"));
        let reports = reports_at(tmp.path(), before());
        assert_eq!(
            reports.enrich(&raw, single_filtered(), opts(&lab())),
            single_filtered()
        );

        let unknown = TestReports {
            root: None,
            since: before(),
        };
        assert_eq!(
            unknown.enrich(&raw, single_filtered(), opts(&lab())),
            single_filtered()
        );
    }

    #[test]
    fn stale_reports_are_not_used() {
        let (_tmp, root) = project_with("single");
        let raw = runner_order(&lab_fixture("gradlew_test_single_fail_raw.txt"));
        let later = SystemTime::now() + Duration::from_secs(3600);
        let out = reports_at(&root, later).enrich(&raw, single_filtered(), opts(&lab()));
        assert_eq!(out, single_filtered());
    }

    #[test]
    fn unreadable_or_unmatched_reports_leave_the_output_unchanged() {
        let raw = runner_order(&lab_fixture("gradlew_test_single_fail_raw.txt"));

        let (_tmp, root) = project_with("single");
        let report = root
            .join("build/test-results/test/TEST-com.example.lab.fail.single.PriceRoundingTest.xml");
        std::fs::write(&report, "<testsuite><testcase name=\"x\"></testsuite>").unwrap();
        let out = reports_at(&root, before()).enrich(&raw, single_filtered(), opts(&lab()));
        assert_eq!(out, single_filtered(), "malformed XML");

        let (_tmp, root) = project_with("multi");
        let out = reports_at(&root, before()).enrich(&raw, single_filtered(), opts(&lab()));
        assert_eq!(out, single_filtered(), "no report for the failed class");

        let (_tmp, root) = project_with("single");
        let renamed = single_filtered().replace("discountRoundsHalfUp()", "renamed()");
        let out = reports_at(&root, before()).enrich(&raw, renamed.clone(), opts(&lab()));
        assert_eq!(out, renamed, "no case of that name");
    }

    #[test]
    fn full_format_output_is_left_alone() {
        let (_tmp, root) = project_with("single");
        let raw = runner_order(&lab_fixture("gradlew_test_single_fail_testlogging_raw.txt"));
        let filtered = "\
PriceRoundingTest > discountRoundsHalfUp() FAILED
    org.opentest4j.AssertionFailedError: discounted total should round half up ==> expected: <1050> but was: <950>
        at app//org.junit.jupiter.api.AssertionFailureBuilder.build(AssertionFailureBuilder.java:151)"
            .to_string();
        let out = reports_at(&root, before()).enrich(&raw, filtered.clone(), opts(&lab()));
        assert_eq!(out, filtered);
    }

    #[test]
    fn nothing_is_added_when_no_level_fits() {
        let (_tmp, root) = project_with("context");
        let filtered = springboot_filtered();
        // A raw output barely longer than the filtered one leaves no room.
        let raw = filtered.clone() + &"x".repeat(HINT_ALLOWANCE + 10);
        let out = reports_at(&root, before()).enrich(&raw, filtered.clone(), opts(&lab()));
        assert_eq!(out, filtered);
    }
}
