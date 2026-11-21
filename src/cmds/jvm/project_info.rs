//! 使用者套件偵測：決定 stack trace 中哪些 frame 屬於使用者程式碼。
//!
//! 介面依計畫書第 5.2 節凍結。優先順序依決策 D3：
//!
//! 1. **推斷**（[`UserPackages::Inferred`]）：只讀 `cwd` 最上層的檔案，用 regex，不引入 XML crate。
//!    - `pom.xml`：專案的 `<project><groupId>`；沒有（或是 `${…}` 佔位符）就用
//!      `<project><parent><groupId>`。依標籤路徑判斷，`<dependencies>`、`<build>` 等區塊裡的
//!      `groupId` 不算；`<!-- -->` 註解先去掉。
//!    - `build.gradle`、`build.gradle.kts`：行首的 `group = '…'`、`group '…'`、
//!      `project.group = "…"`，可能有多個（`allprojects`／`subprojects`），全部收集。
//!    - `gradle.properties`：`group=…`。
//!    - pom 與 Gradle 檔同時存在時取聯集（去重，保留出現順序）。
//! 2. **全域設定**（[`UserPackages::Configured`]）：`config.toml` 的 `[jvm] user_packages`，
//!    只在推斷不出任何值時使用。
//! 3. 都沒有：[`UserPackages::Unknown`]，呼叫端退回保守模式。
//!
//! ## 推斷值的過濾
//!
//! 推斷出的值必須同時符合以下條件，否則丟掉（全部丟光就退回下一個來源）：
//!
//! - 是合法的 Java 套件名，而且**至少兩段**（`com.example`）。只有一段的值（`com`、`io`）
//!   會把大量第三方 frame 當成使用者程式碼。
//! - 不與已知框架的根套件重疊（[`FRAMEWORK_ROOTS`]）。最常見的情況是專案沒寫自己的
//!   `groupId`，父 pom 是 `spring-boot-starter-parent`：照字面取 `<parent>` 的
//!   `org.springframework.boot`，所有 Spring frame 都會被當成使用者的而不折疊。
//!
//! 使用者在 `config.toml` 明確寫的值只做 trim、去掉空字串，不套用上述過濾。

// 骨架階段還沒有呼叫端；WP-3M／WP-3G 接入後移除。
#![allow(dead_code)]

use regex::Regex;
use std::path::Path;
use std::sync::LazyLock;

/// 使用者套件前綴的來源。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserPackages {
    /// `config.toml` 的 `[jvm] user_packages`
    Configured(Vec<String>),
    /// `pom.xml` 的 `groupId`／`build.gradle` 的 `group`
    Inferred(Vec<String>),
    /// 推斷不出來，退回保守模式
    Unknown,
}

/// 偵測 `cwd` 這個專案的使用者套件前綴。
pub fn detect_user_packages(cwd: &Path) -> UserPackages {
    let inferred = infer_from_build_files(cwd);
    if !inferred.is_empty() {
        return UserPackages::Inferred(inferred);
    }
    let configured = configured_packages(&crate::core::config::cached_config().jvm.user_packages);
    if !configured.is_empty() {
        return UserPackages::Configured(configured);
    }
    UserPackages::Unknown
}

/// 超過這個大小的建置檔不讀。正常的 `pom.xml` 只有數十 KB。
const MAX_BUILD_FILE_BYTES: u64 = 1024 * 1024;

/// 推斷值不得與這些根套件重疊（任一方是另一方的前綴）。對照 `stack_trace.rs` 的
/// `KNOWN_PREFIXES`，另加 `jakarta`。
const FRAMEWORK_ROOTS: &[&str] = &[
    "org.springframework",
    "org.apache",
    "org.hibernate",
    "org.junit",
    "junit",
    "org.opentest4j",
    "java",
    "javax",
    "jakarta",
    "jdk",
    "sun",
    "com.sun",
    "net.sf.cglib",
    "org.gradle",
    "worker.org.gradle",
    "org.mockito",
    "net.bytebuddy",
    "org.assertj",
    "org.aspectj",
    "org.eclipse.jetty",
    "io.undertow",
    "io.netty",
    "reactor",
    "com.fasterxml.jackson",
    "com.zaxxer.hikari",
    "kotlin",
    "kotlinx",
    "groovy",
    "org.codehaus.groovy",
];

static XML_COMMENT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<!--.*?-->").expect("valid regex"));

/// 開始、結束或自我結束的 XML 標籤。`<?xml …?>`、`<!DOCTYPE …>`、CDATA 不會配到。
static XML_TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"<(/?)([A-Za-z_][\w.:-]*)(?:\s[^>]*?)?(/?)>").expect("valid regex")
});

