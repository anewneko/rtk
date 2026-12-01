//! `java -jar` filter (fork, WP-5J: G2, G5, G7).
//!
//! Upstream has no `java` command: `rtk java -jar …` fell back to `spring-boot.toml`, which
//! only fired for jars named `*spring*.jar` and dropped every `at …` frame (G2) and the
//! `APPLICATION FAILED TO START` report (G5). Here every `java [JVM options] -jar <file>.jar
//! [args]` runs through the shared [`SpringLogFilter`], streamed, because the application may
//! run until it is stopped.
//!
//! | Situation | Handling |
//! |---|---|
//! | no `-jar` before the first positional (`java -cp … Main`, `java Main.java`, `@argfiles`), `-m`/`--module`, a `--` | passthrough |
//! | `-version`, `--version`, `-help`, `--help`, `-h`, `-?`, `-X`, `--help-extra`, `-fullversion`, `--full-version`, `--list-modules`, `--describe-module`/`-d`, `--validate-modules` before the jar | passthrough |
//! | the application's own `--help`, `-help`, `-h`, `-?`, `--version`, `-version` | passthrough |
//! | Spring Boot debug mode asked for: `--debug`/`--trace` (with or without a value), `-Ddebug`/`-Dtrace` | passthrough (proposal §5 rule 5) |
//! | any other `-jar` run | streamed through [`JavaJarFilter`], hint with [`tee::always_recall_hint`] |
//!
//! [`JavaJarFilter`] shows every line exactly as printed until the first sign of Spring
//! Boot: a Spring Boot log line ([`is_spring_log_line`]) or a banner closed by
//! `:: Spring Boot ::`. From there on, everything goes through [`SpringLogFilter`]: the
//! banner, INFO/DEBUG/TRACE logs and the condition report become counted markers, WARN/ERROR
//! logs and `Started … in` are kept as `LEVEL logger: message`, stack traces are folded with
//! the user's frames kept, and every line it does not recognise — the
//! `APPLICATION FAILED TO START` report among them — passes through. A jar that never prints
//! a Spring Boot log is shown verbatim, so no hint is added (D6) and non-Spring tools are left
//! alone.
//!
//! Runs the child itself rather than through `runner::run_streamed`, whose streamed mode
//! closes the child's stdin: any jar may read it (`java -jar tool.jar < input.txt`), so stdin
//! is inherited here, as a plain `java` would have it. The hint and tracking follow the
//! runner's streamed branch.

use super::project_info::{UserPackages, detect_user_packages};
use super::spring_log::{SpringLogFilter, is_spring_log_line};
use super::stack_trace::FoldOptions;
use crate::core::arg_tokenizer::{Dialect, Flag, Grammar, TokenKind, ValueSpec, tokenize_grammar};
use crate::core::runner;
use crate::core::shell::{display_args, with_args};
use crate::core::stream::{self, FilterMode, StdinMode, StreamFilter};
use crate::core::tee;
use crate::core::tracking;
use crate::core::utils::resolved_command;
use anyhow::{Context, Result};
use regex::Regex;
use std::ffi::OsString;
use std::sync::LazyLock;

const TOOL: &str = "java";
const TEE_LABEL: &str = "java_jar";

/// Visible lines per stack-trace segment after folding (plan §5: 10, as Maven and Gradle).
const MAX_FRAMES_PER_SEGMENT: usize = 10;

// ── Argument grammar ────────────────────────────────────────────────────────

/// The `java` launcher: every option is one word after `-` or `--` (`-cp`, `-version`,
/// `--class-path`), values attach with `=` (`--module-path=…`) or follow as the next argument.
/// `-Dk=v`, `-Xmx1g`, `-XX:+Opt`, `-javaagent:…` read as undeclared boolean words. Past the
/// jar file every argument belongs to the application, so only the tokens up to it are read.
const JAVA_DIALECT: Dialect = Dialect::CommonsCli;

const JAR: Flag = Flag::atomic(&["jar"]).takes(ValueSpec::value());
const MODULE: Flag = Flag::atomic(&["m", "module"]).takes(ValueSpec::value());
const DESCRIBE_MODULE: Flag = Flag::atomic(&["d", "describe-module"]).takes(ValueSpec::value());

