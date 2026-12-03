//! 실행 구성. 프로젝트 루트의 표지 파일(Cargo.toml, pom.xml 등)을 보고 만드는 구성과, 사용자가
//! `.ferrite/run.toml`에 적는 구성. 명령 줄은 플랫폼 셸(Windows `cmd`, 그 밖에는 사용자 셸)이 실행한다.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;

/// 사용자 구성 파일(프로젝트 루트 기준).
pub const CUSTOM_FILE: &str = ".ferrite/run.toml";

/// 디버그 대기 실행이 여는 포트. 디버그의 "5005 포트에 붙기" 구성이 여기로 붙는다.
pub const JDWP_PORT: u16 = 5005;

/// JVM을 디버거가 붙을 수 있게 띄우는 옵션. 멈추지 않고 뜨며 이 컴퓨터에서만 붙을 수 있다(Java 9 이상).
pub fn jdwp_agent() -> String {
    format!("-agentlib:jdwp=transport=dt_socket,server=y,suspend=n,address={JDWP_PORT}")
}

/// 사용자 구성 파일을 처음 만들 때의 내용.
pub const CUSTOM_TEMPLATE: &str = r#"# Ferrite 실행 구성. [[run]]마다 하나씩 적는다.
#   name    목록에 보일 이름
#   command 셸이 실행할 명령 줄(Windows는 cmd, 그 밖에는 사용자 셸)
#   cwd     작업 폴더(선택). 상대 경로면 프로젝트 루트 기준
#   env     더할 환경 변수(선택)
#   command·cwd·env 값의 ${env:이름}은 앱의 환경 변수로 바꾼다(없으면 빈 글). env에 더한 값을 명령 줄에서
#           쓰려면 셸의 꼴(Windows %이름%, 그 밖에는 $이름)로 적는다
#
# [[run]]
# name = "톰캣으로 실행(JDK 8)"
# command = "mvn tomcat7:run"
# env = { JAVA_HOME = "C:/Program Files/Java/jdk1.8.0_202", PATH = "C:/Program Files/Java/jdk1.8.0_202/bin;${env:PATH}" }
#
# [[run]]
# name = "톰캣 시작"
# command = "startup.bat"
# cwd = "${env:CATALINA_HOME}/bin"

# 저장 시 작업. 저장한 파일이 pattern에 맞으면 command를 창 없이 돌리고 결과를 상태바에 알린다.
#   pattern 프로젝트 루트 기준 글롭. `/`가 없으면 어느 폴더든(`*.scss`)
#   command ${file} ${relativeFile} ${fileDirname} ${fileBasename} ${fileBasenameNoExtension}
#           ${fileExtname} ${workspaceFolder}를 저장한 파일로 바꾼다. 공백이 든 경로는 "${file}"처럼 감싼다
#   cwd·env 실행 구성과 같다
#
# [[on_save]]
# name = "Sass"
# pattern = "src/main/webapp/**/*.scss"
# command = "sass \"${file}\" \"${fileDirname}/${fileBasenameNoExtension}.css\""
"#;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunConfig {
    pub name: String,
    /// 셸이 실행할 명령 줄.
    pub command: String,
    /// 작업 폴더. 상대 경로면 프로젝트 루트 기준, 없으면 루트.
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    /// 더할 환경 변수.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

impl RunConfig {
    /// 이름이 곧 명령 줄인 구성(자동 감지).
    fn command(command: String) -> Self {
        Self {
            name: command.clone(),
            command,
            cwd: None,
            env: BTreeMap::new(),
        }
    }

