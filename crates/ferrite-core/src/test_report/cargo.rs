//! `cargo test`: 시험 도구(libtest)가 찍는 글을 읽고, 고른 테스트만 돌리는 명령을 만든다. libtest의 JSON·JUnit
//! 출력은 nightly에만 있어 글을 읽는다. 어느 패키지의 무엇(라이브러리·실행 파일·통합 테스트)이 돌았는지는 cargo의
//! JSON(`--message-format`, stable)으로 안다.
//!
//! 결과의 묶음은 `패키지::모듈`(`ferrite-core::cargo::tests`)이다. 라이브러리가 아니면 패키지 뒤에 무엇인지 적는다:
//! `패키지(bin 이름)::모듈`, `패키지(test 이름)`, 문서의 예제는 `패키지(doc)`. 다시 돌릴 때 `-p`와 `--bin` 등을 여기서
//! 만든다.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use super::{Case, Outcome, PACKAGE_CASE};

/// cmd가 받는 명령 줄(8191자)보다 짧게.
const MAX_LINE: usize = 7000;

/// 시험 도구에 넘기는 인자(` -- ` 뒤)를 가른다.
fn split_harness(command: &str) -> (&str, Option<&str>) {
    match command.split_once(" -- ") {
        Some((cargo, harness)) => (cargo, Some(harness)),
        None => (command.strip_suffix(" --").unwrap_or(command), None),
    }
}

/// 결과를 읽을 수 있게 고친 명령. 한 실행 파일의 테스트가 실패해도 다음 것을 돌리고(`--no-fail-fast`), 테스트 이름을
/// 감추는 `-q`를 뺀다. cargo는 무엇을 돌리는지 표준 오류에, 시험 도구는 결과를 표준 출력에 적어 차례를 알 수 있게 한
/// 줄기로 모은다(`2>&1`).
pub(super) fn with_report(command: &str) -> String {
    let loud = |args: &str| {
        args.split(' ')
            .filter(|w| !matches!(*w, "-q" | "--quiet"))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let command = command.trim_end().trim_end_matches("2>&1").trim_end();
    let (cargo, harness) = split_harness(command);
    let mut line = loud(cargo);
    for option in [
        "--no-fail-fast",
        "--color never",
        "--message-format=json-render-diagnostics",
    ] {
        let key = option.split([' ', '=']).next().unwrap_or(option);
        if !cargo.contains(key) {
            line.push(' ');
            line.push_str(option);
        }
    }
    if let Some(harness) = harness {
        line.push_str(" -- ");
        line.push_str(&loud(harness));
    }
    line.push_str(" 2>&1");
    line
}

/// 묶음의 앞부분: 패키지와, 라이브러리가 아니면 무엇인지(`bin`·`test`·`example`·`bench`와 이름, `doc`).
pub(crate) fn head(package: &str, kind: &str, name: &str) -> String {
    match kind {
        "bin" | "test" | "example" | "bench" => format!("{package}({kind} {name})"),
        "doc" => format!("{package}(doc)"),
        _ => package.to_owned(),
    }
}

/// 묶음의 앞부분과 모듈(없으면 빈 글).
fn split_suite(suite: &str) -> (&str, &str) {
    suite.split_once("::").unwrap_or((suite, ""))
}

/// cargo의 JSON에서 읽은 빌드 결과.
struct Artifact {
    package: String,
    kind: String,
    name: String,
    /// 실행 파일의 이름(`ferrite_core-3dd1362947dc7adb.exe`). 해시가 들어 겹치지 않는다.
    executable: Option<String>,
}

fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn artifact(event: &Value) -> Option<Artifact> {
    // `path+file:///…/ferrite-core#0.1.0`, 폴더와 이름이 다르면 `…#이름@0.1.0`, Cargo 1.77 전에는 `이름 0.1.0 (…)`.
    let id = event.get("package_id")?.as_str()?;
    let package = match id.split_once('#') {
        Some((url, rest)) => rest
            .rsplit_once('@')
            .map_or_else(|| file_name(url), |(name, _)| name),
        None => id.split(' ').next()?,
    };
    let target = event.get("target")?;
    Some(Artifact {
        package: package.to_owned(),
        kind: target.get("kind")?.get(0)?.as_str()?.to_owned(),
        name: target.get("name")?.as_str()?.to_owned(),
        executable: event
            .get("executable")
            .and_then(Value::as_str)
            .map(|path| file_name(path).to_owned()),
    })
}

static ANSI: LazyLock<Regex> = LazyLock::new(|| Regex::new("\x1b\\[[0-9;]*m").unwrap());
/// `     Running unittests src/lib.rs (target/debug/deps/demo-e676c9e0056291bb)`
static RUNNING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s{3,}Running .*\((\S.*)\)$").unwrap());
static DOC_TESTS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s{3,}Doc-tests (\S+)$").unwrap());
static STARTED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^running ([1-9]\d*) tests?$").unwrap());
static TEST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^test (.+?)(?: - (?:should panic|compile fail|compile))? \.\.\. (.*)$").unwrap()
});
static SECTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^---- (.+) (?:stdout|stderr) ----$").unwrap());
/// 문서 예제의 이름: `src/lib.rs - add (line 4)`
static DOC_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(.+?\.(?:rs|md)) - .*\(line (\d+)\)$").unwrap());

