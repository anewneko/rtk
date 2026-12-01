use super::project_info::{UserPackages, detect_user_packages};
use super::spring_log::{SpringLogFilter, filter_spring_log};
use super::stack_trace::{FoldOptions, StackTraceFolder};
use crate::core::arg_tokenizer::{
    DashDashRole, Dialect, Flag, Grammar, Token, TokenKind, ValueSpec, before_dashdash,
    tokenize_grammar,
};
use crate::core::runner::{self, RunOptions};
use crate::core::shell::display_args;
use crate::core::stream::StreamFilter;
use crate::core::truncate::CAP_LIST;
use crate::core::utils::resolved_command;
use anyhow::Result;
use regex::Regex;
use std::ffi::OsString;
use std::process::Command;
use std::sync::LazyLock;

// ── Shared regex patterns (used across multiple filters) ─────────────────────

static TASK_LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^> Task :").unwrap());
static TRY_SECTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\* Try:|^> Run with --|^> Get more help at").unwrap());
static BUILD_STATUS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^BUILD (SUCCESSFUL|FAILED)").unwrap());
static ACTIONABLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d+ actionable tasks?").unwrap());
static DAEMON_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(Starting a Gradle Daemon|Daemon will be stopped|Reusing configuration cache|Calculating task graph|> Configure project|Deprecated Gradle features|You can use|For more on this|Configuration cache entry)"
    )
    .unwrap()
});

/// Lines with these words must never vanish silently (proposal §5 rule 3): a filter keeps
/// them, or replaces them with a counted omission marker in place.
const WHITELIST_KEYWORDS: &[&str] = &[
    "ERROR",
    "FAILURE",
    "Exception",
    "Caused by:",
    "BUILD FAILED",
];

fn has_whitelist_keyword(line: &str) -> bool {
    WHITELIST_KEYWORDS.iter().any(|k| line.contains(k))
}

// ── Stack-trace folding options ─────────────────────────────────────────────

/// Visible lines per stack-trace segment after folding; the bottom cause is never capped.
const MAX_FRAMES_PER_SEGMENT: usize = 10;

/// The project's own packages (inferred from the build files, else `[jvm] user_packages`).
/// Unknown → empty, which makes the folder conservative (only known framework frames fold).
fn user_packages() -> Vec<String> {
    let Ok(cwd) = crate::core::user_dirs::current_dir() else {
        return Vec::new();
    };
    match detect_user_packages(&cwd) {
        UserPackages::Configured(p) | UserPackages::Inferred(p) => p,
        UserPackages::Unknown => Vec::new(),
    }
}

fn fold_options(user_packages: &[String]) -> FoldOptions<'_> {
    FoldOptions {
        user_packages,
        max_frames_per_segment: MAX_FRAMES_PER_SEGMENT,
    }
}

#[derive(Debug, PartialEq)]
enum GradlewTask {
    Build,
    Test,
    ConnectedTest,
    Lint,
    Dependencies,
    /// `bootRun` / `bootTestRun`: a Spring Boot application's console output (G7).
    BootRun,
    Other,
}

// ── Argument grammar ────────────────────────────────────────────────────────

/// Gradle's parser is `org.gradle.cli`: POSIX-style clusters (`-Dk=v`, `-x test`), and `--`
/// ends only the *global* option region — tasks and their options may follow it.
const GRADLE_DIALECT: Dialect = Dialect {
    dash_dash: DashDashRole::EndsGlobalOptions,
    ..Dialect::Posix
};

/// Value-taking global options, transcribed from `gradlew --help` (8.14.3).
const GRADLE_GLOBAL_FLAGS: &[Flag] = &[
    Flag::pair("b", "build-file").takes(ValueSpec::value()),
    Flag::pair("c", "settings-file").takes(ValueSpec::value()),
    Flag::long("configuration-cache-problems").takes(ValueSpec::value()),
    Flag::long("console").takes(ValueSpec::value()),
    Flag::pair("D", "system-prop").takes(ValueSpec::value()),
    Flag::pair("F", "dependency-verification").takes(ValueSpec::value()),
    Flag::pair("g", "gradle-user-home").takes(ValueSpec::value()),
    Flag::pair("I", "init-script").takes(ValueSpec::value()),
    Flag::long("include-build").takes(ValueSpec::value()),
    Flag::pair("M", "write-verification-metadata").takes(ValueSpec::value()),
    Flag::long("max-workers").takes(ValueSpec::value()),
    Flag::pair("P", "project-prop").takes(ValueSpec::value()),
    Flag::pair("p", "project-dir").takes(ValueSpec::value()),
    Flag::long("priority").takes(ValueSpec::value()),
    Flag::long("project-cache-dir").takes(ValueSpec::value()),
    Flag::long("update-locks").takes(ValueSpec::value()),
    Flag::long("warning-mode").takes(ValueSpec::value()),
    Flag::pair("x", "exclude-task").takes(ValueSpec::value()),
];

/// Value-taking task options (test, dependencies/dependencyInsight, bootRun/run, help, tasks,
/// init, wrapper). They are per task and not listed by `--help`, so the common ones are added
/// by hand. A value-taking task option missing here makes its value look like a task name,
/// which at worst routes the run to `Other` (unfiltered passthrough).
const GRADLE_TASK_FLAGS: &[Flag] = &[
    Flag::long("tests").takes(ValueSpec::value()),
    Flag::long("configuration").takes(ValueSpec::value()),
    Flag::long("dependency").takes(ValueSpec::value()),
    Flag::long("args").takes(ValueSpec::value()),
    Flag::long("task").takes(ValueSpec::value()),
    Flag::long("group").takes(ValueSpec::value()),
    Flag::long("type").takes(ValueSpec::value()),
    Flag::long("dsl").takes(ValueSpec::value()),
    Flag::long("package").takes(ValueSpec::value()),
    Flag::long("project-name").takes(ValueSpec::value()),
    Flag::long("test-framework").takes(ValueSpec::value()),
    Flag::long("gradle-version").takes(ValueSpec::value()),
    Flag::long("distribution-type").takes(ValueSpec::value()),
    Flag::long("gradle-distribution-url").takes(ValueSpec::value()),
    Flag::long("gradle-distribution-sha256-sum").takes(ValueSpec::value()),
];

const GRADLE_GRAMMAR: Grammar =
    Grammar::new(GRADLE_DIALECT, &[GRADLE_GLOBAL_FLAGS, GRADLE_TASK_FLAGS]);

fn gradle_tokens(args: &[String]) -> Vec<Token<'_>> {
    tokenize_grammar(args, &GRADLE_GRAMMAR)
}

/// `--stacktrace`/`--info`/`--debug`/`--full-stacktrace` (or `-s`/`-i`/`-d`/`-S`) mean the
/// user asked for the full output. Only the global region counts: past `--` the same words
/// are task options.
fn is_verbose(args: &[String]) -> bool {
    let tokens = gradle_tokens(args);
    before_dashdash(&tokens).iter().any(|t| match t.kind {
        TokenKind::Long => matches!(t.text, "stacktrace" | "full-stacktrace" | "info" | "debug"),
        TokenKind::Short => matches!(t.text, "s" | "S" | "i" | "d"),
        TokenKind::Positional | TokenKind::DashDash => false,
    })
}

fn detect_task(args: &[String]) -> GradlewTask {
    // Use the last task (free positional), ignoring `clean`, to determine the filter.
    // Option values (`--tests <pattern>`, `-x test`, `-Pk=v`) are not tasks.
    // Example: `clean assembleDebug` → Build (last non-clean task).
    // Note: for mixed-task invocations like `test assemble`, last wins.
    let task = gradle_tokens(args)
        .iter()
        .filter(|t| t.is_free_positional())
        .map(|t| t.text.to_lowercase())
        .rfind(|t| t != "clean")
        .unwrap_or_default();

    // Before the `test` check: `bootTestRun` runs the application, not the tests.
    let task_name = task.rsplit(':').next().unwrap_or_default();
    if matches!(task_name, "bootrun" | "boottestrun") {
        GradlewTask::BootRun
    } else if task.contains("connected") {
        GradlewTask::ConnectedTest
    } else if task.contains("test") {
        GradlewTask::Test
    } else if task.contains("assemble")
        || task.contains("build")
        || task.contains("bundle")
        || task.contains("install")
    {
        GradlewTask::Build
    } else if task.contains("lint") || task.contains("ktlint") || task.contains("detekt") {
        GradlewTask::Lint
    } else if task == "check" {
        GradlewTask::Test
    } else if task.contains("dependencies") {
        GradlewTask::Dependencies
    } else if task.is_empty() {
        // Only "clean" was passed (filtered out above) → treat as Build to filter task noise
        GradlewTask::Build
    } else {
        GradlewTask::Other
    }
}

/// Returns the Gradle executable: prefers `./gradlew` (wrapper), falls back to `gradle`.
fn gradlew_binary() -> &'static str {
    if cfg!(windows) {
        if std::path::Path::new(".\\gradlew.bat").exists() {
            ".\\gradlew.bat"
        } else {
            "gradle"
        }
    } else if std::path::Path::new("./gradlew").exists() {
        "./gradlew"
    } else {
        "gradle"
    }
}

/// Builds a Gradle `Command`.
///
/// Local wrappers (`./gradlew`, `gradlew.bat`) are passed as string literals so
/// semgrep's `dynamic-command-execution` rule stays happy. The `gradle` system
/// binary is resolved via `resolved_command("gradle")` for PATHEXT support on
/// Windows (`.CMD`/`.BAT` shims) — matches how cargo, golangci-lint, etc. do it.
fn new_gradle_command(args: &[String]) -> Command {
    let mut cmd = if cfg!(windows) {
        if std::path::Path::new(".\\gradlew.bat").exists() {
            Command::new(".\\gradlew.bat")
        } else {
            resolved_command("gradle")
        }
    } else if std::path::Path::new("./gradlew").exists() {
        Command::new("./gradlew")
    } else {
        resolved_command("gradle")
    };
    cmd.args(args);
    cmd
}

/// `StreamFilter` for build mode: `GradleOutputFilter`, keeping blank lines.
struct BuildLineFilter<'a>(GradleOutputFilter<'a>);

fn with_newlines(lines: Vec<String>) -> String {
    lines.into_iter().map(|l| l + "\n").collect()
}

impl StreamFilter for BuildLineFilter<'_> {
    fn feed_line(&mut self, line: &str) -> Option<String> {
        let out = with_newlines(self.0.feed_line(line));
        (!out.is_empty()).then_some(out)
    }

    fn flush(&mut self) -> String {
        with_newlines(self.0.finish())
    }
}

pub fn run(args: &[String], verbose: u8) -> Result<i32> {
    // Verbose flags bypass filtering — user wants full output
    if is_verbose(args) {
        let osargs: Vec<OsString> = args.iter().map(OsString::from).collect();
        return runner::run_passthrough(gradlew_binary(), &osargs, verbose);
    }

    let cmd = new_gradle_command(args);
    let args_display = display_args(args);
    let tool = gradlew_binary();

    match detect_task(args) {
        GradlewTask::Build => {
            let pkgs = user_packages();
            runner::run_streamed(
                cmd,
                tool,
                &args_display,
                Box::new(BuildLineFilter(GradleOutputFilter::new(
                    fold_options(&pkgs),
                    true,
                ))),
                RunOptions::with_tee("gradlew_build").always_recall(),
            )
        }
        GradlewTask::Test => {
            let pkgs = user_packages();
            // G8: the default format prints no failure message; the XML reports have it.
            let reports = super::gradle_report::TestReports::new(&gradle_tokens(args));
            runner::run_filtered(
                cmd,
                tool,
                &args_display,
                |out| reports.enrich(out, filter_test(out, &pkgs), fold_options(&pkgs)),
                RunOptions::with_tee("gradlew_test").always_recall(),
            )
        }
        GradlewTask::ConnectedTest => {
            let pkgs = user_packages();
            runner::run_filtered(
                cmd,
                tool,
                &args_display,
                |out| filter_connected(out, &pkgs),
                RunOptions::with_tee("gradlew_connected").always_recall(),
            )
        }
        GradlewTask::Lint => runner::run_filtered(
            cmd,
            tool,
            &args_display,
            filter_lint,
            RunOptions::with_tee("gradlew_lint").always_recall(),
        ),
        GradlewTask::Dependencies => runner::run_filtered(
            cmd,
            tool,
            &args_display,
            filter_dependencies,
            RunOptions::with_tee("gradlew_deps").always_recall(),
        ),
        // Streamed: the application may run until it is stopped, so its log must not wait
        // for the process to exit.
        GradlewTask::BootRun => {
            let pkgs = user_packages();
            runner::run_streamed(
                cmd,
                tool,
                &args_display,
                Box::new(BootRunFilter::new(fold_options(&pkgs))),
                RunOptions::with_tee("gradlew_bootrun").always_recall(),
            )
        }
        GradlewTask::Other => {
            let osargs: Vec<OsString> = args.iter().map(OsString::from).collect();
            runner::run_passthrough(gradlew_binary(), &osargs, verbose)
        }
    }
}