    pub fn working_directory(&self, root: &Path) -> PathBuf {
        match &self.cwd {
            Some(cwd) => root.join(cwd),
            None => root.to_path_buf(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CustomFile {
    #[serde(default)]
    run: Vec<RunConfig>,
    #[serde(default)]
    on_save: Vec<SaveTask>,
}

/// 저장 시 작업(`[[on_save]]`).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveTask {
    pub name: String,
    /// 프로젝트 루트 기준 글롭. `/`가 없으면 어느 폴더든.
    pub pattern: String,
    /// 셸이 실행할 명령 줄. `${file}` 등을 저장한 파일로 바꾼다.
    pub command: String,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

impl SaveTask {
    /// 저장한 파일이 패턴에 맞는지(프로젝트 밖 파일은 맞지 않는다).
    pub fn matches(&self, root: &Path, path: &Path) -> bool {
        let Ok(relative) = path.strip_prefix(root) else {
            return false;
        };
        let relative: Vec<String> = relative
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        let pattern = if self.pattern.contains('/') {
            self.pattern.trim_start_matches('/').to_owned()
        } else {
            format!("**/{}", self.pattern)
        };
        globset::GlobBuilder::new(&pattern)
            .literal_separator(true)
            .build()
            .is_ok_and(|g| g.compile_matcher().is_match(relative.join("/")))
    }

    /// 저장한 파일로 바꾼 명령 줄(이름은 VS Code의 작업 변수와 같다).
    pub fn command_for(&self, root: &Path, path: &Path) -> String {
        let text = |p: &Path| p.to_string_lossy().into_owned();
        let name = |p: Option<&std::ffi::OsStr>| p.map(|n| n.to_string_lossy().into_owned());
        let relative = path.strip_prefix(root).unwrap_or(path);
        let extension = name(path.extension()).map(|e| format!(".{e}"));
        [
            ("${workspaceFolder}", text(root)),
            ("${relativeFile}", text(relative)),
            (
                "${fileDirname}",
                path.parent().map(text).unwrap_or_default(),
            ),
            (
                "${fileBasenameNoExtension}",
                name(path.file_stem()).unwrap_or_default(),
            ),
            (
                "${fileBasename}",
                name(path.file_name()).unwrap_or_default(),
            ),
            ("${fileExtname}", extension.unwrap_or_default()),
            ("${file}", text(path)),
        ]
        .iter()
        .fold(self.command.clone(), |line, (key, value)| {
            line.replace(key, value)
        })
    }

    pub fn working_directory(&self, root: &Path) -> PathBuf {
        match &self.cwd {
            Some(cwd) => root.join(cwd),
            None => root.to_path_buf(),
        }
    }
}

/// 사용자 구성을 읽는다. 파일이 없으면 빈 목록, 잘못 적었으면 사용자에게 보일 오류.
pub fn load_custom(root: &Path) -> Result<Vec<RunConfig>, String> {
    let text = match std::fs::read_to_string(root.join(CUSTOM_FILE)) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{CUSTOM_FILE}을 읽지 못했습니다: {e}")),
    };
    parse_custom(&text).map(|f| f.run)
}

/// 저장 시 작업을 읽는다. 파일이 없으면 빈 목록, 잘못 적었으면 사용자에게 보일 오류.
pub fn load_on_save(root: &Path) -> Result<Vec<SaveTask>, String> {
    let text = match std::fs::read_to_string(root.join(CUSTOM_FILE)) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{CUSTOM_FILE}을 읽지 못했습니다: {e}")),
    };
    parse_custom(&text).map(|f| f.on_save)
}

/// 환경 변수 값 안의 `${env:이름}`.
static ENV_VAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\{env:([^}]+)\}").unwrap());

/// 값 안의 `${env:이름}`을 `lookup`으로 찾은 값으로 바꾼다(없으면 빈 글). 같은 이름을 앞에 덧붙일 때 쓴다:
/// `PATH = "C:/gradle/bin;${env:PATH}"`. 닫지 않은 `${env:`는 그대로 둔다.
fn expand_env(value: &str, lookup: impl Fn(&str) -> Option<String>) -> String {
    ENV_VAR
        .replace_all(value, |c: &regex::Captures| {
            lookup(&c[1]).unwrap_or_default()
        })
        .into_owned()
}

fn parse_custom(text: &str) -> Result<CustomFile, String> {
    let mut file: CustomFile = toml::from_str(text).map_err(|e| format!("{CUSTOM_FILE}: {e}"))?;
    // 앱의 환경 변수로 펼친다(Windows는 이름의 대소문자를 가리지 않는다: `${env:PATH}`도 `Path`를 찾는다).
    // `command`·`cwd`도 펼친다. 작업 폴더는 셸을 거치지 않아 셸 변수(`%이름%`·`$이름`)를 쓸 수 없다.
    let lookup = |name: &str| std::env::var(name).ok();
    let fields = file
        .run
        .iter_mut()
        .map(|c| (&mut c.command, &mut c.cwd, &mut c.env))
        .chain(
            file.on_save
                .iter_mut()
                .map(|t| (&mut t.command, &mut t.cwd, &mut t.env)),
        );
    for (command, cwd, env) in fields {
        *command = expand_env(command, lookup);
        if let Some(dir) = cwd {
            *dir = PathBuf::from(expand_env(&dir.to_string_lossy(), lookup));
        }
        for value in env.values_mut() {
            *value = expand_env(value, lookup);
        }
    }
    if let Some(bad) = file
        .run
        .iter()
        .find(|c| c.name.trim().is_empty() || c.command.trim().is_empty())
    {
        return Err(format!(
            "{CUSTOM_FILE}: name과 command는 비울 수 없습니다(name = {:?})",
            bad.name
        ));
    }
    if let Some(bad) = file.on_save.iter().find(|t| {
        t.name.trim().is_empty() || t.pattern.trim().is_empty() || t.command.trim().is_empty()
    }) {
        return Err(format!(
            "{CUSTOM_FILE}: on_save의 name·pattern·command는 비울 수 없습니다(name = {:?})",
            bad.name
        ));
    }
    Ok(file)
}

/// 프로젝트 루트의 표지 파일을 보고 구성을 만든다. 한 단계 아래 폴더의 Maven·Go·Python·Node 프로젝트도 본다
/// (`subdir_configs`). 더 깊은 폴더는 사용자 구성의 `cwd`로 적는다.
pub fn detect(root: &Path) -> Vec<RunConfig> {
    let mut configs = detect_in(root, &venv_python(root), None);
    configs.extend(subdir_configs(root));
    configs
}

/// `root` 폴더 하나의 구성(`python`은 그 폴더에서 돌릴 Python). `top`이 있으면 `root`는 그 아래 폴더라
/// composer는 보지 않고, `top`이 같은 도구의 프로젝트면 그 도구는 건너뛴다(다중 모듈 Maven의 모듈, Go 모듈의
/// 하위 패키지, npm·Cargo 작업 공간의 멤버는 루트 구성이 돌린다). Python은 표시 파일이, Gradle은 설정 파일이
/// 있어야 한다.
fn detect_in(root: &Path, python: &str, top: Option<&Path>) -> Vec<RunConfig> {
    let whole = top.is_none();
    let top_has = |name: &str| top.is_some_and(|t| t.join(name).is_file());
    let has = |name: &str| root.join(name).is_file();
    let read = |name: &str| std::fs::read_to_string(root.join(name)).unwrap_or_default();
    let mut commands: Vec<String> = Vec::new();
    // 디버거가 붙을 수 있게 띄우는 실행. 같은 명령의 보통 실행 바로 뒤에 둔다.
    let mut debug_runs: Vec<RunConfig> = Vec::new();

    // Cargo·CMake는 루트가 같은 도구면 하위 폴더를 보지 않는다(작업 공간의 멤버, add_subdirectory로 묶은 폴더).
    if has("Cargo.toml") && !top_has("Cargo.toml") {
        // 실행 파일이 여럿이면 `cargo run`은 어느 것을 돌릴지 몰라 실패한다. 하나라도 작업 공간의 다른 패키지에 있으면
        // 고르지 못할 수 있다(루트가 라이브러리 패키지일 때). 찾지 못했으면(경로 의존으로만 묶인 패키지) 그대로 둔다.
        match crate::cargo::bins(root, None).as_slice() {
            [] => commands.push("cargo run".into()),
            [bin] if bin.dir == root => commands.push("cargo run".into()),
            bins => commands.extend(
                bins.iter()
                    .map(|bin| format!("cargo run {}", bin.select(root))),
            ),
        }
        commands.extend(["cargo test", "cargo build"].map(String::from));
    }
    if has("go.mod") && !top_has("go.mod") {
        commands.extend(["go run .", "go test ./...", "go build ./..."].map(String::from));
    }
    if has("pom.xml") && !top_has("pom.xml") {
        let mvn = wrapper(root, "mvnw", "mvn");
        let pom = read("pom.xml");
        // egov 웹 프로젝트는 대개 tomcat7 플러그인, egov 4.x 이후 Boot 템플릿은 spring-boot 플러그인을 쓴다.
        for (plugin, goal) in [
            ("tomcat7-maven-plugin", "tomcat7:run"),
            ("spring-boot-maven-plugin", "spring-boot:run"),
            ("jetty-maven-plugin", "jetty:run"),
        ] {
            if pom.contains(plugin) {
                commands.push(format!("{mvn} {goal}"));
            }
        }
        let debug_name = |goal: &str| format!("{mvn} {goal} (디버그 {JDWP_PORT})");
        // tomcat7:run은 톰캣을 Maven JVM 안에서 띄우므로 Maven JVM에 옵션을 준다(사용자 MAVEN_OPTS 뒤에).
        if pom.contains("tomcat7-maven-plugin") {
            let opts = std::env::var("MAVEN_OPTS")
                .map(|o| format!("{o} {}", jdwp_agent()))
                .unwrap_or_else(|_| jdwp_agent());
            debug_runs.push(RunConfig {
                name: debug_name("tomcat7:run"),
                command: format!("{mvn} tomcat7:run"),
                cwd: None,
                env: BTreeMap::from([("MAVEN_OPTS".to_owned(), opts)]),
            });
        }
        // spring-boot:run은 앱을 따로 띄우므로 그 JVM에 준다. 쉼표·등호가 있어 인자 전체를 따옴표로 묶는다.
        if pom.contains("spring-boot-maven-plugin") {
            debug_runs.push(RunConfig::command(format!(
                "{mvn} spring-boot:run \"-Dspring-boot.run.jvmArguments={}\"",
                jdwp_agent()
            )));
            if let Some(last) = debug_runs.last_mut() {
                last.name = debug_name("spring-boot:run");
            }
        }
        commands.extend(["package", "test"].map(|goal| format!("{mvn} {goal}")));
    }
    const GRADLE_BUILDS: [&str; 2] = ["build.gradle", "build.gradle.kts"];
    const GRADLE_SETTINGS: [&str; 2] = ["settings.gradle", "settings.gradle.kts"];
    let gradle_files = || GRADLE_BUILDS.into_iter().chain(GRADLE_SETTINGS);
    // 하위 프로젝트로 나눈 빌드(`gradle init`의 꼴)는 루트에 설정 파일만 두고 빌드 파일은 `app/` 등에
    // 둔다. 루트에서 돌린 작업은 그 작업이 있는 하위 프로젝트에서 다 돈다. 하위 폴더는 설정 파일이 있는
    // 따로 선 빌드(화면과 나눈 `backend/`)만 본다. 빌드 파일만 있는 폴더는 대개 어느 빌드의 하위 프로젝트이고,
    // 루트가 Gradle 빌드면 하위 폴더는 그 빌드가 묶는다(하위 프로젝트·포함 빌드).
    let gradle_build = if whole {
        gradle_files().any(&has)
    } else {
        GRADLE_SETTINGS.into_iter().any(&has) && !gradle_files().any(top_has)
    };
    if gradle_build {
        let gradle = wrapper(root, "gradlew", "gradle");
        // 루트와 한 단계 아래 폴더의 빌드 파일.
        let subdirs = std::fs::read_dir(root)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir());
        let script = std::iter::once(root.to_path_buf())
            .chain(subdirs)
            .flat_map(|dir| GRADLE_BUILDS.map(|f| dir.join(f)))
            .filter_map(|path| std::fs::read_to_string(path).ok())
            .collect::<Vec<_>>()
            .join("\n");
        if script.contains("org.springframework.boot") {
            commands.push(format!("{gradle} bootRun"));
        }
        let application = script.contains("'application'")
            || script.contains("\"application\"")
            || script.lines().any(|l| l.trim() == "application");
        if application {
            commands.push(format!("{gradle} run"));
        }
        commands.extend(["build", "test"].map(|task| format!("{gradle} {task}")));
    }
    if has("CMakeLists.txt") && !top_has("CMakeLists.txt") {
        commands.extend(
            [
                "cmake -S . -B build",
                "cmake --build build",
                // 다중 구성 빌드(Visual Studio·Xcode)는 구성을 골라야 테스트를 돌린다. 한 구성 빌드에는 상관없다.
                "ctest --test-dir build -C Debug",
            ]
            .map(String::from),
        );
    }
    if whole || python_project(root) {
        commands.extend(python_commands(root, python));
    }
    if has("package.json") && !top_has("package.json") {
        // 잠금 파일로 패키지 관리자를 고른다(`pnpm run`·`yarn run`·`bun run`도 같은 꼴이다). bun은 1.2부터
        // 글 잠금 파일(`bun.lock`), 그 전에는 바이너리(`bun.lockb`)를 둔다.
        let manager = [
            ("pnpm-lock.yaml", "pnpm"),
            ("yarn.lock", "yarn"),
            ("bun.lock", "bun"),
            ("bun.lockb", "bun"),
        ]
        .into_iter()
        .find(|(lock, _)| has(lock))
        .map_or("npm", |(_, manager)| manager);
        commands.extend(
            npm_scripts(&read("package.json"))
                .into_iter()
                .map(|s| format!("{manager} run {s}")),
        );
    }
    // deno의 작업(`deno.json`·`deno.jsonc`의 tasks). 루트가 deno 프로젝트면 하위 폴더는 보지 않는다(작업 공간).
    let deno = ["deno.json", "deno.jsonc"];
    if let Some(file) = deno.into_iter().find(|f| has(f))
        && !deno.into_iter().any(top_has)
    {
        commands.extend(
            deno_tasks(&read(file))
                .into_iter()
                .map(|t| format!("deno task {t}")),
        );
    }
    if whole && has("composer.json") {
        commands.push("composer install".into());
        commands.extend(
            composer_scripts(&read("composer.json"))
                .into_iter()
                .map(|s| format!("composer run-script {s}")),
        );
        if has("artisan") {
            commands.push("php artisan serve".into());
        }
    }
    let mut configs: Vec<RunConfig> = commands.into_iter().map(RunConfig::command).collect();
    for debug in debug_runs {
        let base = debug
            .command
            .split_whitespace()
            .take(2)
            .collect::<Vec<_>>()
            .join(" ");
        let at = configs
            .iter()
            .position(|c| c.command == base)
            .map_or(configs.len(), |i| i + 1);
        configs.insert(at, debug);
    }
    configs
}