/// 시험 도구가 적은 결과. 걸린 시간(`--report-time`)은 떼고 본다.
fn outcome(text: &str) -> Option<(Outcome, Option<&str>)> {
    let word = text.split(" <").next().unwrap_or(text).trim();
    match word {
        "ok" => Some((Outcome::Passed, None)),
        "FAILED" => Some((Outcome::Failed, None)),
        "ignored" => Some((Outcome::Skipped, None)),
        _ => word
            .strip_prefix("ignored, ")
            .map(|reason| (Outcome::Skipped, Some(reason))),
    }
}

/// 지금 읽고 있는 실행 파일(문서 예제면 그 묶음).
struct Binary {
    head: String,
    doc: bool,
    /// 이 실행 파일의 첫 결과의 자리.
    first: usize,
    /// 테스트를 시작했고 맺음(`test result:`)을 아직 보지 못했다.
    open: bool,
    output: String,
}

impl Binary {
    fn case(&self, full: &str, outcome: Outcome) -> Case {
        let (suite, name) = match full.rsplit_once("::") {
            Some((module, name)) if !self.doc => (format!("{}::{module}", self.head), name),
            _ => (self.head.clone(), full),
        };
        // 문서 예제의 이름에는 그 자리가 들어 있다(오류의 자리는 임시 파일이다).
        let place = DOC_NAME.captures(full).filter(|_| self.doc);
        Case {
            suite,
            name: name.to_owned(),
            outcome,
            seconds: None,
            message: None,
            detail: String::new(),
            file: place.as_ref().map(|c| c[1].to_owned()),
            line: place.as_ref().and_then(|c| c[2].parse().ok()),
            integration: false,
            task: None,
            previous: false,
            label: None,
            suite_label: None,
        }
    }

    /// 맺음 없이 끝났으면(중단·스택 넘침·`process::exit`) 돌던 테스트의 결과가 없다. 그 실행 파일의 실패로 남긴다.
    fn finish(self, cases: &mut Vec<Case>) {
        if !self.open {
            return;
        }
        let mut case = self.case(PACKAGE_CASE, Outcome::Failed);
        let reason = self
            .output
            .lines()
            .find(|l| l.contains("process didn't exit successfully"))
            .and_then(|l| l.rsplit_once("` ("))
            .map_or("", |(_, code)| code.trim_end_matches(')'));
        case.message = Some(
            format!("테스트 실행 파일이 도중에 끝났습니다 {reason}")
                .trim()
                .into(),
        );
        case.detail = self.output;
        cases.push(case);
    }
}