// ── bootRun filter (G7) ──────────────────────────────────────────────────────

/// `bootRun` / `bootTestRun`: the application's console output goes through
/// `SpringLogFilter`, which drops the banner, INFO/DEBUG/TRACE logs and the condition report
/// behind counted markers, keeps WARN/ERROR logs, `Started … in`, the port and
/// `APPLICATION FAILED TO START` whole, and folds stack traces. It keeps every line it does
/// not recognise, so the application's own prints and Gradle's `FAILURE:` /
/// `* What went wrong:` section and `BUILD …` lines pass through. Only Gradle's
/// non-whitelisted chatter is dropped here, as build mode drops it: task lines, the
/// `* Try:` hints, daemon and deprecation notes — each with the blank lines after it.
struct BootRunFilter<'a> {
    spring: SpringLogFilter<'a>,
    /// After a dropped Gradle line: the blank lines that follow belong to it.
    skip_blanks: bool,
    /// Nothing but blank lines would have been shown so far: drop them.
    at_start: bool,
}

impl<'a> BootRunFilter<'a> {
    fn new(opts: FoldOptions<'a>) -> Self {
        Self {
            spring: SpringLogFilter::new(opts),
            skip_blanks: false,
            at_start: true,
        }
    }

    fn is_gradle_chatter(line: &str) -> bool {
        !has_whitelist_keyword(line)
            && (TASK_LINE.is_match(line)
                || TRY_SECTION.is_match(line)
                || DAEMON_LINE.is_match(line)
                || line.starts_with("[Incubating] "))
    }

    fn emit(&mut self, lines: Vec<String>) -> String {
        let mut out = String::new();
        for l in lines {
            if self.at_start && l.trim().is_empty() {
                continue;
            }
            self.at_start = false;
            out.push_str(&l);
            out.push('\n');
        }
        out
    }
}

impl StreamFilter for BootRunFilter<'_> {
    fn feed_line(&mut self, line: &str) -> Option<String> {
        if Self::is_gradle_chatter(line) {
            self.skip_blanks = true;
            return None;
        }
        if self.skip_blanks && line.trim().is_empty() {
            return None;
        }
        self.skip_blanks = false;
        let lines = self.spring.feed_line(line);
        let out = self.emit(lines);
        (!out.is_empty()).then_some(out)
    }

    fn flush(&mut self) -> String {
        let lines = self.spring.finish();
        self.emit(lines)
    }
}

// ── Build filter predicate ────────────────────────────────────────────────────

fn filter_build_line(line: &str) -> bool {
    static PROGRESS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\s*\d+%|^Downloading|^Configuring|^Resolving|^\[Incubating\]|^Wrote HTML report|^class \S+ could not|^\[android-")
                .unwrap()
    });
    static ERROR_LINE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)(^FAILURE:|^\* What went wrong:|^\* Where:|> Could not|e: |error:|^Execution failed|Lint found \d+ error)"
        )
        .unwrap()
    });
    // Compiler + gradle warnings: kotlinc emits "w: ", javac/gradle "warning:" or "Warning:"
    static WARN_LINE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(w: |warning:|Warning:|WARNING:)").unwrap());
    static BUILD_SCAN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"gradle\.com/s/|Publishing build scan").unwrap());

    // Always strip these
    if TASK_LINE.is_match(line)
        || DAEMON_LINE.is_match(line)
        || PROGRESS.is_match(line)
        || TRY_SECTION.is_match(line)
    {
        return false;
    }

    // Always keep these
    BUILD_STATUS.is_match(line)
        || ACTIONABLE.is_match(line)
        || ERROR_LINE.is_match(line)
        || WARN_LINE.is_match(line)
        || BUILD_SCAN.is_match(line)
        || line.trim().is_empty() // preserve blank lines that separate error sections
}

// ── Test output filter ────────────────────────────────────────────────────────

// Gradle prints each test event on an unindented line (`Class > method() FAILED`); the
// event's details follow as indented lines, possibly with blank lines in between, until the
// next unindented line. Two kinds of indented block matter:
//
// - **Failure block** (after `… FAILED`): the exception. Every line goes through
//   `StackTraceFolder`, so headers, messages, every `Caused by:` and the user frames survive
//   in both the default format (`Type at File.java:20`) and `exceptionFormat full` (G1, G10).
// - **Output block** (after `… STANDARD_OUT` / `STANDARD_ERROR`, from `showStandardStreams`):
//   the test's own console output — for `@SpringBootTest` the banner, the INFO log and the
//   condition report. It goes through `SpringLogFilter` (G4), then WARN/ERROR logs,
//   whitelisted lines, exceptions (folded) and Spring's `APPLICATION FAILED TO START` report
//   are kept; every other run of lines becomes a counted `… N lines omitted (kinds)` marker
//   in place, never a silent gap. See `compact_test_output`.
//
// Everything outside a block is build output: see `GradleOutputFilter::feed_outer`.
//
// Build mode (streamed) and test mode (buffered) share `GradleOutputFilter`: `gradlew build`
// runs the tests too, and `gradlew test` compiles first, so each mode meets the other's
// output.

static TEST_EVENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\S.* (PASSED|SKIPPED|FAILED)$").unwrap());
static OUTPUT_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\S.* STANDARD_(?:OUT|ERROR)$").unwrap());
static TEST_SUMMARY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\d+ tests? completed|\d+ tests? failed|There were failing tests|See the report at")
        .unwrap()
});
/// A compiler diagnostic: `<file>.java:9: error: cannot find symbol` (javac; kotlinc's `e: `
/// lines are already kept by `filter_build_line`).
static COMPILER_DIAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*\S.*\.(?:java|kt|kts|groovy|scala):\d+: (?:error|warning): ").unwrap()
});
/// javac's closing count: `4 errors`, `1 warning`.
static COMPILER_COUNT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d+ (?:errors?|warnings?)$").unwrap());

/// What an indented line after an unindented one belongs to.
enum TestBlock {
    None,
    Failure,
    Output(String),
}

fn leading_ws(line: &str) -> &str {
    &line[..line.len() - line.trim_start().len()]
}

/// The Gradle output filter shared by build and test mode (see the section comment above).
struct GradleOutputFilter<'a> {
    opts: FoldOptions<'a>,
    /// Build mode keeps blank lines (they separate error sections); test mode drops them.
    keep_blank: bool,
    block: TestBlock,
    folder: StackTraceFolder<'a>,
    /// Failure block: blank lines are emitted only when more block content follows.
    pending_blanks: usize,
    output_lines: Vec<String>,
    /// Inside a compiler diagnostic: the indentation of its first line. Its source line,
    /// `^` caret, `symbol:` and `location:` lines are indented further (G12).
    diag_indent: Option<usize>,
    /// The current diagnostic repeats one already shown: Gradle prints the whole compiler
    /// output a second time under `* What went wrong:`.
    diag_repeat: bool,
    seen_diags: std::collections::HashSet<String>,
    /// Lines of the current run of repeated compiler output, and the indentation of its marker.
    repeat_lines: usize,
    repeat_indent: String,
    /// Inside the `* What went wrong:` section, which runs to the next blank line.
    in_what_went_wrong: bool,
}

impl<'a> GradleOutputFilter<'a> {
    fn new(opts: FoldOptions<'a>, keep_blank: bool) -> Self {
        Self {
            opts,
            keep_blank,
            block: TestBlock::None,
            folder: StackTraceFolder::new(opts),
            pending_blanks: 0,
            output_lines: Vec::new(),
            diag_indent: None,
            diag_repeat: false,
            seen_diags: std::collections::HashSet::new(),
            repeat_lines: 0,
            repeat_indent: String::new(),
            in_what_went_wrong: false,
        }
    }

    fn feed_line(&mut self, line: &str) -> Vec<String> {
        let mut out = Vec::new();
        if !matches!(self.block, TestBlock::None) {
            let blank = line.trim().is_empty();
            if blank || line.starts_with([' ', '\t']) {
                match self.block {
                    TestBlock::Failure if blank => self.pending_blanks += 1,
                    TestBlock::Failure => {
                        for _ in 0..std::mem::take(&mut self.pending_blanks) {
                            out.extend(self.folder.feed_line(""));
                        }
                        out.extend(self.folder.feed_line(line));
                    }
                    _ => self.output_lines.push(line.to_string()),
                }
                return out;
            }
            // An unindented line ends the block.
            out.extend(self.end_block());
        }

        let event = if TASK_LINE.is_match(line) {
            None
        } else {
            TEST_EVENT.captures(line)
        };
        if event.is_some() || OUTPUT_HEADER.is_match(line) {
            self.flush_repeat(&mut out);
            self.diag_indent = None;
            self.in_what_went_wrong = false;
        }
        if OUTPUT_HEADER.is_match(line) {
            self.block = TestBlock::Output(line.to_string());
        } else if let Some(event) = event {
            if &event[1] == "FAILED" {
                out.push(line.to_string());
                self.block = TestBlock::Failure;
                self.folder = StackTraceFolder::new(self.opts);
            } // PASSED / SKIPPED: dropped
        } else {
            out.extend(self.feed_outer(line));
        }
        out
    }

    fn finish(&mut self) -> Vec<String> {
        let mut out = self.end_block();
        self.flush_repeat(&mut out);
        out
    }

    fn end_block(&mut self) -> Vec<String> {
        match std::mem::replace(&mut self.block, TestBlock::None) {
            TestBlock::Failure => {
                self.pending_blanks = 0;
                self.folder.finish()
            }
            TestBlock::Output(header) => {
                let lines = std::mem::take(&mut self.output_lines);
                compact_test_output(&header, &lines, self.opts)
            }
            TestBlock::None => Vec::new(),
        }
    }

    fn flush_repeat(&mut self, out: &mut Vec<String>) {
        let n = std::mem::take(&mut self.repeat_lines);
        if n > 0 {
            out.push(format!(
                "{}… {n} lines omitted (repeats the compiler output above)",
                self.repeat_indent
            ));
        }
    }

    /// A line outside any test block.
    fn feed_outer(&mut self, line: &str) -> Vec<String> {
        let mut out = Vec::new();
        let indent = leading_ws(line).len();
        let blank = line.trim().is_empty();

        if let Some(k) = self.diag_indent {
            if !blank && indent > k {
                if self.diag_repeat {
                    self.repeat_lines += 1;
                } else {
                    out.push(line.to_string());
                }
                return out;
            }
            self.diag_indent = None;
        }

        let is_diag = COMPILER_DIAG.is_match(line);
        if is_diag {
            self.diag_indent = Some(indent);
            self.diag_repeat = !self.seen_diags.insert(line.trim().to_string());
        }
        let repeat = (is_diag && self.diag_repeat)
            || (self.repeat_lines > 0 && COMPILER_COUNT.is_match(line.trim()));
        if repeat {
            if self.repeat_lines == 0 {
                self.repeat_indent = leading_ws(line).to_string();
            }
            self.repeat_lines += 1;
            return out;
        }
        self.flush_repeat(&mut out);

        if line.starts_with("* What went wrong:") {
            self.in_what_went_wrong = true;
        } else if self.in_what_went_wrong && (blank || line.starts_with("* ")) {
            self.in_what_went_wrong = false;
        }

        let keep = if blank {
            self.keep_blank
        } else {
            is_diag
                || self.in_what_went_wrong
                || COMPILER_COUNT.is_match(line)
                || TEST_SUMMARY.is_match(line)
                || filter_build_line(line)
                || has_whitelist_keyword(line)
        };
        if keep {
            out.push(line.to_string());
        }
        out
    }
}

fn filter_test(output: &str, user_packages: &[String]) -> String {
    if output.is_empty() {
        return String::new();
    }

    let mut filter = GradleOutputFilter::new(fold_options(user_packages), false);
    let mut result_lines: Vec<String> = Vec::new();
    for line in output.lines() {
        result_lines.extend(filter.feed_line(line));
    }
    result_lines.extend(filter.finish());

    let filtered = result_lines.join("\n");

    // Guarantee non-empty output
    if filtered.trim().is_empty() {
        if output.contains("BUILD SUCCESSFUL") {
            return "ok ✓ (no test output — add testLogging to build.gradle for details)"
                .to_string();
        }
        return output.trim().to_string();
    }

    filtered
}

