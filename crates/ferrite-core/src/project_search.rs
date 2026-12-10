//! 프로젝트 전체 검색: 파일 이름 퍼지 검색(파일로 이동)과 전체 텍스트 검색(파일에서 찾기).
//! 둘 다 `.gitignore`·`.ignore`를 따르는 같은 파일 목록을 쓴다(git 저장소가 아니어도 따른다).

use std::cmp::Reverse;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};

use ignore::overrides::OverrideBuilder;
use ignore::{WalkBuilder, WalkState};
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use regex::{Regex, RegexBuilder};

use crate::text_file;

/// `.gitignore`가 없어도 늘 빼는 폴더(버전 관리, 빌드 결과물, 내려받은 패키지). Python 가상 환경은 이름과
/// 상관없이 뺀다(`files::is_venv`).
const SKIPPED_DIRS: [&str; 5] = [".git", ".svn", ".hg", "node_modules", "target"];
/// 전체 텍스트 검색에서 이보다 큰 파일은 읽지 않는다(로그·덤프).
const MAX_SEARCH_FILE: u64 = 20 * 1024 * 1024;
/// 결과 줄을 보여 줄 때 자르는 길이(글자).
const MAX_LINE_CHARS: usize = 240;
/// 첫 일치 앞에 남길 글자 수(긴 줄을 자를 때).
const CONTEXT_CHARS: usize = 40;
/// 전체 텍스트 검색의 일치 수 상한. 넘으면 멈추고 잘렸다고 알린다.
pub const MAX_TEXT_MATCHES: usize = 20_000;

/// `build_outputs`가 읽는 설정 파일. 이것이 바뀌면 빌드 결과물 폴더를 다시 구한다.
pub const OUTPUT_CONFIGS: [&str; 11] = [
    ".classpath",
    "tsconfig.json",
    "pom.xml",
    "Cargo.toml",
    // `.cargo/config.toml`의 `[build] target-dir`.
    "config.toml",
    "build.gradle",
    "build.gradle.kts",
    "CMakeLists.txt",
    "CMakePresets.json",
    "CMakeUserPresets.json",
    // 이름을 바꾼 빌드 폴더를 처음 구성할 때 생긴다.
    "CMakeCache.txt",
];

/// 루트와 그 아래 두 단계의 프로젝트가 빌드 결과물을 두는 폴더: Eclipse `.classpath`의 출력 폴더(`bin`,
/// `WebContent/WEB-INF/classes` 등. 소스 폴더마다 따로 줄 수도 있다), Maven·Cargo의 `target`, Gradle의 `build`(Maven `<build><directory>`·Gradle `buildDir`·Cargo `target-dir`로 바꿨으면 그 폴더), TypeScript tsconfig.json의 `outDir`, CMake의 `build`와 프리셋의
/// 빌드 폴더(`out/build/x64-debug` 등. CMake가 만든 `CMakeFiles`의 `.c`·`.cpp` 사본이 섞인다). `.gitignore`가 없는
/// egov 프로젝트(SVN 등)에서 `.class`와 매퍼 XML의 사본이 파일로 이동·파일에서 찾기에 섞였다. 이름만 보고 빼지
/// 않는다(Go·Python 프로젝트의 `bin`에는 스크립트가 있다).
pub fn build_outputs(root: &Path) -> Vec<PathBuf> {
    let children = |dir: &Path| -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| !n.starts_with('.') && !SKIPPED_DIRS.contains(&n))
            })
            .collect()
    };
    let mut projects = vec![root.to_path_buf()];
    for child in children(root) {
        projects.extend(children(&child));
        projects.push(child);
    }
    // 설정이 묶은 Gradle 하위 프로젝트: 두 단계보다 깊어도(`include(":services:board:api")`) 보고, 빌드 파일이
    // 없어도(루트의 `subprojects {}`가 정한다) 낸다. 루트의 `subprojects {}`·`allprojects {}`가 바꾼 출력 폴더를 함께 둔다.
    let gradle_projects: Vec<(PathBuf, Option<String>)> = projects
        .iter()
        .flat_map(|dir| {
            let shared = gradle_script(dir).and_then(|script| gradle_shared_output(&script));
            gradle_subprojects(dir)
                .into_iter()
                .map(move |project| (project, shared.clone()))
        })
        .collect();
    for (dir, _) in &gradle_projects {
        if !projects.contains(dir) {
            projects.push(dir.clone());
        }
    }
    // pom.xml이 묶은 Maven 모듈: 모듈의 모듈까지 따라간다(`services/pom.xml` → `board` → `api`).
    let mut next = 0;
    while next < projects.len() {
        for module in maven_modules(&projects[next]) {
            if !projects.contains(&module) {
                projects.push(module);
            }
        }
        next += 1;
    }
    let mut outputs = Vec::new();
    for dir in projects {
        if let Ok(text) = std::fs::read_to_string(dir.join(".classpath")) {
            outputs.extend(classpath_outputs(&text).into_iter().map(|o| dir.join(o)));
        }
        if let Some(output) = maven_project_output(&dir) {
            outputs.push(dir.join(output));
        } else if dir.join("Cargo.toml").is_file() {
            outputs.push(cargo_target(&dir));
        }
        // 하위 프로젝트 제 스크립트의 값이 루트가 물려준 값보다 앞선다(루트를 먼저 평가한다).
        let script = gradle_script(&dir);
        let included = gradle_projects.iter().find(|(project, _)| *project == dir);
        if script.is_some() || included.is_some() {
            let output = script
                .as_deref()
                .and_then(gradle_own_output)
                .or_else(|| included.and_then(|(_, shared)| shared.clone()))
                .unwrap_or_else(|| "build".to_owned());
            outputs.push(dir.join(output));
        }
        if let Some(out) = ts_output(&dir.join("tsconfig.json")) {
            outputs.push(out);
        }
        if dir.join("CMakeLists.txt").is_file() {
            outputs.extend(crate::cmake::binary_dirs(&dir));
        }
    }
    outputs
}

/// Cargo의 빌드 폴더: 프로젝트 폴더와 그 위 폴더들의 `.cargo/config.toml` 중 가장 가까운 `[build] target-dir`(그
/// `.cargo`를 둔 폴더 기준. 워크스페이스 멤버도 루트의 설정을 따른다), 없으면 `target`. `CARGO_TARGET_DIR`(편집기를
/// 띄운 환경)과 확장자 없는 옛 `.cargo/config`는 보지 않는다.
fn cargo_target(dir: &Path) -> PathBuf {
    dir.ancestors()
        .find_map(|base| {
            let text = std::fs::read_to_string(base.join(".cargo").join("config.toml")).ok()?;
            let config: toml::Table = text.parse().ok()?;
            let target = config.get("build")?.get("target-dir")?.as_str()?;
            Some(crate::cmake::join(base, target))
        })
        .unwrap_or_else(|| dir.join("target"))
}

/// Maven 프로젝트 폴더의 출력 폴더(프로젝트 기준). 제 pom.xml의 `<build><directory>`, 없으면 부모 POM(`<parent>`의
/// `<relativePath>`, 기본 `../pom.xml`)에서 물려받은 값(값은 물려받는 쪽 기준으로 푼다), 없으면 `target`. pom.xml이
/// 없으면 `None`. 저장소에서 받는 부모(`<relativePath/>`, 그 자리의 pom이 다른 `artifactId`)는 보지 않는다.
pub(crate) fn maven_project_output(dir: &Path) -> Option<String> {
    let mut pom = std::fs::read_to_string(dir.join("pom.xml")).ok()?;
    let mut here = dir.to_path_buf();
    // 부모의 고리를 막는다.
    for _ in 0..8 {
        if let Some(output) = maven_directory(&pom) {
            return Some(output);
        }
        let Some((parent_dir, parent)) = maven_parent(&here, &pom) else {
            break;
        };
        here = parent_dir;
        pom = parent;
    }
    Some("target".to_owned())
}

