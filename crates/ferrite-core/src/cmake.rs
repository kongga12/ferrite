//! 디버그(열린 C·C++ 파일)가 고를 CMake 실행 파일을 찾는다. 목록을 열 때 화면 스레드에서 부르므로 CMake를 돌리지 않고
//! CMakeLists.txt만 읽는다. 빌드한 파일이 어디에 생겼는지는 빌드한 뒤 CMake가 적은 것(File API)에서 읽는다.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

/// 한 프로젝트에서 읽는 CMakeLists.txt의 수.
const MAX_LISTS: usize = 200;
/// 변수를 푼 글의 크기. 자기를 여러 번 이은 값이 끝없이 커지지 않게 한다.
const MAX_TEXT: usize = 1 << 20;

/// CMake 프로젝트의 실행 파일들.
#[derive(Debug, PartialEq, Eq)]
pub struct Project {
    /// 맨 위 CMakeLists.txt의 폴더.
    pub dir: PathBuf,
    pub executables: Vec<String>,
}

#[derive(Default)]
struct Executable {
    name: String,
    sources: Vec<PathBuf>,
}

/// `file`이 든 CMake 프로젝트(파일 폴더부터 `root`까지 중 CMakeLists.txt가 있는 가장 위 폴더)와 그 파일로 띄울 실행
/// 파일. 파일이 실행 파일의 소스로 적혀 있으면 그것만, 아니면(라이브러리의 파일, 헤더) 모두 준다.
/// ponytail: 변수는 `set`으로 글자 그대로 정한 것만 푼다. `file(GLOB)`의 소스와 함수가 만드는 실행 파일은 모른다.
/// 필요하면 이미 구성한 빌드 폴더의 File API 답을 읽는다.
pub fn project(root: &Path, file: &Path) -> Option<Project> {
    let dir = file
        .ancestors()
        .skip(1)
        .take_while(|dir| dir.starts_with(root))
        .filter(|dir| dir.join("CMakeLists.txt").is_file())
        .last()?;
    let mut reader = Reader {
        top: dir.to_path_buf(),
        executables: Vec::new(),
        seen: Vec::new(),
    };
    reader.read(dir, HashMap::new());
    let mut found = reader.executables;
    if found.iter().any(|e| e.sources.iter().any(|s| s == file)) {
        found.retain(|e| e.sources.iter().any(|s| s == file));
    }
    Some(Project {
        dir: dir.to_path_buf(),
        executables: found.into_iter().map(|e| e.name).collect(),
    })
}

struct Reader {
    top: PathBuf,
    executables: Vec<Executable>,
    seen: Vec<PathBuf>,
}

impl Reader {
    /// `dir`의 CMakeLists.txt를 읽는다. 변수는 CMake처럼 위 폴더의 것을 물려받는다(값의 목록은 `;`로 잇는다).
    fn read(&mut self, dir: &Path, mut variables: HashMap<String, String>) {
        if self.seen.len() == MAX_LISTS || self.seen.iter().any(|seen| seen == dir) {
            return;
        }
        self.seen.push(dir.to_path_buf());
        let Ok(bytes) = std::fs::read(dir.join("CMakeLists.txt")) else {
            return;
        };
        let here = dir.to_string_lossy().into_owned();
        variables.insert("CMAKE_CURRENT_SOURCE_DIR".into(), here.clone());
        variables.insert("CMAKE_CURRENT_LIST_DIR".into(), here.clone());
        variables.insert(
            "CMAKE_SOURCE_DIR".into(),
            self.top.to_string_lossy().into_owned(),
        );
        for (command, arguments) in commands(&String::from_utf8_lossy(&bytes)) {
            let arguments: Vec<String> = arguments
                .iter()
                .flat_map(|argument| argument.expand(&variables))
                .collect();
            let Some((first, rest)) = arguments.split_first() else {
                continue;
            };
            match command.as_str() {
                "project" => {
                    variables.insert("PROJECT_NAME".into(), first.clone());
                    variables.insert("PROJECT_SOURCE_DIR".into(), here.clone());
                    variables
                        .entry("CMAKE_PROJECT_NAME".into())
                        .or_insert_with(|| first.clone());
                }
                "set" => {
                    let end = rest
                        .iter()
                        .position(|a| matches!(a.as_str(), "CACHE" | "PARENT_SCOPE"))
                        .unwrap_or(rest.len());
                    variables.insert(first.clone(), rest[..end].join(";"));
                }
                "add_executable" if valid(first) => {
                    if !rest.iter().any(|a| a == "IMPORTED" || a == "ALIAS") {
                        self.add(dir, first, rest);
                    }
                }
                "target_sources" if self.executables.iter().any(|e| e.name == *first) => {
                    self.add(dir, first, rest);
                }
                // 가져온 남의 프로젝트의 예제·시험은 이 프로젝트의 것이 아니다.
                "add_subdirectory" => {
                    let below = join(dir, first);
                    let vendored = below
                        .strip_prefix(&self.top)
                        .unwrap_or(&below)
                        .iter()
                        .any(|part| part.to_str().is_some_and(crate::run::vendored));
                    if !vendored {
                        self.read(&below, variables.clone());
                    }
                }
                _ => {}
            }
        }
    }