/// `build.gradle(.kts)` 行首的 `group` 指定。
static GRADLE_GROUP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?m)^[ \t]*(?:project\.)?group[ \t]*(?:=[ \t]*)?["']([^"'\s]+)["']"#)
        .expect("valid regex")
});

/// `gradle.properties` 的 `group=…` 或 `group: …`。
static GRADLE_PROPERTY_GROUP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^[ \t]*group[ \t]*[=:][ \t]*([^\s#!]+)[ \t]*\r?$").expect("valid regex")
});

/// 合法的 Java 套件名，至少兩段。
static PACKAGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)+$").expect("valid regex")
});

/// 從 `cwd` 最上層的建置檔推斷，回傳通過過濾、去重後的套件前綴。
fn infer_from_build_files(cwd: &Path) -> Vec<String> {
    let mut candidates = Vec::new();
    if let Some(pom) = read_build_file(cwd, "pom.xml") {
        candidates.extend(pom_group_id(&pom));
    }
    for name in ["build.gradle", "build.gradle.kts"] {
        if let Some(script) = read_build_file(cwd, name) {
            candidates.extend(gradle_groups(&script));
        }
    }
    if let Some(props) = read_build_file(cwd, "gradle.properties") {
        candidates.extend(
            GRADLE_PROPERTY_GROUP_RE
                .captures_iter(&props)
                .map(|c| c[1].to_string()),
        );
    }

    let mut packages: Vec<String> = Vec::new();
    for candidate in candidates {
        if usable_package(&candidate) && !packages.contains(&candidate) {
            packages.push(candidate);
        }
    }
    packages
}

/// 讀 `cwd/name`；不存在、讀不到、不是 UTF-8 或太大都回傳 `None`。
fn read_build_file(cwd: &Path, name: &str) -> Option<String> {
    let path = cwd.join(name);
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_BUILD_FILE_BYTES {
        return None;
    }
    std::fs::read_to_string(&path).ok()
}

/// `pom.xml` 的專案 `groupId`，沒有就用 `<parent>` 的。佔位符（`${…}`）視為沒有。
fn pom_group_id(xml: &str) -> Option<String> {
    let xml = XML_COMMENT_RE.replace_all(xml, "");
    let mut stack: Vec<&str> = Vec::new();
    let mut own = None;
    let mut parent = None;

    for tag in XML_TAG_RE.captures_iter(&xml) {
        let whole = tag.get(0).expect("whole match");
        let name = tag.get(2).expect("tag name").as_str();
        let name = name.rsplit(':').next().unwrap_or(name);
        if !tag[1].is_empty() {
            if let Some(at) = stack.iter().rposition(|open| *open == name) {
                stack.truncate(at);
            }
            continue;
        }
        if !tag[3].is_empty() {
            continue;
        }
        if name == "groupId" {
            let slot = match stack.as_slice() {
                ["project"] => Some(&mut own),
                ["project", "parent"] => Some(&mut parent),
                _ => None,
            };
            if let Some(slot) = slot {
                let rest = &xml[whole.end()..];
                let text = rest[..rest.find('<').unwrap_or(rest.len())].trim();
                if slot.is_none() && !text.is_empty() && !text.contains("${") {
                    *slot = Some(text.to_string());
                }
            }
        }
        stack.push(name);
    }
    own.or(parent)
}

/// `build.gradle(.kts)` 中所有的 `group` 指定，依出現順序。
fn gradle_groups(script: &str) -> Vec<String> {
    GRADLE_GROUP_RE
        .captures_iter(script)
        .map(|c| c[1].to_string())
        .collect()
}

/// 推斷值是否可用：合法套件名、至少兩段、不與 [`FRAMEWORK_ROOTS`] 重疊。
fn usable_package(candidate: &str) -> bool {
    PACKAGE_RE.is_match(candidate)
        && !FRAMEWORK_ROOTS
            .iter()
            .any(|root| is_package_prefix(root, candidate) || is_package_prefix(candidate, root))
}

