# JVM ecosystem filters

Filters for JVM-based build tools.

| Module           | Tool(s)                              | Modes                                                                                  |
|------------------|--------------------------------------|----------------------------------------------------------------------------------------|
| `gradlew_cmd.rs` | `./gradlew`, `gradlew.bat`, `gradle` | Build / Test / ConnectedTest / Lint / Dependencies / BootRun — streaming line filter + passthrough |
| `mvn_cmd.rs`     | `mvn`, `./mvnw`, `mvnw.cmd`, `mvnd`  | Test / Compile / Package / SpringRun / DependencyTree / Passthrough — buffered single-pass filter per phase, streaming for SpringRun |
| `gradle_report.rs` (fork) | called by `gradlew_cmd.rs` | Test mode only — fills in failure messages from the JUnit XML reports |

## Maven (`mvn_cmd.rs`)

Routing (`route`: verbose bypass, then `is_spring_run`, then `is_dependency_tree`, then `detect_phase`):

| Phase       | Goals                                                  | Filter                  |
|-------------|--------------------------------------------------------|-------------------------|
| `Test`      | `test`, `integration-test` (Failsafe = Surefire shape) | `filter_surefire`       |
| `Compile`   | `compile`, `test-compile`                              | `filter_compile`        |
| `Package`   | `package`, `install`, `verify`, `deploy`               | `filter_package`        |
| `SpringRun` (fork) | last goal `spring-boot:run` / `spring-boot:test-run`, also the full `org.springframework.boot:spring-boot-maven-plugin[:version]:` coordinate; `-q` included | `SpringRunFilter` (streamed) |
| `DependencyTree` (fork) | last goal `dependency:tree` in any plugin spelling (`dependency:<version>:tree`, full `org.apache.maven.plugins:maven-dependency-plugin[:version]:tree` coordinate) | `filter_dependency_tree` (`mvn_deptree.rs`) |
| `Passthrough` | `clean`, `site`, other `dependency:*` goals, other `spring-boot:*` goals, `--version`, `--help`, empty, any unrecognised goal | none |

Key behaviours:

- **ANSI strip first** in every filter — real Maven output contains colour escapes.
- **English-footer guard** — if neither `BUILD SUCCESS` nor `BUILD FAILURE` appears as a trimmed line suffix, return the ANSI-stripped raw input unchanged. Protects non-English locales.
- **Verbose bypass** — `-X`, `--debug`, `-e`, `--errors` skip filtering (`run_passthrough`). User asked for detail; respect it.
- **Surefire block collapse** — Surefire emits `[INFO] Running <FQN>` … `[INFO] Tests run: N, Failures: F, Errors: E, …, Time elapsed: T s - in <FQN>`. The filter buffers each block and emits it only when `F > 0` or `E > 0`. Passing blocks (the bulk of healthy-project output) are dropped silently. Failing blocks and the truncation flush go through `compact_block_into` (fork): `filter_spring_log` per `mvnd` prefix run (banner, INFO, condition report → markers; WARN/ERROR rewritten; `APPLICATION FAILED TO START` kept whole; stacks folded), then a MockMvc `print()` dump collapses to `… N lines omitted (MockMvc print)` except a non-`null` resolved exception (header and `Type`) — the same rule as Gradle, in a separate copy (`collapse_mockmvc_print`; keep both in sync). Unlike Gradle, the test's own output inside a failing block stays verbatim. The failure trail after a block and the `-q` trail fold their stack traces through `StackTraceFolder` (see "Shared Java components"), with user packages from `detect_user_packages` and `max_frames_per_segment = 10`; `-q` does not use the Spring filter. The trail folder is per lane and streams; it is flushed when the trail ends (blank line, next `Running`, end of input).
- **Multi-failure classes (trail re-arm)** — when a single class has several failing tests, Surefire 3.x emits one blank-separated detail block per failing test under a single close line. When a failure trail ends at a blank line, the state machine arms a re-entry: the next per-test subline (`[ERROR] FQN.method -- Time elapsed: … <<< FAILURE!` or `<<< ERROR!`) re-enters the trail with the same keep/drop decision, so every failure message survives (and a capped class drops *all* its blocks). Any other non-blank line disarms the re-entry.
- **`<<< ERROR!` markers** — per-test sublines use `<<< ERROR!` for thrown (non-assertion) exceptions; the close-line regex also tolerates an `ERROR!` marker defensively (Surefire 3.5.5 emits `FAILURE!` even for errors-only classes — failure detection keys off the `Failures`/`Errors` counts, not the marker).
- **Help-boilerplate stripping (all modes)** — the post-failure block Maven emits after `[ERROR] Failed to execute goal` (`See …`, `-> [Help 1]`, `Re-run Maven`, `To see the full stack trace`, `For more information`, help URLs, bare `[ERROR]` dividers) is dropped in quiet *and* non-quiet filters alike (shared `BOILER_PREFIXES`). Deliberately kept as signal: `Failed to execute goal` itself and the multi-module resume hint (`[ERROR] After correcting the problems…` + `[ERROR]   mvn <args> -rf :module` — tells the user/agent how to resume the build). Real durations (`Time elapsed: … s`, `Total time: …`) ship untouched — the numbers are diagnostic signal.
- **Wrapper detection** — `./mvnw` (POSIX) and `mvnw.cmd` (Windows) detected via string-literal `Command::new` (semgrep-safe); falls back to `resolved_command("mvn")`.
- **Maven Daemon (`rtk mvnd`)** — `mvnd` is a separate entry point (`run_daemon`), not a `mvn` alias: it shares phase detection and every filter, but always executes `mvnd` and is never substituted by a `./mvnw` wrapper found in the working directory. The daemon's rolling console UI only engages on a TTY, so what rtk captures is ordinary Maven log output and the existing filters apply unchanged. Two daemon-specific quirks are handled explicitly:
  - **`[INFO]`-prefixed blanks** — the daemon logger prefixes even empty lines with `[INFO] `, so the Surefire failure trail's blank-line terminator uses `is_blank_separator` (a bare `[INFO]` counts as blank). Without it the trail never closes and everything after the last failing class passes through verbatim.
  - **Parallel-reactor lanes** — `mvnd` builds multi-module reactors in parallel by default and prefixes per-module lines with `[module] `, interleaved line-by-line. `split_lane` classifies on the prefix-stripped view while emitting the original (module identity survives), and each module gets its own `SurefireLane` (block machine + compile-continuation flag + summary-open flag) so a passing close from one module can't be attributed to another's open block. Three consequences of the interleaving are handled explicitly: unprefixed raw lines (stack traces, javac `symbol:` / `location:` continuations) go to the lane in an active **failure trail** before any lane merely holding an open block (`raw_owner`) — otherwise a module opening a block between a failing close and its exception swallows the diagnostics and drops them when it closes green — and when ownership is genuinely ambiguous (several plain blocks open, no trail) the line is preserved verbatim rather than routed to a guess. The `[ERROR] Failures:` budget stays reactor-wide (`FailuresSummaryCap`, reset only when a header opens the first summary), so interleaved per-module summaries share one cap instead of each getting `MAX_MVN_FAILING_CLASSES`.

  One known limit remains, not a regression — it already applies to `mvn -T`: daemon status chatter (`Connecting to the daemon`, …) carries no `[INFO]`/`[ERROR]` prefix, so the keep-list filters (`filter_surefire`, `filter_compile`, `filter_package`) drop it — but `filter_quiet` has no keep-list, only a deliberate "keep anything else" safety net, so `rtk mvnd -q` passes that chatter through where `rtk mvn -q` emits nothing.