/// Options that take the next argument as their value, from `java --help` (JDK 21).
const JAVA_VALUE_FLAGS: &[Flag] = &[
    JAR,
    MODULE,
    Flag::atomic(&["cp", "classpath", "class-path"]).takes(ValueSpec::value()),
    Flag::atomic(&["p", "module-path"]).takes(ValueSpec::value()),
    Flag::atomic(&["upgrade-module-path"]).takes(ValueSpec::value()),
    Flag::atomic(&["add-modules"]).takes(ValueSpec::value()),
    Flag::atomic(&["enable-native-access"]).takes(ValueSpec::value()),
    Flag::atomic(&["add-reads"]).takes(ValueSpec::value()),
    Flag::atomic(&["add-exports"]).takes(ValueSpec::value()),
    Flag::atomic(&["add-opens"]).takes(ValueSpec::value()),
    Flag::atomic(&["limit-modules"]).takes(ValueSpec::value()),
    Flag::atomic(&["patch-module"]).takes(ValueSpec::value()),
    Flag::atomic(&["source"]).takes(ValueSpec::value()),
    DESCRIBE_MODULE,
];

/// Options that print the launcher's version or usage (or describe modules) and exit.
const JAVA_INFO_FLAGS: &[Flag] = &[
    Flag::atomic(&["version", "fullversion", "full-version"]),
    Flag::atomic(&["help", "h", "?", "X", "help-extra"]),
    Flag::atomic(&["list-modules", "validate-modules"]),
];

const JAVA_GRAMMAR: Grammar = Grammar::new(JAVA_DIALECT, &[JAVA_VALUE_FLAGS, JAVA_INFO_FLAGS]);

/// The application's own arguments that ask only for usage or a version.
const APP_INFO_ARGS: &[&str] = &["--help", "-help", "-h", "-?", "--version", "-version"];

/// Spring Boot's debug switches: the user asked for the DEBUG/TRACE output.
const APP_DEBUG_ARGS: &[&str] = &["--debug", "--trace"];
const JVM_DEBUG_PROPS: &[&str] = &["Ddebug", "Dtrace"];

#[derive(Debug, PartialEq, Eq)]
enum JavaRoute {
    /// `java [JVM options] -jar <file> [args]`: filtered.
    Jar,
    Passthrough,
}

fn route(args: &[String]) -> JavaRoute {
    if runner::requests_help_args(TOOL, args) {
        return JavaRoute::Passthrough;
    }
    let tokens = tokenize_grammar(args, &JAVA_GRAMMAR);
    for t in &tokens {
        match t.kind {
            // A main class, a source file or an `@argfile` before any `-jar`: not a jar run
            // (an argfile might hold `-jar`, but nothing here reads it).
            TokenKind::Positional if t.linked.is_none() => return JavaRoute::Passthrough,
            TokenKind::Positional => {}
            TokenKind::DashDash | TokenKind::Short => return JavaRoute::Passthrough,
            TokenKind::Long => {
                if t.is_one_of(JAVA_INFO_FLAGS) || t.is(&MODULE) || t.is(&DESCRIBE_MODULE) {
                    return JavaRoute::Passthrough;
                }
                if JVM_DEBUG_PROPS.contains(&t.text) {
                    return JavaRoute::Passthrough;
                }
                if t.is(&JAR) {
                    // `-jar` with no file: java reports the error itself.
                    let Some(jar) = t.linked.map(|i| tokens[i].source_index) else {
                        return JavaRoute::Passthrough;
                    };
                    return if app_args_opt_out(&args[jar + 1..]) {
                        JavaRoute::Passthrough
                    } else {
                        JavaRoute::Jar
                    };
                }
            }
        }
    }
    JavaRoute::Passthrough
}

/// The application's arguments ask for usage, a version or Spring Boot's debug output.
fn app_args_opt_out(app_args: &[String]) -> bool {
    app_args.iter().any(|a| {
        APP_INFO_ARGS.contains(&a.as_str())
            || APP_DEBUG_ARGS
                .iter()
                .any(|d| a == d || a.strip_prefix(d).is_some_and(|v| v.starts_with('=')))
    })
}

// ── Run ─────────────────────────────────────────────────────────────────────

pub fn run(args: &[String], verbose: u8) -> Result<i32> {
    match route(args) {
        JavaRoute::Passthrough => {
            let osargs: Vec<OsString> = args.iter().map(OsString::from).collect();
            runner::run_passthrough(TOOL, &osargs, verbose)
        }
        JavaRoute::Jar => {
            let result = run_jar(args);
            // #2375: die by the signal the child died of, as `runner::run` does.
            stream::die_by_relayed_signal();
            result
        }
    }
}

