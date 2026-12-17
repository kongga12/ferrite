//! 실제 테스트 도구(Maven·Gradle·pytest·Go·CTest)를 돌려 보고서를 읽고, 실패 스택의 줄을 프로젝트에서
//! 찾고, 실패한 것만 다시 돌린다. 정적 분석기(SpotBugs·PMD·Semgrep·clang)가 낸 SARIF와 빌드 도구가 푼 의존성
//! 나무도 읽는다. 도구가 필요하고 Maven·Gradle은 의존성을 받으므로 기본으로는 돌지 않는다. CI의 3개 OS
//! 전체 작업이 `--ignored`로 돌린다. 도구가 없으면 로컬에서는 건너뛰고 CI에서는 실패한다.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use ferrite_core::test_report::{self, Case, Outcome, Tool};

fn temp_dir(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("ferrite-test-tools-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 셸로 명령 줄을 돌려 (성공했는지, 표준 출력)을 돌려준다(테스트 창과 같은 셸).
fn run(dir: &Path, line: &str) -> (bool, String) {
    run_env(dir, line, &[])
}

fn run_env(dir: &Path, line: &str, env: &[(&str, &str)]) -> (bool, String) {
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        let mut command = Command::new("cmd.exe");
        command
            .args(["/d", "/s", "/c"])
            .raw_arg(format!("\"{line}\""));
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut command = Command::new("sh");
        command.args(["-c", line]);
        command
    };
    let output = command
        .current_dir(dir)
        .envs(env.iter().copied())
        .output()
        .unwrap();
    eprintln!("> {line}\n{}", String::from_utf8_lossy(&output.stderr));
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

/// 도구가 있는지. 없으면 로컬은 건너뛰고(false) CI는 실패한다.
fn require(line: &str) -> bool {
    let found = run(&std::env::temp_dir(), line).0;
    if !found {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI에는 `{line}`이 돼야 합니다"
        );
        eprintln!("`{line}`이 안 돼 건너뜁니다");
    }
    found
}

fn junit(tool: Tool, root: &Path, report: &Path, since: SystemTime) -> Vec<Case> {
    let files = test_report::report_files(tool, root, report, since);
    assert!(!files.is_empty(), "보고서가 없음");
    files
        .iter()
        .flat_map(|f| test_report::read_report(f).unwrap())
        .collect()
}

fn outcomes(cases: &[Case]) -> Vec<(String, Outcome)> {
    let mut found: Vec<(String, Outcome)> =
        cases.iter().map(|c| (c.name.clone(), c.outcome)).collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

/// 실패한 테스트의 먼저 갈 줄(파일, 줄).
fn test_line(root: &Path, dir: &Path, case: &Case) -> (PathBuf, u32) {
    let frames = test_report::frames(case);
    let frame = &frames[test_report::test_frame(case, &frames).expect("테스트 프레임")];
    (
        test_report::resolve(root, dir, frame).expect("프로젝트의 파일"),
        frame.line,
    )
}

fn failed(cases: &[Case]) -> Vec<&Case> {
    cases
        .iter()
        .filter(|c| c.outcome == Outcome::Failed)
        .collect()
}

#[test]
#[ignore = "Maven으로 JUnit 5 테스트를 돌린다(의존성을 받는다). Java 17 이상과 mvn이 필요하다"]
fn maven_surefire_보고서와_실패만_다시() {
    if !require("mvn -v") {
        return;
    }
    let root = temp_dir("maven");
    let java = root.join("src/test/java/com/example/board");
    std::fs::create_dir_all(&java).unwrap();
    std::fs::write(
        root.join("pom.xml"),
        r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>com.example</groupId>
  <artifactId>board</artifactId>
  <version>1.0</version>
  <properties>
    <maven.compiler.release>17</maven.compiler.release>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
  </properties>
  <dependencies>
    <dependency>
      <groupId>org.junit.jupiter</groupId>
      <artifactId>junit-jupiter</artifactId>
      <version>5.12.2</version>
      <scope>test</scope>
    </dependency>
  </dependencies>
  <build>
    <plugins>
      <plugin>
        <artifactId>maven-surefire-plugin</artifactId>
        <version>3.5.4</version>
      </plugin>
    </plugins>
  </build>
</project>
"#,
    )
    .unwrap();
    std::fs::write(
        java.join("CalcTest.java"),
        "package com.example.board;\n\nimport static org.junit.jupiter.api.Assertions.assertEquals;\n\nimport org.junit.jupiter.api.Disabled;\nimport org.junit.jupiter.api.Test;\n\nclass CalcTest {\n    @Test\n    void adds() {\n        assertEquals(3, 1 + 2);\n    }\n\n    @Test\n    void addsWrong() {\n        assertEquals(4, 1 + 2, \"더하기\");\n    }\n\n    @Test\n    void throwsError() {\n        throw new IllegalStateException(\"게시판 오류\");\n    }\n\n    @Disabled(\"나중에\")\n    @Test\n    void skipped() {\n    }\n}\n",
    )
    .unwrap();
    let report = root.join("reports");
    let command = "mvn -B -q test";
    let since = SystemTime::now();
    let (ok, _) = run(
        &root,
        &test_report::with_report(Tool::Maven, command, &report),
    );
    assert!(
        ok,
        "테스트 실패로는 빌드를 멈추지 않는다(결과는 보고서로 가린다)"
    );
    let cases = junit(Tool::Maven, &root, &report, since);
    assert_eq!(
        outcomes(&cases),
        [
            ("adds".to_owned(), Outcome::Passed),
            ("addsWrong".to_owned(), Outcome::Failed),
            ("skipped".to_owned(), Outcome::Skipped),
            ("throwsError".to_owned(), Outcome::Failed),
        ]
    );
    let wrong = cases.iter().find(|c| c.name == "addsWrong").unwrap();
    assert_eq!(
        test_line(&root, &root, wrong),
        (java.join("CalcTest.java"), 16)
    );

    let since = SystemTime::now();
    let rerun = test_report::rerun(Tool::Maven, command, &failed(&cases)).unwrap();
    run(&root, &rerun);
    let again = junit(Tool::Maven, &root, &report, since);
    assert_eq!(
        outcomes(&again),
        [
            ("addsWrong".to_owned(), Outcome::Failed),
            ("throwsError".to_owned(), Outcome::Failed),
        ],
        "실패한 것만 다시"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Maven으로 다중 모듈의 JUnit 5 테스트를 돌린다(의존성을 받는다). Java 17 이상과 mvn이 필요하다"]
fn maven_다중_모듈의_테스트를_모두_돌리고_실패만_다시() {
    if !require("mvn -v") {
        return;
    }
    // common이 실패해도 그것에 기대는 web과 상관없는 batch의 테스트까지 돈다.
    let root = temp_dir("maven-modules");
    let pom = |body: &str| {
        format!(
            "<project xmlns=\"http://maven.apache.org/POM/4.0.0\">\n  <modelVersion>4.0.0</modelVersion>\n{body}</project>\n"
        )
    };
    std::fs::write(
        root.join("pom.xml"),
        pom(r#"  <groupId>com.example</groupId>
  <artifactId>board-parent</artifactId>
  <version>1.0</version>
  <packaging>pom</packaging>
  <modules>
    <module>common</module>
    <module>web</module>
    <module>batch</module>
  </modules>
  <properties>
    <maven.compiler.release>17</maven.compiler.release>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
  </properties>
  <dependencies>
    <dependency>
      <groupId>org.junit.jupiter</groupId>
      <artifactId>junit-jupiter</artifactId>
      <version>5.12.2</version>
      <scope>test</scope>
    </dependency>
  </dependencies>
  <build>
    <plugins>
      <plugin>
        <artifactId>maven-surefire-plugin</artifactId>
        <version>3.5.4</version>
      </plugin>
    </plugins>
  </build>
"#),
    )
    .unwrap();
    let module = |name: &str, deps: &str, class: &str, tests: &str| {
        std::fs::create_dir_all(root.join(name)).unwrap();
        std::fs::write(
            root.join(name).join("pom.xml"),
            pom(&format!("  <parent>\n    <groupId>com.example</groupId>\n    <artifactId>board-parent</artifactId>\n    <version>1.0</version>\n  </parent>\n  <artifactId>{name}</artifactId>\n  <dependencies>{deps}</dependencies>\n")),
        )
        .unwrap();
        let java = root.join(name).join("src/test/java/com/example").join(name);
        std::fs::create_dir_all(&java).unwrap();
        std::fs::write(
            java.join(format!("{class}.java")),
            format!("package com.example.{name};\n\nimport static org.junit.jupiter.api.Assertions.assertEquals;\n\nimport org.junit.jupiter.api.Test;\n\nclass {class} {{\n{tests}}}\n"),
        )
        .unwrap();
        java.join(format!("{class}.java"))
    };
    let text = module(
        "common",
        "",
        "TextTest",
        "    @Test\n    void trims() {\n        assertEquals(\"a\", \" a \".trim());\n    }\n\n    @Test\n    void joinsWrong() {\n        assertEquals(\"가나\", \"가\" + \"다\", \"잇기\");\n    }\n",
    );
    module(
        "web",
        "<dependency><groupId>com.example</groupId><artifactId>common</artifactId><version>1.0</version></dependency>",
        "PageTest",
        "    @Test\n    void pages() {\n        assertEquals(2, 11 / 10 + 1);\n    }\n",
    );
    let job = module(
        "batch",
        "",
        "JobTest",
        "    @Test\n    void runs() {\n        assertEquals(1, 1);\n    }\n\n    @Test\n    void countsWrong() {\n        assertEquals(3, 1 + 1, \"세기\");\n    }\n",
    );
    let report = root.join("reports");
    let command = "mvn -B -q test";
    let since = SystemTime::now();
    let (ok, _) = run(
        &root,
        &test_report::with_report(Tool::Maven, command, &report),
    );
    assert!(ok, "테스트 실패로는 빌드를 멈추지 않는다");
    let cases = junit(Tool::Maven, &root, &report, since);
    assert_eq!(
        outcomes(&cases),
        [
            ("countsWrong".to_owned(), Outcome::Failed),
            ("joinsWrong".to_owned(), Outcome::Failed),
            ("pages".to_owned(), Outcome::Passed),
            ("runs".to_owned(), Outcome::Passed),
            ("trims".to_owned(), Outcome::Passed),
        ]
    );
    let line = |name: &str| test_line(&root, &root, cases.iter().find(|c| c.name == name).unwrap());
    assert_eq!(line("joinsWrong"), (text, 15));
    assert_eq!(line("countsWrong"), (job, 15));

    // 보고서는 파일 시각이 `since`보다 2초 앞까지 이번 것으로 친다(거친 파일 시스템). 다시 돌리면 web은
    // 걸러 낸 테스트가 없어 보고서를 새로 쓰지 않으므로, 바로 돌리면 첫 실행의 것이 섞인다.
    std::thread::sleep(std::time::Duration::from_secs(3));
    let since = SystemTime::now();
    let rerun = test_report::rerun(Tool::Maven, command, &failed(&cases)).unwrap();
    run(
        &root,
        &test_report::with_report(Tool::Maven, &rerun, &report),
    );
    let again = junit(Tool::Maven, &root, &report, since);
    assert_eq!(
        outcomes(&again),
        [
            ("countsWrong".to_owned(), Outcome::Failed),
            ("joinsWrong".to_owned(), Outcome::Failed),
        ],
        "두 모듈의 실패만 다시"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Maven으로 JUnit 5 단위·통합 테스트(Surefire·Failsafe)를 돌린다(의존성을 받는다). Java 17 이상과 mvn이 필요하다"]
fn maven_통합_테스트를_surefire와_failsafe가_둘_다_돌리면_둘로_읽고_실패만_다시도_둘_다_돈다() {
    if !require("mvn -v") {
        return;
    }
    // Surefire의 `<includes>`에 통합 테스트(`*IT`)를 넣고 Failsafe도 기본대로 둔다: 통합 테스트가 두 번 돈다.
    let root = temp_dir("maven-it-both");
    let java = root.join("src/test/java/com/example/board");
    std::fs::create_dir_all(&java).unwrap();
    std::fs::write(
        root.join("pom.xml"),
        r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>com.example</groupId>
  <artifactId>board</artifactId>
  <version>1.0</version>
  <properties>
    <maven.compiler.release>17</maven.compiler.release>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
  </properties>
  <dependencies>
    <dependency>
      <groupId>org.junit.jupiter</groupId>
      <artifactId>junit-jupiter</artifactId>
      <version>5.12.2</version>
      <scope>test</scope>
    </dependency>
  </dependencies>
  <build>
    <plugins>
      <plugin>
        <artifactId>maven-surefire-plugin</artifactId>
        <version>3.5.4</version>
        <configuration>
          <includes>
            <include>**/*Test.java</include>
            <include>**/*IT.java</include>
          </includes>
        </configuration>
      </plugin>
      <plugin>
        <artifactId>maven-failsafe-plugin</artifactId>
        <version>3.5.4</version>
        <executions>
          <execution>
            <goals>
              <goal>integration-test</goal>
              <goal>verify</goal>
            </goals>
          </execution>
        </executions>
      </plugin>
    </plugins>
  </build>
</project>
"#,
    )
    .unwrap();
    for (class, ok, wrong) in [
        ("CalcTest", "adds", "addsWrong"),
        ("BoardIT", "lists", "savesWrong"),
    ] {
        std::fs::write(
            java.join(format!("{class}.java")),
            format!("package com.example.board;\n\nimport static org.junit.jupiter.api.Assertions.assertEquals;\n\nimport org.junit.jupiter.api.Test;\n\nclass {class} {{\n    @Test\n    void {ok}() {{\n        assertEquals(3, 1 + 2);\n    }}\n\n    @Test\n    void {wrong}() {{\n        assertEquals(4, 1 + 2);\n    }}\n}}\n"),
        )
        .unwrap();
    }
    let report = root.join("reports");
    let command = "mvn -B -q verify";
    let kinds = |cases: &[Case]| {
        let mut kinds: Vec<(String, Outcome, bool)> = cases
            .iter()
            .map(|c| (c.name.clone(), c.outcome, c.integration))
            .collect();
        kinds.sort_by(|a, b| (&a.0, a.2).cmp(&(&b.0, b.2)));
        kinds
    };
    let kind = |name: &str, outcome, integration| (name.to_owned(), outcome, integration);
    let since = SystemTime::now();
    let (ok, output) = run(
        &root,
        &test_report::with_report(Tool::Maven, command, &report),
    );
    assert!(ok, "{output}");
    let cases = junit(Tool::Maven, &root, &report, since);
    // 통합 테스트는 두 플러그인의 보고서에 하나씩 남아 둘로 읽는다(단위 테스트 단계에서 돈 것과 통합 테스트 단계에서 돈 것).
    assert_eq!(
        kinds(&cases),
        [
            kind("adds", Outcome::Passed, false),
            kind("addsWrong", Outcome::Failed, false),
            kind("lists", Outcome::Passed, false),
            kind("lists", Outcome::Passed, true),
            kind("savesWrong", Outcome::Failed, false),
            kind("savesWrong", Outcome::Failed, true),
        ]
    );
    // 실패만 다시: 실패한 넷(통합 테스트는 두 번)을 다시 돌리면 두 플러그인이 각자 그것만 돌린다.
    std::thread::sleep(std::time::Duration::from_secs(3));
    let since = SystemTime::now();
    let line = test_report::rerun(Tool::Maven, command, &failed(&cases)).unwrap();
    let (ok, output) = run(
        &root,
        &test_report::with_report(Tool::Maven, &line, &report),
    );
    assert!(ok, "{line}\n{output}");
    assert_eq!(
        kinds(&junit(Tool::Maven, &root, &report, since)),
        [
            kind("addsWrong", Outcome::Failed, false),
            kind("savesWrong", Outcome::Failed, false),
            kind("savesWrong", Outcome::Failed, true),
        ],
        "{line}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Maven으로 TestNG 단위·통합 테스트(Surefire·Failsafe)를 돌린다(의존성을 받는다). Java 17 이상과 mvn이 필요하다"]
fn maven_testng_테스트도_한_번씩_읽고_실패만_다시() {
    if !require("mvn -v") {
        return;
    }
    // Surefire·Failsafe가 TestNG를 돌리면 JUnit 꼴 보고서(`TEST-*.xml`) 말고도 TestNG의 보고서
    // (`testng-results.xml`, `junitreports/TEST-*.xml` 등)를 같은 폴더에 남긴다.
    let root = temp_dir("maven-testng");
    let java = root.join("src/test/java/com/example/board");
    std::fs::create_dir_all(&java).unwrap();
    std::fs::write(
        root.join("pom.xml"),
        r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>com.example</groupId>
  <artifactId>board</artifactId>
  <version>1.0</version>
  <properties>
    <maven.compiler.release>17</maven.compiler.release>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
  </properties>
  <dependencies>
    <dependency>
      <groupId>org.testng</groupId>
      <artifactId>testng</artifactId>
      <version>7.10.2</version>
      <scope>test</scope>
    </dependency>
  </dependencies>
  <build>
    <plugins>
      <plugin>
        <artifactId>maven-surefire-plugin</artifactId>
        <version>3.5.4</version>
      </plugin>
      <plugin>
        <artifactId>maven-failsafe-plugin</artifactId>
        <version>3.5.4</version>
        <executions>
          <execution>
            <goals>
              <goal>integration-test</goal>
              <goal>verify</goal>
            </goals>
          </execution>
        </executions>
      </plugin>
    </plugins>
  </build>
</project>
"#,
    )
    .unwrap();
    for (class, ok, wrong) in [
        ("CalcTest", "adds", "addsWrong"),
        ("BoardIT", "lists", "savesWrong"),
    ] {
        std::fs::write(
            java.join(format!("{class}.java")),
            format!("package com.example.board;\n\nimport static org.testng.Assert.assertEquals;\n\nimport org.testng.annotations.Test;\n\npublic class {class} {{\n    @Test\n    public void {ok}() {{\n        assertEquals(1 + 2, 3);\n    }}\n\n    @Test\n    public void {wrong}() {{\n        assertEquals(1 + 2, 4);\n    }}\n}}\n"),
        )
        .unwrap();
    }
    let report = root.join("reports");
    let command = "mvn -B -q verify";
    let kinds = |cases: &[Case]| {
        let mut kinds: Vec<(String, Outcome, bool)> = cases
            .iter()
            .map(|c| (c.name.clone(), c.outcome, c.integration))
            .collect();
        kinds.sort_by(|a, b| a.0.cmp(&b.0));
        kinds
    };
    let kind = |name: &str, outcome, integration| (name.to_owned(), outcome, integration);
    let since = SystemTime::now();
    let (ok, output) = run(
        &root,
        &test_report::with_report(Tool::Maven, command, &report),
    );
    assert!(ok, "{output}");
    let cases = junit(Tool::Maven, &root, &report, since);
    // 테스트마다 한 번씩만 읽는다(TestNG의 보고서로 겹치지 않는다).
    assert_eq!(
        kinds(&cases),
        [
            kind("adds", Outcome::Passed, false),
            kind("addsWrong", Outcome::Failed, false),
            kind("lists", Outcome::Passed, true),
            kind("savesWrong", Outcome::Failed, true),
        ]
    );
    // TestNG의 실패 스택에서도 테스트 줄(`assertEquals`, 15줄)로 간다.
    let saves = cases.iter().find(|c| c.name == "savesWrong").unwrap();
    assert_eq!(
        test_line(&root, &root, saves),
        (java.join("BoardIT.java"), 15)
    );
    // 실패만 다시: TestNG도 `-Dtest`·`-Dit.test`의 `클래스#메서드`로 거른다.
    std::thread::sleep(std::time::Duration::from_secs(3));
    let since = SystemTime::now();
    let line = test_report::rerun(Tool::Maven, command, &failed(&cases)).unwrap();
    let (ok, output) = run(
        &root,
        &test_report::with_report(Tool::Maven, &line, &report),
    );
    assert!(ok, "{line}\n{output}");
    assert_eq!(
        kinds(&junit(Tool::Maven, &root, &report, since)),
        [
            kind("addsWrong", Outcome::Failed, false),
            kind("savesWrong", Outcome::Failed, true),
        ],
        "{line}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// TestNG 매개변수 테스트(`@DataProvider`, 두 줄 중 둘째가 틀림)와 그냥 실패하는 테스트. 테스트 줄은 16·21줄.
fn write_testng_data_provider(java: &Path) {
    std::fs::create_dir_all(java).unwrap();
    std::fs::write(
        java.join("CalcTest.java"),
        "package com.example.board;\n\nimport static org.testng.Assert.assertEquals;\n\nimport org.testng.annotations.DataProvider;\nimport org.testng.annotations.Test;\n\npublic class CalcTest {\n    @DataProvider\n    public Object[][] sums() {\n        return new Object[][] {{1, 2, 3}, {2, 2, 5}};\n    }\n\n    @Test(dataProvider = \"sums\")\n    public void adds(int a, int b, int sum) {\n        assertEquals(a + b, sum);\n    }\n\n    @Test\n    public void subtractsWrong() {\n        assertEquals(3 - 1, 1);\n    }\n}\n",
    )
    .unwrap();
}

/// TestNG 매개변수 테스트를 돌려 읽고, 줄을 찾고, 실패만 다시 돌린다. 도구마다 매개변수 줄의 이름 꼴만 다르다.
fn check_testng_data_provider(
    tool: Tool,
    root: &Path,
    report: &Path,
    command: &str,
    rows: [&str; 2],
) {
    let java = root.join(match tool {
        Tool::Gradle => "app/src/test/java/com/example/board",
        _ => "src/test/java/com/example/board",
    });
    write_testng_data_provider(&java);
    let run_tool = |line: &str| {
        let since = SystemTime::now();
        run(root, &test_report::with_report(tool, line, report));
        outcomes(&test_report::dedup(junit(tool, root, report, since)))
    };
    let all = |first| {
        vec![
            (rows[0].to_owned(), first),
            (rows[1].to_owned(), Outcome::Failed),
            ("subtractsWrong".to_owned(), Outcome::Failed),
        ]
    };
    // 매개변수 줄마다 이름이 달라 `dedup`이 하나로 모으지 않는다.
    let since = SystemTime::now();
    run(root, &test_report::with_report(tool, command, report));
    let cases = junit(tool, root, report, since);
    assert_eq!(
        outcomes(&test_report::dedup(cases.clone())),
        all(Outcome::Passed)
    );
    let row = cases.iter().find(|c| c.name == rows[1]).unwrap();
    assert_eq!(test_line(root, root, row), (java.join("CalcTest.java"), 16));
    // 실패만 다시: 매개변수 줄 하나만 고를 수는 없어 그 메서드(`adds`)의 줄을 모두 돈다.
    std::thread::sleep(std::time::Duration::from_secs(3));
    let line = test_report::rerun(tool, command, &failed(&cases)).unwrap();
    assert_eq!(run_tool(&line), all(Outcome::Passed), "{line}");
}

#[test]
#[ignore = "Maven으로 TestNG 매개변수 테스트를 돌린다(의존성을 받는다). Java 17 이상과 mvn이 필요하다"]
fn maven_testng_매개변수_테스트를_줄마다_읽고_실패만_다시() {
    if !require("mvn -v") {
        return;
    }
    let root = temp_dir("maven-testng-data-provider");
    std::fs::write(
        root.join("pom.xml"),
        r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>com.example</groupId>
  <artifactId>board</artifactId>
  <version>1.0</version>
  <properties>
    <maven.compiler.release>17</maven.compiler.release>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
  </properties>
  <dependencies>
    <dependency>
      <groupId>org.testng</groupId>
      <artifactId>testng</artifactId>
      <version>7.10.2</version>
      <scope>test</scope>
    </dependency>
  </dependencies>
  <build>
    <plugins>
      <plugin>
        <artifactId>maven-surefire-plugin</artifactId>
        <version>3.5.4</version>
      </plugin>
    </plugins>
  </build>
</project>
"#,
    )
    .unwrap();
    // Surefire는 값을 먼저, 줄 번호(1부터)를 뒤에 적는다.
    check_testng_data_provider(
        Tool::Maven,
        &root,
        &root.join("reports"),
        "mvn -B -q test",
        ["adds[1, 2, 3](1)", "adds[2, 2, 5](2)"],
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// TestNG 묶음 파일(`src/test/resources/testng.xml`)이 고르는 두 클래스를 쓰고 돌려 읽고, 줄을 찾고, 실패만
/// 다시 돌린다. `root`는 명령을 돌리는 폴더, `project`는 테스트가 든 (하위) 프로젝트 폴더.
fn check_testng_xml(tool: Tool, root: &Path, project: &Path, report: &Path, command: &str) {
    let java = project.join("src/test/java/com/example/board");
    std::fs::create_dir_all(&java).unwrap();
    std::fs::create_dir_all(project.join("src/test/resources")).unwrap();
    std::fs::write(
        project.join("src/test/resources/testng.xml"),
        "<!DOCTYPE suite SYSTEM \"https://testng.org/testng-1.0.dtd\">\n<suite name=\"board\">\n  <test name=\"all\">\n    <classes>\n      <class name=\"com.example.board.CalcTest\"/>\n      <class name=\"com.example.board.BoardTest\"/>\n    </classes>\n  </test>\n</suite>\n",
    )
    .unwrap();
    for (class, ok, wrong) in [
        ("CalcTest", "adds", "addsWrong"),
        ("BoardTest", "lists", "savesWrong"),
    ] {
        std::fs::write(
            java.join(format!("{class}.java")),
            format!("package com.example.board;\n\nimport static org.testng.Assert.assertEquals;\n\nimport org.testng.annotations.Test;\n\npublic class {class} {{\n    @Test\n    public void {ok}() {{\n        assertEquals(1 + 2, 3);\n    }}\n\n    @Test\n    public void {wrong}() {{\n        assertEquals(1 + 2, 4);\n    }}\n}}\n"),
        )
        .unwrap();
    }
    let run_tool = |line: &str| {
        let since = SystemTime::now();
        run(root, &test_report::with_report(tool, line, report));
        test_report::dedup(junit(tool, root, report, since))
    };
    let cases = run_tool(command);
    assert_eq!(
        suite_tests(&cases),
        [
            suite_test("BoardTest", "lists", Outcome::Passed),
            suite_test("BoardTest", "savesWrong", Outcome::Failed),
            suite_test("CalcTest", "adds", Outcome::Passed),
            suite_test("CalcTest", "addsWrong", Outcome::Failed),
        ]
    );
    let saves = cases.iter().find(|c| c.name == "savesWrong").unwrap();
    assert_eq!(
        test_line(root, root, saves),
        (java.join("BoardTest.java"), 15)
    );
    // 실패만 다시: 거르기(Maven `-Dtest`, Gradle `--tests`)가 묶음 파일보다 앞서 실패한 메서드만 돈다.
    std::thread::sleep(std::time::Duration::from_secs(3));
    let line = test_report::rerun(tool, command, &failed(&cases)).unwrap();
    assert_eq!(
        suite_tests(&run_tool(&line)),
        [
            suite_test("BoardTest", "savesWrong", Outcome::Failed),
            suite_test("CalcTest", "addsWrong", Outcome::Failed),
        ],
        "{line}"
    );
}

#[test]
#[ignore = "Maven으로 TestNG 묶음 파일(testng.xml)의 테스트를 돌린다(의존성을 받는다). Java 17 이상과 mvn이 필요하다"]
fn maven_testng_xml로_돌린_테스트를_읽고_실패만_다시() {
    if !require("mvn -v") {
        return;
    }
    // Surefire는 묶음 파일로 돌면 보고서 하나(`TEST-TestSuite.xml`)에 테스트마다 실제 클래스를 적는다. TestNG가
    // 따로 남기는 보고서(`junitreports/`, 묶음 이름 폴더)는 읽지 않는다.
    let root = temp_dir("maven-testng-xml");
    std::fs::write(
        root.join("pom.xml"),
        r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>com.example</groupId>
  <artifactId>board</artifactId>
  <version>1.0</version>
  <properties>
    <maven.compiler.release>17</maven.compiler.release>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
  </properties>
  <dependencies>
    <dependency>
      <groupId>org.testng</groupId>
      <artifactId>testng</artifactId>
      <version>7.10.2</version>
      <scope>test</scope>
    </dependency>
  </dependencies>
  <build>
    <plugins>
      <plugin>
        <artifactId>maven-surefire-plugin</artifactId>
        <version>3.5.4</version>
        <configuration>
          <suiteXmlFiles>
            <suiteXmlFile>src/test/resources/testng.xml</suiteXmlFile>
          </suiteXmlFiles>
        </configuration>
      </plugin>
    </plugins>
  </build>
</project>
"#,
    )
    .unwrap();
    check_testng_xml(
        Tool::Maven,
        &root,
        &root,
        &root.join("reports"),
        "mvn -B -q test",
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// 두 번째 메서드가 실패하는 `CalcTest`(`name`). `ok`면 통과하게 쓴다.
fn write_calc_test(java: &Path, name: &str, ok: bool) {
    std::fs::create_dir_all(java).unwrap();
    let expected = if ok { 3 } else { 4 };
    std::fs::write(
        java.join("CalcTest.java"),
        format!("package demo;\n\nimport static org.junit.jupiter.api.Assertions.assertEquals;\n\nimport org.junit.jupiter.api.Test;\n\nclass CalcTest {{\n    @Test\n    void adds() {{\n        assertEquals(3, 1 + 2);\n    }}\n\n    @Test\n    void {name}() {{\n        assertEquals({expected}, 1 + 2);\n    }}\n}}\n"),
    )
    .unwrap();
}

#[test]
#[ignore = "Maven으로 JUnit 5 테스트를 돌린다(의존성을 받는다). Java 17 이상과 mvn이 필요하다"]
fn maven_실패한_테스트의_이름을_바꾸면_실패만_다시는_아무것도_돌지_않는다() {
    if !require("mvn -v") {
        return;
    }
    let root = temp_dir("maven-renamed");
    std::fs::write(
        root.join("pom.xml"),
        r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>demo</groupId>
  <artifactId>board</artifactId>
  <version>1.0</version>
  <properties>
    <maven.compiler.release>17</maven.compiler.release>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
  </properties>
  <dependencies>
    <dependency>
      <groupId>org.junit.jupiter</groupId>
      <artifactId>junit-jupiter</artifactId>
      <version>5.12.2</version>
      <scope>test</scope>
    </dependency>
  </dependencies>
  <build>
    <plugins>
      <plugin>
        <artifactId>maven-surefire-plugin</artifactId>
        <version>3.5.4</version>
      </plugin>
    </plugins>
  </build>
</project>
"#,
    )
    .unwrap();
    let java = root.join("src/test/java/demo");
    write_calc_test(&java, "addsWrong", false);
    let report = root.join("reports");
    let command = "mvn -B -q test";
    let since = SystemTime::now();
    run(
        &root,
        &test_report::with_report(Tool::Maven, command, &report),
    );
    let cases = junit(Tool::Maven, &root, &report, since);
    // 실패한 메서드의 이름을 바꿔 고쳤다.
    write_calc_test(&java, "addsFixed", true);
    std::thread::sleep(std::time::Duration::from_secs(3));
    let since = SystemTime::now();
    let line = test_report::rerun(Tool::Maven, command, &failed(&cases)).unwrap();
    let (ok, output) = run(
        &root,
        &test_report::with_report(Tool::Maven, &line, &report),
    );
    // 아무것도 돌지 않고 0으로 끝나 보고서가 없다. 테스트 창은 전체를 다시 돌린다.
    assert!(ok, "{line}\n{output}");
    assert!(test_report::report_files(Tool::Maven, &root, &report, since).is_empty());
    let since = SystemTime::now();
    run(
        &root,
        &test_report::with_report(Tool::Maven, command, &report),
    );
    assert_eq!(
        outcomes(&junit(Tool::Maven, &root, &report, since)),
        [
            ("adds".to_owned(), Outcome::Passed),
            ("addsFixed".to_owned(), Outcome::Passed),
        ]
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// 늘 실패하는 두 번째 클래스(`MinusTest.subtractsWrong`).
fn write_minus_test(java: &Path) {
    std::fs::write(
        java.join("MinusTest.java"),
        "package demo;\n\nimport static org.junit.jupiter.api.Assertions.assertEquals;\n\nimport org.junit.jupiter.api.Test;\n\nclass MinusTest {\n    @Test\n    void subtractsWrong() {\n        assertEquals(2, 3 - 2);\n    }\n}\n",
    )
    .unwrap();
}

#[test]
#[ignore = "Maven으로 JUnit 5 테스트를 돌린다(의존성을 받는다). Java 17 이상과 mvn이 필요하다"]
fn maven_실패_둘_가운데_하나의_이름을_바꾸면_실패만_다시가_그것을_뺀다() {
    if !require("mvn -v") {
        return;
    }
    let root = temp_dir("maven-partly-renamed");
    std::fs::write(
        root.join("pom.xml"),
        r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>demo</groupId>
  <artifactId>board</artifactId>
  <version>1.0</version>
  <properties>
    <maven.compiler.release>17</maven.compiler.release>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
  </properties>
  <dependencies>
    <dependency>
      <groupId>org.junit.jupiter</groupId>
      <artifactId>junit-jupiter</artifactId>
      <version>5.12.2</version>
      <scope>test</scope>
    </dependency>
  </dependencies>
  <build>
    <plugins>
      <plugin>
        <artifactId>maven-surefire-plugin</artifactId>
        <version>3.5.4</version>
      </plugin>
    </plugins>
  </build>
</project>
"#,
    )
    .unwrap();
    let java = root.join("src/test/java/demo");
    write_calc_test(&java, "addsWrong", false);
    write_minus_test(&java);
    let report = root.join("reports");
    let command = "mvn -B -q test";
    let since = SystemTime::now();
    run(
        &root,
        &test_report::with_report(Tool::Maven, command, &report),
    );
    let mut cases = junit(Tool::Maven, &root, &report, since);
    // 실패한 `addsWrong`만 이름을 바꿔 고쳤다. `subtractsWrong`은 그대로 실패한다.
    write_calc_test(&java, "addsFixed", true);
    std::thread::sleep(std::time::Duration::from_secs(3));
    let since = SystemTime::now();
    let line = test_report::rerun(Tool::Maven, command, &failed(&cases)).unwrap();
    let (ok, output) = run(
        &root,
        &test_report::with_report(Tool::Maven, &line, &report),
    );
    assert!(ok, "{line}\n{output}");
    let found = junit(Tool::Maven, &root, &report, since);
    assert_eq!(
        outcomes(&found),
        [("subtractsWrong".to_owned(), Outcome::Failed)]
    );
    test_report::apply_rerun(Tool::Maven, Some(0), "", &mut cases, found);
    assert_eq!(
        outcomes(&cases),
        [
            ("adds".to_owned(), Outcome::Passed),
            ("subtractsWrong".to_owned(), Outcome::Failed),
        ]
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Maven으로 다중 모듈의 JUnit 5 테스트를 돌린다(의존성을 받는다). Java 17 이상과 mvn이 필요하다"]
fn maven_다중_모듈에서_한_모듈의_컴파일만_깨지면_돈_모듈의_지운_실패만_뺀다() {
    if !require("mvn -v") {
        return;
    }
    // 앱의 기본 명령처럼 `-q` 없이, `-q`로, 프로젝트의 `.mvn/maven.config`에 적은 `-q`로 돌린다(모듈별 결과를
    // `with_report`가 되살린다).
    maven_module_broken("maven-module-broken", "mvn -B test", None);
    maven_module_broken("maven-module-broken-quiet", "mvn -B -q test", None);
    maven_module_broken("maven-module-broken-config", "mvn -B test", Some("-q\n"));
}

fn maven_module_broken(name: &str, command: &str, maven_config: Option<&str>) {
    let root = temp_dir(name);
    if let Some(config) = maven_config {
        std::fs::create_dir_all(root.join(".mvn")).unwrap();
        std::fs::write(root.join(".mvn/maven.config"), config).unwrap();
    }
    let pom = |body: &str| {
        format!(
            "<project xmlns=\"http://maven.apache.org/POM/4.0.0\">\n  <modelVersion>4.0.0</modelVersion>\n{body}</project>\n"
        )
    };
    std::fs::write(
        root.join("pom.xml"),
        pom(r#"  <groupId>com.example</groupId>
  <artifactId>board-parent</artifactId>
  <version>1.0</version>
  <packaging>pom</packaging>
  <modules>
    <module>common</module>
    <module>batch</module>
  </modules>
  <properties>
    <maven.compiler.release>17</maven.compiler.release>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
  </properties>
  <dependencies>
    <dependency>
      <groupId>org.junit.jupiter</groupId>
      <artifactId>junit-jupiter</artifactId>
      <version>5.12.2</version>
      <scope>test</scope>
    </dependency>
  </dependencies>
  <build>
    <plugins>
      <plugin>
        <artifactId>maven-surefire-plugin</artifactId>
        <version>3.5.4</version>
      </plugin>
    </plugins>
  </build>
"#),
    )
    .unwrap();
    // common은 `<name>`을 두어 모듈별 결과에 그 이름이 나온다. batch는 `<artifactId>`로 나온다.
    let module = |name: &str, extra: &str, class: &str, tests: &str| {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("pom.xml"),
            pom(&format!("  <parent>\n    <groupId>com.example</groupId>\n    <artifactId>board-parent</artifactId>\n    <version>1.0</version>\n  </parent>\n  <artifactId>{name}</artifactId>\n{extra}")),
        )
        .unwrap();
        let java = dir.join("src/test/java/com/example").join(name);
        std::fs::create_dir_all(&java).unwrap();
        std::fs::write(
            java.join(format!("{class}.java")),
            format!("package com.example.{name};\n\nimport static org.junit.jupiter.api.Assertions.assertEquals;\n\nimport org.junit.jupiter.api.Test;\n\nclass {class} {{\n{tests}}}\n"),
        )
        .unwrap();
    };
    let text = |wrong: &str| {
        format!(
            "    @Test\n    void trims() {{\n        assertEquals(\"a\", \" a \".trim());\n    }}\n\n    @Test\n    void {wrong}() {{\n        assertEquals(\"가나\", \"가\" + \"다\", \"잇기\");\n    }}\n"
        )
    };
    let common_name = "  <name>Board Common</name>\n";
    module("common", common_name, "TextTest", &text("joinsWrong"));
    module(
        "batch",
        "",
        "JobTest",
        "    @Test\n    void countsWrong() {\n        assertEquals(3, 1 + 1, \"세기\");\n    }\n",
    );
    if maven_config.is_some() {
        // 설정 파일의 `-q`가 정말 모듈별 결과를 감춘다(속성 없이 돌리면 없다).
        let (_, plain) = run(&root, "mvn -B validate");
        assert!(!plain.contains("Reactor Summary"), "{plain}");
    }
    let report = root.join("reports");
    let since = SystemTime::now();
    run(
        &root,
        &test_report::with_report(Tool::Maven, command, &report),
    );
    let mut cases = junit(Tool::Maven, &root, &report, since);
    let module_of = |cases: &[Case], name: &str| {
        cases
            .iter()
            .find(|c| c.name == name)
            .and_then(|c| c.task.clone())
    };
    assert_eq!(
        module_of(&cases, "joinsWrong").as_deref(),
        Some("Board Common")
    );
    assert_eq!(module_of(&cases, "countsWrong").as_deref(), Some("batch"));

    // common의 실패는 이름을 바꿔 고쳤고, batch는 테스트 컴파일이 깨졌다. 실패만 다시는 0이 아니게 끝나고
    // 어느 모듈도 보고서를 새로 쓰지 않는다.
    module("common", common_name, "TextTest", &text("joinsFixed"));
    module(
        "batch",
        "",
        "JobTest",
        "    @Test\n    void countsWrong() {\n        깨진 줄\n    }\n",
    );
    std::thread::sleep(std::time::Duration::from_secs(3));
    let since = SystemTime::now();
    let line = test_report::rerun(Tool::Maven, command, &failed(&cases)).unwrap();
    let (ok, output) = run(
        &root,
        &test_report::with_report(Tool::Maven, &line, &report),
    );
    assert!(!ok, "batch의 컴파일이 깨져 실패한다\n{output}");
    let built = test_report::maven_built_modules(&output).expect(command);
    assert!(built.iter().any(|m| m == "Board Common"), "{built:?}");
    assert!(!built.iter().any(|m| m == "batch"), "{built:?}");
    let found = test_report::report_files(Tool::Maven, &root, &report, since)
        .iter()
        .flat_map(|f| test_report::read_report(f).unwrap())
        .collect();
    test_report::apply_rerun(Tool::Maven, Some(1), &output, &mut cases, found);
    // 돈 common의 지운 실패는 빼고, 돌지 못한 batch의 실패는 남긴다.
    assert_eq!(
        outcomes(&cases),
        [
            ("countsWrong".to_owned(), Outcome::Failed),
            ("trims".to_owned(), Outcome::Passed),
        ]
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Maven으로 JUnit 5 테스트를 돌린다(의존성을 받는다). Java 17 이상과 mvn이 필요하다"]
fn maven_에디터_커서가_든_테스트만_돌린다() {
    if !require("mvn -v") {
        return;
    }
    let root = temp_dir("maven-test-at");
    std::fs::write(
        root.join("pom.xml"),
        r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>demo</groupId>
  <artifactId>board</artifactId>
  <version>1.0</version>
  <properties>
    <maven.compiler.release>17</maven.compiler.release>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
  </properties>
  <dependencies>
    <dependency>
      <groupId>org.junit.jupiter</groupId>
      <artifactId>junit-jupiter</artifactId>
      <version>5.12.2</version>
      <scope>test</scope>
    </dependency>
  </dependencies>
  <build>
    <plugins>
      <plugin>
        <artifactId>maven-surefire-plugin</artifactId>
        <version>3.5.4</version>
      </plugin>
    </plugins>
  </build>
</project>
"#,
    )
    .unwrap();
    let java = root.join("src/test/java/demo");
    write_calc_test(&java, "addsWrong", false);
    let file = java.join("CalcTest.java");
    let text = std::fs::read_to_string(&file).unwrap();
    // 커서는 `addsWrong`의 몸 안(assertEquals 줄)에 있다.
    let line = text
        .lines()
        .position(|l| l.contains("assertEquals(4"))
        .unwrap();
    let at = ferrite_core::test_at::test_at(&file, &text, line, &root).expect("커서의 테스트");
    assert_eq!(
        (at.suite.as_str(), at.name.as_str()),
        ("demo.CalcTest", "addsWrong")
    );
    let case = Case {
        suite: at.suite,
        name: at.name,
        outcome: Outcome::Passed,
        seconds: None,
        message: None,
        detail: String::new(),
        file: None,
        line: None,
        integration: false,
        task: None,
        previous: false,
        label: None,
        suite_label: None,
    };
    let report = root.join("reports");
    let line = test_report::run_only(Tool::Maven, "mvn -B -q test", &[&case], &root).unwrap();
    let since = SystemTime::now();
    run(
        &root,
        &test_report::with_report(Tool::Maven, &line, &report),
    );
    assert_eq!(
        outcomes(&junit(Tool::Maven, &root, &report, since)),
        [("addsWrong".to_owned(), Outcome::Failed)],
        "커서의 테스트만 돈다({line})"
    );
    // 커서가 클래스 줄(메서드 밖)이면 그 클래스 전체가 돈다.
    let class_line = text
        .lines()
        .position(|l| l.contains("class CalcTest"))
        .unwrap();
    let at = ferrite_core::test_at::test_at(&file, &text, class_line, &root).expect("클래스");
    assert_eq!((at.suite.as_str(), at.name.as_str()), ("demo.CalcTest", ""));
    let whole = Case {
        name: String::new(),
        ..case
    };
    let line = test_report::run_only(Tool::Maven, "mvn -B -q test", &[&whole], &root).unwrap();
    std::thread::sleep(std::time::Duration::from_secs(2));
    let since = SystemTime::now();
    run(
        &root,
        &test_report::with_report(Tool::Maven, &line, &report),
    );
    assert_eq!(
        outcomes(&junit(Tool::Maven, &root, &report, since)),
        [
            ("adds".to_owned(), Outcome::Passed),
            ("addsWrong".to_owned(), Outcome::Failed),
        ],
        "클래스 전체가 돈다({line})"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Maven으로 JUnit 4 Suite로 묶은 테스트를 돌린다(의존성을 받는다). Java 17 이상과 mvn이 필요하다"]
fn maven_junit4_suite로_묶어_돌려도_실제_클래스로_읽고_실패만_다시() {
    if !require("mvn -v") {
        return;
    }
    // 오래된 프로젝트에 흔한 JUnit 4 묶음: `AllTests`가 `@RunWith(Suite.class)`로 클래스들을 묶고, pom은 그 묶음만
    // 돌린다(`<includes>`). 보고서 파일은 묶음 이름(`TEST-…AllTests.xml`)이지만 테스트마다 실제 클래스를 적는다.
    let root = temp_dir("maven-junit4-suite");
    let java = root.join("src/test/java/com/example/board");
    std::fs::create_dir_all(&java).unwrap();
    let pom = |configuration: &str| {
        format!(
            r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>com.example</groupId>
  <artifactId>board</artifactId>
  <version>1.0</version>
  <properties>
    <maven.compiler.release>17</maven.compiler.release>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
  </properties>
  <dependencies>
    <dependency>
      <groupId>junit</groupId>
      <artifactId>junit</artifactId>
      <version>4.13.2</version>
      <scope>test</scope>
    </dependency>
  </dependencies>
  <build>
    <plugins>
      <plugin>
        <artifactId>maven-surefire-plugin</artifactId>
        <version>3.5.4</version>{configuration}
      </plugin>
    </plugins>
  </build>
</project>
"#
        )
    };
    std::fs::write(
        root.join("pom.xml"),
        pom("
        <configuration>
          <includes>
            <include>**/AllTests.java</include>
          </includes>
        </configuration>"),
    )
    .unwrap();
    std::fs::write(
        java.join("AllTests.java"),
        "package com.example.board;\n\nimport org.junit.runner.RunWith;\nimport org.junit.runners.Suite;\n\n@RunWith(Suite.class)\n@Suite.SuiteClasses({CalcTest.class, BoardTest.class})\npublic class AllTests {\n}\n",
    )
    .unwrap();
    for (class, ok, wrong) in [
        ("CalcTest", "adds", "addsWrong"),
        ("BoardTest", "lists", "savesWrong"),
    ] {
        std::fs::write(
            java.join(format!("{class}.java")),
            format!("package com.example.board;\n\nimport static org.junit.Assert.assertEquals;\n\nimport org.junit.Test;\n\npublic class {class} {{\n    @Test\n    public void {ok}() {{\n        assertEquals(3, 1 + 2);\n    }}\n\n    @Test\n    public void {wrong}() {{\n        assertEquals(4, 1 + 2);\n    }}\n}}\n"),
        )
        .unwrap();
    }
    let report = root.join("reports");
    let command = "mvn -B -q test";
    let tests = |cases: &[Case]| {
        let mut tests: Vec<(String, String, Outcome)> = cases
            .iter()
            .map(|c| (c.suite.clone(), c.name.clone(), c.outcome))
            .collect();
        tests.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        tests
    };
    let test = |class: &str, name: &str, outcome| {
        (
            format!("com.example.board.{class}"),
            name.to_owned(),
            outcome,
        )
    };
    let all = [
        test("BoardTest", "lists", Outcome::Passed),
        test("BoardTest", "savesWrong", Outcome::Failed),
        test("CalcTest", "adds", Outcome::Passed),
        test("CalcTest", "addsWrong", Outcome::Failed),
    ];
    // 실패가 있어 mvn은 실패로 끝난다.
    let run_maven = |line: &str| {
        let since = SystemTime::now();
        run(&root, &test_report::with_report(Tool::Maven, line, &report));
        junit(Tool::Maven, &root, &report, since)
    };
    let cases = run_maven(command);
    // 묶음 이름이 아니라 실제 클래스로 읽는다.
    assert_eq!(tests(&cases), all);
    let saves = cases.iter().find(|c| c.name == "savesWrong").unwrap();
    assert_eq!(
        test_line(&root, &root, saves),
        (java.join("BoardTest.java"), 15)
    );
    // 실패만 다시: `-Dtest`가 includes를 덮어 묶음 없이 실패한 클래스의 메서드만 돈다.
    std::thread::sleep(std::time::Duration::from_secs(3));
    let line = test_report::rerun(Tool::Maven, command, &failed(&cases)).unwrap();
    assert_eq!(
        tests(&run_maven(&line)),
        [
            test("BoardTest", "savesWrong", Outcome::Failed),
            test("CalcTest", "addsWrong", Outcome::Failed),
        ],
        "{line}"
    );
    // includes를 두지 않으면 묶음(`AllTests`)도 기본 includes(`*Tests`)에 들어, 테스트마다 묶음과 제 클래스로 두 번
    // 돌아 두 보고서에 남는다. 테스트 창은 하나로 모은다.
    std::fs::write(root.join("pom.xml"), pom("")).unwrap();
    std::thread::sleep(std::time::Duration::from_secs(3));
    let twice = run_maven(command);
    assert_eq!(twice.len(), 8);
    assert_eq!(tests(&test_report::dedup(twice)), all);
    let _ = std::fs::remove_dir_all(&root);
}

/// JUnit 5 묶음(`@Suite`, JUnit Platform Suite)과 그것이 고르는 두 클래스. 테스트 줄은 15줄.
fn write_junit5_suite(java: &Path) {
    std::fs::create_dir_all(java).unwrap();
    std::fs::write(
        java.join("AllTests.java"),
        "package com.example.board;\n\nimport org.junit.platform.suite.api.SelectClasses;\nimport org.junit.platform.suite.api.Suite;\n\n@Suite\n@SelectClasses({CalcTest.class, BoardTest.class})\nclass AllTests {\n}\n",
    )
    .unwrap();
    for (class, ok, wrong) in [
        ("CalcTest", "adds", "addsWrong"),
        ("BoardTest", "lists", "savesWrong"),
    ] {
        std::fs::write(
            java.join(format!("{class}.java")),
            format!("package com.example.board;\n\nimport static org.junit.jupiter.api.Assertions.assertEquals;\n\nimport org.junit.jupiter.api.Test;\n\nclass {class} {{\n    @Test\n    void {ok}() {{\n        assertEquals(3, 1 + 2);\n    }}\n\n    @Test\n    void {wrong}() {{\n        assertEquals(4, 1 + 2);\n    }}\n}}\n"),
        )
        .unwrap();
    }
}

/// (클래스, 이름, 결과)를 이름 순으로.
fn suite_tests(cases: &[Case]) -> Vec<(String, String, Outcome)> {
    let mut tests: Vec<(String, String, Outcome)> = cases
        .iter()
        .map(|c| {
            let class = c.suite.rsplit('.').next().unwrap_or(&c.suite);
            (class.to_owned(), c.name.clone(), c.outcome)
        })
        .collect();
    tests.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    tests
}

fn suite_test(class: &str, name: &str, outcome: Outcome) -> (String, String, Outcome) {
    (class.to_owned(), name.to_owned(), outcome)
}

#[test]
#[ignore = "Maven으로 JUnit 5 Suite로 묶은 테스트를 돌린다(의존성을 받는다). Java 17 이상과 mvn이 필요하다"]
fn maven_junit5_suite가_고른_클래스와_두_번_돈_테스트를_하나로_읽고_실패만_다시() {
    if !require("mvn -v") {
        return;
    }
    // `@Suite`인 `AllTests`도 Surefire 기본 includes(`*Tests`)에 들어, 테스트마다 묶음(suite 엔진)과 제
    // 클래스(jupiter 엔진)로 두 번 돈다. 묶음의 보고서(`TEST-…AllTests.xml`)도 테스트마다 실제 클래스를 적는다.
    let root = temp_dir("maven-junit5-suite");
    let java = root.join("src/test/java/com/example/board");
    write_junit5_suite(&java);
    std::fs::write(
        root.join("pom.xml"),
        r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>com.example</groupId>
  <artifactId>board</artifactId>
  <version>1.0</version>
  <properties>
    <maven.compiler.release>17</maven.compiler.release>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
  </properties>
  <dependencies>
    <dependency>
      <groupId>org.junit.jupiter</groupId>
      <artifactId>junit-jupiter</artifactId>
      <version>5.12.2</version>
      <scope>test</scope>
    </dependency>
    <dependency>
      <groupId>org.junit.platform</groupId>
      <artifactId>junit-platform-suite</artifactId>
      <version>1.12.2</version>
      <scope>test</scope>
    </dependency>
  </dependencies>
  <build>
    <plugins>
      <plugin>
        <artifactId>maven-surefire-plugin</artifactId>
        <version>3.5.4</version>
      </plugin>
    </plugins>
  </build>
</project>
"#,
    )
    .unwrap();
    let report = root.join("reports");
    let command = "mvn -B -q test";
    let run_maven = |line: &str| {
        let since = SystemTime::now();
        run(&root, &test_report::with_report(Tool::Maven, line, &report));
        junit(Tool::Maven, &root, &report, since)
    };
    let twice = run_maven(command);
    assert_eq!(twice.len(), 8, "묶음과 제 클래스로 두 번");
    let cases = test_report::dedup(twice);
    assert_eq!(
        suite_tests(&cases),
        [
            suite_test("BoardTest", "lists", Outcome::Passed),
            suite_test("BoardTest", "savesWrong", Outcome::Failed),
            suite_test("CalcTest", "adds", Outcome::Passed),
            suite_test("CalcTest", "addsWrong", Outcome::Failed),
        ]
    );
    let saves = cases.iter().find(|c| c.name == "savesWrong").unwrap();
    assert_eq!(
        test_line(&root, &root, saves),
        (java.join("BoardTest.java"), 15)
    );
    // 실패만 다시: `-Dtest=CalcTest#addsWrong,…`에 묶음 이름이 없어 묶음은 돌지 않는다.
    std::thread::sleep(std::time::Duration::from_secs(3));
    let line = test_report::rerun(Tool::Maven, command, &failed(&cases)).unwrap();
    assert_eq!(
        suite_tests(&run_maven(&line)),
        [
            suite_test("BoardTest", "savesWrong", Outcome::Failed),
            suite_test("CalcTest", "addsWrong", Outcome::Failed),
        ],
        "{line}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Maven으로 JUnit 4 단위·통합 테스트(Surefire·Failsafe)를 돌린다(의존성을 받는다). Java 17 이상과 mvn이 필요하다"]
fn maven_junit4_분류로_가른_통합_테스트도_보고서_폴더로_가려_실패만_다시() {
    if !require("mvn -v") {
        return;
    }
    // egov에 흔한 JUnit 4: 통합 테스트는 이름이 아니라 분류(`@Category`)로 표시하고, Surefire는 그 분류를 빼고
    // (`<excludedGroups>`) Failsafe는 그 분류만 돌린다(`<groups>`, 이름은 모두).
    let root = temp_dir("maven-junit4-groups");
    let java = root.join("src/test/java/com/example/board");
    std::fs::create_dir_all(&java).unwrap();
    std::fs::write(
        root.join("pom.xml"),
        r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>com.example</groupId>
  <artifactId>board</artifactId>
  <version>1.0</version>
  <properties>
    <maven.compiler.release>17</maven.compiler.release>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
  </properties>
  <dependencies>
    <dependency>
      <groupId>junit</groupId>
      <artifactId>junit</artifactId>
      <version>4.13.2</version>
      <scope>test</scope>
    </dependency>
  </dependencies>
  <build>
    <plugins>
      <plugin>
        <artifactId>maven-surefire-plugin</artifactId>
        <version>3.5.4</version>
        <configuration>
          <excludedGroups>com.example.board.IntegrationTests</excludedGroups>
        </configuration>
      </plugin>
      <plugin>
        <artifactId>maven-failsafe-plugin</artifactId>
        <version>3.5.4</version>
        <configuration>
          <groups>com.example.board.IntegrationTests</groups>
          <includes>
            <include>**/*Test.java</include>
          </includes>
        </configuration>
        <executions>
          <execution>
            <goals>
              <goal>integration-test</goal>
              <goal>verify</goal>
            </goals>
          </execution>
        </executions>
      </plugin>
    </plugins>
  </build>
</project>
"#,
    )
    .unwrap();
    std::fs::write(
        java.join("IntegrationTests.java"),
        "package com.example.board;\n\n/** 통합 테스트 분류. */\npublic interface IntegrationTests {\n}\n",
    )
    .unwrap();
    for (class, category, ok, wrong) in [
        ("CalcTest", "", "adds", "addsWrong"),
        (
            "BoardTest",
            "@org.junit.experimental.categories.Category(IntegrationTests.class)\n",
            "lists",
            "savesWrong",
        ),
    ] {
        std::fs::write(
            java.join(format!("{class}.java")),
            format!("package com.example.board;\n\nimport static org.junit.Assert.assertEquals;\n\nimport org.junit.Test;\n\n{category}public class {class} {{\n    @Test\n    public void {ok}() {{\n        assertEquals(3, 1 + 2);\n    }}\n\n    @Test\n    public void {wrong}() {{\n        assertEquals(4, 1 + 2);\n    }}\n}}\n"),
        )
        .unwrap();
    }
    let report = root.join("reports");
    let command = "mvn -B -q verify";
    let kinds = |cases: &[Case]| {
        let mut kinds: Vec<(String, Outcome, bool)> = cases
            .iter()
            .map(|c| (c.name.clone(), c.outcome, c.integration))
            .collect();
        kinds.sort_by(|a, b| a.0.cmp(&b.0));
        kinds
    };
    let kind = |name: &str, outcome, integration| (name.to_owned(), outcome, integration);
    let since = SystemTime::now();
    let (ok, output) = run(
        &root,
        &test_report::with_report(Tool::Maven, command, &report),
    );
    assert!(ok, "{output}");
    let cases = junit(Tool::Maven, &root, &report, since);
    // 분류로 가른 통합 테스트(`BoardTest`, 이름은 단위 테스트 꼴)도 Failsafe의 보고서에 남아 통합 테스트로 읽는다.
    assert_eq!(
        kinds(&cases),
        [
            kind("adds", Outcome::Passed, false),
            kind("addsWrong", Outcome::Failed, false),
            kind("lists", Outcome::Passed, true),
            kind("savesWrong", Outcome::Failed, true),
        ]
    );
    // JUnit 4의 실패 스택에서도 테스트 줄(`assertEquals`, 16줄)로 간다.
    let saves = cases.iter().find(|c| c.name == "savesWrong").unwrap();
    assert_eq!(
        test_line(&root, &root, saves),
        (java.join("BoardTest.java"), 16)
    );
    // 실패만 다시: `-Dtest`·`-Dit.test`로 걸러도 분류(`groups`·`excludedGroups`)는 그대로 먹어, 각 플러그인이 제
    // 분류에서 실패한 것만 돈다.
    let rerun_failed = |failed: &[&Case]| {
        // 보고서는 파일 시각이 `since`보다 2초 앞까지 이번 것으로 친다(거친 파일 시스템).
        std::thread::sleep(std::time::Duration::from_secs(3));
        let since = SystemTime::now();
        let line = test_report::rerun(Tool::Maven, command, failed).unwrap();
        let (ok, output) = run(
            &root,
            &test_report::with_report(Tool::Maven, &line, &report),
        );
        assert!(ok, "{line}\n{output}");
        kinds(&junit(Tool::Maven, &root, &report, since))
    };
    assert_eq!(
        rerun_failed(&failed(&cases)),
        [
            kind("addsWrong", Outcome::Failed, false),
            kind("savesWrong", Outcome::Failed, true),
        ]
    );
    let only_it: Vec<&Case> = failed(&cases)
        .into_iter()
        .filter(|c| c.integration)
        .collect();
    assert_eq!(
        rerun_failed(&only_it),
        [kind("savesWrong", Outcome::Failed, true)]
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Maven으로 JUnit 5 단위·통합 테스트(Surefire·Failsafe)를 돌린다(의존성을 받는다). Java 17 이상과 mvn이 필요하다"]
fn maven_includes를_바꾼_pom도_보고서_폴더로_가려_실패만_다시() {
    if !require("mvn -v") {
        return;
    }
    // (이름, 플러그인 설정, 통합 테스트 클래스, 그 클래스를 Failsafe가 돌리는지)
    let layouts = [
        // 통합 테스트도 Surefire의 `<includes>`에 넣어 단위 테스트 단계에서 돌린다(Failsafe 없음).
        (
            "maven-includes-surefire",
            r#"      <plugin>
        <artifactId>maven-surefire-plugin</artifactId>
        <version>3.5.4</version>
        <configuration>
          <includes>
            <include>**/*Test.java</include>
            <include>**/*IT.java</include>
          </includes>
        </configuration>
      </plugin>"#,
            "BoardIT",
            false,
        ),
        // Failsafe가 `*IntegrationTest`를 맡고, Surefire는 그것을 뺀다(기본 `*Test`에 걸리므로).
        (
            "maven-includes-failsafe",
            r#"      <plugin>
        <artifactId>maven-surefire-plugin</artifactId>
        <version>3.5.4</version>
        <configuration>
          <excludes>
            <exclude>**/*IntegrationTest.java</exclude>
          </excludes>
        </configuration>
      </plugin>
      <plugin>
        <artifactId>maven-failsafe-plugin</artifactId>
        <version>3.5.4</version>
        <configuration>
          <includes>
            <include>**/*IntegrationTest.java</include>
          </includes>
        </configuration>
        <executions>
          <execution>
            <goals>
              <goal>integration-test</goal>
              <goal>verify</goal>
            </goals>
          </execution>
        </executions>
      </plugin>"#,
            "BoardIntegrationTest",
            true,
        ),
    ];
    for (name, plugins, board, integration) in layouts {
        let root = temp_dir(name);
        let java = root.join("src/test/java/com/example/board");
        std::fs::create_dir_all(&java).unwrap();
        std::fs::write(
            root.join("pom.xml"),
            format!(
                r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>com.example</groupId>
  <artifactId>board</artifactId>
  <version>1.0</version>
  <properties>
    <maven.compiler.release>17</maven.compiler.release>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
  </properties>
  <dependencies>
    <dependency>
      <groupId>org.junit.jupiter</groupId>
      <artifactId>junit-jupiter</artifactId>
      <version>5.12.2</version>
      <scope>test</scope>
    </dependency>
  </dependencies>
  <build>
    <plugins>
{plugins}
    </plugins>
  </build>
</project>
"#
            ),
        )
        .unwrap();
        for (class, ok, wrong) in [
            ("CalcTest", "adds", "addsWrong"),
            (board, "lists", "savesWrong"),
        ] {
            std::fs::write(
                java.join(format!("{class}.java")),
                format!("package com.example.board;\n\nimport static org.junit.jupiter.api.Assertions.assertEquals;\n\nimport org.junit.jupiter.api.Test;\n\nclass {class} {{\n    @Test\n    void {ok}() {{\n        assertEquals(3, 1 + 2);\n    }}\n\n    @Test\n    void {wrong}() {{\n        assertEquals(4, 1 + 2);\n    }}\n}}\n"),
            )
            .unwrap();
        }
        let report = root.join("reports");
        let command = "mvn -B -q verify";
        let since = SystemTime::now();
        let (ok, output) = run(
            &root,
            &test_report::with_report(Tool::Maven, command, &report),
        );
        assert!(ok, "{name}: {output}");
        let kinds = |cases: &[Case]| {
            let mut kinds: Vec<(String, Outcome, bool)> = cases
                .iter()
                .map(|c| (c.name.clone(), c.outcome, c.integration))
                .collect();
            kinds.sort_by(|a, b| a.0.cmp(&b.0));
            kinds
        };
        let kind = |name: &str, outcome, integration| (name.to_owned(), outcome, integration);
        let cases = junit(Tool::Maven, &root, &report, since);
        // 단위·통합은 어느 플러그인이 돌렸는지(보고서 폴더)로 가린다. 클래스 이름과는 상관없다.
        assert_eq!(
            kinds(&cases),
            [
                kind("adds", Outcome::Passed, false),
                kind("addsWrong", Outcome::Failed, false),
                kind("lists", Outcome::Passed, integration),
                kind("savesWrong", Outcome::Failed, integration),
            ],
            "{name}"
        );
        // 실패만 다시: 그 플러그인으로 실패한 것만 돈다(`-Dtest`·`-Dit.test`는 pom의 includes·excludes보다 앞선다).
        let rerun_failed = |failed: &[&Case]| {
            // 보고서는 파일 시각이 `since`보다 2초 앞까지 이번 것으로 친다(거친 파일 시스템).
            std::thread::sleep(std::time::Duration::from_secs(3));
            let since = SystemTime::now();
            let line = test_report::rerun(Tool::Maven, command, failed).unwrap();
            let (ok, output) = run(
                &root,
                &test_report::with_report(Tool::Maven, &line, &report),
            );
            assert!(ok, "{name}: {line}\n{output}");
            kinds(&junit(Tool::Maven, &root, &report, since))
        };
        assert_eq!(
            rerun_failed(&failed(&cases)),
            [
                kind("addsWrong", Outcome::Failed, false),
                kind("savesWrong", Outcome::Failed, integration),
            ],
            "{name}"
        );
        let only_board: Vec<&Case> = failed(&cases)
            .into_iter()
            .filter(|c| c.name == "savesWrong")
            .collect();
        assert_eq!(
            rerun_failed(&only_board),
            [kind("savesWrong", Outcome::Failed, integration)],
            "{name}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[test]
#[ignore = "Maven으로 JUnit 5 단위·통합 테스트(Surefire·Failsafe)를 돌린다(의존성을 받는다). Java 17 이상과 mvn이 필요하다"]
fn maven_failsafe_통합_테스트도_돌리고_실패만_다시() {
    if !require("mvn -v") {
        return;
    }
    let root = temp_dir("maven-failsafe");
    let java = root.join("src/test/java/com/example/board");
    std::fs::create_dir_all(&java).unwrap();
    std::fs::write(
        root.join("pom.xml"),
        r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>com.example</groupId>
  <artifactId>board</artifactId>
  <version>1.0</version>
  <properties>
    <maven.compiler.release>17</maven.compiler.release>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
  </properties>
  <dependencies>
    <dependency>
      <groupId>org.junit.jupiter</groupId>
      <artifactId>junit-jupiter</artifactId>
      <version>5.12.2</version>
      <scope>test</scope>
    </dependency>
  </dependencies>
  <build>
    <plugins>
      <plugin>
        <artifactId>maven-surefire-plugin</artifactId>
        <version>3.5.4</version>
      </plugin>
      <plugin>
        <artifactId>maven-failsafe-plugin</artifactId>
        <version>3.5.4</version>
        <executions>
          <execution>
            <goals>
              <goal>integration-test</goal>
              <goal>verify</goal>
            </goals>
          </execution>
        </executions>
      </plugin>
    </plugins>
  </build>
</project>
"#,
    )
    .unwrap();
    let test = |class: &str, tests: &str| {
        let path = java.join(format!("{class}.java"));
        std::fs::write(
            &path,
            format!("package com.example.board;\n\nimport static org.junit.jupiter.api.Assertions.assertEquals;\n\nimport org.junit.jupiter.api.Test;\n\nclass {class} {{\n{tests}}}\n"),
        )
        .unwrap();
        path
    };
    test(
        "CalcTest",
        "    @Test\n    void adds() {\n        assertEquals(3, 1 + 2);\n    }\n\n    @Test\n    void addsWrong() {\n        assertEquals(4, 1 + 2, \"더하기\");\n    }\n",
    );
    let board = test(
        "BoardIT",
        "    @Test\n    void lists() {\n        assertEquals(2, 1 + 1);\n    }\n\n    @Test\n    void savesWrong() {\n        assertEquals(\"저장\", \"삭제\", \"게시글 저장\");\n    }\n",
    );
    let report = root.join("reports");
    // 통합 테스트 단계까지 간다. 통합 테스트가 실패해도 Failsafe의 verify가 빌드를 멈추지 않는다.
    let command = "mvn -B -q verify";
    let since = SystemTime::now();
    let (ok, _) = run(
        &root,
        &test_report::with_report(Tool::Maven, command, &report),
    );
    assert!(ok, "통합 테스트 실패로도 빌드를 멈추지 않는다");
    let cases = junit(Tool::Maven, &root, &report, since);
    let kinds: Vec<(&str, Outcome, bool)> = {
        let mut kinds: Vec<_> = cases
            .iter()
            .map(|c| (c.name.as_str(), c.outcome, c.integration))
            .collect();
        kinds.sort_by(|a, b| a.0.cmp(b.0));
        kinds
    };
    assert_eq!(
        kinds,
        [
            ("adds", Outcome::Passed, false),
            ("addsWrong", Outcome::Failed, false),
            ("lists", Outcome::Passed, true),
            ("savesWrong", Outcome::Failed, true),
        ]
    );
    let saves = cases.iter().find(|c| c.name == "savesWrong").unwrap();
    assert_eq!(test_line(&root, &root, saves), (board, 15));

    // 실패만 다시: 단위 테스트는 Surefire로, 통합 테스트는 Failsafe로 하나씩만 돈다(통합 테스트를 단위 테스트
    // 단계에서 돌리지 않고, 통과한 통합 테스트는 다시 돌지 않는다).
    let rerun_failed = |failed: &[&Case]| {
        // 보고서는 파일 시각이 `since`보다 2초 앞까지 이번 것으로 친다(거친 파일 시스템).
        std::thread::sleep(std::time::Duration::from_secs(3));
        let since = SystemTime::now();
        let line = test_report::rerun(Tool::Maven, command, failed).unwrap();
        let (ok, _) = run(
            &root,
            &test_report::with_report(Tool::Maven, &line, &report),
        );
        assert!(ok, "{line}");
        let again = junit(Tool::Maven, &root, &report, since);
        let mut kinds: Vec<(String, bool)> = again
            .iter()
            .map(|c| (c.name.clone(), c.integration))
            .collect();
        kinds.sort();
        assert!(again.iter().all(|c| c.outcome == Outcome::Failed));
        kinds
    };
    assert_eq!(
        rerun_failed(&failed(&cases)),
        [
            ("addsWrong".to_owned(), false),
            ("savesWrong".to_owned(), true)
        ]
    );
    // 통합 테스트만 다시: 단위 테스트는 돌지 않는다.
    let only_it: Vec<&Case> = failed(&cases)
        .into_iter()
        .filter(|c| c.integration)
        .collect();
    assert_eq!(rerun_failed(&only_it), [("savesWrong".to_owned(), true)]);
    // 단위 테스트만 다시: 통합 테스트는 돌지 않는다.
    let only_unit: Vec<&Case> = failed(&cases)
        .into_iter()
        .filter(|c| !c.integration)
        .collect();
    assert_eq!(rerun_failed(&only_unit), [("addsWrong".to_owned(), false)]);
    let _ = std::fs::remove_dir_all(&root);
}

/// 시험용 Gradle 프로젝트 폴더. `gradle init`이 만드는 꼴로 루트에는 설정만 두고, 하위 프로젝트마다
/// Kotlin DSL 빌드 파일을 둔다. Gradle·Kotlin 컴파일러 데몬은 띄우지 않는다(로컬에서 시험 뒤에 남지 않게).
fn gradle_project(name: &str, projects: &[(&str, &str)]) -> PathBuf {
    let root = temp_dir(name);
    let names: Vec<String> = projects.iter().map(|(p, _)| format!("\"{p}\"")).collect();
    std::fs::write(
        root.join("settings.gradle.kts"),
        format!(
            "rootProject.name = \"board\"\ninclude({})\n",
            names.join(", ")
        ),
    )
    .unwrap();
    std::fs::write(
        root.join("gradle.properties"),
        "org.gradle.daemon=false\nkotlin.compiler.execution.strategy=in-process\n",
    )
    .unwrap();
    for (project, build) in projects {
        std::fs::create_dir_all(root.join(project)).unwrap();
        std::fs::write(root.join(project).join("build.gradle.kts"), build).unwrap();
    }
    root
}

#[test]
#[ignore = "Gradle로 JUnit 5 테스트를 돌린다(의존성을 받는다). Java 17 이상과 gradle이 필요하다"]
fn gradle_test_보고서와_실패만_다시() {
    if !require("gradle --version") {
        return;
    }
    let root = gradle_project(
        "gradle",
        &[(
            "app",
            "plugins {\n    java\n}\n\nrepositories {\n    mavenCentral()\n}\n\ndependencies {\n    testImplementation(\"org.junit.jupiter:junit-jupiter:5.11.4\")\n    testRuntimeOnly(\"org.junit.platform:junit-platform-launcher\")\n}\n\ntasks.test {\n    useJUnitPlatform()\n}\n",
        )],
    );
    let java = root.join("app/src/test/java/com/example/board");
    std::fs::create_dir_all(&java).unwrap();
    std::fs::write(
        java.join("CalcTest.java"),
        "package com.example.board;\n\nimport static org.junit.jupiter.api.Assertions.assertEquals;\n\nimport org.junit.jupiter.api.Disabled;\nimport org.junit.jupiter.api.Test;\n\nclass CalcTest {\n    @Test\n    void adds() {\n        assertEquals(3, 1 + 2);\n    }\n\n    @Test\n    void addsWrong() {\n        assertEquals(4, 1 + 2, \"더하기\");\n    }\n\n    @Test\n    void throwsError() {\n        throw new IllegalStateException(\"게시판 오류\");\n    }\n\n    @Disabled(\"나중에\")\n    @Test\n    void skipped() {\n    }\n}\n",
    )
    .unwrap();
    // 실행 구성이 만드는 명령과 같다. 루트에서 하위 프로젝트의 테스트를 다 돌리고, 보고서는
    // `app/build/test-results`에 남는다.
    let command = "gradle test";
    assert!(
        ferrite_core::run::detect(&root)
            .iter()
            .any(|c| c.command == command)
    );
    assert_eq!(Tool::of(command), Some(Tool::Gradle));
    let since = SystemTime::now();
    let (ok, _) = run(
        &root,
        &test_report::with_report(Tool::Gradle, command, &root),
    );
    assert!(!ok, "실패한 테스트가 있으면 gradle이 실패한다");
    let cases = junit(Tool::Gradle, &root, &root, since);
    assert_eq!(
        outcomes(&cases),
        [
            ("adds()".to_owned(), Outcome::Passed),
            ("addsWrong()".to_owned(), Outcome::Failed),
            ("skipped()".to_owned(), Outcome::Skipped),
            ("throwsError()".to_owned(), Outcome::Failed),
        ]
    );
    let wrong = cases.iter().find(|c| c.name == "addsWrong()").unwrap();
    assert_eq!(
        test_line(&root, &root, wrong),
        (java.join("CalcTest.java"), 16)
    );

    let since = SystemTime::now();
    let rerun = test_report::rerun(Tool::Gradle, command, &failed(&cases)).unwrap();
    let (ok, _) = run(&root, &rerun);
    assert!(!ok);
    let again = junit(Tool::Gradle, &root, &root, since);
    assert_eq!(
        outcomes(&again),
        [
            ("addsWrong()".to_owned(), Outcome::Failed),
            ("throwsError()".to_owned(), Outcome::Failed),
        ],
        "실패한 것만 다시"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "출력 폴더를 바꾼 Gradle 프로젝트의 JUnit 5 테스트를 돌린다(의존성을 받는다). Java 17 이상과 gradle이 필요하다"]
fn gradle_출력_폴더를_바꾼_프로젝트의_보고서를_읽고_실패만_다시() {
    if !require("gradle --version") {
        return;
    }
    let root = gradle_project(
        "gradle-custom-out",
        &[(
            "app",
            "plugins {
    java
}

layout.buildDirectory = file(\"out\")

repositories {
    mavenCentral()
}

dependencies {
    testImplementation(\"org.junit.jupiter:junit-jupiter:5.11.4\")
    testRuntimeOnly(\"org.junit.platform:junit-platform-launcher\")
}

tasks.test {
    useJUnitPlatform()
}
",
        )],
    );
    let java = root.join("app/src/test/java/com/example/board");
    std::fs::create_dir_all(&java).unwrap();
    std::fs::write(
        java.join("CalcTest.java"),
        "package com.example.board;

import static org.junit.jupiter.api.Assertions.assertEquals;

import org.junit.jupiter.api.Test;

class CalcTest {
    @Test
    void adds() {
        assertEquals(3, 1 + 2);
    }

    @Test
    void addsWrong() {
        assertEquals(4, 1 + 2);
    }
}
",
    )
    .unwrap();
    let command = "gradle test";
    let since = SystemTime::now();
    let (ok, _) = run(
        &root,
        &test_report::with_report(Tool::Gradle, command, &root),
    );
    assert!(!ok);
    // 보고서는 `app/build`가 아니라 `app/out/test-results`에 남는다.
    assert!(root.join("app/out/test-results/test").is_dir());
    assert!(!root.join("app/build").exists());
    let cases = junit(Tool::Gradle, &root, &root, since);
    assert_eq!(
        outcomes(&cases),
        [
            ("adds()".to_owned(), Outcome::Passed),
            ("addsWrong()".to_owned(), Outcome::Failed),
        ]
    );
    let wrong = cases.iter().find(|c| c.name == "addsWrong()").unwrap();
    assert_eq!(wrong.task.as_deref(), Some(":app:test"));
    assert_eq!(
        test_line(&root, &root, wrong),
        (java.join("CalcTest.java"), 15)
    );
    let since = SystemTime::now();
    let (ok, _) = run(
        &root,
        &test_report::rerun(Tool::Gradle, command, &failed(&cases)).unwrap(),
    );
    assert!(!ok);
    assert_eq!(
        outcomes(&junit(Tool::Gradle, &root, &root, since)),
        [("addsWrong()".to_owned(), Outcome::Failed)],
        "실패한 것만 다시"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "루트의 subprojects {}가 출력 폴더를 바꾼 Gradle 하위 프로젝트의 JUnit 5 테스트를 돌린다(의존성을 받는다). Java 17 이상과 gradle이 필요하다"]
fn gradle_루트가_물려준_출력_폴더의_보고서를_읽는다() {
    if !require("gradle --version") {
        return;
    }
    let root = gradle_project("gradle-shared-out", &[("app", "")]);
    // 하위 프로젝트는 빌드 파일 없이 루트가 정한 대로 빌드한다.
    std::fs::remove_file(root.join("app/build.gradle.kts")).unwrap();
    std::fs::write(
        root.join("build.gradle.kts"),
        "subprojects {
    apply(plugin = \"java\")
    repositories {
        mavenCentral()
    }
    dependencies {
        \"testImplementation\"(\"org.junit.jupiter:junit-jupiter:5.11.4\")
        \"testRuntimeOnly\"(\"org.junit.platform:junit-platform-launcher\")
    }
    tasks.withType<Test> {
        useJUnitPlatform()
    }
    layout.buildDirectory = file(\"out\")
}
",
    )
    .unwrap();
    let java = root.join("app/src/test/java/com/example/board");
    std::fs::create_dir_all(&java).unwrap();
    std::fs::write(
        java.join("CalcTest.java"),
        "package com.example.board;

import static org.junit.jupiter.api.Assertions.assertEquals;

import org.junit.jupiter.api.Test;

class CalcTest {
    @Test
    void adds() {
        assertEquals(3, 1 + 2);
    }

    @Test
    void addsWrong() {
        assertEquals(4, 1 + 2);
    }
}
",
    )
    .unwrap();
    let command = "gradle test";
    let since = SystemTime::now();
    let (ok, _) = run(
        &root,
        &test_report::with_report(Tool::Gradle, command, &root),
    );
    assert!(!ok);
    assert!(root.join("app/out/test-results/test").is_dir());
    let cases = junit(Tool::Gradle, &root, &root, since);
    assert_eq!(
        outcomes(&cases),
        [
            ("adds()".to_owned(), Outcome::Passed),
            ("addsWrong()".to_owned(), Outcome::Failed),
        ]
    );
    let wrong = cases.iter().find(|c| c.name == "addsWrong()").unwrap();
    assert_eq!(wrong.task.as_deref(), Some(":app:test"));
    assert_eq!(
        test_line(&root, &root, wrong),
        (java.join("CalcTest.java"), 15)
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Gradle로 묶음만 돌리게 한 JUnit 5 테스트를 돌린다(의존성을 받는다). Java 17 이상과 gradle이 필요하다"]
fn gradle_묶음만_돌리는_설정은_실패만_다시가_테스트를_찾지_못한_것을_알아본다() {
    if !require("gradle --version") {
        return;
    }
    for (name, rule) in [
        (
            "filter",
            "filter {\n        includeTestsMatching(\"*AllTests\")\n    }",
        ),
        ("include", "include(\"**/AllTests.class\")"),
    ] {
        let root = gradle_project(
            &format!("gradle-suite-only-{name}"),
            &[(
                "app",
                &format!(
                    "plugins {{\n    java\n}}\n\nrepositories {{\n    mavenCentral()\n}}\n\ndependencies {{\n    testImplementation(\"org.junit.jupiter:junit-jupiter:5.12.2\")\n    testImplementation(\"org.junit.platform:junit-platform-suite\")\n    testRuntimeOnly(\"org.junit.platform:junit-platform-launcher\")\n}}\n\ntasks.test {{\n    useJUnitPlatform()\n    {rule}\n}}\n"
                ),
            )],
        );
        write_junit5_suite(&root.join("app/src/test/java/com/example/board"));
        let command = "gradle test";
        let since = SystemTime::now();
        run(
            &root,
            &test_report::with_report(Tool::Gradle, command, &root),
        );
        let cases = junit(Tool::Gradle, &root, &root, since);
        // 묶음으로 한 번만 돌고, 보고서에는 실제 클래스가 적힌다.
        assert_eq!(
            suite_tests(&cases),
            [
                suite_test("BoardTest", "lists()", Outcome::Passed),
                suite_test("BoardTest", "savesWrong()", Outcome::Failed),
                suite_test("CalcTest", "adds()", Outcome::Passed),
                suite_test("CalcTest", "addsWrong()", Outcome::Failed),
            ],
            "{name}"
        );
        // 그 클래스 이름의 `--tests`는 빌드 설정의 거르기에 걸려 돌 것이 없다. 테스트 창은 전체를 다시 돌린다.
        let line = test_report::rerun(Tool::Gradle, command, &failed(&cases)).unwrap();
        let line = test_report::with_report(Tool::Gradle, &line, &root);
        let (ok, output) = run(&root, &format!("{line} 2>&1"));
        assert!(!ok, "{name}: {output}");
        assert!(
            test_report::gradle_rerun_found_nothing(Tool::Gradle, &output),
            "{name}: {output}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[test]
#[ignore = "Gradle로 묶음만 도는 프로젝트와 보통 프로젝트를 함께 돌린다(의존성을 받는다). Java 17 이상과 gradle이 필요하다"]
fn gradle_일부_프로젝트만_묶음만_돌아도_전체를_다시_돌린_결과에_통과한_프로젝트가_남는다() {
    if !require("gradle --version") {
        return;
    }
    let build = |rule: &str| {
        format!(
            "plugins {{\n    java\n}}\n\nrepositories {{\n    mavenCentral()\n}}\n\ndependencies {{\n    testImplementation(\"org.junit.jupiter:junit-jupiter:5.12.2\")\n    testImplementation(\"org.junit.platform:junit-platform-suite\")\n    testRuntimeOnly(\"org.junit.platform:junit-platform-launcher\")\n}}\n\ntasks.test {{\n    useJUnitPlatform()\n    {rule}\n}}\n"
        )
    };
    let root = gradle_project(
        "gradle-partial-suite",
        &[
            ("app", &build("")),
            (
                "lib",
                &build("filter {\n        includeTestsMatching(\"*AllTests\")\n    }"),
            ),
        ],
    );
    let app = root.join("app/src/test/java/com/example/board");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(
        app.join("AppTest.java"),
        "package com.example.board;\n\nimport static org.junit.jupiter.api.Assertions.assertEquals;\n\nimport org.junit.jupiter.api.Test;\n\nclass AppTest {\n    @Test\n    void starts() {\n        assertEquals(3, 1 + 2);\n    }\n}\n",
    )
    .unwrap();
    write_junit5_suite(&root.join("lib/src/test/java/com/example/board"));
    let command = "gradle test";
    let since = SystemTime::now();
    run(
        &root,
        &test_report::with_report(Tool::Gradle, command, &root),
    );
    let cases = junit(Tool::Gradle, &root, &root, since);
    let all = [
        suite_test("AppTest", "starts()", Outcome::Passed),
        suite_test("BoardTest", "lists()", Outcome::Passed),
        suite_test("BoardTest", "savesWrong()", Outcome::Failed),
        suite_test("CalcTest", "adds()", Outcome::Passed),
        suite_test("CalcTest", "addsWrong()", Outcome::Failed),
    ];
    assert_eq!(suite_tests(&cases), all);
    // 실패는 lib에만 있고, lib의 거르기에 걸려 `--tests`로는 돌 것이 없다.
    let line = test_report::rerun(Tool::Gradle, command, &failed(&cases)).unwrap();
    let line = test_report::with_report(Tool::Gradle, &line, &root);
    let (ok, output) = run(&root, &format!("{line} 2>&1"));
    assert!(!ok, "{output}");
    assert!(
        test_report::gradle_rerun_found_nothing(Tool::Gradle, &output),
        "{output}"
    );
    // 전체를 다시 돌려도 통과한 app은 최신이라 건너뛰어 새 보고서가 없다. 건너뛴 작업의 보고서까지 읽어야 남는다.
    std::thread::sleep(std::time::Duration::from_secs(3));
    let since = SystemTime::now();
    let (_, output) = run(
        &root,
        &test_report::with_report(Tool::Gradle, command, &root),
    );
    let mut found = junit(Tool::Gradle, &root, &root, since);
    assert_eq!(suite_tests(&found), all[1..]);
    for file in test_report::gradle_skipped_reports(&root, &output) {
        found.extend(test_report::read_report(&file).unwrap());
    }
    assert_eq!(suite_tests(&found), all);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Gradle로 두 프로젝트의 테스트를 두 번 돌린다(의존성을 받는다). Java 17 이상과 gradle이 필요하다"]
fn gradle_최신으로_건너뛴_프로젝트의_보고서도_다시_읽는다() {
    if !require("gradle --version") {
        return;
    }
    let build = "plugins {\n    java\n}\n\nrepositories {\n    mavenCentral()\n}\n\ndependencies {\n    testImplementation(\"org.junit.jupiter:junit-jupiter:5.12.2\")\n    testRuntimeOnly(\"org.junit.platform:junit-platform-launcher\")\n}\n\ntasks.test {\n    useJUnitPlatform()\n}\n";
    let root = gradle_project("gradle-up-to-date", &[("app", build), ("lib", build)]);
    for (project, class, body) in [
        ("app", "AppTest", "assertEquals(3, 1 + 2);"),
        ("lib", "LibTest", "assertEquals(4, 1 + 2);"),
    ] {
        let java = root.join(project).join("src/test/java/demo");
        std::fs::create_dir_all(&java).unwrap();
        std::fs::write(
            java.join(format!("{class}.java")),
            format!("package demo;\n\nimport static org.junit.jupiter.api.Assertions.assertEquals;\n\nimport org.junit.jupiter.api.Test;\n\nclass {class} {{\n    @Test\n    void checks() {{\n        {body}\n    }}\n}}\n"),
        )
        .unwrap();
    }
    let command = test_report::with_report(Tool::Gradle, "gradle test", &root);
    let all = [
        suite_test("AppTest", "checks()", Outcome::Passed),
        suite_test("LibTest", "checks()", Outcome::Failed),
    ];
    let since = SystemTime::now();
    let (_, output) = run(&root, &command);
    assert_eq!(suite_tests(&junit(Tool::Gradle, &root, &root, since)), all);
    assert!(
        test_report::gradle_skipped_reports(&root, &output).is_empty(),
        "{output}"
    );
    // 다시 돌리면 통과한 app은 최신이라 건너뛰고 보고서를 새로 쓰지 않는다.
    std::thread::sleep(std::time::Duration::from_secs(3));
    let since = SystemTime::now();
    let (_, output) = run(&root, &command);
    let fresh = junit(Tool::Gradle, &root, &root, since);
    assert_eq!(suite_tests(&fresh), all[1..], "{output}");
    let skipped = test_report::gradle_skipped_reports(&root, &output);
    assert_eq!(skipped.len(), 1, "{output}");
    let mut cases = fresh;
    cases.extend(test_report::read_report(&skipped[0]).unwrap());
    assert_eq!(suite_tests(&cases), all);
    assert_eq!(
        cases
            .iter()
            .find(|c| c.suite == "demo.AppTest")
            .unwrap()
            .task
            .as_deref(),
        Some(":app:test")
    );
    // 구성에 `-q`를 적어도 작업 줄이 남아 건너뛴 작업을 알아본다.
    let quiet = test_report::with_report(Tool::Gradle, "gradle test -q", &root);
    let (_, output) = run(&root, &quiet);
    assert_eq!(
        test_report::gradle_skipped_reports(&root, &output).len(),
        1,
        "{quiet}\n{output}"
    );
    // `gradle.properties`가 출력을 줄여도(로그 수준·콘솔) 작업 줄이 남는다.
    let properties = root.join("gradle.properties");
    let mut text = std::fs::read_to_string(&properties).unwrap();
    text.push_str("org.gradle.logging.level=quiet\norg.gradle.console=rich\n");
    std::fs::write(&properties, text).unwrap();
    let plain = test_report::with_report(Tool::Gradle, "gradle test", &root);
    let (_, output) = run(&root, &plain);
    assert_eq!(
        test_report::gradle_skipped_reports(&root, &output).len(),
        1,
        "{plain}\n{output}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Gradle로 JUnit 5 테스트를 돌린다(의존성을 받는다). Java 17 이상과 gradle이 필요하다"]
fn gradle_실패한_테스트의_이름을_바꾸면_실패만_다시가_테스트를_찾지_못한다() {
    if !require("gradle --version") {
        return;
    }
    let root = gradle_project(
        "gradle-renamed",
        &[(
            "app",
            "plugins {\n    java\n}\n\nrepositories {\n    mavenCentral()\n}\n\ndependencies {\n    testImplementation(\"org.junit.jupiter:junit-jupiter:5.12.2\")\n    testRuntimeOnly(\"org.junit.platform:junit-platform-launcher\")\n}\n\ntasks.test {\n    useJUnitPlatform()\n}\n",
        )],
    );
    let java = root.join("app/src/test/java/demo");
    write_calc_test(&java, "addsWrong", false);
    let command = "gradle test";
    let since = SystemTime::now();
    run(
        &root,
        &test_report::with_report(Tool::Gradle, command, &root),
    );
    let cases = junit(Tool::Gradle, &root, &root, since);
    write_calc_test(&java, "addsFixed", true);
    let line = test_report::rerun(Tool::Gradle, command, &failed(&cases)).unwrap();
    let line = test_report::with_report(Tool::Gradle, &line, &root);
    let (ok, output) = run(&root, &format!("{line} 2>&1"));
    // 묶음만 도는 설정과 같은 오류로 끝난다. 테스트 창은 전체를 다시 돌려 앞 결과를 바꾼다.
    assert!(!ok, "{output}");
    assert!(
        test_report::gradle_rerun_found_nothing(Tool::Gradle, &output),
        "{output}"
    );
    std::thread::sleep(std::time::Duration::from_secs(3));
    let since = SystemTime::now();
    run(
        &root,
        &test_report::with_report(Tool::Gradle, command, &root),
    );
    assert_eq!(
        outcomes(&junit(Tool::Gradle, &root, &root, since)),
        [
            ("adds()".to_owned(), Outcome::Passed),
            ("addsFixed()".to_owned(), Outcome::Passed),
        ]
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Gradle로 JUnit 5 테스트를 돌린다(의존성을 받는다). Java 17 이상과 gradle이 필요하다"]
fn gradle_실패_둘_가운데_하나의_이름을_바꾸면_실패만_다시가_그것을_뺀다() {
    if !require("gradle --version") {
        return;
    }
    let root = gradle_project(
        "gradle-partly-renamed",
        &[(
            "app",
            "plugins {\n    java\n}\n\nrepositories {\n    mavenCentral()\n}\n\ndependencies {\n    testImplementation(\"org.junit.jupiter:junit-jupiter:5.12.2\")\n    testRuntimeOnly(\"org.junit.platform:junit-platform-launcher\")\n}\n\ntasks.test {\n    useJUnitPlatform()\n}\n",
        )],
    );
    let java = root.join("app/src/test/java/demo");
    write_calc_test(&java, "addsWrong", false);
    write_minus_test(&java);
    let command = "gradle test";
    let since = SystemTime::now();
    run(
        &root,
        &test_report::with_report(Tool::Gradle, command, &root),
    );
    let mut cases = junit(Tool::Gradle, &root, &root, since);
    write_calc_test(&java, "addsFixed", true);
    std::thread::sleep(std::time::Duration::from_secs(3));
    let since = SystemTime::now();
    let line = test_report::rerun(Tool::Gradle, command, &failed(&cases)).unwrap();
    let (ok, output) = run(&root, &test_report::with_report(Tool::Gradle, &line, &root));
    // 남은 실패가 있어 Gradle은 실패로 끝나지만, 거르기에 맞는 테스트가 있어 "No tests found"는 아니다.
    assert!(!ok);
    assert!(
        !test_report::gradle_rerun_found_nothing(Tool::Gradle, &output),
        "{output}"
    );
    let found = junit(Tool::Gradle, &root, &root, since);
    assert_eq!(
        outcomes(&found),
        [("subtractsWrong()".to_owned(), Outcome::Failed)]
    );
    test_report::apply_rerun(Tool::Gradle, Some(1), "", &mut cases, found);
    assert_eq!(
        outcomes(&cases),
        [
            ("adds()".to_owned(), Outcome::Passed),
            ("subtractsWrong()".to_owned(), Outcome::Failed),
        ]
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Gradle로 두 프로젝트의 JUnit 5 테스트를 돌린다(의존성을 받는다). Java 17 이상과 gradle이 필요하다"]
fn gradle_한_프로젝트의_컴파일만_깨져도_전체를_다시_돌린_결과에_그_프로젝트의_실패가_남는다() {
    if !require("gradle --version") {
        return;
    }
    let build = "plugins {\n    java\n}\n\nrepositories {\n    mavenCentral()\n}\n\ndependencies {\n    testImplementation(\"org.junit.jupiter:junit-jupiter:5.12.2\")\n    testRuntimeOnly(\"org.junit.platform:junit-platform-launcher\")\n}\n\ntasks.test {\n    useJUnitPlatform()\n}\n";
    let root = gradle_project("gradle-project-broken", &[("app", build), ("lib", build)]);
    let app = root.join("app/src/test/java/demo");
    let lib = root.join("lib/src/test/java/demo");
    write_calc_test(&app, "addsWrong", false);
    std::fs::create_dir_all(&lib).unwrap();
    write_minus_test(&lib);
    let command = "gradle test";
    let since = SystemTime::now();
    run(
        &root,
        &test_report::with_report(Tool::Gradle, command, &root),
    );
    let mut cases = junit(Tool::Gradle, &root, &root, since);
    assert_eq!(
        outcomes(&cases),
        [
            ("adds()".to_owned(), Outcome::Passed),
            ("addsWrong()".to_owned(), Outcome::Failed),
            ("subtractsWrong()".to_owned(), Outcome::Failed),
        ]
    );

    // app의 실패는 이름을 바꿔 고쳤고, lib은 테스트 컴파일이 깨졌다. 실패만 다시는 app에서 "No tests found"로
    // 끝나 테스트 창이 전체를 다시 돌린다.
    write_calc_test(&app, "addsFixed", true);
    std::fs::write(
        lib.join("MinusTest.java"),
        "package demo;\n\nclass MinusTest {\n    깨진 줄\n}\n",
    )
    .unwrap();
    let line = test_report::rerun(Tool::Gradle, command, &failed(&cases)).unwrap();
    let line = test_report::with_report(Tool::Gradle, &line, &root);
    let (ok, output) = run(&root, &format!("{line} 2>&1"));
    assert!(!ok, "{output}");
    assert!(
        test_report::gradle_rerun_found_nothing(Tool::Gradle, &output),
        "{output}"
    );
    std::thread::sleep(std::time::Duration::from_secs(3));
    let since = SystemTime::now();
    let (ok, output) = run(
        &root,
        &test_report::with_report(Tool::Gradle, command, &root),
    );
    assert!(!ok, "lib의 컴파일이 깨져 실패한다\n{output}");
    let mut found = junit(Tool::Gradle, &root, &root, since);
    for file in test_report::gradle_skipped_reports(&root, &output) {
        found.extend(test_report::read_report(&file).unwrap());
    }
    test_report::apply_whole_rerun(Tool::Gradle, &mut cases, found);
    // 돈 app의 결과는 바꾸고(지운 실패는 빠진다), 돌지 못한 lib의 실패는 남긴다.
    assert_eq!(
        outcomes(&cases),
        [
            ("adds()".to_owned(), Outcome::Passed),
            ("addsFixed()".to_owned(), Outcome::Passed),
            ("subtractsWrong()".to_owned(), Outcome::Failed),
        ]
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Gradle로 두 프로젝트의 JUnit 5 테스트를 돌린다(의존성을 받는다). Java 17 이상과 gradle이 필요하다"]
fn gradle_에디터_커서의_테스트는_그_프로젝트의_테스트_작업만_돌린다() {
    if !require("gradle --version") {
        return;
    }
    let build = "plugins {\n    java\n}\n\nrepositories {\n    mavenCentral()\n}\n\ndependencies {\n    testImplementation(\"org.junit.jupiter:junit-jupiter:5.12.2\")\n    testRuntimeOnly(\"org.junit.platform:junit-platform-launcher\")\n}\n\ntasks.test {\n    useJUnitPlatform()\n}\n";
    let root = gradle_project("gradle-test-at", &[("app", build), ("lib", build)]);
    let app = root.join("app/src/test/java/demo");
    write_calc_test(&app, "addsWrong", false);
    let lib = root.join("lib/src/test/java/demo");
    std::fs::create_dir_all(&lib).unwrap();
    write_minus_test(&lib);
    let file = app.join("CalcTest.java");
    let text = std::fs::read_to_string(&file).unwrap();
    let line = text
        .lines()
        .position(|l| l.contains("assertEquals(4"))
        .unwrap();
    let at = ferrite_core::test_at::test_at(&file, &text, line, &root).expect("커서의 테스트");
    let case = Case {
        suite: at.suite,
        name: at.name,
        outcome: Outcome::Passed,
        seconds: None,
        message: None,
        detail: String::new(),
        file: None,
        line: None,
        integration: false,
        task: test_report::gradle_test_task(&file),
        previous: false,
        label: None,
        suite_label: None,
    };
    assert_eq!(case.task.as_deref(), Some(":app:test"));
    // `check`는 `--tests`를 받지 못한다. 작업을 알아 그 작업에만 붙인다(lib은 돌지 않는다).
    let line = test_report::run_only(Tool::Gradle, "gradle check", &[&case], &root).unwrap();
    assert_eq!(line, "gradle :app:test --tests \"demo.CalcTest.addsWrong\"");
    let since = SystemTime::now();
    let (ok, output) = run(
        &root,
        &format!(
            "{} 2>&1",
            test_report::with_report(Tool::Gradle, &line, &root)
        ),
    );
    assert!(!ok, "실패한 테스트라 실패로 끝난다\n{output}");
    assert_eq!(
        outcomes(&junit(Tool::Gradle, &root, &root, since)),
        [("addsWrong()".to_owned(), Outcome::Failed)],
        "{output}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Gradle로 TestNG 테스트(useTestNG)를 돌린다(의존성을 받는다). Java 17 이상과 gradle이 필요하다"]
fn gradle_testng_매개변수_테스트를_줄마다_읽고_실패만_다시() {
    if !require("gradle --version") {
        return;
    }
    let root = gradle_project(
        "gradle-testng",
        &[(
            "app",
            "plugins {\n    java\n}\n\nrepositories {\n    mavenCentral()\n}\n\ndependencies {\n    testImplementation(\"org.testng:testng:7.10.2\")\n}\n\ntasks.test {\n    useTestNG()\n}\n",
        )],
    );
    // Gradle은 줄 번호(0부터)를 먼저, 값을 뒤에 적는다.
    check_testng_data_provider(
        Tool::Gradle,
        &root,
        &root,
        "gradle test",
        ["adds[0](1, 2, 3)", "adds[1](2, 2, 5)"],
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Gradle로 TestNG 묶음 파일(useTestNG의 suites)의 테스트를 돌린다(의존성을 받는다). Java 17 이상과 gradle이 필요하다"]
fn gradle_testng_xml로_돌린_테스트를_읽고_실패만_다시() {
    if !require("gradle --version") {
        return;
    }
    let root = gradle_project(
        "gradle-testng-xml",
        &[(
            "app",
            "plugins {\n    java\n}\n\nrepositories {\n    mavenCentral()\n}\n\ndependencies {\n    testImplementation(\"org.testng:testng:7.10.2\")\n}\n\ntasks.test {\n    useTestNG {\n        suites(\"src/test/resources/testng.xml\")\n    }\n}\n",
        )],
    );
    check_testng_xml(Tool::Gradle, &root, &root.join("app"), &root, "gradle test");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Gradle로 JUnit 5 Suite로 묶은 테스트를 돌린다(의존성을 받는다). Java 17 이상과 gradle이 필요하다"]
fn gradle_junit5_suite로_두_번_돈_테스트를_하나로_읽고_실패만_다시() {
    if !require("gradle --version") {
        return;
    }
    // Gradle은 `@Suite`인 `AllTests`와 그것이 고른 클래스를 모두 돌린다. 묶음으로 돈 것도 제 클래스의 보고서
    // (`TEST-…CalcTest.xml`)에 들어가, 한 보고서에 같은 테스트가 두 번 적힌다.
    let root = gradle_project(
        "gradle-junit5-suite",
        &[(
            "app",
            "plugins {\n    java\n}\n\nrepositories {\n    mavenCentral()\n}\n\ndependencies {\n    testImplementation(\"org.junit.jupiter:junit-jupiter:5.12.2\")\n    testImplementation(\"org.junit.platform:junit-platform-suite\")\n    testRuntimeOnly(\"org.junit.platform:junit-platform-launcher\")\n}\n\ntasks.test {\n    useJUnitPlatform()\n}\n",
        )],
    );
    let java = root.join("app/src/test/java/com/example/board");
    write_junit5_suite(&java);
    let command = "gradle test";
    let run_gradle = |line: &str| {
        let since = SystemTime::now();
        run(&root, &test_report::with_report(Tool::Gradle, line, &root));
        junit(Tool::Gradle, &root, &root, since)
    };
    let twice = run_gradle(command);
    assert_eq!(twice.len(), 8, "묶음과 제 클래스로 두 번");
    let cases = test_report::dedup(twice);
    assert_eq!(
        suite_tests(&cases),
        [
            suite_test("BoardTest", "lists()", Outcome::Passed),
            suite_test("BoardTest", "savesWrong()", Outcome::Failed),
            suite_test("CalcTest", "adds()", Outcome::Passed),
            suite_test("CalcTest", "addsWrong()", Outcome::Failed),
        ]
    );
    let saves = cases.iter().find(|c| c.name == "savesWrong()").unwrap();
    assert_eq!(
        test_line(&root, &root, saves),
        (java.join("BoardTest.java"), 15)
    );
    // 실패만 다시: `--tests`가 고른 메서드만 돈다(묶음으로 다시 돌아도 하나로 모은다).
    let line = test_report::rerun(Tool::Gradle, command, &failed(&cases)).unwrap();
    assert_eq!(
        suite_tests(&test_report::dedup(run_gradle(&line))),
        [
            suite_test("BoardTest", "savesWrong()", Outcome::Failed),
            suite_test("CalcTest", "addsWrong()", Outcome::Failed),
        ],
        "{line}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Gradle로 단위 테스트와 통합 테스트 작업(JVM Test Suite)을 돌린다(의존성을 받는다). Java 17 이상과 gradle이 필요하다"]
fn gradle_통합_테스트_작업도_돌리고_작업마다_실패만_다시() {
    if !require("gradle --version") {
        return;
    }
    // `check`가 단위 테스트(`test`)와 통합 테스트(`integrationTest`) 작업을 다 돌린다.
    let root = gradle_project(
        "gradle-it",
        &[(
            "app",
            "plugins {\n    java\n}\n\nrepositories {\n    mavenCentral()\n}\n\ntesting {\n    suites {\n        val test by getting(JvmTestSuite::class) {\n            useJUnitJupiter(\"5.11.4\")\n        }\n        register<JvmTestSuite>(\"integrationTest\") {\n            useJUnitJupiter(\"5.11.4\")\n            dependencies {\n                implementation(project())\n            }\n        }\n    }\n}\n\ntasks.named(\"check\") {\n    dependsOn(testing.suites.named(\"integrationTest\"))\n}\n",
        )],
    );
    let write = |dir: &str, class: &str, body: &str| {
        let java = root.join(dir).join("com/example/board");
        std::fs::create_dir_all(&java).unwrap();
        std::fs::write(
            java.join(format!("{class}.java")),
            format!("package com.example.board;\n\nimport static org.junit.jupiter.api.Assertions.assertEquals;\n\nimport org.junit.jupiter.api.Test;\n\nclass {class} {{\n{body}}}\n"),
        )
        .unwrap();
    };
    write(
        "app/src/test/java",
        "CalcTest",
        "    @Test\n    void adds() {\n        assertEquals(3, 1 + 2);\n    }\n\n    @Test\n    void addsWrong() {\n        assertEquals(4, 1 + 2, \"더하기\");\n    }\n",
    );
    write(
        "app/src/integrationTest/java",
        "BoardIT",
        "    @Test\n    void lists() {\n        assertEquals(2, 1 + 1);\n    }\n\n    @Test\n    void savesWrong() {\n        assertEquals(\"저장\", \"삭제\", \"게시글 저장\");\n    }\n",
    );
    let command = "gradle check";
    assert_eq!(Tool::of(command), Some(Tool::Gradle));
    let since = SystemTime::now();
    let (ok, _) = run(
        &root,
        &test_report::with_report(Tool::Gradle, command, &root),
    );
    assert!(!ok);
    let cases = junit(Tool::Gradle, &root, &root, since);
    let tasks = |cases: &[Case]| {
        let mut found: Vec<(String, Outcome, String)> = cases
            .iter()
            .map(|c| {
                (
                    c.name.clone(),
                    c.outcome,
                    c.task.clone().unwrap_or_default(),
                )
            })
            .collect();
        found.sort_by(|a, b| a.0.cmp(&b.0));
        found
    };
    let task = |name: &str, outcome, task: &str| (name.to_owned(), outcome, task.to_owned());
    assert_eq!(
        tasks(&cases),
        [
            task("adds()", Outcome::Passed, ":app:test"),
            task("addsWrong()", Outcome::Failed, ":app:test"),
            task("lists()", Outcome::Passed, ":app:integrationTest"),
            task("savesWrong()", Outcome::Failed, ":app:integrationTest"),
        ]
    );

    // `check`에는 `--tests`를 붙이지 못한다. 실패한 작업마다 그 작업의 실패만 다시 돌린다.
    let rerun_failed = |failed: &[&Case]| {
        // 보고서는 고친 시각으로 고르고 2초 앞당겨 보므로(FAT), 바로 앞 실행이 끝 무렵 남긴 보고서가 섞인다.
        // 돌지 않은 작업의 보고서가 남지 않게 지우고 돌린다.
        std::fs::remove_dir_all(root.join("app/build/test-results")).unwrap();
        let since = SystemTime::now();
        let line = test_report::rerun(Tool::Gradle, command, failed).unwrap();
        let (ok, output) = run(&root, &test_report::with_report(Tool::Gradle, &line, &root));
        assert!(!ok, "{line}\n{output}");
        tasks(&junit(Tool::Gradle, &root, &root, since))
    };
    assert_eq!(
        rerun_failed(&failed(&cases)),
        [
            task("addsWrong()", Outcome::Failed, ":app:test"),
            task("savesWrong()", Outcome::Failed, ":app:integrationTest"),
        ]
    );
    // 통합 테스트만 실패: 단위 테스트 작업은 돌지 않는다.
    let only_it: Vec<&Case> = failed(&cases)
        .into_iter()
        .filter(|c| c.task.as_deref() == Some(":app:integrationTest"))
        .collect();
    assert_eq!(
        rerun_failed(&only_it),
        [task(
            "savesWrong()",
            Outcome::Failed,
            ":app:integrationTest"
        )]
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Gradle로 JUnit 5 테스트를 돌린다(의존성을 받는다). Java 17 이상과 gradle이 필요하다"]
fn gradle_설정이_폴더를_바꾼_프로젝트와_품은_빌드의_실패만_다시() {
    if !require("gradle --version") {
        return;
    }
    // app은 modules/application에 있고(설정이 폴더를 적었다), lib(품은 빌드, Groovy DSL)의 core도 루트에서 돌린다.
    let root = temp_dir("gradle-dirs");
    let build = "plugins {\n    id 'java'\n}\n\nrepositories {\n    mavenCentral()\n}\n\ndependencies {\n    testImplementation 'org.junit.jupiter:junit-jupiter:5.11.4'\n    testRuntimeOnly 'org.junit.platform:junit-platform-launcher'\n}\n\ntest {\n    useJUnitPlatform()\n}\n";
    let files = [
        (
            "settings.gradle.kts",
            "rootProject.name = \"board\"\ninclude(\"app\")\nproject(\":app\").projectDir = file(\"modules/application\")\nincludeBuild(\"lib\")\n".to_owned(),
        ),
        ("gradle.properties", "org.gradle.daemon=false\n".to_owned()),
        ("modules/application/build.gradle", build.to_owned()),
        ("lib/settings.gradle", "rootProject.name = 'libroot'\ninclude 'core'\n".to_owned()),
        ("lib/core/build.gradle", build.to_owned()),
    ];
    for (file, text) in files {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    for (dir, class) in [("modules/application", "AppTest"), ("lib/core", "CoreTest")] {
        let java = root.join(dir).join("src/test/java/demo");
        std::fs::create_dir_all(&java).unwrap();
        std::fs::write(
            java.join(format!("{class}.java")),
            format!("package demo;\n\nimport static org.junit.jupiter.api.Assertions.assertEquals;\n\nimport org.junit.jupiter.api.Test;\n\nclass {class} {{\n    @Test\n    void ok() {{\n        assertEquals(3, 1 + 2);\n    }}\n\n    @Test\n    void wrong() {{\n        assertEquals(4, 1 + 2);\n    }}\n}}\n"),
        )
        .unwrap();
    }
    let command = "gradle test :lib:core:test --continue";
    assert_eq!(Tool::of(command), Some(Tool::Gradle));
    let since = SystemTime::now();
    let (ok, output) = run(
        &root,
        &test_report::with_report(Tool::Gradle, command, &root),
    );
    assert!(!ok, "{output}");
    let tasks = |cases: &[Case]| {
        let mut found: Vec<(String, String, Outcome, String)> = cases
            .iter()
            .map(|c| {
                let class = c.suite.rsplit('.').next().unwrap_or_default().to_owned();
                (
                    class,
                    c.name.clone(),
                    c.outcome,
                    c.task.clone().unwrap_or_default(),
                )
            })
            .collect();
        found.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        found
    };
    let case = |class: &str, name: &str, outcome, task: &str| {
        (class.to_owned(), name.to_owned(), outcome, task.to_owned())
    };
    let cases = junit(Tool::Gradle, &root, &root, since);
    assert_eq!(
        tasks(&cases),
        [
            case("AppTest", "ok()", Outcome::Passed, ":app:test"),
            case("AppTest", "wrong()", Outcome::Failed, ":app:test"),
            case("CoreTest", "ok()", Outcome::Passed, ":lib:core:test"),
            case("CoreTest", "wrong()", Outcome::Failed, ":lib:core:test"),
        ]
    );
    // 실패만 다시: 작업마다 그 작업의 실패만 돈다(폴더 이름으로 셈한 `:modules:application:test`·`:core:test`는
    // Gradle이 찾지 못한다).
    for dir in ["modules/application", "lib/core"] {
        std::fs::remove_dir_all(root.join(dir).join("build/test-results")).unwrap();
    }
    let since = SystemTime::now();
    let line = test_report::rerun(Tool::Gradle, command, &failed(&cases)).unwrap();
    let (ok, output) = run(&root, &test_report::with_report(Tool::Gradle, &line, &root));
    assert!(!ok, "{line}\n{output}");
    assert_eq!(
        tasks(&junit(Tool::Gradle, &root, &root, since)),
        [
            case("AppTest", "wrong()", Outcome::Failed, ":app:test"),
            case("CoreTest", "wrong()", Outcome::Failed, ":lib:core:test"),
        ],
        "{line}\n{output}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Gradle로 Kotlin·Scala의 JUnit 5 테스트를 돌린다(컴파일러와 의존성을 받는다). Java 17 이상과 gradle이 필요하다"]
fn gradle_kotlin_scala_테스트의_줄과_실패만_다시() {
    if !require("gradle --version") {
        return;
    }
    let common = "\n\nrepositories {\n    mavenCentral()\n}\n\ndependencies {\n    testImplementation(\"org.junit.jupiter:junit-jupiter:5.11.4\")\n    testRuntimeOnly(\"org.junit.platform:junit-platform-launcher\")\n}\n\ntasks.test {\n    useJUnitPlatform()\n}\n";
    let kotlin = format!("plugins {{\n    kotlin(\"jvm\") version \"2.3.0\"\n}}{common}");
    let scala = format!(
        "plugins {{\n    scala\n}}{common}\ndependencies {{\n    implementation(\"org.scala-lang:scala-library:2.13.16\")\n}}\n"
    );
    let root = gradle_project("gradle-jvm", &[("kt", &kotlin), ("sc", &scala)]);
    // Kotlin 관례대로 공통 루트 패키지(`com.example.board`)를 폴더에서 뺐다. 이름은 백틱으로 빈칸과 괄호를 넣었다.
    let kt = root.join("kt/src/test/kotlin");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(
        kt.join("CalcTest.kt"),
        "package com.example.board\n\nimport org.junit.jupiter.api.Assertions.assertEquals\nimport org.junit.jupiter.api.Test\n\nclass CalcTest {\n    @Test\n    fun `adds numbers`() {\n        assertEquals(3, 1 + 2)\n    }\n\n    @Test\n    fun `adds wrong numbers`() {\n        assertEquals(4, 1 + 2, \"더하기\")\n    }\n\n    @Test\n    fun `adds (big) numbers`() {\n        assertEquals(400, 100 + 200, \"큰 수\")\n    }\n}\n",
    )
    .unwrap();
    // Scala는 람다(`$anonfun$`) 안에서 실패한다.
    let sc = root.join("sc/src/test/scala/com/example/board");
    std::fs::create_dir_all(&sc).unwrap();
    std::fs::write(
        sc.join("CalcSuite.scala"),
        "package com.example.board\n\nimport org.junit.jupiter.api.Assertions.assertEquals\nimport org.junit.jupiter.api.Test\n\nclass CalcSuite {\n  @Test\n  def adds(): Unit = assertEquals(3, 1 + 2)\n\n  @Test\n  def addsWrong(): Unit =\n    List(1).foreach(n => assertEquals(4, n + 2, \"더하기\"))\n}\n",
    )
    .unwrap();
    let command = "gradle test";
    let since = SystemTime::now();
    let (ok, _) = run(
        &root,
        &test_report::with_report(Tool::Gradle, command, &root),
    );
    assert!(!ok, "실패한 테스트가 있으면 gradle이 실패한다");
    let cases = junit(Tool::Gradle, &root, &root, since);
    for case in failed(&cases) {
        eprintln!("[{} {}]\n{}", case.suite, case.name, case.detail);
    }
    assert_eq!(
        outcomes(&cases),
        [
            ("adds (big) numbers()".to_owned(), Outcome::Failed),
            ("adds numbers()".to_owned(), Outcome::Passed),
            ("adds wrong numbers()".to_owned(), Outcome::Failed),
            ("adds()".to_owned(), Outcome::Passed),
            ("addsWrong()".to_owned(), Outcome::Failed),
        ]
    );
    let line = |name: &str| test_line(&root, &root, cases.iter().find(|c| c.name == name).unwrap());
    assert_eq!(line("adds wrong numbers()"), (kt.join("CalcTest.kt"), 14));
    assert_eq!(line("adds (big) numbers()"), (kt.join("CalcTest.kt"), 19));
    assert_eq!(line("addsWrong()"), (sc.join("CalcSuite.scala"), 12));

    // 실패만 다시(앱처럼 보고서 옵션을 붙인다). 빈칸 든 이름도 `--tests`로 걸러진다.
    let again = |cases: &[&Case]| {
        // 보고서는 고친 시각으로 고르고 2초 앞당겨 보므로(FAT), 바로 앞 실행이 끝 무렵 남긴 다른 작업의
        // 보고서가 섞인다. 돌지 않은 작업의 보고서가 남지 않게 지우고 돌린다.
        for project in ["kt", "sc"] {
            let _ = std::fs::remove_dir_all(root.join(project).join("build/test-results"));
        }
        let since = SystemTime::now();
        let rerun = test_report::rerun(Tool::Gradle, command, cases).unwrap();
        let (ok, _) = run(
            &root,
            &test_report::with_report(Tool::Gradle, &rerun, &root),
        );
        assert!(!ok);
        outcomes(&junit(Tool::Gradle, &root, &root, since))
    };
    assert_eq!(
        again(&failed(&cases)),
        [
            ("adds (big) numbers()".to_owned(), Outcome::Failed),
            ("adds wrong numbers()".to_owned(), Outcome::Failed),
            ("addsWrong()".to_owned(), Outcome::Failed),
        ],
        "실패한 것만 다시"
    );
    // 이름 안의 괄호는 메서드 이름이라 그 테스트만 돈다(예전에는 `adds `까지 잘라 아무것도 고르지 못했다).
    let big: Vec<&Case> = failed(&cases)
        .into_iter()
        .filter(|c| c.name == "adds (big) numbers()")
        .collect();
    assert_eq!(
        again(&big),
        [("adds (big) numbers()".to_owned(), Outcome::Failed)]
    );
    // 한 하위 프로젝트에만 실패가 있으면 그 작업(`:sc:test`)만 돈다.
    let scala: Vec<&Case> = failed(&cases)
        .into_iter()
        .filter(|c| c.name == "addsWrong()")
        .collect();
    assert_eq!(again(&scala), [("addsWrong()".to_owned(), Outcome::Failed)]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Gradle로 JUnit 5 테스트를 한글 경로의 Gradle 홈으로 돌린다(의존성은 기본 Gradle 홈의 캐시에서 읽고, 없으면 그 홈에 새로 받는다). Java 18 이상과 gradle이 필요하다"]
fn gradle_홈이_한글_경로면_windows에서_테스트_jvm이_뜨지_못한_것을_알아본다() {
    if !require("gradle --version") {
        return;
    }
    // 프로젝트 경로는 영문이고 Gradle 홈만 한글이다(Windows 사용자 이름이 한글이면 기본 홈이 그렇다).
    let root = gradle_project(
        "gradle-home",
        &[(
            "app",
            "plugins {\n    java\n}\n\nrepositories {\n    mavenCentral()\n}\n\ndependencies {\n    testImplementation(\"org.junit.jupiter:junit-jupiter:5.11.4\")\n    testRuntimeOnly(\"org.junit.platform:junit-platform-launcher\")\n}\n\ntasks.test {\n    useJUnitPlatform()\n}\n",
        )],
    );
    let java = root.join("app/src/test/java/com/example/board");
    std::fs::create_dir_all(&java).unwrap();
    std::fs::write(
        java.join("CalcTest.java"),
        "package com.example.board;\n\nimport static org.junit.jupiter.api.Assertions.assertEquals;\n\nimport org.junit.jupiter.api.Test;\n\nclass CalcTest {\n    @Test\n    void adds() {\n        assertEquals(3, 1 + 2);\n    }\n}\n",
    )
    .unwrap();
    let home = temp_dir("그레이들 홈");
    // 빈 홈이라 JUnit을 Maven Central에서 새로 받는다. 홈을 바꾸면 CI가 `~/.gradle`에 둔 받기 재시도 설정을 읽지
    // 않아 429(Too Many Requests)에 바로 깨졌으니 이 홈에도 같은 설정을 둔다.
    std::fs::write(
        home.join("gradle.properties"),
        "systemProp.org.gradle.internal.repository.max.retries=6\nsystemProp.org.gradle.internal.repository.initial.backoff=2000\n",
    )
    .unwrap();
    // 그래도 CI에서 첫 POM부터 429가 2분 넘게 이어져 깨졌다(2026-12-16~17 #269·#277·#287). 기본 Gradle 홈의
    // 캐시(CI는 setup-gradle이 main의 것을 되살리고, 앞선 Gradle 시험이 같은 JUnit을 받아 둔다)를 읽기 전용
    // 의존성 캐시로 주어 받기 자체를 없앤다. Gradle의 작업자 클래스는 여전히 한글 홈에 생기므로 재현은 그대로다.
    let ro_cache = test_report::gradle_user_home(&Default::default())
        .map(|default| default.join("caches"))
        .filter(|caches| caches.join("modules-2").is_dir());
    let env = std::collections::BTreeMap::from([(
        "GRADLE_USER_HOME".to_owned(),
        home.to_string_lossy().into_owned(),
    )]);
    assert_eq!(test_report::gradle_user_home(&env), Some(home.clone()));
    let since = SystemTime::now();
    // 테스트 창처럼 표준 출력과 오류를 함께 받는다(테스트 JVM이 뜨지 못한 까닭은 출력에만 나온다).
    let gradle_test = || {
        #[cfg(windows)]
        let mut command = {
            use std::os::windows::process::CommandExt;
            let mut command = Command::new("cmd.exe");
            command.args(["/d", "/s", "/c"]).raw_arg("\"gradle test\"");
            command
        };
        #[cfg(not(windows))]
        let mut command = {
            let mut command = Command::new("sh");
            command.args(["-c", "gradle test"]);
            command
        };
        command.current_dir(&root).env("GRADLE_USER_HOME", &home);
        if let Some(caches) = &ro_cache {
            command.env("GRADLE_RO_DEP_CACHE", caches);
        }
        let output = command.output().unwrap();
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    };
    // 빈 홈이라 JUnit을 Maven Central에서 새로 받는다. 429(Too Many Requests)는 Gradle의 받기 재시도 설정으로도
    // 넘지 못했으니(CI에서 22초 만에 깨졌다) 기다렸다 처음부터 다시 돌린다.
    let mut output = gradle_test();
    for wait in [30, 90] {
        if !output.contains("status code 429") {
            break;
        }
        eprintln!("> gradle test: 429라 {wait}초 뒤 다시\n{output}");
        std::thread::sleep(std::time::Duration::from_secs(wait));
        output = gradle_test();
    }
    // 그래도 429면 테스트 JVM까지 가지 못해 무엇도 확인할 수 없다. 받기가 막힌 것뿐이라 실패 대신 건너뛴다
    // (429가 아닌 받기 실패나 보고서 없음은 아래에서 그대로 깨진다).
    if output.contains("status code 429") {
        eprintln!(
            "> gradle test: Maven Central이 끝내 429라 건너뜀(읽기 전용 캐시 {ro_cache:?})\n{output}"
        );
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&home);
        return;
    }
    // 보고서가 없으면 까닭이 여기에만 있다(캐시에 없으면 JUnit을 새로 받는다).
    eprintln!("> gradle test\n{output}");
    let cases = junit(Tool::Gradle, &root, &root, since);
    let problem = test_report::gradle_path_problem(Tool::Gradle, &root, &home, &cases, &output);
    if cfg!(windows) {
        // JDK 18 이상이 Gradle이 UTF-8로 적은 클래스 경로 파일을 시스템 코드 페이지로 읽어, Gradle 홈에 받아 둔
        // Gradle의 클래스부터 찾지 못한다.
        assert_eq!(
            problem,
            Some(test_report::GradlePathProblem::Home(home.clone())),
            "{output}"
        );
    } else {
        assert_eq!(problem, None);
        assert_eq!(outcomes(&cases), [("adds()".to_owned(), Outcome::Passed)]);
    }
    let _ = std::fs::remove_dir_all(&root);
    for _ in 0..20 {
        if !home.exists() || std::fs::remove_dir_all(&home).is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

#[test]
#[ignore = "Gradle로 의존성 나무를 푼다(의존성의 POM을 받는다). Java 17 이상과 gradle이 필요하다"]
fn gradle_dependencies로_전이_의존과_고른_버전을_읽는다() {
    use ferrite_core::vuln::manifest;

    if !require("gradle --version") {
        return;
    }
    // app: log4j-slf4j-impl이 끌어오는 slf4j-api 1.7.x는 직접 의존(2.0.9)으로 올라간다(`-> 2.0.9`).
    // lib: BOM이 버전을 정하는 의존(`-> 5.11.4`)과 BOM 아래 버전 제약(`(c)`).
    let root = gradle_project(
        "gradle-deps",
        &[
            (
                "app",
                "plugins {\n    java\n}\n\nrepositories {\n    mavenCentral()\n}\n\ndependencies {\n    implementation(project(\":lib\"))\n    implementation(\"org.apache.logging.log4j:log4j-slf4j-impl:2.20.0\")\n    implementation(\"org.slf4j:slf4j-api:2.0.9\")\n    testImplementation(\"org.junit.jupiter:junit-jupiter:5.11.4\")\n}\n",
            ),
            (
                "lib",
                "plugins {\n    `java-library`\n}\n\nrepositories {\n    mavenCentral()\n}\n\ndependencies {\n    api(platform(\"org.junit:junit-bom:5.11.4\"))\n    api(\"org.junit.jupiter:junit-jupiter-api\")\n}\n",
            ),
        ],
    );
    // 루트에는 빌드 파일이 없다. 하위 프로젝트마다 그 폴더에서 돌린다(그 프로젝트의 나무만 낸다).
    let manifests = manifest::find(&root);
    assert_eq!(
        manifests.iter().map(|m| m.path.clone()).collect::<Vec<_>>(),
        [
            root.join("app").join("build.gradle.kts"),
            root.join("lib").join("build.gradle.kts")
        ]
    );
    let deps = |m: &manifest::Manifest| {
        let line = m.command(&root, &root.join("unused")).unwrap();
        let (ok, stdout) = run(m.path.parent().unwrap(), &line);
        assert!(ok, "의존성 나무");
        m.read(Some(&stdout)).unwrap()
    };
    let find = |deps: &[ferrite_core::vuln::Dependency], name: &str| {
        let mut found: Vec<(String, usize, Option<String>)> = deps
            .iter()
            .filter(|d| d.name == name)
            .map(|d| (d.version.clone(), d.line, d.via.clone()))
            .collect();
        found.sort();
        found
    };
    let at = |version: &str, line: usize, via: Option<&str>| {
        (version.to_owned(), line, via.map(str::to_owned))
    };

    let app = deps(&manifests[0]);
    let impl_ = Some("org.apache.logging.log4j:log4j-slf4j-impl");
    assert_eq!(
        find(&app, "org.apache.logging.log4j:log4j-core"),
        [at("2.20.0", 10, impl_)],
        "실행 때 끌어오는 전이 의존은 직접 의존 줄에"
    );
    assert_eq!(
        find(&app, "org.slf4j:slf4j-api"),
        [at("2.0.9", 10, impl_), at("2.0.9", 11, None)],
        "Gradle이 고른 버전"
    );
    assert_eq!(
        find(&app, "org.junit.jupiter:junit-jupiter-api"),
        [at("5.11.4", 9, Some("project :lib"))],
        "하위 프로젝트가 끌어온 것은 그 프로젝트 줄에(BOM의 제약은 빼고)"
    );
    assert!(
        find(&app, "org.junit.jupiter:junit-jupiter").is_empty(),
        "테스트 의존은 runtimeClasspath에 없다"
    );

    let lib = deps(&manifests[1]);
    assert_eq!(
        find(&lib, "org.junit.jupiter:junit-jupiter-api"),
        [at("5.11.4", 10, None)],
        "BOM이 정한 버전"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "pytest가 필요하다"]
fn pytest_junitxml_보고서와_실패만_다시() {
    if !require("python -m pytest --version") {
        return;
    }
    let root = temp_dir("pytest");
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(
        root.join("tests/test_calc.py"),
        "import pytest\n\n\ndef add(a, b):\n    return a + b\n\n\ndef test_add():\n    assert add(1, 2) == 3\n\n\ndef test_fail():\n    assert add(1, 2) == 4\n\n\n@pytest.mark.skip(reason=\"later\")\ndef test_skip():\n    pass\n",
    )
    .unwrap();
    let report = root.join("reports");
    std::fs::create_dir_all(&report).unwrap();
    // 실패만 다시(--lf)는 지난 실패를 pytest 캐시(.pytest_cache)에서 읽는다.
    let command = "python -m pytest -q";
    let since = SystemTime::now();
    run(
        &root,
        &test_report::with_report(Tool::Pytest, command, &report),
    );
    let cases = junit(Tool::Pytest, &root, &report, since);
    assert_eq!(
        outcomes(&cases),
        [
            ("test_add".to_owned(), Outcome::Passed),
            ("test_fail".to_owned(), Outcome::Failed),
            ("test_skip".to_owned(), Outcome::Skipped),
        ]
    );
    let fail = cases.iter().find(|c| c.name == "test_fail").unwrap();
    let (path, line) = test_line(&root, &root, fail);
    assert!(
        path.ends_with("test_calc.py") && path.is_file(),
        "{}",
        path.display()
    );
    assert_eq!(line, 13);

    let since = SystemTime::now();
    let rerun = test_report::rerun(Tool::Pytest, command, &failed(&cases)).unwrap();
    run(
        &root,
        &test_report::with_report(Tool::Pytest, &rerun, &report),
    );
    let again = junit(Tool::Pytest, &root, &report, since);
    assert_eq!(
        outcomes(&again),
        [("test_fail".to_owned(), Outcome::Failed)],
        "실패한 것만 다시"
    );
    // 실패한 테스트의 이름을 바꿔 고치면 `--lf`는 지난 실패를 찾지 못해 모두 돌린다. 테스트 창은 그 결과로 앞 결과를
    // 바꾼다(실패한 것은 하나도 돌지 않았다).
    std::fs::write(
        root.join("tests/test_calc.py"),
        "import pytest\n\n\ndef add(a, b):\n    return a + b\n\n\ndef test_add():\n    assert add(1, 2) == 3\n\n\ndef test_fixed():\n    assert add(1, 2) == 3\n\n\n@pytest.mark.skip(reason=\"later\")\ndef test_skip():\n    pass\n",
    )
    .unwrap();
    std::thread::sleep(std::time::Duration::from_secs(3));
    let since = SystemTime::now();
    let (ok, output) = run(
        &root,
        &test_report::with_report(Tool::Pytest, &rerun, &report),
    );
    assert!(ok, "{rerun}\n{output}");
    let renamed = junit(Tool::Pytest, &root, &report, since);
    assert_eq!(
        outcomes(&renamed),
        [
            ("test_add".to_owned(), Outcome::Passed),
            ("test_fixed".to_owned(), Outcome::Passed),
            ("test_skip".to_owned(), Outcome::Skipped),
        ],
        "{output}"
    );
    // 테스트 창은 지난 실패(`test_fail`)를 빼고 이 결과를 넣는다.
    let mut shown = cases.clone();
    test_report::apply_rerun(Tool::Pytest, Some(0), "", &mut shown, renamed);
    assert_eq!(
        outcomes(&shown),
        [
            ("test_add".to_owned(), Outcome::Passed),
            ("test_fixed".to_owned(), Outcome::Passed),
            ("test_skip".to_owned(), Outcome::Skipped),
        ]
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "pytest가 필요하다"]
fn pytest_하위_폴더_프로젝트를_그_폴더에서_루트의_가상_환경으로_돌린다() {
    if !require("python -m pytest --version") {
        return;
    }
    // 루트는 Python 프로젝트가 아니고 `backend/`가 그렇다. 가상 환경은 루트에 있다(pytest는 시스템 것을 쓰게
    // `--system-site-packages`로 만들어 받지 않는다).
    let root = temp_dir("pytest-subdir");
    let backend = root.join("backend");
    std::fs::create_dir_all(backend.join("app")).unwrap();
    std::fs::create_dir_all(backend.join("tests")).unwrap();
    assert!(run(&root, "python -m venv --system-site-packages .venv").0);
    std::fs::write(backend.join("requirements.txt"), "").unwrap();
    std::fs::write(backend.join("pytest.ini"), "[pytest]\n").unwrap();
    std::fs::write(backend.join("app/__init__.py"), "").unwrap();
    std::fs::write(
        backend.join("app/calc.py"),
        "def add(a, b):\n    return a + b\n",
    )
    .unwrap();
    // 작업 폴더가 `backend/`여야 `app`을 가져오고, 루트 가상 환경의 Python으로 돌아야 한다.
    std::fs::write(
        backend.join("tests/test_api.py"),
        "import sys\n\nfrom app.calc import add\n\n\ndef test_add():\n    assert add(41, 1) == 42\n\n\ndef test_venv():\n    assert \".venv\" in sys.executable, sys.executable\n",
    )
    .unwrap();
    let config = ferrite_core::run::detect(&root)
        .into_iter()
        .find(|c| c.name.ends_with("-m pytest (backend)"))
        .expect("backend의 pytest 구성");
    let dir = config.working_directory(&root);
    assert_eq!(dir, backend);
    let report = root.join("reports");
    std::fs::create_dir_all(&report).unwrap();
    let since = SystemTime::now();
    run(
        &dir,
        &test_report::with_report(Tool::Pytest, &config.command, &report),
    );
    let cases = junit(Tool::Pytest, &dir, &report, since);
    assert_eq!(
        outcomes(&cases),
        [
            ("test_add".to_owned(), Outcome::Passed),
            ("test_venv".to_owned(), Outcome::Passed),
        ],
        "{cases:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// 화면(루트)과 나눈 하위 폴더 프로젝트의 자동 구성 하나(이름이 `… (폴더)`로 끝난다).
fn subdir_config(root: &Path, name: &str) -> ferrite_core::run::RunConfig {
    ferrite_core::run::detect(root)
        .into_iter()
        .find(|c| c.name == name)
        .unwrap_or_else(|| panic!("{name} 구성"))
}

#[test]
#[ignore = "cargo로 의존 없는 패키지를 빌드해 돌린다"]
fn cargo_하위_폴더_패키지를_그_폴더에서_돌린다() {
    if !require("cargo --version") {
        return;
    }
    // 화면(루트)과 나눈 `native/`의 따로 선 Cargo 패키지. 실행 파일은 작업 폴더의 파일을 읽는다.
    let root = temp_dir("cargo-subdir");
    std::fs::write(root.join("package.json"), "{}").unwrap();
    let native = root.join("native");
    std::fs::create_dir_all(native.join("src")).unwrap();
    std::fs::write(
        native.join("Cargo.toml"),
        "[package]\nname = \"native\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(native.join("greeting.txt"), "hello\n").unwrap();
    std::fs::write(
        native.join("src/main.rs"),
        "fn main() {\n    let note = std::fs::read_to_string(\"greeting.txt\").unwrap();\n    println!(\"note={}\", note.trim());\n}\n",
    )
    .unwrap();
    let config = subdir_config(&root, "cargo run (native)");
    let dir = config.working_directory(&root);
    assert_eq!(dir, native);
    let (ok, stdout) = run(&dir, &config.command);
    assert!(ok, "그 폴더에서 빌드해 돈다");
    assert!(stdout.contains("note=hello"), "{stdout}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "cargo로 의존 없는 작업 공간을 빌드해 돌린다"]
fn cargo_작업_공간의_디버그와_실행_구성은_실행_파일을_하나씩_고른다() {
    if !require("cargo --version") {
        return;
    }
    // 하위 폴더 `native/`의 작업 공간: 실행 파일 둘(이름을 바꾼 것과 src/bin)을 둔 패키지와 라이브러리 패키지.
    let root = temp_dir("cargo-debug");
    let native = root.join("native");
    let show = "fn main() {\n    println!(\"{} {}\", NAME, core_lib::note());\n}\n";
    for (file, text) in [
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n".to_owned(),
        ),
        ("greeting.txt", "hello\n".to_owned()),
        (
            "crates/cli/Cargo.toml",
            "[package]\nname = \"cli\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[[bin]]\nname = \"renamed\"\npath = \"src/main.rs\"\n\n[dependencies]\ncore_lib = { path = \"../core\" }\n"
                .to_owned(),
        ),
        (
            "crates/cli/src/main.rs",
            format!("const NAME: &str = \"main\";\n{show}"),
        ),
        (
            "crates/cli/src/bin/extra.rs",
            format!("const NAME: &str = \"extra\";\n{show}"),
        ),
        (
            "crates/core/Cargo.toml",
            "[package]\nname = \"core_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n".to_owned(),
        ),
        (
            "crates/core/src/lib.rs",
            "pub fn note() -> String {\n    std::fs::read_to_string(\"greeting.txt\").unwrap_or_default().trim().to_owned()\n}\n"
                .to_owned(),
        ),
    ] {
        let path = native.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    // 구성의 빌드 명령을 돌리고, 구성의 작업 폴더에서 그 프로그램을 띄운다.
    let output = |root: &Path, file: &Path| -> Vec<String> {
        ferrite_core::debug_config::detect(Some(file), root)
            .iter()
            .map(|config| {
                let (ok, built) = run(root, config.build.as_deref().unwrap());
                assert!(ok, "{:?}", config.build);
                let mut arguments = config.resolved_arguments(root, Some(file)).unwrap();
                ferrite_core::debug_config::use_built_program(&mut arguments, &built).unwrap();
                let output = std::process::Command::new(arguments["program"].as_str().unwrap())
                    .current_dir(arguments["cwd"].as_str().unwrap())
                    .output()
                    .unwrap_or_else(|e| panic!("{arguments}: {e}"));
                String::from_utf8_lossy(&output.stdout).trim().to_owned()
            })
            .collect()
    };
    assert_eq!(
        output(&root, &native.join("crates/cli/src/main.rs")),
        ["main hello"]
    );
    assert_eq!(
        output(&root, &native.join("crates/cli/src/bin/extra.rs")),
        ["extra hello"]
    );
    assert_eq!(
        output(&root, &native.join("crates/core/src/lib.rs")),
        ["main hello", "extra hello"],
        "라이브러리의 파일이면 작업 공간의 실행 파일들"
    );
    // 실행 구성도 실행 파일마다 하나다(`cargo run`만으로는 어느 것인지 몰라 실패한다).
    assert!(!run(&native, "cargo run").0);
    for (name, expected) in [("renamed", "main hello"), ("extra", "extra hello")] {
        let config = subdir_config(&root, &format!("cargo run -p cli --bin {name} (native)"));
        let (ok, stdout) = run(&config.working_directory(&root), &config.command);
        assert!(ok && stdout.trim() == expected, "{name}: {stdout}");
    }
    // 작업 공간의 패키지 폴더만 열었을 때: 작업 폴더는 그 폴더라 greeting.txt가 없다.
    let cli = native.join("crates/cli");
    assert_eq!(output(&cli, &cli.join("src/main.rs")), ["main"]);
    // 빌드 폴더와 대상을 정해 두어 실행 파일이 `target/debug`에 없는 프로젝트.
    let (_, version) = run(&root, "rustc -vV");
    let host = version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .unwrap();
    std::fs::create_dir_all(native.join(".cargo")).unwrap();
    std::fs::write(
        native.join(".cargo/config.toml"),
        format!("[build]\ntarget-dir = \"../빌드 결과\"\ntarget = \"{host}\"\n"),
    )
    .unwrap();
    std::fs::remove_dir_all(native.join("target")).unwrap();
    assert_eq!(
        output(&root, &native.join("crates/core/src/lib.rs")),
        ["main hello", "extra hello"]
    );
    assert!(!native.join("target").exists());
    assert!(root.join("빌드 결과").join(host).is_dir());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "cargo로 의존 없는 작업 공간의 테스트를 빌드해 돌린다"]
fn cargo_test의_결과를_읽고_실패만_고른_것만_다시_돌린다() {
    if !require("cargo --version") {
        return;
    }
    // 폴더와 이름이 다른 패키지(라이브러리·실행 파일·통합 테스트·문서 예제)와 다른 패키지 하나.
    let root = temp_dir("cargo-test");
    let write = |file: &str, text: &str| {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n",
    );
    let package = |name: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n")
    };
    write("crates/one/Cargo.toml", &package("calc-lib"));
    write("crates/two/Cargo.toml", &package("two"));
    write("crates/two/src/lib.rs", "#[test]\nfn 다른_패키지() {}\n");
    let library = |expected: i32| {
        format!(
            "/// ```\n/// assert_eq!(calc_lib::add(1, 2), {expected});\n/// ```\npub fn add(a: i32, b: i32) -> i32 {{\n    a + b\n}}\n\n#[cfg(test)]\nmod tests {{\n    #[test]\n    fn 더한다() {{\n        println!(\"숨은 출력\");\n        assert_eq!(super::add(1, 2), {expected}, \"합\");\n    }}\n    #[test]\n    fn 맞는다() {{}}\n    #[test]\n    #[ignore = \"느림\"]\n    fn 건너뛴다() {{}}\n}}\n"
        )
    };
    write("crates/one/src/lib.rs", &library(4));
    write(
        "crates/one/src/main.rs",
        "fn main() {}\n\n#[test]\nfn 실행_파일의_테스트() {}\n",
    );
    write(
        "crates/one/tests/crash.rs",
        "#[test]\nfn 중단한다() {\n    std::process::abort();\n}\n",
    );
    let config = ferrite_core::run::detect(&root)
        .into_iter()
        .find(|c| Tool::of(&c.command) == Some(Tool::Cargo))
        .expect("cargo test 구성");
    let test = |line: &str| {
        let line = test_report::with_report(Tool::Cargo, line, &root);
        let (_, output) = run(&root, &line);
        (test_report::parse_cargo(&output), output)
    };
    let places = |cases: &[Case]| {
        let mut found: Vec<(String, String, Outcome)> = cases
            .iter()
            .map(|c| (c.suite.clone(), c.name.clone(), c.outcome))
            .collect();
        found.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        found
    };
    let case = |suite: &str, name: &str, outcome| (suite.to_owned(), name.to_owned(), outcome);
    let (mut cases, output) = test(&config.command);
    let doc = cases
        .iter()
        .find(|c| c.suite == "calc-lib(doc)")
        .unwrap_or_else(|| panic!("문서 예제: {output}"))
        .clone();
    assert_eq!(
        places(&cases),
        [
            case(
                "calc-lib(bin calc-lib)",
                "실행_파일의_테스트",
                Outcome::Passed
            ),
            case("calc-lib(doc)", &doc.name, Outcome::Failed),
            case(
                "calc-lib(test crash)",
                test_report::PACKAGE_CASE,
                Outcome::Failed
            ),
            case("calc-lib::tests", "건너뛴다", Outcome::Skipped),
            case("calc-lib::tests", "더한다", Outcome::Failed),
            case("calc-lib::tests", "맞는다", Outcome::Passed),
            case("two", "다른_패키지", Outcome::Passed),
        ],
        "{output}"
    );
    // 실패한 줄: 패닉한 줄과 문서 예제가 시작하는 줄. 패키지 폴더만 열었어도 찾는다.
    let source = root.join("crates/one/src/lib.rs");
    let wrong = cases.iter().find(|c| c.name == "더한다").unwrap().clone();
    assert_eq!(
        wrong.message.as_deref(),
        Some("assertion `left == right` failed: 합")
    );
    assert!(wrong.detail.contains("숨은 출력"), "{}", wrong.detail);
    for (failed, line) in [(&wrong, 13), (&doc, 1)] {
        let frames = test_report::frames(failed);
        let frame = &frames[test_report::test_frame(failed, &frames).expect("자리")];
        assert_eq!(frame.line, line, "{frames:?}");
        for opened in [&root, &root.join("crates/one")] {
            let found = test_report::resolve(opened, opened, frame).expect("소스 파일");
            assert_eq!(
                found.canonicalize().unwrap(),
                source.canonicalize().unwrap(),
                "{}",
                opened.display()
            );
        }
    }

    // 고친 뒤 실패만 다시: 그 패키지의 실패한 것만 돌아 통과로 바뀐다(도중에 끝난 실행 파일은 테스트를 고쳤다).
    write("crates/one/src/lib.rs", &library(3));
    write("crates/one/tests/crash.rs", "#[test]\nfn 안_끝난다() {}\n");
    let failed: Vec<&Case> = cases
        .iter()
        .filter(|c| c.outcome == Outcome::Failed)
        .collect();
    assert_eq!(failed.len(), 3);
    let line = test_report::rerun(Tool::Cargo, &config.command, &failed).unwrap();
    let (found, output) = test(&line);
    assert!(
        !output.contains("crates/two") && !output.contains("crates\\two"),
        "{output}"
    );
    test_report::apply_rerun(Tool::Cargo, Some(0), &output, &mut cases, found);
    assert!(
        cases.iter().all(|c| c.outcome != Outcome::Failed),
        "{cases:?}"
    );
    assert!(cases.iter().any(|c| c.name == "안_끝난다"), "{cases:?}");

    // 에디터의 커서가 든 테스트와 모듈만.
    let text = std::fs::read_to_string(&source).unwrap();
    let only = |marker: &str| {
        let line = text.lines().position(|l| l.contains(marker)).unwrap();
        let at = ferrite_core::test_at::test_at(&source, &text, line, &root).unwrap();
        let picked = Case {
            suite: at.suite,
            name: at.name,
            ..wrong.clone()
        };
        let line = test_report::run_only(Tool::Cargo, &config.command, &[&picked], &root).unwrap();
        let mut names: Vec<String> = test(&line).0.into_iter().map(|c| c.name).collect();
        names.sort();
        names
    };
    assert_eq!(only("fn 맞는다"), ["맞는다"]);
    assert_eq!(only("mod tests"), ["건너뛴다", "더한다", "맞는다"]);

    // 디버그: 구성의 빌드가 알린 테스트 실행 파일을 구성의 인자로 띄우면 그 테스트만 돈다(`#[ignore]`여도).
    let debugged = |suite: &str, name: &str| {
        let (at, file) = ferrite_core::test_at::debug_target(
            ferrite_core::test_at::TestLang::Rust,
            suite,
            name,
            &root,
        )
        .expect("패키지");
        let config = ferrite_core::test_at::debug_config(&at, &file, &root).expect("구성");
        let (ok, output) = run(&root, config.build.as_deref().unwrap());
        assert!(ok, "{output}");
        let mut arguments = config.arguments.clone();
        ferrite_core::debug_config::use_built_program(&mut arguments, &output).unwrap();
        let args: Vec<&str> = arguments["args"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a.as_str())
            .collect();
        let output = Command::new(arguments["program"].as_str().unwrap())
            .args(args)
            .current_dir(arguments["cwd"].as_str().unwrap())
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    for (suite, name, shown) in [
        ("calc-lib::tests", "더한다", "숨은 출력"),
        ("calc-lib::tests", "건너뛴다", "tests::건너뛴다"),
        (
            "calc-lib(bin calc-lib)",
            "실행_파일의_테스트",
            "실행_파일의_테스트",
        ),
        ("calc-lib(test crash)", "안_끝난다", "안_끝난다"),
    ] {
        let output = debugged(suite, name);
        assert!(
            output.contains("1 passed; 0 failed; 0 ignored") && output.contains(shown),
            "{suite} {name}: {output}"
        );
    }
    assert!(debugged("calc-lib::tests", "").contains("2 passed; 0 failed; 1 ignored"));

    // 빌드가 깨지면 결과가 없고 앞 결과를 남긴다.
    write("crates/one/src/lib.rs", "깨진 줄\n");
    let (found, output) = test(&config.command);
    assert!(found.is_empty(), "{output}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Gradle로 의존 없는 Java 프로젝트를 빌드한다. Java 17 이상과 gradle이 필요하다"]
fn gradle_하위_폴더_빌드를_그_폴더에서_돌린다() {
    if !require("gradle --version") {
        return;
    }
    // 화면(루트)과 나눈 `backend/`의 따로 선 Gradle 빌드(설정 파일과 하위 프로젝트 `app`). 의존이 없어 받지 않는다.
    let root = temp_dir("gradle-subdir");
    std::fs::write(root.join("package.json"), "{}").unwrap();
    let backend = root.join("backend");
    let java = backend.join("app/src/main/java/demo");
    std::fs::create_dir_all(&java).unwrap();
    std::fs::write(
        backend.join("settings.gradle"),
        "rootProject.name = 'backend'\ninclude 'app'\n",
    )
    .unwrap();
    // 데몬이 출력 파이프를 쥐고 남으면 명령이 끝나지 않는다(다른 Gradle 시험과 같다).
    std::fs::write(
        backend.join("gradle.properties"),
        "org.gradle.daemon=false\n",
    )
    .unwrap();
    std::fs::write(
        backend.join("app/build.gradle"),
        "plugins { id 'java' }\ntasks.withType(JavaCompile).configureEach { options.release = 17 }\n",
    )
    .unwrap();
    std::fs::write(
        java.join("Calc.java"),
        "package demo;\n\npublic class Calc {\n    static int add(int a, int b) {\n        return a + b;\n    }\n}\n",
    )
    .unwrap();
    let config = subdir_config(&root, "gradle build (backend)");
    let dir = config.working_directory(&root);
    assert_eq!(dir, backend);
    let (ok, _) = run(&dir, &config.command);
    assert!(ok, "그 폴더에서 빌드가 돈다");
    assert!(
        backend
            .join("app/build/classes/java/main/demo/Calc.class")
            .is_file(),
        "하위 프로젝트(app)까지 빌드한다"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Maven으로 JUnit 5 테스트를 돌린다(의존성을 받는다). Java 17 이상과 mvn이 필요하다"]
fn maven_하위_폴더_프로젝트를_그_폴더에서_돌린다() {
    if !require("mvn -v") {
        return;
    }
    let root = temp_dir("maven-subdir");
    std::fs::write(root.join("package.json"), "{}").unwrap();
    let backend = root.join("backend");
    let java = backend.join("src/test/java/com/example/board");
    std::fs::create_dir_all(&java).unwrap();
    std::fs::write(
        backend.join("pom.xml"),
        r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>com.example</groupId>
  <artifactId>board</artifactId>
  <version>1.0</version>
  <properties>
    <maven.compiler.release>17</maven.compiler.release>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
  </properties>
  <dependencies>
    <dependency>
      <groupId>org.junit.jupiter</groupId>
      <artifactId>junit-jupiter</artifactId>
      <version>5.12.2</version>
      <scope>test</scope>
    </dependency>
  </dependencies>
  <build>
    <plugins>
      <plugin>
        <artifactId>maven-surefire-plugin</artifactId>
        <version>3.5.4</version>
      </plugin>
    </plugins>
  </build>
</project>
"#,
    )
    .unwrap();
    std::fs::write(
        java.join("CalcTest.java"),
        "package com.example.board;\n\nimport static org.junit.jupiter.api.Assertions.assertEquals;\n\nimport org.junit.jupiter.api.Test;\n\nclass CalcTest {\n    @Test\n    void adds() {\n        assertEquals(3, 1 + 2);\n    }\n\n    @Test\n    void addsWrong() {\n        assertEquals(4, 1 + 2);\n    }\n}\n",
    )
    .unwrap();
    let config = subdir_config(&root, "mvn test (backend)");
    let dir = config.working_directory(&root);
    assert_eq!(dir, backend);
    let report = root.join("reports");
    let since = SystemTime::now();
    run(
        &dir,
        &test_report::with_report(Tool::Maven, &config.command, &report),
    );
    // 테스트 창처럼 프로젝트 루트에서 보고서를 찾는다.
    let cases = junit(Tool::Maven, &root, &report, since);
    assert_eq!(
        outcomes(&cases),
        [
            ("adds".to_owned(), Outcome::Passed),
            ("addsWrong".to_owned(), Outcome::Failed),
        ]
    );
    let wrong = cases.iter().find(|c| c.name == "addsWrong").unwrap();
    let (path, line) = test_line(&root, &dir, wrong);
    assert_eq!(path, java.join("CalcTest.java"));
    assert_eq!(line, 15);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Go가 필요하다"]
fn go_하위_폴더_모듈을_그_폴더에서_돌린다() {
    if !require("go version") {
        return;
    }
    let root = temp_dir("go-subdir");
    std::fs::write(root.join("package.json"), "{}").unwrap();
    let server = root.join("server");
    std::fs::create_dir_all(server.join("calc")).unwrap();
    std::fs::write(
        server.join("go.mod"),
        "module example.com/server\n\ngo 1.21\n",
    )
    .unwrap();
    std::fs::write(
        server.join("calc/calc.go"),
        "package calc\n\nfunc Add(a, b int) int { return a + b }\n",
    )
    .unwrap();
    std::fs::write(
        server.join("calc/calc_test.go"),
        "package calc\n\nimport \"testing\"\n\nfunc TestAdd(t *testing.T) {\n\tif Add(1, 2) != 3 {\n\t\tt.Fatal(\"add\")\n\t}\n}\n\nfunc TestWrong(t *testing.T) {\n\tif got := Add(1, 2); got != 4 {\n\t\tt.Errorf(\"got %d, want 4\", got)\n\t}\n}\n",
    )
    .unwrap();
    let config = subdir_config(&root, "go test ./... (server)");
    let dir = config.working_directory(&root);
    assert_eq!(dir, server);
    let (_, stdout) = run(
        &dir,
        &test_report::with_report(Tool::Go, &config.command, &dir),
    );
    let cases = test_report::parse_go_json(&stdout);
    assert_eq!(
        outcomes(&cases),
        [
            ("TestAdd".to_owned(), Outcome::Passed),
            ("TestWrong".to_owned(), Outcome::Failed),
        ]
    );
    let wrong = cases.iter().find(|c| c.name == "TestWrong").unwrap();
    assert_eq!(wrong.suite, "example.com/server/calc");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "pytest가 필요하다"]
fn pytest가_한_파일을_모으지_못해도_다른_파일은_돌고_그_파일의_실패는_앞_결과로_남는다() {
    if !require("python -m pytest --version") {
        return;
    }
    let root = temp_dir("pytest-collect-error");
    std::fs::create_dir_all(root.join("tests")).unwrap();
    let test_a = |name: &str, want: i32| {
        std::fs::write(
            root.join("tests/test_a.py"),
            format!("def test_add():\n    assert 1 + 2 == 3\n\n\ndef {name}():\n    assert 1 + 2 == {want}\n"),
        )
        .unwrap();
    };
    test_a("test_wrong", 4);
    std::fs::write(
        root.join("tests/test_b.py"),
        "def test_b_wrong():\n    assert \"a\" + \"b\" == \"ac\"\n",
    )
    .unwrap();
    let report = root.join("reports");
    std::fs::create_dir_all(&report).unwrap();
    let command = "python -m pytest -q";
    let since = SystemTime::now();
    run(
        &root,
        &test_report::with_report(Tool::Pytest, command, &report),
    );
    let mut cases = junit(Tool::Pytest, &root, &report, since);
    assert_eq!(
        outcomes(&cases),
        [
            ("test_add".to_owned(), Outcome::Passed),
            ("test_b_wrong".to_owned(), Outcome::Failed),
            ("test_wrong".to_owned(), Outcome::Failed),
        ]
    );

    // test_a의 실패는 이름을 바꿔 고쳤고, test_b는 문법 오류로 모을 수 없다. 새 이름은 길이를 달리 한다: 파일
    // 크기와 고친 시각(초)이 같으면 pytest가 앞 실행의 바이트코드(`__pycache__`)를 그대로 써 옛 테스트를 돌린다.
    test_a("test_fixed_sum", 3);
    std::fs::write(root.join("tests/test_b.py"), "def broken(:\n").unwrap();
    std::thread::sleep(std::time::Duration::from_secs(3));
    let since = SystemTime::now();
    let line = test_report::rerun(Tool::Pytest, command, &failed(&cases)).unwrap();
    let line = test_report::with_report(Tool::Pytest, &line, &report);
    let (ok, output) = run(&root, &line);
    assert!(!ok, "test_b를 모으지 못해 실패한다\n{line}\n{output}");
    let found = junit(Tool::Pytest, &root, &report, since);
    // 모으기 오류는 `classname`이 비고 이름이 모듈이다. 다른 파일(test_a)은 그래도 돌았다.
    assert!(
        found.iter().any(|c| c.suite.is_empty()
            && c.name == "tests.test_b"
            && c.outcome == Outcome::Failed),
        "{found:?}\n{output}"
    );
    assert!(
        found.iter().any(|c| c.suite == "tests.test_a"),
        "{found:?}\n{output}"
    );
    test_report::apply_rerun(Tool::Pytest, Some(1), "", &mut cases, found);
    // test_a의 지운 실패는 빠지고, 모으지 못한 test_b의 실패는 앞 결과로 남는다.
    assert!(!cases.iter().any(|c| c.name == "test_wrong"), "{cases:?}");
    let kept = cases.iter().find(|c| c.name == "test_b_wrong").unwrap();
    assert!(kept.previous && kept.outcome == Outcome::Failed);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "pytest가 필요하다"]
fn pytest_결과에서_고른_테스트만_노드_id로_돌린다() {
    if !require("python -m pytest --version") {
        return;
    }
    let root = temp_dir("pytest-run-only");
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(
        root.join("tests/test_calc.py"),
        "def test_add():\n    assert 1 + 2 == 3\n\n\ndef test_wrong():\n    assert 1 + 2 == 4\n\n\nclass TestMore:\n    def test_sub(self):\n        assert 3 - 1 == 2\n",
    )
    .unwrap();
    let report = root.join("reports");
    std::fs::create_dir_all(&report).unwrap();
    let command = "python -m pytest -q";
    let since = SystemTime::now();
    run(
        &root,
        &test_report::with_report(Tool::Pytest, command, &report),
    );
    let mut cases = junit(Tool::Pytest, &root, &report, since);
    assert_eq!(cases.len(), 3, "{cases:?}");
    // 클래스 안의 통과한 테스트 하나만 고른다.
    let sub = cases.iter().find(|c| c.name == "test_sub").unwrap().clone();
    let line = test_report::run_only(Tool::Pytest, command, &[&sub], &root).unwrap();
    assert!(
        line.ends_with("\"tests/test_calc.py::TestMore::test_sub\""),
        "{line}"
    );
    std::thread::sleep(std::time::Duration::from_secs(2));
    let since = SystemTime::now();
    run(
        &root,
        &test_report::with_report(Tool::Pytest, &line, &report),
    );
    let found = junit(Tool::Pytest, &root, &report, since);
    assert_eq!(
        outcomes(&found),
        [("test_sub".to_owned(), Outcome::Passed)],
        "고른 테스트만 돈다"
    );
    // 고르지 않은 실패(test_wrong)는 그대로 남는다.
    test_report::apply_selected(Tool::Pytest, Some(0), "", &mut cases, found, &[sub]);
    assert_eq!(
        outcomes(&cases),
        [
            ("test_add".to_owned(), Outcome::Passed),
            ("test_sub".to_owned(), Outcome::Passed),
            ("test_wrong".to_owned(), Outcome::Failed),
        ]
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "pytest가 필요하다"]
fn pytest_에디터_커서가_든_테스트만_돌린다() {
    if !require("python -m pytest --version") {
        return;
    }
    let root = temp_dir("pytest-test-at");
    std::fs::create_dir_all(root.join("tests")).unwrap();
    let file = root.join("tests/test_calc.py");
    let text = "def test_add():\n    assert 1 + 2 == 3\n\n\nclass TestMore:\n    def test_sub(self):\n        assert 3 - 1 == 1  # 커서\n";
    std::fs::write(&file, text).unwrap();
    let line = text.lines().position(|l| l.contains("# 커서")).unwrap();
    let at = ferrite_core::test_at::test_at(&file, text, line, &root).expect("커서의 테스트");
    assert_eq!(
        (at.suite.as_str(), at.name.as_str()),
        ("tests.test_calc.TestMore", "test_sub")
    );
    let case = Case {
        suite: at.suite,
        name: at.name,
        outcome: Outcome::Passed,
        seconds: None,
        message: None,
        detail: String::new(),
        file: None,
        line: None,
        integration: false,
        task: None,
        previous: false,
        label: None,
        suite_label: None,
    };
    let report = root.join("reports");
    std::fs::create_dir_all(&report).unwrap();
    let line = test_report::run_only(Tool::Pytest, "python -m pytest -q", &[&case], &root).unwrap();
    let since = SystemTime::now();
    run(
        &root,
        &test_report::with_report(Tool::Pytest, &line, &report),
    );
    let found = junit(Tool::Pytest, &root, &report, since);
    assert_eq!(
        outcomes(&found),
        [("test_sub".to_owned(), Outcome::Failed)],
        "커서의 테스트만 돈다({line})"
    );
    // 돈 결과의 묶음이 커서에서 알아본 것과 같다(다음 실패만 다시·고른 테스트만이 맞춘다).
    assert_eq!(found[0].suite, "tests.test_calc.TestMore");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Go가 필요하다"]
fn go_test_json과_실패만_다시() {
    if !require("go version") {
        return;
    }
    let root = temp_dir("go");
    std::fs::create_dir_all(root.join("calc")).unwrap();
    std::fs::write(root.join("go.mod"), "module example.com/board\n\ngo 1.21\n").unwrap();
    std::fs::write(
        root.join("calc/calc.go"),
        "package calc\n\nfunc Add(a, b int) int { return a + b }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("calc/calc_test.go"),
        "package calc\n\nimport \"testing\"\n\nfunc TestAdd(t *testing.T) {\n\tif Add(1, 2) != 3 {\n\t\tt.Fatal(\"add\")\n\t}\n}\n\nfunc TestWrong(t *testing.T) {\n\tif got := Add(1, 2); got != 4 {\n\t\tt.Errorf(\"got %d, want 4\", got)\n\t}\n}\n\nfunc TestSkip(t *testing.T) {\n\tt.Skip(\"later\")\n}\n",
    )
    .unwrap();
    let command = "go test ./...";
    let (_, stdout) = run(&root, &test_report::with_report(Tool::Go, command, &root));
    let cases = test_report::parse_go_json(&stdout);
    assert_eq!(
        outcomes(&cases),
        [
            ("TestAdd".to_owned(), Outcome::Passed),
            ("TestSkip".to_owned(), Outcome::Skipped),
            ("TestWrong".to_owned(), Outcome::Failed),
        ]
    );
    let wrong = cases.iter().find(|c| c.name == "TestWrong").unwrap();
    assert_eq!(wrong.suite, "example.com/board/calc");
    assert_eq!(wrong.message.as_deref(), Some("got 3, want 4"));
    assert_eq!(
        test_line(&root, &root, wrong),
        (root.join("calc").join("calc_test.go"), 13)
    );

    let rerun = test_report::rerun(Tool::Go, command, &failed(&cases)).unwrap();
    let (_, stdout) = run(&root, &rerun);
    assert_eq!(
        outcomes(&test_report::parse_go_json(&stdout)),
        [("TestWrong".to_owned(), Outcome::Failed)],
        "실패한 것만 다시"
    );
    // 실패한 테스트의 이름을 바꿔 고치면 `-run`에 맞는 테스트가 없어 아무것도 돌지 않고 0으로 끝난다. 테스트 창은
    // 전체를 다시 돌린다.
    std::fs::write(
        root.join("calc/calc_test.go"),
        "package calc\n\nimport \"testing\"\n\nfunc TestAdd(t *testing.T) {\n\tif Add(1, 2) != 3 {\n\t\tt.Fatal(\"add\")\n\t}\n}\n\nfunc TestFixed(t *testing.T) {\n\tif got := Add(1, 2); got != 3 {\n\t\tt.Errorf(\"got %d, want 3\", got)\n\t}\n}\n",
    )
    .unwrap();
    let (ok, stdout) = run(&root, &rerun);
    assert!(ok, "{rerun}\n{stdout}");
    assert!(
        test_report::parse_go_json(&stdout).is_empty(),
        "{rerun}\n{stdout}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Go가 필요하다"]
fn go_한_패키지의_빌드만_깨지면_실패만_다시가_그_패키지의_실패를_앞_결과로_남긴다() {
    if !require("go version") {
        return;
    }
    let root = temp_dir("go-package-broken");
    std::fs::write(root.join("go.mod"), "module example.com/board\n\ngo 1.21\n").unwrap();
    for package in ["calc", "text"] {
        std::fs::create_dir_all(root.join(package)).unwrap();
    }
    std::fs::write(
        root.join("calc/calc.go"),
        "package calc\n\nfunc Add(a, b int) int { return a + b }\n",
    )
    .unwrap();
    let calc_test = |name: &str, want: i32| {
        std::fs::write(
            root.join("calc/calc_test.go"),
            format!("package calc\n\nimport \"testing\"\n\nfunc TestAdd(t *testing.T) {{\n\tif Add(1, 2) != 3 {{\n\t\tt.Fatal(\"add\")\n\t}}\n}}\n\nfunc {name}(t *testing.T) {{\n\tif got := Add(1, 2); got != {want} {{\n\t\tt.Errorf(\"got %d, want {want}\", got)\n\t}}\n}}\n"),
        )
        .unwrap();
    };
    calc_test("TestWrong", 4);
    std::fs::write(
        root.join("text/text_test.go"),
        "package text\n\nimport \"testing\"\n\nfunc TestJoinWrong(t *testing.T) {\n\tif \"a\"+\"b\" != \"ac\" {\n\t\tt.Error(\"join\")\n\t}\n}\n",
    )
    .unwrap();
    let command = "go test ./...";
    let (_, stdout) = run(&root, &test_report::with_report(Tool::Go, command, &root));
    let mut cases = test_report::parse_go_json(&stdout);
    assert_eq!(
        outcomes(&cases),
        [
            ("TestAdd".to_owned(), Outcome::Passed),
            ("TestJoinWrong".to_owned(), Outcome::Failed),
            ("TestWrong".to_owned(), Outcome::Failed),
        ]
    );

    // calc의 실패는 이름을 바꿔 고쳤고, text는 테스트 파일이 깨져 빌드되지 않는다.
    calc_test("TestFixed", 3);
    std::fs::write(
        root.join("text/text_test.go"),
        "package text\n\nfunc broken( {\n",
    )
    .unwrap();
    let rerun = test_report::rerun(Tool::Go, command, &failed(&cases)).unwrap();
    let (ok, stdout) = run(&root, &rerun);
    assert!(!ok, "text의 빌드가 깨져 실패한다\n{rerun}\n{stdout}");
    let found = test_report::parse_go_json(&stdout);
    assert!(
        found
            .iter()
            .any(|c| c.suite == "example.com/board/text" && c.name == test_report::PACKAGE_CASE),
        "{stdout}"
    );
    test_report::apply_rerun(Tool::Go, Some(1), "", &mut cases, found);
    // 돈 calc의 지운 실패는 빼고, 빌드가 깨진 text의 실패는 앞 결과로 남긴다(패키지의 빌드 실패도 더한다).
    assert_eq!(
        outcomes(&cases),
        [
            (test_report::PACKAGE_CASE.to_owned(), Outcome::Failed),
            ("TestAdd".to_owned(), Outcome::Passed),
            ("TestJoinWrong".to_owned(), Outcome::Failed),
        ]
    );
    let previous: Vec<&str> = cases
        .iter()
        .filter(|c| c.previous)
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(previous, ["TestJoinWrong"]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "CMake 3.14 이상과 C 컴파일러가 필요하다"]
fn cmake_디버그_구성은_파일의_실행_파일을_디버그용으로_빌드해_띄운다() {
    if !require("cmake --version") {
        return;
    }
    let root = temp_dir("cmake-debug");
    let native = root.join("my native");
    let show = |name: &str| {
        format!(
            "#include <stdio.h>\nconst char *note(void);\nint main(void) {{\n#ifdef NDEBUG\n    puts(\"optimized\");\n#endif\n    printf(\"{name} %s\\n\", note());\n    return 0;\n}}\n"
        )
    };
    for (file, text) in [
        (
            "CMakeLists.txt",
            "cmake_minimum_required(VERSION 3.14)\nproject(demo C)\nadd_library(note STATIC src/note.c)\nset(SOURCES src/main.c)\nadd_executable(${PROJECT_NAME} ${SOURCES})\ntarget_link_libraries(${PROJECT_NAME} note)\nset_target_properties(${PROJECT_NAME} PROPERTIES OUTPUT_NAME renamed RUNTIME_OUTPUT_DIRECTORY ${CMAKE_BINARY_DIR}/out)\nadd_subdirectory(tools)\n"
                .to_owned(),
        ),
        (
            "tools/CMakeLists.txt",
            "add_executable(tool tool.c)\ntarget_link_libraries(tool note)\n".to_owned(),
        ),
        ("src/main.c", show("main")),
        ("src/note.c", "const char *note(void) { return \"hello\"; }\n".to_owned()),
        ("tools/tool.c", show("tool")),
    ] {
        let path = native.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let output = |file: &str| -> Vec<String> {
        let file = native.join(file);
        ferrite_core::debug_config::detect(Some(&file), &root)
            .iter()
            .map(|config| {
                let (ok, built) = run(&root, config.build.as_deref().unwrap());
                assert!(ok, "{:?}\n{built}", config.build);
                let mut arguments = config.resolved_arguments(&root, Some(&file)).unwrap();
                ferrite_core::debug_config::use_built_program(&mut arguments, &built).unwrap();
                let output = std::process::Command::new(arguments["program"].as_str().unwrap())
                    .current_dir(arguments["cwd"].as_str().unwrap())
                    .output()
                    .unwrap_or_else(|e| panic!("{arguments}: {e}"));
                String::from_utf8_lossy(&output.stdout).trim().to_owned()
            })
            .collect()
    };
    assert_eq!(output("src/main.c"), ["main hello"]);
    assert_eq!(output("tools/tool.c"), ["tool hello"]);
    assert_eq!(
        output("src/note.c"),
        ["main hello", "tool hello"],
        "라이브러리의 파일이면 실행 파일 모두"
    );
    // 빌드 폴더를 최적화 빌드로 정해 두었으면 그것은 두고 따로 빌드한다.
    assert!(run(&native, "cmake -S . -B build -DCMAKE_BUILD_TYPE=Release").0);
    assert_eq!(output("src/main.c"), ["main hello"]);
    let cache = std::fs::read_to_string(native.join("build/CMakeCache.txt")).unwrap();
    assert!(
        cache.contains("CMAKE_BUILD_TYPE") && !cache.contains("=Debug\n"),
        "{cache}"
    );
    assert!(native.join("build/debug/CMakeCache.txt").is_file());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "CMake와 C 컴파일러가 필요하다"]
fn ctest_테스트_디버그_구성은_ctest가_돌리는_명령을_띄운다() {
    if !require("ctest --version") {
        return;
    }
    let root = temp_dir("ctest-debug");
    for (file, text) in [
        (
            "CMakeLists.txt",
            "cmake_minimum_required(VERSION 3.14)\nproject(calc C)\nenable_testing()\nadd_executable(calc_test calc_test.c)\nadd_test(NAME adds COMMAND calc_test adds)\nadd_test(NAME \"Calc.reads+data\" COMMAND calc_test reads WORKING_DIRECTORY ${CMAKE_SOURCE_DIR}/data)\nset_tests_properties(\"Calc.reads+data\" PROPERTIES ENVIRONMENT \"CALC_NOTE=hi\")\n",
        ),
        (
            "calc_test.c",
            "#include <stdio.h>\n#include <stdlib.h>\n#include <string.h>\nint main(int argc, char **argv) {\n    if (argc > 1 && strcmp(argv[1], \"adds\") == 0) { puts(\"adds 42\"); return 0; }\n    FILE *f = fopen(\"input.txt\", \"r\");\n    const char *note = getenv(\"CALC_NOTE\");\n    printf(\"reads %s %s\\n\", f ? \"found\" : \"missing\", note ? note : \"-\");\n    return 0;\n}\n",
        ),
        ("data/input.txt", "x\n"),
    ] {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    // 테스트 창처럼 디버그 정보와 함께 구성해 두고 돌린 뒤의 결과 트리에서 띄운다.
    assert!(run(&root, "cmake -S . -B build -DCMAKE_BUILD_TYPE=Debug").0);
    let output = |name: &str| -> String {
        let config = ferrite_core::test_at::ctest_debug_config(name, &root).unwrap();
        assert_eq!(config.adapter, "codelldb");
        let (ok, built) = run(&root, config.build.as_deref().unwrap());
        assert!(ok, "{:?}\n{built}", config.build);
        let mut arguments = config.arguments.clone();
        ferrite_core::debug_config::use_built_program(&mut arguments, &built)
            .unwrap_or_else(|e| panic!("{e}\n{built}"));
        let args: Vec<&str> = arguments["args"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a.as_str())
            .collect();
        let mut command = std::process::Command::new(arguments["program"].as_str().unwrap());
        command
            .args(args)
            .current_dir(arguments["cwd"].as_str().unwrap());
        for (key, value) in arguments["env"].as_object().into_iter().flatten() {
            command.env(key, value.as_str().unwrap());
        }
        let output = command
            .output()
            .unwrap_or_else(|e| panic!("{arguments}: {e}"));
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    assert_eq!(output("adds"), "adds 42");
    assert_eq!(
        output("Calc.reads+data"),
        "reads found hi",
        "작업 폴더와 환경 변수"
    );
    assert!(
        ferrite_core::test_at::ctest_debug_config("adds", &root.join("data")).is_none(),
        "빌드 폴더가 없다"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "CMake와 C++ 컴파일러가 필요하다"]
fn cpp_커서의_테스트를_ctest의_명령으로_띄운다() {
    if !require("ctest --version") {
        return;
    }
    let root = temp_dir("cpp-test-at");
    // GoogleTest를 받지 않고 같은 꼴의 매크로와 `묶음.이름`의 CTest 테스트를 둔다(`gtest_discover_tests`가 그렇게 적는다).
    let source = "#include <cstdio>\n#include <cstring>\n#define TEST(suite, name) void suite##_##name()\n\nTEST(Calc, Adds) {\n    std::puts(\"adds 42\"); // 커서\n}\n\nint main(int argc, char **argv) {\n    if (argc > 1 && std::strcmp(argv[1], \"Calc.Adds\") == 0) {\n        Calc_Adds();\n    }\n    return 0;\n}\n";
    for (file, text) in [
        (
            "CMakeLists.txt",
            "cmake_minimum_required(VERSION 3.14)\nproject(calc CXX)\nenable_testing()\nadd_executable(calc_test test/calc_test.cpp)\nadd_test(NAME Calc.Adds COMMAND calc_test Calc.Adds)\n",
        ),
        ("test/calc_test.cpp", source),
    ] {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    assert!(run(&root, "cmake -S . -B build -DCMAKE_BUILD_TYPE=Debug").0);
    let file = root.join("test/calc_test.cpp");
    let line = source.lines().position(|l| l.contains("// 커서")).unwrap();
    let at = ferrite_core::test_at::test_at(&file, source, line, &root).unwrap();
    assert_eq!(at.name, "Calc.Adds");
    let config = ferrite_core::test_at::debug_config(&at, &file, &root).unwrap();
    assert_eq!(config.adapter, "codelldb");
    let (ok, built) = run(&root, config.build.as_deref().unwrap());
    assert!(ok, "{:?}\n{built}", config.build);
    let mut arguments = config.arguments.clone();
    ferrite_core::debug_config::use_built_program(&mut arguments, &built)
        .unwrap_or_else(|e| panic!("{e}\n{built}"));
    let output = std::process::Command::new(arguments["program"].as_str().unwrap())
        .args(["Calc.Adds"])
        .current_dir(arguments["cwd"].as_str().unwrap())
        .output()
        .unwrap();
    assert_eq!(arguments["args"], serde_json::json!(["Calc.Adds"]));
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "adds 42");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "CMake 3.21 이상과 C 컴파일러가 필요하다"]
fn cmake_프리셋의_빌드_폴더로_실행_구성과_f5와_ctest_디버그를_한다() {
    if !require("ctest --version") {
        return;
    }
    let root = temp_dir("cmake-presets");
    // Visual Studio가 만드는 꼴(숨긴 바탕이 조건을 지고 `out/build/<프리셋>`에 빌드한다). 생성기는 기본 것을 쓴다.
    let host = match std::env::consts::OS {
        "windows" => "Windows",
        "macos" => "Darwin",
        _ => "Linux",
    };
    let presets = format!(
        r#"{{"version": 3, "configurePresets": [
  {{"name": "base", "hidden": true, "binaryDir": "${{sourceDir}}/out/build/${{presetName}}",
    "condition": {{"type": "equals", "lhs": "${{hostSystemName}}", "rhs": "{host}"}}}},
  {{"name": "rel", "inherits": "base", "cacheVariables": {{"CMAKE_BUILD_TYPE": "Release"}}}},
  {{"name": "dbg", "inherits": "base", "cacheVariables": {{"CMAKE_BUILD_TYPE": "Debug"}}}}
]}}"#
    );
    for (file, text) in [
        (
            "CMakeLists.txt",
            "cmake_minimum_required(VERSION 3.21)\nproject(calc C)\nenable_testing()\nadd_executable(calc main.c)\nadd_test(NAME adds COMMAND calc adds)\n".to_owned(),
        ),
        (
            "main.c",
            "#include <stdio.h>\nint main(int argc, char **argv) {\n#ifdef NDEBUG\n    puts(\"optimized\");\n#endif\n    printf(\"calc %s\\n\", argc > 1 ? argv[1] : \"-\");\n    return 0;\n}\n".to_owned(),
        ),
        ("CMakePresets.json", presets),
    ] {
        std::fs::write(root.join(file), text).unwrap();
    }
    let build = root.join("out/build/dbg");
    // 실행 구성: 프리셋으로 구성하고 그 폴더로 빌드·테스트한다.
    let commands: Vec<String> = ferrite_core::run::detect(&root)
        .into_iter()
        .map(|config| config.command)
        .collect();
    for command in [
        "cmake --preset dbg",
        "cmake --build out/build/dbg",
        "ctest --test-dir out/build/dbg -C Debug",
    ] {
        assert!(commands.iter().any(|c| c == command), "{commands:?}");
        let (ok, output) = run(&root, command);
        assert!(ok, "{command}\n{output}");
    }
    // CTest는 실제 경로를 알린다(macOS의 임시 폴더 /var는 /private/var로 가는 링크다).
    let inside = |program: &Path| {
        program
            .canonicalize()
            .unwrap()
            .starts_with(build.canonicalize().unwrap())
    };
    // F5: 디버그 프리셋의 폴더에 디버그로 빌드해 띄운다.
    let file = root.join("main.c");
    let configs = ferrite_core::debug_config::detect(Some(&file), &root);
    let config = configs.iter().find(|c| c.adapter == "codelldb").unwrap();
    let (ok, built) = run(&root, config.build.as_deref().unwrap());
    assert!(ok, "{:?}\n{built}", config.build);
    let mut arguments = config.resolved_arguments(&root, Some(&file)).unwrap();
    ferrite_core::debug_config::use_built_program(&mut arguments, &built).unwrap();
    let program = PathBuf::from(arguments["program"].as_str().unwrap());
    assert!(inside(&program), "{}", program.display());
    let output = std::process::Command::new(&program).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "calc -");
    // 결과 트리의 CTest 테스트도 그 폴더에서 찾는다(`build`는 없다).
    assert!(!root.join("build").exists());
    let config = ferrite_core::test_at::ctest_debug_config("adds", &root).unwrap();
    let (ok, built) = run(&root, config.build.as_deref().unwrap());
    assert!(ok, "{:?}\n{built}", config.build);
    let mut arguments = config.arguments.clone();
    ferrite_core::debug_config::use_built_program(&mut arguments, &built)
        .unwrap_or_else(|e| panic!("{e}\n{built}"));
    let program = PathBuf::from(arguments["program"].as_str().unwrap());
    assert!(inside(&program), "{}", program.display());
    let output = std::process::Command::new(&program)
        .args(
            arguments["args"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|a| a.as_str()),
        )
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "calc adds");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "CMake 3.21 이상이 필요하다"]
fn ctest_output_junit과_실패만_다시() {
    if !require("ctest --version") {
        return;
    }
    let root = temp_dir("ctest");
    std::fs::write(
        root.join("CMakeLists.txt"),
        "cmake_minimum_required(VERSION 3.21)\nproject(t NONE)\nenable_testing()\nadd_test(NAME ok COMMAND ${CMAKE_COMMAND} -E true)\nadd_test(NAME bad COMMAND ${CMAKE_COMMAND} -E false)\nadd_test(NAME off COMMAND ${CMAKE_COMMAND} -E true)\nset_tests_properties(off PROPERTIES DISABLED TRUE)\n",
    )
    .unwrap();
    assert!(run(&root, "cmake -S . -B build").0, "cmake 구성");
    let report = root.join("reports");
    std::fs::create_dir_all(&report).unwrap();
    // Windows의 Visual Studio 생성기는 다중 구성이라 `-C`가 없으면 테스트를 돌리지 않는다(Not Run).
    let command = "ctest --test-dir build -C Debug";
    let since = SystemTime::now();
    run(
        &root,
        &test_report::with_report(Tool::Ctest, command, &report),
    );
    let cases = junit(Tool::Ctest, &root, &report, since);
    assert_eq!(
        outcomes(&cases),
        [
            ("bad".to_owned(), Outcome::Failed),
            ("off".to_owned(), Outcome::Skipped),
            ("ok".to_owned(), Outcome::Passed),
        ]
    );
    let since = SystemTime::now();
    let rerun = test_report::rerun(Tool::Ctest, command, &failed(&cases)).unwrap();
    run(
        &root,
        &test_report::with_report(Tool::Ctest, &rerun, &report),
    );
    let again = junit(Tool::Ctest, &root, &report, since);
    assert_eq!(
        outcomes(&again),
        [("bad".to_owned(), Outcome::Failed)],
        "실패한 것만 다시"
    );
    // 실패한 테스트의 이름을 바꿔 고치고 다시 구성하면 `--rerun-failed`가 고를 테스트가 없다.
    std::fs::write(
        root.join("CMakeLists.txt"),
        "cmake_minimum_required(VERSION 3.21)\nproject(t NONE)\nenable_testing()\nadd_test(NAME ok COMMAND ${CMAKE_COMMAND} -E true)\nadd_test(NAME fixed COMMAND ${CMAKE_COMMAND} -E true)\nadd_test(NAME off COMMAND ${CMAKE_COMMAND} -E true)\nset_tests_properties(off PROPERTIES DISABLED TRUE)\n",
    )
    .unwrap();
    assert!(run(&root, "cmake -S . -B build").0, "cmake 다시 구성");
    std::thread::sleep(std::time::Duration::from_secs(3));
    let since = SystemTime::now();
    let (ok, output) = run(
        &root,
        &test_report::with_report(Tool::Ctest, &rerun, &report),
    );
    let renamed: Vec<Case> = test_report::report_files(Tool::Ctest, &root, &report, since)
        .iter()
        .flat_map(|f| test_report::read_report(f).unwrap())
        .collect();
    // `--rerun-failed`는 지난 실패를 번호로 골라, 같은 번호(2)가 된 `fixed`를 돌린다(CI의 3개 OS에서 확인).
    // 테스트 창은 지난 실패(`bad`)를 빼고 이 결과를 넣는다.
    assert!(ok, "{rerun}\n{output}");
    assert_eq!(
        outcomes(&renamed),
        [("fixed".to_owned(), Outcome::Passed)],
        "{output}"
    );
    let mut shown = cases.clone();
    test_report::apply_rerun(Tool::Ctest, Some(0), "", &mut shown, renamed);
    assert_eq!(
        outcomes(&shown),
        [
            ("fixed".to_owned(), Outcome::Passed),
            ("off".to_owned(), Outcome::Skipped),
            ("ok".to_owned(), Outcome::Passed),
        ]
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// 의존 없는 Java 17 Maven 프로젝트.
const JAVA17_POM: &str = r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>com.example</groupId>
  <artifactId>board</artifactId>
  <version>1.0</version>
  <properties>
    <maven.compiler.release>17</maven.compiler.release>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
  </properties>
</project>
"#;

/// 정적 분석 시험의 프로젝트와 그 Java 파일. 경로에 한글과 빈칸을 넣어 SARIF 주소의 인코딩을 본다
/// (한국어 Windows에서 흔한 경로다).
fn analyzed_project(name: &str) -> (PathBuf, PathBuf) {
    let root = temp_dir(name).join("게시판 프로젝트");
    let java = root.join("src/main/java/com/example/board");
    std::fs::create_dir_all(&java).unwrap();
    let board = java.join("Board.java");
    std::fs::write(
        &board,
        "package com.example.board;\n\nimport java.util.List;\n\npublic class Board {\n    private String unused;\n\n    public int parse(String s) {\n        try {\n            return Integer.parseInt(s);\n        } catch (NumberFormatException e) {\n        }\n        return 0;\n    }\n}\n",
    )
    .unwrap();
    (root, board)
}

/// 결과를 줄 순서로 (도구, 규칙, 수준, 시작 줄, 끝 줄). 파일은 모두 `file`이어야 한다.
fn sarif_lines(
    findings: &[ferrite_core::sarif::Finding],
    file: &Path,
) -> Vec<(String, String, ferrite_core::sarif::Level, u32, u32)> {
    let canonical = |p: &Path| std::fs::canonicalize(p).unwrap();
    for finding in findings {
        let path = finding.path.as_deref().expect("프로젝트의 파일");
        assert_eq!(canonical(path), canonical(file), "{}", finding.uri);
    }
    let mut found: Vec<_> = findings
        .iter()
        .map(|f| (f.tool.clone(), f.rule.clone(), f.level, f.line, f.end_line))
        .collect();
    found.sort_by_key(|f| f.3);
    found
}

#[test]
#[ignore = "Maven으로 PMD(maven-pmd-plugin 3.28.0, PMD 7.17.0)를 받아 돌린다. Java 17 이상과 mvn이 필요하다"]
fn pmd가_낸_sarif를_읽고_원본_파일을_찾는다() {
    use ferrite_core::sarif::{self, Level};

    if !require("mvn -v") {
        return;
    }
    let (root, board) = analyzed_project("pmd");
    std::fs::write(root.join("pom.xml"), JAVA17_POM).unwrap();
    // maven-pmd-plugin은 SARIF를 짧은 이름으로 고르지 못해 PMD의 렌더러 클래스로 고른다. 결과는
    // `target/pmd.sarif.json`이고, 파일 주소는 절대 `file:` 주소다(빈칸은 `%20`, 한글은 그대로).
    let (ok, _) = run(
        &root,
        "mvn -B -q compile org.apache.maven.plugins:maven-pmd-plugin:3.28.0:pmd -Dformat=net.sourceforge.pmd.renderers.SarifRenderer",
    );
    assert!(ok, "PMD 분석");
    let report = root.join("target").join("pmd.sarif.json");
    assert_eq!(
        sarif::candidates(&root),
        std::slice::from_ref(&report),
        "프로젝트에서 찾는다"
    );
    let text = std::fs::read_to_string(&report).unwrap();
    let findings = sarif::parse(&text, &root, &root.join("target")).unwrap();
    let pmd = |rule: &str, level, line, end| ("PMD".to_owned(), rule.to_owned(), level, line, end);
    assert_eq!(
        sarif_lines(&findings, &board),
        [
            pmd("UnnecessaryImport", Level::Note, 3, 3),
            pmd("UnusedPrivateField", Level::Warning, 6, 6),
            pmd("EmptyCatchBlock", Level::Warning, 11, 12),
        ]
    );
    assert!(
        findings
            .iter()
            .any(|f| f.message == "Avoid unused private fields such as 'unused'.")
    );
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

#[test]
#[ignore = "Maven으로 PMD(maven-pmd-plugin 3.28.0, PMD 7.17.0)를 받아 돌린다. Java 17 이상과 mvn이 필요하다"]
fn egov_룰셋의_44개_규칙이_모두_잡힌다() {
    use ferrite_core::egov_pmd::{self, PomEdit};
    use ferrite_core::sarif;

    if !require("mvn -v") {
        return;
    }
    let (root, _) = analyzed_project("egov-pmd");
    // 규칙마다 걸리게 만든 예제(공식 4.3 룰셋은 이 중 다섯 규칙을 잡지 못한다).
    let java = root.join("src/main/java/com/example/board");
    for (name, text) in [
        ("Board.java", include_str!("egov_pmd/Board.java")),
        ("Extra.java", include_str!("egov_pmd/Extra.java")),
        ("Sample.java", include_str!("egov_pmd/Sample.java")),
        ("Page.java", include_str!("egov_pmd/Page.java")),
    ] {
        std::fs::write(java.join(name), text).unwrap();
    }
    // [egov 룰셋 넣기]와 같다: 룰셋 파일을 쓰고 pom에 적는다.
    std::fs::write(root.join(egov_pmd::FILE), egov_pmd::RULESET).unwrap();
    let PomEdit::Changed(pom) = egov_pmd::add_to_pom(JAVA17_POM).unwrap() else {
        panic!("pom을 고치지 않음");
    };
    std::fs::write(root.join("pom.xml"), pom).unwrap();
    let (ok, _) = run(
        &root,
        "mvn -B -q compile pmd:pmd -Dformat=net.sourceforge.pmd.renderers.SarifRenderer",
    );
    assert!(ok, "PMD 분석");
    let target = root.join("target");
    let text = std::fs::read_to_string(target.join("pmd.sarif.json")).unwrap();
    let findings = sarif::parse(&text, &root, &target).unwrap();
    let fired: std::collections::BTreeSet<&str> =
        findings.iter().map(|f| f.rule.as_str()).collect();
    let rules: std::collections::BTreeSet<&str> = egov_pmd::RULESET
        .split("category/java/")
        .skip(1)
        .map(|s| s.split(['/', '"']).nth(1).unwrap())
        .collect();
    assert_eq!(rules.len(), 44);
    assert_eq!(fired, rules, "44개 규칙이 모두 잡히고 다른 규칙은 없다");
    let empty_catch = findings
        .iter()
        .find(|f| f.rule == "EmptyCatchBlock")
        .unwrap();
    // PMD는 실제 경로로 적는다(macOS `/private/var`, Windows 긴 사용자 폴더 이름). 끝부분만 견준다.
    let path = empty_catch.path.as_deref().expect("프로젝트의 파일");
    assert!(
        path.ends_with("src/main/java/com/example/board/Board.java"),
        "{}",
        path.display()
    );
    assert_eq!(
        (empty_catch.line, empty_catch.message.as_str()),
        (14, "내용이 없는 Catch Block이 존재, 오류 상황 대응 부재")
    );
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

#[test]
#[ignore = "Semgrep이 필요하다(pip install semgrep)"]
fn semgrep이_낸_sarif를_읽고_원본_파일을_찾는다() {
    use ferrite_core::sarif::{self, Level};

    if !require("semgrep --version") {
        return;
    }
    let (root, board) = analyzed_project("semgrep");
    std::fs::write(
        root.join("rules.yml"),
        "rules:\n  - id: empty-catch\n    languages: [java]\n    severity: ERROR\n    message: 예외를 삼키는 빈 catch 블록\n    pattern: |\n      try { ... } catch ($E $V) { }\n  - id: parse-int\n    languages: [java]\n    severity: INFO\n    message: 숫자 변환 $X\n    pattern: Integer.parseInt($X)\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("reports")).unwrap();
    // Semgrep(Python)은 규칙 파일을 시스템 로캘 인코딩으로 읽어, 한국어 Windows(cp949)에서는 한글 메시지가
    // 든 UTF-8 규칙을 읽다 멈춘다. UTF-8 모드로 돌린다.
    let (ok, _) = run_env(
        &root,
        "semgrep scan --config rules.yml --sarif --output reports/semgrep.sarif --metrics=off --disable-version-check .",
        &[("PYTHONUTF8", "1")],
    );
    assert!(ok, "Semgrep 분석");
    let report = root.join("reports").join("semgrep.sarif");
    assert_eq!(
        sarif::candidates(&root),
        std::slice::from_ref(&report),
        "프로젝트에서 찾는다"
    );
    // 파일 주소는 돌린 폴더 기준이고(`%SRCROOT%`의 경로는 주지 않는다) Windows에서는 역슬래시로 적는다.
    let text = std::fs::read_to_string(&report).unwrap();
    let findings = sarif::parse(&text, &root, &root.join("reports")).unwrap();
    let semgrep = |rule: &str, level, line, end| {
        ("Semgrep OSS".to_owned(), rule.to_owned(), level, line, end)
    };
    assert_eq!(
        sarif_lines(&findings, &board),
        [
            semgrep("empty-catch", Level::Error, 9, 12),
            semgrep("parse-int", Level::Note, 10, 10),
        ]
    );
    let mut messages: Vec<&str> = findings.iter().map(|f| f.message.as_str()).collect();
    messages.sort();
    assert_eq!(messages, ["숫자 변환 s", "예외를 삼키는 빈 catch 블록"]);
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

#[test]
#[ignore = "clang이 필요하다(CI 러너에는 3개 OS 모두 있다)"]
fn clang_정적_분석기가_낸_sarif를_읽고_원본_파일을_찾는다() {
    use ferrite_core::sarif::{self, Level};

    if !require("clang --version") {
        return;
    }
    // 경로에 한글과 빈칸을 넣어 SARIF 주소의 인코딩을 본다. 헤더를 쓰지 않아 OS마다 표준 헤더가 없어도 된다.
    let root = temp_dir("clang").join("게시판 프로젝트");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("reports")).unwrap();
    let board = root.join("src").join("board.c");
    std::fs::write(
        &board,
        "/* 게시판 분석 시험 */\nint deref(int *p) {\n    if (p == 0) {\n        return *p;\n    }\n    return 0;\n}\n\nint divide(int a) {\n    int zero = 0;\n    return a / zero;\n}\n",
    )
    .unwrap();
    let (ok, _) = run(
        &root,
        "clang --analyze --analyzer-output sarif -o reports/clang.sarif src/board.c",
    );
    assert!(ok, "clang 정적 분석");
    let report = root.join("reports").join("clang.sarif");
    let text = std::fs::read_to_string(&report).unwrap();
    // 판마다 꼴이 조금씩 달라 실패하면 원문을 본다.
    eprintln!("{text}");
    assert_eq!(
        sarif::candidates(&root),
        std::slice::from_ref(&report),
        "프로젝트에서 찾는다"
    );
    let findings = sarif::parse(&text, &root, &root.join("reports")).unwrap();
    let found: Vec<(String, Level, u32)> = sarif_lines(&findings, &board)
        .into_iter()
        .map(|(_, rule, level, line, _)| (rule, level, line))
        .collect();
    assert_eq!(
        found,
        [
            ("core.NullDereference".to_owned(), Level::Warning, 4),
            ("core.DivideZero".to_owned(), Level::Warning, 11),
        ]
    );
    assert!(
        findings
            .iter()
            .all(|f| f.tool.to_lowercase().contains("clang")),
        "{:?}",
        findings.iter().map(|f| &f.tool).collect::<Vec<_>>()
    );
    let messages: Vec<String> = findings.iter().map(|f| f.message.to_lowercase()).collect();
    assert!(
        messages[0].contains("null") && messages[1].contains("zero"),
        "{messages:?}"
    );
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

#[test]
#[ignore = "Maven으로 SpotBugs(spotbugs-maven-plugin 4.10.5.0, 약 31MB)를 받아 돌린다. Java 17 이상과 mvn이 필요하다"]
fn spotbugs가_낸_sarif를_읽고_원본_파일을_찾는다() {
    use ferrite_core::sarif::{self, Level};

    if !require("mvn -v") {
        return;
    }
    let root = temp_dir("spotbugs");
    let java = root.join("src/main/java/com/example/board");
    std::fs::create_dir_all(&java).unwrap();
    std::fs::write(root.join("pom.xml"), JAVA17_POM).unwrap();
    std::fs::write(
        java.join("Board.java"),
        "package com.example.board;\n\npublic class Board {\n    private String title;\n\n    public boolean same(String other) {\n        return title == other;\n    }\n\n    public int length(String s) {\n        if (s == null) {\n            return s.length();\n        }\n        return 0;\n    }\n}\n",
    )
    .unwrap();
    let (ok, _) = run(
        &root,
        "mvn -B -q compile com.github.spotbugs:spotbugs-maven-plugin:4.10.5.0:spotbugs -Dspotbugs.sarifOutput=true",
    );
    assert!(ok, "SpotBugs 분석");
    let report = root.join("target/spotbugsSarif.json");
    assert_eq!(
        sarif::candidates(&root),
        std::slice::from_ref(&report),
        "프로젝트에서 찾는다"
    );
    let text = std::fs::read_to_string(&report).unwrap();
    let findings = sarif::parse(&text, &root, &root.join("target")).unwrap();
    let np = findings
        .iter()
        .find(|f| f.rule == "NP_ALWAYS_NULL")
        .expect("null 역참조");
    assert_eq!(
        (np.tool.as_str(), np.level, np.line),
        ("SpotBugs", Level::Error, 12)
    );
    assert_eq!(
        np.message,
        "Null pointer dereference of s in com.example.board.Board.length(String)."
    );
    assert_eq!(np.path.as_deref(), Some(java.join("Board.java").as_path()));
    assert!(
        findings
            .iter()
            .any(|f| f.rule == "ES_COMPARING_PARAMETER_STRING_WITH_EQ" && f.line == 7)
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Maven으로 의존성 나무를 풀고(maven-dependency-plugin을 받는다) OSV에 온라인으로 묻고 Maven DB 묶음(약 10MB)을 받는다"]
fn 전이_의존의_log4shell을_온라인과_오프라인_db가_찾는다() {
    use ferrite_core::vuln::{Ecosystem, Finding, manifest, osv};

    if !require("mvn -v") {
        return;
    }
    let root = temp_dir("vuln");
    std::fs::write(
        root.join("pom.xml"),
        r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>com.example</groupId>
  <artifactId>board</artifactId>
  <version>1.0</version>
  <dependencies>
    <dependency>
      <groupId>org.apache.logging.log4j</groupId>
      <artifactId>log4j-slf4j-impl</artifactId>
      <version>2.14.1</version>
    </dependency>
  </dependencies>
</project>
"#,
    )
    .unwrap();
    let manifests = manifest::find(&root);
    assert_eq!(manifests.len(), 1);
    let tree = root.join("tree.txt");
    let line = manifests[0].command(&root, &tree).unwrap();
    assert!(run(&root, &line).0, "의존성 나무");
    let deps = manifests[0]
        .read(Some(&std::fs::read_to_string(&tree).unwrap()))
        .unwrap();
    let core = deps
        .iter()
        .find(|d| d.name == "org.apache.logging.log4j:log4j-core")
        .expect("전이 의존 log4j-core");
    assert_eq!(
        (core.version.as_str(), core.line, core.via.as_deref()),
        (
            "2.14.1",
            6,
            Some("org.apache.logging.log4j:log4j-slf4j-impl")
        )
    );
    let log4shell = |findings: &[Finding]| {
        findings
            .iter()
            .find(|f| f.title() == "CVE-2021-44228")
            .map(|f| {
                (
                    f.dependency.name.clone(),
                    f.fixed.clone(),
                    f.dependency.line,
                )
            })
    };
    let expected = Some((
        "org.apache.logging.log4j:log4j-core".to_owned(),
        Some("2.15.0".to_owned()),
        6,
    ));
    let online = osv::findings(&osv::query_online(&deps).unwrap(), &deps);
    assert_eq!(log4shell(&online), expected, "온라인");
    let zip = root.join("osv").join("all.zip");
    osv::download_database(Ecosystem::Maven, &zip, &mut |_, _| {}).unwrap();
    let offline = osv::findings(&osv::query_offline(&zip, &deps).unwrap(), &deps);
    assert_eq!(log4shell(&offline), expected, "오프라인");
    // 처음 검사가 만든 색인으로 다시 읽어도 같다(색인은 레코드의 자리로 묶음 목차 없이 푼다).
    assert!(osv::index_path(&zip).is_file());
    let again = osv::findings(&osv::query_offline(&zip, &deps).unwrap(), &deps);
    assert_eq!(again, offline, "색인으로 읽은 결과");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Maven으로 @DisplayName을 붙인 JUnit 5 테스트를 돌린다(의존성을 받는다). Java 17 이상과 mvn이 필요하다"]
fn maven_표시_이름의_실패만_다시() {
    if require("mvn --version") {
        표시_이름의_실패만_다시(Tool::Maven);
    }
}

#[test]
#[ignore = "Gradle로 @DisplayName을 붙인 JUnit 5 테스트를 돌린다(의존성을 받는다). Java 17 이상과 gradle이 필요하다"]
fn gradle_표시_이름의_실패만_다시() {
    if require("gradle --version") {
        표시_이름의_실패만_다시(Tool::Gradle);
    }
}

/// 보고서는 표시 이름을 적는다(Gradle은 테스트 이름에, Surefire는 클래스 이름에). 결과를 읽으면 소스의
/// `@DisplayName`으로 진짜 이름을 찾아, 실패만 다시가 그 테스트만 돌린다.
fn 표시_이름의_실패만_다시(tool: Tool) {
    let root = temp_dir(&format!("display-name-{tool:?}").to_lowercase());
    let files = [
        (
            "pom.xml",
            "<project xmlns=\"http://maven.apache.org/POM/4.0.0\"><modelVersion>4.0.0</modelVersion>\
             <groupId>demo</groupId><artifactId>calc</artifactId><version>1.0</version>\
             <properties><maven.compiler.release>17</maven.compiler.release>\
             <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding></properties>\
             <dependencies><dependency><groupId>org.junit.jupiter</groupId><artifactId>junit-jupiter</artifactId>\
             <version>5.12.2</version><scope>test</scope></dependency></dependencies>\
             <build><plugins><plugin><artifactId>maven-surefire-plugin</artifactId><version>3.5.4</version>\
             </plugin></plugins></build></project>\n",
        ),
        ("settings.gradle", "rootProject.name = 'calc'\n"),
        ("gradle.properties", "org.gradle.daemon=false\n"),
        (
            "build.gradle",
            "plugins { id 'java' }\nrepositories { mavenCentral() }\ndependencies {\n    \
             testImplementation platform('org.junit:junit-bom:5.12.2')\n    \
             testImplementation 'org.junit.jupiter:junit-jupiter'\n    \
             testRuntimeOnly 'org.junit.platform:junit-platform-launcher'\n}\n\
             tasks.withType(JavaCompile).configureEach { options.release = 17; options.encoding = 'UTF-8' }\n\
             test { useJUnitPlatform() }\n",
        ),
        (
            "src/test/java/demo/CalcTest.java",
            "package demo;\n\nimport static org.junit.jupiter.api.Assertions.assertEquals;\n\n\
             import org.junit.jupiter.api.DisplayName;\nimport org.junit.jupiter.api.Nested;\n\
             import org.junit.jupiter.api.Test;\n\n@DisplayName(\"계산기\")\nclass CalcTest {\n    \
             @Test\n    @DisplayName(\"두 수를 더한다\")\n    void adds() {\n        assertEquals(4, 1 + 2);\n    }\n\n    \
             @Test\n    @DisplayName(\"통과한다\")\n    void passes() {\n        assertEquals(3, 1 + 2);\n    }\n\n    \
             @Nested\n    @DisplayName(\"안쪽\")\n    class Inner {\n        @Test\n        @DisplayName(\"안에서 더한다\")\n        \
             void inside() {\n            assertEquals(5, 1 + 2);\n        }\n    }\n}\n",
        ),
    ];
    for (file, text) in files {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let command = match tool {
        Tool::Maven => "mvn -B test",
        _ => "gradle test",
    };
    let ids = |cases: &[Case]| {
        let mut found: Vec<(String, String, Outcome)> = cases
            .iter()
            .map(|c| {
                (
                    c.suite.clone(),
                    c.name.trim_end_matches("()").to_owned(),
                    c.outcome,
                )
            })
            .collect();
        found.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        found
    };
    let id = |suite: &str, name: &str, outcome| (suite.to_owned(), name.to_owned(), outcome);
    let since = SystemTime::now();
    let (ok, output) = run(&root, &test_report::with_report(tool, command, &root));
    assert!(!ok || tool == Tool::Maven, "{output}");
    let cases = junit(tool, &root, &root, since);
    assert_eq!(
        ids(&cases),
        [
            id("demo.CalcTest", "adds", Outcome::Failed),
            id("demo.CalcTest", "passes", Outcome::Passed),
            id("demo.CalcTest$Inner", "inside", Outcome::Failed),
        ],
        "{output}"
    );
    // 결과 트리에는 도구와 상관없이 소스의 표시 이름을 보인다.
    let mut labels: Vec<(String, String)> = cases
        .iter()
        .map(|c| {
            (
                c.suite_label.clone().unwrap_or_default(),
                c.label.clone().unwrap_or_default(),
            )
        })
        .collect();
    labels.sort();
    let label = |s: &str, n: &str| (s.to_owned(), n.to_owned());
    assert_eq!(
        labels,
        [
            label("계산기", "두 수를 더한다"),
            label("계산기", "통과한다"),
            label("안쪽", "안에서 더한다"),
        ]
    );
    // 실패의 스택에서 먼저 갈 줄은 그 테스트의 단언 줄이다(`@Nested` 안쪽 클래스도).
    let source = root.join("src/test/java/demo/CalcTest.java");
    let text = std::fs::read_to_string(&source).unwrap();
    let line_of = |needle: &str| text.lines().position(|l| l.contains(needle)).unwrap() as u32 + 1;
    for (name, needle) in [("adds", "assertEquals(4"), ("inside", "assertEquals(5")] {
        let case = cases
            .iter()
            .find(|c| c.name.trim_end_matches("()") == name)
            .unwrap();
        assert_eq!(
            test_line(&root, &root, case),
            (source.clone(), line_of(needle)),
            "{name}: {}",
            case.detail
        );
    }

    let reports = match tool {
        Tool::Maven => "target/surefire-reports",
        _ => "build/test-results",
    };
    std::fs::remove_dir_all(root.join(reports)).unwrap();
    let since = SystemTime::now();
    let line = test_report::rerun(tool, command, &failed(&cases)).unwrap();
    let (_, output) = run(&root, &test_report::with_report(tool, &line, &root));
    assert_eq!(
        ids(&junit(tool, &root, &root, since)),
        [
            id("demo.CalcTest", "adds", Outcome::Failed),
            id("demo.CalcTest$Inner", "inside", Outcome::Failed),
        ],
        "{line}\n{output}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Gradle로 JUnit 5 매개변수 테스트를 돌린다(의존성을 받는다). Java 17 이상과 gradle이 필요하다"]
fn gradle_매개변수_실행의_실패만_다시() {
    if !require("gradle --version") {
        return;
    }
    let root = temp_dir("gradle-parameterized");
    let files = [
        ("settings.gradle", "rootProject.name = 'calc'\n"),
        ("gradle.properties", "org.gradle.daemon=false\n"),
        (
            "build.gradle",
            "plugins { id 'java' }\nrepositories { mavenCentral() }\ndependencies {\n    \
             testImplementation platform('org.junit:junit-bom:5.12.2')\n    \
             testImplementation 'org.junit.jupiter:junit-jupiter'\n    \
             testRuntimeOnly 'org.junit.platform:junit-platform-launcher'\n}\n\
             tasks.withType(JavaCompile).configureEach { options.release = 17 }\n\
             test { useJUnitPlatform() }\n",
        ),
        (
            "src/test/java/demo/CalcTest.java",
            "package demo;\n\nimport static org.junit.jupiter.api.Assertions.assertEquals;\n\n\
             import org.junit.jupiter.api.Test;\nimport org.junit.jupiter.params.ParameterizedTest;\n\
             import org.junit.jupiter.params.provider.ValueSource;\n\nclass CalcTest {\n    \
             @ParameterizedTest\n    @ValueSource(ints = {1, 2})\n    void one(int n) {\n        assertEquals(1, n);\n    }\n\n    \
             @Test\n    void plain() {\n        assertEquals(2, 1 + 1);\n    }\n}\n",
        ),
    ];
    for (file, text) in files {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let command = "gradle test";
    let names = |cases: &[Case]| {
        let mut found: Vec<(String, Outcome)> =
            cases.iter().map(|c| (c.name.clone(), c.outcome)).collect();
        found.sort_by(|a, b| a.0.cmp(&b.0));
        found
    };
    let name = |n: &str, outcome| (n.to_owned(), outcome);
    let since = SystemTime::now();
    let (ok, output) = run(
        &root,
        &test_report::with_report(Tool::Gradle, command, &root),
    );
    assert!(!ok, "{output}");
    let cases = junit(Tool::Gradle, &root, &root, since);
    // 매개변수 실행은 메서드 없이 표시 이름만 적힌다.
    assert_eq!(
        names(&cases),
        [
            name("[1] 1", Outcome::Passed),
            name("[2] 2", Outcome::Failed),
            name("plain()", Outcome::Passed),
        ],
        "{output}"
    );
    // 실패만 다시: 실패 스택의 메서드(`one`)만 돌고 `plain`은 돌지 않는다.
    std::fs::remove_dir_all(root.join("build/test-results")).unwrap();
    let since = SystemTime::now();
    let line = test_report::rerun(Tool::Gradle, command, &failed(&cases)).unwrap();
    assert!(line.contains("--tests \"demo.CalcTest.one\""), "{line}");
    let (_, output) = run(&root, &test_report::with_report(Tool::Gradle, &line, &root));
    assert_eq!(
        names(&junit(Tool::Gradle, &root, &root, since)),
        [
            name("[1] 1", Outcome::Passed),
            name("[2] 2", Outcome::Failed),
        ],
        "{line}\n{output}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Gradle로 @DisplayNameGeneration을 붙인 JUnit 5 테스트를 돌린다(의존성을 받는다). Java 17 이상과 gradle이 필요하다"]
fn gradle_이름_생성기의_실패만_다시와_한글_커서의_테스트() {
    if !require("gradle --version") {
        return;
    }
    let root = temp_dir("gradle-display-gen");
    let calc = "package demo;\n\nimport static org.junit.jupiter.api.Assertions.assertEquals;\n\n\
         import org.junit.jupiter.api.DisplayNameGeneration;\nimport org.junit.jupiter.api.DisplayNameGenerator;\n\
         import org.junit.jupiter.api.Nested;\nimport org.junit.jupiter.api.Test;\n\n\
         @DisplayNameGeneration(DisplayNameGenerator.ReplaceUnderscores.class)\nclass Calc_Test {\n    \
         @Test\n    void 두_수를_더한다() {\n        assertEquals(4, 1 + 2); // 커서\n    }\n\n    \
         @Test\n    void plain() {\n        assertEquals(2, 1 + 1);\n    }\n\n    \
         @Nested\n    class 안쪽_묶음 {\n        @Test\n        void 안에서_더한다() {\n            assertEquals(5, 1 + 2);\n        }\n    }\n}\n";
    let files = [
        ("settings.gradle", "rootProject.name = 'calc'\n"),
        ("gradle.properties", "org.gradle.daemon=false\n"),
        (
            "build.gradle",
            "plugins { id 'java' }\nrepositories { mavenCentral() }\ndependencies {\n    \
             testImplementation platform('org.junit:junit-bom:5.12.2')\n    \
             testImplementation 'org.junit.jupiter:junit-jupiter'\n    \
             testRuntimeOnly 'org.junit.platform:junit-platform-launcher'\n}\n\
             tasks.withType(JavaCompile).configureEach { options.release = 17; options.encoding = 'UTF-8' }\n\
             test { useJUnitPlatform() }\n",
        ),
        ("src/test/java/demo/Calc_Test.java", calc),
        (
            "src/test/java/demo/SentenceTest.java",
            "package demo;\n\nimport static org.junit.jupiter.api.Assertions.assertEquals;\n\n\
             import org.junit.jupiter.api.DisplayNameGeneration;\nimport org.junit.jupiter.api.DisplayNameGenerator;\n\
             import org.junit.jupiter.api.Test;\n\n\
             @DisplayNameGeneration(DisplayNameGenerator.IndicativeSentences.class)\nclass SentenceTest {\n    \
             @Test\n    void 문장_이름() {\n        assertEquals(2, 1);\n    }\n\n    \
             @Test\n    void 통과() {\n        assertEquals(1, 1);\n    }\n}\n",
        ),
    ];
    for (file, text) in files {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let command = "gradle test";
    let ids = |cases: &[Case]| {
        let mut found: Vec<(String, String, Outcome)> = cases
            .iter()
            .map(|c| (c.suite.clone(), c.name.clone(), c.outcome))
            .collect();
        found.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        found
    };
    let id = |s: &str, n: &str, o| (s.to_owned(), n.to_owned(), o);
    let since = SystemTime::now();
    let (ok, output) = run(
        &root,
        &test_report::with_report(Tool::Gradle, command, &root),
    );
    assert!(!ok, "{output}");
    let cases = junit(Tool::Gradle, &root, &root, since);
    // 보고서의 생성기 이름(`두 수를 더한다`, `SentenceTest, 문장_이름()`)을 메서드로 되돌린다.
    assert_eq!(
        ids(&cases),
        [
            id("demo.Calc_Test", "plain", Outcome::Passed),
            id("demo.Calc_Test", "두_수를_더한다()", Outcome::Failed),
            id(
                "demo.Calc_Test$안쪽_묶음",
                "안에서_더한다()",
                Outcome::Failed
            ),
            id("demo.SentenceTest", "문장_이름()", Outcome::Failed),
            id("demo.SentenceTest", "통과()", Outcome::Passed),
        ],
        "{output}"
    );

    // 실패만 다시: 실패한 세 테스트만 돈다.
    std::fs::remove_dir_all(root.join("build/test-results")).unwrap();
    let since = SystemTime::now();
    let line = test_report::rerun(Tool::Gradle, command, &failed(&cases)).unwrap();
    let (_, output) = run(&root, &test_report::with_report(Tool::Gradle, &line, &root));
    let again: Vec<String> = ids(&junit(Tool::Gradle, &root, &root, since))
        .into_iter()
        .map(|(s, n, _)| format!("{s}.{n}"))
        .collect();
    assert_eq!(
        again,
        [
            "demo.Calc_Test.두_수를_더한다()",
            "demo.Calc_Test$안쪽_묶음.안에서_더한다()",
            "demo.SentenceTest.문장_이름()",
        ],
        "{line}\n{output}"
    );

    // 한글 메서드에서 커서의 테스트: 그 테스트만 돈다.
    std::fs::remove_dir_all(root.join("build/test-results")).unwrap();
    let file = root.join("src/test/java/demo/Calc_Test.java");
    let line_no = calc.lines().position(|l| l.contains("// 커서")).unwrap();
    let at = ferrite_core::test_at::test_at(&file, calc, line_no, &root).expect("커서의 테스트");
    assert_eq!(
        (at.suite.as_str(), at.name.as_str()),
        ("demo.Calc_Test", "두_수를_더한다")
    );
    let case = Case {
        suite: at.suite,
        name: at.name,
        outcome: Outcome::Passed,
        seconds: None,
        message: None,
        detail: String::new(),
        file: None,
        line: None,
        integration: false,
        task: test_report::gradle_test_task(&file),
        previous: false,
        label: None,
        suite_label: None,
    };
    let since = SystemTime::now();
    let line = test_report::run_only(Tool::Gradle, command, &[&case], &root).unwrap();
    let (_, output) = run(&root, &test_report::with_report(Tool::Gradle, &line, &root));
    let only: Vec<String> = junit(Tool::Gradle, &root, &root, since)
        .iter()
        .map(|c| c.name.clone())
        .collect();
    assert_eq!(only, ["두_수를_더한다()"], "{line}\n{output}");
    let _ = std::fs::remove_dir_all(&root);
}

/// JUnit 4 `@RunWith(Enclosed.class)`: 안쪽 정적 클래스마다 테스트를 묶는다. 두 안쪽 클래스에 같은 이름(`wrong`)을
/// 두어 다른 쪽의 것이 섞이지 않는지 본다.
const ENCLOSED: &str = "package com.example.board;\n\nimport static org.junit.Assert.assertEquals;\n\nimport org.junit.Test;\nimport org.junit.experimental.runners.Enclosed;\nimport org.junit.runner.RunWith;\n\n@RunWith(Enclosed.class)\npublic class CalcTest {\n    public static class Adding {\n        @Test\n        public void adds() {\n            assertEquals(3, 1 + 2);\n        }\n\n        @Test\n        public void wrong() {\n            assertEquals(4, 1 + 2);\n        }\n    }\n\n    public static class Subtracting {\n        @Test\n        public void wrong() {\n            assertEquals(0, 2 - 1);\n        }\n    }\n}\n";

/// `ENCLOSED`를 `java`에 두고 `tool`로 돌려, 보고서의 안쪽 클래스(`CalcTest$Adding`)·실패 줄·실패만 다시·커서의
/// 테스트(메서드, 안쪽 클래스 줄)가 그 안쪽 클래스의 것만 고르는지 본다. `report`는 보고서를 받을 폴더(Gradle은
/// 루트)다.
fn enclosed_inner_classes(tool: Tool, root: &Path, java: &Path, report: &Path) {
    std::fs::create_dir_all(java).unwrap();
    let file = java.join("CalcTest.java");
    std::fs::write(&file, ENCLOSED).unwrap();
    let command = match tool {
        Tool::Maven => "mvn -B -q test",
        _ => "gradle test",
    };
    // 보고서는 고친 시각으로 고르고 2초 앞당겨 보므로(FAT) 앞 실행의 보고서가 섞이지 않게 3초 쉬고 돌린다.
    let run_tests = |line: &str| {
        std::thread::sleep(std::time::Duration::from_secs(3));
        let since = SystemTime::now();
        run(root, &test_report::with_report(tool, line, report));
        junit(tool, root, report, since)
    };
    let tests = |cases: &[Case]| {
        let mut tests: Vec<(String, String, Outcome)> = cases
            .iter()
            .map(|c| (c.suite.clone(), c.name.clone(), c.outcome))
            .collect();
        tests.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        tests
    };
    let test = |class: &str, name: &str, outcome| {
        (
            format!("com.example.board.CalcTest${class}"),
            name.to_owned(),
            outcome,
        )
    };
    let cases = run_tests(command);
    assert_eq!(
        tests(&cases),
        [
            test("Adding", "adds", Outcome::Passed),
            test("Adding", "wrong", Outcome::Failed),
            test("Subtracting", "wrong", Outcome::Failed),
        ]
    );
    let line_of = |text: &str| ENCLOSED.lines().position(|l| l.contains(text)).unwrap();
    let subtracting = cases
        .iter()
        .find(|c| c.suite.ends_with("$Subtracting"))
        .unwrap();
    assert_eq!(
        test_line(root, root, subtracting),
        (file.clone(), line_of("assertEquals(0") as u32 + 1)
    );
    // 실패만 다시: 둘 다, 한 안쪽 클래스의 것만이면 그것만.
    let line = test_report::rerun(tool, command, &failed(&cases)).unwrap();
    assert_eq!(
        tests(&run_tests(&line)),
        [
            test("Adding", "wrong", Outcome::Failed),
            test("Subtracting", "wrong", Outcome::Failed),
        ],
        "실패만 다시({line})"
    );
    let line = test_report::rerun(tool, command, &[subtracting]).unwrap();
    assert_eq!(
        tests(&run_tests(&line)),
        [test("Subtracting", "wrong", Outcome::Failed)],
        "한 안쪽 클래스의 실패만({line})"
    );
    // 커서의 테스트: `Adding.wrong`의 몸 안, `Subtracting` 클래스 줄(그 안쪽 클래스 전체).
    for (cursor, suite, name, expected) in [
        (
            "assertEquals(4",
            "Adding",
            "wrong",
            vec![test("Adding", "wrong", Outcome::Failed)],
        ),
        (
            "class Subtracting",
            "Subtracting",
            "",
            vec![test("Subtracting", "wrong", Outcome::Failed)],
        ),
    ] {
        let at = ferrite_core::test_at::test_at(&file, ENCLOSED, line_of(cursor), root)
            .expect("커서의 테스트");
        assert_eq!(
            (at.suite.as_str(), at.name.as_str()),
            (format!("com.example.board.CalcTest${suite}").as_str(), name)
        );
        let case = Case {
            suite: at.suite,
            name: at.name,
            outcome: Outcome::Passed,
            seconds: None,
            message: None,
            detail: String::new(),
            file: None,
            line: None,
            integration: false,
            task: None,
            previous: false,
            label: None,
            suite_label: None,
        };
        let line = test_report::run_only(tool, command, &[&case], root).unwrap();
        assert_eq!(tests(&run_tests(&line)), expected, "커서의 테스트({line})");
    }
}

#[test]
#[ignore = "Maven으로 JUnit 4 Enclosed 테스트를 돌린다(의존성을 받는다). Java 17 이상과 mvn이 필요하다"]
fn maven_junit4_enclosed_안쪽_클래스만_고른다() {
    if !require("mvn -v") {
        return;
    }
    let root = temp_dir("maven-junit4-enclosed");
    std::fs::write(
        root.join("pom.xml"),
        r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>com.example</groupId>
  <artifactId>board</artifactId>
  <version>1.0</version>
  <properties>
    <maven.compiler.release>17</maven.compiler.release>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
  </properties>
  <dependencies>
    <dependency>
      <groupId>junit</groupId>
      <artifactId>junit</artifactId>
      <version>4.13.2</version>
      <scope>test</scope>
    </dependency>
  </dependencies>
  <build>
    <plugins>
      <plugin>
        <artifactId>maven-surefire-plugin</artifactId>
        <version>3.5.4</version>
      </plugin>
    </plugins>
  </build>
</project>
"#,
    )
    .unwrap();
    enclosed_inner_classes(
        Tool::Maven,
        &root,
        &root.join("src/test/java/com/example/board"),
        &root.join("reports"),
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Gradle로 JUnit 4 Enclosed 테스트를 돌린다(의존성을 받는다). Java 17 이상과 gradle이 필요하다"]
fn gradle_junit4_enclosed_안쪽_클래스만_고른다() {
    if !require("gradle --version") {
        return;
    }
    let root = gradle_project(
        "gradle-junit4-enclosed",
        &[(
            "app",
            "plugins {\n    java\n}\n\nrepositories {\n    mavenCentral()\n}\n\ndependencies {\n    testImplementation(\"junit:junit:4.13.2\")\n}\n",
        )],
    );
    enclosed_inner_classes(
        Tool::Gradle,
        &root,
        &root.join("app/src/test/java/com/example/board"),
        &root,
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// JUnit 4 `@RunWith(Parameterized.class)`: 실행마다 이름이 `adds[1: 2+2]`(이름 꼴 `{index}: {0}+{1}`)다. 이름의
/// `+`는 Surefire가 메서드 사이로 가르는 글자다.
const PARAMETERIZED: &str = "package com.example.board;\n\nimport static org.junit.Assert.assertEquals;\nimport static org.junit.Assert.assertTrue;\n\nimport java.util.Arrays;\nimport java.util.Collection;\nimport org.junit.Test;\nimport org.junit.runner.RunWith;\nimport org.junit.runners.Parameterized;\nimport org.junit.runners.Parameterized.Parameters;\n\n@RunWith(Parameterized.class)\npublic class CalcTest {\n    @Parameters(name = \"{index}: {0}+{1}\")\n    public static Collection<Object[]> data() {\n        return Arrays.asList(new Object[][] {{1, 2, 3}, {2, 2, 5}});\n    }\n\n    private final int a;\n    private final int b;\n    private final int sum;\n\n    public CalcTest(int a, int b, int sum) {\n        this.a = a;\n        this.b = b;\n        this.sum = sum;\n    }\n\n    @Test\n    public void adds() {\n        assertEquals(sum, a + b);\n    }\n\n    @Test\n    public void positive() {\n        assertTrue(a > 0);\n    }\n}\n";

/// `PARAMETERIZED`를 `java`에 두고 `tool`로 돌려, 실패 줄·실패만 다시(그 실행만)·결과의 한 실행만·커서의 테스트
/// (그 메서드의 실행 모두)를 본다. 예전에는 실행 이름을 `adds`로 줄여 두 도구 모두 아무것도 고르지 못했다.
fn junit4_parameterized_runs(tool: Tool, root: &Path, java: &Path, report: &Path) {
    std::fs::create_dir_all(java).unwrap();
    let file = java.join("CalcTest.java");
    std::fs::write(&file, PARAMETERIZED).unwrap();
    let command = match tool {
        Tool::Maven => "mvn -B -q test",
        _ => "gradle test",
    };
    // 보고서는 고친 시각으로 고르고 2초 앞당겨 보므로(FAT) 앞 실행의 보고서가 섞이지 않게 3초 쉬고 돌린다.
    let run_tests = |line: &str| {
        std::thread::sleep(std::time::Duration::from_secs(3));
        let since = SystemTime::now();
        run(root, &test_report::with_report(tool, line, report));
        junit(tool, root, report, since)
    };
    let owned = |found: &[(&str, Outcome)]| -> Vec<(String, Outcome)> {
        found.iter().map(|(n, o)| ((*n).to_owned(), *o)).collect()
    };
    let cases = run_tests(command);
    assert_eq!(
        outcomes(&cases),
        owned(&[
            ("adds[0: 1+2]", Outcome::Passed),
            ("adds[1: 2+2]", Outcome::Failed),
            ("positive[0: 1+2]", Outcome::Passed),
            ("positive[1: 2+2]", Outcome::Passed),
        ])
    );
    let wrong = failed(&cases)[0];
    let line_of = |text: &str| {
        PARAMETERIZED
            .lines()
            .position(|l| l.contains(text))
            .unwrap()
    };
    assert_eq!(
        test_line(root, root, wrong),
        (file.clone(), line_of("assertEquals(sum") as u32 + 1)
    );
    let line = test_report::rerun(tool, command, &[wrong]).unwrap();
    assert_eq!(
        outcomes(&run_tests(&line)),
        owned(&[("adds[1: 2+2]", Outcome::Failed)]),
        "실패만 다시({line})"
    );
    // 결과에서 고른 통과한 실행 하나만.
    let first = cases.iter().find(|c| c.name == "positive[0: 1+2]").unwrap();
    let line = test_report::run_only(tool, command, &[first], root).unwrap();
    assert_eq!(
        outcomes(&run_tests(&line)),
        owned(&[("positive[0: 1+2]", Outcome::Passed)]),
        "고른 실행만({line})"
    );
    // 커서가 `adds`의 몸 안이면 그 메서드의 실행 모두.
    let at =
        ferrite_core::test_at::test_at(&file, PARAMETERIZED, line_of("assertEquals(sum"), root)
            .expect("커서의 테스트");
    assert_eq!(
        (at.suite.as_str(), at.name.as_str()),
        ("com.example.board.CalcTest", "adds[*]")
    );
    let case = Case {
        suite: at.suite,
        name: at.name,
        outcome: Outcome::Passed,
        seconds: None,
        message: None,
        detail: String::new(),
        file: None,
        line: None,
        integration: false,
        task: None,
        previous: false,
        label: None,
        suite_label: None,
    };
    let line = test_report::run_only(tool, command, &[&case], root).unwrap();
    assert_eq!(
        outcomes(&run_tests(&line)),
        owned(&[
            ("adds[0: 1+2]", Outcome::Passed),
            ("adds[1: 2+2]", Outcome::Failed),
        ]),
        "커서의 테스트({line})"
    );
}

#[test]
#[ignore = "Maven으로 JUnit 4 Parameterized 테스트를 돌린다(의존성을 받는다). Java 17 이상과 mvn이 필요하다"]
fn maven_junit4_parameterized_실행을_그_이름으로_고른다() {
    if !require("mvn -v") {
        return;
    }
    let root = temp_dir("maven-junit4-parameterized");
    std::fs::write(
        root.join("pom.xml"),
        r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>com.example</groupId>
  <artifactId>board</artifactId>
  <version>1.0</version>
  <properties>
    <maven.compiler.release>17</maven.compiler.release>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
  </properties>
  <dependencies>
    <dependency>
      <groupId>junit</groupId>
      <artifactId>junit</artifactId>
      <version>4.13.2</version>
      <scope>test</scope>
    </dependency>
  </dependencies>
  <build>
    <plugins>
      <plugin>
        <artifactId>maven-surefire-plugin</artifactId>
        <version>3.5.4</version>
      </plugin>
    </plugins>
  </build>
</project>
"#,
    )
    .unwrap();
    junit4_parameterized_runs(
        Tool::Maven,
        &root,
        &root.join("src/test/java/com/example/board"),
        &root.join("reports"),
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Gradle로 JUnit 4 Parameterized 테스트를 돌린다(의존성을 받는다). Java 17 이상과 gradle이 필요하다"]
fn gradle_junit4_parameterized_실행을_그_이름으로_고른다() {
    if !require("gradle --version") {
        return;
    }
    let root = gradle_project(
        "gradle-junit4-parameterized",
        &[(
            "app",
            "plugins {\n    java\n}\n\nrepositories {\n    mavenCentral()\n}\n\ndependencies {\n    testImplementation(\"junit:junit:4.13.2\")\n}\n",
        )],
    );
    junit4_parameterized_runs(
        Tool::Gradle,
        &root,
        &root.join("app/src/test/java/com/example/board"),
        &root,
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// JUnit 4 `Parameterized`의 실행 이름이 매개변수 글 그대로(`{0}`)라 셸 글자가 든다. `ok`만 통과한다.
const SHELL_NAMES: &str = r#"package com.example.board;

import static org.junit.Assert.assertEquals;

import java.util.Arrays;
import java.util.Collection;
import org.junit.Test;
import org.junit.runner.RunWith;
import org.junit.runners.Parameterized;
import org.junit.runners.Parameterized.Parameters;

@RunWith(Parameterized.class)
public class EchoTest {
    @Parameters(name = "{0}")
    public static Collection<Object[]> data() {
        return Arrays.asList(new Object[][] {
            {"ok"}, {"say \"hi\""}, {"a|b"}, {"%OS%"}, {"$HOME"}, {"wow!"}, {"x(y)"}
        });
    }

    private final String word;

    public EchoTest(String word) {
        this.word = word;
    }

    @Test
    public void echo() {
        assertEquals("ok", word);
    }
}
"#;

/// `SHELL_NAMES`를 `tool`로 돌린 뒤 실패만 다시가 셸(Windows cmd, 그 밖 sh)에서 깨지지 않고 실패한 실행만 돌리는지 본다.
fn shell_names_rerun(tool: Tool, root: &Path, java: &Path, report: &Path) {
    std::fs::create_dir_all(java).unwrap();
    std::fs::write(java.join("EchoTest.java"), SHELL_NAMES).unwrap();
    let command = match tool {
        Tool::Maven => "mvn -B -q test",
        _ => "gradle test",
    };
    // 보고서는 고친 시각으로 고르고 2초 앞당겨 보므로(FAT) 앞 실행의 보고서가 섞이지 않게 3초 쉬고 돌린다.
    let run_tests = |line: &str| {
        std::thread::sleep(std::time::Duration::from_secs(3));
        let since = SystemTime::now();
        run(root, &test_report::with_report(tool, line, report));
        junit(tool, root, report, since)
    };
    let wrong: Vec<(String, Outcome)> = [
        "echo[$HOME]",
        "echo[%OS%]",
        "echo[a|b]",
        "echo[say \"hi\"]",
        "echo[wow!]",
        "echo[x(y)]",
    ]
    .iter()
    .map(|n| ((*n).to_owned(), Outcome::Failed))
    .collect();
    let cases = run_tests(command);
    let mut all = wrong.clone();
    all.push(("echo[ok]".to_owned(), Outcome::Passed));
    all.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(outcomes(&cases), all);
    let line = test_report::rerun(tool, command, &failed(&cases)).unwrap();
    assert_eq!(outcomes(&run_tests(&line)), wrong, "실패만 다시({line})");
}

#[test]
#[ignore = "Maven으로 셸 글자가 든 JUnit 4 매개변수 실행을 돌린다(의존성을 받는다). Java 17 이상과 mvn이 필요하다"]
fn maven_셸_글자가_든_실행_이름도_실패만_다시() {
    if !require("mvn -v") {
        return;
    }
    let root = temp_dir("maven-shell-names");
    std::fs::write(
        root.join("pom.xml"),
        r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>com.example</groupId>
  <artifactId>board</artifactId>
  <version>1.0</version>
  <properties>
    <maven.compiler.release>17</maven.compiler.release>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
  </properties>
  <dependencies>
    <dependency>
      <groupId>junit</groupId>
      <artifactId>junit</artifactId>
      <version>4.13.2</version>
      <scope>test</scope>
    </dependency>
  </dependencies>
  <build>
    <plugins>
      <plugin>
        <artifactId>maven-surefire-plugin</artifactId>
        <version>3.5.4</version>
      </plugin>
    </plugins>
  </build>
</project>
"#,
    )
    .unwrap();
    shell_names_rerun(
        Tool::Maven,
        &root,
        &root.join("src/test/java/com/example/board"),
        &root.join("reports"),
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "Gradle로 셸 글자가 든 JUnit 4 매개변수 실행을 돌린다(의존성을 받는다). Java 17 이상과 gradle이 필요하다"]
fn gradle_셸_글자가_든_실행_이름도_실패만_다시() {
    if !require("gradle --version") {
        return;
    }
    let root = gradle_project(
        "gradle-shell-names",
        &[(
            "app",
            "plugins {\n    java\n}\n\nrepositories {\n    mavenCentral()\n}\n\ndependencies {\n    testImplementation(\"junit:junit:4.13.2\")\n}\n",
        )],
    );
    shell_names_rerun(
        Tool::Gradle,
        &root,
        &root.join("app/src/test/java/com/example/board"),
        &root,
    );
    let _ = std::fs::remove_dir_all(&root);
}
