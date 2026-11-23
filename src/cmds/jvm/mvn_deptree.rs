//! `mvn dependency:tree` filter (fork, G6).
//!
//! The tree is one of Maven's longest outputs and upstream passes it through
//! untouched (`dependency:tree` is a plugin goal, so `detect_phase` routes it to
//! Passthrough). This filter keeps the shape an agent usually needs — which
//! direct dependencies the module has — and leaves the full tree to the
//! full-output hint:
//!
//! | Line | Handling |
//! |---|---|
//! | `--- dependency:…:tree (…) @ module ---` banner | dropped; it opens a tree section |
//! | other `[INFO]` lines inside the section: the root (`group:artifact:packaging:version`), a `-DoutputType` (dot, graphml, tgf) graph | kept verbatim; a blank `[INFO]`, `[INFO] ---` separator or the footer ends the section |
//! | depth 1 (`+- ` / `\- ` with no `|  ` / `   ` before it) | kept |
//! | deeper lines | dropped; each run becomes `{tree prefix}… N lines omitted (transitive)` at its place |
//! | `omitted for conflict` (`-Dverbose`) and whitelist lines | kept, with every ancestor line up to depth 1 |
//! | a run of a single deeper line | kept verbatim (a marker would not be shorter) |
//! | `-Dincludes=…` given | every tree line kept: the user asked for the paths to those artifacts |
//! | Maven's own lines | `BUILD` footer, `Total time`, `Finished at`, reactor summary, `[ERROR]` without help boilerplate, deduplicated `[WARNING]`s; other `[INFO]` lines (scanning, module banner, `Building`, separators) dropped — the root line names the module |
//! | other lines before the footer | kept verbatim |
//! | after the footer (stderr, G13) | the shared `StderrTail` |
//!
//! Without an English `BUILD SUCCESS` / `BUILD FAILURE` footer the input comes
//! back unchanged (ANSI stripped), like every Maven filter. mvnd's `[module] `
//! prefix is cut for classification and kept on every emitted line, markers
//! included; each module's tree is tracked separately, so interleaved parallel
//! modules do not mix their depths.

use super::mvn_cmd::{
    BUILD_FOOT, FILE_COORD, StderrTail, fold_options, has_english_footer, has_whitelist_keyword,
    is_boilerplate, lane_rest_level, module_prefix, mvn_tokens, reactor_summary_keep,
    strip_module_tag,
};
use crate::core::arg_tokenizer::{TokenKind, before_dashdash};
use crate::core::utils::strip_ansi;
use regex::Regex;
use std::collections::HashSet;
use std::sync::LazyLock;

/// `[INFO] --- dependency:3.8.1:tree (default-cli) @ lab ---`; older Maven
/// spells the plugin `maven-dependency-plugin`.
static TREE_BANNER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[INFO\] --- (?:maven-)?dependency(?:-plugin)?:(?:\S+:)?tree \(.*\) @ .* ---\s*$")
        .unwrap()
});

/// A tree line: `[INFO] ` + one 3-character unit (`|  ` or `   `) per level
/// above it + `+- ` / `\- ` + the artifact. Group 1 is the units.
static TREE_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[INFO\] ((?:[| ]  )*)[+\\]- \S").unwrap());

/// Lanes (mvnd modules) tracked at most; same bound as `mvn_cmd.rs`'s lanes.
const MAX_SECTIONS: usize = 256;

/// The last goal is the dependency plugin's `tree`: `dependency:tree`,
/// `dependency:3.8.1:tree`, or the full `org.apache.maven.plugins:maven-dependency-plugin[:version]:tree`.
pub(super) fn is_dependency_tree(args: &[String]) -> bool {
    let tokens = mvn_tokens(args);
    let Some(last) = tokens.iter().rfind(|t| t.is_free_positional()) else {
        return false;
    };
    let parts: Vec<&str> = last.text.split(':').collect();
    if parts.last() != Some(&"tree") || parts.len() < 2 {
        return false;
    }
    match parts[0] {
        "dependency" => parts.len() <= 3,
        "org.apache.maven.plugins" => {
            parts.get(1) == Some(&"maven-dependency-plugin") && parts.len() <= 4
        }
        _ => false,
    }
}