/// Compacts one `STANDARD_OUT` / `STANDARD_ERROR` block (see the section comment above).
///
/// Two passes. [`filter_spring_log`] first: it drops the banner, INFO/DEBUG/TRACE logs and
/// the condition report behind counted markers, rewrites WARN/ERROR logs to
/// `LEVEL logger: message`, folds stack traces and merges repeated lines. Then everything
/// it kept that is still not worth showing for a test (the `Started … in` INFO, Mockito and
/// JVM agent notices, a MockMvc `print()` dump, the test's own prints) joins the omitted run:
/// each run becomes one `… N lines omitted (kinds)` marker, `output` naming the lines this
/// second pass dropped. A block with nothing worth keeping collapses into one marker that
/// names the header.
fn compact_test_output(header: &str, lines: &[String], opts: FoldOptions) -> Vec<String> {
    static EXC_HEADER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"^(?:Exception in thread "[^"]*" )?(?:[A-Za-z_$][\w$]*\.)+[A-Z][\w$]*(?:Exception|Error|Throwable)(?::|\s|$)"#,
        )
        .unwrap()
    });
    static FRAME_OR_MORE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:at \S+\(.*\)|\.\.\. \d+ (?:more|common frames omitted)|… \d+ frames omitted \(.*\))")
            .unwrap()
    });
    /// `SpringLogFilter`'s own marker: `… 12 lines omitted (banner, INFO)`.
    static SPRING_MARKER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^… (\d+) lines? omitted \(([^)]*)\)$").unwrap());
    /// A WARN log as `SpringLogFilter` rewrites it (ERROR lines are whitelisted anyway).
    static WARN_LOG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^WARN \S+:(?: |$)").unwrap());
    /// `SpringLogFilter`'s dedup suffix: the line stands for N lines.
    static REPEAT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r" \(×(\d+)\)$").unwrap());
    /// A `key = value` line of a MockMvc `print()` dump.
    static MOCKMVC_FIELD: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z ]* = ").unwrap());
    const MOCKMVC_SECTIONS: &[&str] = &[
        "MockHttpServletRequest:",
        "Handler:",
        "Async:",
        "Resolved Exception:",
        "ModelAndView:",
        "FlashMap:",
        "MockHttpServletResponse:",
    ];
    const KIND_OUTPUT: &str = "output";
    const KIND_MOCKMVC: &str = "MockMvc print";

    #[derive(Default)]
    struct Run {
        lines: usize,
        kinds: Vec<String>,
    }
    impl Run {
        fn add(&mut self, n: usize, kind: &str) {
            self.lines += n;
            if !self.kinds.iter().any(|k| k == kind) {
                self.kinds.push(kind.to_string());
            }
        }
        fn marker(&mut self) -> Option<String> {
            let run = std::mem::take(self);
            (run.lines > 0).then(|| {
                let noun = if run.lines == 1 { "line" } else { "lines" };
                format!(
                    "    … {} {noun} omitted ({})",
                    run.lines,
                    run.kinds.join(", ")
                )
            })
        }
    }

    let filtered = filter_spring_log(&lines.join("\n"), &opts);
    let filtered: Vec<&str> = filtered.lines().collect();
    let mut kept: Vec<String> = Vec::new();
    let mut run = Run::default();
    let mut total_omitted = 0usize;
    let mut report = SpringFailureReport::default();
    // Inside a MockMvc dump: the indentation of its section headers.
    let mut mockmvc: Option<usize> = None;
    let mut keep_next_field = false;
    for (i, line) in filtered.iter().copied().enumerate() {
        let t = line.trim();
        let in_report = report.feed(t);
        // Blank and `*****` lines carry nothing: neither kept nor counted.
        if t.is_empty() || t.chars().all(|c| c == '*') {
            continue;
        }

        // A MockMvc `print()` dump (G4) collapses whole: the assertion message already
        // says what differed, and the full output has the rest. Only a resolved exception
        // that is not `null` stays, header and type.
        let indent = leading_ws(line).len();
        if mockmvc.is_none() && t == MOCKMVC_SECTIONS[0] {
            mockmvc = Some(indent);
        }
        if let Some(base) = mockmvc {
            let keep = if indent == base && MOCKMVC_SECTIONS.contains(&t) {
                let next = filtered[i + 1..]
                    .iter()
                    .map(|l| l.trim())
                    .find(|l| !l.is_empty());
                keep_next_field = t == "Resolved Exception:"
                    && next.is_some_and(|n| n.starts_with("Type = ") && n != "Type = null");
                Some(keep_next_field)
            } else if indent > base && MOCKMVC_FIELD.is_match(t) {
                Some(std::mem::take(&mut keep_next_field))
            } else {
                mockmvc = None;
                None
            };
            match keep {
                Some(true) => {
                    kept.extend(run.marker());
                    kept.push(line.to_string());
                    continue;
                }
                Some(false) => {
                    run.add(1, KIND_MOCKMVC);
                    total_omitted += 1;
                    continue;
                }
                None => {}
            }
        }
        if let Some(caps) = SPRING_MARKER.captures(t) {
            let n: usize = caps[1].parse().unwrap_or(1);
            for kind in caps[2].split(", ") {
                run.add(0, kind);
            }
            run.lines += n;
            total_omitted += n;
            continue;
        }
        let keep = in_report
            || has_whitelist_keyword(line)
            || t.starts_with("Suppressed:")
            || EXC_HEADER.is_match(t)
            || FRAME_OR_MORE.is_match(t)
            || WARN_LOG.is_match(t);
        if keep {
            kept.extend(run.marker());
            kept.push(line.to_string());
        } else {
            let n = REPEAT
                .captures(t)
                .and_then(|c| c[1].parse().ok())
                .unwrap_or(1);
            run.add(n, KIND_OUTPUT);
            total_omitted += n;
        }
    }

    let any_kept = kept.iter().any(|l| !l.trim_start().starts_with("… "));
    if !any_kept {
        return if total_omitted == 0 {
            Vec::new()
        } else {
            vec![format!("… {total_omitted} lines omitted ({header})")]
        };
    }
    kept.extend(run.marker());
    let mut out = vec![header.to_string()];
    out.extend(kept);
    out
}

/// Spring Boot's failure-analyzer report, kept whole: from `APPLICATION FAILED TO START`
/// through the end of the `Action:` paragraph. `Description:` / `Action:` carry no whitelist
/// keyword, and they are the most readable explanation of a startup failure (G5).
#[derive(Default)]
struct SpringFailureReport {
    active: bool,
    in_action: bool,
    action_has_text: bool,
}

impl SpringFailureReport {
    /// Feeds one trimmed line; true while the line belongs to the report.
    fn feed(&mut self, t: &str) -> bool {
        if !self.active {
            if t.contains("APPLICATION FAILED TO START") {
                *self = Self {
                    active: true,
                    ..Self::default()
                };
                return true;
            }
            return false;
        }
        if t == "Action:" {
            self.in_action = true;
        } else if self.in_action && !t.is_empty() {
            self.action_has_text = true;
        } else if self.action_has_text && t.is_empty() {
            *self = Self::default();
            return false;
        }
        true
    }
}

// ── Connected / instrumented test filter ─────────────────────────────────────

fn filter_connected(output: &str, user_packages: &[String]) -> String {
    static INSTRUMENTATION_STATUS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^INSTRUMENTATION_STATUS[_CODE]*:").unwrap());
    static INSTRUMENTATION_RESULT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^INSTRUMENTATION_RESULT:").unwrap());
    static INSTRUMENTATION_CODE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^INSTRUMENTATION_CODE:").unwrap());
    static STARTING_TESTS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^Starting \d+ tests? on ").unwrap());
    static INSTALLING_APK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^Installing APK").unwrap());

    if output.is_empty() {
        return String::new();
    }

    // Special case: no device
    if output.contains("No connected devices!") {
        return "connectedAndroidTest failed: No connected devices! Start an emulator or connect a device.".to_string();
    }

    let mut result_lines: Vec<&str> = Vec::new();

    for line in output.lines() {
        if INSTRUMENTATION_STATUS.is_match(line)
            || INSTRUMENTATION_RESULT.is_match(line)
            || INSTRUMENTATION_CODE.is_match(line)
            || STARTING_TESTS.is_match(line)
            || INSTALLING_APK.is_match(line)
            || TASK_LINE.is_match(line)
            || TRY_SECTION.is_match(line)
        {
            continue;
        }
        result_lines.push(line);
    }

    // After stripping instrumentation noise, connected test output uses the same
    // PASSED/FAILED line format as unit tests — delegate to filter_test.
    let joined = result_lines.join("\n");
    let filtered = filter_test(&joined, user_packages);

    if filtered.trim().is_empty() {
        return "ok ✓ (connected tests passed)".to_string();
    }
    filtered
}

// ── Lint output filter ────────────────────────────────────────────────────────

fn filter_lint(output: &str) -> String {
    // Android lint errors: src/main/java/Foo.kt:45: Error: message [IssueId]
    static ANDROID_LINT_ERROR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[^:]+:\d+:.*[Ee]rror:.*\[").unwrap());
    // Android lint warnings: src/main/java/Foo.kt:89: Warning: message [IssueId]
    static ANDROID_LINT_WARNING: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[^:]+:\d+:.*[Ww]arning:.*\[").unwrap());
    // ktlint: file:line:col: Lint error > message
    static KTLINT_VIOLATION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[^:]+:\d+:\d+:.*[Ll]int").unwrap());
    // detekt: file:line:col: error - message
    static DETEKT_VIOLATION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[^:]+:\d+:\d+:.*error").unwrap());
    // Summary lines
    static SUMMARY_LINE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\d+ (issues?|errors?|warnings?)").unwrap());
    // Strip report path lines (too long)
    static REPORT_LINE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"Wrote (HTML|XML|text) report|file://|/build/reports/lint").unwrap()
    });

    if output.is_empty() {
        return String::new();
    }

    // Android lint emits violation + code snippet + caret + explanation,
    // separated from the next violation by a blank line. We keep up to 3
    // non-empty context lines so the LLM sees what code is wrong without
    // having to open the file.
    const MAX_CONTEXT_LINES: usize = 3;

    let mut result_lines: Vec<&str> = Vec::new();
    let mut context_remaining: usize = 0;

    for line in output.lines() {
        if TASK_LINE.is_match(line) || TRY_SECTION.is_match(line) || REPORT_LINE.is_match(line) {
            context_remaining = 0;
            continue;
        }

        let is_android_lint =
            ANDROID_LINT_ERROR.is_match(line) || ANDROID_LINT_WARNING.is_match(line);

        if BUILD_STATUS.is_match(line)
            || ACTIONABLE.is_match(line)
            || SUMMARY_LINE.is_match(line)
            || is_android_lint
            || KTLINT_VIOLATION.is_match(line)
            || DETEKT_VIOLATION.is_match(line)
        {
            result_lines.push(line);
            // Only Android lint violations have multi-line context;
            // ktlint/detekt/summary lines are single-line.
            context_remaining = if is_android_lint {
                MAX_CONTEXT_LINES
            } else {
                0
            };
            continue;
        }

        if context_remaining > 0 {
            if line.trim().is_empty() {
                // Blank line terminates the context block
                context_remaining = 0;
            } else {
                result_lines.push(line);
                context_remaining -= 1;
            }
        }
    }

    let filtered = result_lines.join("\n");

    if filtered.trim().is_empty() {
        if output.contains("BUILD SUCCESSFUL") {
            return "ok ✓ lint passed".to_string();
        }
        return output.trim().to_string();
    }

    filtered
}

// ── Dependencies output filter ───────────────────────────────────────────────