/// pom의 `<build>` 바로 아래 `<directory>`(`<resources>` 안의 것은 소스 폴더다). 적지 않았으면 `None`.
/// `${project.basedir}` 외의 속성을 쓰면 값을 모르니 `target`으로 둔다.
fn maven_directory(pom: &str) -> Option<String> {
    let doc = roxmltree::Document::parse(pom).ok()?;
    let build = doc
        .root_element()
        .children()
        .find(|n| n.has_tag_name("build"))?;
    let dir = build
        .children()
        .find(|n| n.has_tag_name("directory"))?
        .text()
        .unwrap_or("")
        .trim();
    let dir = ["${project.basedir}", "${basedir}"]
        .iter()
        .find_map(|base| dir.strip_prefix(base))
        .unwrap_or(dir)
        .trim_start_matches(['/', '\\']);
    Some(if dir.is_empty() || dir.contains("${") {
        "target".to_owned()
    } else {
        dir.to_owned()
    })
}

/// pom의 부모 POM: (그 폴더, 글). `<relativePath>`가 폴더면 그 안의 pom.xml이고, 그 pom의 `artifactId`가
/// `<parent>`의 것과 다르면 Maven처럼 그 파일을 부모로 보지 않는다.
fn maven_parent(dir: &Path, pom: &str) -> Option<(PathBuf, String)> {
    let doc = roxmltree::Document::parse(pom).ok()?;
    let parent = doc
        .root_element()
        .children()
        .find(|n| n.has_tag_name("parent"))?;
    fn child(node: roxmltree::Node, tag: &str) -> Option<String> {
        node.children()
            .find(|n| n.has_tag_name(tag))
            .map(|n| n.text().unwrap_or("").trim().to_owned())
    }
    let relative = child(parent, "relativePath").unwrap_or_else(|| "../pom.xml".to_owned());
    if relative.is_empty() {
        return None;
    }
    let mut path = crate::cmake::join(dir, &relative);
    if path.is_dir() {
        path.push("pom.xml");
    }
    let text = std::fs::read_to_string(&path).ok()?;
    let found = roxmltree::Document::parse(&text)
        .ok()
        .and_then(|doc| child(doc.root_element(), "artifactId"));
    if let (Some(want), Some(found)) = (child(parent, "artifactId"), found)
        && want != found
    {
        return None;
    }
    Some((path.parent()?.to_path_buf(), text))
}

/// Gradle 스크립트가 출력 폴더를 바꾸는 줄: `buildDir = 'out'`, `layout.buildDirectory = file("out")`,
/// `layout.buildDirectory.set(layout.projectDirectory.dir("out"))`. 따옴표 안에 `$`가 있으면(변수) 맞지 않는다.
static GRADLE_BUILD_DIR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?m)^\s*(?:project\.)?(?:buildDir|layout\.buildDirectory)\s*(?:=|\.set\s*\()[^\n"']*["']([^"'$\n]+)["']"#).unwrap()
});

/// Gradle 프로젝트 폴더의 출력 폴더(프로젝트 기준). 제 스크립트의 값(위 꼴의 한 줄), 없으면 그 프로젝트를
/// `include`한 빌드 루트(위로 가까운 settings가 있는 폴더)의 `subprojects {}`·`allprojects {}`가 물려준 값, 없으면
/// `build`. 빌드 파일도 물려받은 값도 없으면 `None`. 루트 프로젝트 기준의 값(`rootProject`·`rootDir`)은 모르니 `build`로 둔다.
pub(crate) fn gradle_project_output(project: &Path) -> Option<String> {
    let shared = || {
        project
            .ancestors()
            .skip(1)
            .find(|dir| {
                ["settings.gradle", "settings.gradle.kts"]
                    .iter()
                    .any(|f| dir.join(f).is_file())
            })
            .filter(|root| gradle_subprojects(root).iter().any(|p| p == project))
            .and_then(gradle_script)
            .and_then(|script| gradle_shared_output(&script))
    };
    match gradle_script(project) {
        Some(script) => Some(
            gradle_own_output(&script)
                .or_else(shared)
                .unwrap_or_else(|| "build".to_owned()),
        ),
        None => shared(),
    }
}

/// 스크립트가 제 프로젝트에 정한 출력 폴더: 블록 밖의 줄, 없으면 `allprojects {}` 안의 줄.
/// `subprojects {}` 안의 줄은 하위 프로젝트의 것이라 보지 않는다.
fn gradle_own_output(script: &str) -> Option<String> {
    let blocks = gradle_shared_blocks(script);
    let mut outside = String::new();
    let mut at = 0;
    for (_, body) in &blocks {
        if body.start >= at {
            outside.push_str(&script[at..body.start]);
            at = body.end;
        }
    }
    outside.push_str(&script[at..]);
    gradle_build_dir(&outside).or_else(|| {
        blocks
            .iter()
            .rev()
            .filter(|(sub, _)| !sub)
            .find_map(|(_, body)| gradle_build_dir(&script[body.clone()]))
    })
}

/// 루트 스크립트가 하위 프로젝트에 물려주는 출력 폴더: `subprojects {}`·`allprojects {}` 안의 줄(뒤의 것이 이긴다).
fn gradle_shared_output(script: &str) -> Option<String> {
    gradle_shared_blocks(script)
        .into_iter()
        .rev()
        .find_map(|(_, body)| gradle_build_dir(&script[body]))
}

fn gradle_build_dir(script: &str) -> Option<String> {
    GRADLE_BUILD_DIR
        .captures_iter(script)
        .filter(|c| {
            let line = c.get(0).map_or("", |m| m.as_str());
            !line.contains("rootProject") && !line.contains("rootDir")
        })
        .last()
        .map(|c| c[1].to_owned())
}

/// 줄 첫머리의 `subprojects {`·`allprojects {`, 또는 `configure(subprojects) {`·`configure(allprojects) {`(블록 안의
/// 대상은 그 프로젝트들이다). `configure(subprojects.filter { … })`처럼 일부만 고른 것은 맞지 않는다.
static GRADLE_SHARED_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?m)^\s*(?:configure\s*\(\s*(subprojects|allprojects)\s*\)|(subprojects|allprojects))\s*\{",
    )
    .unwrap()
});

/// 스크립트의 `subprojects`·`allprojects` 블록: (subprojects인지, 중괄호 안의 범위).
// ponytail: 중괄호를 세기만 한다. 문자열·주석 안의 짝 없는 `{`·`}`는 블록 끝을 어긋나게 한다.
fn gradle_shared_blocks(script: &str) -> Vec<(bool, std::ops::Range<usize>)> {
    GRADLE_SHARED_BLOCK
        .captures_iter(script)
        .filter_map(|c| {
            let start = c.get(0)?.end();
            let mut depth = 1;
            let end = script[start..].char_indices().find_map(|(i, ch)| {
                match ch {
                    '{' => depth += 1,
                    '}' => depth -= 1,
                    _ => {}
                }
                (depth == 0).then_some(start + i)
            })?;
            let target = c.get(1).or_else(|| c.get(2))?.as_str();
            Some((target == "subprojects", start..end))
        })
        .collect()
}

fn gradle_script(dir: &Path) -> Option<String> {
    ["build.gradle", "build.gradle.kts"]
        .iter()
        .find_map(|f| std::fs::read_to_string(dir.join(f)).ok())
}

/// Gradle 설정(`settings.gradle(.kts)`)이 `include`한 하위 프로젝트 폴더: `include(":a:b")`·`include 'a', 'b:c'`
/// (괄호 안은 여러 줄이어도 된다)의 경로를 폴더로 바꾸고(`:a:b` → `a/b`), `project(":x").projectDir = file("…")`로
/// 옮긴 폴더는 그 폴더로 한다. 설정은 글로만 읽는다(반복문·변수로 정한 것은 모른다).
fn gradle_subprojects(dir: &Path) -> Vec<PathBuf> {
    let Some(settings) = ["settings.gradle", "settings.gradle.kts"]
        .iter()
        .find_map(|f| std::fs::read(dir.join(f)).ok())
    else {
        return Vec::new();
    };
    let settings = String::from_utf8_lossy(&settings);
    let settings = crate::test_report::GRADLE_COMMENT.replace_all(&settings, "");
    let moved: Vec<(String, String)> = crate::test_report::GRADLE_PROJECT_DIR
        .captures_iter(&settings)
        .map(|c| (c[1].trim_start_matches(':').to_owned(), c[2].to_owned()))
        .collect();
    GRADLE_INCLUDE
        .captures_iter(&settings)
        .flat_map(|c| {
            let args = c.get(1).or_else(|| c.get(2)).map_or("", |m| m.as_str());
            GRADLE_QUOTED
                .captures_iter(args)
                .map(|q| q[1].trim_start_matches(':').to_owned())
                .collect::<Vec<_>>()
        })
        .filter(|path| !path.is_empty())
        .map(|path| match moved.iter().find(|(name, _)| *name == path) {
            Some((_, folder)) => dir.join(folder),
            None => dir.join(path.replace(':', "/")),
        })
        .collect()
}