/// 실패의 사유 한 줄: 패닉이면 그 글, 아니면 첫 줄(`Error: …`, `note: test did not panic as expected`).
fn message(detail: &str) -> Option<String> {
    let mut lines = detail.lines().map(str::trim).filter(|l| !l.is_empty());
    let panic = lines.clone().position(|l| l.contains("panicked at "));
    let line = match panic {
        Some(i) => {
            let line = lines.nth(i)?;
            // Rust 1.73 전에는 한 줄이다: `thread 'x' panicked at '글', src/lib.rs:5:9`.
            match line.split_once("panicked at '") {
                Some((_, old)) => {
                    return Some(old.rsplit_once("', ").map_or(old, |(m, _)| m).into());
                }
                None => lines.next().unwrap_or(line),
            }
        }
        None => lines.next()?,
    };
    Some(line.to_owned())
}

/// `with_report`로 돌린 `cargo test`의 출력을 읽는다.
pub fn parse_cargo(output: &str) -> Vec<Case> {
    let mut artifacts: Vec<Artifact> = Vec::new();
    let mut cases: Vec<Case> = Vec::new();
    let mut binary: Option<Binary> = None;
    // 실패한 테스트의 출력을 모으고 있는 결과의 자리.
    let mut section: Option<usize> = None;
    // `--test-threads=1`이면 이름을 먼저 적는다. 결과가 다음 줄에 오는(`--nocapture`의 출력이 낀) 테스트.
    let mut pending: Option<String> = None;
    for raw in output.lines() {
        if raw.starts_with('{')
            && let Ok(event) = serde_json::from_str::<Value>(raw)
            && event.get("reason").is_some()
        {
            artifacts.extend(artifact(&event));
            continue;
        }
        let line = ANSI.replace_all(raw, "");
        let started = if let Some(c) = RUNNING.captures(&line) {
            let file = file_name(&c[1]);
            let built = artifacts
                .iter()
                .find(|a| a.executable.as_deref() == Some(file));
            let head = match built {
                Some(a) => head(&a.package, &a.kind, &a.name),
                // cargo의 JSON이 없다(`--message-format`을 따로 준 명령). 실행 파일 이름에서 해시를 뗀다.
                None => {
                    let stem = file.strip_suffix(".exe").unwrap_or(file);
                    format!("{}(?)", stem.rsplit_once('-').map_or(stem, |(n, _)| n))
                }
            };
            Some((head, false))
        } else {
            DOC_TESTS.captures(&line).map(|c| {
                let library = artifacts
                    .iter()
                    .find(|a| a.name == c[1] && a.executable.is_none());
                let package = library.map_or(&c[1], |a| a.package.as_str());
                (head(package, "doc", ""), true)
            })
        };
        if let Some((head, doc)) = started {
            if let Some(last) = binary.take() {
                last.finish(&mut cases);
            }
            (section, pending) = (None, None);
            binary = Some(Binary {
                head,
                doc,
                first: cases.len(),
                open: false,
                output: String::new(),
            });
            continue;
        }
        let Some(binary) = &mut binary else {
            continue;
        };
        binary.output.push_str(&line);
        binary.output.push('\n');
        if STARTED.is_match(&line) {
            binary.open = true;
        } else if line.starts_with("test result: ") {
            binary.open = false;
            (section, pending) = (None, None);
        } else if let Some(c) = SECTION.captures(&line) {
            section = cases[binary.first..]
                .iter()
                .position(|case| full_name(case) == c[1])
                .map(|i| binary.first + i);
        } else if line == "failures:" {
            section = None;
        } else if let Some(i) = section {
            cases[i].detail.push_str(&line);
            cases[i].detail.push('\n');
        } else {
            let test = TEST.captures(&line);
            let name = test.as_ref().map(|c| c[1].to_owned());
            let text = test
                .as_ref()
                .and_then(|c| c.get(2))
                .map_or(&*line, |m| m.as_str());
            match (outcome(text), name.or_else(|| pending.clone())) {
                (Some((outcome, reason)), Some(name)) => {
                    let mut case = binary.case(&name, outcome);
                    case.message = reason.map(str::to_owned);
                    cases.push(case);
                    pending = None;
                }
                (None, name) if test.is_some() => pending = name,
                _ => {}
            }
        }
    }
    if let Some(last) = binary {
        last.finish(&mut cases);
    }
    for case in &mut cases {
        if case.outcome == Outcome::Failed && case.message.is_none() {
            case.message = message(&case.detail);
        }
    }
    cases
}