/// 한 폴더의 Python 실행·테스트 명령(`python`은 그 폴더에서 돌릴 Python).
fn python_commands(dir: &Path, python: &str) -> Vec<String> {
    let has = |name: &str| dir.join(name).is_file();
    let mut commands = Vec::new();
    for entry in ["main.py", "app.py"] {
        if has(entry) {
            commands.push(format!("{python} {entry}"));
        }
    }
    if has("manage.py") {
        commands.push(format!("{python} manage.py runserver"));
    }
    let project = python_project(dir);
    let pyproject = std::fs::read_to_string(dir.join("pyproject.toml")).unwrap_or_default();
    if project && (has("pytest.ini") || dir.join("tests").is_dir() || pyproject.contains("pytest"))
    {
        commands.push(format!("{python} -m pytest"));
    }
    commands
}

/// Python 프로젝트 표시 파일이 있는지.
pub(crate) fn python_project(dir: &Path) -> bool {
    ["pyproject.toml", "setup.py", "requirements.txt"]
        .into_iter()
        .any(|name| dir.join(name).is_file())
}

/// 남의 프로젝트를 통째로 가져다 둔 폴더의 흔한 이름. 그 안의 빌드는 이 프로젝트의 빌드가 쓴다.
pub(crate) fn vendored(name: &str) -> bool {
    ["vendor", "third_party", "third-party", "external"].contains(&name)
}