- **Module prefixes and folding (fork)** — `PrefixedFolder` strips the `mvnd` `[module] ` tag (daemon only, via `strip_module_tag`) before feeding the folder and re-adds it to every emitted line, markers included; a prefix change flushes the folder. Plain `mvn` never strips: `[x] \tat …` is not a frame there.
- **Stderr tail (fork, G13)** — the runner appends stderr after stdout, so it lands after the `BUILD` footer. `StderrTail` (in the test / compile / package filters) treats lines after the footer that the keep-list drops and that are not Maven `[LEVEL]` lines as stderr: those lines go through `SpringLogFilter` first (so the condition report becomes one marker), then whitelist lines, exception headers, frames (folded) and kept `WARN` logs stay in place, and other runs — `SpringLogFilter`'s markers merged in — become `… N lines omitted (kinds)`, with `stderr` as the kind for lines the tail itself drops. `-q` already keeps everything else, so it needs no tail. `src/core/stream.rs` is untouched.
- **`spring-boot:run` / `spring-boot:test-run` (fork, G7)** — streamed through `SpringRunFilter` (the application may run until stopped). Maven's own `[LEVEL]` lines keep what the test filter keeps outside blocks (module banner, `Building`, `[ERROR]` minus help boilerplate, `BUILD` footer and time) plus deduplicated `[WARNING]`s, and the rest is dropped unmarked; every other line goes to `SpringLogFilter`, which is flushed before each kept Maven line. `mvnd` prefixes are stripped and re-added as in `PrefixedFolder`. Tee label `mvn_spring_run`. The hook rewrites every wrapper spelling (`mvn`, `./mvnw`, `mvnw.cmd`, `.\mvnw.cmd`, `mvnd`) with leading options (`-q`, `-pl x`, `-D…`) and the full plugin coordinate (`src/discover/rules.rs`).
- **`dependency:tree` (fork, G6, `mvn_deptree.rs`)** — the root line and depth-1 dependencies stay; each deeper run becomes `{tree prefix}… N lines omitted (transitive)` in place (a single deeper line stays verbatim). `omitted for conflict` (`-Dverbose`) and whitelist lines stay with their whole ancestor chain; `-Dincludes=…` keeps every tree line; a `-DoutputType` graph (dot, graphml, tgf) stays verbatim. Maven's own lines keep the `BUILD` footer, time, reactor summary, `[ERROR]` minus help boilerplate and deduplicated `[WARNING]`s; after the footer the shared `StderrTail` applies. `mvnd` modules are tracked separately and keep their prefix. Tee label `mvn_dependency_tree`, `.always_recall()`. The hook rewrites it in the same spellings as `spring-boot:run`. Full rule table in the file's `//!` header.
- **Reactor Summary preservation** — for multi-module builds, the trailing `Reactor Summary for <root>` block with per-module SUCCESS/FAILURE rows is kept (toggled by a `[INFO] Reactor Summary for ` header and cleared on `BUILD SUCCESS` / `BUILD FAILURE`).
- **Failure cap** — both the count of emitted failing test classes and the size of the `[ERROR] Failures:` summary block are bounded by `MAX_MVN_FAILING_CLASSES = CAP_WARNINGS` (the shared test-failure cap class from `src/core/truncate.rs`, same binding as pytest/rspec/rake/runner). Excess emissions are replaced by a single `… +N more failing test classes` / `… +N more failures` tail (canonical `join_with_overflow` shape) to keep large failure sets compact; the raw output stays recoverable via the tee `[full output: …]` hint. Per the core cap policy, a cap of `0` means summary-only: no blocks emitted, the tail still counts every dropped class.

Token-savings tests run inline as part of `cargo test --all`. The `mvn` fixtures (gzipped, ~1100 lines each; `flate2`, already in `Cargo.toml`, decompresses the ~3 KB gzipped fixtures in milliseconds) verify ≥90% savings for `mvn test` and ≥85% for `mvn install`. The `mvnd` fixtures are smaller synthetic captures and are held to the repo-wide ≥60% savings floor instead (`mvnd_reactor_pass_savings`, `mvnd_test_fail_savings`, `mvnd_parallel_reactor_fail_savings`, `mvnd_compile_error_savings`; actuals run 64.9–76.5%).