fn full_name(case: &Case) -> String {
    filter(&case.suite, &case.name)
}

/// 시험 도구가 아는 이름(`cargo::tests::이름`). 이름이 빈 것(모듈 전체)은 모듈이다.
fn filter(suite: &str, name: &str) -> String {
    match (split_suite(suite).1, name) {
        ("", name) => name.to_owned(),
        (module, "") => module.to_owned(),
        (module, name) => format!("{module}::{name}"),
    }
}

/// 테스트(묶음 `suite`·이름 `name`, 빈 이름은 묶음 전체)를 디버거로 띄울 때: 그것이 든 테스트 실행 파일만 빌드하는
/// 인자(`--lib`)와, 그 실행 파일에 줄 인자. 문서 예제는 실행 파일이 남지 않아 None이다.
pub(crate) fn debug_arguments(suite: &str, name: &str) -> Option<(String, Vec<String>)> {
    let (_, target) = selector(split_suite(suite).0).filter(|(_, what)| what != "--doc")?;
    let filter = filter(suite, name);
    // 출력을 바로 보이고 한 스레드로 돌린다(다른 테스트가 함께 멈추지 않게).
    let mut args: Vec<String> = vec!["--nocapture".into(), "--test-threads=1".into()];
    if !name.is_empty() {
        // 하나를 고른 것이면 `#[ignore]`여도 돌린다.
        args.extend(["--exact".into(), "--include-ignored".into()]);
    }
    if !filter.is_empty() {
        args.push(filter);
    }
    Some((target, args))
}

/// 묶음의 패키지.
pub(crate) fn package(suite: &str) -> &str {
    let head = split_suite(suite).0;
    head.split_once('(').map_or(head, |(package, _)| package)
}

/// `cargo build`·`cargo test --no-run`에 `--message-format=json-render-diagnostics`를 준 출력에서 빌드한 실행 파일.
/// 통합 테스트는 패키지의 보통 실행 파일도 함께 빌드하므로 테스트 실행 파일이 있으면 그것이다.
pub fn built_executable(output: &str) -> Option<String> {
    let built: Vec<(bool, String)> = output
        .lines()
        .filter(|line| line.starts_with(JSON))
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|event| {
            let test = event.pointer("/profile/test").and_then(Value::as_bool);
            let executable = event.get("executable")?.as_str()?;
            Some((test == Some(true), executable.to_owned()))
        })
        .collect();
    built
        .iter()
        .rfind(|(test, _)| *test)
        .or(built.last())
        .map(|(_, executable)| executable.clone())
}

/// cargo의 JSON 한 줄의 앞.
const JSON: &str = "{\"reason\":";

/// 사람에게 보일 출력(cargo의 JSON과, CTest 테스트 디버그가 물은 `ctest --show-only=json-v1`의 답을 뺀다). CTest의
/// 답은 여러 줄이고 맨 앞 줄 `{`에서 맨 앞 줄 `}`까지다.
pub fn without_json(output: &str) -> String {
    let mut shown = String::new();
    let mut block: Option<String> = None;
    for line in output.split_inclusive('\n') {
        if let Some(lines) = &mut block {
            lines.push_str(line);
            if line.trim_end() == "}" {
                let lines = block.take().unwrap_or_default();
                if !lines.contains("\"ctestInfo\"") {
                    shown.push_str(&lines);
                }
            }
        } else if line.trim_end() == "{" {
            block = Some(line.to_owned());
        } else if !line.starts_with(JSON) {
            shown.push_str(line);
        }
    }
    shown + &block.unwrap_or_default()
}