/// pom.xml의 `<modules>`(프로필 밖)가 묶은 모듈 폴더. pom.xml이 아닌 이름의 pom(`<module>web/pom-dev.xml</module>`)은
/// 모른다.
fn maven_modules(dir: &Path) -> Vec<PathBuf> {
    let Ok(pom) = std::fs::read_to_string(dir.join("pom.xml")) else {
        return Vec::new();
    };
    let Ok(doc) = roxmltree::Document::parse(&pom) else {
        return Vec::new();
    };
    doc.root_element()
        .children()
        .filter(|n| n.has_tag_name("modules"))
        .flat_map(|modules| modules.children().filter(|n| n.has_tag_name("module")))
        .filter_map(|module| module.text().map(str::trim))
        .filter(|module| !module.is_empty() && !module.contains("${"))
        .map(|module| dir.join(module))
        .collect()
}

/// `include(…)`(괄호 안, 여러 줄) 또는 `include '…', '…'`(줄 끝까지).
static GRADLE_INCLUDE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*include\b\s*(?:\(([^)]*)\)|([^\n(]*))").unwrap());
/// 따옴표 안의 글(변수 `$`는 뺀다).
static GRADLE_QUOTED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"["']([^"'$\n]+)["']"#).unwrap());

/// TypeScript가 컴파일해 내는 폴더: tsconfig.json(주석·끝 쉼표 허용)의 `compilerOptions.outDir`. 없으면 `extends`로
/// 물려받은 값(배열이면 뒤의 것이 이긴다)이다. tsc처럼 그 값을 적은 설정 파일 기준으로 풀고, `${configDir}`는 처음
/// 설정 파일의 폴더다. 프로젝트 폴더 자체(`.`)면 None. 패키지 이름의 `extends`(`@tsconfig/node20`)는 보지 않는다.
fn ts_output(config: &Path) -> Option<PathBuf> {
    ts_output_from(config, config.parent()?, 0)
}

fn ts_output_from(config: &Path, config_dir: &Path, depth: usize) -> Option<PathBuf> {
    let text = std::fs::read_to_string(config).ok()?;
    let value: serde_json::Value = serde_json::from_str(&crate::jsonc::strip(&text)).ok()?;
    let here = config.parent()?;
    if let Some(out) = value
        .get("compilerOptions")
        .and_then(|options| options.get("outDir"))
        .and_then(|out| out.as_str())
    {
        let (base, out) = match out.trim().strip_prefix("${configDir}") {
            Some(rest) => (config_dir, rest),
            None => (here, out.trim()),
        };
        let out = out
            .trim_start_matches('/')
            .trim_start_matches("./")
            .trim_end_matches('/');
        return (!out.is_empty() && out != "." && !out.contains('$')).then(|| base.join(out));
    }
    // ponytail: 깊이 8에서 멈춘다(서로 물려받는 고리).
    if depth >= 8 {
        return None;
    }
    let parents: Vec<&str> = match value.get("extends") {
        Some(serde_json::Value::String(parent)) => vec![parent],
        Some(serde_json::Value::Array(parents)) => {
            parents.iter().filter_map(|p| p.as_str()).collect()
        }
        _ => Vec::new(),
    };
    parents
        .iter()
        .rev()
        .filter(|parent| parent.starts_with('.') || Path::new(parent).is_absolute())
        .find_map(|parent| {
            // `"./tsconfig.base"`처럼 `.json`을 빼고 적어도 된다.
            let path = here.join(parent);
            let path = match path.is_file() {
                true => path,
                false => PathBuf::from(format!("{}.json", path.display())),
            };
            ts_output_from(&path, config_dir, depth + 1)
        })
}

/// `.classpath`의 출력 폴더들(프로젝트 기준 경로): `kind="output"`의 `path`와 소스 폴더의 `output`.
fn classpath_outputs(text: &str) -> Vec<String> {
    let Ok(doc) = roxmltree::Document::parse(text) else {
        return Vec::new();
    };
    doc.descendants()
        .filter(|node| node.has_tag_name("classpathentry"))
        .filter_map(|entry| match entry.attribute("kind") {
            Some("output") => entry.attribute("path"),
            _ => entry.attribute("output"),
        })
        .filter(|path| !path.is_empty() && !path.starts_with('/'))
        .map(str::to_owned)
        .collect()
}

fn walker(root: &Path, globs: &[String]) -> Result<WalkBuilder, String> {
    let mut builder = WalkBuilder::new(root);
    let outputs = build_outputs(root);
    builder
        .hidden(false)
        .require_git(false)
        .filter_entry(move |entry| {
            let dir = entry.file_type().is_some_and(|t| t.is_dir());
            !(dir
                && (entry
                    .file_name()
                    .to_str()
                    .is_some_and(|n| SKIPPED_DIRS.contains(&n))
                    || crate::files::is_venv(entry.path())
                    || outputs.iter().any(|o| o == entry.path())))
        });
    if !globs.is_empty() {
        let mut overrides = OverrideBuilder::new(root);
        for glob in globs {
            overrides
                .add(glob)
                .map_err(|e| format!("파일 패턴 {glob}: {e}"))?;
        }
        builder.overrides(overrides.build().map_err(|e| e.to_string())?);
    }
    Ok(builder)
}

fn relative(root: &Path, path: &Path) -> Option<String> {
    Some(
        path.strip_prefix(root)
            .ok()?
            .to_string_lossy()
            .replace('\\', "/"),
    )
}

/// 프로젝트의 파일들(루트 기준 상대 경로, `/` 구분), 이름순. `cancel`이 서면 그때까지 찾은 것.
pub fn list_files(root: &Path, cancel: &AtomicBool) -> Vec<String> {
    let found = Mutex::new(Vec::new());
    let Ok(builder) = walker(root, &[]) else {
        return Vec::new();
    };
    builder.build_parallel().run(|| {
        let found = &found;
        Box::new(move |entry| {
            if cancel.load(Ordering::Relaxed) {
                return WalkState::Quit;
            }
            if let Ok(entry) = entry
                && entry.file_type().is_some_and(|t| t.is_file())
                && let Some(path) = relative(root, entry.path())
            {
                found.lock().unwrap_or_else(|e| e.into_inner()).push(path);
            }
            WalkState::Continue
        })
    });
    let mut files = found.into_inner().unwrap_or_else(|e| e.into_inner());
    files.sort();
    files
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileMatch {
    /// `files`의 번호.
    pub index: usize,
    pub score: u32,
    /// 일치한 글자의 위치(글자 단위, 오름차순).
    pub positions: Vec<u32>,
}

/// `files`에서 `query`에 맞는 것을 점수 높은 순으로 최대 `limit`개. 점수가 같으면 짧은 경로가 먼저다.
/// 검색어가 비면 짧은 경로부터. 대소문자는 검색어에 대문자가 있을 때만 가린다.
pub fn fuzzy_files(files: &[String], query: &str, limit: usize) -> Vec<FileMatch> {
    let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
    let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
    let mut buf = Vec::new();
    let mut scored: Vec<(u32, usize)> = files
        .iter()
        .enumerate()
        .filter_map(|(i, file)| {
            pattern
                .score(Utf32Str::new(file, &mut buf), &mut matcher)
                .map(|score| (score, i))
        })
        .collect();
    let key = |&(score, i): &(u32, usize)| (Reverse(score), files[i].len(), i);
    if scored.len() > limit {
        scored.select_nth_unstable_by_key(limit, key);
        scored.truncate(limit);
    }
    scored.sort_unstable_by_key(key);
    scored
        .into_iter()
        .map(|(score, index)| {
            let mut positions = Vec::new();
            pattern.indices(
                Utf32Str::new(&files[index], &mut buf),
                &mut matcher,
                &mut positions,
            );
            positions.sort_unstable();
            positions.dedup();
            FileMatch {
                index,
                score,
                positions,
            }
        })
        .collect()
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextQuery {
    pub pattern: String,
    pub regex: bool,
    pub case_sensitive: bool,
    pub whole_word: bool,
    /// 찾을 파일 패턴. 쉼표로 나누고 `!`로 시작하면 뺀다(예: `*.java, *.xml, !*Test.java`).
    pub files: String,
}

impl TextQuery {
    pub fn compile(&self) -> Result<Regex, String> {
        if self.pattern.is_empty() {
            return Err("찾을 내용을 넣으세요".into());
        }
        let mut pattern = if self.regex {
            self.pattern.clone()
        } else {
            regex::escape(&self.pattern)
        };
        if self.whole_word {
            pattern = format!(r"\b(?:{pattern})\b");
        }
        RegexBuilder::new(&pattern)
            .case_insensitive(!self.case_sensitive)
            .multi_line(true)
            .build()
            .map_err(|e| e.to_string())
    }

    fn globs(&self) -> Vec<String> {
        self.files
            .split(',')
            .map(str::trim)
            .filter(|g| !g.is_empty())
            .map(str::to_owned)
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineMatch {
    /// 0부터 센 줄 번호.
    pub line: usize,
    /// 첫 일치의 줄 안 바이트 위치(이동할 때 쓴다).
    pub column: usize,
    /// 보여 줄 줄(앞 공백을 빼고 길면 자른다).
    pub text: String,
    /// `text` 안의 일치 범위(바이트).
    pub ranges: Vec<Range<usize>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileHits {
    pub path: PathBuf,
    pub lines: Vec<LineMatch>,
}

impl FileHits {
    pub fn count(&self) -> usize {
        self.lines.iter().map(|l| l.ranges.len()).sum()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextStats {
    /// 읽은 파일 수.
    pub files: usize,
    pub matches: usize,
    /// 상한(`MAX_TEXT_MATCHES`)에 걸려 멈췄다.
    pub truncated: bool,
}

/// 프로젝트 파일에서 찾는다. 찾은 파일마다 `found`를 부른다(여러 스레드에서 불린다).
/// 파일은 UTF-8·CP949로 읽고, 바이너리·너무 큰 파일은 건너뛴다. `cancel`이 서면 멈춘다.
pub fn search_text(
    root: &Path,
    query: &TextQuery,
    cancel: &AtomicBool,
    found: &(dyn Fn(FileHits) + Sync),
) -> Result<TextStats, String> {
    let re = query.compile()?;
    let builder = walker(root, &query.globs())?;
    let files = AtomicUsize::new(0);
    let matches = AtomicUsize::new(0);
    let truncated = AtomicBool::new(false);
    builder.build_parallel().run(|| {
        let (re, files, matches, truncated) = (&re, &files, &matches, &truncated);
        Box::new(move |entry| {
            if cancel.load(Ordering::Relaxed) || truncated.load(Ordering::Relaxed) {
                return WalkState::Quit;
            }
            let Ok(entry) = entry else {
                return WalkState::Continue;
            };
            if !entry.file_type().is_some_and(|t| t.is_file())
                || entry.metadata().is_ok_and(|m| m.len() > MAX_SEARCH_FILE)
            {
                return WalkState::Continue;
            }
            let Some(text) = std::fs::read(entry.path())
                .ok()
                .and_then(|bytes| text_file::decode(&bytes).ok())
                .map(|content| content.text)
            else {
                return WalkState::Continue;
            };
            files.fetch_add(1, Ordering::Relaxed);
            let lines = match_lines(re, &text);
            if lines.is_empty() {
                return WalkState::Continue;
            }
            let hits = FileHits {
                path: entry.path().to_path_buf(),
                lines,
            };
            let total = matches.fetch_add(hits.count(), Ordering::Relaxed) + hits.count();
            found(hits);
            if total >= MAX_TEXT_MATCHES {
                truncated.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            WalkState::Continue
        })
    });
    Ok(TextStats {
        files: files.into_inner(),
        matches: matches.into_inner(),
        truncated: truncated.into_inner(),
    })
}

/// 찾기(`compile`)와 같은 규칙으로 `text`의 일치를 `replacement`로 바꾼다. 찾기처럼 빈 일치는 건너뛴다.
/// 정규식이면 `$1`·`${이름}`을 묶음으로 풀고(`$$`는 `$`), 아니면 글자 그대로 넣는다. (바꾼 글, 바꾼 개수).
pub fn replace_text(re: &Regex, regex: bool, text: &str, replacement: &str) -> (String, usize) {
    let mut out = String::with_capacity(text.len());
    let (mut last, mut count) = (0, 0);
    for caps in re.captures_iter(text) {
        let m = caps.get(0).expect("0번 묶음은 늘 있다");
        if m.is_empty() {
            continue;
        }
        out.push_str(&text[last..m.start()]);
        if regex {
            caps.expand(replacement, &mut out);
        } else {
            out.push_str(replacement);
        }
        last = m.end();
        count += 1;
    }
    out.push_str(&text[last..]);
    (out, count)
}

/// 파일 하나를 바꾼 결과: (경로, 바꾼 개수나 오류).
pub type Replaced = (PathBuf, Result<usize, String>);

/// `paths`의 일치를 바꿔 쓴다. 파일마다 (경로, 바꾼 개수나 오류). 파일은 찾기처럼 UTF-8·CP949로 읽고, 쓸 때는
/// 그 파일의 인코딩·BOM·줄 끝을 그대로 쓴다(편집기 저장과 같다). 일치가 없는 파일은 쓰지 않는다.
pub fn replace_in_files(
    paths: &[PathBuf],
    query: &TextQuery,
    replacement: &str,
) -> Result<Vec<Replaced>, String> {
    let re = query.compile()?;
    Ok(paths
        .iter()
        .map(|path| {
            let replaced = (|| {
                let bytes = text_file::read(path).map_err(|e| e.to_string())?;
                let mut content = text_file::decode(&bytes).map_err(|e| e.to_string())?;
                let (text, count) = replace_text(&re, query.regex, &content.text, replacement);
                if count > 0 {
                    content.text = text;
                    let bytes = text_file::encode(&content).map_err(|e| e.to_string())?;
                    text_file::write_atomic(path, &bytes).map_err(|e| e.to_string())?;
                }
                Ok(count)
            })();
            (path.clone(), replaced)
        })
        .collect())
}

/// 일치를 줄마다 모은다. 여러 줄에 걸친 일치는 첫 줄까지만 칠한다.
fn match_lines(re: &Regex, text: &str) -> Vec<LineMatch> {
    let mut lines: Vec<(usize, usize, Vec<Range<usize>>)> = Vec::new();
    let (mut line, mut line_start, mut scanned) = (0, 0, 0);
    for m in re.find_iter(text).filter(|m| !m.is_empty()) {
        for (i, _) in text[scanned..m.start()].match_indices('\n') {
            line += 1;
            line_start = scanned + i + 1;
        }
        scanned = m.start();
        let line_end = text[line_start..]
            .find('\n')
            .map_or(text.len(), |i| line_start + i);
        let range = m.start() - line_start..m.end().min(line_end) - line_start;
        match lines.last_mut() {
            Some((n, _, ranges)) if *n == line => ranges.push(range),
            _ => lines.push((line, line_start, vec![range])),
        }
    }
    lines
        .into_iter()
        .map(|(line, start, ranges)| {
            let end = text[start..].find('\n').map_or(text.len(), |i| start + i);
            let column = ranges[0].start;
            let (text, ranges) = snippet(&text[start..end], ranges);
            LineMatch {
                line,
                column,
                text,
                ranges,
            }
        })
        .collect()
}

/// 앞 공백을 빼고, 길면 첫 일치가 보이게 앞뒤를 잘라 `…`을 붙인다. 범위도 그만큼 옮긴다.
fn snippet(line: &str, ranges: Vec<Range<usize>>) -> (String, Vec<Range<usize>>) {
    let line = line.trim_end_matches('\r');
    let mut start = line.len() - line.trim_start().len();
    let first = ranges[0].start.max(start);
    // 첫 일치 앞이 길면 CONTEXT_CHARS 글자만 남긴다.
    let before: Vec<usize> = line[start..first]
        .char_indices()
        .map(|(i, _)| start + i)
        .collect();
    let mut prefix = "";
    if before.len() > CONTEXT_CHARS {
        start = before[before.len() - CONTEXT_CHARS];
        prefix = "…";
    }
    let mut end = line.len();
    let mut suffix = "";
    if let Some((i, _)) = line[start..].char_indices().nth(MAX_LINE_CHARS) {
        end = start + i;
        suffix = "…";
    }
    let shift = prefix.len();
    let ranges = ranges
        .into_iter()
        .filter(|r| r.start >= start && r.start < end)
        .map(|r| r.start - start + shift..r.end.min(end) - start + shift)
        .collect();
    (format!("{prefix}{}{suffix}", &line[start..end]), ranges)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ferrite-search-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(root: &Path, path: &str, bytes: &[u8]) {
        let file = root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, bytes).unwrap();
    }

    #[test]
    fn 파일_목록은_gitignore와_빌드_폴더를_뺀다() {
        let root = temp("list");
        write(&root, ".gitignore", b"*.log\nbuild/\n");
        write(&root, "src/main/java/A.java", b"");
        write(&root, ".github/workflows/ci.yml", b"");
        write(&root, "app.log", b"");
        write(&root, "build/out.class", b"");
        write(&root, "target/classes/A.class", b"");
        write(&root, ".git/config", b"");
        write(&root, "node_modules/x/index.js", b"");
        // 이름이 무엇이든 가상 환경(pyvenv.cfg)은 뺀다.
        write(
            &root,
            "env/pyvenv.cfg",
            b"home = /usr/bin
",
        );
        write(&root, "env/Lib/site-packages/requests/api.py", b"");
        let files = list_files(&root, &AtomicBool::new(false));
        assert_eq!(
            files,
            [
                ".github/workflows/ci.yml",
                ".gitignore",
                "src/main/java/A.java"
            ],
            "git 저장소가 아니어도 .gitignore를 따르고, 숨김 파일은 넣는다"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 파일_목록은_eclipse와_gradle의_빌드_결과물을_뺀다() {
        let root = temp("outputs");
        // 루트의 Eclipse 프로젝트: 출력 `bin`, 소스 폴더 하나는 따로 `classes`로.
        write(
            &root,
            ".classpath",
            br#"<classpath><classpathentry kind="src" path="src"/><classpathentry kind="src" path="res" output="classes"/><classpathentry kind="output" path="bin"/></classpath>"#,
        );
        write(&root, "src/egov/A.java", b"");
        write(&root, "bin/egov/A.class", b"");
        write(&root, "bin/egov/mapper/A_SQL.xml", b"");
        write(&root, "classes/a.properties", b"");
        // 하위 모듈의 Eclipse 웹 프로젝트와 Gradle 프로젝트.
        write(
            &root,
            "modules/web/.classpath",
            br#"<classpath><classpathentry kind="output" path="WebContent/WEB-INF/classes"/></classpath>"#,
        );
        write(&root, "modules/web/WebContent/index.jsp", b"");
        write(&root, "modules/web/WebContent/WEB-INF/classes/B.class", b"");
        write(&root, "api/build.gradle", b"");
        write(&root, "api/build/libs/api.jar", b"");
        // 빌드 결과물이 아닌 `bin`·`build`는 둔다.
        write(&root, "tools/bin/run.sh", b"");
        write(&root, "docs/build/guide.md", b"");
        let files = list_files(&root, &AtomicBool::new(false));
        assert_eq!(
            files,
            [
                ".classpath",
                "api/build.gradle",
                "docs/build/guide.md",
                "modules/web/.classpath",
                "modules/web/WebContent/index.jsp",
                "src/egov/A.java",
                "tools/bin/run.sh",
            ]
        );
        assert_eq!(classpath_outputs("<깨진"), Vec::<String>::new());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 바꾼_출력_폴더를_읽는다() {
        let pom = |build: &str| {
            maven_directory(&format!("<project><build>{build}</build></project>"))
                .unwrap_or_else(|| "target".to_owned())
        };
        // `<resources>` 안의 `<directory>`는 소스 폴더다.
        assert_eq!(
            pom(
                "<directory>out</directory><resources><resource><directory>res</directory></resource></resources>"
            ),
            "out"
        );
        assert_eq!(
            pom("<resources><resource><directory>res</directory></resource></resources>"),
            "target"
        );
        assert_eq!(
            pom("<directory>${project.basedir}/out/mvn</directory>"),
            "out/mvn"
        );
        assert_eq!(pom("<directory>${custom.dir}/x</directory>"), "target");
        assert_eq!(maven_directory("<깨진"), None);
        for (script, output) in [
            ("buildDir = 'out'", "out"),
            ("project.buildDir = file(\"out/gradle\")", "out/gradle"),
            ("layout.buildDirectory = file(\"out\")", "out"),
            (
                "layout.buildDirectory.set(layout.projectDirectory.dir(\"gen\"))",
                "gen",
            ),
            // 변수·루트 기준·주석·읽기만 하는 줄은 모른다.
            ("buildDir = \"$rootDir/out\"", "build"),
            (
                "layout.buildDirectory = rootProject.layout.buildDirectory.dir(\"sub\")",
                "build",
            ),
            ("// buildDir = 'old'", "build"),
            (
                "tasks.register<Copy>(\"dist\") { from(buildDir); into(\"dist\") }",
                "build",
            ),
            // `subprojects {}`는 하위 프로젝트의 것, `allprojects {}`는 블록 밖의 줄이 없을 때 제 것.
            ("subprojects {\n    buildDir = 'out'\n}", "build"),
            ("allprojects { buildDir = 'out' }", "out"),
            ("configure(subprojects) {\n    buildDir = 'out'\n}", "build"),
            ("configure(allprojects) { buildDir = 'out' }", "out"),
            (
                "buildDir = 'own'\nallprojects {\n    buildDir = 'shared'\n}",
                "own",
            ),
        ] {
            let own = gradle_own_output(script).unwrap_or_else(|| "build".to_owned());
            assert_eq!(own, output, "{script}");
        }
        for (script, output) in [
            (
                "subprojects {\n    layout.buildDirectory = file(\"out\")\n}",
                Some("out"),
            ),
            (
                "allprojects { buildDir = 'a' }\nsubprojects { buildDir = 'b' }",
                Some("b"),
            ),
            // 안쪽 블록의 중괄호를 넘어 블록 끝을 찾는다.
            (
                "subprojects {\n    repositories { mavenCentral() }\n    buildDir = 'out'\n}\nbuildDir = 'root'",
                Some("out"),
            ),
            (
                "subprojects { apply(plugin = \"java\") }\nbuildDir = 'root'",
                None,
            ),
            ("subprojects { buildDir = \"$rootDir/out/$name\" }", None),
            // `configure(…)` 꼴도 같다. 일부만 고른 것은 모른다.
            (
                "configure(subprojects) {\n    layout.buildDirectory = file(\"out\")\n}",
                Some("out"),
            ),
            ("configure( allprojects ) { buildDir = 'all' }", Some("all")),
            (
                "configure(subprojects.filter { it.name != \"docs\" }) { buildDir = 'out' }",
                None,
            ),
        ] {
            assert_eq!(gradle_shared_output(script).as_deref(), output, "{script}");
        }
    }

    #[test]
    fn 파일_목록은_바꾼_출력_폴더를_빼고_쓰지_않는_기본_폴더는_둔다() {
        let root = temp("custom-outputs");
        write(
            &root,
            "api/build.gradle.kts",
            b"layout.buildDirectory = file(\"out\")\n",
        );
        write(&root, "api/out/classes/A.class", b"");
        write(&root, "api/build/notes.md", b"");
        write(
            &root,
            "web/pom.xml",
            b"<project><build><directory>bin</directory></build></project>",
        );
        write(&root, "web/bin/classes/B_SQL.xml", b"");
        let files = list_files(&root, &AtomicBool::new(false));
        assert_eq!(
            files,
            ["api/build.gradle.kts", "api/build/notes.md", "web/pom.xml"]
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 파일_목록은_settings_gradle이_묶은_깊은_하위_프로젝트의_build도_뺀다() {
        let root = temp("gradle-deep");
        write(
            &root,
            "settings.gradle.kts",
            br#"rootProject.name = "board"
// include(":old")
include(
    ":services:board:api",
    ":services:board:core",
)
include(":app")
project(":app").projectDir = file("modules/application")
includeBuild("plugins")
"#,
        );
        // 출력 폴더를 바꾼 깊은 하위 프로젝트, 빌드 파일 없는 깊은 하위 프로젝트(루트가 정한다), 옮긴 프로젝트.
        write(
            &root,
            "services/board/api/build.gradle.kts",
            b"layout.buildDirectory = file(\"out\")\n",
        );
        write(&root, "services/board/api/out/classes/Api.class", b"");
        write(&root, "services/board/core/src/main/java/Core.java", b"");
        write(&root, "services/board/core/build/classes/Core.class", b"");
        write(&root, "modules/application/build/libs/app.jar", b"");
        // 주석으로 뺀 프로젝트와 품은 빌드(제 빌드 파일이 없다)의 `build`는 둔다.
        write(&root, "old/build/notes.md", b"");
        write(&root, "plugins/build/notes.md", b"");
        let files = list_files(&root, &AtomicBool::new(false));
        assert_eq!(
            files,
            [
                "old/build/notes.md",
                "plugins/build/notes.md",
                "services/board/api/build.gradle.kts",
                "services/board/core/src/main/java/Core.java",
                "settings.gradle.kts",
            ]
        );
        // Groovy 꼴: 괄호 없이 여러 개.
        fs::remove_file(root.join("settings.gradle.kts")).unwrap();
        write(
            &root,
            "settings.gradle",
            b"include 'services:board:core', ':old'\n",
        );
        assert_eq!(
            gradle_subprojects(&root),
            [root.join("services/board/core"), root.join("old")]
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 파일_목록은_루트의_subprojects가_바꾼_하위_프로젝트의_출력_폴더를_뺀다() {
        let root = temp("gradle-shared");
        write(
            &root,
            "settings.gradle",
            b"include ':app', ':lib', ':tool'\n",
        );
        write(
            &root,
            "build.gradle",
            b"plugins { id 'base' }\nsubprojects {\n    apply plugin: 'java'\n    repositories { mavenCentral() }\n    buildDir = 'out'\n}\n",
        );
        // 루트 자신은 `build`에 빌드한다(`out`은 이름만 같은 폴더).
        write(&root, "build/tmp/x.txt", b"");
        write(&root, "out/notes.md", b"");
        // 빌드 파일이 없거나 출력 폴더를 정하지 않은 하위 프로젝트는 물려받고, 제가 정한 것은 제 것을 쓴다.
        write(&root, "app/src/App.java", b"");
        write(&root, "app/out/classes/App.class", b"");
        write(&root, "lib/build.gradle", b"dependencies {}\n");
        write(&root, "lib/out/classes/Lib.class", b"");
        write(&root, "lib/build/notes.md", b"");
        write(&root, "tool/build.gradle", b"buildDir = 'gen'\n");
        write(&root, "tool/gen/classes/Tool.class", b"");
        write(&root, "tool/out/notes.md", b"");
        let files = list_files(&root, &AtomicBool::new(false));
        assert_eq!(
            files,
            [
                "app/src/App.java",
                "build.gradle",
                "lib/build.gradle",
                "lib/build/notes.md",
                "out/notes.md",
                "settings.gradle",
                "tool/build.gradle",
                "tool/out/notes.md",
            ]
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 파일_목록은_부모_pom이_물려준_출력_폴더를_뺀다() {
        let root = temp("maven-parent");
        let pom = |rel: &str, inner: &str| {
            write(
                &root,
                rel,
                format!("<project><modelVersion>4.0.0</modelVersion>{inner}</project>").as_bytes(),
            );
        };
        pom(
            "pom.xml",
            "<artifactId>board-parent</artifactId><build><directory>${project.basedir}/out</directory></build>",
        );
        write(&root, "out/classes/Root.class", b"");
        // 기본 `../pom.xml`에서 물려받는다(값은 자식 기준).
        pom(
            "web/pom.xml",
            "<parent><artifactId>board-parent</artifactId></parent><artifactId>web</artifactId>",
        );
        write(&root, "web/src/A.java", b"");
        write(&root, "web/out/classes/A.class", b"");
        // 제가 정한 값이 이긴다.
        pom(
            "api/pom.xml",
            "<parent><artifactId>board-parent</artifactId></parent><artifactId>api</artifactId><build><directory>bin</directory></build>",
        );
        write(&root, "api/bin/classes/B.class", b"");
        write(&root, "api/out/notes.md", b"");
        // 폴더로 적은 `relativePath`, 할아버지까지 따라간다.
        pom(
            "services/pom.xml",
            "<parent><artifactId>board-parent</artifactId></parent><artifactId>services</artifactId>",
        );
        pom(
            "services/board/pom.xml",
            "<parent><artifactId>services</artifactId><relativePath>..</relativePath></parent><artifactId>board</artifactId>",
        );
        write(&root, "services/board/out/classes/C.class", b"");
        // 저장소의 부모(`<relativePath/>`)와 그 자리의 다른 pom은 물려주지 않는다.
        pom(
            "ext/pom.xml",
            "<parent><artifactId>board-parent</artifactId><relativePath/></parent><artifactId>ext</artifactId>",
        );
        write(&root, "ext/out/notes.md", b"");
        pom(
            "lib/pom.xml",
            "<parent><artifactId>spring-boot-starter-parent</artifactId></parent><artifactId>lib</artifactId>",
        );
        write(&root, "lib/out/notes.md", b"");
        let files = list_files(&root, &AtomicBool::new(false));
        assert_eq!(
            files,
            [
                "api/out/notes.md",
                "api/pom.xml",
                "ext/out/notes.md",
                "ext/pom.xml",
                "lib/out/notes.md",
                "lib/pom.xml",
                "pom.xml",
                "services/board/pom.xml",
                "services/pom.xml",
                "web/pom.xml",
                "web/src/A.java",
            ]
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 빌드_결과물은_pom이_묶은_깊은_maven_모듈까지_본다() {
        let root = temp("maven-deep");
        let pom = |modules: &str, build: &str| {
            format!("<project><modules>{modules}</modules><build>{build}</build></project>")
        };
        write(
            &root,
            "pom.xml",
            pom("<module>services</module>", "").as_bytes(),
        );
        write(
            &root,
            "services/pom.xml",
            pom("<module>board</module>", "").as_bytes(),
        );
        // 세 단계 깊은 모듈 둘: 출력 폴더를 바꾼 것과 그대로(`target`)인 것.
        write(
            &root,
            "services/board/pom.xml",
            pom("<module>api</module><module>batch</module>", "").as_bytes(),
        );
        write(
            &root,
            "services/board/api/pom.xml",
            pom("", "<directory>out</directory>").as_bytes(),
        );
        write(&root, "services/board/api/out/classes/Api_SQL.xml", b"");
        write(
            &root,
            "services/board/api/src/main/resources/Api_SQL.xml",
            b"",
        );
        write(&root, "services/board/batch/pom.xml", b"<project/>");
        let outputs = build_outputs(&root);
        assert!(
            outputs.contains(&root.join("services/board/api/out")),
            "{outputs:?}"
        );
        assert!(
            outputs.contains(&root.join("services/board/batch/target")),
            "{outputs:?}"
        );
        let files = list_files(&root, &AtomicBool::new(false));
        assert!(
            !files
                .iter()
                .any(|f| f.starts_with("services/board/api/out")),
            "{files:?}"
        );
        assert!(files.contains(&"services/board/api/src/main/resources/Api_SQL.xml".to_owned()));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 파일_목록은_tsconfig의_outdir를_뺀다() {
        let root = temp("ts-outputs");
        let out = |rel: &str, text: &str| {
            write(&root, rel, text.as_bytes());
            ts_output(&root.join(rel))
        };
        assert_eq!(
            out("t/a.json", r#"{"compilerOptions": {"outDir": "./dist/"}}"#),
            Some(root.join("t/dist"))
        );
        assert_eq!(
            out("t/b.json", r#"{"compilerOptions": {"outDir": "."}}"#),
            None
        );
        assert_eq!(
            out("t/c.json", r#"{"compilerOptions": {"strict": true}}"#),
            None
        );
        assert_eq!(out("t/d.json", "{깨진"), None);
        // `extends`: 물려준 설정 기준 경로, 배열은 뒤의 것, `${configDir}`는 물려받는 쪽, 패키지 이름은 보지 않는다.
        write(
            &root,
            "configs/tsconfig.lib.json",
            br#"{"compilerOptions": {"outDir": "${configDir}/dist"}}"#,
        );
        write(
            &root,
            "t/base-a.json",
            br#"{"compilerOptions": {"outDir": "./lib"}}"#,
        );
        write(
            &root,
            "t/base-b.json",
            br#"{"compilerOptions": {"outDir": "./build"}}"#,
        );
        write(
            &root,
            "t/base-c.json",
            br#"{"compilerOptions": {"strict": true}}"#,
        );
        assert_eq!(
            out("t/e.json", r#"{"extends": "./base-a"}"#),
            Some(root.join("t/lib"))
        );
        assert_eq!(
            out(
                "t/f.json",
                r#"{"extends": ["./base-a.json", "./base-b.json", "./base-c.json"]}"#
            ),
            Some(root.join("t/build"))
        );
        assert_eq!(
            out(
                "t/g.json",
                r#"{"extends": "@tsconfig/node20/tsconfig.json"}"#
            ),
            None
        );
        assert_eq!(
            out("t/h.json", r#"{"extends": "./h.json"}"#),
            None,
            "제 자신을 물려받는 고리"
        );
        fs::remove_dir_all(root.join("t")).unwrap();
        write(
            &root,
            "packages/a/tsconfig.json",
            br#"{"extends": "../../configs/tsconfig.lib.json"}"#,
        );
        write(&root, "packages/a/src/index.ts", b"");
        write(&root, "packages/a/dist/index.js", b"");
        // tsconfig.json은 주석과 끝 쉼표를 쓴다.
        write(
            &root,
            "web/tsconfig.json",
            "{\n  // 출력\n  \"compilerOptions\": {\"outDir\": \"./out\",},\n}\n".as_bytes(),
        );
        write(&root, "web/src/app.ts", b"");
        write(&root, "web/out/app.js", b"");
        // tsconfig가 없는 폴더의 `out`은 둔다.
        write(&root, "docs/out/guide.md", b"");
        let files = list_files(&root, &AtomicBool::new(false));
        assert_eq!(
            files,
            [
                "configs/tsconfig.lib.json",
                "docs/out/guide.md",
                "packages/a/src/index.ts",
                "packages/a/tsconfig.json",
                "web/src/app.ts",
                "web/tsconfig.json"
            ]
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 파일_목록은_cargo_config의_target_dir를_뺀다() {
        let root = temp("cargo-target-dir");
        // 워크스페이스 루트의 설정을 멤버도 따른다(경로는 `.cargo`를 둔 폴더 기준).
        write(
            &root,
            "Cargo.toml",
            b"[workspace]\nmembers = [\"crates/*\"]\n",
        );
        write(
            &root,
            ".cargo/config.toml",
            b"[build]\ntarget-dir = \"out\"\n",
        );
        write(
            &root,
            "crates/core/Cargo.toml",
            b"[package]\nname = \"core\"\n",
        );
        write(&root, "crates/core/src/lib.rs", b"");
        write(&root, "out/debug/core.d", b"");
        // 가까운 설정이 이긴다. `target-dir`가 없는 설정은 건너뛴다.
        write(
            &root,
            "tools/gen/Cargo.toml",
            b"[package]\nname = \"gen\"\n",
        );
        write(
            &root,
            "tools/gen/.cargo/config.toml",
            b"build.target-dir = \"../../dist/gen\"\n",
        );
        write(&root, "dist/gen/debug/gen.exe", b"");
        write(
            &root,
            "tools/fmt/Cargo.toml",
            b"[package]\nname = \"fmt\"\n",
        );
        write(
            &root,
            "tools/fmt/.cargo/config.toml",
            b"[alias]\nb = \"build\"\n",
        );
        let files = list_files(&root, &AtomicBool::new(false));
        assert_eq!(
            files,
            [
                ".cargo/config.toml",
                "Cargo.toml",
                "crates/core/Cargo.toml",
                "crates/core/src/lib.rs",
                "tools/fmt/.cargo/config.toml",
                "tools/fmt/Cargo.toml",
                "tools/gen/.cargo/config.toml",
                "tools/gen/Cargo.toml"
            ]
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 파일_목록은_cmake의_build와_프리셋_빌드_폴더를_뺀다() {
        let root = temp("cmake-outputs");
        write(&root, "native/CMakeLists.txt", b"");
        write(&root, "native/src/main.c", b"");
        write(
            &root,
            "native/build/CMakeFiles/3.31.6/CompilerIdC/CMakeCCompilerId.c",
            b"",
        );
        // Visual Studio가 만드는 꼴: 숨긴 바탕을 물려받은 두 프리셋이 `out/build/<이름>`에 빌드한다.
        write(
            &root,
            "native/CMakePresets.json",
            br#"{"version": 3, "configurePresets": [
  {"name": "base", "hidden": true, "binaryDir": "${sourceDir}/out/build/${presetName}"},
  {"name": "x64-debug", "inherits": "base"}, {"name": "x64-release", "inherits": "base"}]}"#,
        );
        write(&root, "native/out/build/x64-debug/CMakeFiles/a.c", b"");
        write(&root, "native/out/build/x64-release/CMakeFiles/a.c", b"");
        // `-B`로 이름을 준 빌드 폴더는 CMakeCache.txt로 알아본다. 그것이 없는 폴더는 둔다.
        write(&root, "native/cmake-build-debug/CMakeCache.txt", b"");
        write(&root, "native/cmake-build-debug/CMakeFiles/a.c", b"");
        write(&root, "native/scripts/gen.c", b"");
        // CMake 프로젝트가 아닌 폴더의 `build`·`out`은 둔다.
        write(&root, "docs/build/guide.md", b"");
        write(&root, "docs/out/build/x64-debug/note.md", b"");
        let files = list_files(&root, &AtomicBool::new(false));
        assert_eq!(
            files,
            [
                "docs/build/guide.md",
                "docs/out/build/x64-debug/note.md",
                "native/CMakeLists.txt",
                "native/CMakePresets.json",
                "native/scripts/gen.c",
                "native/src/main.c",
            ]
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 퍼지_검색은_경로_경계와_짧은_경로를_앞에_둔다() {
        let files: Vec<String> = [
            "src/main/java/egovframework/example/sample/web/EgovSampleController.java",
            "src/main/java/egovframework/example/sample/service/SampleVO.java",
            "src/main/resources/egovframework/sqlmap/example/mappers/EgovSample_SQL.xml",
            "docs/sample.md",
            "README.md",
        ]
        .map(str::to_owned)
        .to_vec();
        let found = fuzzy_files(&files, "samplecontroller", 10);
        assert_eq!(found[0].index, 0);
        assert_eq!(found.len(), 1);

        let found = fuzzy_files(&files, "sample", 2);
        assert_eq!(found.len(), 2);
        assert_eq!(
            files[found[0].index], "docs/sample.md",
            "같은 점수면 짧은 경로"
        );

        // 일치 위치는 글자 단위다(한글 경로도).
        let korean = vec!["문서/설계서.md".to_owned()];
        let found = fuzzy_files(&korean, "설계", 5);
        assert_eq!(found[0].positions, [3, 4]);

        assert_eq!(fuzzy_files(&files, "", 3).len(), 3);
        assert!(fuzzy_files(&files, "zzz", 3).is_empty());
    }

    #[test]
    fn 바꾸기는_찾기와_같은_규칙을_따른다() {
        let replace = |query: TextQuery, text: &str, with: &str| {
            let re = query.compile().unwrap();
            replace_text(&re, query.regex, text, with)
        };
        let q = |pattern: &str| TextQuery {
            pattern: pattern.to_owned(),
            ..Default::default()
        };
        // 글자 그대로: `$`도 그대로 넣고, 대소문자는 가리지 않는다(찾기의 기본).
        assert_eq!(
            replace(q("price"), "Price price", "$1cost"),
            ("$1cost $1cost".to_owned(), 2)
        );
        // 정규식: 묶음을 푼다.
        let regex = TextQuery {
            regex: true,
            case_sensitive: true,
            ..q(r"(\w+)Mapper\b")
        };
        assert_eq!(
            replace(regex, "BoardMapper boardMapper Mappers", "${1}Dao"),
            ("BoardDao boardDao Mappers".to_owned(), 2)
        );
        // 단어 단위, 대소문자 구분.
        let word = TextQuery {
            whole_word: true,
            case_sensitive: true,
            ..q("id")
        };
        assert_eq!(
            replace(word, "id ID userId id_x (id)", "seq"),
            ("seq ID userId id_x (seq)".to_owned(), 2)
        );
        // 빈 일치는 건너뛴다(찾기와 같다).
        let empty = TextQuery {
            regex: true,
            ..q("x*")
        };
        assert_eq!(replace(empty, "ab", "-"), ("ab".to_owned(), 0));
    }

    #[test]
    fn 파일에서_바꾸기는_인코딩과_줄_끝을_지키고_일치가_없으면_쓰지_않는다() {
        let root = temp("replace-in-files");
        let cp949 = root.join("Board.java");
        let (bytes, _, _) = encoding_rs::EUC_KR.encode("// 게시판\r\nBoardMapper m;\r\n");
        fs::write(&cp949, &bytes).unwrap();
        let bom = root.join("board.xml");
        fs::write(&bom, "\u{feff}<mapper namespace=\"BoardMapper\"/>\n").unwrap();
        let other = root.join("other.txt");
        fs::write(&other, "관계없음\r\n").unwrap();
        // 쓰지 않았는지는 고친 시각으로 본다(같은 내용을 다시 써도 내용은 같다).
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(946_684_800);
        fs::File::options()
            .write(true)
            .open(&other)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let missing = root.join("없음.txt");
        let query = TextQuery {
            pattern: "BoardMapper".to_owned(),
            case_sensitive: true,
            ..Default::default()
        };
        let results = replace_in_files(
            &[cp949.clone(), bom.clone(), other.clone(), missing.clone()],
            &query,
            "게시판Dao",
        )
        .unwrap();
        let counts: Vec<Result<usize, ()>> = results
            .iter()
            .map(|(_, r)| r.clone().map_err(|_| ()))
            .collect();
        assert_eq!(counts, [Ok(1), Ok(1), Ok(0), Err(())]);
        let (bytes, _, _) = encoding_rs::EUC_KR.encode("// 게시판\r\n게시판Dao m;\r\n");
        assert_eq!(
            fs::read(&cp949).unwrap(),
            bytes.into_owned(),
            "CP949·CRLF 그대로"
        );
        assert_eq!(
            fs::read_to_string(&bom).unwrap(),
            "\u{feff}<mapper namespace=\"게시판Dao\"/>\n",
            "BOM 그대로"
        );
        assert_eq!(fs::read_to_string(&other).unwrap(), "관계없음\r\n");
        assert_eq!(
            fs::metadata(&other).unwrap().modified().unwrap(),
            old,
            "다시 썼음"
        );
        // 정규식이 틀리면 아무것도 쓰지 않고 알린다.
        let broken = TextQuery {
            pattern: "(".to_owned(),
            regex: true,
            ..Default::default()
        };
        assert!(replace_in_files(std::slice::from_ref(&cp949), &broken, "x").is_err());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 텍스트_검색은_cp949도_읽고_파일_패턴을_따른다() {
        let root = temp("text");
        write(
            &root,
            "a/Sample.java",
            "class Sample {\n    // 사용자 조회\n    String name; String names;\n}\n".as_bytes(),
        );
        let (cp949, _, _) = encoding_rs::EUC_KR.encode("<p>사용자 목록</p>\r\n");
        write(&root, "b/list.jsp", &cp949);
        write(&root, "c/data.bin", "\0\0\0사용자".as_bytes());
        let collect = |query: &TextQuery| {
            let hits = Mutex::new(Vec::new());
            let stats = search_text(&root, query, &AtomicBool::new(false), &|h| {
                hits.lock().unwrap().push(h)
            })
            .unwrap();
            let mut hits = hits.into_inner().unwrap();
            hits.sort_by(|a, b| a.path.cmp(&b.path));
            (hits, stats)
        };

        let (hits, stats) = collect(&TextQuery {
            pattern: "사용자".into(),
            ..Default::default()
        });
        assert_eq!(stats.matches, 2);
        assert_eq!(hits.len(), 2, "바이너리 파일은 건너뛴다");
        assert_eq!(hits[0].lines[0].line, 1);
        assert_eq!(hits[0].lines[0].text, "// 사용자 조회");
        assert_eq!(
            &hits[0].lines[0].text[hits[0].lines[0].ranges[0].clone()],
            "사용자"
        );
        assert_eq!(hits[0].lines[0].column, 7, "원래 줄의 바이트 위치");
        assert_eq!(hits[1].lines[0].text, "<p>사용자 목록</p>", "CP949·CRLF");

        let (hits, _) = collect(&TextQuery {
            pattern: "name".into(),
            whole_word: true,
            ..Default::default()
        });
        assert_eq!(hits[0].lines[0].ranges.len(), 1, "names는 단어가 다르다");

        let (hits, _) = collect(&TextQuery {
            pattern: "사용자".into(),
            files: "*.jsp".into(),
            ..Default::default()
        });
        assert_eq!(hits.len(), 1);
        assert!(hits[0].path.ends_with("b/list.jsp"));

        let (hits, _) = collect(&TextQuery {
            pattern: "SAMPLE".into(),
            case_sensitive: true,
            ..Default::default()
        });
        assert!(hits.is_empty());
        let err = search_text(
            &root,
            &TextQuery {
                pattern: "(".into(),
                regex: true,
                ..Default::default()
            },
            &AtomicBool::new(false),
            &|_| {},
        )
        .unwrap_err();
        assert!(!err.is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    /// Phase 3 완료 조건: 10만 파일에서 퍼지 검색 결과가 100ms 이내.
    /// `cargo test --release -p ferrite-core -- --ignored --nocapture 퍼지`
    #[test]
    #[ignore = "릴리스 빌드로 잰다"]
    fn 퍼지_검색은_10만_파일에서_100ms_안에_끝난다() {
        let words = [
            "board", "member", "notice", "auth", "code", "file", "menu", "log", "stat", "user",
            "dept", "approval", "schedule", "survey", "banner", "popup", "mail", "sms",
        ];
        let layers = [
            ("src/main/java/egovframework/com", "web", "Controller.java"),
            (
                "src/main/java/egovframework/com",
                "service/impl",
                "ServiceImpl.java",
            ),
            ("src/main/java/egovframework/com", "service", "VO.java"),
            (
                "src/main/resources/egovframework/mapper/com",
                "",
                "_SQL_oracle.xml",
            ),
            (
                "src/main/webapp/WEB-INF/jsp/egovframework/com",
                "",
                "List.jsp",
            ),
        ];
        let mut files = Vec::new();
        let mut n = 0u64;
        while files.len() < 100_000 {
            // 결정적인 의사 난수로 모듈·기능 이름을 섞는다.
            n = n
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let pick = |shift: u32| words[(n >> shift) as usize % words.len()];
            let (base, layer, suffix) = layers[(n >> 7) as usize % layers.len()];
            let name = format!("Egov{}{}{}", pick(13), pick(23), files.len());
            files.push(format!(
                "{base}/{}/{}/{layer}/{name}{suffix}",
                pick(33),
                pick(43)
            ));
        }
        for query in [
            "noticecontroller",
            "egovboardsql",
            "mbrlist.jsp",
            "s",
            "zzzz",
        ] {
            let started = std::time::Instant::now();
            let found = fuzzy_files(&files, query, 50);
            let took = started.elapsed();
            eprintln!(
                "{query}: {}개, {:.1}ms",
                found.len(),
                took.as_secs_f64() * 1000.0
            );
            assert!(took.as_millis() < 100, "{query}: {took:?}");
        }
    }

    #[test]
    fn 긴_줄은_첫_일치가_보이게_자른다() {
        let line = format!("{}needle{}", "가".repeat(100), "나".repeat(400));
        let (text, ranges) = snippet(
            &line,
            vec![Range {
                start: 300,
                end: 306,
            }],
        );
        assert!(text.starts_with('…') && text.ends_with('…'));
        assert_eq!(&text[ranges[0].clone()], "needle");
        assert_eq!(text.chars().count(), MAX_LINE_CHARS + 2);
    }
}