    /// 실행 파일에 소스를 더한다(`if`의 갈래마다 같은 이름으로 적으면 하나로 본다). 소스가 아닌 낱말(`WIN32`,
    /// `PRIVATE`)이 섞여도 그런 이름의 파일은 없다.
    fn add(&mut self, dir: &Path, name: &str, sources: &[String]) {
        let i = match self.executables.iter().position(|e| e.name == name) {
            Some(i) => i,
            None => {
                self.executables.push(Executable {
                    name: name.to_owned(),
                    sources: Vec::new(),
                });
                self.executables.len() - 1
            }
        };
        self.executables[i]
            .sources
            .extend(sources.iter().map(|source| join(dir, source)));
    }
}

/// 셸 명령에 들어가므로 흔한 글자로 된 이름만 받는다(풀지 못한 변수가 든 이름도 여기서 빠진다).
fn valid(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '+'))
}

/// `dir`에서 본 `path`. `..`을 글자로 푼다(열린 파일의 경로와 맞춘다).
fn join(dir: &Path, path: &str) -> PathBuf {
    let mut joined = PathBuf::new();
    for part in dir.join(path).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                joined.pop();
            }
            part => joined.push(part),
        }
    }
    joined
}

struct Argument {
    text: String,
    /// 따옴표나 대괄호로 묶어 목록으로 나뉘지 않는 것.
    quoted: bool,
}

impl Argument {
    /// `${이름}`을 바꾼다. 모르는 변수는 이름으로 쓸 수 없는 글자로 남긴다.
    fn expand(&self, variables: &HashMap<String, String>) -> Vec<String> {
        let mut text = self.text.clone();
        while let Some(start) = text.rfind("${") {
            let Some(end) = text[start..].find('}').map(|end| start + end) else {
                break;
            };
            let value = variables
                .get(&text[start + 2..end])
                .map_or("\0", String::as_str)
                .to_owned();
            text.replace_range(start..=end, &value);
            if text.len() > MAX_TEXT {
                return Vec::new();
            }
        }
        if self.quoted {
            return vec![text];
        }
        text.split(';')
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect()
    }
}

/// CMake 글의 명령들(소문자 이름, 인자). 주석을 빼고, 인자 안의 괄호는 무시한다.
fn commands(text: &str) -> Vec<(String, Vec<Argument>)> {
    let mut found = Vec::new();
    let mut rest = text.trim_start_matches('\u{feff}');
    // 괄호 안이면 그 깊이.
    let mut depth = 0;
    let mut word = String::new();
    while let Some(c) = rest.chars().next() {
        let mut quoted = None;
        if c == '#' {
            rest = match bracket(&rest[1..]) {
                Some((_, after)) => after,
                None => rest.find('\n').map_or("", |end| &rest[end..]),
            };
        } else if depth == 0 {
            rest = &rest[c.len_utf8()..];
            if c == '(' {
                depth = 1;
                found.push((word.to_ascii_lowercase(), Vec::new()));
                word.clear();
            } else if !c.is_whitespace() {
                word.push(c);
            }
        } else if c == '"' {
            let mut value = String::new();
            let mut chars = rest[1..].char_indices();
            let mut end = rest.len();
            while let Some((i, c)) = chars.next() {
                match c {
                    '"' => {
                        end = i + 2;
                        break;
                    }
                    '\\' => value.extend(chars.next().map(|(_, c)| c)),
                    c => value.push(c),
                }
            }
            rest = &rest[end..];
            quoted = Some((value, true));
        } else if let Some((value, after)) = bracket(rest) {
            rest = after;
            quoted = Some((value.to_owned(), true));
        } else if c == '(' || c == ')' || c.is_whitespace() {
            rest = &rest[c.len_utf8()..];
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
        } else {
            let end = rest
                .find(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '"' | '#'))
                .unwrap_or(rest.len());
            quoted = Some((rest[..end].to_owned(), false));
            rest = &rest[end..];
        }
        if let (Some((text, quoted)), Some((_, arguments))) = (quoted, found.last_mut()) {
            arguments.push(Argument { text, quoted });
        }
    }
    found
}