/// 하위 폴더의 프로젝트(Maven·Gradle·Go·Python·Node·deno·Cargo·CMake, `detect_in`, 화면과 나눈 `backend/`, 묶음 폴더 아래의
/// `services/api/` 등). 두 단계 아래까지 보되, 프로젝트인 폴더 아래로는 내려가지 않는다. 그 폴더를 작업 폴더로
/// 돌리고 이름 끝에 루트 기준 경로를 붙인다. Python은 표시 파일(`pyproject.toml` 등)이 있어야 하고(`main.py`만
/// 있는 폴더는 잡음이라 보지 않는다), 그 폴더의 가상 환경, 없으면 루트의 가상 환경(`../.venv/...`), 없으면
/// PATH로 돈다. 숨은 폴더·`node_modules`·가상 환경과 가져온 남의 코드 폴더(`vendored`)는 보지 않는다.
fn subdir_configs(root: &Path) -> Vec<RunConfig> {
    const DEPTH: usize = 2;
    let children = |dir: &Path| {
        let mut dirs: Vec<(String, PathBuf)> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().is_dir())
            .filter_map(|e| Some((e.file_name().into_string().ok()?, e.path())))
            .filter(|(name, path)| {
                !name.starts_with('.')
                    && name != "node_modules"
                    && !vendored(name)
                    && !crate::files::is_venv(path)
            })
            .collect();
        dirs.sort();
        dirs
    };
    let sep = if cfg!(windows) { "\\" } else { "/" };
    let mut configs = Vec::new();
    // (루트 기준 경로 조각, 폴더). 이름 차례로 깊이 먼저 돈다(`api` 다음 `api` 아래, 그다음 `web`).
    let mut stack: Vec<(Vec<String>, PathBuf)> = children(root)
        .into_iter()
        .rev()
        .map(|(name, dir)| (vec![name], dir))
        .collect();
    while let Some((parts, dir)) = stack.pop() {
        let python = match (venv_in(&dir), venv_in(root)) {
            (None, Some(_)) => format!(
                "{}{}",
                format!("..{sep}").repeat(parts.len()),
                venv_python(root)
            ),
            _ => venv_python(&dir),
        };
        let found = detect_in(&dir, &python, Some(root));
        if found.is_empty() {
            if parts.len() < DEPTH {
                for (name, child) in children(&dir).into_iter().rev() {
                    let mut parts = parts.clone();
                    parts.push(name);
                    stack.push((parts, child));
                }
            }
            continue;
        }
        let relative = parts.join("/");
        configs.extend(found.into_iter().map(|config| RunConfig {
            name: format!("{} ({relative})", config.name),
            cwd: Some(PathBuf::from(&relative)),
            ..config
        }));
    }
    configs
}

/// package.json의 스크립트 이름. 같은 이름의 스크립트 앞뒤에 저절로 도는 것(`prebuild`·`postbuild`)은 뺀다
/// (`prepare` 같은 설치 단계는 짝이 없어 남는다).
fn npm_scripts(json: &str) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let Some(scripts) = value.get("scripts").and_then(|s| s.as_object()) else {
        return Vec::new();
    };
    let hook = |name: &str| {
        ["pre", "post"].into_iter().any(|p| {
            name.strip_prefix(p)
                .is_some_and(|base| scripts.contains_key(base))
        })
    };
    scripts.keys().filter(|k| !hook(k)).cloned().collect()
}

/// deno.json(c)의 작업 이름(주석·끝 쉼표가 있어도 읽는다).
fn deno_tasks(json: &str) -> Vec<String> {
    serde_json::from_str::<serde_json::Value>(&crate::jsonc::strip(json))
        .ok()
        .and_then(|v| {
            v.get("tasks")?
                .as_object()
                .map(|t| t.keys().cloned().collect())
        })
        .unwrap_or_default()
}

/// composer.json의 스크립트 이름. 다른 단계 앞뒤에 저절로 도는 것(`pre-`·`post-`)은 뺀다.
fn composer_scripts(json: &str) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    value
        .get("scripts")
        .and_then(|s| s.as_object())
        .map(|scripts| {
            scripts
                .keys()
                .filter(|k| !k.starts_with("pre-") && !k.starts_with("post-"))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// `dir` 바로 아래 가상 환경 폴더의 이름. `.venv`·`venv`를 먼저 보고, 없으면 `pyvenv.cfg`가 있는 다른
/// 폴더(`env`·`.env-3.12` 등, 이름 차례)를 본다. 그 안에 Python이 있어야 한다. 실행 구성과 디버그 대상
/// (`ferrite_dap::adapters::python_for`)·노트북 커널이 같은 가상 환경을 고르도록 함께 쓴다.
pub fn venv_in(dir: &Path) -> Option<String> {
    let has_python = |name: &str| venv_python_of(&dir.join(name)).is_file();
    if let Some(name) = [".venv", "venv"].into_iter().find(|n| has_python(n)) {
        return Some(name.to_owned());
    }
    let mut others: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().join("pyvenv.cfg").is_file())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| has_python(n))
        .collect();
    others.sort();
    others.into_iter().next()
}

/// 가상 환경 폴더 안의 Python(Windows `Scripts\python.exe`, 그 밖 `bin/python`).
pub fn venv_python_of(env: &Path) -> PathBuf {
    if cfg!(windows) {
        env.join("Scripts").join("python.exe")
    } else {
        env.join("bin").join("python")
    }
}

/// 루트의 가상 환경(`venv_in`)의 Python(루트 기준 경로), 없으면 PATH의 Python.
fn venv_python(root: &Path) -> String {
    match venv_in(root) {
        Some(env) if cfg!(windows) => format!("{env}\\Scripts\\python"),
        Some(env) => format!("{env}/bin/python"),
        None => (if cfg!(windows) { "python" } else { "python3" }).to_owned(),
    }
}

