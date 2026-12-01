# FORK.md：`anewneko/rtk` 與上游的差異

這是 [rtk-ai/rtk](https://github.com/rtk-ai/rtk) 的長期維護 fork，加上 Java（Maven、Gradle、Spring Boot）輸出的過濾規則。整合分支是 `java-filters`，不以回饋上游為目標。本檔說明 fork 和上游差在哪裡、怎麼同步，以及同步時哪些檔案容易衝突。

## 版本號

`Cargo.toml` 的 `[package] version` 格式是 `<上游版本>-java.<N>`，例如 `1.2.1-java.1`，表示以上游 `v1.2.1` 為基底的 fork 版。`rtk --version` 會印出這個版本號，用來分辨 fork 版和官方版。

- 每次同步到新的上游 tag，版本改成 `<新 tag 的版本>-java.1`。同步腳本會自動改，見下一節。
- 兩次同步之間，如果裝了新的 fork 版、而且需要和舊版區分，`N` 才加 1。
- 只改 `rtk` 這個套件。`engine`、`text`、`plugin` 的版本和 `.release-please-manifest.json` 都跟上游一致。

**加了後綴的副作用**：`rtk plugins` 編外掛時，會到 `rtk-ai/rtk` 抓 tag `v<版本>`（`src/core/plugins_cmd.rs` 的 `dep_line`）。fork 版會去找 `v1.2.1-java.1` 這種不存在的 tag，外掛編不起來。目前沒有使用外掛，所以刻意不修。真的要用時，有兩種做法：

- 設定 `RTK_PLUGIN_SOURCE` 指向本機的 repo，改用路徑依賴。
- 修改 `dep_line`，組 tag 時去掉 `-java.N`。

## 安裝與升級

fork 版用 `cargo install --path <repo> --locked` 裝在 `~\.cargo\bin`。RTK 沒有自動更新，也沒有更新提示，所以不會被官方版悄悄換掉。只有手動執行官方的安裝命令時，才會換成官方版：

- `cargo install --git https://github.com/rtk-ai/rtk rtk`：直接覆蓋 `~\.cargo\bin\rtk.exe`。
- `winget install rtk-ai.rtk`、brew、`install.sh`：裝在別的路徑，實際用哪一個看 PATH 順序。目前沒有用 winget 裝 rtk，所以 `winget upgrade --all` 不會碰到它。

懷疑被換掉時，執行 `rtk --version`，沒有 `-java.N` 就是官方版。

## 同步上游

- **節奏**：上游每發布一個穩定 tag（`vX.Y.Z`），就把它 merge 進 `java-filters`。不跟 `develop`、`dev-*-rc.*` 和會移動的 `latest`。一次只跟一個 tag，多個 tag 待同步時從舊的開始。
- **方式**：用 merge，不用 rebase。fork 的分支歷史保留原樣，上游的 commit 透過 merge 進來。
- **腳本**：`d:\Project\Proposals\rtk-java-filters\scripts\sync-upstream.ps1`（repo 外）。它會做這些事：
  1. 只抓上游的 `v*` tag。
  2. 從 `java-filters` 開出 `sync/<tag>` 分支和 worktree。
  3. 執行 merge，並自動處理 `Cargo.toml`／`Cargo.lock` 版本那一行的衝突。
  4. 列出其他衝突，以及「fork 改過、上游這次也改了」的檔案。
  5. 跑完整檢查。

  腳本不推送，也不合併回 `java-filters`。用法見腳本開頭的說明。
- **合併前**：除了文字衝突，也要看腳本列出的「兩邊都改」檔案。上游重構共用函式時，fork 的呼叫端可能編不過，或者行為改變。實例：v1.3.0 把 `tokenize_grammar` 改成吃 `Grammar` 常數（`b1cb395d`），文字上沒有衝突，但 fork 的 `gradlew_cmd.rs` 編不過，要照上游改 `mvn_cmd.rs` 的方式改寫，並用 `assert_takes_value_table` 核對選項表沒變。
- **合併後**：重新安裝 `rtk`（`cargo install --path <repo> --locked`），`rtk --version` 應印出新的 `-java.1` 版本。

## fork 新增的檔案

這些檔案上游沒有，同步時不會有文字衝突。但它們呼叫的上游 API 改了的話，會出現編譯錯誤。

| 檔案 | 內容 |
|---|---|
| `src/cmds/jvm/stack_trace.rs` | 例外折疊 `StackTraceFolder` |
| `src/cmds/jvm/project_info.rs` | 從 `pom.xml`／`build.gradle` 推斷使用者套件 |
| `src/cmds/jvm/spring_log.rs` | Spring Boot log 過濾 `SpringLogFilter` |
| `src/cmds/jvm/mvn_deptree.rs` | `mvn dependency:tree` 過濾（只留第一層，深層收成標記）；共用 `mvn_cmd.rs` 的 `pub(super)` 函式 |
| `src/cmds/jvm/gradle_report.rs` | Gradle 預設格式的測試失敗缺少訊息時，從 `build/test-results` 的 JUnit XML 補上（`TestReports`），用到既有相依 `quick-xml` |
| `src/cmds/jvm/java_cmd.rs` | `rtk java`：`java [JVM 選項] -jar x.jar` 的串流過濾（看到 Spring Boot log 前原樣輸出，之後交給 `SpringLogFilter`）；stdin 繼承，所以自己呼叫 `stream::run_streaming`，複製了 runner 串流分支的收尾（含 `shows_raw`） |
| `src/cmds/jvm/invariants.rs` | 不變式檢查，只在測試時編譯 |
| `tests/fixtures/jvm_lab/` | 實驗專案產生的 fixture（含 `gradle_test_results/` 的 XML 報告與 `java_jar_*`），說明見該資料夾的 `README.md` |
| `FORK.md` | 本檔 |

## fork 改過的上游檔案

同步時的衝突熱點，依衝突風險排列。

| 檔案 | fork 的改動 | 風險 |
|---|---|---|
| `src/cmds/jvm/mvn_cmd.rs` | 大改：失敗區塊與 trail 改用例外折疊（`PrefixedFolder`、`StderrTail`），並接上 `SpringLogFilter`（`compact_block_into`，含 MockMvc 收合）；`route()` 新增 `MvnRoute::SpringRun`（`SpringRunFilter`）與 `MvnRoute::DependencyTree`（`run_tool` 多一個分支）；12 項常數、函式與 `StderrTail` 改成 `pub(super)` 給 `mvn_deptree.rs` 用；過濾函式多了 `user_packages` 參數；刪除 `FRAMEWORK_FRAME_PREFIXES`／`is_framework_frame`／`fold_lines_into`；`RunOptions` 加 `.always_recall()` | **高** |
| `src/cmds/jvm/gradlew_cmd.rs` | 大改：`detect_task`／`is_verbose` 改用 `tokenize_grammar`（新增 `GRADLE_DIALECT` 與 `GRADLE_GRAMMAR`，選項表 `GRADLE_GLOBAL_FLAGS`／`GRADLE_TASK_FLAGS`）；build 和 test 共用 `GradleOutputFilter`；`compact_test_output` 改成 Spring 過濾加 MockMvc 收合；新增 `GradlewTask::BootRun`／`BootRunFilter`；Test 分支先建 `TestReports`，過濾結果再經 `reports.enrich`；刪除 `is_framework_frame`；`DAEMON_LINE` 移到模組層 | **高**；也依賴 `arg_tokenizer.rs` |
| `src/core/runner.rs` | `RunOptions` 加 `always_recall` 欄位與方法；`run_captured_filter` 的 tee 分支、`RunMode::Streamed` 的完整輸出提示；新增 `print_with_recall`／`recall_output`／`shows_raw` 與測試模組 | 中 |
| `src/discover/rules.rs` | gradle、mvn 規則的 pattern 與 `rewrite_prefixes` 認得 `.\gradlew.bat`、`.\mvnw.cmd` 等 4 種寫法；mvn、mvnd 規則的 goal 清單加 `dependency:tree`、`spring-boot:run`／`test-run`（含完整 plugin 座標）；`iptables` 與 `make` 之間新增 `rtk java` 規則；檔尾新增測試模組（含 `java_jar_runs_are_rewritten`、`other_java_forms_are_not_rewritten`） | 中：上游常在 `RULES` 加規則 |
| `src/lib.rs` | `use` 加 `java_cmd`；`Commands::Java` 接在 `Mvnd` 後；`run` 的 match 加一個分支；`is_operational_command` 加 `Commands::Java`；測試 `test_hook_rewritten_commands_get_the_hook_integrity_check` 加 `java -jar app.jar`、`test_every_subcommand_is_classified` 的 `PASSTHROUGH` 加 `java` | 中：上游常加子命令 |
| `src/hooks/init/claude.rs` | BeforeTool matcher 改用新常數 `CLAUDE_REWRITE_MATCHER`（讓 PowerShell 工具也被攔截）；既有測試 fixture 改用常數 | 中 |
| `src/hooks/hook_cmd.rs` | 新增 `powershell_outside_scope`／`is_powershell_jvm_command`，在 `process_claude_payload` 開頭與 `run_claude` 的 `claude_pipeline::handle` 之前呼叫；新增測試（不在範圍內的例子用 `dependency:list`，因為 `dependency:tree` 會被改寫）；`JVM_RTK_COMMANDS` 加 `rtk java` 與測試 `powershell_java_jar_is_rewritten_alone` | 中 |
| `src/filters/spring-boot.toml` | description 說明 `java -jar` 分支已由 `rtk java` 接手；`mvn\s+spring-boot:run` 加 `\b`。`java -jar` 分支保留，因為上游測試 `toml_filter.rs::test_spring_boot_match_command_requires_spring_named_jar` 直接驗這個 regex | 低 |
| `src/hooks/constants.rs` | 新增 `CLAUDE_POWERSHELL_TOOL`、`CLAUDE_REWRITE_MATCHER`、engine 版 `claude_pre_matcher`；`CLAUDE_PRE_MATCHER` 只補註解（與 Codex 共用，不改值） | 低 |
| `src/core/tee.rs` | 只新增 `always_recall_hint`／`always_recall_hint_with`、`RECALL_UNAVAILABLE` 與測試，原有函式未改 | 低 |
| `src/discover/registry.rs` | 上游測試 `test_classify_mvn_plugin_goal_bypassed` 的命令從 `mvn dependency:tree` 改成 `mvn dependency:list`（前者現在會被改寫） | 低：上游改這個測試時要再換 |
| `src/core/config.rs` | `Config` 加 `jvm` 欄位（`#[serde(default, skip_serializing_if = "JvmConfig::is_empty")]`），新增 `JvmConfig` | 低 |
| `src/cmds/jvm/mod.rs` | 宣告 fork 新增的模組 | 低 |
| `src/cmds/jvm/README.md` | 新增 fork 專屬段落；Maven、Gradle 段改寫成 fork 的行為 | 低：文件 |
| `tests/fixtures/mvnd_test_fail_expected.txt`、`mvnd_reactor_fail_expected.txt` | golden 多了丟出位置的 frame 與省略標記 | 低：上游改 mvn 過濾時要重新比對 |
| `Cargo.toml`、`Cargo.lock` | `rtk` 的版本加 `-java.N` | 每次必衝突，腳本自動處理 |

### 刻意不改的地方

- `src/core/arg_tokenizer.rs` 的 `EndsGlobalOptions` 上有過時的 `#[allow(dead_code)]` 註解（fork 的 Gradle 已經呼叫它）。為了不增加上游差異，保留不動。

## 和上游行為不同的地方

- Maven（含 `mvnd` 與 wrapper）、Gradle（含 wrapper）的輸出過濾，規則見 `src/cmds/jvm/README.md`。有省略時一律附完整輸出提示：`[full output: rtk recall <hash> (N lines)]`；沒存下完整輸出時改附 `[full output not saved: recall store unavailable]`。
- hook 會改寫 `mvn`／`mvnd`（含 wrapper 與前置選項）的 `dependency:tree`、`spring-boot:run`、`spring-boot:test-run`。上游只有 `src/filters/spring-boot.toml` 會改寫裸的 `mvn spring-boot:run`，其他寫法直接通過。
- 所有 `java [JVM 選項] -jar x.jar` 都被 hook 改寫成新子命令 `rtk java`（上游只改寫檔名含 `spring` 的 jar，並套 `spring-boot.toml`）。沒有 Spring Boot log 的程式輸出逐行等於原文；`-version`、`--help`、`--debug` 等原樣通過。`mvn spring-boot:runner` 不再被改寫。
- Claude Code 的 PowerShell 工具也會被 hook 改寫，只改寫單一的 mvn／gradle／`java -jar` 命令。
- `gradlew test`／`check` 失敗而且輸出缺少訊息時，會讀 `build/test-results` 的 XML 報告補上訊息。這時節省率可能低於上游要求的 20%（實驗專案 7.7%～18.8%），上限由 never-worse 守住。這是刻意的取捨：原文本身沒有這些訊息，不補的話代理只能重跑或讀 XML。
- `rtk --version`、telemetry 和 hook 決策紀錄裡的版本號都帶 `-java.N`。