fn filter_dependencies(output: &str) -> String {
    if output.is_empty() {
        return String::new();
    }

    let mut configs: Vec<(String, Vec<String>)> = Vec::new();
    let mut current_config = String::new();
    let mut current_deps: Vec<String> = Vec::new();
    let mut total_deps = 0;

    for line in output.lines() {
        let trimmed = line.trim();

        // Skip noise
        if trimmed.is_empty()
            || TASK_LINE.is_match(trimmed)
            || TRY_SECTION.is_match(trimmed)
            || BUILD_STATUS.is_match(trimmed)
            || ACTIONABLE.is_match(trimmed)
            || trimmed.starts_with("Downloading")
            || trimmed.starts_with("Download ")
            || trimmed.starts_with("Starting a Gradle")
            || trimmed == "No dependencies"
            || trimmed == "(n)"
        {
            continue;
        }

        // Configuration header: "compileClasspath - Compile classpath for source set 'main'."
        // Not indented, not a tree line, contains " - "
        if !trimmed.starts_with('+')
            && !trimmed.starts_with('|')
            && !trimmed.starts_with('\\')
            && !trimmed.starts_with(' ')
            && trimmed.contains(" - ")
        {
            if !current_config.is_empty() && !current_deps.is_empty() {
                configs.push((current_config.clone(), current_deps.clone()));
            }
            current_config = trimmed.split(" - ").next().unwrap_or(trimmed).to_string();
            current_deps = Vec::new();
            continue;
        }

        // Top-level dependencies only (first level of the tree).
        // Check the *untrimmed* line — top-level deps start at column 0,
        // transitive deps are indented (e.g., "|    +---" or "     \---").
        if (line.starts_with("+---") || line.starts_with("\\---")) && !current_config.is_empty() {
            let dep = trimmed
                .trim_start_matches("+--- ")
                .trim_start_matches("\\--- ")
                .to_string();
            current_deps.push(dep);
            total_deps += 1;
        }
    }

    // Flush last config
    if !current_config.is_empty() && !current_deps.is_empty() {
        configs.push((current_config, current_deps));
    }

    if configs.is_empty() {
        if output.contains("BUILD SUCCESSFUL") {
            return "ok ✓ no dependencies".to_string();
        }
        return output.trim().to_string();
    }

    let mut result = format!(
        "{} top-level dependencies across {} configurations\n",
        total_deps,
        configs.len()
    );

    const MAX_GRADLE_DEPS: usize = CAP_LIST;
    for (config, deps) in &configs {
        result.push_str(&format!("\n{} ({}):\n", config, deps.len()));
        for dep in deps.iter().take(MAX_GRADLE_DEPS) {
            result.push_str(&format!("  {}\n", dep));
        }
        if deps.len() > MAX_GRADLE_DEPS {
            result.push_str(&format!("  ... +{} more\n", deps.len() - MAX_GRADLE_DEPS));
        }
    }

    result.trim_end().to_string()
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::arg_tokenizer::assert_takes_value_table;

    fn count_tokens(text: &str) -> usize {
        text.split_whitespace().count()
    }

    /// The same value-taking names, per token kind, as the `gradle_takes_value` table this
    /// grammar replaced when the fork moved to upstream v1.3.0's `Grammar`.
    #[test]
    fn test_gradle_grammar_matches_its_table() {
        assert_takes_value_table(
            &GRADLE_GRAMMAR,
            &[
                (
                    TokenKind::Short,
                    &["b", "c", "D", "F", "g", "I", "M", "P", "p", "x"],
                    Some(ValueSpec::value()),
                ),
                (
                    TokenKind::Long,
                    &[
                        "build-file",
                        "settings-file",
                        "configuration-cache-problems",
                        "console",
                        "system-prop",
                        "dependency-verification",
                        "gradle-user-home",
                        "init-script",
                        "include-build",
                        "write-verification-metadata",
                        "max-workers",
                        "project-prop",
                        "project-dir",
                        "priority",
                        "project-cache-dir",
                        "update-locks",
                        "warning-mode",
                        "exclude-task",
                        "tests",
                        "configuration",
                        "dependency",
                        "args",
                        "task",
                        "group",
                        "type",
                        "dsl",
                        "package",
                        "project-name",
                        "test-framework",
                        "gradle-version",
                        "distribution-type",
                        "gradle-distribution-url",
                        "gradle-distribution-sha256-sum",
                    ],
                    Some(ValueSpec::value()),
                ),
            ],
        );
    }

    // ── TASK DETECTION ────────────────────────────────────────────────────────

    #[test]
    fn test_detect_connected_wins_over_test() {
        // connectedAndroidTest contains "test" — ConnectedTest must win
        let args = vec!["connectedDebugAndroidTest".to_string()];
        assert_eq!(detect_task(&args), GradlewTask::ConnectedTest);
    }

    #[test]
    fn test_detect_assemble_debug() {
        let args = vec!["assembleDebug".to_string()];
        assert_eq!(detect_task(&args), GradlewTask::Build);
    }

    #[test]
    fn test_detect_test_debug_unit_test() {
        let args = vec!["testDebugUnitTest".to_string()];
        assert_eq!(detect_task(&args), GradlewTask::Test);
    }

    #[test]
    fn test_detect_module_prefixed_task() {
        let args = vec![":app:testDebugUnitTest".to_string()];
        assert_eq!(detect_task(&args), GradlewTask::Test);
    }

    #[test]
    fn test_detect_module_prefixed_assemble() {
        let args = vec![":app:assembleDebug".to_string()];
        assert_eq!(detect_task(&args), GradlewTask::Build);
    }

    #[test]
    fn test_detect_flag_value_does_not_trigger_test() {
        // -Pflavor=testRelease should NOT match Test when task is assemble
        let args = vec![
            "assembleRelease".to_string(),
            "-Pflavor=testRelease".to_string(),
        ];
        assert_eq!(detect_task(&args), GradlewTask::Build);
    }

    #[test]
    fn test_detect_multi_task_uses_last() {
        // clean assembleDebug → Build (last non-clean task)
        let args = vec!["clean".to_string(), "assembleDebug".to_string()];
        assert_eq!(detect_task(&args), GradlewTask::Build);
    }

    #[test]
    fn test_detect_lint() {
        let args = vec!["lint".to_string()];
        assert_eq!(detect_task(&args), GradlewTask::Lint);
    }

    #[test]
    fn test_detect_ktlint() {
        let args = vec!["ktlintCheck".to_string()];
        assert_eq!(detect_task(&args), GradlewTask::Lint);
    }

    #[test]
    fn test_detect_bundle() {
        let args = vec!["bundleRelease".to_string()];
        assert_eq!(detect_task(&args), GradlewTask::Build);
    }

    #[test]
    fn test_detect_unknown_passthrough() {
        let args = vec!["signingReport".to_string()];
        assert_eq!(detect_task(&args), GradlewTask::Other);
    }

    #[test]
    fn test_detect_clean_alone_is_build() {
        // "clean" alone → task.is_empty() after filtering → Build (strips task noise)
        let args = vec!["clean".to_string()];
        assert_eq!(detect_task(&args), GradlewTask::Build);
    }

    #[test]
    fn test_detect_install_debug() {
        let args = vec!["installDebug".to_string()];
        assert_eq!(detect_task(&args), GradlewTask::Build);
    }

    #[test]
    fn test_detect_uninstall_debug() {
        // "uninstallDebug" contains "install" → Build
        let args = vec!["uninstallDebug".to_string()];
        assert_eq!(detect_task(&args), GradlewTask::Build);
    }

    #[test]
    fn test_detect_clean_install() {
        // clean installDebug → last non-clean task is installDebug → Build
        let args = vec!["clean".to_string(), "installDebug".to_string()];
        assert_eq!(detect_task(&args), GradlewTask::Build);
    }

    #[test]
    fn test_detect_check() {
        let args = vec!["check".to_string()];
        assert_eq!(detect_task(&args), GradlewTask::Test);
    }

    #[test]
    fn test_detect_dependencies() {
        let args = vec!["dependencies".to_string()];
        assert_eq!(detect_task(&args), GradlewTask::Dependencies);
    }

    #[test]
    fn test_detect_dependencies_with_module() {
        // :app:dependencies → contains "dependencies"
        let args = vec![":app:dependencies".to_string()];
        assert_eq!(detect_task(&args), GradlewTask::Dependencies);
    }

    // ── BUILD FILTER ──────────────────────────────────────────────────────────

    #[test]
    fn test_build_success_strips_task_lines() {
        let input = r#"> Configure project :app
> Task :app:preBuild UP-TO-DATE
> Task :app:generateDebugBuildConfig UP-TO-DATE
> Task :app:generateDebugResValues UP-TO-DATE
> Task :app:generateDebugResources UP-TO-DATE
> Task :app:mergeDebugResources UP-TO-DATE
> Task :app:processDebugManifest UP-TO-DATE
> Task :app:compileDebugKotlin UP-TO-DATE
> Task :app:compileDebugJavaWithJavac UP-TO-DATE
> Task :app:validateSigningDebug UP-TO-DATE
> Task :app:packageDebug UP-TO-DATE
> Task :app:assembleDebug UP-TO-DATE

BUILD SUCCESSFUL in 1m 23s
42 actionable tasks: 42 executed"#;

        let filtered: Vec<&str> = input.lines().filter(|l| filter_build_line(l)).collect();
        let savings = 100.0
            - (count_tokens(&filtered.join("\n")) as f64 / count_tokens(input) as f64 * 100.0);
        assert!(
            savings >= 70.0,
            "Expected ≥70% savings, got {:.1}%",
            savings
        );
        assert!(filtered.iter().any(|l| l.contains("BUILD SUCCESSFUL")));
        assert!(!filtered.iter().any(|l| l.starts_with("> Task :")));
    }

    #[test]
    fn test_build_failure_preserves_errors_strips_try() {
        let input = r#"> Task :app:compileDebugKotlin FAILED

FAILURE: Build failed with an exception.

* What went wrong:
e: /src/app/MainActivity.kt: (42, 5): Unresolved reference: MyService

* Try:
> Run with --stacktrace option to get the stack trace.
> Run with --info or --debug option to get more log output.
> Get more help at https://help.gradle.org

BUILD FAILED in 12s"#;

        let filtered: Vec<&str> = input.lines().filter(|l| filter_build_line(l)).collect();
        assert!(filtered.iter().any(|l| l.contains("Unresolved reference")));
        assert!(filtered.iter().any(|l| l.contains("BUILD FAILED")));
        assert!(!filtered.iter().any(|l| l.contains("Run with --stacktrace")));
        assert!(!filtered.iter().any(|l| l.contains("Get more help at")));
    }

    #[test]
    fn test_build_filter_never_empty_on_success() {
        let input = r#"> Task :app:assembleDebug UP-TO-DATE
BUILD SUCCESSFUL in 3s
1 actionable tasks: 1 up-to-date"#;
        let filtered: Vec<&str> = input.lines().filter(|l| filter_build_line(l)).collect();
        assert!(
            !filtered.is_empty(),
            "Filter must not produce empty output on success"
        );
    }

    #[test]
    fn test_build_daemon_lines_stripped() {
        let input = r#"Starting a Gradle Daemon (subsequent builds will be faster)
Daemon will be stopped at the end of the build after running out of JVM memory
> Task :app:assembleDebug
BUILD SUCCESSFUL in 5s"#;
        let filtered: Vec<&str> = input.lines().filter(|l| filter_build_line(l)).collect();
        assert!(!filtered.iter().any(|l| l.contains("Daemon")));
        assert!(filtered.iter().any(|l| l.contains("BUILD SUCCESSFUL")));
    }

    #[test]
    fn test_build_scan_url_preserved() {
        let input = r#"> Task :app:assembleDebug
BUILD SUCCESSFUL in 5s
Publishing build scan...
https://gradle.com/s/abc123"#;
        let filtered: Vec<&str> = input.lines().filter(|l| filter_build_line(l)).collect();
        assert!(filtered.iter().any(|l| l.contains("gradle.com/s/")));
    }

    // ── TEST FILTER ───────────────────────────────────────────────────────────

    #[test]
    fn test_unit_test_failures_preserved_passes_stripped() {
        // Realistic test run with multi-frame JUnit stack traces
        let input = r#"> Task :app:testDebugUnitTest
com.example.FooTest > test1 PASSED
com.example.FooTest > test2 PASSED
com.example.FooTest > test3 PASSED
com.example.FooTest > test4 PASSED
com.example.FooTest > test5 PASSED
com.example.FooTest > test6 PASSED
com.example.FooTest > test7 PASSED
com.example.FooTest > testBar FAILED
    java.lang.AssertionError: expected:<3> but was:<-1>
        at org.junit.Assert.fail(Assert.java:89)
        at org.junit.Assert.assertEquals(Assert.java:197)
        at com.example.FooTest.testBar(FooTest.kt:25)
com.example.FooTest > testQux PASSED

10 tests completed, 1 failed"#;
        let out = filter_test(input, &[]);
        assert!(
            out.contains("testBar FAILED"),
            "FAILED test must be preserved"
        );
        assert!(
            out.contains("AssertionError"),
            "Exception class must be preserved"
        );
        assert!(
            out.contains("FooTest.testBar"),
            "User code frame must be preserved"
        );
        // WP-3G: the throw site (first frame) is always kept, and a lone framework frame
        // stays verbatim because a marker would not be shorter (plan §5.1 fold rules).
        assert!(
            out.contains("at org.junit.Assert.fail(Assert.java:89)"),
            "Throw-site frame must be kept"
        );
        assert!(!out.contains("PASSED"), "PASSED tests must be stripped");
        assert!(
            out.contains("10 tests completed, 1 failed"),
            "Summary must be preserved"
        );

        let savings = 100.0 - (count_tokens(&out) as f64 / count_tokens(input) as f64 * 100.0);
        assert!(
            savings >= 60.0,
            "Expected ≥60% savings, got {:.1}%",
            savings
        );
    }

    #[test]
    fn test_unit_test_skips_framework_frames() {
        let input = r#"com.example.CalcTest > testAdd FAILED
    java.lang.AssertionError: expected:<5> but was:<3>
        at org.junit.Assert.fail(Assert.java:89)
        at org.junit.Assert.assertEquals(Assert.java:197)
        at java.lang.reflect.Method.invoke(Method.java:498)
        at com.example.CalcTest.testAdd(CalcTest.kt:10)"#;
        let out = filter_test(input, &[]);
        assert!(
            out.contains("com.example.CalcTest.testAdd"),
            "User code frame must be shown"
        );
        // WP-3G: the throw site is kept; the framework frames after it fold into a marker.
        assert_eq!(
            out,
            "com.example.CalcTest > testAdd FAILED
    java.lang.AssertionError: expected:<5> but was:<3>
        at org.junit.Assert.fail(Assert.java:89)
        … 2 frames omitted (junit, jdk)
        at com.example.CalcTest.testAdd(CalcTest.kt:10)"
        );
    }

    #[test]
    fn test_unit_test_gradle_default_no_testlogging() {
        // Gradle default: no per-test lines shown
        let input = r#"> Task :app:testDebugUnitTest

BUILD SUCCESSFUL in 15s
3 actionable tasks: 1 executed, 2 up-to-date"#;
        let out = filter_test(input, &[]);
        assert!(
            out.contains("BUILD SUCCESSFUL") || out.contains("ok ✓"),
            "Must output something on success"
        );
        assert!(!out.is_empty(), "must not produce empty output");
    }

    #[test]
    fn test_unit_test_report_path_preserved() {
        let input = r#"There were failing tests. See the report at: file:///app/build/reports/tests/testDebugUnitTest/index.html
BUILD FAILED in 20s"#;
        let out = filter_test(input, &[]);
        assert!(out.contains("See the report at"));
        assert!(out.contains("BUILD FAILED"));
    }

    #[test]
    fn test_try_section_stripped_from_test_output() {
        let input = r#"com.example.FooTest > testBar FAILED
    java.lang.AssertionError: expected true

* Try:
> Run with --stacktrace option to get the stack trace.
> Run with --info or --debug option to get more log output.
> Get more help at https://help.gradle.org

BUILD FAILED in 5s"#;
        let out = filter_test(input, &[]);
        assert!(!out.contains("Run with --stacktrace"));
        assert!(!out.contains("Get more help at"));
        assert!(out.contains("BUILD FAILED"));
    }

    // ── CONNECTED TEST FILTER ─────────────────────────────────────────────────

    #[test]
    fn test_connected_strips_device_noise() {
        let input = r#"Starting 3 tests on Pixel_6_API_33(AVD) - 13
INSTRUMENTATION_STATUS: numtests=3
INSTRUMENTATION_STATUS_CODE: 1
com.example.MainActivityTest > exampleTest[Pixel_6_API_33] FAILED
    AssertionError: expected true
INSTRUMENTATION_STATUS_CODE: -2
Tests run: 3, Failures: 1, Errors: 0, Skipped: 0"#;
        let out = filter_connected(input, &[]);
        assert!(out.contains("FAILED"), "FAILED test must be preserved");
        assert!(
            !out.contains("INSTRUMENTATION_STATUS:"),
            "Instrumentation lines must be stripped"
        );
        assert!(
            !out.contains("Starting 3 tests"),
            "Starting tests line must be stripped"
        );
    }

    #[test]
    fn test_connected_no_device_error() {
        let input = "com.android.builder.testing.api.DeviceException: No connected devices!";
        let out = filter_connected(input, &[]);
        assert!(
            out.contains("No connected devices"),
            "Must show actionable error"
        );
    }

    // ── LINT FILTER ───────────────────────────────────────────────────────────

    #[test]
    fn test_lint_preserves_violations() {
        let input = r#"Wrote HTML report to file:/path/app/build/reports/lint-results-debug.html
src/main/java/com/example/MainActivity.kt:45: Error: Format string invalid [StringFormatInvalid]
  String.format(getString(R.string.no_args), arg)
  ^
0 errors, 4 warnings"#;
        let out = filter_lint(input);
        assert!(
            out.contains("StringFormatInvalid"),
            "Lint violation must be preserved"
        );
        assert!(
            out.contains("0 errors, 4 warnings"),
            "Summary must be preserved"
        );
        assert!(
            !out.contains("Wrote HTML report"),
            "Report path must be stripped"
        );
    }

    #[test]
    fn test_lint_preserves_warnings() {
        let input = r#"src/main/java/com/example/Utils.kt:89: Warning: HardcodedText [HardcodedText]
    return "Hello World"
           ~~~~~~~~~~~~~
src/main/res/layout/activity_main.xml:15: Warning: Missing contentDescription attribute on image [ContentDescription]
    <ImageView
Ran lint on variant debug: 2 warnings"#;
        let out = filter_lint(input);
        assert!(
            out.contains("HardcodedText"),
            "Warning violation must be preserved"
        );
        assert!(
            out.contains("ContentDescription"),
            "Warning violation must be preserved"
        );
        assert!(out.contains("2 warnings"), "Summary must be preserved");
    }

    #[test]
    fn test_lint_no_violations_success() {
        let input = r#"> Task :app:lint
BUILD SUCCESSFUL in 8s
3 actionable tasks: 1 executed, 2 up-to-date"#;
        let out = filter_lint(input);
        assert!(!out.is_empty(), "Must produce output on lint success");
        assert!(
            out.contains("BUILD SUCCESSFUL") || out.contains("ok ✓"),
            "Must indicate success"
        );
    }

    // ── FIXTURE-BASED TESTS ──────────────────────────────────────────────────

    #[test]
    fn test_build_fixture_token_savings() {
        let input = include_str!("../../../tests/fixtures/gradlew_build_raw.txt");
        let filtered: Vec<&str> = input.lines().filter(|l| filter_build_line(l)).collect();
        let savings = 100.0
            - (count_tokens(&filtered.join("\n")) as f64 / count_tokens(input) as f64 * 100.0);
        assert!(
            savings >= 70.0,
            "Build fixture: expected ≥70% savings, got {:.1}%",
            savings
        );
        assert!(!filtered.iter().any(|l| l.starts_with("> Task :")));
    }

    #[test]
    fn test_build_failed_fixture_token_savings() {
        let input = include_str!("../../../tests/fixtures/gradlew_build_failed_raw.txt");
        let filtered: Vec<&str> = input.lines().filter(|l| filter_build_line(l)).collect();
        assert!(
            filtered.iter().any(|l| l.contains("BUILD FAILED")),
            "BUILD FAILED must be preserved"
        );
        assert!(
            !filtered.iter().any(|l| l.contains("Run with --stacktrace")),
            "Try section must be stripped"
        );
    }

    #[test]
    fn test_test_fixture_preserves_failures() {
        let input = include_str!("../../../tests/fixtures/gradlew_test_raw.txt");
        let out = filter_test(input, &[]);
        assert!(!out.contains("PASSED"), "PASSED tests must be stripped");
        let savings = 100.0 - (count_tokens(&out) as f64 / count_tokens(input) as f64 * 100.0);
        assert!(
            savings >= 60.0,
            "Test fixture: expected ≥60% savings, got {:.1}%",
            savings
        );
    }

    #[test]
    fn test_test_failed_fixture_shows_user_code() {
        let input = include_str!("../../../tests/fixtures/gradlew_test_failed_raw.txt");
        let out = filter_test(input, &[]);
        assert!(out.contains("FAILED"), "FAILED tests must be preserved");
        assert!(
            out.contains("CalculatorTest.testSubtraction")
                || out.contains("MainViewModelTest.loadDataError"),
            "User code frame must be shown"
        );
        assert!(
            out.contains("5 tests completed, 2 failed"),
            "Summary must be preserved"
        );
    }

    #[test]
    fn test_connected_fixture_token_savings() {
        let input = include_str!("../../../tests/fixtures/gradlew_connected_raw.txt");
        let out = filter_connected(input, &[]);
        assert!(
            !out.contains("INSTRUMENTATION_STATUS"),
            "Instrumentation lines must be stripped"
        );
    }

    #[test]
    fn test_lint_fixture_token_savings() {
        let input = include_str!("../../../tests/fixtures/gradlew_lint_raw.txt");
        let out = filter_lint(input);
        assert!(
            !out.contains("Wrote HTML report"),
            "Report lines must be stripped"
        );
        let savings = 100.0 - (count_tokens(&out) as f64 / count_tokens(input) as f64 * 100.0);
        assert!(
            savings >= 60.0,
            "Lint fixture: expected ≥60% savings, got {:.1}%",
            savings
        );
    }

    // ── OUTPUT FORMAT TESTS ──────────────────────────────────────────────────

    #[test]
    fn test_build_success_output_format() {
        let input = include_str!("../../../tests/fixtures/gradlew_build_raw.txt");
        let output: String = input
            .lines()
            .filter(|l| filter_build_line(l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            output.contains("BUILD SUCCESSFUL"),
            "should keep BUILD SUCCESSFUL"
        );
        assert!(
            output.contains("actionable tasks"),
            "should keep actionable tasks line"
        );
        assert!(
            !output.contains("> Task :"),
            "should strip task progress lines"
        );
    }

    #[test]
    fn test_build_failed_output_format() {
        let input = include_str!("../../../tests/fixtures/gradlew_build_failed_raw.txt");
        let output: String = input
            .lines()
            .filter(|l| filter_build_line(l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(output.contains("BUILD FAILED"), "should keep BUILD FAILED");
        assert!(output.contains("FAILURE:"), "should keep failure header");
        assert!(output.contains("e: "), "should keep error lines");
        assert!(
            !output.contains("> Task :"),
            "should strip task progress lines"
        );
    }

    #[test]
    fn test_test_success_output_format() {
        let input = include_str!("../../../tests/fixtures/gradlew_test_raw.txt");
        let output = filter_test(input, &[]);
        assert!(
            output.contains("tests completed"),
            "should keep test summary"
        );
        assert!(
            output.contains("BUILD SUCCESSFUL"),
            "should keep BUILD SUCCESSFUL"
        );
        assert!(
            !output.contains("PASSED"),
            "should strip passing test lines"
        );
    }

    #[test]
    fn test_test_failed_output_format() {
        let input = include_str!("../../../tests/fixtures/gradlew_test_failed_raw.txt");
        let output = filter_test(input, &[]);
        assert!(output.contains("FAILED"), "should keep failed test names");
        assert!(
            output.contains("tests completed"),
            "should keep test summary"
        );
        assert!(output.contains("BUILD FAILED"), "should keep BUILD FAILED");
        assert!(
            !output.contains("PASSED"),
            "should strip passing test lines"
        );
        // WP-3G: was "no `at org.junit.` at all". The throw site is now always kept, so the
        // check is that only that first frame survives, not the frame after it.
        assert!(
            output.contains("at org.junit.Assert.fail(Assert.java:89)"),
            "should keep the throw-site frame"
        );
        assert!(
            output.contains("NotImplementedError: An operation is not implemented: TODO"),
            "kotlin exception line must be kept"
        );
    }

    #[test]
    fn test_connected_output_format() {
        let input = include_str!("../../../tests/fixtures/gradlew_connected_raw.txt");
        let output = filter_connected(input, &[]);
        assert!(
            output.contains("BUILD SUCCESSFUL"),
            "should keep BUILD SUCCESSFUL"
        );
        assert!(
            !output.contains("INSTRUMENTATION_STATUS"),
            "should strip instrumentation noise"
        );
    }

    #[test]
    fn test_lint_output_format() {
        let input = include_str!("../../../tests/fixtures/gradlew_lint_raw.txt");
        let output = filter_lint(input);
        assert!(output.contains("Error:"), "should keep error violations");
        assert!(
            output.contains("Warning:"),
            "should keep warning violations"
        );
        assert!(output.contains("BUILD FAILED"), "should keep BUILD FAILED");
        assert!(
            !output.contains("Wrote HTML report"),
            "should strip report paths"
        );
    }

    #[test]
    fn test_lint_preserves_code_context() {
        // Violation on line 1, then snippet + caret + explanation should all be kept
        // (up to 3 context lines, until blank line separator).
        let input = include_str!("../../../tests/fixtures/gradlew_lint_raw.txt");
        let output = filter_lint(input);
        assert!(
            output.contains("String.format(getString(R.string.template)"),
            "code snippet after Android lint error must be preserved"
        );
        assert!(
            output.contains("This format string placeholder index"),
            "explanation line after caret must be preserved"
        );
        assert!(
            output.contains("return \"Hello World\""),
            "code snippet after Android lint warning must be preserved"
        );
        assert!(
            output.contains("<ImageView"),
            "XML snippet after lint warning must be preserved"
        );
    }

    #[test]
    fn test_build_filter_keeps_compiler_warnings() {
        let input = r#"> Task :app:compileDebugKotlin
w: /src/Foo.kt: (42, 5): Parameter 'unused' is never used
warning: [options] bootstrap class path not set
Warning: Gradle deprecation detected

BUILD SUCCESSFUL in 4s"#;
        let filtered: Vec<&str> = input.lines().filter(|l| filter_build_line(l)).collect();
        let output = filtered.join("\n");
        assert!(output.contains("w: "), "kotlinc warnings must be kept");
        assert!(
            output.contains("warning: [options]"),
            "javac warnings must be kept"
        );
        assert!(
            output.contains("Warning: Gradle"),
            "Gradle warnings must be kept"
        );
        assert!(output.contains("BUILD SUCCESSFUL"), "status must be kept");
        assert!(
            !output.contains("> Task :"),
            "task progress must be stripped"
        );
    }

    // ── CHECK (BUILD FILTER ON MIXED OUTPUT) ────────────────────────────────

    #[test]
    fn test_build_filter_strips_configure_and_dokka_noise() {
        let input = r#"Calculating task graph as no cached configuration is available for tasks: check

> Configure project :core
class org.jetbrains.dokka.gradle.adapters.AndroidExtensionWrapper could not get Android Extension for project :core
[android-junit5]: Cannot configure Jacoco for this project

> Task :core:preBuild UP-TO-DATE
> Task :core:preDebugBuild UP-TO-DATE
> Task :core:compileDebugKotlin UP-TO-DATE
> Task :samplev2:lintDebug FAILED
Lint found 8 errors, 21 warnings. First failure:

/src/LogsScreen.kt:50: Error: Field requires API level 26 [NewApi]
    val uiState = viewModel.uiState.collectAsState()

[Incubating] Problems report is available at: file:///build/reports/problems.html

Deprecated Gradle features were used in this build, making it incompatible with Gradle 10.

You can use '--warning-mode all' to show the individual deprecation warnings.
388 actionable tasks: 97 executed

FAILURE: Build failed with an exception.

* What went wrong:
Execution failed for task ':samplev2:lintDebug'.

* Try:
> Run with --stacktrace option to get the stack trace.

BUILD FAILED in 3s"#;

        let filtered: Vec<&str> = input.lines().filter(|l| filter_build_line(l)).collect();
        let out = filtered.join("\n");

        // Must keep
        assert!(
            out.contains("BUILD FAILED"),
            "BUILD FAILED must be preserved"
        );
        assert!(out.contains("FAILURE:"), "FAILURE line must be preserved");
        assert!(
            out.contains("Execution failed"),
            "Execution failed must be preserved"
        );
        assert!(
            out.contains("Lint found 8 error"),
            "Lint summary must be preserved"
        );
        assert!(
            out.contains("Error: Field requires"),
            "Lint error must be preserved"
        );

        // Must strip
        assert!(
            !out.contains("Configure project"),
            "Configure lines must be stripped"
        );
        assert!(!out.contains("dokka"), "Dokka warnings must be stripped");
        assert!(
            !out.contains("android-junit5"),
            "Plugin warnings must be stripped"
        );
        assert!(!out.contains("> Task :"), "Task lines must be stripped");
        assert!(!out.contains("Incubating"), "Incubating must be stripped");
        assert!(
            !out.contains("Deprecated Gradle"),
            "Deprecated must be stripped"
        );
        assert!(
            !out.contains("Run with --stacktrace"),
            "Try section must be stripped"
        );

        let savings = 100.0 - (count_tokens(&out) as f64 / count_tokens(input) as f64 * 100.0);
        assert!(
            savings >= 60.0,
            "Expected ≥60% savings, got {:.1}%",
            savings
        );
    }

    // ── DEPENDENCIES FILTER ─────────────────────────────────────────────────

    #[test]
    fn test_dependencies_filter_extracts_top_level() {
        let input = r#"> Task :app:dependencies

------------------------------------------------------------
Project ':app'
------------------------------------------------------------

implementation - Implementation dependencies for the 'main' feature.
+--- org.jetbrains.kotlin:kotlin-stdlib:1.9.22
+--- androidx.core:core-ktx:1.12.0
+--- androidx.appcompat:appcompat:1.6.1
|    +--- androidx.annotation:annotation:1.3.0
|    +--- androidx.core:core:1.9.0
|    \--- androidx.cursoradapter:cursoradapter:1.0.0
+--- com.google.android.material:material:1.11.0
|    +--- androidx.annotation:annotation:1.2.0
|    +--- androidx.appcompat:appcompat:1.1.0
|    \--- androidx.recyclerview:recyclerview:1.0.0
\--- com.squareup.retrofit2:retrofit:2.9.0
     +--- com.squareup.okhttp3:okhttp:3.14.9
     \--- com.squareup.okio:okio:1.17.2

testImplementation - Test dependencies for the 'main' feature.
+--- junit:junit:4.13.2
\--- org.mockito:mockito-core:5.8.0

BUILD SUCCESSFUL in 2s
1 actionable tasks: 1 executed"#;

        let out = filter_dependencies(input);
        assert!(
            out.contains("implementation (5):"),
            "Must show config with count: {}",
            out
        );
        assert!(
            out.contains("testImplementation (2):"),
            "Must show test config: {}",
            out
        );
        assert!(
            out.contains("kotlin-stdlib"),
            "Must show top-level dep: {}",
            out
        );
        // Should NOT contain transitive deps
        assert!(
            !out.contains("cursoradapter"),
            "Transitive deps must be stripped: {}",
            out
        );

        let savings = 100.0 - (count_tokens(&out) as f64 / count_tokens(input) as f64 * 100.0);
        assert!(
            savings >= 60.0,
            "Expected ≥60% savings, got {:.1}%",
            savings
        );
    }

    #[test]
    fn test_dependencies_filter_empty() {
        assert_eq!(filter_dependencies(""), "");
    }

    #[test]
    fn test_dependencies_filter_no_deps() {
        let input = r#"> Task :app:dependencies
No dependencies

BUILD SUCCESSFUL in 1s"#;
        let out = filter_dependencies(input);
        assert!(out.contains("ok"), "Must show success: {}", out);
    }

    // ── EDGE CASES ────────────────────────────────────────────────────────────

    #[test]
    fn test_filter_empty_input() {
        assert_eq!(filter_test("", &[]), "");
        assert_eq!(filter_connected("", &[]), "");
        assert_eq!(filter_lint(""), "");
        assert_eq!(filter_dependencies(""), "");
    }

    #[test]
    fn test_build_filter_empty_line_preserved() {
        // Blank lines that separate error sections should be preserved
        assert!(filter_build_line(""), "empty line must pass through");
        assert!(
            filter_build_line("   "),
            "whitespace-only line must pass through"
        );
    }

    fn argv(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn test_verbose_flag_detection() {
        for verbose in [
            "assembleDebug --stacktrace",
            "testDebugUnitTest --info",
            "test --debug",
            "test --full-stacktrace",
            "test -s",
            "test -S",
            "test -i",
            "build -d",
            "test -is",
        ] {
            assert!(is_verbose(&argv(verbose)), "{verbose}");
        }
        for quiet in [
            "test",
            "test -Dorg.gradle.debug=true",
            "test -PlabTestLogging",
            "bootRun --debug-jvm",
            "test --tests --info", // `--info` is the value of `--tests`
            "-- test --info",      // past `--` it is a task option
        ] {
            assert!(!is_verbose(&argv(quiet)), "{quiet}");
        }
    }

    // ── G11：option values are not tasks ────────────────────────────────────

    #[test]
    fn test_detect_tests_filter_value_is_not_a_task() {
        // jvm_lab fixtures: `--tests com.example.lab.fail.single.*` used to route to Other
        for args in [
            "test --tests com.example.lab.fail.single.*",
            "test --tests=com.example.lab.pass.*",
            "test -PlabTestLogging --tests com.example.lab.fail.context.*",
            ":app:testDebugUnitTest --tests com.example.Foo --tests com.example.Bar",
        ] {
            assert_eq!(detect_task(&argv(args)), GradlewTask::Test, "{args}");
        }
    }

    #[test]
    fn test_detect_exclude_task_value_is_not_a_task() {
        // `build -x test` used to be routed to the test filter
        assert_eq!(detect_task(&argv("build -x test")), GradlewTask::Build);
        assert_eq!(
            detect_task(&argv("build --exclude-task test")),
            GradlewTask::Build
        );
    }

    #[test]
    fn test_detect_configuration_value_is_not_a_task() {
        assert_eq!(
            detect_task(&argv("dependencies --configuration runtimeClasspath")),
            GradlewTask::Dependencies
        );
    }

    #[test]
    fn test_detect_system_and_project_props_are_not_tasks() {
        assert_eq!(
            detect_task(&argv("assembleRelease -Pflavor=testRelease -Dx=test")),
            GradlewTask::Build
        );
        assert_eq!(
            detect_task(&argv("assembleRelease -P flavor=testRelease")),
            GradlewTask::Build
        );
    }

    #[test]
    fn test_detect_tasks_after_dash_dash() {
        // `--` ends only the global options; tasks may follow it
        assert_eq!(detect_task(&argv("--offline -- test")), GradlewTask::Test);
    }

    #[test]
    fn test_build_token_savings() {
        let input = r#"Starting a Gradle Daemon (subsequent builds will be faster)
> Configure project :app
> Task :app:preBuild UP-TO-DATE
> Task :app:generateDebugBuildConfig UP-TO-DATE
> Task :app:generateDebugResValues UP-TO-DATE
> Task :app:generateDebugResources UP-TO-DATE
> Task :app:mergeDebugResources UP-TO-DATE
> Task :app:processDebugManifest UP-TO-DATE
> Task :app:compileDebugKotlin UP-TO-DATE
> Task :app:compileDebugJavaWithJavac UP-TO-DATE
> Task :app:compileDebugSources UP-TO-DATE
> Task :app:mergeDebugShaders UP-TO-DATE
> Task :app:compileDebugShaders UP-TO-DATE
> Task :app:generateDebugAssets UP-TO-DATE
> Task :app:mergeDebugAssets UP-TO-DATE
> Task :app:mergeDebugJniLibFolders UP-TO-DATE
> Task :app:validateSigningDebug UP-TO-DATE
> Task :app:packageDebug UP-TO-DATE
> Task :app:assembleDebug UP-TO-DATE

BUILD SUCCESSFUL in 3s
18 actionable tasks: 18 up-to-date"#;

        let filtered: Vec<&str> = input.lines().filter(|l| filter_build_line(l)).collect();
        let token_savings = 100.0
            - (count_tokens(&filtered.join("\n")) as f64 / count_tokens(input) as f64 * 100.0);
        assert!(
            token_savings >= 70.0,
            "Expected ≥70% token savings, got {:.1}%",
            token_savings
        );
    }

    // ── jvm_lab fixtures (WP-1A) ─────────────────────────────────────────────

    const LAB: &str = "com.example.lab";

    fn lab() -> Vec<String> {
        vec![LAB.to_string()]
    }

    fn gunzip(bytes: &[u8]) -> String {
        use std::io::Read;
        let mut s = String::new();
        flate2::read::GzDecoder::new(bytes)
            .read_to_string(&mut s)
            .expect("gunzip");
        s
    }

    fn lab_fixture(name: &str) -> String {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/jvm_lab");
        let path = dir.join(name);
        if name.ends_with(".gz") {
            gunzip(&std::fs::read(&path).expect("fixture"))
        } else {
            std::fs::read_to_string(&path).expect("fixture")
        }
    }

    /// The jvm_lab fixtures were captured with `2>&1`, so Gradle's stderr (from the
    /// `N tests completed` / `FAILURE:` line through `BUILD FAILED`) sits *before* the final
    /// stdout line `N actionable tasks`. The runner hands the filter stdout then stderr (G13),
    /// so move that last stdout line in front of the stderr part, as a real run sees it
    /// (checked against a separate stdout/stderr capture of the single_fail scenario).
    fn runner_order(raw: &str) -> String {
        let lines: Vec<&str> = raw.lines().collect();
        let Some(last) = lines.iter().rposition(|l| ACTIONABLE.is_match(l)) else {
            return raw.to_string();
        };
        let Some(start) = lines[..last].iter().position(|l| {
            TEST_SUMMARY.is_match(l) && !l.starts_with(' ') || l.starts_with("FAILURE:")
        }) else {
            return raw.to_string();
        };
        let mut out: Vec<&str> = lines[..start].to_vec();
        out.push(lines[last]);
        out.extend(&lines[start..last]);
        out.extend(&lines[last + 1..]);
        out.join("\n") + "\n"
    }

    const GRADLE_TEST_FIXTURES: &[&str] = &[
        "gradlew_test_pass_raw.txt",
        "gradlew_test_single_fail_raw.txt",
        "gradlew_test_multi_fail_raw.txt",
        "gradlew_test_deep_cause_raw.txt",
        "gradlew_test_springboot_fail_raw.txt",
        "gradlew_test_startup_fail_raw.txt",
        "gradlew_test_all_raw.txt",
        "gradlew_test_pass_testlogging_raw.txt",
        "gradlew_test_single_fail_testlogging_raw.txt",
        "gradlew_test_multi_fail_testlogging_raw.txt",
        "gradlew_test_deep_cause_testlogging_raw.txt",
        "gradlew_test_springboot_fail_testlogging_raw.txt",
        "gradlew_test_startup_fail_testlogging_raw.txt",
        "gradlew_test_all_testlogging_raw.txt.gz",
    ];

    fn savings(raw: &str, out: &str) -> f64 {
        100.0 - count_tokens(out) as f64 / count_tokens(raw) as f64 * 100.0
    }

    /// Property test (proposal §6): every Gradle test fixture, in both stream orders and
    /// in user and conservative mode, passes the invariant checker and saves ≥ 20%.
    #[test]
    fn test_lab_fixtures_pass_invariants_and_save_20_percent() {
        use crate::cmds::jvm::invariants::assert_invariants;
        for name in GRADLE_TEST_FIXTURES {
            let interleaved = lab_fixture(name);
            for raw in [runner_order(&interleaved), interleaved.clone()] {
                for pkgs in [lab(), Vec::new()] {
                    let out = filter_test(&raw, &pkgs);
                    let result = std::panic::catch_unwind(|| assert_invariants(&raw, &out));
                    assert!(result.is_ok(), "{name} (user_packages {pkgs:?})");
                    let pct = savings(&raw, &out);
                    assert!(pct >= 20.0, "{name}: expected ≥20% savings, got {pct:.1}%");
                }
            }
        }
    }

    // G10: the exception line survives whatever its package; the assertion message with it.
    #[test]
    fn test_lab_assertion_message_kept() {
        let raw = runner_order(&lab_fixture("gradlew_test_single_fail_testlogging_raw.txt"));
        let out = filter_test(&raw, &lab());
        assert!(out.contains(
            "    org.opentest4j.AssertionFailedError: discounted total should round half up ==> expected: <1050> but was: <950>\n        at app//org.junit.jupiter.api.AssertionFailureBuilder.build(AssertionFailureBuilder.java:151)\n        … 4 frames omitted (junit)\n        at app//com.example.lab.fail.single.PriceRoundingTest.discountRoundsHalfUp(PriceRoundingTest.java:20)\n"
        ), "{out}");
        assert!(!out.contains("PASSED"));
    }

    // G1 + G10 in the default format: every `Caused by:` survives, user exceptions included.
    #[test]
    fn test_lab_default_format_keeps_whole_cause_chain() {
        let raw = runner_order(&lab_fixture("gradlew_test_springboot_fail_raw.txt"));
        let out = filter_test(&raw, &lab());
        assert!(out.contains(
            "BrokenInitContextTest > contextLoads() FAILED
    java.lang.IllegalStateException at DefaultCacheAwareContextLoaderDelegate.java:180
        Caused by: org.springframework.beans.factory.BeanCreationException at ConstructorResolver.java:657
            Caused by: org.springframework.beans.BeanInstantiationException at SimpleInstantiationStrategy.java:200
                Caused by: java.lang.IllegalStateException at PaymentGatewayConfig.java:22
                    Caused by: com.example.lab.broken.LabConfigException at PaymentGatewayConfig.java:29
"
        ), "{out}");

        let raw = runner_order(&lab_fixture("gradlew_test_deep_cause_raw.txt"));
        let out = filter_test(&raw, &lab());
        assert!(out.contains(
            "    com.example.lab.order.OrderProcessingException at DeepCauseTest.java:17\n"
        ));
        assert!(out.contains(
            "Caused by: com.example.lab.order.LabDataException at DeepCauseTest.java:17"
        ));
    }

    // G1 in `exceptionFormat full`: Spring frames no longer end the block.
    #[test]
    fn test_lab_full_format_keeps_root_cause_under_spring_frames() {
        let raw = runner_order(&lab_fixture(
            "gradlew_test_springboot_fail_testlogging_raw.txt",
        ));
        let out = filter_test(&raw, &lab());
        let block = out
            .split("BrokenInitContextTest > contextLoads() FAILED\n")
            .nth(1)
            .expect("failure block");
        assert_eq!(block.matches("Caused by:").count(), 4, "{block}");
        assert!(block.contains(
            "                    com.example.lab.broken.LabConfigException: missing required property 'lab.payment.api-key'\n                        at app//com.example.lab.broken.PaymentGatewayConfig.loadApiKey(PaymentGatewayConfig.java:29)\n"
        ));
    }

    // `APPLICATION FAILED TO START` is not a test event; the report stays readable (G5).
    #[test]
    fn test_lab_application_failed_to_start_is_kept_not_an_event() {
        let raw = runner_order(&lab_fixture(
            "gradlew_test_startup_fail_testlogging_raw.txt",
        ));
        let out = filter_test(&raw, &lab());
        assert!(out.contains(
            "    APPLICATION FAILED TO START
    Description:
    Parameter 0 of constructor in com.example.lab.broken.ReportScheduler required a bean of type 'com.example.lab.broken.ReportSink' that could not be found.
    Action:
    Consider defining a bean of type 'com.example.lab.broken.ReportSink' in your configuration.
"
        ), "{out}");
        assert_eq!(
            out.lines().filter(|l| l.ends_with(" FAILED")).count(),
            1,
            "only the real test event: {out}"
        );
    }

    #[test]
    fn test_output_block_collapses_into_counted_markers() {
        let input = "\
FooTest STANDARD_OUT

    banner line
    2026-11-20T22:09:19.276+08:00  INFO 1 --- [main] c.e.Foo : Starting

FooTest > bar() STANDARD_OUT
    noise 1
    2026-11-20T22:09:19.802+08:00 ERROR 1 --- [main] c.e.Foo : boom
    noise 2
    noise 3

FooTest > bar() FAILED
    java.lang.AssertionError: nope
BUILD FAILED in 1s";
        assert_eq!(
            filter_test(input, &[]),
            "\
… 2 lines omitted (FooTest STANDARD_OUT)
FooTest > bar() STANDARD_OUT
    … 1 line omitted (output)
    ERROR c.e.Foo: boom
    … 2 lines omitted (output)
FooTest > bar() FAILED
    java.lang.AssertionError: nope
BUILD FAILED in 1s"
        );
    }

    // ── Golden tests (runner order: stdout, then stderr — G13) ───────────────
    //
    // Gradle writes the test summary, `FAILURE:`, `* What went wrong:` and `BUILD FAILED` to
    // stderr, so the filter receives them *after* `N actionable tasks`. They must all survive,
    // in that order. The full-output hint is not part of these: `runner` appends it.

    fn golden(name: &str) -> String {
        filter_test(&runner_order(&lab_fixture(name)), &lab())
    }

    const FAILED_TAIL: &str = "4 actionable tasks: 1 executed, 3 up-to-date
FAILURE: Build failed with an exception.
* What went wrong:
Execution failed for task ':test'.
> There were failing tests. See the report at: file:///D:/Project/Proposals/java-fixture-lab/build/reports/tests/test/index.html";

    fn failed_tail(summary: &str, secs: u32) -> String {
        FAILED_TAIL.replacen("\nFAILURE:", &format!("\n{summary}\nFAILURE:"), 1)
            + &format!("\nBUILD FAILED in {secs}s")
    }

    #[test]
    fn test_golden_pass() {
        assert_eq!(
            golden("gradlew_test_pass_raw.txt"),
            "BUILD SUCCESSFUL in 4s\n4 actionable tasks: 1 executed, 3 up-to-date"
        );
    }

    #[test]
    fn test_golden_pass_testlogging() {
        assert_eq!(
            golden("gradlew_test_pass_testlogging_raw.txt"),
            "\
… 13 lines omitted (GreetingControllerTest STANDARD_OUT)
… 5 lines omitted (GreetingControllerTest > greetsByName() STANDARD_ERROR)
… 10 lines omitted (LabApplicationTests STANDARD_OUT)
BUILD SUCCESSFUL in 3s
4 actionable tasks: 1 executed, 3 up-to-date"
        );
    }

    #[test]
    fn test_golden_single_fail() {
        assert_eq!(
            golden("gradlew_test_single_fail_raw.txt"),
            "\
PriceRoundingTest > discountRoundsHalfUp() FAILED
    org.opentest4j.AssertionFailedError at PriceRoundingTest.java:20
"
            .to_string()
                + &failed_tail("3 tests completed, 1 failed", 1)
        );
    }

    #[test]
    fn test_golden_startup_fail() {
        assert_eq!(
            golden("gradlew_test_startup_fail_raw.txt"),
            "\
MissingBeanStartupTest > contextLoads() FAILED
    java.lang.IllegalStateException at DefaultCacheAwareContextLoaderDelegate.java:180
        Caused by: org.springframework.beans.factory.UnsatisfiedDependencyException at ConstructorResolver.java:804
            Caused by: org.springframework.beans.factory.NoSuchBeanDefinitionException at DefaultListableBeanFactory.java:2322
"
            .to_string()
                + &failed_tail("1 test completed, 1 failed", 2)
        );
    }

    #[test]
    fn test_golden_multi_fail_testlogging() {
        assert_eq!(
            golden("gradlew_test_multi_fail_testlogging_raw.txt"),
            "\
InventoryTest > cannotReserveMoreThanAvailable() FAILED
    org.opentest4j.AssertionFailedError: reserving 5 of 1 available units must be rejected ==> expected: <false> but was: <true>
        at app//org.junit.jupiter.api.AssertionFailureBuilder.build(AssertionFailureBuilder.java:151)
        … 4 frames omitted (junit)
        at app//com.example.lab.fail.multi.InventoryTest.cannotReserveMoreThanAvailable(InventoryTest.java:23)
ShippingPlannerTest > korea() FAILED
    java.lang.IllegalStateException: no carrier configured for region KR
        at com.example.lab.shipping.ShippingPlanner.daysFor(ShippingPlanner.java:9)
        at com.example.lab.fail.multi.ShippingPlannerTest.korea(ShippingPlannerTest.java:19)
SkuParserTest > unknownAlias() FAILED
    java.lang.NullPointerException: Cannot invoke \"String.toUpperCase()\" because \"resolved\" is null
        at com.example.lab.parsing.SkuParser.normalize(SkuParser.java:15)
        at com.example.lab.fail.multi.SkuParserTest.unknownAlias(SkuParserTest.java:20)
"
            .to_string()
                + &failed_tail("6 tests completed, 3 failed", 1)
        );
    }

    #[test]
    fn test_golden_deep_cause_testlogging() {
        assert_eq!(
            golden("gradlew_test_deep_cause_testlogging_raw.txt"),
            "\
DeepCauseTest > emptyPayloadIsRejectedGracefully() FAILED
    com.example.lab.order.OrderProcessingException: order #42 could not be placed
        at app//com.example.lab.order.OrderService.placeOrder(OrderService.java:18)
        at app//com.example.lab.fail.cause.DeepCauseTest.emptyPayloadIsRejectedGracefully(DeepCauseTest.java:17)

        Caused by:
        java.lang.IllegalStateException: persisting order 42 failed
            at com.example.lab.order.OrderService.persist(OrderService.java:27)
            at com.example.lab.order.OrderService.placeOrder(OrderService.java:15)
            ... 1 more

            Caused by:
            java.io.UncheckedIOException: journal write failed
                at com.example.lab.order.OrderRepository.save(OrderRepository.java:19)
                at com.example.lab.order.OrderService.persist(OrderService.java:24)
                ... 2 more

                Caused by:
                java.io.IOException: append to order journal failed
                    at com.example.lab.order.OrderRepository.save(OrderRepository.java:19)
                    ... 3 more

                    Caused by:
                    com.example.lab.order.LabDataException: checksum mismatch for order 42: empty payload
                        at app//com.example.lab.order.OrderJournal.append(OrderJournal.java:7)
                        at app//com.example.lab.order.OrderRepository.save(OrderRepository.java:16)
                        ... 3 more
"
            .to_string()
                + &failed_tail("1 test completed, 1 failed", 1)
        );
    }

    /// G13: whatever order the streams arrive in, the same lines survive.
    #[test]
    fn test_stream_order_does_not_change_what_survives() {
        for name in GRADLE_TEST_FIXTURES {
            let interleaved = lab_fixture(name);
            let mut a: Vec<String> = filter_test(&interleaved, &lab())
                .lines()
                .map(str::to_string)
                .collect();
            let mut b: Vec<String> = filter_test(&runner_order(&interleaved), &lab())
                .lines()
                .map(str::to_string)
                .collect();
            a.sort();
            b.sort();
            assert_eq!(a, b, "{name}");
        }
    }

    /// Build mode as the runner drives it: one `feed_line` per line, then `flush`.
    fn filter_build(input: &str, pkgs: &[String]) -> String {
        let mut f = BuildLineFilter(GradleOutputFilter::new(fold_options(pkgs), true));
        let mut out: String = input.lines().filter_map(|l| f.feed_line(l)).collect();
        out.push_str(&f.flush());
        out
    }

    // G12: javac's source line, caret, `symbol:` and `location:` survive; Gradle's second copy
    // of the compiler output (under `* What went wrong:`) becomes one counted marker.
    #[test]
    fn test_lab_compile_error_keeps_javac_context() {
        let raw = lab_fixture("gradlew_compile_error_raw.txt");
        let out = filter_build(&raw, &lab());
        let expected = "
D:\\Project\\Proposals\\java-fixture-lab\\src\\main\\java\\com\\example\\lab\\order\\OrderSummary.java:9: error: cannot find symbol
\t\treturn lines.length;
\t\t            ^
  symbol:   variable length
  location: variable lines of type List<String>
D:\\Project\\Proposals\\java-fixture-lab\\src\\main\\java\\com\\example\\lab\\order\\OrderSummary.java:13: error: cannot find symbol
\t\tString label = formatLabel(orderId);
\t\t               ^
  symbol:   method formatLabel(long)
  location: class OrderSummary
D:\\Project\\Proposals\\java-fixture-lab\\src\\main\\java\\com\\example\\lab\\order\\OrderSummary.java:18: error: incompatible types: long cannot be converted to String
\t\tString sum = 0L;
\t\t             ^
D:\\Project\\Proposals\\java-fixture-lab\\src\\main\\java\\com\\example\\lab\\order\\OrderSummary.java:22: error: incompatible types: String cannot be converted to long
\t\treturn sum;
\t\t       ^
4 errors


FAILURE: Build failed with an exception.

* What went wrong:
Execution failed for task ':compileJava'.
> Compilation failed; see the compiler output below.
  … 17 lines omitted (repeats the compiler output above)


BUILD FAILED in 1s
1 actionable task: 1 executed
";
        assert_eq!(out, expected);
        assert_eq!(out.matches("symbol:").count(), 2);
        assert_eq!(out.matches("location:").count(), 2);
        crate::cmds::jvm::invariants::assert_invariants(&raw, &out);
        let pct = savings(&raw, &out);
        assert!(pct >= 20.0, "expected ≥20% savings, got {pct:.1}%");
    }

    #[test]
    fn test_lab_compile_error_under_test_task_keeps_context() {
        // `gradlew test` compiles first: the test filter must not drop javac output either
        let out = filter_test(&lab_fixture("gradlew_compile_error_raw.txt"), &lab());
        assert_eq!(out.matches("symbol:").count(), 2, "{out}");
        assert!(out.contains("\t\tString sum = 0L;\n\t\t             ^\n"));
        assert!(out.contains("> Compilation failed; see the compiler output below."));
    }

    #[test]
    fn test_build_mode_folds_failing_tests_too() {
        // `gradlew build` runs the tests: G1/G10 apply in build mode as well
        let raw = lab_fixture("gradlew_test_single_fail_testlogging_raw.txt");
        let out = filter_build(&raw, &lab());
        assert!(out.contains(
            "org.opentest4j.AssertionFailedError: discounted total should round half up"
        ));
        assert!(out.contains("        … 4 frames omitted (junit)\n"));
        crate::cmds::jvm::invariants::assert_invariants(&raw, &out);
    }

    #[test]
    fn test_compiler_warning_keeps_context() {
        let input = "\
> Task :compileJava
/src/Foo.java:5: warning: [deprecation] bar() in Baz has been deprecated
        baz.bar();
           ^
1 warning

BUILD SUCCESSFUL in 1s";
        assert_eq!(
            filter_build(input, &[]),
            "\
/src/Foo.java:5: warning: [deprecation] bar() in Baz has been deprecated
        baz.bar();
           ^
1 warning

BUILD SUCCESSFUL in 1s
"
        );
    }

    // ── Spring log in test output blocks (WP-4G, G4) ─────────────────────────

    #[test]
    fn test_output_block_spring_log_goes_through_spring_filter() {
        let input = "\
FooTest STANDARD_OUT
    2026-11-20T22:09:19.276+08:00  INFO 1 --- [lab] [main] c.e.Foo : Starting FooTest
    2026-11-20T22:09:19.300+08:00  WARN 1 --- [lab] [main] c.e.Foo : cache disabled
    my own debug print
    2026-11-20T22:09:19.310+08:00  INFO 1 --- [lab] [main] c.e.Foo : Started FooTest in 0.2 seconds
    2026-11-20T22:09:19.320+08:00  WARN 1 --- [lab] [main] c.e.Bar : slow
    2026-11-20T22:09:19.330+08:00  WARN 1 --- [lab] [main] c.e.Bar : slow

FooTest > bar() PASSED";
        assert_eq!(
            filter_test(input, &[]),
            "\
FooTest STANDARD_OUT
    … 1 line omitted (INFO)
    WARN c.e.Foo: cache disabled
    … 2 lines omitted (output)
    WARN c.e.Bar: slow (×2)"
        );
    }

    #[test]
    fn test_output_block_condition_report_collapses() {
        // 3G kept `PersistenceExceptionTranslationAutoConfiguration:` and the line after it
        // as whitelisted lines; the condition report is now one counted marker.
        let raw = runner_order(&lab_fixture(
            "gradlew_test_startup_fail_testlogging_raw.txt",
        ));
        let out = filter_test(&raw, &lab());
        assert!(!out.contains("PersistenceExceptionTranslation"), "{out}");
        assert!(out.contains("\n… 695 lines omitted (MissingBeanStartupTest STANDARD_ERROR)\n"));
        assert!(out.contains("\n    WARN o.s.w.c.s.GenericWebApplicationContext: Exception encountered during context initialization - cancelling refresh attempt: org.springframework.beans.factory.UnsatisfiedDependencyException: "));
        assert!(!out.contains(" INFO "), "{out}");
    }

    #[test]
    fn test_output_block_mockmvc_print_collapses() {
        let raw = runner_order(&lab_fixture(
            "gradlew_test_springboot_fail_testlogging_raw.txt",
        ));
        let out = filter_test(&raw, &lab());
        assert!(
            out.contains(
                "… 30 lines omitted (GreetingRegressionTest > greetingIsInformal() STANDARD_OUT)\nGreetingRegressionTest > greetingIsInformal() FAILED\n    java.lang.AssertionError: Response content expected:<Hi, Lab> but was:<Hello, Lab>\n"
            ),
            "{out}"
        );
    }

    #[test]
    fn test_output_block_mockmvc_keeps_resolved_exception() {
        let input = "\
FooTest > bar() STANDARD_OUT

    MockHttpServletRequest:
          HTTP Method = GET
          Request URI = /orders/7

    Resolved Exception:
                 Type = com.example.lab.order.OrderNotFoundException

    MockHttpServletResponse:
               Status = 404
        Error message = null
    after the dump

FooTest > bar() FAILED
    java.lang.AssertionError: Status expected:<200> but was:<404>";
        assert_eq!(
            filter_test(input, &[]),
            "\
FooTest > bar() STANDARD_OUT
    … 3 lines omitted (MockMvc print)
    Resolved Exception:
                 Type = com.example.lab.order.OrderNotFoundException
    … 4 lines omitted (MockMvc print, output)
FooTest > bar() FAILED
    java.lang.AssertionError: Status expected:<200> but was:<404>"
        );
    }

    // ── bootRun (WP-4G, G7) ──────────────────────────────────────────────────

    #[test]
    fn test_detect_boot_run() {
        for args in [
            "bootRun",
            "clean bootRun",
            ":app:bootRun",
            "bootTestRun",
            "bootRun --args=--spring.profiles.active=oneshot",
            "bootRun --args --spring.profiles.active=oneshot",
        ] {
            assert_eq!(detect_task(&argv(args)), GradlewTask::BootRun, "{args}");
        }
        assert_eq!(detect_task(&argv("bootJar")), GradlewTask::Other);
    }

    /// bootRun as the runner drives it: one `feed_line` per line, then `flush`.
    fn filter_boot_run(input: &str, pkgs: &[String]) -> String {
        let mut f = BootRunFilter::new(fold_options(pkgs));
        let mut out: String = input.lines().filter_map(|l| f.feed_line(l)).collect();
        out.push_str(&f.flush());
        out
    }

    const BOOT_RUN_FIXTURES: &[&str] =
        &["gradlew_bootrun_ok_raw.txt", "gradlew_bootrun_fail_raw.txt"];

    #[test]
    fn test_boot_run_fixtures_pass_invariants_and_save_20_percent() {
        use crate::cmds::jvm::invariants::assert_invariants;
        for name in BOOT_RUN_FIXTURES {
            let interleaved = lab_fixture(name);
            for raw in [runner_order(&interleaved), interleaved.clone()] {
                for pkgs in [lab(), Vec::new()] {
                    let out = filter_boot_run(&raw, &pkgs);
                    let result = std::panic::catch_unwind(|| assert_invariants(&raw, &out));
                    assert!(result.is_ok(), "{name} (user_packages {pkgs:?})");
                    let pct = savings(&raw, &out);
                    assert!(pct >= 20.0, "{name}: expected ≥20% savings, got {pct:.1}%");
                }
            }
        }
    }

    // The streamed run sees the lines as they arrive, i.e. as captured with `2>&1`.
    #[test]
    fn test_golden_boot_run_ok() {
        assert_eq!(
            filter_boot_run(&lab_fixture("gradlew_bootrun_ok_raw.txt"), &lab()),
            "\
… 14 lines omitted (banner, INFO)
INFO o.s.b.w.embedded.tomcat.TomcatWebServer: Tomcat started on port 52735 (http) with context path '/'
INFO com.example.lab.LabApplication: Started LabApplication in 0.862 seconds (process running for 1.022)
WARN com.example.lab.startup.OneShotRunner: lab: oneshot profile active, shutting down after startup
… 2 lines omitted (INFO)
BUILD SUCCESSFUL in 1s
4 actionable tasks: 1 executed, 3 up-to-date
"
        );
    }

    #[test]
    fn test_golden_boot_run_fail() {
        assert_eq!(
            filter_boot_run(&lab_fixture("gradlew_bootrun_fail_raw.txt"), &lab()),
            "\
… 14 lines omitted (banner, INFO)
WARN ConfigServletWebServerApplicationContext: Exception encountered during context initialization - cancelling refresh attempt: org.springframework.beans.factory.UnsatisfiedDependencyException: Error creating bean with name 'reportScheduler' defined in file [D:\\Project\\Proposals\\java-fixture-lab\\build\\classes\\java\\main\\com\\example\\lab\\broken\\ReportScheduler.class]: Unsatisfied dependency expressed through constructor parameter 0: No qualifying bean of type 'com.example.lab.broken.ReportSink' available: expected at least 1 bean which qualifies as autowire candidate. Dependency annotations: {}
… 3 lines omitted (INFO)
ERROR o.s.b.d.LoggingFailureAnalysisReporter:

***************************
APPLICATION FAILED TO START
***************************

Description:

Parameter 0 of constructor in com.example.lab.broken.ReportScheduler required a bean of type 'com.example.lab.broken.ReportSink' that could not be found.


Action:

Consider defining a bean of type 'com.example.lab.broken.ReportSink' in your configuration.


FAILURE: Build failed with an exception.

* What went wrong:
Execution failed for task ':bootRun'.
> Process 'command 'C:\\jdk\\eclipse21\\bin\\java.exe'' finished with non-zero exit value 1

BUILD FAILED in 1s
4 actionable tasks: 1 executed, 3 up-to-date
"
        );
    }

    #[test]
    fn test_boot_run_drops_gradle_chatter_keeps_app_output() {
        let input = "\
Starting a Gradle Daemon (subsequent builds will be faster)
> Task :compileJava UP-TO-DATE

> Task :bootRun
hello from main()
2026-11-20T22:09:37.674+08:00 ERROR 1 --- [main] c.e.App : boom
java.lang.IllegalStateException: boom
\tat com.example.App.main(App.java:5)

Deprecated Gradle features were used in this build, making it incompatible with Gradle 9.0.

BUILD SUCCESSFUL in 1s";
        assert_eq!(
            filter_boot_run(input, &[]),
            "\
hello from main()
ERROR c.e.App: boom
java.lang.IllegalStateException: boom
\tat com.example.App.main(App.java:5)

BUILD SUCCESSFUL in 1s
"
        );
    }

    #[test]
    fn test_failure_block_drops_trailing_blank_lines_only() {
        let input = "\
FooTest > bar() FAILED
    java.lang.IllegalStateException: top
        at org.junit.A.a(A.java:1)

        Caused by:
        java.lang.Error: root
            at com.example.Foo.f(Foo.java:2)


FooTest > baz() PASSED
1 test completed, 1 failed";
        assert_eq!(
            filter_test(input, &[]),
            "\
FooTest > bar() FAILED
    java.lang.IllegalStateException: top
        at org.junit.A.a(A.java:1)

        Caused by:
        java.lang.Error: root
            at com.example.Foo.f(Foo.java:2)
1 test completed, 1 failed"
        );
    }
}