/// `prefix` 是否等於 `package`，或是它以 `.` 為界的前綴。
fn is_package_prefix(prefix: &str, package: &str) -> bool {
    package
        .strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// 全域設定的值：trim、去掉結尾的 `.` 與空字串、去重。
fn configured_packages(raw: &[String]) -> Vec<String> {
    let mut packages: Vec<String> = Vec::new();
    for value in raw {
        let value = value.trim().trim_end_matches('.');
        if !value.is_empty() && !packages.iter().any(|p| p == value) {
            packages.push(value.to_string());
        }
    }
    packages
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::test_isolation::{tempdir, with_root};
    use crate::core::user_dirs;
    use std::fs;

    /// 與 `java-fixture-lab/pom.xml` 同樣的結構：Spring Boot 父 pom、自己的 `groupId`、
    /// 相依與 plugin 各有 `groupId`。
    const LAB_POM: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<project xmlns="http://maven.apache.org/POM/4.0.0" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
	xsi:schemaLocation="http://maven.apache.org/POM/4.0.0 https://maven.apache.org/xsd/maven-4.0.0.xsd">
	<modelVersion>4.0.0</modelVersion>
	<parent>
		<groupId>org.springframework.boot</groupId>
		<artifactId>spring-boot-starter-parent</artifactId>
		<version>3.3.5</version>
		<relativePath/> <!-- lookup parent from repository -->
	</parent>
	<groupId>com.example</groupId>
	<artifactId>java-fixture-lab</artifactId>
	<version>0.0.1-SNAPSHOT</version>
	<dependencies>
		<dependency>
			<groupId>org.springframework.boot</groupId>
			<artifactId>spring-boot-starter-web</artifactId>
		</dependency>
	</dependencies>
	<build>
		<plugins>
			<plugin>
				<groupId>org.springframework.boot</groupId>
				<artifactId>spring-boot-maven-plugin</artifactId>
			</plugin>
		</plugins>
	</build>
</project>
"#;

    /// 在暫存目錄裡跑 `f(project)`：`files` 寫進專案目錄，`config` 有值時寫成
    /// 這個執行緒的全域 `config.toml`。
    fn in_project<R>(
        files: &[(&str, &str)],
        config: Option<&str>,
        f: impl FnOnce(&Path) -> R,
    ) -> R {
        let tmp = tempdir();
        let home = tmp.path().join("home");
        let project = tmp.path().join("project");
        fs::create_dir_all(&home).expect("create home");
        fs::create_dir_all(&project).expect("create project");
        for (name, content) in files {
            fs::write(project.join(name), content).expect("write build file");
        }
        with_root(&home, || {
            if let Some(config) = config {
                let dir = user_dirs::config().expect("a test build always resolves a config dir");
                fs::create_dir_all(&dir).expect("create config dir");
                fs::write(dir.join("config.toml"), config).expect("write config.toml");
            }
            f(&project)
        })
    }

    fn detect(files: &[(&str, &str)], config: Option<&str>) -> UserPackages {
        in_project(files, config, detect_user_packages)
    }

    fn inferred(packages: &[&str]) -> UserPackages {
        UserPackages::Inferred(packages.iter().map(|p| p.to_string()).collect())
    }

    // --- 三種結果 ---

    #[test]
    fn pom_group_id_is_inferred_not_the_parent_or_dependencies() {
        assert_eq!(
            detect(&[("pom.xml", LAB_POM)], None),
            inferred(&["com.example"])
        );
    }

    #[test]
    fn configured_is_used_when_nothing_can_be_inferred() {
        let config = "[jvm]\nuser_packages = [\" com.acme. \", \"\", \"org.acme\", \"com.acme\"]\n";
        assert_eq!(
            detect(&[], Some(config)),
            UserPackages::Configured(vec!["com.acme".into(), "org.acme".into()])
        );
    }

    #[test]
    fn unknown_without_build_files_or_config() {
        assert_eq!(detect(&[], None), UserPackages::Unknown);
    }

    #[test]
    fn inferred_takes_precedence_over_configured() {
        let config = "[jvm]\nuser_packages = [\"com.acme\"]\n";
        assert_eq!(
            detect(&[("pom.xml", LAB_POM)], Some(config)),
            inferred(&["com.example"])
        );
    }

    #[test]
    fn empty_jvm_section_is_unknown() {
        assert_eq!(detect(&[], Some("[jvm]\n")), UserPackages::Unknown);
        assert_eq!(
            detect(&[], Some("[jvm]\nuser_packages = [\" \"]\n")),
            UserPackages::Unknown
        );
    }

    #[test]
    fn config_without_jvm_section_still_loads() {
        assert_eq!(
            detect(&[], Some("[tracking]\nenabled = true\nhistory_days = 30\n")),
            UserPackages::Unknown
        );
    }

    // --- pom.xml ---

    #[test]
    fn pom_without_own_group_id_uses_the_parent() {
        let pom = "<project>\n  <parent>\n    <groupId>com.acme.platform</groupId>\n    \
                   <artifactId>acme-parent</artifactId>\n  </parent>\n  \
                   <artifactId>orders</artifactId>\n</project>\n";
        assert_eq!(
            detect(&[("pom.xml", pom)], None),
            inferred(&["com.acme.platform"])
        );
    }

    #[test]
    fn spring_boot_parent_is_never_taken_as_user_code() {
        let pom = LAB_POM.replace("\t<groupId>com.example</groupId>\n", "");
        assert_eq!(detect(&[("pom.xml", &pom)], None), UserPackages::Unknown);
        let config = "[jvm]\nuser_packages = [\"com.acme\"]\n";
        assert_eq!(
            detect(&[("pom.xml", &pom)], Some(config)),
            UserPackages::Configured(vec!["com.acme".into()])
        );
    }

    #[test]
    fn pom_comments_and_placeholders_are_skipped() {
        let pom = "<project>\n  <!-- <groupId>com.commented</groupId> -->\n  <parent>\n    \
                   <groupId>com.acme</groupId>\n  </parent>\n  \
                   <groupId>${revision.group}</groupId>\n</project>\n";
        assert_eq!(pom_group_id(pom).as_deref(), Some("com.acme"));
    }

    #[test]
    fn pom_group_id_after_dependencies_is_still_found() {
        let pom = "<project>\n  <dependencies><dependency><groupId>io.foo</groupId>\
                   </dependency></dependencies>\n  <groupId> com.late </groupId>\n</project>";
        assert_eq!(pom_group_id(pom).as_deref(), Some("com.late"));
    }

    #[test]
    fn pom_without_any_group_id_is_none() {
        let pom = "<project><artifactId>x</artifactId><dependencies><dependency>\
                   <groupId>com.dep</groupId></dependency></dependencies></project>";
        assert_eq!(pom_group_id(pom), None);
    }

    #[test]
    fn crlf_pom_is_parsed() {
        let pom = LAB_POM.replace('\n', "\r\n");
        assert_eq!(pom_group_id(&pom).as_deref(), Some("com.example"));
    }

    // --- Gradle ---

    #[test]
    fn build_gradle_group_is_inferred() {
        let script = "plugins {\n\tid 'java'\n}\n\ngroup = 'com.example'\nversion = '0.0.1'\n\
                      dependencies {\n\timplementation group: 'org.x', name: 'y'\n}\n";
        assert_eq!(
            detect(&[("build.gradle", script)], None),
            inferred(&["com.example"])
        );
    }

    #[test]
    fn kotlin_dsl_and_multiple_groups_are_collected() {
        let script = "allprojects {\n    group = \"com.acme.shop\"\n}\n\
                      subprojects {\n    project.group = \"com.acme.lib\"\n}\n\
                      group \"com.acme.shop\"\n";
        assert_eq!(
            detect(&[("build.gradle.kts", script)], None),
            inferred(&["com.acme.shop", "com.acme.lib"])
        );
    }

    #[test]
    fn gradle_properties_group_is_inferred() {
        let props = "# build settings\r\norg.gradle.jvmargs=-Xmx2g\r\ngroup = com.acme.props\r\n";
        assert_eq!(
            detect(&[("gradle.properties", props)], None),
            inferred(&["com.acme.props"])
        );
    }

    #[test]
    fn pom_and_gradle_together_are_merged_without_duplicates() {
        let files = [
            ("pom.xml", LAB_POM),
            ("build.gradle", "group = 'com.example'\n"),
            ("gradle.properties", "group=com.example.extra\n"),
        ];
        assert_eq!(
            detect(&files, None),
            inferred(&["com.example", "com.example.extra"])
        );
    }

    #[test]
    fn only_the_top_level_is_read() {
        let tmp_files = [("build.gradle", "plugins { id 'java' }\n")];
        let result = in_project(&tmp_files, None, |project| {
            let sub = project.join("module");
            fs::create_dir_all(&sub).expect("create module");
            fs::write(sub.join("build.gradle"), "group = 'com.nested'\n").expect("write");
            detect_user_packages(project)
        });
        assert_eq!(result, UserPackages::Unknown);
    }

    // --- 過濾 ---

    #[test]
    fn usable_package_rules() {
        for ok in [
            "com.example",
            "com.acme.platform",
            "io.github.someone",
            "org.acme",
        ] {
            assert!(usable_package(ok), "{ok} should be usable");
        }
        for bad in [
            "com",                      // 只有一段
            "org",                      // 只有一段，也是框架根的前綴
            "org.springframework.boot", // 框架
            "org.apache",               // 框架根本身
            "io.netty.custom",          // 框架之下
            "com.github.ben-manes",     // 不是合法套件名
            "1com.example",
            "com..example",
            "",
        ] {
            assert!(!usable_package(bad), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn package_prefix_respects_segment_boundaries() {
        assert!(is_package_prefix("org.apache", "org.apache.commons"));
        assert!(is_package_prefix("org.apache", "org.apache"));
        assert!(!is_package_prefix("org.apache", "org.apachex"));
        assert!(!is_package_prefix("java", "javafx.scene"));
    }

    #[test]
    fn oversized_build_file_is_ignored() {
        let mut pom = String::from("<project><groupId>com.big</groupId>");
        pom.push_str(&" ".repeat(MAX_BUILD_FILE_BYTES as usize));
        pom.push_str("</project>");
        assert_eq!(detect(&[("pom.xml", &pom)], None), UserPackages::Unknown);
    }
}
