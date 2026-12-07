//! 에디터 커서가 든 테스트(메서드·함수)를 소스 글만 보고 알아본다(언어 서버 없이). 테스트 창이 그것만 돌린다
//! (`test_report::run_only`). 돌릴 때의 묶음(`suite`)과 이름은 그 도구의 보고서가 적는 꼴에 맞춘다. 커서가 테스트
//! 메서드 밖이면 묶음 전체(이름이 빈 것)다: Java·Kotlin은 클래스, Python은 품은 `Test` 클래스나 파일, Go는 패키지.
//! - Java·Kotlin: `@Test`류 어노테이션이 붙은 메서드. 묶음은 `패키지.클래스`(커서 위로 가장 가까운 클래스).
//! - Python: `test`로 시작하는 함수. 묶음은 돌린 폴더 기준 모듈(`tests.test_a`)과 품은 클래스(`.TestX`).
//! - Rust: `#[test]`류 속성이 붙은 함수. 묶음은 패키지와 모듈(`test_report::cargo`)이다.
//! - Go: `func TestX(t *testing.T)`. 묶음은 `go.mod`의 모듈 경로와 폴더(`example.com/board/calc`).
//! - C·C++: GoogleTest의 `TEST(묶음, 이름)`·`TEST_F`, Catch2의 `TEST_CASE("이름")`. CTest가 아는 이름(GoogleTest는
//!   `gtest_discover_tests`가 등록하는 `묶음.이름`)으로 적고 묶음은 비운다. 커서가 테스트 밖이면 None이다.

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::json;

use crate::debug_config::DebugConfig;

/// 커서의 테스트가 쓰는 테스트 도구의 갈래.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TestLang {
    /// Maven·Gradle.
    Jvm,
    Python,
    Go,
    Rust,
    /// CTest로 돌리는 C·C++ 테스트.
    Cpp,
}

impl TestLang {
    /// 파일 확장자로 고른다.
    pub fn of(path: &Path) -> Option<TestLang> {
        match path.extension()?.to_str()? {
            "java" | "kt" => Some(TestLang::Jvm),
            "py" => Some(TestLang::Python),
            "go" => Some(TestLang::Go),
            "rs" => Some(TestLang::Rust),
            "c" | "cc" | "cpp" | "cxx" => Some(TestLang::Cpp),
            _ => None,
        }
    }
}

/// 커서가 든 테스트.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TestAt {
    pub lang: TestLang,
    pub suite: String,
    /// 빈 글이면 묶음 전체다.
    pub name: String,
}

/// `path` 파일(글 `text`)의 `line`(0부터) 줄이 든 테스트. Python의 모듈 이름은 테스트를 돌릴 폴더(`dir`) 기준이다.
/// 테스트 메서드·함수 밖이면 그 묶음 전체다. 파일에 테스트가 없으면 None.
pub fn test_at(path: &Path, text: &str, line: usize, dir: &Path) -> Option<TestAt> {
    let lines: Vec<&str> = text.lines().collect();
    if line >= lines.len() {
        return None;
    }
    match TestLang::of(path)? {
        // JUnit 4 `Parameterized`의 실행은 보고서에 `adds[1]`로 남고 두 도구 모두 `adds`로는 고르지 못한다. 메서드의
        // 실행 모두를 고르는 `adds[*]`로 적는다(Surefire 3.5.4·Gradle 9.2가 그것만 골랐다).
        TestLang::Jvm => jvm(&lines, line).map(|mut at| {
            if !at.name.is_empty() && junit4_parameterized(&lines, line) {
                at.name.push_str("[*]");
            }
            at
        }),
        TestLang::Python => python(path, &lines, line, dir),
        TestLang::Go => go(path, &lines, line),
        TestLang::Rust => rust(path, text, line),
        TestLang::Cpp => cpp(&lines, line),
    }
}

/// GoogleTest의 `TEST(묶음, 이름)`·`TEST_F`·`TYPED_TEST`, Catch2의 `TEST_CASE("이름")`. 매개변수 테스트(`TEST_P`)는
/// CTest 이름에 앞붙이·번호가 붙어 고르지 못하므로 뺀다.
static CPP_TEST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^\s*(?:(?:TEST|TEST_F|TYPED_TEST)\s*\(\s*(\w+)\s*,\s*(\w+)\s*\)|TEST_CASE\s*\(\s*"((?:[^"\\]|\\.)*)")"#)
        .unwrap()
});

/// C·C++: 커서를 품은 테스트(위로 가장 가까운 매크로와 그 본문). 이름은 CTest가 아는 꼴이다.
fn cpp(lines: &[&str], line: usize) -> Option<TestAt> {
    let (start, name) = (0..=line).rev().find_map(|i| {
        let found = CPP_TEST.captures(lines[i])?;
        let name = match (found.get(1), found.get(2), found.get(3)) {
            (Some(suite), Some(test), _) => format!("{}.{}", suite.as_str(), test.as_str()),
            (_, _, Some(name)) => name.as_str().to_owned(),
            _ => return None,
        };
        Some((i, name))
    })?;
    block_end(lines, start).filter(|&end| end >= line)?;
    Some(TestAt {
        lang: TestLang::Cpp,
        suite: String::new(),
        name,
    })
}

static RUST_TEST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^#\[\s*(?:\w+\s*::\s*)*(test|rstest|test_case)\b").unwrap());

/// Rust 소스의 테스트 함수나 모듈: 속성·주석까지의 줄들과 그것을 가리키는 모듈 경로, 이름(모듈이면 빈 글).
struct RustItem {
    rows: std::ops::RangeInclusive<usize>,
    modules: Vec<String>,
    name: String,
}

/// 커서를 품은 테스트 함수. 아니면 테스트가 든 가장 안쪽 모듈(`mod tests`), 그것도 아니면 파일의 모듈 전체다. 글자열과
/// 수명(`'a`) 때문에 중괄호를 세지 않고 구문 나무로 본다.
fn rust(path: &Path, text: &str, line: usize) -> Option<TestAt> {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .ok()?;
    let tree = parser.parse(text, None)?;
    let (mut tests, mut modules) = (Vec::new(), Vec::new());
    rust_items(tree.root_node(), text, &[], &mut tests, &mut modules);
    if tests.is_empty() {
        return None;
    }
    let found = tests.iter().find(|t| t.rows.contains(&line)).or_else(|| {
        modules
            .iter()
            .filter(|m| m.rows.contains(&line))
            .filter(|m| tests.iter().any(|t| t.modules.starts_with(&m.modules)))
            .max_by_key(|m| m.modules.len())
    });
    let mut suite = crate::cargo::test_suite(path)?;
    for module in found.into_iter().flat_map(|item| &item.modules) {
        suite.push_str("::");
        suite.push_str(module);
    }
    Some(TestAt {
        lang: TestLang::Rust,
        suite,
        name: found.map(|item| item.name.clone()).unwrap_or_default(),
    })
}