/// `[[글]]`·`[=[글]=]`로 시작하면 그 글과 나머지.
fn bracket(text: &str) -> Option<(&str, &str)> {
    let inner = text.strip_prefix('[')?;
    let equals = inner.len() - inner.trim_start_matches('=').len();
    let body = inner[equals..].strip_prefix('[')?;
    let close = format!("]{}]", "=".repeat(equals));
    let end = body.find(&close)?;
    Some((&body[..end], &body[end + close.len()..]))
}

/// `dir`에서 실행 파일 `name`을 디버그용으로 빌드하는 명령과 빌드 폴더(`dir` 기준). 실행 구성(`cmake -S . -B build`)의
/// 폴더를 함께 쓰되, 최적화해 빌드하게 정해 둔 폴더면 건드리지 않고 그 안의 `debug`에 따로 빌드한다.
pub(crate) fn build_command(dir: &Path, name: &str) -> (String, &'static str) {
    let cached = std::fs::read_to_string(dir.join("build/CMakeCache.txt"))
        .unwrap_or_default()
        .lines()
        .filter(|line| line.starts_with("CMAKE_BUILD_TYPE:"))
        .find_map(|line| Some(line.split_once('=')?.1.trim().to_ascii_lowercase()))
        .unwrap_or_default();
    // 정하지 않으면 한 구성 생성기(Make·Ninja)는 디버그 정보 없이 빌드한다.
    let (build, kind) = match cached.as_str() {
        "" => ("build", " -DCMAKE_BUILD_TYPE=Debug"),
        "release" | "minsizerel" => ("build/debug", " -DCMAKE_BUILD_TYPE=Debug"),
        _ => ("build", ""),
    };
    // 물어 둔 파일이 있으면 CMake가 구성하며 만들 것들을 적는다(File API).
    let query = format!("{build}/.cmake/api/v1/query");
    let command = format!(
        "cmake -E make_directory {query} && cmake -E touch {query}/codemodel-v2 && \
         cmake -S . -B {build}{kind} && cmake --build {build} --config Debug --target {name}"
    );
    (command, build)
}