fn run_jar(args: &[String]) -> Result<i32> {
    let timer = tracking::TimedExecution::start();
    let cmd_label = with_args(TOOL, &display_args(args));
    let pkgs = user_packages();
    let mut cmd = resolved_command(TOOL);
    cmd.args(args);

    let filter = JavaJarFilter::new(fold_options(&pkgs));
    let result = stream::run_streaming(
        &mut cmd,
        StdinMode::Inherit,
        FilterMode::Streaming(Box::new(filter)),
    )
    .context("Failed to run java")?;

    // The lines are already out: the hint goes after them whenever something was left out.
    if !shows_raw(&result.filtered, &result.raw)
        && let Some(hint) = tee::always_recall_hint(&result.raw, TEE_LABEL, result.exit_code)
    {
        println!("{}", hint);
    }
    timer.track(
        &cmd_label,
        &format!("rtk {}", cmd_label),
        &result.raw,
        &result.filtered,
    );
    Ok(result.exit_code)
}

/// Whether `shown` is every line of `raw` and nothing else, in any order: the streamed
/// filter sees stdout and stderr interleaved, `raw` holds stdout then stderr. (Same rule as
/// the runner's private `shows_raw`.)
fn shows_raw(shown: &str, raw: &str) -> bool {
    let mut shown: Vec<&str> = shown.lines().collect();
    let mut raw: Vec<&str> = raw.lines().collect();
    if shown.len() != raw.len() {
        return false;
    }
    shown.sort_unstable();
    raw.sort_unstable();
    shown == raw
}

/// The project's own packages when `java -jar` runs from the project directory; else empty,
/// which makes the folder conservative (only known framework frames fold).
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

// ── Filter ──────────────────────────────────────────────────────────────────

/// First line of the Spring Boot banner (`  .   ____          _            __ _ _`), the same
/// shape `spring_log` looks for.
static BANNER_START: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\.\s+_{4}\s+_\s+__ _ _\s*$").unwrap());

/// Lines held while a banner-looking start waits for `:: Spring Boot ::` (the default banner is
/// 8 lines; `spring_log` gives up after 12 as well).
const BANNER_MAX_LINES: usize = 12;

/// Raw until Spring Boot shows itself, then [`SpringLogFilter`] (see the module docs).
struct JavaJarFilter<'a> {
    opts: FoldOptions<'a>,
    spring: Option<SpringLogFilter<'a>>,
    /// Blank lines before anything else was shown: Spring Boot prints one ahead of its banner.
    lead_blanks: Vec<String>,
    /// A banner-looking start, held until `:: Spring Boot ::` confirms or rules it out.
    banner: Vec<String>,
    /// A non-blank line has been shown.
    shown_any: bool,
}

impl<'a> JavaJarFilter<'a> {
    fn new(opts: FoldOptions<'a>) -> Self {
        Self {
            opts,
            spring: None,
            lead_blanks: Vec::new(),
            banner: Vec::new(),
            shown_any: false,
        }
    }

    fn feed(&mut self, line: &str, out: &mut String) {
        if let Some(spring) = self.spring.as_mut() {
            let lines = spring.feed_line(line);
            self.emit_filtered(lines, out);
            return;
        }
        if !self.banner.is_empty() {
            self.banner.push(line.to_string());
            if line.trim_start().starts_with(":: Spring Boot ::") || is_spring_log_line(line) {
                let held = std::mem::take(&mut self.banner);
                self.start_spring(held, out);
            } else if self.banner.len() >= BANNER_MAX_LINES {
                // Not a banner after all: its first line is ordinary output, the rest is
                // looked at again.
                let held = std::mem::take(&mut self.banner);
                let mut rest = held.into_iter();
                if let Some(first) = rest.next() {
                    self.emit_raw(&first, out);
                }
                for l in rest {
                    self.feed(&l, out);
                }
            }
            return;
        }
        if is_spring_log_line(line) {
            self.start_spring(vec![line.to_string()], out);
        } else if BANNER_START.is_match(line) {
            self.banner.push(line.to_string());
        } else if line.trim().is_empty() && !self.shown_any {
            self.lead_blanks.push(line.to_string());
        } else {
            self.emit_raw(line, out);
        }
    }