/// `-Dincludes=…` (or `-D includes=…`): the tree is already narrowed to the
/// paths leading to those artifacts, which is the whole point, so none of it
/// is dropped.
pub(super) fn keeps_whole_tree(args: &[String]) -> bool {
    let tokens = mvn_tokens(args);
    before_dashdash(&tokens).iter().any(|t| {
        t.kind == TokenKind::Long
            && (t.text == "Dincludes"
                || (t.text == "D" && t.value(&tokens).is_some_and(|v| v.starts_with("includes="))))
    })
}

/// One buffered line below depth 1.
struct Deep {
    line: String,
    depth: usize,
    /// The `|  ` / `   ` units before `+- ` / `\- `, reused as the marker's indent.
    units: String,
    keep: bool,
}

/// One module's tree.
#[derive(Default)]
struct Section {
    /// Between the banner and the end of the plugin's output.
    open: bool,
    /// Lines below the current depth-1 entry, resolved when it ends.
    deep: Vec<Deep>,
}

impl Section {
    /// Write the buffered subtree: kept lines (and their ancestors) verbatim,
    /// every other run as one marker, a run of one verbatim.
    fn flush(&mut self, prefix: &str, out: &mut String) {
        // Ancestors of a kept line: walk forward with a stack indexed by depth.
        let mut stack: Vec<usize> = Vec::new();
        for i in 0..self.deep.len() {
            let depth = self.deep[i].depth;
            stack.truncate(depth.saturating_sub(2));
            if self.deep[i].keep {
                for &a in &stack {
                    self.deep[a].keep = true;
                }
            }
            stack.push(i);
        }
        let mut i = 0;
        while i < self.deep.len() {
            if self.deep[i].keep {
                push_line(out, &self.deep[i].line);
                i += 1;
                continue;
            }
            let start = i;
            while i < self.deep.len() && !self.deep[i].keep {
                i += 1;
            }
            let n = i - start;
            if n == 1 {
                push_line(out, &self.deep[start].line);
            } else {
                push_line(
                    out,
                    &format!(
                        "{prefix}[INFO] {}… {n} lines omitted (transitive)",
                        self.deep[start].units
                    ),
                );
            }
        }
        self.deep.clear();
    }

    fn close(&mut self, prefix: &str, out: &mut String) {
        self.flush(prefix, out);
        self.open = false;
    }
}

fn push_line(out: &mut String, line: &str) {
    out.push_str(line);
    out.push('\n');
}