fn rust_items(
    parent: tree_sitter::Node,
    text: &str,
    path: &[String],
    tests: &mut Vec<RustItem>,
    modules: &mut Vec<RustItem>,
) {
    let source = |node: tree_sitter::Node| text.get(node.byte_range()).unwrap_or_default();
    // 다음 항목에 붙을 속성·주석이 시작한 줄과 테스트 속성(`test`·`rstest`·`test_case`).
    let mut start = None;
    let mut attributes: Vec<String> = Vec::new();
    let mut previous = None;
    let mut cursor = parent.walk();
    for node in parent.named_children(&mut cursor) {
        match node.kind() {
            "attribute_item" | "line_comment" | "block_comment" => {
                // 앞 항목의 줄 끝에 단 주석은 다음 항목의 것이 아니다.
                if previous != Some(node.start_position().row) {
                    start.get_or_insert(node.start_position().row);
                }
                attributes.extend(RUST_TEST.captures(source(node)).map(|c| c[1].to_owned()));
                continue;
            }
            kind @ ("function_item" | "mod_item") => {
                let first = start.unwrap_or(node.start_position().row);
                let rows = first..=node.end_position().row;
                let name = node.child_by_field_name("name").map(source);
                let name = name.unwrap_or_default().to_owned();
                let mut inner = path.to_vec();
                if kind == "mod_item" {
                    inner.push(name);
                    if let Some(body) = node.child_by_field_name("body") {
                        rust_items(body, text, &inner, tests, modules);
                        modules.push(RustItem {
                            rows,
                            modules: inner,
                            name: String::new(),
                        });
                    }
                } else if !attributes.is_empty() {
                    // 값마다 테스트를 만드는 속성은 함수 이름의 모듈에 `case_1` 등으로 남는다. 그 모듈 전체를 고른다.
                    let many = attributes.iter().any(|a| a != "test");
                    let name = if many {
                        inner.push(name);
                        String::new()
                    } else {
                        name
                    };
                    tests.push(RustItem {
                        rows,
                        modules: inner,
                        name,
                    });
                }
            }
            _ => {}
        }
        previous = Some(node.end_position().row);
        start = None;
        attributes.clear();
    }
}

static JAVA_METHOD: LazyLock<Regex> =
    // 이름은 한글 같은 유니코드 글자로도 시작한다(`void 두_수를_더한다()`).
    LazyLock::new(|| Regex::new(r"\bvoid\s+([\p{L}_$][\w$]*)\s*\(").unwrap());
static KOTLIN_FUN: LazyLock<Regex> =
    // 이름은 둘째 묶음이 백틱 이름(`` fun `adds two numbers`() ``)이다.
    LazyLock::new(|| Regex::new(r"\bfun\s+(?:([\p{L}_$][\w$]*)|`([^`]+)`)\s*\(").unwrap());
static TEST_ANNOTATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"@(?:[\w.]+\.)?(?:Test|ParameterizedTest|RepeatedTest|TestFactory|TestTemplate)\b")
        .unwrap()
});
static PACKAGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*package\s+([\w.]+)").unwrap());
static CLASS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:class|object)\s+([\p{L}_$][\w$]*)").unwrap());

/// Java·Kotlin: 커서 위로 가장 가까운 메서드가 커서를 품고 테스트 어노테이션이 붙었으면 그 테스트. 아니면 커서 위로
/// 가장 가까운 클래스(위에 없으면 파일의 첫 클래스) 전체다. 파일에 테스트 어노테이션이 없으면 None.
fn jvm(lines: &[&str], line: usize) -> Option<TestAt> {
    if !lines.iter().any(|l| TEST_ANNOTATION.is_match(l)) {
        return None;
    }
    // 품은 클래스들. 없으면(클래스 밖) 위로 가장 가까운 클래스, 그것도 없으면(import 줄) 파일의 첫 클래스.
    let class_at = |at: usize| {
        let nested: Vec<String> = enclosing_classes(lines, at)
            .into_iter()
            .map(|(_, name)| name)
            .collect();
        if !nested.is_empty() {
            return Some(nested.join("$"));
        }
        lines[..=at]
            .iter()
            .rev()
            .chain(lines.iter())
            .find_map(|l| CLASS.captures(l).map(|c| c[1].to_owned()))
    };
    let (class, name) = match jvm_test_method(lines, line) {
        Some((start, name)) => (class_at(start)?, name),
        None => (class_at(line)?, String::new()),
    };
    let package = lines
        .iter()
        .find_map(|l| PACKAGE.captures(l).map(|c| c[1].to_owned()));
    Some(TestAt {
        lang: TestLang::Jvm,
        suite: match package {
            Some(package) => format!("{package}.{class}"),
            None => class,
        },
        name,
    })
}

static DISPLAY_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"@(?:[\w.]+\.)?DisplayName\s*\(\s*"((?:[^"\\]|\\.)*)"\s*\)"#).unwrap()
});

/// Java·Kotlin 파일의 `@DisplayName("…")`마다 (표시 이름, 그것이 붙은 테스트나 클래스). 클래스면 이름이 빈
/// 것(묶음 전체)이다. 보고서가 표시 이름을 적으면(Gradle은 테스트 이름에, Surefire는 클래스 이름에) 다시 돌릴
/// 진짜 이름을 여기서 찾는다.
pub fn jvm_display_names(text: &str) -> Vec<(String, TestAt)> {
    let lines: Vec<&str> = text.lines().collect();
    let declares = |l: &str| CLASS.is_match(l) || JAVA_METHOD.is_match(l) || KOTLIN_FUN.is_match(l);
    let mut names = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        for c in DISPLAY_NAME.captures_iter(line) {
            // 어노테이션 줄이나 그 아래의 첫 선언(메서드·클래스)에 붙는다.
            let after = &line[c.get(0).unwrap().end()..];
            let Some(at) = (if declares(after) { Some(i) } else { None })
                .or_else(|| (i + 1..lines.len()).find(|&j| declares(lines[j])))
                .and_then(|j| jvm(&lines, j))
            else {
                continue;
            };
            let display = c[1].replace("\\\"", "\"").replace("\\\\", "\\");
            names.push((display, at));
        }
    }
    names
}