/// 프로젝트에 들어 있는 래퍼 스크립트(mvnw, gradlew)가 있으면 그것, 없으면 설치된 도구.
/// Windows는 `cmd`가 작업 폴더의 `.cmd`·`.bat`를 먼저 찾으므로 이름만 쓴다.
fn wrapper(root: &Path, script: &str, tool: &str) -> String {
    if cfg!(windows) {
        if ["cmd", "bat"]
            .iter()
            .any(|ext| root.join(format!("{script}.{ext}")).is_file())
        {
            return script.to_owned();
        }
    } else if root.join(script).is_file() {
        return format!("./{script}");
    }
    tool.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ferrite-run-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (path, text) in files {
            let file = dir.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn names(configs: &[RunConfig]) -> Vec<&str> {
        configs.iter().map(|c| c.name.as_str()).collect()
    }

    #[test]
    fn gradle_init의_하위_프로젝트_빌드도_감지한다() {
        let dir = project(
            "gradle-init",
            &[
                ("settings.gradle.kts", "include(\"app\")"),
                ("app/build.gradle.kts", "plugins {\n    application\n}"),
            ],
        );
        assert_eq!(
            names(&detect(&dir)),
            ["gradle run", "gradle build", "gradle test"]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn egov_maven_프로젝트는_톰캣_실행이_먼저() {
        let pom = "<project><build><plugins><plugin>\
                   <artifactId>tomcat7-maven-plugin</artifactId>\
                   </plugin></plugins></build></project>";
        let dir = project("maven", &[("pom.xml", pom)]);
        assert_eq!(
            names(&detect(&dir)),
            [
                "mvn tomcat7:run",
                "mvn tomcat7:run (디버그 5005)",
                "mvn package",
                "mvn test"
            ]
        );
        let debug = &detect(&dir)[1];
        assert_eq!(debug.command, "mvn tomcat7:run");
        assert!(debug.env["MAVEN_OPTS"].ends_with(&jdwp_agent()));

        // 래퍼가 있으면 래퍼를 쓴다.
        let wrapper = if cfg!(windows) { "mvnw.cmd" } else { "mvnw" };
        std::fs::write(dir.join(wrapper), "").unwrap();
        let expected = if cfg!(windows) { "mvnw" } else { "./mvnw" };
        assert_eq!(detect(&dir)[0].command, format!("{expected} tomcat7:run"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn 여러_종류를_함께_감지한다() {
        let dir = project(
            "mixed",
            &[
                ("Cargo.toml", "[package]"),
                (
                    "build.gradle.kts",
                    "plugins {\n    application\n    id(\"org.springframework.boot\")\n}",
                ),
                ("pyproject.toml", "[tool.pytest.ini_options]"),
                ("main.py", ""),
                (
                    "composer.json",
                    r#"{"scripts": {"test": "phpunit", "post-install-cmd": "x", "lint": "phpcs"}}"#,
                ),
            ],
        );
        let configs = detect(&dir);
        let names = names(&configs);
        assert!(names.starts_with(&["cargo run", "cargo test", "cargo build"]));
        assert!(names.contains(&"gradle bootRun") && names.contains(&"gradle run"));
        let python = if cfg!(windows) { "python" } else { "python3" };
        assert!(names.contains(&format!("{python} main.py").as_str()));
        assert!(names.contains(&format!("{python} -m pytest").as_str()));
        assert!(names.contains(&"composer run-script test"));
        assert!(names.contains(&"composer run-script lint"));
        assert!(!names.iter().any(|n| n.contains("post-install")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn python_구성은_루트의_가상_환경_python으로_돌린다() {
        let (exe, python) = if cfg!(windows) {
            ("Scripts/python.exe", "venv\\Scripts\\python")
        } else {
            ("bin/python", "venv/bin/python")
        };
        let dir = project(
            "venv",
            &[
                ("pyproject.toml", "[tool.pytest.ini_options]"),
                ("manage.py", ""),
                (&format!("venv/{exe}"), ""),
            ],
        );
        let configs = detect(&dir);
        let found = names(&configs);
        assert!(found.contains(&format!("{python} manage.py runserver").as_str()));
        assert!(found.contains(&format!("{python} -m pytest").as_str()));
        // 둘이 있으면 디버그 대상과 같이 `.venv`를 먼저 쓴다.
        let file = dir.join(".venv").join(exe);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "").unwrap();
        let configs = detect(&dir);
        assert!(names(&configs).contains(&format!(".{python} -m pytest").as_str()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pyvenv_cfg가_있는_다른_이름의_폴더도_가상_환경으로_본다() {
        let python = |env: &str| {
            let exe = if cfg!(windows) {
                "Scripts/python.exe"
            } else {
                "bin/python"
            };
            format!("{env}/{exe}")
        };
        let env_python = python("env");
        let older_python = python("zz-old");
        let plain_python = python("tools");
        let dir = project(
            "venv-names",
            &[
                ("env/pyvenv.cfg", "home = /usr/bin"),
                (env_python.as_str(), ""),
                ("zz-old/pyvenv.cfg", ""),
                (older_python.as_str(), ""),
                // pyvenv.cfg가 없는 폴더는 Python이 있어도 가상 환경이 아니다.
                (plain_python.as_str(), ""),
            ],
        );
        assert_eq!(venv_in(&dir).as_deref(), Some("env"));
        let pytest = if cfg!(windows) {
            "env\\Scripts\\python -m pytest"
        } else {
            "env/bin/python -m pytest"
        };
        std::fs::write(dir.join("pytest.ini"), "").unwrap();
        std::fs::write(dir.join("requirements.txt"), "").unwrap();
        assert!(names(&detect(&dir)).contains(&pytest));
        // `.venv`·`venv`는 pyvenv.cfg 없이도 먼저 고른다.
        let file = dir.join(python("venv"));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "").unwrap();
        assert_eq!(venv_in(&dir).as_deref(), Some("venv"));
        // 가상 환경이 없는 폴더.
        assert_eq!(venv_in(&dir.join("tools")), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn 하위_폴더의_python_프로젝트는_그_폴더에서_돌린다() {
        let (exe, sep) = if cfg!(windows) {
            ("Scripts/python.exe", "\\")
        } else {
            ("bin/python", "/")
        };
        let path_python = if cfg!(windows) { "python" } else { "python3" };
        let api_venv = format!("api/.venv/{exe}");
        let root_venv = format!(".venv/{exe}");
        let dir = project(
            "subdir-python",
            &[
                // 루트는 Python 프로젝트가 아니다(웹 화면).
                ("package.json", "{}"),
                ("backend/requirements.txt", ""),
                ("backend/pytest.ini", ""),
                ("backend/manage.py", ""),
                ("api/pyproject.toml", "[tool.pytest.ini_options]"),
                (api_venv.as_str(), ""),
                // Python 프로젝트가 아닌 폴더, 숨은 폴더, node_modules는 보지 않는다.
                ("frontend/main.py", ""),
                (".hidden/requirements.txt", ""),
                (".hidden/pytest.ini", ""),
                ("node_modules/x/requirements.txt", ""),
            ],
        );
        let configs = detect(&dir);
        let backend: Vec<_> = configs
            .iter()
            .filter(|c| c.cwd.as_deref() == Some(Path::new("backend")))
            .map(|c| (c.name.as_str(), c.command.as_str()))
            .collect();
        let runserver = format!("{path_python} manage.py runserver");
        let pytest = format!("{path_python} -m pytest");
        assert_eq!(
            backend,
            [
                (
                    format!("{runserver} (backend)").as_str(),
                    runserver.as_str()
                ),
                (format!("{pytest} (backend)").as_str(), pytest.as_str()),
            ]
        );
        // 그 폴더의 가상 환경. api가 backend보다 이름 차례로 앞이다.
        let api_pytest = format!(
            ".venv{sep}{}{sep}python -m pytest",
            &exe[..exe.find('/').unwrap()]
        );
        let api = configs.iter().find(|c| c.name.ends_with("(api)")).unwrap();
        assert_eq!(api.command, api_pytest);
        assert_eq!(api.cwd.as_deref(), Some(Path::new("api")));
        assert!(
            !configs
                .iter()
                .any(|c| c.name.contains("frontend") || c.name.contains("hidden"))
        );
        // 그 폴더에 가상 환경이 없으면 루트의 가상 환경.
        let file = dir.join(root_venv);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "").unwrap();
        let configs = detect(&dir);
        let backend = configs
            .iter()
            .find(|c| c.name.ends_with("-m pytest (backend)"))
            .unwrap();
        assert_eq!(backend.command, format!("..{sep}{}", api_pytest));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn 하위_폴더의_maven_go_프로젝트는_그_폴더에서_돌린다() {
        let dir = project(
            "subdir-jvm-go",
            &[
                // 화면(루트)과 나눈 egov 백엔드·Go 서버. 루트의 Gradle은 하위 폴더로 내려가지 않는다.
                ("package.json", "{}"),
                ("backend/pom.xml", "<plugin>tomcat7-maven-plugin</plugin>"),
                ("server/go.mod", "module example.com/server\n"),
                ("server/sub/build.gradle", ""),
                ("tool/composer.json", r#"{"scripts": {"lint": "phpcs"}}"#),
            ],
        );
        let configs = detect(&dir);
        let at = |cwd: &str| -> Vec<&str> {
            configs
                .iter()
                .filter(|c| c.cwd.as_deref() == Some(Path::new(cwd)))
                .map(|c| c.name.as_str())
                .collect()
        };
        let debug = format!("mvn tomcat7:run (디버그 {JDWP_PORT}) (backend)");
        assert_eq!(
            at("backend"),
            [
                "mvn tomcat7:run (backend)",
                debug.as_str(),
                "mvn package (backend)",
                "mvn test (backend)",
            ]
        );
        let tomcat = configs.iter().find(|c| c.name == debug).unwrap();
        assert_eq!(tomcat.command, "mvn tomcat7:run");
        assert!(tomcat.env["MAVEN_OPTS"].contains("jdwp"));
        assert_eq!(
            at("server"),
            [
                "go run . (server)",
                "go test ./... (server)",
                "go build ./... (server)"
            ]
        );
        // composer는 하위 폴더에서 보지 않고, 설정 파일 없는 Gradle(`server/sub`)은 Go 프로젝트 아래라 내려가지 않는다.
        assert!(at("tool").is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn 루트와_같은_도구의_하위_폴더는_루트_구성이_돌린다() {
        let dir = project(
            "subdir-modules",
            &[
                // 다중 모듈 Maven의 모듈과 Go 모듈의 하위 패키지.
                ("pom.xml", "<modules><module>core</module></modules>"),
                ("core/pom.xml", ""),
                ("go.mod", "module example.com/app\n"),
                ("cmd/go.mod", "module example.com/app/cmd\n"),
            ],
        );
        let configs = detect(&dir);
        assert!(
            configs.iter().all(|c| c.cwd.is_none()),
            "{:?}",
            names(&configs)
        );
        assert!(names(&configs).contains(&"mvn test"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn package_json의_스크립트를_잠금_파일의_관리자로_돌린다() {
        let scripts = r#"{"scripts": {"dev": "vite", "build": "vite build", "prebuild": "rm -rf dist", "postbuild": "x", "prepare": "husky", "test": "vitest"}}"#;
        let dir = project("npm", &[("package.json", scripts)]);
        // 짝이 있는 앞뒤 단계(prebuild·postbuild)는 빼고, 설치 단계(prepare)는 남긴다.
        assert_eq!(
            names(&detect(&dir)),
            [
                "npm run build",
                "npm run dev",
                "npm run prepare",
                "npm run test"
            ]
        );
        for (lock, run) in [("bun.lockb", "bun run dev"), ("bun.lock", "bun run dev")] {
            std::fs::write(dir.join(lock), "").unwrap();
            assert!(names(&detect(&dir)).contains(&run), "{lock}");
            std::fs::remove_file(dir.join(lock)).unwrap();
        }
        std::fs::write(dir.join("pnpm-lock.yaml"), "").unwrap();
        assert!(names(&detect(&dir)).contains(&"pnpm run dev"));
        std::fs::remove_dir_all(&dir).unwrap();

        // 화면을 나눈 하위 폴더(yarn), 스크립트 없는 package.json, 루트가 Node면 하위 폴더는 보지 않는다.
        let dir = project(
            "npm-subdir",
            &[
                ("pom.xml", ""),
                (
                    "frontend/package.json",
                    r#"{"scripts": {"serve": "vue-cli-service serve"}}"#,
                ),
                ("frontend/yarn.lock", ""),
                ("empty/package.json", "{}"),
            ],
        );
        let configs = detect(&dir);
        let serve = configs
            .iter()
            .find(|c| c.name == "yarn run serve (frontend)")
            .expect("frontend 구성");
        assert_eq!(serve.command, "yarn run serve");
        assert_eq!(serve.cwd.as_deref(), Some(Path::new("frontend")));
        assert!(!configs.iter().any(|c| c.name.contains("(empty)")));
        std::fs::write(dir.join("package.json"), r#"{"workspaces": ["frontend"]}"#).unwrap();
        assert!(!detect(&dir).iter().any(|c| c.name.contains("(frontend)")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn 묶음_폴더_아래의_프로젝트도_두_단계까지_본다() {
        let (exe, sep) = if cfg!(windows) {
            ("Scripts/python.exe", "\\")
        } else {
            ("bin/python", "/")
        };
        let root_venv = format!(".venv/{exe}");
        let dir = project(
            "subdir-deep",
            &[
                (root_venv.as_str(), ""),
                ("services/api/pom.xml", ""),
                // 프로젝트(api) 아래로는 내려가지 않는다.
                ("services/api/tools/requirements.txt", ""),
                ("services/api/tools/pytest.ini", ""),
                ("services/worker/requirements.txt", ""),
                ("services/worker/pytest.ini", ""),
                ("apps/web/package.json", r#"{"scripts": {"dev": "vite"}}"#),
                // 세 단계 아래는 보지 않는다.
                ("a/b/c/go.mod", "module example.com/c\n"),
            ],
        );
        let configs = detect(&dir);
        let found: Vec<(&str, Option<&Path>)> = configs
            .iter()
            .map(|c| (c.name.as_str(), c.cwd.as_deref()))
            .collect();
        let pytest = format!(
            "..{sep}..{sep}.venv{sep}{}{sep}python -m pytest",
            &exe[..exe.find('/').unwrap()]
        );
        let worker = format!("{pytest} (services/worker)");
        assert_eq!(
            found,
            [
                ("npm run dev (apps/web)", Some(Path::new("apps/web"))),
                (
                    "mvn package (services/api)",
                    Some(Path::new("services/api"))
                ),
                ("mvn test (services/api)", Some(Path::new("services/api"))),
                (worker.as_str(), Some(Path::new("services/worker"))),
            ]
        );
        assert_eq!(
            configs[0].working_directory(&dir),
            dir.join("apps/web"),
            "루트 기준 작업 폴더"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn deno_json의_작업을_deno_task로_돌린다() {
        let dir = project(
            "deno",
            &[
                (
                    "deno.jsonc",
                    "{\n  // 개발 서버\n  \"tasks\": {\n    \"dev\": \"deno run -A main.ts\",\n    \"test\": { \"command\": \"deno test\", \"description\": \"시험\" },\n  },\n}\n",
                ),
                ("api/deno.json", r#"{"tasks": {"serve": "deno serve"}}"#),
            ],
        );
        assert_eq!(names(&detect(&dir)), ["deno task dev", "deno task test"]);
        // 루트가 deno가 아니면 하위 폴더의 작업을 그 폴더에서 돌린다.
        std::fs::remove_file(dir.join("deno.jsonc")).unwrap();
        let configs = detect(&dir);
        assert_eq!(names(&configs), ["deno task serve (api)"]);
        assert_eq!(configs[0].cwd.as_deref(), Some(Path::new("api")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn 하위_폴더의_gradle_빌드는_설정_파일이_있을_때만_그_폴더에서_돌린다() {
        let dir = project(
            "subdir-gradle",
            &[
                ("package.json", "{}"),
                // 따로 선 빌드: 설정 파일과 하위 프로젝트(app)의 Boot 플러그인.
                ("backend/settings.gradle", "include 'app'"),
                (
                    "backend/app/build.gradle",
                    "plugins { id 'org.springframework.boot' }",
                ),
                // 설정 파일 없이 빌드 파일만 있는 폴더는 보지 않는다.
                ("lib/build.gradle", ""),
            ],
        );
        let configs = detect(&dir);
        let at = |cwd: &str| -> Vec<&str> {
            configs
                .iter()
                .filter(|c| c.cwd.as_deref() == Some(Path::new(cwd)))
                .map(|c| c.name.as_str())
                .collect()
        };
        assert_eq!(
            at("backend"),
            [
                "gradle bootRun (backend)",
                "gradle build (backend)",
                "gradle test (backend)"
            ]
        );
        assert!(at("lib").is_empty());
        // 루트가 Gradle 빌드면 하위 폴더의 설정 파일(포함 빌드 등)은 루트 구성이 돌린다.
        std::fs::write(dir.join("settings.gradle"), "includeBuild 'backend'").unwrap();
        assert!(detect(&dir).iter().all(|c| c.cwd.is_none()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cargo_실행_파일이_여럿이면_하나씩_고른다() {
        let dir = project(
            "cargo-bins",
            &[
                (
                    "Cargo.toml",
                    "[package]\nname = \"app\"\ndefault-run = \"server\"\n[workspace]\nmembers = [\"tool\"]",
                ),
                ("src/main.rs", ""),
                ("tool/Cargo.toml", "[package]\nname = \"tool\""),
                ("tool/src/main.rs", ""),
            ],
        );
        let runs = || -> Vec<String> {
            detect(&dir)
                .into_iter()
                .map(|c| c.command)
                .filter(|c| c.starts_with("cargo run"))
                .collect()
        };
        // 루트 패키지의 실행 파일이 하나면 예전처럼. 멤버의 것은 `cargo run`이 고르지 않는다.
        assert_eq!(runs(), ["cargo run"]);
        std::fs::create_dir_all(dir.join("src/bin")).unwrap();
        std::fs::write(dir.join("src/bin/server.rs"), "").unwrap();
        assert_eq!(runs(), ["cargo run --bin server", "cargo run --bin app"]);
        // 루트가 라이브러리 패키지면 멤버의 것을 패키지와 함께 고른다.
        std::fs::remove_dir_all(dir.join("src")).unwrap();
        assert_eq!(runs(), ["cargo run -p tool --bin tool"]);
        // 실행 파일을 찾지 못하면 그대로 둔다.
        std::fs::remove_dir_all(dir.join("tool/src")).unwrap();
        assert_eq!(runs(), ["cargo run"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn 하위_폴더의_cargo_cmake_프로젝트는_루트가_같은_도구가_아닐_때_그_폴더에서_돌린다() {
        let dir = project(
            "subdir-cargo-cmake",
            &[
                ("package.json", "{}"),
                ("native/Cargo.toml", "[package]\nname = \"native\""),
                ("engine/CMakeLists.txt", "project(engine)"),
                // 가져온 남의 코드는 보지 않는다.
                ("third_party/zlib/CMakeLists.txt", "project(zlib)"),
                ("vendor/lib/Cargo.toml", "[package]"),
                ("external/CMakeLists.txt", "project(x)"),
            ],
        );
        let configs = detect(&dir);
        let at = |cwd: &str| -> Vec<String> {
            configs
                .iter()
                .filter(|c| c.cwd.as_deref() == Some(Path::new(cwd)))
                .map(|c| c.name.clone())
                .collect()
        };
        assert_eq!(
            at("native"),
            [
                "cargo run (native)",
                "cargo test (native)",
                "cargo build (native)"
            ]
        );
        assert_eq!(at("engine").len(), 3);
        assert!(at("engine")[0].starts_with("cmake -S . -B build"));
        assert!(
            configs.iter().all(|c| c
                .cwd
                .as_deref()
                .is_none_or(|d| d == Path::new("native") || d == Path::new("engine"))),
            "{:?}",
            names(&configs)
        );
        // 루트가 Cargo 작업 공간·CMake 빌드면 하위 폴더는 그 멤버·하위 디렉터리라 보지 않는다.
        std::fs::write(
            dir.join("Cargo.toml"),
            "[workspace]\nmembers = [\"native\"]",
        )
        .unwrap();
        std::fs::write(dir.join("CMakeLists.txt"), "add_subdirectory(engine)").unwrap();
        assert!(detect(&dir).iter().all(|c| c.cwd.is_none()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn 아무것도_없으면_빈_목록() {
        let dir = project("empty", &[("README.md", "")]);
        assert!(detect(&dir).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn 사용자_구성을_읽고_잘못_적으면_알린다() {
        let configs = parse_custom(
            r#"
            [[run]]
            name = "톰캣"
            command = "mvn tomcat7:run"
            cwd = "web"
            env = { JAVA_HOME = "C:/jdk8" }
            "#,
        )
        .unwrap()
        .run;
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].env["JAVA_HOME"], "C:/jdk8");

        // 값의 `${env:이름}`은 앱의 환경 변수로 펼친다(실행 구성·저장 시 작업 모두). 없으면 빈 글.
        let file = parse_custom(
            r#"
            [[run]]
            name = "그레이들"
            command = "gradle test"
            env = { PATH = "C:/gradle/bin;${env:PATH}", HOME_X = "[${env:FERRITE_NO_SUCH_VAR_42}]" }
            [[run]]
            name = "톰캣 홈"
            command = "\"${env:PATH}/startup\" run"
            cwd = "${env:PATH}/bin"
            [[on_save]]
            name = "포맷"
            pattern = "*.java"
            command = "fmt ${env:PATH} ${file}"
            cwd = "${env:FERRITE_NO_SUCH_VAR_42}web"
            env = { P = "${env:PATH}" }
            "#,
        )
        .unwrap();
        let path = std::env::var("PATH").unwrap();
        assert_eq!(file.run[0].env["PATH"], format!("C:/gradle/bin;{path}"));
        assert_eq!(file.run[0].env["HOME_X"], "[]");
        assert_eq!(file.on_save[0].env["P"], path);
        // `command`·`cwd`도 펼친다(`${file}` 등 저장 시 작업의 변수는 그대로 둔다).
        assert_eq!(file.run[1].command, format!("\"{path}/startup\" run"));
        assert_eq!(file.run[1].cwd, Some(PathBuf::from(format!("{path}/bin"))));
        assert_eq!(file.on_save[0].command, format!("fmt {path} ${{file}}"));
        assert_eq!(file.on_save[0].cwd, Some(PathBuf::from("web")));
        assert_eq!(
            expand_env("a${env:X}b${env:Y}c${env:", |n| (n == "X")
                .then(|| "1".to_owned())),
            "a1bc${env:",
            "여럿을 펼치고 닫지 않은 것은 그대로"
        );
        let root = Path::new("project");
        assert_eq!(configs[0].working_directory(root), root.join("web"));

        assert!(
            parse_custom(CUSTOM_TEMPLATE).is_ok_and(|f| f.run.is_empty() && f.on_save.is_empty()),
            "견본은 모두 주석"
        );
        assert!(
            parse_custom("[[run]]\nname = \"a\"").is_err(),
            "command 빠짐"
        );
        assert!(parse_custom("[[run]]\nname = \" \"\ncommand = \"x\"").is_err());
        assert!(
            parse_custom("[[run]]\nname = \"a\"\ncommand = \"x\"\nargs = []").is_err(),
            "모르는 키"
        );
        assert!(load_custom(Path::new("없는-폴더")).unwrap().is_empty());
    }

    #[test]
    fn 저장_시_작업의_패턴과_변수() {
        let file = parse_custom(
            r#"
            [[on_save]]
            name = "Sass"
            pattern = "src/main/webapp/**/*.scss"
            command = "sass \"${file}\" \"${fileDirname}/${fileBasenameNoExtension}.css\""

            [[on_save]]
            name = "prettier"
            pattern = "*.{js,jsp}"
            command = "prettier --write ${relativeFile} # ${fileBasename} ${fileExtname} ${workspaceFolder}"
            cwd = "web"
            "#,
        )
        .unwrap();
        let [sass, prettier] = &file.on_save[..] else {
            panic!("둘이어야 한다");
        };
        let root = Path::new("/p");
        let scss = root.join("src/main/webapp/css/site.scss");
        assert!(sass.matches(root, &scss));
        assert!(
            !sass.matches(root, &root.join("site.scss")),
            "/가 있으면 루트 기준"
        );
        assert!(!sass.matches(Path::new("/other"), &scss), "프로젝트 밖");
        let dir = scss.parent().unwrap().to_string_lossy().into_owned();
        assert_eq!(
            sass.command_for(root, &scss),
            format!("sass \"{}\" \"{dir}/site.css\"", scss.display())
        );
        let jsp = root.join("web/WEB-INF/jsp/list.jsp");
        assert!(prettier.matches(root, &jsp), "/가 없으면 어느 폴더든");
        assert!(!prettier.matches(root, &root.join("a.java")));
        assert_eq!(
            prettier.command_for(root, &jsp),
            format!(
                "prettier --write {} # list.jsp .jsp {}",
                Path::new("web/WEB-INF/jsp/list.jsp").display(),
                root.display()
            )
        );
        assert_eq!(prettier.working_directory(root), root.join("web"));
        assert!(
            parse_custom("[[on_save]]\nname = \"a\"\npattern = \"\"\ncommand = \"x\"").is_err()
        );
        assert!(
            parse_custom("[[on_save]]\nname = \"a\"\ncommand = \"x\"").is_err(),
            "pattern 빠짐"
        );
    }
}