### Integrity-check whitelist

`Commands::Aws`, `Commands::Psql`, `Commands::Wc`, `Commands::Mypy`, `Commands::Gradlew`, `Commands::Mvn`, and `Commands::Mvnd` are included in `is_operational_command` in `src/lib.rs` because hook rewrites invoke them as RTK subcommands. The whitelist is intentionally opt-in: a newly added rewritten command must be listed or it will not receive the runtime SHA-256 hook-integrity check.

## Gradle (`gradlew_cmd.rs`)

See module docs and the gradle PR (`feat/gradlew-android-support`) for rationale. Streaming filter chosen because Gradle output is task-line-based, not block-based — unlike Maven Surefire.

Fork changes:

- **Argument parsing** — `detect_task` and `is_verbose` classify arguments with `tokenize_grammar` (`GRADLE_DIALECT` = `Posix` + `EndsGlobalOptions`, value-taking options in the `GRADLE_GRAMMAR` constant built from `GRADLE_GLOBAL_FLAGS` / `GRADLE_TASK_FLAGS`, checked by `assert_takes_value_table`), so the values of `--tests`, `-x`, `-P`, `-D`, … are never mistaken for tasks (`build -x test` stays in build mode), and the short verbose flags `-s` / `-S` / `-i` / `-d` bypass filtering like their long forms. A value-taking task option missing from the table makes its value look like a task; the worst case is the `Other` passthrough.
- **One filter for build and test** — `GradleOutputFilter` serves both modes (`build` runs tests, `test` compiles first). The indented block after a test event goes to `StackTraceFolder` (user packages from `detect_user_packages`, `max_frames_per_segment = 10`); whitelist lines outside blocks are always kept.
- **`STANDARD_OUT` / `STANDARD_ERROR` blocks** (testLogging) — two passes in `compact_test_output`. `filter_spring_log` first (banner, INFO, condition report → markers; WARN/ERROR rewritten; stacks folded). Then WARN/ERROR logs, whitelist lines, exceptions and the `APPLICATION FAILED TO START` report stay, and every other run — including `SpringLogFilter`'s own markers, merged — becomes one `… N lines omitted (kinds)` marker (`output` for lines this pass dropped). A MockMvc `print()` dump collapses whole as `MockMvc print`, except a non-`null` resolved exception (header and `Type`). A block with nothing kept becomes one `… N lines omitted (<block header>)` line, so passing tests stay one line each.
- **XML test reports (G8, `gradle_report.rs`)** — Gradle's default format prints only `Type at File.java:N` per exception, no message, so the raw output (and `rtk recall`) cannot say why a test failed. In test mode (`test` / `check`), when a `X > m() FAILED` block is empty or holds only such lines, `TestReports::enrich` reads the `TEST-*.xml` written by this run (mtime ≥ command start, whole seconds) under `<project>/build/test-results/*/` and one level of subprojects; the project dir follows `-p` / `--project-dir` via `gradle_tokens`. It adds the first tier that fits the never-worse budget (raw length − filtered − `HINT_ALLOWANCE`): the whole folded stack after the block; else each chain message under its type line (indented 2); else the root-cause message only — each tier first with, then without, a `[test report: build/test-results/<task>]` source line. Any miss (no report, stale report, read or parse error, unmatched test case, nothing fits) returns the filtered output unchanged. `exceptionFormat full` already has messages and is left alone. Not wired into `build` (streamed) or `connectedAndroidTest`. Trading savings for the missing message drops the five lab fixtures to 7.7–18.8% savings, below the repo's 20% floor — accepted for this case, since the alternative is a re-run or a ~110 KB XML read.
- **`bootRun` / `bootTestRun`** — streamed through `BootRunFilter` (the application may run until stopped): Gradle's task lines, `* Try:` hints and daemon/deprecation notes are dropped with the blank lines after them, everything else goes to `SpringLogFilter`, so the application's own prints and the `FAILURE:` / `* What went wrong:` / `BUILD …` lines pass through. Tee label `gradlew_bootrun`.
- **Compiler output** — lines indented deeper than a javac diagnostic (source line, `^`, `symbol:`, `location:`) are kept as its context; Gradle's indented reprint under `* What went wrong:` collapses to `… N lines omitted (repeats the compiler output above)`, and the `* What went wrong:` paragraph is kept whole.
- **Stream order** — the test summary and `BUILD FAILED` arrive on stderr, after `actionable tasks`; golden tests use that runner order.