/// 빌드 폴더에 CMake가 적은(File API) 실행 파일 `name`의 경로.
pub(crate) fn executable(build: &Path, name: &str) -> Option<PathBuf> {
    let reply = build.join(".cmake/api/v1/reply");
    let read = |file: &str| -> Option<Value> {
        serde_json::from_slice(&std::fs::read(reply.join(file)).ok()?).ok()
    };
    // 다시 구성할 때마다 이름에 시각이 든 새 index가 생긴다.
    let index = std::fs::read_dir(&reply)
        .ok()?
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|file| file.starts_with("index-"))
        .max()?;
    let model = read(
        read(&index)?
            .pointer("/reply/codemodel-v2/jsonFile")?
            .as_str()?,
    )?;
    let configurations = model.get("configurations")?.as_array()?;
    let target = configurations
        .iter()
        .find(|c| c["name"] == "Debug")
        .or(configurations.first())?
        .get("targets")?
        .as_array()?
        .iter()
        .find(|target| target["name"] == name)?;
    let target = read(target.get("jsonFile")?.as_str()?)?;
    // 산출물에는 디버그 정보(.pdb) 등도 든다. 경로는 빌드 폴더 기준이거나 절대 경로다.
    let file = target.get("nameOnDisk")?.as_str()?;
    target
        .get("artifacts")?
        .as_array()?
        .iter()
        .filter_map(|artifact| artifact.get("path")?.as_str())
        .find(|path| Path::new(path).file_name().is_some_and(|n| n == file))
        .map(|path| build.join(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("ferrite-cmake-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (file, text) in files {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        root
    }

    #[test]
    fn 파일이_든_실행_파일을_고르고_아니면_모두_준다() {
        let root = temp(
            "targets",
            &[
                (
                    "native/CMakeLists.txt",
                    r#"
# add_executable(주석 main.cpp)
#[[ add_executable(긴주석 main.cpp) ]]
cmake_minimum_required(VERSION 3.20)
project(demo VERSION 1.0 LANGUAGES CXX)
set(SOURCES src/main.cpp "src/빈 칸.cpp")
if(WIN32 AND (NOT MINGW))
  ADD_EXECUTABLE(${PROJECT_NAME} WIN32 ${SOURCES})
else()
  add_executable(${PROJECT_NAME} ${SOURCES} src/unix.cpp) # 같은 이름
endif()
target_sources(demo PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/src/more.cpp)
add_library(core src/core.cpp)
add_executable(demo::cli ALIAS demo)
add_executable(tool IMPORTED)
function(add_sample name)
  add_executable(sample_${name} ${name}.cpp)
endfunction()
add_subdirectory(tests)
add_subdirectory(third_party/lib)
add_subdirectory(missing)
"#,
                ),
                (
                    "native/tests/CMakeLists.txt",
                    "add_executable(core-test core_test.cpp ../src/shared.cpp)\nadd_subdirectory(.)\n",
                ),
                (
                    "native/third_party/lib/CMakeLists.txt",
                    "add_executable(example e.cpp)",
                ),
            ],
        );
        let native = root.join("native");
        let names = |file: &str| {
            let found = project(&root, &native.join(file)).unwrap();
            assert_eq!(found.dir, native);
            found.executables
        };
        for file in [
            "src/main.cpp",
            "src/빈 칸.cpp",
            "src/unix.cpp",
            "src/more.cpp",
        ] {
            assert_eq!(names(file), ["demo"], "{file}");
        }
        for file in ["tests/core_test.cpp", "src/shared.cpp"] {
            assert_eq!(names(file), ["core-test"], "{file}");
        }
        for file in ["src/core.cpp", "include/core.h"] {
            assert_eq!(names(file), ["demo", "core-test"], "{file}");
        }
        assert_eq!(project(&root, &root.join("other/a.c")), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 끊긴_글과_풀_수_없는_글에도_멈추지_않는다() {
        for text in [
            "add_executable(app \"main",
            "add_executable(app [[main",
            "set(A ${A} ${",
            "#[[",
            ")))(",
            "add_executable(app \"a\\",
        ] {
            commands(text);
        }
        let doubled = format!("set(A aaaa)\n{}", "set(A \"${A}${A}\")\n".repeat(64));
        let root = temp("doubled", &[("CMakeLists.txt", &doubled)]);
        assert!(
            project(&root, &root.join("b.c"))
                .unwrap()
                .executables
                .is_empty()
        );
        std::fs::remove_dir_all(&root).unwrap();
        // 자기를 부르는 값은 정할 때 한 번만 풀린다.
        let root = temp(
            "broken",
            &[(
                "CMakeLists.txt",
                "set(A a.c)\nset(A ${A} b.c)\nset(B \"\\${B}\")\nadd_executable(app ${A} ${B})\nadd_executable(${NO}x c.c)",
            )],
        );
        assert_eq!(
            project(&root, &root.join("b.c")).unwrap().executables,
            ["app"]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 최적화해_빌드하는_폴더는_건드리지_않는다() {
        let root = temp("cache", &[("CMakeLists.txt", "")]);
        let (command, build) = build_command(&root, "app");
        assert_eq!(build, "build");
        assert!(
            command.ends_with(
                "&& cmake -S . -B build -DCMAKE_BUILD_TYPE=Debug && cmake --build build --config Debug --target app"
            ),
            "{command}"
        );
        std::fs::create_dir(root.join("build")).unwrap();
        let with = |kind: &str| {
            std::fs::write(
                root.join("build/CMakeCache.txt"),
                format!("CMAKE_BUILD_TYPE:STRING={kind}\n"),
            )
            .unwrap();
            let (command, build) = build_command(&root, "app");
            (build, command.contains("-DCMAKE_BUILD_TYPE=Debug"))
        };
        assert_eq!(with(""), ("build", true));
        assert_eq!(with("RelWithDebInfo"), ("build", false));
        assert_eq!(with("Release"), ("build/debug", true));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