/// Java·Kotlin 파일의 테스트 메서드들(테스트 어노테이션이 붙은 것, 묶음은 `@Nested`면 `CalcTest$Inner`).
pub fn jvm_tests(text: &str) -> Vec<TestAt> {
    let lines: Vec<&str> = text.lines().collect();
    let declares = |l: &str| JAVA_METHOD.is_match(l) || KOTLIN_FUN.is_match(l);
    let mut tests: Vec<TestAt> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let Some(m) = TEST_ANNOTATION.find(line) else {
            continue;
        };
        let at = (declares(&line[m.end()..]).then_some(i))
            .or_else(|| (i + 1..lines.len()).find(|&j| declares(lines[j])))
            .and_then(|j| jvm(&lines, j))
            .filter(|at| !at.name.is_empty());
        if let Some(at) = at.filter(|at| !tests.contains(at)) {
            tests.push(at);
        }
    }
    tests
}

/// `line` 줄을 품은 클래스들(선언 줄, 이름. 바깥부터). JUnit 5 `@Nested` 안쪽 클래스는 보고서(`CalcTest$Inner`)처럼 이어
/// 묶음이 된다. 몸(`{`)이 없는 선언(Kotlin `data class P(val x: Int)`)은 뒤 선언의 몸을 제 것으로 세지 않는다.
fn enclosing_classes(lines: &[&str], line: usize) -> Vec<(usize, String)> {
    (0..=line)
        .filter_map(|i| CLASS.captures(lines[i]).map(|c| (i, c[1].to_owned())))
        .filter(|&(i, _)| {
            let Some(open) = (i..lines.len()).find(|&j| lines[j].contains('{')) else {
                return false;
            };
            let declares =
                |l: &&str| CLASS.is_match(l) || JAVA_METHOD.is_match(l) || KOTLIN_FUN.is_match(l);
            !lines[i + 1..=open].iter().any(declares)
                && block_end(lines, i).is_some_and(|end| end >= line)
        })
        .collect()
}

static RUN_WITH_PARAMETERIZED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"@(?:[\w.]+\.)?RunWith\s*\(\s*(?:[\w.]+\.)?Parameterized(?:\.class|::class)\s*\)")
        .unwrap()
});

/// `line`이 JUnit 4 `@RunWith(Parameterized.class)` 클래스 안인지: 그 줄을 품은 가장 안쪽 클래스(Enclosed의 안쪽
/// 클래스면 그것)의 선언 줄이나 그 위의 어노테이션·주석 줄(앞 선언이나 import가 끝난 곳까지)에 있다.
fn junit4_parameterized(lines: &[&str], line: usize) -> bool {
    let Some(&(class, _)) = enclosing_classes(lines, line).last() else {
        return false;
    };
    lines[..=class]
        .iter()
        .rev()
        .enumerate()
        .take_while(|(k, l)| *k == 0 || !l.trim_end().ends_with([';', '{', '}']))
        .any(|(_, l)| RUN_WITH_PARAMETERIZED.is_match(l))
}

/// 커서를 품은 테스트 메서드의 (시작 줄, 이름). 커서 위로 가장 가까운 메서드가 중괄호로 커서를 품고 그 줄이나 위의
/// 어노테이션·주석·빈 줄에 테스트 어노테이션이 있어야 한다.
fn jvm_test_method(lines: &[&str], line: usize) -> Option<(usize, String)> {
    let (start, name) = (0..=line).rev().find_map(|i| {
        let m = JAVA_METHOD
            .captures(lines[i])
            .or_else(|| KOTLIN_FUN.captures(lines[i]))?;
        Some((i, m.get(1).or(m.get(2))?.as_str().to_owned()))
    })?;
    if block_end(lines, start)? < line {
        return None;
    }
    let mut annotated = TEST_ANNOTATION.is_match(lines[start]);
    for above in lines[..start].iter().rev() {
        let trimmed = above.trim();
        let note = trimmed.is_empty()
            || trimmed.starts_with('@')
            || trimmed.starts_with("//")
            || trimmed.starts_with("/*")
            || trimmed.starts_with('*');
        if !note {
            break;
        }
        annotated |= TEST_ANNOTATION.is_match(trimmed);
    }
    annotated.then_some((start, name))
}