## Shared Java components (fork-only)

Added by the `java-filters` fork; not in upstream. `stack_trace.rs` and `project_info.rs` are wired into both `mvn_cmd.rs` and `gradlew_cmd.rs`; so is `spring_log.rs`. The MockMvc `print()` collapse lives in both callers (not in `spring_log.rs`), with the same rule; change both together. `fold_all` has no production caller left and carries `#[allow(dead_code)]` for later processors. `invariants.rs` is test-only. `gradle_report.rs` is Gradle-only (see the Gradle section). The full-output hint (last section) is already wired. Each file's `//!` header holds the full rule table; the sections below are the summary.

### Stack-trace folding (`stack_trace.rs`)

`StackTraceFolder` (streaming, `feed_line` / `finish`) and `fold_all` (whole text) fold Java exception stack traces. The caller strips line prefixes (`[ERROR] `, `mvnd`'s `[module] `, log timestamps) before feeding and re-adds them; the folder only sees plain stack-trace text.

- **Segments, not headers** — a run of consecutive `at …` lines is one segment. Every other line (exception header, `Caused by:`, `Suppressed:`, `... N more`, logback's `... N common frames omitted`, ordinary output) passes through verbatim and in order.
- **Kept** — the first frame of each segment (throw site) and every frame in `FoldOptions::user_packages`. With no user packages (conservative mode), only frames matching the known-prefix table fold; unknown frames are kept.
- **Folded** — runs of ≥ 2 foldable frames become `{indent}… {n} frames omitted ({groups})`, groups from the fixed table in this order: `spring`, `tomcat`, `hibernate`, `junit`, `jdk`, `cglib`, `other`. A single foldable frame stays verbatim (a marker would not be shorter).
- **Segment cap** — `max_frames_per_segment` counts visible lines after folding; over the cap, head and tail are kept and the middle becomes one marker (`0` = no cap). The bottom cause is exempt: a segment is "bottom" unless the next non-blank, non-`... N more` line is `Caused by:`, so Gradle's blank line before `Caused by:` is looked past.
- **Formats** — loader/module prefixes (`java.base/`, Gradle's `app//`) are stripped before package matching; tab and space indentation may mix; CRLF input keeps its `\r` on verbatim lines and markers inherit it (the `jvm_lab` fixtures are byte-exact CRLF captures).

### User packages (`project_info.rs`)

`detect_user_packages(cwd)` decides which frames are the user's own code, feeding `FoldOptions::user_packages`:

1. **Inferred** — read from the top level of `cwd` only (regex, no XML crate): `pom.xml` `<project><groupId>` (falling back to `<parent><groupId>`), `group` in `build.gradle` / `build.gradle.kts` (all occurrences), `group=` in `gradle.properties`; union when several exist. A value must be a valid package name with at least two segments and must not overlap a known framework root (`FRAMEWORK_ROOTS`, e.g. a bare `spring-boot-starter-parent` parent), otherwise it is dropped.
2. **Configured** — `[jvm] user_packages` in the global `config.toml`, used only when nothing was inferred. Taken as written (trimmed, empties removed).
3. **Unknown** — the caller passes an empty list (conservative mode).

Callers pass `crate::core::user_dirs::current_dir()`, not `std::env::current_dir()`. `FRAMEWORK_ROOTS` mirrors the roots of `stack_trace.rs`'s `KNOWN_PREFIXES` plus `jakarta`; keep the two in sync.

### Spring Boot log (`spring_log.rs`)

`SpringLogFilter` (streaming) and `filter_spring_log` (whole text) run each line through classify → `StackTraceFolder` → dedup. Classification is per line, with no tracking of which continuation belongs to which log record:

- **Dropped** — `INFO` (except `Started … in …` and `… started on port …`), `DEBUG`, `TRACE` log lines; the banner; the whole `CONDITIONS EVALUATION REPORT`; Spring's fixed `Error starting ApplicationContext. To display the condition …` line.
- **Rewritten** — kept log lines become `LEVEL logger: message` (timestamp, PID, application name and thread removed; message untouched).
- **Verbatim** — everything else: stack traces (folded), the `APPLICATION FAILED TO START` report with `Description:` / `Action:`, MockMvc dumps, and the build tool's own lines. Unrecognised log formats are never touched, so they only cost savings.
- **Markers** — every dropped run becomes `{indent}… {n} lines omitted ({kinds})` in place, `n` counting non-blank lines, e.g. `… 9 lines omitted (banner, INFO)`. Consecutive identical lines (compared after rewriting) collapse to one with a ` (×N)` suffix; frames, `... N more` and blank lines are never deduplicated.
- Leading whitespace (Gradle testLogging's 4-space indent) and trailing `\r` survive on kept lines.

### Invariant checks (`invariants.rs`, test-only)

`assert_invariants(raw, &filtered)` is called from filter tests and fails with a readable report. `raw` must be what the runner hands the filter — stdout followed by stderr — not the `2>&1` interleaving of the `jvm_lab` fixtures. Lines are compared on their core (ANSI, `\r`, Maven `[ERROR]`-style tags and Spring log prefixes removed), and four rules apply:

- `WHITELIST` — lines containing `ERROR`, `FAILURE`, `Exception`, `Caused by:` or `BUILD FAILED` must survive, except as a repeated line, Maven help boilerplate, or a counted omission marker in the same place.
- `CAUSE_CHAIN` — a kept exception keeps its exact `Caused by:` / `Suppressed:` sequence.
- `ROOT_CAUSE` — every chain's root cause class name appears at least once.
- `OMISSION_MARKER` — kept frames are a subsequence of the original, and every omitted run has a `… N frames omitted (groups)` marker with the right `N` in the same place.

The checker deliberately re-parses exceptions instead of reusing `stack_trace.rs`, so a shared parsing mistake cannot hide itself. Loosening a rule (new boilerplate, new marker format) needs the coordinator's sign-off.

### Full-output hint (`RunOptions::always_recall`)

Upstream stores raw output for `rtk recall` only on failure (and only above 500 bytes), so a successful `mvn` / `gradlew` run that was shortened leaves the agent no way back. Every `RunOptions` built in `mvn_cmd.rs` / `gradlew_cmd.rs` calls `.always_recall()`, which changes that for these commands only (the logic lives in `src/core/runner.rs` and `src/core/tee.rs`; other commands keep upstream behaviour):

- **Something left out** → the raw output is stored, success or failure, and the output ends with `[full output: rtk recall <hash> (N lines)]` (tee mode: `[full output: <path> (N lines)]`). No 500-byte floor.
- **Shown in full** → nothing stored, no hint. "In full" means the same multiset of lines as the raw output, ignoring CRLF and order (a streamed filter sees stdout and stderr interleaved).
- **Nothing saved** → `[full output not saved: recall store unavailable]`, both when the store cannot be written and when the user turned recovery off (`mode = "disabled"`, `RTK_RECALL=0`, `RTK_TEE=0`). This departs from upstream's "a disabled store emits nothing": the agent must know there is no full copy to fetch.
- **Needs a tee label** — `.always_recall()` has no effect without `.with_tee(label)`. A new `RunOptions` call in these files must set both.
- Golden tests of filter functions never contain the hint: `runner` appends it after the filter. Recall usage per label (`mvn_test`, `gradlew_build`, …) shows in `rtk gain --recalls`.