/// Filter `mvn dependency:tree` output. `keep_all` keeps every tree line
/// (`-Dincludes`); `user_packages` only matters for a stack trace in the
/// stderr tail.
pub(super) fn filter_dependency_tree(
    raw: &str,
    daemon: bool,
    keep_all: bool,
    user_packages: &[String],
) -> String {
    let stripped = strip_ansi(raw);
    if !has_english_footer(&stripped) {
        return stripped;
    }

    let mut out = String::new();
    // Keyed by mvnd prefix, in order of first appearance so the output is
    // deterministic.
    let mut sections: Vec<(String, Section)> = Vec::new();
    let mut seen_warnings: HashSet<String> = HashSet::new();
    let mut in_reactor_summary = false;
    let mut tail = StderrTail::new(fold_options(user_packages));

    for line in stripped.lines() {
        let core = strip_module_tag(line, daemon);
        let prefix = module_prefix(line, daemon);
        tail.observe(core);

        // The footer ends every module's tree (mvnd prints it unprefixed).
        if BUILD_FOOT.is_match(core) {
            close_all(&mut sections, &mut out);
        }

        if TREE_BANNER.is_match(core) {
            let idx = match sections.iter().position(|(p, _)| p == prefix) {
                Some(i) => Some(i),
                None if sections.len() < MAX_SECTIONS => {
                    sections.push((prefix.to_string(), Section::default()));
                    Some(sections.len() - 1)
                }
                None => None,
            };
            if let Some(i) = idx {
                let (p, s) = &mut sections[i];
                s.close(p, &mut out);
                s.open = true;
                continue;
            }
        }

        if let Some((_, s)) = sections.iter_mut().find(|(p, s)| p == prefix && s.open) {
            if let Some(caps) = TREE_LINE.captures(core) {
                let units = caps.get(1).map_or("", |m| m.as_str());
                let depth = units.len() / 3 + 1;
                if depth == 1 {
                    s.flush(prefix, &mut out);
                    push_line(&mut out, line);
                } else if keep_all {
                    push_line(&mut out, line);
                } else {
                    s.deep.push(Deep {
                        line: line.to_string(),
                        depth,
                        units: units.to_string(),
                        keep: core.contains("omitted for conflict") || has_whitelist_keyword(core),
                    });
                }
                continue;
            }
            if is_section_output(core) {
                s.flush(prefix, &mut out);
                push_line(&mut out, line);
                continue;
            }
            s.close(prefix, &mut out);
        }

        // Maven's own lines.
        let summary = reactor_summary_keep(core, &mut in_reactor_summary);
        if lane_rest_level(core).is_some() {
            if summary || keep_maven_line(core, &mut seen_warnings) {
                push_line(&mut out, line);
            }
            continue;
        }
        if tail.take(line, core, &mut out) {
            continue;
        }
        push_line(&mut out, line);
    }

    close_all(&mut sections, &mut out);
    tail.finish(&mut out);
    out
}

fn close_all(sections: &mut [(String, Section)], out: &mut String) {
    for (prefix, s) in sections.iter_mut() {
        s.close(prefix, out);
    }
}

/// A non-tree `[INFO]` line the plugin printed inside its section: the root
/// coordinate, or a whole graph under `-DoutputType=dot|graphml|tgf`. The
/// section ends at a blank `[INFO]`, a `[INFO] ---` separator or banner, the
/// footer, or any other level.
fn is_section_output(core: &str) -> bool {
    core.starts_with("[INFO] ")
        && core.trim_end() != "[INFO]"
        && !core.starts_with("[INFO] ---")
        && !BUILD_FOOT.is_match(core)
}