    /// Spring Boot is running: the blank lines ahead of it go, `lines` start the filter.
    fn start_spring(&mut self, lines: Vec<String>, out: &mut String) {
        self.lead_blanks.clear();
        let mut spring = SpringLogFilter::new(self.opts);
        let mut filtered = Vec::new();
        for l in &lines {
            filtered.extend(spring.feed_line(l));
        }
        self.spring = Some(spring);
        self.emit_filtered(filtered, out);
    }

    fn emit_raw(&mut self, line: &str, out: &mut String) {
        for blank in self.lead_blanks.drain(..) {
            out.push_str(&blank);
            out.push('\n');
        }
        out.push_str(line);
        out.push('\n');
        if !line.trim().is_empty() {
            self.shown_any = true;
        }
    }

    /// The Spring filter's lines, less the blank ones before anything was shown.
    fn emit_filtered(&mut self, lines: Vec<String>, out: &mut String) {
        for l in lines {
            if l.trim().is_empty() {
                if !self.shown_any {
                    continue;
                }
            } else {
                self.shown_any = true;
            }
            out.push_str(&l);
            out.push('\n');
        }
    }
}

impl StreamFilter for JavaJarFilter<'_> {
    fn feed_line(&mut self, line: &str) -> Option<String> {
        let mut out = String::new();
        self.feed(line, &mut out);
        (!out.is_empty()).then_some(out)
    }

    fn flush(&mut self) -> String {
        let mut out = String::new();
        if let Some(spring) = self.spring.as_mut() {
            let lines = spring.finish();
            self.emit_filtered(lines, &mut out);
            return out;
        }
        // Never Spring Boot: whatever is still held is ordinary output.
        let held = std::mem::take(&mut self.banner);
        for l in &held {
            self.emit_raw(l, &mut out);
        }
        for blank in self.lead_blanks.drain(..) {
            out.push_str(&blank);
            out.push('\n');
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmds::jvm::invariants::assert_invariants;
    use crate::core::arg_tokenizer::assert_takes_value_table;

    const OK: &str = include_str!("../../../tests/fixtures/jvm_lab/java_jar_ok_raw.txt");
    const FAIL: &str = include_str!("../../../tests/fixtures/jvm_lab/java_jar_fail_raw.txt");
    const INIT_FAIL: &str =
        include_str!("../../../tests/fixtures/jvm_lab/java_jar_init_fail_raw.txt");

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    fn lab() -> Vec<String> {
        vec!["com.example.lab".to_string()]
    }

    /// What the streamed run prints: the stream hands over lines without `\n` or a final `\r`.
    fn filter(raw: &str, pkgs: &[String]) -> String {
        let mut f = JavaJarFilter::new(fold_options(pkgs));
        let mut out = String::new();
        for line in raw.lines() {
            if let Some(o) = f.feed_line(line) {
                out.push_str(&o);
            }
        }
        out.push_str(&f.flush());
        out
    }

    /// The raw output as the runner stores it (`\r` stripped).
    fn as_streamed(raw: &str) -> String {
        raw.lines().map(|l| format!("{l}\n")).collect()
    }

    fn count_tokens(s: &str) -> usize {
        s.split_whitespace().count()
    }

    fn savings(raw: &str, filtered: &str) -> f64 {
        100.0 - count_tokens(filtered) as f64 / count_tokens(raw) as f64 * 100.0
    }

    // ── grammar and routing ──

    #[test]
    fn java_grammar_matches_its_table() {
        assert_takes_value_table(
            &JAVA_GRAMMAR,
            &[
                (
                    TokenKind::Long,
                    &[
                        "jar",
                        "m",
                        "module",
                        "cp",
                        "classpath",
                        "class-path",
                        "p",
                        "module-path",
                        "upgrade-module-path",
                        "add-modules",
                        "enable-native-access",
                        "add-reads",
                        "add-exports",
                        "add-opens",
                        "limit-modules",
                        "patch-module",
                        "source",
                        "d",
                        "describe-module",
                    ],
                    Some(ValueSpec::value()),
                ),
                (
                    TokenKind::Long,
                    &[
                        "version",
                        "fullversion",
                        "full-version",
                        "help",
                        "h",
                        "?",
                        "X",
                        "help-extra",
                        "list-modules",
                        "validate-modules",
                    ],
                    None,
                ),
            ],
        );
    }

    #[test]
    fn jar_runs_are_filtered() {
        for cmd in [
            "-jar target/lab-0.0.1-SNAPSHOT.jar",
            r"-jar target\lab-0.0.1-SNAPSHOT.jar --spring.profiles.active=broken",
            "-Xmx512m -Dspring.profiles.active=dev -XX:+UseG1GC -jar app.jar",
            "-javaagent:agent.jar -jar app.jar --server.port=0",
            "-cp extra.jar -jar app.jar",
            "--add-opens java.base/java.lang=ALL-UNNAMED -jar app.jar",
            "--module-path=mods -jar app.jar",
            // past the jar, the application's arguments are its own
            "-jar app.jar -cp x Main --module y",
            "-showversion -jar app.jar",
        ] {
            assert_eq!(route(&args(cmd)), JavaRoute::Jar, "{cmd}");
        }
    }

    #[test]
    fn other_java_forms_pass_through() {
        for cmd in [
            "",
            "-cp app.jar com.example.Main",
            "-cp app.jar com.example.Main -jar other.jar",
            "Main.java",
            "--source 21 Script.java",
            "@options.txt -jar app.jar",
            "-m com.example/com.example.Main",
            "--module=com.example/com.example.Main -jar app.jar",
            "-jar",
            "-- -jar app.jar",
        ] {
            assert_eq!(route(&args(cmd)), JavaRoute::Passthrough, "{cmd:?}");
        }
    }

    #[test]
    fn version_and_help_requests_pass_through() {
        for cmd in [
            "-version",
            "--version",
            "-fullversion",
            "-help",
            "--help",
            "-h",
            "-?",
            "-X",
            "--help-extra",
            "--list-modules",
            "--describe-module java.base",
            "-version -jar app.jar",
            "-Xmx1g --version -jar app.jar",
            "-jar app.jar --help",
            "-jar app.jar -h",
            "-jar app.jar --version",
            "-jar app.jar -version",
        ] {
            assert_eq!(route(&args(cmd)), JavaRoute::Passthrough, "{cmd}");
        }
    }

    #[test]
    fn spring_boot_debug_mode_passes_through() {
        for cmd in [
            "-jar app.jar --debug",
            "-jar app.jar --trace",
            "-jar app.jar --debug=true",
            "-Ddebug -jar app.jar",
            "-Dtrace=true -jar app.jar",
        ] {
            assert_eq!(route(&args(cmd)), JavaRoute::Passthrough, "{cmd}");
        }
        // Only the switch itself: a property that merely starts with the word is not it.
        assert_eq!(
            route(&args("-jar app.jar --debugger.port=5005")),
            JavaRoute::Jar
        );
        assert_eq!(
            route(&args("-Ddebug.port=5005 -jar app.jar")),
            JavaRoute::Jar
        );
    }

    // ── filter: lab fixtures (`java -jar target\lab-0.0.1-SNAPSHOT.jar`) ──

    fn lines(want: &[&str]) -> String {
        want.iter().map(|l| format!("{l}\n")).collect()
    }

    #[test]
    fn lab_oneshot_golden() {
        let want = lines(&[
            "… 14 lines omitted (banner, INFO)",
            "INFO o.s.b.w.embedded.tomcat.TomcatWebServer: Tomcat started on port 62410 (http) with context path '/'",
            "INFO com.example.lab.LabApplication: Started LabApplication in 1.5 seconds (process running for 1.83)",
            "WARN com.example.lab.startup.OneShotRunner: lab: oneshot profile active, shutting down after startup",
            "… 2 lines omitted (INFO)",
        ]);
        assert_eq!(filter(OK, &lab()), want);
    }

    /// G5: the failure analysis report comes through whole, blank lines included.
    #[test]
    fn lab_missing_bean_golden() {
        let want = lines(&[
            "… 14 lines omitted (banner, INFO)",
            "WARN ConfigServletWebServerApplicationContext: Exception encountered during context initialization - cancelling refresh attempt: org.springframework.beans.factory.UnsatisfiedDependencyException: Error creating bean with name 'reportScheduler' defined in URL [jar:nested:/D:/Project/Proposals/java-fixture-lab/target/lab-0.0.1-SNAPSHOT.jar/!BOOT-INF/classes/!/com/example/lab/broken/ReportScheduler.class]: Unsatisfied dependency expressed through constructor parameter 0: No qualifying bean of type 'com.example.lab.broken.ReportSink' available: expected at least 1 bean which qualifies as autowire candidate. Dependency annotations: {}",
            "… 3 lines omitted (INFO)",
            "ERROR o.s.b.d.LoggingFailureAnalysisReporter:",
            "",
            "***************************",
            "APPLICATION FAILED TO START",
            "***************************",
            "",
            "Description:",
            "",
            "Parameter 0 of constructor in com.example.lab.broken.ReportScheduler required a bean of type 'com.example.lab.broken.ReportSink' that could not be found.",
            "",
            "",
            "Action:",
            "",
            "Consider defining a bean of type 'com.example.lab.broken.ReportSink' in your configuration.",
            "",
        ]);
        let got = filter(FAIL, &lab());
        assert_eq!(got, want);
        let streamed = as_streamed(FAIL);
        let report = &streamed[streamed
            .find("***************************")
            .expect("report in fixture")..];
        assert!(got.ends_with(report), "the report must be kept verbatim");
    }

    /// G2: the stack is folded, not dropped; the user's frames and the whole cause chain stay.
    #[test]
    fn lab_context_failure_golden() {
        let want = lines(&[
            "… 14 lines omitted (banner, INFO)",
            "WARN ConfigServletWebServerApplicationContext: Exception encountered during context initialization - cancelling refresh attempt: org.springframework.beans.factory.BeanCreationException: Error creating bean with name 'paymentGateway' defined in class path resource [com/example/lab/broken/PaymentGatewayConfig.class]: Failed to instantiate [com.example.lab.broken.PaymentGatewayConfig$PaymentGateway]: Factory method 'paymentGateway' threw exception with message: payment gateway initialisation failed",
            "… 3 lines omitted (INFO)",
            "ERROR o.s.boot.SpringApplication: Application run failed",
            "",
            "org.springframework.beans.factory.BeanCreationException: Error creating bean with name 'paymentGateway' defined in class path resource [com/example/lab/broken/PaymentGatewayConfig.class]: Failed to instantiate [com.example.lab.broken.PaymentGatewayConfig$PaymentGateway]: Factory method 'paymentGateway' threw exception with message: payment gateway initialisation failed",
            "\tat org.springframework.beans.factory.support.ConstructorResolver.instantiate(ConstructorResolver.java:657) ~[spring-beans-6.2.19.jar!/:6.2.19]",
            "\t… 20 frames omitted (spring)",
            "\tat com.example.lab.LabApplication.main(LabApplication.java:10) ~[!/:0.0.1-SNAPSHOT]",
            "\t… 5 frames omitted (spring, jdk)",
            "Caused by: org.springframework.beans.BeanInstantiationException: Failed to instantiate [com.example.lab.broken.PaymentGatewayConfig$PaymentGateway]: Factory method 'paymentGateway' threw exception with message: payment gateway initialisation failed",
            "\tat org.springframework.beans.factory.support.SimpleInstantiationStrategy.lambda$instantiate$0(SimpleInstantiationStrategy.java:200) ~[spring-beans-6.2.19.jar!/:6.2.19]",
            "\t… 3 frames omitted (spring)",
            "\t... 26 common frames omitted",
            "Caused by: java.lang.IllegalStateException: payment gateway initialisation failed",
            "\tat com.example.lab.broken.PaymentGatewayConfig.paymentGateway(PaymentGatewayConfig.java:22) ~[!/:0.0.1-SNAPSHOT]",
            "\tat com.example.lab.broken.PaymentGatewayConfig$$SpringCGLIB$$0.CGLIB$paymentGateway$0(<generated>) ~[!/:0.0.1-SNAPSHOT]",
            "\tat com.example.lab.broken.PaymentGatewayConfig$$SpringCGLIB$$FastClass$$1.invoke(<generated>) ~[!/:0.0.1-SNAPSHOT]",
            "\t… 2 frames omitted (spring, cglib)",
            "\tat com.example.lab.broken.PaymentGatewayConfig$$SpringCGLIB$$0.paymentGateway(<generated>) ~[!/:0.0.1-SNAPSHOT]",
            "\t… 3 frames omitted (spring, jdk)",
            "\t... 29 common frames omitted",
            "Caused by: com.example.lab.broken.LabConfigException: missing required property 'lab.payment.api-key'",
            "\tat com.example.lab.broken.PaymentGatewayConfig.loadApiKey(PaymentGatewayConfig.java:29) ~[!/:0.0.1-SNAPSHOT]",
            "\tat com.example.lab.broken.PaymentGatewayConfig.paymentGateway(PaymentGatewayConfig.java:19) ~[!/:0.0.1-SNAPSHOT]",
            "\t... 37 common frames omitted",
            "",
        ]);
        let got = filter(INIT_FAIL, &lab());
        assert_eq!(got, want);
        // The user frame G2 lost (WP-1B) is back.
        assert!(got.contains(
            "at com.example.lab.broken.PaymentGatewayConfig.paymentGateway(PaymentGatewayConfig.java:22)"
        ));
    }

    #[test]
    fn lab_fixtures_keep_the_invariants() {
        for (name, raw) in [("ok", OK), ("fail", FAIL), ("init_fail", INIT_FAIL)] {
            for pkgs in [lab(), Vec::new()] {
                let got = filter(raw, &pkgs);
                assert_invariants(raw, &got);
                assert!(
                    !shows_raw(&got, &as_streamed(raw)),
                    "{name}: something was left out, so the run gets a hint"
                );
            }
        }
    }

    /// The conservative folder (no `user_packages`) gives the same result here: the lab's
    /// frames are not under a known framework prefix either way.
    #[test]
    fn lab_fixtures_fold_the_same_without_user_packages() {
        for raw in [OK, FAIL, INIT_FAIL] {
            assert_eq!(filter(raw, &[]), filter(raw, &lab()));
        }
    }

    #[test]
    fn lab_fixtures_save_at_least_20_percent() {
        for (name, raw) in [("ok", OK), ("fail", FAIL), ("init_fail", INIT_FAIL)] {
            let got = filter(raw, &lab());
            let pct = savings(raw, &got);
            assert!(pct >= 20.0, "{name}: {pct:.1}%");
        }
    }

    // ── filter: anything that is not Spring Boot ──

    #[test]
    fn output_without_spring_boot_logs_is_shown_verbatim() {
        for raw in [
            "",
            "hello\n",
            "\n\nUsage: tool [options] <file>\n  -o <out>   output file\n\n",
            // a plain Java failure: not folded, not deduplicated
            "Exception in thread \"main\" java.lang.IllegalStateException: boom\n\
             \tat org.springframework.util.Assert.state(Assert.java:79)\n\
             \tat org.springframework.util.Assert.state(Assert.java:79)\n\
             \tat org.springframework.util.Assert.state(Assert.java:80)\n\
             \tat com.example.tool.Main.main(Main.java:5)\n",
            // a log of some other format
            "12:00:01.000 [main] INFO  c.e.Tool - starting\n12:00:01.000 [main] INFO  c.e.Tool - starting\n",
            // a banner-looking line that never becomes Spring Boot's banner
            "  .   ____          _            __ _ _\nnot a banner\n",
            "  .   ____          _            __ _ _\n",
        ] {
            let got = filter(raw, &lab());
            assert_eq!(got, raw, "{raw:?}");
            assert!(shows_raw(&got, raw));
        }
    }

    #[test]
    fn a_banner_start_without_spring_boot_is_given_back_line_by_line() {
        let mut raw = String::from("  .   ____          _            __ _ _\n");
        for i in 0..15 {
            raw.push_str(&format!("line {i}\n"));
        }
        assert_eq!(filter(&raw, &lab()), raw);
    }

    #[test]
    fn output_before_spring_boot_starts_is_kept_verbatim() {
        let raw = "Picked up JAVA_TOOL_OPTIONS: -Dfile.encoding=UTF-8\n\
                   \n\
                   2026-12-01T13:46:33.093+08:00  INFO 1 --- [lab] [main] c.e.App : Starting App\n\
                   2026-12-01T13:46:34.266+08:00  INFO 1 --- [lab] [main] c.e.App : Started App in 1.5 seconds (process running for 1.83)\n";
        assert_eq!(
            filter(raw, &lab()),
            "Picked up JAVA_TOOL_OPTIONS: -Dfile.encoding=UTF-8\n\
             \n\
             … 1 line omitted (INFO)\n\
             INFO c.e.App: Started App in 1.5 seconds (process running for 1.83)\n"
        );
    }

    /// The streamed form and the runner's stored `raw` differ only by `\r`: a CRLF run that is
    /// shown verbatim still counts as shown in full, so it gets no hint.
    #[test]
    fn crlf_output_without_spring_boot_needs_no_hint() {
        let raw = "line one\r\nline two\r\n";
        let got = filter(raw, &lab());
        assert_eq!(got, "line one\nline two\n");
        assert!(shows_raw(&got, &as_streamed(raw)));
    }
}
