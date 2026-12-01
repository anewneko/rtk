# jvm_lab：Java 過濾規則的真實輸出 fixture

這裡的檔案都是實驗專案 `java-fixture-lab`（套件 `com.example.lab`，可公開）實際執行 Maven／Gradle／`java -jar` 的原始輸出，用於 `src/cmds/jvm/` 各過濾器的 golden test、不變式檢查與節省率測試。

## 來源與環境

| 項目 | 版本 |
|---|---|
| Spring Boot | 3.5.16（Spring Framework 6.2.19、Tomcat 10.1.55） |
| JUnit | 5.12.2 |
| Maven | 3.10.1（wrapper 3.3.4），Surefire 3.5.6 |
| Gradle | 8.14.3（wrapper） |
| JDK | Temurin 21.0.9 |
| 平台 | Windows 11，`cmd /c "<命令> > 檔 2>&1"`（stdout＋stderr 合併，無 TTY，所以沒有 ANSI 色碼） |

實驗專案放在 repo 外的 `d:\Project\rtk-java\java-fixture-lab\`。重新產生：

```powershell
cd d:\Project\rtk-java\java-fixture-lab
.\capture.ps1 -OutDir <repo>\tests\fixtures\jvm_lab                 # 全部
.\capture.ps1 -OutDir <repo>\tests\fixtures\jvm_lab -Only mvn_test_deep_cause
```

## 擷取規則

- **檔名**：`<工具>_<情境>_raw.txt`，工具是 `mvn`、`gradlew` 或 `java_jar`；超過 200 KB 的檔案以 gzip 存成 `*_raw.txt.gz`。
- **語系**：以 `MAVEN_OPTS` 與 `gradle.properties` 固定為英文＋UTF-8。本機預設語系 zh-TW（MS950）實測輸出也是英文，因為 JDK 沒有 javac 的 zh_TW 翻譯。
- **暖身**：擷取前先跑一次不擷取的建置，所以 fixture 裡沒有下載進度行。Gradle daemon 已啟動，所以沒有 `Starting a Gradle Daemon`。
- **Gradle 測試**：每個情境前先跑不擷取的 `cleanTest`，否則成功的測試會被判定為 UP-TO-DATE。
- **去識別化**：使用者家目錄改成 `C:\Users\dev`，使用者名稱改成 `dev`，電腦名稱改成 `LAB-HOST`（逐位元組取代）。專案路徑保留原樣，所以 2026-12-01 之前擷取的 fixture 是舊路徑 `D:\Project\Proposals\java-fixture-lab`（資料夾後來改名為 `d:\Project\rtk-java`），測試要比對的是 fixture 內容本身，不必改。
- **每次重跑都會不同的部分**：時間戳、PID、執行時間、`server.port=0` 隨機分配的連接埠。測試請勿比對這些值。

## 情境

| Fixture | 命令 | 結束碼 | 位元組 | 行數 | 內容 | 缺口 |
|---|---|---|---|---|---|---|
| `mvn_test_pass_raw.txt` | `mvnw.cmd test -Dtest=LabApplicationTests,GreetingControllerTest,PriceCalculatorTest,OrderServiceTest` | 0 | 5684 | 81 | 全部成功，含 2 個 `@SpringBootTest` 類別（banner 與啟動 log） | G9 |
| `mvn_test_single_fail_raw.txt` | `mvnw.cmd test -Dtest=PriceRoundingTest` | 1 | 3847 | 66 | 3 個測試中 1 個失敗，`org.opentest4j.AssertionFailedError` 帶自訂訊息 | — |
| `mvn_test_multi_fail_raw.txt` | `mvnw.cmd test -Dtest=InventoryTest,SkuParserTest,ShippingPlannerTest` | 1 | 5574 | 89 | 3 個類別失敗：斷言失敗、helpful NPE、使用者程式丟出的 `IllegalStateException` | — |
| `mvn_test_deep_cause_raw.txt` | `mvnw.cmd test -Dtest=DeepCauseTest` | 1 | 4204 | 76 | 5 層 `Caused by:` 鏈（見下方），最底層是使用者例外 | — |
| `mvn_test_springboot_fail_raw.txt` | `mvnw.cmd test -Dtest=GreetingRegressionTest,BrokenInitContextTest` | 1 | 114864 | 1439 | `@SpringBootTest`：一個 context 成功但斷言失敗；一個 context 載入失敗（鏈底為 `LabConfigException`），附完整啟動 log 與 CONDITIONS EVALUATION REPORT | G3、G4、G13 |
| `mvn_test_startup_fail_raw.txt` | `mvnw.cmd test -Dtest=MissingBeanStartupTest` | 1 | 90039 | 1221 | 測試內的 `APPLICATION FAILED TO START`（缺少 bean），附 CONDITIONS EVALUATION REPORT | G3、G4、G13 |
| `mvn_test_all_raw.txt.gz` | `mvnw.cmd test` | 1 | 209883 | 2707 | 所有測試類別一起跑 | G3、G4、G13 |
| `mvn_compile_error_raw.txt` | `mvnw.cmd compile` | 1 | 3592 | 50 | 4 個 javac 錯誤（cannot find symbol ×2、incompatible types ×2） | — |
| `mvn_dependency_tree_raw.txt` | `mvnw.cmd dependency:tree` | 0 | 5871 | 88 | 預設輸出 | G6 |
| `mvn_dependency_tree_verbose_raw.txt` | `mvnw.cmd dependency:tree -Dverbose` | 0 | 14192 | 141 | 含 `omitted for duplicate` 與一行 `omitted for conflict`（`error_prone_annotations`：guava 33.0.0 與 caffeine 版本不同） | G6 |
| `mvn_spring_boot_run_ok_raw.txt` | `mvnw.cmd spring-boot:run -Dspring-boot.run.profiles=oneshot` | 0 | 4233 | 58 | 完整啟動（banner、Tomcat、`Started …`）、一行 WARN，然後正常結束 | G7 |
| `mvn_spring_boot_run_fail_raw.txt` | `mvnw.cmd spring-boot:run -Dspring-boot.run.profiles=broken` | 1 | 5254 | 78 | `APPLICATION FAILED TO START` → `Description:` → `Action:` | G7 |
| `gradlew_test_pass_raw.txt` | `gradlew.bat test --tests com.example.lab.pass.*` | 0 | 421 | 11 | 全部成功（Gradle 預設不印測試細節） | G11 |
| `gradlew_test_single_fail_raw.txt` | `gradlew.bat test --tests com.example.lab.fail.single.*` | 1 | 733 | 25 | 只有 `AssertionFailedError at PriceRoundingTest.java:20`，沒有斷言訊息 | G8、G11（改判測試模式後 G10） |
| `gradlew_test_multi_fail_raw.txt` | `gradlew.bat test --tests com.example.lab.fail.multi.*` | 1 | 945 | 31 | 3 個類別失敗 | G8、G11（改判後 G10） |
| `gradlew_test_deep_cause_raw.txt` | `gradlew.bat test --tests com.example.lab.fail.cause.*` | 1 | 1071 | 29 | 5 層鏈，每層只有類型與位置，沒有訊息 | G8、G11（改判後 G10） |
| `gradlew_test_springboot_fail_raw.txt` | `gradlew.bat test --tests com.example.lab.fail.context.*` | 1 | 1438 | 36 | 同 Maven 的 springboot_fail，預設輸出 | G8、G11（改判後 G1） |
| `gradlew_test_startup_fail_raw.txt` | `gradlew.bat test --tests com.example.lab.fail.startup.*` | 1 | 992 | 27 | 同 Maven 的 startup_fail，預設輸出 | G8、G11（改判後 G1） |
| `gradlew_test_all_raw.txt` | `gradlew.bat test` | 1 | 2742 | 60 | 所有測試類別 | G1、G8、G10、G13 |
| `gradlew_test_pass_testlogging_raw.txt` | `gradlew.bat test -PlabTestLogging --tests com.example.lab.pass.*` | 0 | 4877 | 81 | 開啟 testLogging（見下方）的全部成功 | G11（改判後 G9） |
| `gradlew_test_single_fail_testlogging_raw.txt` | `gradlew.bat test -PlabTestLogging --tests com.example.lab.fail.single.*` | 1 | 1985 | 43 | 開啟 testLogging | G11（改判後 G10） |
| `gradlew_test_multi_fail_testlogging_raw.txt` | `gradlew.bat test -PlabTestLogging --tests com.example.lab.fail.multi.*` | 1 | 2630 | 55 | 開啟 testLogging | G11（改判後 G10） |
| `gradlew_test_deep_cause_testlogging_raw.txt` | `gradlew.bat test -PlabTestLogging --tests com.example.lab.fail.cause.*` | 1 | 2651 | 58 | 開啟 testLogging，完整 stack | G11（改判後 G10） |
| `gradlew_test_springboot_fail_testlogging_raw.txt` | `gradlew.bat test -PlabTestLogging --tests com.example.lab.fail.context.*` | 1 | 118609 | 1453 | 開啟 testLogging，含完整 Spring 啟動 log | G11（改判後 G1） |
| `gradlew_test_startup_fail_testlogging_raw.txt` | `gradlew.bat test -PlabTestLogging --tests com.example.lab.fail.startup.*` | 1 | 91958 | 1218 | 開啟 testLogging，含 `APPLICATION FAILED TO START` | G11（改判後 G1、G5） |
| `gradlew_test_all_testlogging_raw.txt.gz` | `gradlew.bat test -PlabTestLogging` | 1 | 214830 | 2740 | 開啟 testLogging，所有測試類別 | G1、G5、G10、G13 |
| `gradlew_compile_error_raw.txt` | `gradlew.bat build` | 1 | 2288 | 51 | 同 Maven 的 4 個 javac 錯誤 | G12 |
| `gradlew_dependencies_raw.txt` | `gradlew.bat dependencies --configuration runtimeClasspath` | 0 | 6304 | 99 | 含 `->` 版本衝突與 `(*)` | G11 |
| `gradlew_bootrun_ok_raw.txt` | `gradlew.bat bootRun --args=--spring.profiles.active=oneshot` | 0 | 2625 | 31 | 同 Maven 的 spring_boot_run_ok | G7 |
| `gradlew_bootrun_fail_raw.txt` | `gradlew.bat bootRun --args=--spring.profiles.active=broken` | 1 | 3720 | 58 | 同 Maven 的 spring_boot_run_fail | G7 |
| `java_jar_ok_raw.txt` | `java -jar target\lab-0.0.1-SNAPSHOT.jar --spring.profiles.active=oneshot` | 0 | 2415 | 22 | 同 Maven 的 spring_boot_run_ok，只有應用程式的輸出 | G7 |
| `java_jar_fail_raw.txt` | `java -jar target\lab-0.0.1-SNAPSHOT.jar --spring.profiles.active=broken` | 1 | 3140 | 37 | `APPLICATION FAILED TO START` → `Description:` → `Action:` | G5、G7 |
| `java_jar_init_fail_raw.txt` | `java -jar target\lab-0.0.1-SNAPSHOT.jar --spring.profiles.active=broken-init` | 1 | 9444 | 74 | `Application run failed` 與完整 stack，4 層鏈底為 `LabConfigException` | G2、G7 |

位元組與行數都是 gzip 前的原始大小。換行符號是 CRLF 與 LF 混用（大多數行是 CRLF，但 Spring Boot banner 等少數行只有 LF），這是 Windows 上的實際輸出；`.gitattributes` 的 `tests/fixtures/** -text` 會保留原始位元組。

**`java -jar`**（WP-5J）：2026-12-01 擷取。jar 是 `mvnw.cmd package -DskipTests` 產生的預設檔名（`capture.ps1` 選到 `java_jar_*` 時會先打包，不擷取）；`java` 取自 `-JavaHome` 的 `bin`。

**Gradle XML 測試報告**（WP-5G，G8）：`gradle_test_results/<single|multi|cause|context|startup>/TEST-*.xml` 共 8 個，是 `gradlew.bat test --tests com.example.lab.fail.<情境>.*` 寫出的 `build/test-results/test/TEST-*.xml`，2026-12-01 重跑擷取（每個先 `cleanTest`），去識別化規則同上。XML 是 LF 換行。`context` 的兩個檔含完整 Spring 啟動 log（`<system-out>`），約 110 KB。`capture.ps1` 不會產生這些檔，要手動從實驗專案的 `build/test-results/test/` 複製再去識別化。

「缺口」欄是 WP-1B 以 v1.2.1 的 rtk 實際執行同一命令所重現的缺口，編號見提案第 3 節（G11～G13 為 WP-1B 新發現）；「—」表示過濾結果沒有缺口。v1.2.1 的 Gradle 處理器會把 `--tests` 的值當成 task 名稱，所以帶 `--tests com.example.lab…*` 的命令完全不過濾（G11）；「改判後」是把值改成 `…*Test`、讓它進入測試過濾器時觀察到的缺口。

### 實驗專案的關鍵設計

- **多層例外鏈**（`DeepCauseTest`）：`OrderProcessingException` → `IllegalStateException` → `UncheckedIOException` → `IOException` → `LabDataException`。頭尾兩層是 `com.example.lab` 的使用者例外。
- **Spring context 失敗**（`BrokenInitContextTest`，profile `broken-init`）：`@Bean` 方法丟出 `IllegalStateException`，cause 為使用者例外 `LabConfigException`，外面再包 Spring 的 `BeanCreationException` 等。
- **缺少 bean**（profile `broken`）：`ReportScheduler` 需要沒有實作的 `ReportSink`，觸發 Spring 的 FailureAnalyzer。
- **Gradle `-PlabTestLogging`**：`events 'passed', 'skipped', 'failed'`、`exceptionFormat 'full'`、`showStandardStreams = true`。
- **編譯錯誤**：`capture.ps1` 執行時暫時把 `lab-extras/compile-error/OrderSummary.java` 複製進 `src/main/java`，結束後刪除。