/// Maven's `[LEVEL]` lines worth keeping around a tree.
fn keep_maven_line(core: &str, seen_warnings: &mut HashSet<String>) -> bool {
    if let Some(payload) = core.strip_prefix("[WARNING] ") {
        return seen_warnings.insert(FILE_COORD.replace_all(payload, "").to_string());
    }
    if is_boilerplate(core) {
        return false;
    }
    BUILD_FOOT.is_match(core)
        || core.starts_with("[INFO] Total time:")
        || core.starts_with("[INFO] Finished at:")
        || core.starts_with("[ERROR]")
        || core.starts_with("[FATAL]")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmds::jvm::invariants::assert_invariants;

    fn count_tokens(s: &str) -> usize {
        s.split_whitespace().count()
    }

    fn savings(raw: &str, filtered: &str) -> f64 {
        100.0 - count_tokens(filtered) as f64 / count_tokens(raw) as f64 * 100.0
    }

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    const TREE: &str = include_str!("../../../tests/fixtures/jvm_lab/mvn_dependency_tree_raw.txt");
    const TREE_VERBOSE: &str =
        include_str!("../../../tests/fixtures/jvm_lab/mvn_dependency_tree_verbose_raw.txt");

    /// mvnd's shape of a fixture: every line under a `[module] ` tag.
    fn as_mvnd(raw: &str, module: &str) -> String {
        raw.lines().map(|l| format!("[{module}] {l}\n")).collect()
    }

    #[test]
    fn detects_the_tree_goal_in_every_spelling() {
        for a in [
            &["dependency:tree"][..],
            &["dependency:3.8.1:tree"],
            &["-q", "dependency:tree"],
            &["-pl", "core", "dependency:tree", "-Dverbose"],
            &["org.apache.maven.plugins:maven-dependency-plugin:tree"],
            &["org.apache.maven.plugins:maven-dependency-plugin:3.8.1:tree"],
            &["clean", "dependency:tree"],
        ] {
            assert!(is_dependency_tree(&args(a)), "{a:?}");
        }
        for a in [
            &["dependency:list"][..],
            &["dependency:tree", "install"],
            &["tree"],
            &["spring-boot:run"],
            &["foo:tree"],
            &["-pl", "dependency:tree"],
            &[],
        ] {
            assert!(!is_dependency_tree(&args(a)), "{a:?}");
        }
    }

    #[test]
    fn includes_property_keeps_the_whole_tree() {
        assert!(keeps_whole_tree(&args(&[
            "dependency:tree",
            "-Dincludes=com.google"
        ])));
        assert!(keeps_whole_tree(&args(&[
            "dependency:tree",
            "-D",
            "includes=com.google"
        ])));
        assert!(!keeps_whole_tree(&args(&["dependency:tree", "-Dverbose"])));
        assert!(!keeps_whole_tree(&args(&[
            "dependency:tree",
            "-Dexcludes=com.google"
        ])));
        assert!(!keeps_whole_tree(&args(&["dependency:tree"])));
    }

    #[test]
    fn default_tree_golden() {
        let out = filter_dependency_tree(TREE, false, false, &[]);
        let expected = "\
[INFO] com.example:lab:jar:0.0.1-SNAPSHOT
[INFO] +- org.springframework.boot:spring-boot-starter-web:jar:3.5.16:compile
[INFO] |  … 30 lines omitted (transitive)
[INFO] +- com.google.guava:guava:jar:33.0.0-jre:compile
[INFO] |  … 6 lines omitted (transitive)
[INFO] +- com.github.ben-manes.caffeine:caffeine:jar:3.2.4:runtime
[INFO] |  \\- org.jspecify:jspecify:jar:1.0.0:runtime
[INFO] \\- org.springframework.boot:spring-boot-starter-test:jar:3.5.16:test
[INFO]    … 31 lines omitted (transitive)
[INFO] BUILD SUCCESS
[INFO] Total time:  1.167 s
[INFO] Finished at: 2026-11-20T22:08:23+08:00
";
        assert_eq!(out, expected);
    }

    #[test]
    fn verbose_tree_keeps_the_conflict_line_and_its_ancestors() {
        let out = filter_dependency_tree(TREE_VERBOSE, false, false, &[]);
        let expected = "\
[INFO] com.example:lab:jar:0.0.1-SNAPSHOT
[INFO] +- org.springframework.boot:spring-boot-starter-web:jar:3.5.16:compile
[INFO] |  … 61 lines omitted (transitive)
[INFO] +- com.google.guava:guava:jar:33.0.0-jre:compile
[INFO] |  … 6 lines omitted (transitive)
[INFO] +- com.github.ben-manes.caffeine:caffeine:jar:3.2.4:runtime
[INFO] |  +- org.jspecify:jspecify:jar:1.0.0:runtime (version managed from 1.0.0)
[INFO] |  \\- (com.google.errorprone:error_prone_annotations:jar:2.49.0:runtime - omitted for conflict with 2.23.0)
[INFO] \\- org.springframework.boot:spring-boot-starter-test:jar:3.5.16:test
[INFO]    … 52 lines omitted (transitive)
[INFO] BUILD SUCCESS
[INFO] Total time:  1.127 s
[INFO] Finished at: 2026-11-20T22:08:25+08:00
";
        assert_eq!(out, expected);
    }

    #[test]
    fn a_deep_conflict_keeps_its_chain_and_marks_both_sides() {
        let raw = "\
[INFO] --- dependency:3.8.1:tree (default-cli) @ app ---
[INFO] com.example:app:jar:1.0
[INFO] \\- a:a:jar:1:compile
[INFO]    +- b:b:jar:1:compile
[INFO]    |  \\- c:c:jar:1:compile
[INFO]    +- d:d:jar:1:compile
[INFO]    |  +- e:e:jar:1:compile
[INFO]    |  |  \\- (x:x:jar:2:compile - omitted for conflict with 1)
[INFO]    |  \\- f:f:jar:1:compile
[INFO]    +- g:g:jar:1:compile
[INFO]    \\- h:h:jar:1:compile
[INFO] BUILD SUCCESS
";
        let out = filter_dependency_tree(raw, false, false, &[]);
        let expected = "\
[INFO] com.example:app:jar:1.0
[INFO] \\- a:a:jar:1:compile
[INFO]    … 2 lines omitted (transitive)
[INFO]    +- d:d:jar:1:compile
[INFO]    |  +- e:e:jar:1:compile
[INFO]    |  |  \\- (x:x:jar:2:compile - omitted for conflict with 1)
[INFO]    |  … 3 lines omitted (transitive)
[INFO] BUILD SUCCESS
";
        assert_eq!(out, expected);
    }

    #[test]
    fn includes_keeps_every_tree_line() {
        let out = filter_dependency_tree(TREE, false, true, &[]);
        let tree_lines = TREE.lines().filter(|l| TREE_LINE.is_match(l)).count();
        assert_eq!(
            out.lines().filter(|l| TREE_LINE.is_match(l)).count(),
            tree_lines
        );
        assert!(!out.contains("omitted"));
        assert!(!out.contains("Scanning for projects"));
    }

    #[test]
    fn mvnd_prefix_survives_on_lines_and_markers() {
        let raw = as_mvnd(TREE, "lab");
        let out = filter_dependency_tree(&raw, true, false, &[]);
        let plain = filter_dependency_tree(TREE, false, false, &[]);
        assert_eq!(out, as_mvnd(&plain, "lab"));
    }

    #[test]
    fn interleaved_modules_keep_their_own_depths() {
        let a = "\
[a] [INFO] --- dependency:3.8.1:tree (default-cli) @ a ---
[a] [INFO] com.example:a:jar:1.0
[a] [INFO] \\- x:x:jar:1:compile
[a] [INFO]    +- x1:x1:jar:1:compile
[a] [INFO]    \\- x2:x2:jar:1:compile";
        let b = "\
[b] [INFO] --- dependency:3.8.1:tree (default-cli) @ b ---
[b] [INFO] com.example:b:jar:1.0
[b] [INFO] \\- y:y:jar:1:compile
[b] [INFO]    +- y1:y1:jar:1:compile
[b] [INFO]    \\- y2:y2:jar:1:compile";
        let mut raw = String::new();
        for (la, lb) in a.lines().zip(b.lines()) {
            raw.push_str(la);
            raw.push('\n');
            raw.push_str(lb);
            raw.push('\n');
        }
        raw.push_str("[INFO] BUILD SUCCESS\n");
        let out = filter_dependency_tree(&raw, true, false, &[]);
        assert!(
            out.contains("[a] [INFO]    … 2 lines omitted (transitive)\n"),
            "{out}"
        );
        assert!(
            out.contains("[b] [INFO]    … 2 lines omitted (transitive)\n"),
            "{out}"
        );
        assert!(!out.contains("x1:") && !out.contains("y1:"), "{out}");
    }

    /// `-DoutputType=dot` prints a graph instead of a tree: none of it is a
    /// tree line, and all of it is what the user asked for.
    #[test]
    fn non_tree_output_types_are_kept_verbatim() {
        let raw = "\
[INFO] Scanning for projects...
[INFO] --- dependency:3.8.1:tree (default-cli) @ app ---
[INFO] digraph \"com.example:app:jar:1.0\" {
[INFO] \t\"com.example:app:jar:1.0\" -> \"a:a:jar:1:compile\" ;
[INFO] \t\"a:a:jar:1:compile\" -> \"b:b:jar:1:compile\" ;
[INFO]  }
[INFO] ------------------------------------------------------------------------
[INFO] BUILD SUCCESS
";
        let out = filter_dependency_tree(raw, false, false, &[]);
        let graph: String = raw
            .lines()
            .skip(2)
            .take(4)
            .map(|l| format!("{l}\n"))
            .collect();
        assert_eq!(out, format!("{graph}[INFO] BUILD SUCCESS\n"));
    }

    #[test]
    fn failure_keeps_errors_without_boilerplate() {
        let raw = "\
[INFO] Scanning for projects...
[INFO] --- dependency:3.8.1:tree (default-cli) @ app ---
[INFO] ------------------------------------------------------------------------
[INFO] BUILD FAILURE
[INFO] ------------------------------------------------------------------------
[ERROR] Failed to execute goal org.apache.maven.plugins:maven-dependency-plugin:3.8.1:tree (default-cli) on project app: Could not resolve dependencies for project com.example:app:jar:1.0: The following artifacts could not be resolved: com.example:missing:jar:9.9 (absent): Could not find artifact com.example:missing:jar:9.9 in central -> [Help 1]
[ERROR]
[ERROR] To see the full stack trace of the errors, re-run Maven with the -e switch.
[ERROR] Re-run Maven using the -X switch to enable full debug logging.
";
        let out = filter_dependency_tree(raw, false, false, &[]);
        assert!(out.contains("[INFO] BUILD FAILURE\n"), "{out}");
        assert!(
            out.contains("Could not find artifact com.example:missing:jar:9.9"),
            "{out}"
        );
        assert!(!out.contains("re-run Maven"), "{out}");
        assert!(!out.contains("Scanning"), "{out}");
        assert_invariants(raw, &out);
    }

    #[test]
    fn stderr_after_the_footer_goes_through_the_tail() {
        let raw = format!(
            "{TREE}WARNING: A terminally deprecated method in sun.misc.Unsafe has been called\nWARNING: sun.misc.Unsafe::objectFieldOffset has been called by com.google.common.util.concurrent.AbstractFuture\njava.lang.IllegalStateException: boom\n\tat com.example.lab.Main.main(Main.java:3)\n"
        );
        let out = filter_dependency_tree(&raw, false, false, &[]);
        assert!(out.contains("… 2 lines omitted (stderr)\n"), "{out}");
        assert!(
            out.contains("java.lang.IllegalStateException: boom\n"),
            "{out}"
        );
        assert_invariants(&raw, &out);
    }

    #[test]
    fn without_an_english_footer_the_input_comes_back() {
        let raw = "[INFO] --- dependency:3.8.1:tree (default-cli) @ app ---\n[INFO] com.example:app:jar:1.0\n[INFO] \\- a:a:jar:1:compile\n[INFO]    \\- b:b:jar:1:compile\n[INFO]    \\- c:c:jar:1:compile\n";
        assert_eq!(filter_dependency_tree(raw, false, false, &[]), raw);
    }

    #[test]
    fn lab_fixtures_pass_invariants_and_save_20_percent() {
        for (name, raw) in [("default", TREE), ("verbose", TREE_VERBOSE)] {
            for daemon in [false, true] {
                let raw = if daemon {
                    as_mvnd(raw, "lab")
                } else {
                    raw.to_string()
                };
                for pkgs in [vec![], vec!["com.example.lab".to_string()]] {
                    let out = filter_dependency_tree(&raw, daemon, false, &pkgs);
                    assert_invariants(&raw, &out);
                    let s = savings(&raw, &out);
                    assert!(s >= 20.0, "{name} daemon={daemon}: {s:.1}%");
                }
            }
        }
    }
}