/// 묶음의 앞부분을 고르는 인자(패키지, 무엇). 어느 패키지인지 모르면 None.
fn selector(head: &str) -> Option<(&str, String)> {
    let Some((package, what)) = head.split_once('(') else {
        return Some((head, "--lib".to_owned()));
    };
    match what.trim_end_matches(')') {
        "?" => None,
        what => Some((package, format!("--{what}"))),
    }
}

/// 고른 테스트(`cases`)만 돌리는 명령. 명령이 패키지나 무엇을 돌릴지 정하지 않았으면 그 테스트가 든 것만 빌드하게 고른다.
pub(super) fn rerun(command: &str, cases: &[&Case]) -> String {
    const SELECTS: [&str; 15] = [
        "-p",
        "--package",
        "--workspace",
        "--all",
        "--exclude",
        "--lib",
        "--bin",
        "--bins",
        "--test",
        "--tests",
        "--example",
        "--examples",
        "--bench",
        "--benches",
        "--doc",
    ];
    let (cargo, harness) = split_harness(command);
    let mut line = cargo.trim_end().to_owned();
    let selects = cargo
        .split_whitespace()
        .any(|w| SELECTS.contains(&w.split('=').next().unwrap_or(w)) || w == "--all-targets");
    let selectors: Option<Vec<(&str, String)>> = cases
        .iter()
        .map(|c| selector(split_suite(&c.suite).0))
        .collect();
    if let Some(selectors) = selectors.filter(|_| !selects) {
        let mut words: Vec<String> = Vec::new();
        for (package, _) in &selectors {
            words.push(format!("-p {package}"));
        }
        // `--doc`은 다른 것과 함께 고르지 못한다. 섞였으면 그 패키지의 것을 모두 돌린다(거르기로 나머지는 0개다).
        let docs = selectors.iter().filter(|(_, what)| what == "--doc").count();
        if docs == 0 || docs == selectors.len() {
            words.extend(selectors.into_iter().map(|(_, what)| what));
        }
        for word in super::dedup_strings(words) {
            line.push(' ');
            line.push_str(&word);
        }
    }
    // 실행 파일 전체(통합 테스트 파일, 도중에 끝난 실행 파일)가 있으면 거르지 않는다.
    let whole = |c: &&&Case| full_name(c).is_empty() || c.name == PACKAGE_CASE;
    let mut filters = Vec::new();
    if !cases.iter().any(|c| whole(&c)) {
        // 모듈 전체는 이름의 앞부분이라 `--exact`로 고르지 못한다.
        if cases.iter().all(|c| !c.name.is_empty()) {
            filters.push("--exact".to_owned());
        }
        filters.extend(cases.iter().map(|c| format!("\"{}\"", full_name(c))));
    }
    let args: Vec<String> = harness
        .map(str::to_owned)
        .into_iter()
        .chain(super::dedup_strings(filters))
        .collect();
    if !args.is_empty() {
        line.push_str(" -- ");
        line.push_str(&args.join(" "));
    }
    // 실패가 아주 많으면 명령 줄에 다 들지 않는다. 전체를 다시 돌린다.
    if line.len() > MAX_LINE {
        command.to_owned()
    } else {
        line
    }
}

/// 테스트를 돌리기 시작했는지. cargo는 모두 빌드한 뒤에 돌리므로, 하나라도 돌았으면 빌드는 깨지지 않았다.
pub(super) fn built(output: &str) -> bool {
    output
        .lines()
        .any(|l| RUNNING.is_match(l) || DOC_TESTS.is_match(l))
}