/// `start` 줄에서 처음 여는 중괄호의 블록이 닫히는 줄. 글자열·글자·주석 안의 중괄호는 세지 않는다(Java·Kotlin·Go).
fn block_end(lines: &[&str], start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut opened = false;
    let mut in_block_comment = false;
    for (i, line) in lines.iter().enumerate().skip(start) {
        let mut chars = line.chars().peekable();
        let mut quote: Option<char> = None;
        while let Some(c) = chars.next() {
            if in_block_comment {
                if c == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    in_block_comment = false;
                }
                continue;
            }
            if let Some(q) = quote {
                if c == '\\' {
                    chars.next();
                } else if c == q {
                    quote = None;
                }
                continue;
            }
            match c {
                '"' | '\'' | '`' => quote = Some(c),
                '/' if chars.peek() == Some(&'/') => break,
                '/' if chars.peek() == Some(&'*') => {
                    chars.next();
                    in_block_comment = true;
                }
                '{' => {
                    depth += 1;
                    opened = true;
                }
                '}' => {
                    depth = depth.saturating_sub(1);
                    if opened && depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
    }
    None
}

static PY_DEF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\s*)(?:async\s+)?def\s+([A-Za-z_]\w*)\s*\(").unwrap());
static PY_CLASS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\s*)class\s+([A-Za-z_]\w*)").unwrap());

fn indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// Python: 커서를 품은 가장 안쪽 `def`가 `test`로 시작하면 그 테스트(품은 클래스들을 묶음에 붙인다). 아니면 커서를
/// 품은 가장 안쪽 클래스가 `Test`로 시작하면 그 클래스 전체, 아니면 파일 전체다. 파일에 `test` 함수가 없으면 None.
fn python(path: &Path, lines: &[&str], line: usize, dir: &Path) -> Option<TestAt> {
    if !lines
        .iter()
        .any(|l| PY_DEF.captures(l).is_some_and(|c| c[2].starts_with("test")))
    {
        return None;
    }
    // 커서 줄부터 위로, 커서를 품는(들여쓰기가 더 얕은) 첫 `def`.
    let mut limit = usize::MAX;
    let mut found = None;
    for i in (0..=line).rev() {
        let text = lines[i];
        if text.trim().is_empty() {
            continue;
        }
        let depth = indent(text);
        if let Some(c) = PY_DEF.captures(text)
            && (i == line || depth < limit)
        {
            found = Some((i, depth, c[2].to_owned()));
            break;
        }
        limit = limit.min(depth);
    }
    let mut module = python_module(path, dir);
    match found {
        Some((start, depth, name)) if name.starts_with("test") => {
            module.extend(python_classes(lines, start, depth));
            Some(TestAt {
                lang: TestLang::Python,
                suite: module.join("."),
                name,
            })
        }
        _ => {
            // 커서 줄(빈 줄이면 들여쓰기를 모른다)을 품은 클래스들.
            let depth = lines[..=line]
                .iter()
                .rev()
                .find(|l| !l.trim().is_empty())
                .map_or(0, |l| indent(l) + 1);
            let mut classes = python_classes(lines, line + 1, depth);
            while classes.last().is_some_and(|c| !c.starts_with("Test")) {
                classes.pop();
            }
            module.extend(classes);
            Some(TestAt {
                lang: TestLang::Python,
                suite: module.join("."),
                name: String::new(),
            })
        }
    }
}

/// `end` 줄 앞에서 들여쓰기 `depth`보다 얕게 품은 클래스들(바깥부터).
fn python_classes(lines: &[&str], end: usize, depth: usize) -> Vec<String> {
    let mut classes = Vec::new();
    let mut outer = depth;
    for text in lines[..end].iter().rev() {
        if outer == 0 {
            break;
        }
        if text.trim().is_empty() {
            continue;
        }
        let d = indent(text);
        if d < outer {
            if let Some(c) = PY_CLASS.captures(text) {
                classes.push(c[2].to_owned());
            }
            outer = d;
        }
    }
    classes.reverse();
    classes
}

/// 돌릴 폴더(`dir`) 기준 모듈 이름의 마디(`tests`, `test_calc`).
fn python_module(path: &Path, dir: &Path) -> Vec<String> {
    path.strip_prefix(dir)
        .unwrap_or(path)
        .with_extension("")
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect()
}

static GO_TEST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^func\s+(Test\w*)\s*\(\s*\w+\s+\*testing\.T\s*\)").unwrap());
static GO_MODULE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^module\s+(\S+)").unwrap());

/// Go: 커서를 품은 `func TestX(t *testing.T)`. 아니면 패키지 전체다. 묶음은 `go.mod`의 모듈 경로에 그 폴더를 붙인
/// 패키지 경로다. 파일에 테스트 함수가 없으면 None.
fn go(path: &Path, lines: &[&str], line: usize) -> Option<TestAt> {
    if !lines.iter().any(|l| GO_TEST.is_match(l)) {
        return None;
    }
    let name = (0..=line)
        .rev()
        .find_map(|i| GO_TEST.captures(lines[i]).map(|c| (i, c[1].to_owned())))
        .filter(|(start, _)| block_end(lines, *start).is_some_and(|end| end >= line))
        .map(|(_, name)| name)
        .unwrap_or_default();
    let dir = path.parent()?;
    let root = dir.ancestors().find(|d| d.join("go.mod").is_file())?;
    let text = std::fs::read_to_string(root.join("go.mod")).ok()?;
    let module = GO_MODULE.captures(&text)?[1].to_owned();
    let relative = dir.strip_prefix(root).ok()?;
    let mut suite = module;
    for part in relative.components() {
        suite.push('/');
        suite.push_str(&part.as_os_str().to_string_lossy());
    }
    Some(TestAt {
        lang: TestLang::Go,
        suite,
        name,
    })
}

/// 커서의 테스트(`at`, `path` 파일)를 디버거로 띄우는 구성. Python은 debugpy로 pytest 모듈을 노드 ID와 함께
/// 띄우고(작업 폴더는 `dir`, 디버그 대상 Python은 어댑터가 사용자의 것으로 채운다), Go는 delve의 test 모드로 그
/// 패키지 폴더를 `-test.run`과 함께 띄운다. Rust는 테스트 실행 파일을 빌드한 뒤 codelldb로 그 테스트만 띄운다. 이름이
/// 빈 것(묶음 전체)은 거르지 않는다. Java·Kotlin은 None이다: 테스트 창이 테스트 JVM을 디버거를 기다리게 띄우고
/// (`test_report::with_jvm_debug`) `jvm_attach_config`로 붙는다.
pub fn debug_config(at: &TestAt, path: &Path, dir: &Path) -> Option<DebugConfig> {
    let mut build = None;
    let (name, adapter, arguments) = match at.lang {
        // 그 파일이 든 CMake 프로젝트의 빌드 폴더로 결과 트리의 CTest 디버그와 같게 띄운다.
        TestLang::Cpp => {
            let project = crate::cmake::project(dir, path)?;
            return ctest_debug_config(&at.name, &project.dir);
        }
        TestLang::Python => {
            let module = python_module(path, dir).len();
            let mut id = path
                .strip_prefix(dir)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            for class in at.suite.split('.').skip(module) {
                id.push_str("::");
                id.push_str(class);
            }
            if !at.name.is_empty() {
                id.push_str("::");
                id.push_str(&at.name);
            }
            let arguments = json!({
                "module": "pytest",
                "args": [id],
                "cwd": dir,
                "console": "internalConsole",
                "justMyCode": true,
            });
            (id, "debugpy", arguments)
        }
        TestLang::Go => {
            let mut arguments = json!({ "mode": "test", "program": path.parent()? });
            if !at.name.is_empty() {
                arguments["args"] = json!(["-test.run", format!("^{}$", at.name)]);
            }
            let name = if at.name.is_empty() {
                at.suite.clone()
            } else {
                format!("{} {}", at.suite, at.name)
            };
            (name, "delve", arguments)
        }
        TestLang::Rust => {
            let (target, args) = crate::test_report::cargo::debug_arguments(&at.suite, &at.name)?;
            let package = path
                .ancestors()
                .skip(1)
                .find(|dir| dir.join("Cargo.toml").is_file())?;
            // 패키지 폴더에서 빌드한다(`rust-toolchain.toml`·`.cargo/config.toml`을 거기서부터 찾는다).
            build = Some(format!(
                "cd \"{}\" && cargo test {target} --no-run {}",
                package.display(),
                crate::debug_config::BUILD_MESSAGES
            ));
            let name = if at.name.is_empty() {
                at.suite.clone()
            } else {
                format!("{}::{}", at.suite, at.name)
            };
            // `cargo test`처럼 패키지 폴더에서 돌리고 그 폴더를 환경 변수로도 알린다.
            let arguments = json!({
                "program": crate::debug_config::BUILT_PROGRAM,
                "args": args,
                "cwd": package,
                "env": { "CARGO_MANIFEST_DIR": package },
                "sourceLanguages": ["rust"],
            });
            (name, "codelldb", arguments)
        }
        TestLang::Jvm => return None,
    };
    Some(DebugConfig {
        name: format!("테스트 디버그: {name}"),
        adapter: adapter.to_owned(),
        request: "launch".to_owned(),
        arguments,
        build,
    })
}

/// 결과 트리의 테스트(묶음 `suite`·이름 `name`, 테스트를 돌린 폴더 `dir`)를 `debug_config`로 띄울 때 넘길 것: 커서의
/// 테스트와 같은 꼴과 그 파일. Python은 묶음(`tests.test_a.TestX`)의 앞쪽과 맞는 `dir` 아래 `.py` 파일(가장 긴 것),
/// Go는 `go.mod`의 모듈 경로를 뺀 패키지 폴더의 `_test.go` 파일(`debug_config`는 그 폴더만 쓴다). Go 패키지 결과
/// (`PACKAGE_CASE`)는 패키지 전체다. Rust는 묶음의 패키지의 Cargo.toml(`debug_config`는 그 폴더만 쓴다). 못 찾으면 None. Java·Kotlin은 테스트 창이 띄우므로 None.
pub fn debug_target(
    lang: TestLang,
    suite: &str,
    name: &str,
    dir: &Path,
) -> Option<(TestAt, std::path::PathBuf)> {
    let file = match lang {
        TestLang::Python => {
            let parts: Vec<&str> = suite.split('.').collect();
            (1..=parts.len())
                .rev()
                .map(|k| dir.join(format!("{}.py", parts[..k].join("/"))))
                .find(|f| f.is_file())?
        }
        TestLang::Go => {
            let root = dir.ancestors().find(|d| d.join("go.mod").is_file())?;
            let text = std::fs::read_to_string(root.join("go.mod")).ok()?;
            let module = &GO_MODULE.captures(&text)?[1];
            let rest = suite.strip_prefix(module)?;
            if !(rest.is_empty() || rest.starts_with('/')) {
                return None;
            }
            let folder = root.join(rest.trim_start_matches('/'));
            std::fs::read_dir(folder)
                .ok()?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .find(|p| p.to_string_lossy().ends_with("_test.go"))?
        }
        TestLang::Rust => {
            crate::cargo::package_dir(dir, crate::test_report::cargo::package(suite))?
                .join("Cargo.toml")
        }
        TestLang::Jvm | TestLang::Cpp => return None,
    };
    let name = if name == crate::test_report::PACKAGE_CASE {
        ""
    } else {
        name
    };
    Some((
        TestAt {
            lang,
            suite: suite.to_owned(),
            name: name.to_owned(),
        },
        file,
    ))
}

/// 결과 트리의 CTest 테스트(`name`, `dir`에서 돌림)를 codelldb로 띄우는 구성. 빌드 폴더는 CMake 프리셋의 것,
/// `dir/build`, `dir` 자신 중 CTestTestfile.cmake가 있는 첫 곳이다. 빌드한 뒤 CTest가 그 테스트를 돌리는 명령(실행 파일·인자·작업 폴더·환경
/// 변수)을 묻는다(`--show-only=json-v1`, CMake 3.14 이상).
pub fn ctest_debug_config(name: &str, dir: &Path) -> Option<DebugConfig> {
    let preset = crate::cmake::preset(dir).map(|preset| dir.join(preset.binary_dir));
    let build = preset
        .into_iter()
        .chain([dir.join("build"), dir.to_path_buf()])
        .find(|build| build.join("CTestTestfile.cmake").is_file())?;
    let build = build.display();
    // 다중 구성 생성기(Visual Studio)는 구성을 골라야 한다. 한 구성 생성기에는 상관없다.
    let command = format!(
        "cmake --build \"{build}\" --config Debug && ctest --test-dir \"{build}\" -C Debug --show-only=json-v1 -R \"^{}$\"",
        regex::escape(name).replace('"', "\\\"")
    );
    Some(DebugConfig {
        name: format!("테스트 디버그: {name}"),
        adapter: "codelldb".to_owned(),
        request: "launch".to_owned(),
        arguments: json!({
            "program": format!("{}{name}}}", crate::debug_config::CTEST_PROGRAM),
            "args": [],
            "cwd": dir,
        }),
        build: Some(command),
    })
}

/// 디버거를 기다리는 테스트 JVM(`test_report::with_jvm_debug`)에 java-debug로 붙는 구성.
pub fn jvm_attach_config() -> DebugConfig {
    DebugConfig {
        name: format!("테스트 디버그: Java({} 포트에 붙기)", crate::run::JDWP_PORT),
        adapter: "java-debug".to_owned(),
        request: "attach".to_owned(),
        arguments: json!({ "hostName": "127.0.0.1", "port": crate::run::JDWP_PORT }),
        build: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(path: &str, text: &str, marker: &str, dir: &Path) -> Option<TestAt> {
        let line = text
            .lines()
            .position(|l| l.contains(marker))
            .expect("표시 줄");
        test_at(Path::new(path), text, line, dir)
    }

    const JAVA: &str = "package com.example.board;

import org.junit.jupiter.api.Test;

class CalcTest {
    @Test
    void adds() {
        assertEquals(3, 1 + 2); // A
        String s = \"} 닫힘 아님\";
    }

    @org.junit.jupiter.params.ParameterizedTest
    @ValueSource(ints = {1, 2})
    void param(int n) {
        check(n); // B
    }

    private void helper() {
        work(); // C
    }
    // D
}
";

    #[test]
    fn java_커서가_든_테스트_메서드() {
        let dir = Path::new(".");
        let suite = "com.example.board.CalcTest";
        let case = |name: &str| {
            Some(TestAt {
                lang: TestLang::Jvm,
                suite: suite.to_owned(),
                name: name.to_owned(),
            })
        };
        assert_eq!(at("CalcTest.java", JAVA, "// A", dir), case("adds"));
        assert_eq!(at("CalcTest.java", JAVA, "닫힘 아님", dir), case("adds"));
        assert_eq!(at("CalcTest.java", JAVA, "void adds", dir), case("adds"));
        assert_eq!(at("CalcTest.java", JAVA, "// B", dir), case("param"));
        // 테스트가 아닌 메서드, 메서드 밖, 클래스 위(import)는 클래스 전체.
        for marker in ["// C", "// D", "import", "class CalcTest"] {
            assert_eq!(at("CalcTest.java", JAVA, marker, dir), case(""), "{marker}");
        }
        // 테스트 어노테이션이 없는 파일은 아니다.
        assert_eq!(
            at(
                "Calc.java",
                "class Calc {\n    void add() {\n    }\n}\n",
                "add",
                dir
            ),
            None
        );
    }

    #[test]
    fn junit4_parameterized_메서드는_실행_모두로_고른다() {
        let at = |text: &str, path: &str, marker: &str| {
            let line = text.lines().position(|l| l.contains(marker)).unwrap();
            let at = test_at(Path::new(path), text, line, Path::new(".")).unwrap();
            (at.suite, at.name)
        };
        let java = "package demo;\n\nimport org.junit.runners.Parameterized;\n\n@RunWith(Parameterized.class)\npublic class CalcTest {\n    @Test\n    public void adds() {\n        // A\n    }\n}\n";
        assert_eq!(
            at(java, "CalcTest.java", "// A"),
            ("demo.CalcTest".into(), "adds[*]".into())
        );
        // 클래스 줄이면 클래스 전체(이름이 빈 것)다.
        assert_eq!(
            at(java, "CalcTest.java", "class CalcTest"),
            ("demo.CalcTest".into(), String::new())
        );
        // Enclosed의 안쪽 클래스는 그 클래스에 붙은 것만 본다.
        let enclosed = "package demo;\n\n@RunWith(Enclosed.class)\npublic class CalcTest {\n    @RunWith(Parameterized.class)\n    public static class Many {\n        @Test\n        public void adds() {\n            // A\n        }\n    }\n\n    public static class One {\n        @Test\n        public void adds() {\n            // B\n        }\n    }\n}\n";
        assert_eq!(
            at(enclosed, "CalcTest.java", "// A"),
            ("demo.CalcTest$Many".into(), "adds[*]".into())
        );
        assert_eq!(
            at(enclosed, "CalcTest.java", "// B"),
            ("demo.CalcTest$One".into(), "adds".into())
        );
        let kotlin = "package demo\n\n@RunWith(org.junit.runners.Parameterized::class)\nclass CalcTest(val a: Int) {\n    @Test\n    fun adds() {\n        // A\n    }\n}\n";
        assert_eq!(
            at(kotlin, "CalcTest.kt", "// A"),
            ("demo.CalcTest".into(), "adds[*]".into())
        );
    }

    #[test]
    fn junit5_nested_안쪽_클래스는_달러로_잇는다() {
        let text = "package demo;\n\nclass CalcTest {\n    @Test\n    void adds() {\n        // A\n    }\n\n    @Nested\n    class Inner {\n        @Test\n        void adds() {\n            // B\n        }\n\n        // C\n        @Nested\n        class Deeper {\n            @Test\n            void deep() { // D\n            }\n        }\n    }\n\n    // E\n}\n";
        let case = |suite: &str, name: &str| {
            Some(TestAt {
                lang: TestLang::Jvm,
                suite: suite.to_owned(),
                name: name.to_owned(),
            })
        };
        let dir = Path::new(".");
        assert_eq!(
            at("CalcTest.java", text, "// A", dir),
            case("demo.CalcTest", "adds")
        );
        assert_eq!(
            at("CalcTest.java", text, "// B", dir),
            case("demo.CalcTest$Inner", "adds")
        );
        assert_eq!(
            at("CalcTest.java", text, "// C", dir),
            case("demo.CalcTest$Inner", "")
        );
        assert_eq!(
            at("CalcTest.java", text, "// D", dir),
            case("demo.CalcTest$Inner$Deeper", "deep")
        );
        assert_eq!(
            at("CalcTest.java", text, "// E", dir),
            case("demo.CalcTest", "")
        );
        // 몸이 없는 Kotlin 선언은 뒤 클래스를 품지 않는다.
        let kotlin = "package demo\n\ndata class Point(val x: Int)\n\nclass PointTest {\n    @Test\n    fun moves() {\n        // A\n    }\n\n    @Nested\n    inner class Zero {\n        @Test\n        fun stays() {\n            // B\n        }\n    }\n}\n";
        assert_eq!(
            at("PointTest.kt", kotlin, "// A", dir),
            case("demo.PointTest", "moves")
        );
        assert_eq!(
            at("PointTest.kt", kotlin, "// B", dir),
            case("demo.PointTest$Zero", "stays")
        );
    }

    #[test]
    fn kotlin_백틱_이름의_테스트() {
        let text = "package demo\n\nclass CalcTest {\n    @Test\n    fun `adds two numbers, again`() {\n        // A\n    }\n\n    @Test fun `braces { stay }`() { // B\n    }\n}\n";
        let case = |name: &str| {
            Some(TestAt {
                lang: TestLang::Jvm,
                suite: "demo.CalcTest".to_owned(),
                name: name.to_owned(),
            })
        };
        let dir = Path::new(".");
        assert_eq!(
            at("CalcTest.kt", text, "// A", dir),
            case("adds two numbers, again")
        );
        assert_eq!(
            at("CalcTest.kt", text, "// B", dir),
            case("braces { stay }")
        );
    }

    #[test]
    fn 표시_이름이_붙은_테스트와_클래스() {
        let text = "package demo;\n\n@DisplayName(\"계산기\")\nclass CalcTest {\n    @Test\n    @DisplayName(\"두 \\\"수\\\"를 더한다\")\n    void adds() {}\n\n    @Test @DisplayName(\"한 줄\") void inline() {}\n\n    @Nested\n    @DisplayName(\"안쪽\")\n    class Inner {\n        @Test\n        @DisplayName(\"안에서\")\n        void inside() {}\n    }\n}\n";
        let found: Vec<(String, String, String)> = jvm_display_names(text)
            .into_iter()
            .map(|(d, at)| (d, at.suite, at.name))
            .collect();
        let row = |d: &str, s: &str, n: &str| (d.to_owned(), s.to_owned(), n.to_owned());
        assert_eq!(
            found,
            [
                row("계산기", "demo.CalcTest", ""),
                row("두 \"수\"를 더한다", "demo.CalcTest", "adds"),
                row("한 줄", "demo.CalcTest", "inline"),
                row("안쪽", "demo.CalcTest$Inner", ""),
                row("안에서", "demo.CalcTest$Inner", "inside"),
            ]
        );
    }

    #[test]
    fn 한글_이름의_테스트와_클래스() {
        let text = "package demo;\n\nclass 계산_Test {\n    @Test\n    void 두_수를_더한다() {\n        // A\n    }\n\n    @Nested\n    class 안쪽_묶음 {\n        @ParameterizedTest\n        @ValueSource(ints = {1})\n        void 여러_값(int n) {\n            // B\n        }\n    }\n}\n";
        let case = |suite: &str, name: &str| TestAt {
            lang: TestLang::Jvm,
            suite: suite.to_owned(),
            name: name.to_owned(),
        };
        let dir = Path::new(".");
        assert_eq!(
            at("계산_Test.java", text, "// A", dir),
            Some(case("demo.계산_Test", "두_수를_더한다"))
        );
        assert_eq!(
            at("계산_Test.java", text, "// B", dir),
            Some(case("demo.계산_Test$안쪽_묶음", "여러_값"))
        );
        assert_eq!(
            jvm_tests(text),
            [
                case("demo.계산_Test", "두_수를_더한다"),
                case("demo.계산_Test$안쪽_묶음", "여러_값"),
            ]
        );
    }

    #[test]
    fn kotlin_테스트_함수() {
        let text = "package demo\n\nclass BoardTest {\n    @Test\n    fun lists() {\n        check() // A\n    }\n}\n";
        assert_eq!(
            at("BoardTest.kt", text, "// A", Path::new(".")),
            Some(TestAt {
                lang: TestLang::Jvm,
                suite: "demo.BoardTest".to_owned(),
                name: "lists".to_owned(),
            })
        );
    }

    #[test]
    fn python_함수와_클래스_안의_테스트() {
        let text = "import pytest\n\n\ndef test_add():\n    x = 1  # A\n\n    assert x  # B\n\n\nclass TestCalc:\n    def test_sub(self):\n        assert 1  # C\n\n    def helper(self):\n        pass  # D\n\n\ndef setup():\n    pass  # E\n";
        let dir = Path::new("/p");
        let file = "/p/tests/test_calc.py";
        let case = |suite: &str, name: &str| {
            Some(TestAt {
                lang: TestLang::Python,
                suite: suite.to_owned(),
                name: name.to_owned(),
            })
        };
        assert_eq!(
            at(file, text, "# A", dir),
            case("tests.test_calc", "test_add")
        );
        assert_eq!(
            at(file, text, "# B", dir),
            case("tests.test_calc", "test_add")
        );
        assert_eq!(
            at(file, text, "# C", dir),
            case("tests.test_calc.TestCalc", "test_sub")
        );
        // 클래스 안 도우미는 그 클래스 전체, 파일의 다른 곳은 파일 전체.
        assert_eq!(
            at(file, text, "# D", dir),
            case("tests.test_calc.TestCalc", "")
        );
        assert_eq!(at(file, text, "# E", dir), case("tests.test_calc", ""));
        assert_eq!(at(file, text, "import", dir), case("tests.test_calc", ""));
        assert_eq!(at(file, "def helper():\n    pass\n", "pass", dir), None);
    }

    #[test]
    fn 커서의_테스트를_디버거로_띄우는_구성() {
        let dir = Path::new("/p");
        let python = |suite: &str, name: &str| TestAt {
            lang: TestLang::Python,
            suite: suite.to_owned(),
            name: name.to_owned(),
        };
        let file = Path::new("/p/tests/test_calc.py");
        let config =
            debug_config(&python("tests.test_calc.TestCalc", "test_sub"), file, dir).unwrap();
        assert_eq!(config.adapter, "debugpy");
        assert_eq!(config.arguments["module"], "pytest");
        assert_eq!(
            config.arguments["args"],
            json!(["tests/test_calc.py::TestCalc::test_sub"])
        );
        // 묶음 전체는 파일까지.
        let whole = debug_config(&python("tests.test_calc", ""), file, dir).unwrap();
        assert_eq!(whole.arguments["args"], json!(["tests/test_calc.py"]));
        // 테스트 구성의 작업 폴더(`backend/`) 기준: 묶음·노드 ID·작업 폴더가 모두 그 폴더의 것이다.
        let backend = Path::new("/p/backend");
        let file = Path::new("/p/backend/tests/test_api.py");
        let at = test_at(file, "def test_add():\n    pass\n", 1, backend).unwrap();
        assert_eq!(at.suite, "tests.test_api");
        let config = debug_config(&at, file, backend).unwrap();
        assert_eq!(
            config.arguments["args"],
            json!(["tests/test_api.py::test_add"])
        );
        assert_eq!(config.arguments["cwd"], json!(backend));
        let go = TestAt {
            lang: TestLang::Go,
            suite: "example.com/board/calc".to_owned(),
            name: "TestAdd".to_owned(),
        };
        let config = debug_config(&go, Path::new("/p/calc/calc_test.go"), dir).unwrap();
        assert_eq!(config.adapter, "delve");
        assert_eq!(config.arguments["mode"], "test");
        assert_eq!(config.arguments["args"], json!(["-test.run", "^TestAdd$"]));
        let package = TestAt {
            name: String::new(),
            ..go.clone()
        };
        let config = debug_config(&package, Path::new("/p/calc/calc_test.go"), dir).unwrap();
        assert!(config.arguments.get("args").is_none());
        let jvm = TestAt {
            lang: TestLang::Jvm,
            ..go
        };
        assert_eq!(debug_config(&jvm, Path::new("/p/A.java"), dir), None);
        let attach = jvm_attach_config();
        assert!(attach.attach());
        assert_eq!(attach.arguments["port"], crate::run::JDWP_PORT);
    }

    #[test]
    fn 결과의_테스트를_디버거로_띄울_파일() {
        let dir = std::env::temp_dir().join(format!("ferrite-debug-target-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("tests")).unwrap();
        std::fs::create_dir_all(dir.join("calc")).unwrap();
        std::fs::write(dir.join("tests/test_calc.py"), "").unwrap();
        std::fs::write(
            dir.join("go.mod"),
            "module example.com/board
",
        )
        .unwrap();
        std::fs::write(dir.join("calc/calc_test.go"), "").unwrap();
        std::fs::write(dir.join("calc/calc.go"), "").unwrap();
        // Python: 클래스까지 든 묶음에서 파일을 찾고, 노드 ID가 커서의 것과 같다.
        let (at, file) = debug_target(
            TestLang::Python,
            "tests.test_calc.TestCalc",
            "test_sub",
            &dir,
        )
        .unwrap();
        assert_eq!(file, dir.join("tests/test_calc.py"));
        let config = debug_config(&at, &file, &dir).unwrap();
        assert_eq!(
            config.arguments["args"],
            json!(["tests/test_calc.py::TestCalc::test_sub"])
        );
        assert_eq!(
            debug_target(TestLang::Python, "tests.test_none", "t", &dir),
            None
        );
        // Go: 모듈 경로를 뺀 폴더. 패키지 결과는 패키지 전체.
        let (at, file) =
            debug_target(TestLang::Go, "example.com/board/calc", "TestAdd", &dir).unwrap();
        assert_eq!(file, dir.join("calc/calc_test.go"));
        assert_eq!(
            debug_config(&at, &file, &dir).unwrap().arguments["args"],
            json!(["-test.run", "^TestAdd$"])
        );
        let (at, _) = debug_target(
            TestLang::Go,
            "example.com/board/calc",
            crate::test_report::PACKAGE_CASE,
            &dir,
        )
        .unwrap();
        assert_eq!(at.name, "");
        assert_eq!(
            debug_target(TestLang::Go, "example.com/boardx", "TestA", &dir),
            None
        );
        // Rust: 묶음의 패키지 폴더에서 그 테스트 실행 파일을 빌드해 그 테스트만 띄운다.
        let package = dir.join("crates").join("one");
        std::fs::create_dir_all(package.join("src")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n",
        )
        .unwrap();
        std::fs::write(package.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        let rust = |suite: &str, name: &str| {
            let (at, file) = debug_target(TestLang::Rust, suite, name, &dir)?;
            debug_config(&at, &file, &dir)
        };
        let config = rust("demo::calc::tests", "더한다").unwrap();
        assert_eq!(
            config.build.unwrap(),
            format!(
                "cd \"{}\" && cargo test --lib --no-run --message-format=json-render-diagnostics",
                package.display()
            )
        );
        assert_eq!(config.adapter, "codelldb");
        assert_eq!(config.arguments["cwd"], json!(package));
        assert_eq!(
            config.arguments["args"],
            json!([
                "--nocapture",
                "--test-threads=1",
                "--exact",
                "--include-ignored",
                "calc::tests::더한다"
            ])
        );
        // 묶음 전체(모듈, 통합 테스트 파일, 도중에 끝난 실행 파일).
        let config = rust("demo(bin tool)::args", "").unwrap();
        assert!(
            config
                .build
                .unwrap()
                .contains("cargo test --bin tool --no-run")
        );
        assert_eq!(
            config.arguments["args"],
            json!(["--nocapture", "--test-threads=1", "args"])
        );
        let config = rust("demo(test it)", crate::test_report::PACKAGE_CASE).unwrap();
        assert_eq!(
            config.arguments["args"],
            json!(["--nocapture", "--test-threads=1"])
        );
        assert_eq!(rust("demo(doc)", "src/lib.rs - add (line 1)"), None);
        assert_eq!(rust("none::tests", "x"), None, "없는 패키지");
        assert_eq!(debug_target(TestLang::Jvm, "a.B", "c", &dir), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn c와_cpp는_googletest와_catch2의_테스트를_ctest_이름으로() {
        let text = "#include <gtest/gtest.h>\n\nint add(int a, int b) { return a + b; } // 밖\n\nTEST(Calc, Adds) {\n    EXPECT_EQ(add(1, 2), 3); // A\n}\n\nTEST_F(BoardTest, Saves)\n{\n    // B\n}\n\nTEST_P(Param, Runs) {\n    // P\n}\n\nTEST_CASE(\"reads \\\"data\\\" file\", \"[io]\") {\n    // C\n}\n";
        let at = |marker: &str| {
            let line = text.lines().position(|l| l.contains(marker)).unwrap();
            test_at(Path::new("calc_test.cpp"), text, line, Path::new("."))
                .map(|at| (at.lang, at.suite, at.name))
        };
        let cpp = |name: &str| Some((TestLang::Cpp, String::new(), name.to_owned()));
        assert_eq!(at("// A"), cpp("Calc.Adds"));
        assert_eq!(at("// B"), cpp("BoardTest.Saves"));
        assert_eq!(at("// C"), cpp("reads \\\"data\\\" file"));
        assert_eq!(at("// 밖"), None);
        assert_eq!(
            at("// P"),
            None,
            "TEST_P는 고르지 못한다(위의 TEST_F 본문 밖)"
        );
        assert_eq!(TestLang::of(Path::new("a.c")), Some(TestLang::Cpp));
    }

    #[test]
    fn go_테스트_함수와_패키지_경로() {
        let root = std::env::temp_dir().join(format!("ferrite-test-at-go-{}", std::process::id()));
        std::fs::create_dir_all(root.join("calc")).unwrap();
        std::fs::write(root.join("go.mod"), "module example.com/board\n\ngo 1.21\n").unwrap();
        let file = root.join("calc/calc_test.go");
        let text = "package calc\n\nimport \"testing\"\n\nfunc TestAdd(t *testing.T) {\n\tif Add(1, 2) != 3 { // A\n\t\tt.Fatal(\"add\")\n\t}\n}\n\nfunc helper() {\n\t// B\n}\n";
        let line = |marker: &str| text.lines().position(|l| l.contains(marker)).unwrap();
        assert_eq!(
            test_at(&file, text, line("// A"), &root),
            Some(TestAt {
                lang: TestLang::Go,
                suite: "example.com/board/calc".to_owned(),
                name: "TestAdd".to_owned(),
            })
        );
        assert_eq!(
            test_at(&file, text, line("// B"), &root),
            Some(TestAt {
                lang: TestLang::Go,
                suite: "example.com/board/calc".to_owned(),
                name: String::new(),
            })
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rust_테스트_함수와_모듈() {
        let dir = std::env::temp_dir().join(format!("ferrite-test-at-rust-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::write(dir.join("src/lib.rs"), "").unwrap();
        let file = dir.join("src/calc.rs");
        let source = r##"pub fn add<'a>(a: &'a str) -> String { // A
    format!("{{{a}")
}

#[cfg(test)]
mod tests {
    use super::*; // B

    /// 설명 C
    #[test]
    #[should_panic]
    fn 더한다() {
        let text = "여러 줄
            } 닫힘 아님"; // D
    }

    mod deep {
        #[tokio::test(flavor = "multi_thread")]
        async fn waits() {} // E
        fn helper() {} // F
    }

    #[rstest]
    #[case(1)]
    fn cases(#[case] n: i32) {} // G
}

#[test]
fn top() {} // H
"##;
        let at = |marker: &str| {
            let line = source.lines().position(|l| l.contains(marker)).unwrap();
            let found = test_at(&file, source, line, &dir).unwrap();
            assert_eq!(found.lang, TestLang::Rust);
            (found.suite, found.name)
        };
        let expected = |suite: &str, name: &str| (suite.to_owned(), name.to_owned());
        assert_eq!(at("// A"), expected("demo::calc", ""), "파일의 모듈 전체");
        assert_eq!(at("// B"), expected("demo::calc::tests", ""), "모듈 전체");
        assert_eq!(at("설명 C"), expected("demo::calc::tests", "더한다"));
        assert_eq!(at("// D"), expected("demo::calc::tests", "더한다"));
        assert_eq!(at("// E"), expected("demo::calc::tests::deep", "waits"));
        assert_eq!(at("// F"), expected("demo::calc::tests::deep", ""));
        assert_eq!(at("// G"), expected("demo::calc::tests::cases", ""));
        assert_eq!(at("// H"), expected("demo::calc", "top"));
        assert_eq!(test_at(&file, "fn main() {}\n", 0, &dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
