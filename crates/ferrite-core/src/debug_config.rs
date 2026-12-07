//! 디버그 구성. 사용자가 `.ferrite/debug.toml`에 적는 구성과, 열린 파일을 보고 만드는 구성.
//! 인자 안의 `${file}`(열린 파일), `${fileDirname}`(그 폴더), `${workspaceFolder}`(프로젝트 루트)는
//! 시작할 때 바꾼다. 그 밖의 `${…}`는 어댑터가 바꾸도록 그대로 둔다(php-debug의 `${port}`).

use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::path::Path;

use serde::Deserialize;
use serde_json::{Value, json};

/// 사용자 구성 파일(프로젝트 루트 기준).
pub const CUSTOM_FILE: &str = ".ferrite/debug.toml";

/// 사용자 구성 파일을 처음 만들 때의 내용.
pub const CUSTOM_TEMPLATE: &str = r#"# Ferrite 디버그 구성. [[debug]]마다 하나씩 적는다.
#   name      목록에 보일 이름
#   adapter   디버그 어댑터(debugpy)
#   request   launch(띄우기, 기본) 또는 attach(붙기)
#   arguments 어댑터에 그대로 넘기는 인자. ${file}은 열린 파일, ${fileDirname}은 그 폴더,
#             ${workspaceFolder}는 프로젝트 루트
#   build     시작하기 전에 셸로 돌릴 빌드 명령(선택). 실패하면 시작하지 않는다
#
# [[debug]]
# name = "app.py 디버그"
# adapter = "debugpy"
# arguments = { program = "${workspaceFolder}/app.py", args = ["--port", "8000"], justMyCode = true }
#
# [[debug]]
# name = "서버(Rust)"
# adapter = "codelldb"
# build = "cargo build --bin server"
# arguments = { program = "${workspaceFolder}/target/debug/server", args = [] }

# 목록 밖 어댑터(장비 제조사 디버거 등). [[debug]]의 adapter에 이 name을 쓴다.
#   command  띄울 프로그램(PATH의 이름이나 경로, 상대 경로면 프로젝트 루트 기준)과 args
#   address  TCP로 말하는 어댑터의 주소(IP:포트). command 없이 쓰면 이미 듣는 어댑터에 붙고,
#            command와 함께 쓰면 띄운 뒤 그 주소가 열릴 때까지 기다렸다 붙는다
#   command만 쓰면 표준 입출력으로 말한다. args의 ${workspaceFolder}는 프로젝트 루트로 바꾼다
#
# [[adapter]]
# name = "gdb"
# command = "gdb"
# args = ["--interpreter=dap"]
#
# [[adapter]]
# name = "제조사 디버거"
# command = "C:/vendor/dap-server.exe"
# args = ["--port", "4711"]
# address = "127.0.0.1:4711"
"#;

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DebugConfig {
    pub name: String,
    pub adapter: String,
    #[serde(default = "default_request")]
    pub request: String,
    #[serde(default = "empty_object")]
    pub arguments: Value,
    /// 시작하기 전에 셸로 돌릴 빌드 명령. 실패하면 시작하지 않는다.
    #[serde(default)]
    pub build: Option<String>,
}

fn default_request() -> String {
    "launch".into()
}

fn empty_object() -> Value {
    json!({})
}

impl DebugConfig {
    pub fn attach(&self) -> bool {
        self.request == "attach"
    }

    /// 변수를 바꾼 인자. 열린 파일이 없는데 `${file}`을 쓰면 오류.
    pub fn resolved_arguments(&self, root: &Path, file: Option<&Path>) -> Result<Value, String> {
        resolve(&self.arguments, root, file)
    }
}

/// `program`에 적으면 빌드(`build`)한 뒤 cargo가 알린 실행 파일로 바뀐다. 어디에 생기는지 미리 알지 못한다: 빌드 폴더는
/// `CARGO_TARGET_DIR`과 여러 곳의 `.cargo/config.toml`(`target-dir`, `target`)이 바꾸고, 테스트는 이름에 해시가 든다.
pub const BUILT_PROGRAM: &str = "${cargoExecutable}";
/// `program`에 `${cmakeExecutable:빌드 폴더:대상}`으로 적으면 빌드한 뒤 CMake가 그 빌드 폴더에 적어 둔 실행 파일로 바뀐다.
/// 어디에 생기는지는 생성기(`Debug/` 아래인지)와 프로젝트의 설정(`RUNTIME_OUTPUT_DIRECTORY`, 이름)이 정한다.
const CMAKE_PROGRAM: &str = "${cmakeExecutable:";
/// `program`에 `${ctestCommand:테스트 이름}`으로 적으면 빌드한 뒤 그 테스트를 CTest가 돌리는 명령(실행 파일, 인자,
/// 작업 폴더, 환경 변수)으로 바뀐다. 빌드 명령 끝에 `ctest --show-only=json-v1`을 붙여 그 출력에서 읽는다.
pub(crate) const CTEST_PROGRAM: &str = "${ctestCommand:";
/// cargo가 빌드한 것을 JSON으로 알리게 하는 옵션(오류와 경고는 글로).
pub(crate) const BUILD_MESSAGES: &str = "--message-format=json-render-diagnostics";

/// 빌드한 뒤 `BUILT_PROGRAM`(빌드 출력으로), `CMAKE_PROGRAM`, `CTEST_PROGRAM`을 바꾼다.
pub fn use_built_program(arguments: &mut Value, output: &str) -> Result<(), String> {
    if let Some(name) = arguments["program"]
        .as_str()
        .and_then(|text| text.strip_prefix(CTEST_PROGRAM)?.strip_suffix('}'))
        .map(str::to_owned)
    {
        let test = ctest_test(output, &name)
            .ok_or_else(|| format!("CTest가 {name} 테스트의 명령을 알리지 않았습니다"))?;
        let command: Vec<&str> = test["command"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let (program, args) = command
            .split_first()
            .ok_or_else(|| format!("{name} 테스트에 명령이 없습니다"))?;
        arguments["program"] = (*program).into();
        arguments["args"] = args.to_vec().into();
        let property = |key: &str| {
            test["properties"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|p| p["name"] == key)
                .map(|p| p["value"].clone())
        };
        if let Some(cwd) = property("WORKING_DIRECTORY") {
            arguments["cwd"] = cwd;
        }
        // `ENVIRONMENT`는 `이름=값`의 목록이다.
        let env: serde_json::Map<String, Value> = property("ENVIRONMENT")
            .as_ref()
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| item.as_str()?.split_once('='))
            .map(|(key, value)| (key.to_owned(), value.into()))
            .collect();
        if !env.is_empty() {
            arguments["env"] = env.into();
        }
        return Ok(());
    }
    let Some(program) = arguments.get_mut("program") else {
        return Ok(());
    };
    let built = if *program == BUILT_PROGRAM {
        crate::test_report::built_executable(output)
            .ok_or("cargo가 빌드한 실행 파일을 알리지 않았습니다")?
    } else if let Some((build, name)) = program
        .as_str()
        .and_then(|text| text.strip_prefix(CMAKE_PROGRAM)?.strip_suffix('}'))
        .and_then(|text| text.rsplit_once(':'))
    {
        crate::cmake::executable(Path::new(build), name)
            .ok_or_else(|| {
                format!("CMake가 {name}의 자리를 알리지 않았습니다(CMake 3.14 이상이 필요합니다)")
            })?
            .to_string_lossy()
            .into_owned()
    } else {
        return Ok(());
    };
    *program = Value::String(built);
    Ok(())
}

/// 빌드 출력에 든 `ctest --show-only=json-v1`의 답에서 이름이 `name`인 테스트. 그 앞에는 빌드 로그가 있다.
fn ctest_test(output: &str, name: &str) -> Option<Value> {
    output
        .match_indices('{')
        .filter(|(at, _)| *at == 0 || output[..*at].ends_with('\n'))
        .filter_map(|(at, _)| {
            let mut values = serde_json::Deserializer::from_str(&output[at..]).into_iter::<Value>();
            values.next()?.ok()
        })
        .filter(|info| info["kind"] == "ctestInfo")
        .flat_map(|info| info["tests"].as_array().cloned().unwrap_or_default())
        .find(|test| test["name"] == name)
}

fn resolve(value: &Value, root: &Path, file: Option<&Path>) -> Result<Value, String> {
    Ok(match value {
        Value::String(text) => {
            let mut text = text.replace("${workspaceFolder}", &root.to_string_lossy());
            if text.contains("${file}") || text.contains("${fileDirname}") {
                let file = file.ok_or("${file}을 쓰는 구성은 파일을 연 상태에서 시작하세요")?;
                let dir = file.parent().unwrap_or(root);
                text = text
                    .replace("${fileDirname}", &dir.to_string_lossy())
                    .replace("${file}", &file.to_string_lossy());
            }
            Value::String(text)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| resolve(v, root, file))
                .collect::<Result<_, _>>()?,
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| Ok((k.clone(), resolve(v, root, file)?)))
                .collect::<Result<_, String>>()?,
        ),
        other => other.clone(),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CustomFile {
    #[serde(default)]
    debug: Vec<DebugConfig>,
    #[serde(default)]
    adapter: Vec<CustomAdapter>,
}

/// 사용자가 적은 디버그 어댑터(`[[adapter]]`).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomAdapter {
    pub name: String,
    /// 띄울 프로그램. 없으면 `address`에 붙기만 한다.
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    /// TCP로 말하는 어댑터의 주소(`IP:포트`).
    #[serde(default)]
    pub address: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

impl CustomAdapter {
    /// 읽은 TCP 주소(없으면 표준 입출력).
    pub fn socket(&self) -> Result<Option<SocketAddr>, String> {
        self.address
            .as_deref()
            .map(|a| {
                a.trim().parse().map_err(|_| {
                    format!(
                        "{CUSTOM_FILE}: address는 IP:포트입니다(예: 127.0.0.1:4711): {a} ({:?})",
                        self.name
                    )
                })
            })
            .transpose()
    }

    /// `${workspaceFolder}`를 바꾼 인자.
    pub fn resolved_args(&self, root: &Path) -> Vec<String> {
        self.args
            .iter()
            .map(|a| a.replace("${workspaceFolder}", &root.to_string_lossy()))
            .collect()
    }
}

/// 사용자가 적은 디버그 어댑터를 읽는다. 파일이 없으면 빈 목록.
pub fn load_adapters(root: &Path) -> Result<Vec<CustomAdapter>, String> {
    let text = match std::fs::read_to_string(root.join(CUSTOM_FILE)) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{CUSTOM_FILE}을 읽지 못했습니다: {e}")),
    };
    parse_custom(&text).map(|f| f.adapter)
}

/// 사용자 구성을 읽는다. 파일이 없으면 빈 목록, 잘못 적었으면 사용자에게 보일 오류.
pub fn load_custom(root: &Path) -> Result<Vec<DebugConfig>, String> {
    let text = match std::fs::read_to_string(root.join(CUSTOM_FILE)) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{CUSTOM_FILE}을 읽지 못했습니다: {e}")),
    };
    parse_custom(&text).map(|f| f.debug)
}

fn parse_custom(text: &str) -> Result<CustomFile, String> {
    let file: CustomFile = toml::from_str(text).map_err(|e| format!("{CUSTOM_FILE}: {e}"))?;
    for config in &file.debug {
        if config.name.trim().is_empty() || config.adapter.trim().is_empty() {
            return Err(format!("{CUSTOM_FILE}: name과 adapter는 비울 수 없습니다"));
        }
        if !matches!(config.request.as_str(), "launch" | "attach") {
            return Err(format!(
                "{CUSTOM_FILE}: request는 launch 또는 attach입니다({:?})",
                config.name
            ));
        }
        if !config.arguments.is_object() {
            return Err(format!(
                "{CUSTOM_FILE}: arguments는 표여야 합니다({:?})",
                config.name
            ));
        }
    }
    for adapter in &file.adapter {
        if adapter.name.trim().is_empty() {
            return Err(format!("{CUSTOM_FILE}: adapter의 name은 비울 수 없습니다"));
        }
        if adapter
            .command
            .as_deref()
            .is_none_or(|c| c.trim().is_empty())
            && adapter.address.is_none()
        {
            return Err(format!(
                "{CUSTOM_FILE}: adapter에는 command나 address가 있어야 합니다({:?})",
                adapter.name
            ));
        }
        adapter.socket()?;
    }
    Ok(file)
}

/// 열린 파일(과 프로젝트 루트)로 만드는 구성.
pub fn detect(file: Option<&Path>, root: &Path) -> Vec<DebugConfig> {
    let extension = file
        .and_then(Path::extension)
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let config = |name: String, adapter: &str, arguments: Value| DebugConfig {
        name,
        adapter: adapter.into(),
        request: default_request(),
        arguments,
        build: None,
    };
    // 파일이 든 하위 프로젝트(파일 폴더부터 루트 아래까지 올라가며 표시 파일이 있는 첫 폴더, 없으면 루트).
    // 실행 구성(`run::subdir_configs`)이 그 폴더를 작업 폴더로 돌리므로 디버그도 같은 폴더(상대 경로·설정
    // 파일·그 폴더의 가상 환경)로 띄운다.
    let project_dir = |is_project: &dyn Fn(&Path) -> bool| {
        file.and_then(Path::parent)
            .into_iter()
            .flat_map(Path::ancestors)
            .take_while(|dir| *dir != root && dir.starts_with(root))
            .find(|dir| is_project(dir))
            .map_or_else(
                || workspace_path(root, root),
                |dir| workspace_path(root, dir),
            )
    };
    match extension.as_deref() {
        Some("py") => vec![config(
            "Python: 현재 파일".into(),
            "debugpy",
            json!({
                "program": "${file}",
                "cwd": project_dir(&crate::run::python_project),
                "console": "internalConsole",
                "justMyCode": true,
            }),
        )],
        // cargo로 실행 파일을 빌드한 뒤 띄운다. 실행 구성(`cargo run`)과 같은 폴더에서 빌드하고 띄운다: 작업 공간의
        // 폴더(`.cargo/config.toml`·`rust-toolchain.toml`을 거기서부터 찾는다), 그것이 연 폴더 위에 있으면 연 폴더.
        Some("rs") => crate::cargo::bins(root, file)
            .into_iter()
            .map(|bin| {
                let base = if bin.workspace.starts_with(root) {
                    bin.workspace.as_path()
                } else {
                    root
                };
                let enter = enter(root, base);
                DebugConfig {
                    build: Some(format!(
                        "{enter}cargo build {} {BUILD_MESSAGES}",
                        bin.select(base)
                    )),
                    ..config(
                        format!("Rust: {} (cargo build 후)", bin.name),
                        "codelldb",
                        json!({
                            "program": BUILT_PROGRAM,
                            "args": [],
                            "cwd": workspace_path(root, base),
                            "sourceLanguages": ["rust"],
                        }),
                    )
                }
            })
            .collect(),
        // CMake로 실행 파일을 빌드한 뒤 띄운다. 작업 폴더는 실행 구성과 같이 프로젝트 폴더다.
        Some("c" | "cc" | "cpp" | "cxx" | "h" | "hh" | "hpp" | "hxx") => file
            .and_then(|file| crate::cmake::project(root, file))
            .into_iter()
            .flat_map(|project| {
                let cwd = workspace_path(root, &project.dir);
                let enter = enter(root, &project.dir);
                project.executables.into_iter().map(move |name| {
                    let (build, folder) = crate::cmake::build_command(&project.dir, &name);
                    // 프리셋의 빌드 폴더는 프로젝트 밖의 절대 경로일 수 있다.
                    let folder = if Path::new(&folder).is_absolute() {
                        folder
                    } else {
                        format!("{cwd}/{folder}")
                    };
                    DebugConfig {
                        build: Some(format!("{enter}{build}")),
                        ..config(
                            format!("C/C++: {name} (cmake 빌드 후)"),
                            "codelldb",
                            json!({
                                "program": format!("{CMAKE_PROGRAM}{folder}:{name}}}"),
                                "args": [],
                                "cwd": cwd,
                            }),
                        )
                    }
                })
            })
            .collect(),
        // java-debug(jdt.ls 번들): 메인 클래스·클래스패스는 시작할 때 jdt.ls에 묻는다. 톰캣·Boot는 실행의
        // "디버그 5005"로 띄운 뒤 붙는다.
        Some("java") => vec![
            config(
                "Java: 현재 파일(main)".into(),
                "java-debug",
                json!({
                    // Maven·Gradle 프로젝트와, 빌드 도구 없이 `.project`·`.classpath`만 둔 Eclipse 프로젝트
                    // (egov 프로젝트에 흔하다).
                    "cwd": project_dir(&|dir| {
                        ["pom.xml", "build.gradle", "build.gradle.kts", ".project"]
                            .iter()
                            .any(|name| dir.join(name).is_file())
                    }),
                    "console": "internalConsole",
                }),
            ),
            DebugConfig {
                request: "attach".into(),
                ..config(
                    format!(
                        "Java: {} 포트에 붙기(실행의 \"디버그 {}\")",
                        crate::run::JDWP_PORT,
                        crate::run::JDWP_PORT
                    ),
                    "java-debug",
                    json!({ "hostName": "localhost", "port": crate::run::JDWP_PORT }),
                )
            },
        ],
        // delve가 그 폴더의 패키지를 디버그용으로 빌드해 띄운다.
        Some("go") => vec![config(
            "Go: 현재 패키지".into(),
            "delve",
            json!({ "mode": "debug", "program": "${fileDirname}" }),
        )],
        // php-debug가 빈 포트로 Xdebug를 기다리고, 그 포트(${port})를 PHP에 알려 띄운다.
        Some("php") => vec![config(
            "PHP: 현재 파일(Xdebug)".into(),
            "php-debug",
            json!({
                "program": "${file}",
                "cwd": "${fileDirname}",
                "port": 0,
                "runtimeArgs": ["-dxdebug.start_with_request=yes"],
                "env": { "XDEBUG_MODE": "debug,develop", "XDEBUG_CONFIG": "client_port=${port}" },
            }),
        )],
        // js-debug가 브라우저를 띄우거나 이미 뜬 브라우저에 붙어, 화면 URL의 스크립트를 webapp 폴더의
        // 파일과 맞춘다. JSP의 인라인 스크립트는 디버그 창의 "화면 스크립트"로 연다.
        Some("js" | "mjs" | "jsx" | "ts" | "tsx" | "html" | "htm" | "jsp") => {
            let project = file.map_or(root, |file| crate::web::web_project(root, file));
            browser_configs(root, project)
        }
        _ => Vec::new(),
    }
}

/// 빌드 명령을 `dir`에서 돌리게 앞에 붙일 것(명령은 `root`에서 돈다).
fn enter(root: &Path, dir: &Path) -> String {
    match dir.strip_prefix(root) {
        Ok(dir) if !dir.as_os_str().is_empty() => {
            format!("cd \"{}\" && ", dir.to_string_lossy().replace('\\', "/"))
        }
        _ => String::new(),
    }
}

/// 구성에 적을 폴더: `${workspaceFolder}` 기준 경로(`/`로 잇는다).
fn workspace_path(root: &Path, dir: &Path) -> String {
    match dir.strip_prefix(root) {
        Ok(relative) if !relative.as_os_str().is_empty() => format!(
            "${{workspaceFolder}}/{}",
            relative.to_string_lossy().replace('\\', "/")
        ),
        _ => "${workspaceFolder}".to_owned(),
    }
}

/// 브라우저 디버그 구성: 띄우기(따로 둔 프로필)와 9222 포트로 연 브라우저에 붙기. 주소는 [`base_url`],
/// 스크립트는 webapp 폴더(`src/main/webapp`·`WebContent`·`web`, 없으면 루트)의 파일과 맞춘다. 주소에
/// 컨텍스트 경로(`/app`)가 있으면 그 아래 URL을 webapp 폴더로 맞춘다. `project`는 열린 파일의 웹 프로젝트
/// (`web::web_project`, 하위 폴더일 수 있다)로, 주소와 webpack 폴더는 거기서 먼저 찾고 없으면 루트에서 찾는다.
fn browser_configs(root: &Path, project: &Path) -> Vec<DebugConfig> {
    let url = base_url(project)
        .or_else(|| base_url(root))
        .unwrap_or_else(|| "http://localhost:8080".into());
    let web_root = crate::web::web_dir(project).map_or_else(
        || workspace_path(root, project),
        |dir| workspace_path(root, &project.join(dir)),
    );
    let path = url.split_once("://").map_or(url.as_str(), |(_, rest)| rest);
    let context = path
        .find('/')
        .and_then(|i| path[i + 1..].split('/').next())
        .filter(|segment| !segment.is_empty());
    let (kind, name) = browser();
    let mut common = json!({ "type": kind, "webRoot": web_root });
    if let Some(context) = context {
        common["pathMapping"] = json!({ format!("/{context}/"): format!("{web_root}/") });
    }
    // webpack의 소스 맵(`webpack:///./src/…`, `webpack://이름/./src/…`)은 webpack을 돌린 폴더(설정 파일이 있는
    // 폴더, 없으면 그 웹 프로젝트 폴더) 기준이다. js-debug의 기본값은 그것을 webRoot 아래로 풀어, webRoot가 그 폴더가
    // 아니면 원래 파일을 찾지 못한다(중단점이 걸리지 않는다). 기본값(js-debug 1.140.0)과 같은 항목을 그 폴더
    // 기준으로 둔다. 상대 경로의 맵(tsc·Vite)은 js-debug가 번들의 로컬 파일 기준으로 풀어 이것이 없어도 된다.
    let webpack = [project, root]
        .into_iter()
        .find_map(|base| webpack_dir(root, base).map(|dir| base.join(dir)))
        .map_or_else(
            || workspace_path(root, project),
            |dir| workspace_path(root, &dir),
        );
    if webpack != web_root {
        common["sourceMapPathOverrides"] = json!({
            "webpack:///./~/*": format!("{webpack}/node_modules/*"),
            "webpack:////*": "/*",
            "webpack://@?:*/?:*/*": format!("{webpack}/*"),
            "webpack://?:*/*": format!("{webpack}/*"),
            "webpack:///([a-z]):/(.+)": "$1:/$2",
            "meteor://\u{1F4BB}app/*": format!("{webpack}/*"),
            "turbopack://[project]/*": "${workspaceFolder}/*",
            "turbopack:///[project]/*": "${workspaceFolder}/*",
        });
    }
    let mut launch = common.clone();
    launch["url"] = json!(url);
    let mut attach = common;
    attach["port"] = json!(9222);
    attach["urlFilter"] = json!(format!("{url}*"));
    let config = |name: String, request: &str, arguments: Value| DebugConfig {
        name,
        adapter: "js-debug".into(),
        request: request.into(),
        arguments,
        build: None,
    };
    vec![
        config(format!("브라우저: {name}로 {url} 열기"), "launch", launch),
        config(
            format!("브라우저: 9222 포트로 연 {name}에 붙기(--remote-debugging-port=9222)"),
            "attach",
            attach,
        ),
    ]
}

/// 웹 프로젝트 `project`(`root`나 그 아래)가 webpack을 돌리는 폴더: 가장 얕은 `webpack.config.*`(js·cjs·mjs·ts)가
/// 있는 폴더의 `project` 기준 경로(`/`로 잇고, `project`면 빈 글). 같은 깊이면 이름 차례로 앞의 것. 의존성 폴더와,
/// 제 화면 폴더를 둔 다른 웹 프로젝트의 것은 보지 않는다.
fn webpack_dir(root: &Path, project: &Path) -> Option<String> {
    let mut found: Vec<Vec<String>> = Vec::new();
    crate::files::walk(project, 4, &mut |path, is_dir| {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if !is_dir
            && name.starts_with("webpack.config.")
            && crate::web::web_project(root, path) == project
            && let Some(dir) = path.parent().and_then(|dir| dir.strip_prefix(project).ok())
        {
            found.push(
                dir.components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect(),
            );
        }
        true
    });
    found
        .into_iter()
        .min_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)))
        .map(|parts| parts.join("/"))
}

/// 화면 주소: HTTP 요청의 환경 파일(루트나 `http/`의 `http-client.env.json`)에서 `dev`(없으면 첫) 환경의
/// `baseUrl`.
fn base_url(root: &Path) -> Option<String> {
    ["http-client.env.json", "http/http-client.env.json"]
        .iter()
        .find_map(|name| {
            let text = std::fs::read_to_string(root.join(name)).ok()?;
            let envs: serde_json::Map<String, Value> =
                serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
            let env = envs.get("dev").or_else(|| envs.values().next())?;
            let url = env.get("baseUrl")?.as_str()?.trim_end_matches('/');
            (!url.is_empty()).then(|| url.to_owned())
        })
}

/// js-debug의 브라우저 종류와 이름. Chrome이 있으면 Chrome, 없고 Edge가 있으면(Windows·macOS) Edge.
/// Linux는 Chrome으로 둔다(js-debug가 Chrome·Chromium을 찾는다).
fn browser() -> (&'static str, &'static str) {
    let env = |key: &str| std::env::var_os(key).map(std::path::PathBuf::from);
    let (chrome, edge) = if cfg!(windows) {
        (
            ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
                .iter()
                .filter_map(|key| env(key))
                .any(|dir| dir.join("Google/Chrome/Application/chrome.exe").exists()),
            env("ProgramFiles(x86)")
                .is_some_and(|dir| dir.join("Microsoft/Edge/Application/msedge.exe").exists()),
        )
    } else if cfg!(target_os = "macos") {
        (
            Path::new("/Applications/Google Chrome.app").exists(),
            Path::new("/Applications/Microsoft Edge.app").exists(),
        )
    } else {
        (true, false)
    };
    if !chrome && edge {
        ("pwa-msedge", "Edge")
    } else {
        ("pwa-chrome", "Chrome")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 열린_파이썬_파일로_구성을_만들고_변수를_바꾼다() {
        let file = Path::new("/p/src/main.py");
        let configs = detect(Some(file), Path::new("/p"));
        assert_eq!(configs.len(), 1);
        let arguments = configs[0]
            .resolved_arguments(Path::new("/p"), Some(file))
            .unwrap();
        assert_eq!(arguments["program"], json!(file.to_string_lossy()));
        assert_eq!(arguments["cwd"], "/p");
        assert_eq!(arguments["justMyCode"], true);
        assert!(detect(Some(Path::new("a.txt")), Path::new("/p")).is_empty());
        assert!(detect(None, Path::new("/p")).is_empty());
        assert!(
            configs[0]
                .resolved_arguments(Path::new("/p"), None)
                .is_err(),
            "열린 파일 없이 ${{file}}"
        );
    }

    #[test]
    fn 하위_폴더_프로젝트의_파일은_그_폴더를_작업_폴더로_띄운다() {
        let root =
            std::env::temp_dir().join(format!("ferrite-debug-subdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for file in [
            "backend/requirements.txt",
            "services/api/pom.xml",
            "legacy/web/.project",
            "tools/x.txt",
        ] {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        let cwd = |file: &str| {
            let file = root.join(file);
            let config = &detect(Some(&file), &root)[0];
            config.resolved_arguments(&root, Some(&file)).unwrap()["cwd"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let under = |dir: &str| format!("{}/{dir}", root.to_string_lossy());
        // 파일 폴더에서 올라가며 표시 파일이 있는 첫 폴더.
        assert_eq!(cwd("backend/app/main.py"), under("backend"));
        assert_eq!(
            cwd("services/api/src/main/java/com/example/Main.java"),
            under("services/api")
        );
        assert_eq!(
            cwd("legacy/web/src/egovframework/Main.java"),
            under("legacy/web"),
            "Eclipse 프로젝트(.project)"
        );
        // 표시 파일이 없거나(tools) 다른 언어의 것뿐이면 루트.
        let root_text = root.to_string_lossy().into_owned();
        assert_eq!(cwd("tools/run.py"), root_text);
        assert_eq!(cwd("services/api/scripts/gen.py"), root_text);
        assert_eq!(cwd("main.py"), root_text);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rust_go_php_파일로_구성을_만든다() {
        let root =
            std::env::temp_dir().join(format!("ferrite-debug-detect-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        // 띄울 실행 파일이 없으면 Rust 구성은 만들지 않는다.
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "").unwrap();
        std::fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
        assert!(detect(Some(&root.join("src/main.rs")), &root).is_empty());
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"my-app\"\n").unwrap();
        let rust = &detect(Some(&root.join("src/main.rs")), &root)[0];
        assert_eq!(rust.adapter, "codelldb");
        assert_eq!(
            rust.build.as_deref(),
            Some("cargo build --bin my-app --message-format=json-render-diagnostics")
        );
        // 실행 파일은 빌드한 뒤 cargo가 알린 것으로 바꾼다.
        assert_eq!(
            rust.resolved_arguments(&root, None).unwrap()["program"],
            BUILT_PROGRAM
        );

        let main_go = root.join("cmd").join("main.go");
        let go = &detect(Some(&main_go), &root)[0];
        let arguments = go.resolved_arguments(&root, Some(&main_go)).unwrap();
        assert_eq!(
            arguments["program"],
            json!(root.join("cmd").to_string_lossy())
        );
        assert_eq!(arguments["mode"], "debug");

        let java = detect(Some(&root.join("src/Main.java")), &root);
        assert_eq!(java.len(), 2);
        assert!(!java[0].attach() && java[1].attach());
        assert_eq!(java[1].arguments["port"], 5005);

        let php = &detect(Some(&root.join("index.php")), &root)[0];
        let arguments = php
            .resolved_arguments(&root, Some(&root.join("index.php")))
            .unwrap();
        assert_eq!(
            arguments["env"]["XDEBUG_CONFIG"], "client_port=${port}",
            "어댑터가 바꿀 변수는 그대로 둔다"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 작업_공간과_하위_폴더의_rust는_그_폴더에서_빌드해_띄운다() {
        let root = std::env::temp_dir().join(format!("ferrite-debug-rust-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (file, text) in [
            ("package.json", "{}"),
            (
                "my native/Cargo.toml",
                "[workspace]\nmembers = [\"crates/*\"]\n",
            ),
            (
                "my native/crates/cli/Cargo.toml",
                "[package]\nname = \"cli\"\n",
            ),
            ("my native/crates/cli/src/main.rs", ""),
            (
                "my native/crates/core/Cargo.toml",
                "[package]\nname = \"core\"\n",
            ),
            ("my native/crates/core/src/lib.rs", ""),
            ("tool/Cargo.toml", "[package]\nname = \"tool\"\n"),
            ("tool/src/main.rs", ""),
        ] {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let made = |root: &Path, file: &str| {
            let configs = detect(Some(&root.join(file)), root);
            assert_eq!(configs.len(), 1, "{file}");
            let arguments = configs[0].resolved_arguments(root, None).unwrap();
            let build = configs[0].build.as_deref().unwrap();
            (
                build
                    .strip_suffix(BUILD_MESSAGES)
                    .unwrap()
                    .trim()
                    .to_owned(),
                Path::new(arguments["cwd"].as_str().unwrap()).to_path_buf(),
            )
        };
        let native = root.join("my native");
        // 실행 파일의 소스도, 라이브러리의 파일도 작업 공간의 실행 파일로.
        for file in ["crates/cli/src/main.rs", "crates/core/src/lib.rs"] {
            assert_eq!(
                made(&root, &format!("my native/{file}")),
                (
                    "cd \"my native\" && cargo build -p cli --bin cli".to_owned(),
                    native.clone()
                )
            );
        }
        assert_eq!(
            made(&root, "tool/src/main.rs"),
            (
                "cd \"tool\" && cargo build --bin tool".to_owned(),
                root.join("tool")
            )
        );
        // 작업 공간의 패키지 폴더만 열면 거기서 빌드한다.
        let cli = native.join("crates/cli");
        assert_eq!(
            made(&cli, "src/main.rs"),
            ("cargo build --bin cli".to_owned(), cli.clone())
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 화면_파일로_브라우저_구성을_만들고_주소는_환경_파일에서_읽는다() {
        let root =
            std::env::temp_dir().join(format!("ferrite-debug-browser-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // 환경 파일도 webapp 폴더도 없으면 기본 주소와 루트.
        let configs = detect(Some(&root.join("index.html")), &root);
        assert_eq!(configs.len(), 2);
        assert_eq!(configs[0].adapter, "js-debug");
        assert!(!configs[0].attach() && configs[1].attach());
        let launch = configs[0].resolved_arguments(&root, None).unwrap();
        assert_eq!(launch["url"], "http://localhost:8080");
        assert_eq!(launch["webRoot"], json!(root.to_string_lossy()));
        assert!(launch["type"].as_str().unwrap().starts_with("pwa-"));
        assert!(launch.get("pathMapping").is_none());
        // webRoot가 루트면 js-debug의 기본값으로 된다.
        assert!(launch.get("sourceMapPathOverrides").is_none());

        // egov: 환경 파일의 dev baseUrl(컨텍스트 경로 /app), src/main/webapp.
        std::fs::create_dir_all(root.join("http")).unwrap();
        std::fs::create_dir_all(root.join("src/main/webapp")).unwrap();
        std::fs::write(
            root.join("http/http-client.env.json"),
            "\u{feff}{\"prod\": {\"baseUrl\": \"https://a\"}, \"dev\": {\"baseUrl\": \"http://localhost:8080/app/\"}}",
        )
        .unwrap();
        let configs = detect(Some(&root.join("WEB-INF/jsp/list.jsp")), &root);
        let web_root = format!("{}/src/main/webapp", root.display());
        let launch = configs[0].resolved_arguments(&root, None).unwrap();
        assert_eq!(launch["url"], "http://localhost:8080/app");
        assert_eq!(launch["webRoot"], json!(web_root));
        assert_eq!(
            launch["pathMapping"],
            json!({ "/app/": format!("{web_root}/") })
        );
        // webpack의 맵은 webapp이 아니라 프로젝트 루트 기준으로 푼다.
        let overrides = &launch["sourceMapPathOverrides"];
        assert_eq!(
            overrides["webpack://?:*/*"],
            json!(format!("{}/*", root.display()))
        );
        assert_eq!(
            overrides["webpack:///./~/*"],
            json!(format!("{}/node_modules/*", root.display()))
        );
        // webpack을 하위 폴더에서 돌리면(설정 파일이 거기 있다) 그 폴더 기준이다. 의존성 폴더의 것은 보지 않는다.
        std::fs::create_dir_all(root.join("frontend/node_modules/x")).unwrap();
        std::fs::write(root.join("frontend/webpack.config.js"), "").unwrap();
        std::fs::write(root.join("frontend/node_modules/x/webpack.config.js"), "").unwrap();
        let configs = detect(Some(&root.join("frontend/src/app.ts")), &root);
        let launch = configs[0].resolved_arguments(&root, None).unwrap();
        let overrides = &launch["sourceMapPathOverrides"];
        assert_eq!(
            overrides["webpack://?:*/*"],
            json!(format!("{}/frontend/*", root.display()))
        );
        assert_eq!(
            overrides["turbopack://[project]/*"],
            json!(format!("{}/*", root.display()))
        );
        let attach = configs[1].resolved_arguments(&root, None).unwrap();
        assert_eq!(
            (&attach["port"], &attach["urlFilter"]),
            (&json!(9222), &json!("http://localhost:8080/app*"))
        );
        assert!(configs[0].name.contains("http://localhost:8080/app"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 하위_웹_프로젝트의_화면은_그_폴더의_webapp과_주소로_맞춘다() {
        let root =
            std::env::temp_dir().join(format!("ferrite-debug-subweb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("backend/src/main/webapp")).unwrap();
        std::fs::create_dir_all(root.join("frontend")).unwrap();
        let env = |dir: &str, url: &str| {
            std::fs::write(
                root.join(dir).join("http-client.env.json"),
                format!("{{\"dev\": {{\"baseUrl\": \"{url}\"}}}}"),
            )
            .unwrap();
        };
        let launch = |file: &str| {
            detect(Some(&root.join(file)), &root)[0]
                .resolved_arguments(&root, None)
                .unwrap()
        };
        let jsp = "backend/src/main/webapp/WEB-INF/jsp/list.jsp";
        let at = |dir: &str| format!("{}/{dir}", root.display());
        // 주소는 그 프로젝트의 환경 파일, 없으면 루트의 것.
        env("", "http://localhost:8080/app");
        let got = launch(jsp);
        assert_eq!(got["url"], "http://localhost:8080/app");
        assert_eq!(got["webRoot"], json!(at("backend/src/main/webapp")));
        assert_eq!(
            got["pathMapping"],
            json!({ "/app/": at("backend/src/main/webapp/") })
        );
        env("backend", "http://localhost:9090/board");
        let got = launch(jsp);
        assert_eq!(got["url"], "http://localhost:9090/board");
        assert_eq!(
            got["pathMapping"],
            json!({ "/board/": at("backend/src/main/webapp/") })
        );
        // webpack 폴더: 설정 파일이 없으면 그 프로젝트, 다른 폴더에만 있으면 그 폴더, 그 프로젝트에 있으면 그것.
        let webpack = |got: &Value| got["sourceMapPathOverrides"]["webpack://?:*/*"].clone();
        assert_eq!(webpack(&got), json!(at("backend/*")));
        std::fs::write(root.join("frontend/webpack.config.js"), "").unwrap();
        assert_eq!(webpack(&launch(jsp)), json!(at("frontend/*")));
        std::fs::write(root.join("backend/webpack.config.js"), "").unwrap();
        assert_eq!(webpack(&launch(jsp)), json!(at("backend/*")));
        // 루트의 화면은 다른 웹 프로젝트(backend)의 설정 파일을 쓰지 않는다.
        std::fs::create_dir_all(root.join("src/main/webapp")).unwrap();
        let index = "src/main/webapp/index.html";
        assert_eq!(webpack(&launch(index)), json!(at("frontend/*")));
        std::fs::remove_file(root.join("frontend/webpack.config.js")).unwrap();
        assert_eq!(webpack(&launch(index)), json!(at("*")));
        std::fs::remove_dir_all(root.join("src")).unwrap();
        // 화면 폴더가 없는 하위 폴더의 파일은 예전처럼 루트.
        let got = launch("frontend/src/app.ts");
        assert_eq!(got["webRoot"], json!(root.to_string_lossy()));
        assert_eq!(got["url"], "http://localhost:8080/app");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 빌드한_테스트_실행_파일로_프로그램을_바꾼다() {
        let output = "   Compiling demo v0.1.0\n\
            {\"reason\":\"compiler-artifact\",\"profile\":{\"test\":true},\"executable\":\"/t/deps/it-01\"}\n\
            {\"reason\":\"compiler-artifact\",\"profile\":{\"test\":false},\"executable\":\"/t/demo\"}\n\
            {\"reason\":\"compiler-artifact\",\"profile\":{\"test\":true},\"executable\":null}\n\
            {\"reason\":\"build-finished\",\"success\":true}\n\
                Finished `test` profile\n";
        let mut arguments = json!({ "program": BUILT_PROGRAM, "args": ["x"] });
        use_built_program(&mut arguments, output).unwrap();
        assert_eq!(
            arguments,
            json!({ "program": "/t/deps/it-01", "args": ["x"] })
        );
        // 다른 구성은 건드리지 않는다.
        let mut other = json!({ "program": "/a/b" });
        use_built_program(&mut other, "").unwrap();
        assert_eq!(other, json!({ "program": "/a/b" }));
        use_built_program(&mut json!({}), "").unwrap();
        // 빌드가 실행 파일을 알리지 않았다.
        let mut arguments = json!({ "program": BUILT_PROGRAM });
        assert!(use_built_program(&mut arguments, "Finished").is_err());
        // `cargo build --bin`은 테스트 실행 파일이 없다.
        let output = "{\"reason\":\"compiler-artifact\",\"profile\":{\"test\":false},\"executable\":null}\n\
            {\"reason\":\"compiler-artifact\",\"profile\":{\"test\":false},\"executable\":\"/out/demo\"}\n";
        use_built_program(&mut arguments, output).unwrap();
        assert_eq!(arguments, json!({ "program": "/out/demo" }));
    }

    #[test]
    fn ctest가_알린_명령으로_테스트를_띄운다() {
        let output = "  calc_test.vcxproj -> C:/p/build/Debug/calc_test.exe\n{\n  \"kind\" : \"ctestInfo\",\n  \"tests\" : [\n    { \"name\" : \"adds\", \"command\" : [ \"C:/p/build/Debug/calc_test.exe\", \"adds\", \"--fast\" ],\n      \"properties\" : [ { \"name\" : \"WORKING_DIRECTORY\", \"value\" : \"C:/p/data\" }, { \"name\" : \"ENVIRONMENT\", \"value\" : [ \"LANG=ko\", \"DB=a=b\" ] } ] },\n    { \"name\" : \"other\", \"command\" : [ \"x\" ] }\n  ]\n}\n";
        let mut arguments =
            json!({ "program": format!("{CTEST_PROGRAM}adds}}"), "args": [], "cwd": "C:/p" });
        use_built_program(&mut arguments, output).unwrap();
        assert_eq!(
            arguments,
            json!({
                "program": "C:/p/build/Debug/calc_test.exe",
                "args": ["adds", "--fast"],
                "cwd": "C:/p/data",
                "env": { "LANG": "ko", "DB": "a=b" },
            })
        );
        let mut missing = json!({ "program": format!("{CTEST_PROGRAM}gone}}") });
        assert!(use_built_program(&mut missing, output).is_err());
    }

    #[test]
    fn c와_cpp_파일은_cmake의_실행_파일을_빌드해_띄운다() {
        let root = std::env::temp_dir().join(format!("ferrite-debug-cmake-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let native = root.join("my native");
        std::fs::create_dir_all(&native).unwrap();
        let file = native.join("main.cpp");
        assert!(
            detect(Some(&file), &root).is_empty(),
            "CMake 프로젝트가 아님"
        );
        std::fs::write(
            native.join("CMakeLists.txt"),
            "add_executable(app main.cpp)",
        )
        .unwrap();
        let config = &detect(Some(&file), &root)[0];
        assert_eq!(config.adapter, "codelldb");
        let build = config.build.as_deref().unwrap();
        assert!(build.starts_with("cd \"my native\" && cmake "), "{build}");
        let mut arguments = config.resolved_arguments(&root, Some(&file)).unwrap();
        assert_eq!(Path::new(arguments["cwd"].as_str().unwrap()), native);
        assert!(use_built_program(&mut arguments, "").is_err(), "빌드 전");
        // Visual Studio 생성기가 적은 꼴: 다중 구성이고 산출물에 .pdb도 든다. 앞서 구성한 답도 남아 있다.
        let reply = native.join("build/.cmake/api/v1/reply");
        std::fs::create_dir_all(&reply).unwrap();
        for (name, text) in [
            ("index-2026-01-01T00-00-00-0000.json", "{}"),
            (
                "index-2026-12-03T00-00-00-0000.json",
                r#"{"reply":{"codemodel-v2":{"jsonFile":"codemodel-v2-1.json"}}}"#,
            ),
            (
                "codemodel-v2-1.json",
                r#"{"configurations":[{"name":"Release","targets":[]},{"name":"Debug","targets":[{"name":"lib","jsonFile":"x"},{"name":"app","jsonFile":"target-app.json"}]}]}"#,
            ),
            (
                "target-app.json",
                r#"{"nameOnDisk":"my-app.exe","artifacts":[{"path":"bin/Debug/my-app.pdb"},{"path":"bin/Debug/my-app.exe"}]}"#,
            ),
        ] {
            std::fs::write(reply.join(name), text).unwrap();
        }
        use_built_program(&mut arguments, "").unwrap();
        assert_eq!(
            Path::new(arguments["program"].as_str().unwrap()),
            native.join("build/bin/Debug/my-app.exe")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 빌드_출력에서_cargo의_json은_보이지_않는다() {
        let output =
            "   Compiling demo\n{\"reason\":\"build-finished\",\"success\":true}\n    Finished\n";
        let shown = crate::test_report::without_json(output);
        assert!(shown.contains("Compiling") && shown.contains("Finished"));
        assert!(!shown.contains("reason"), "{shown}");
    }

    #[test]
    fn 사용자_어댑터를_읽고_잘못_적으면_알린다() {
        let adapters = parse_custom(
            r#"
            [[adapter]]
            name = "gdb"
            command = "gdb"
            args = ["--interpreter=dap", "--cd=${workspaceFolder}"]

            [[adapter]]
            name = "붙기만"
            address = "127.0.0.1:4711"

            [[adapter]]
            name = "띄우고 붙기"
            command = "tools/dap.exe"
            address = "127.0.0.1:4712"
            env = { VENDOR_HOME = "C:/vendor" }
            "#,
        )
        .unwrap()
        .adapter;
        assert_eq!(adapters.len(), 3);
        assert_eq!(adapters[0].socket(), Ok(None));
        assert_eq!(
            adapters[0].resolved_args(Path::new("/w")),
            ["--interpreter=dap", "--cd=/w"]
        );
        assert_eq!(
            adapters[1].socket(),
            Ok(Some("127.0.0.1:4711".parse().unwrap()))
        );
        assert_eq!(adapters[2].env["VENDOR_HOME"], "C:/vendor");
        assert!(
            parse_custom(CUSTOM_TEMPLATE).unwrap().adapter.is_empty(),
            "견본은 모두 주석"
        );
        assert!(
            parse_custom("[[adapter]]\nname = \"a\"").is_err(),
            "command·address 없음"
        );
        assert!(parse_custom("[[adapter]]\nname = \"a\"\naddress = \"localhost\"").is_err());
        assert!(parse_custom("[[adapter]]\nname = \" \"\ncommand = \"x\"").is_err());
        assert!(load_adapters(Path::new("없는-폴더")).unwrap().is_empty());
    }

    #[test]
    fn 사용자_구성을_읽고_잘못_적으면_알린다() {
        let configs = parse_custom(
            r#"
            [[debug]]
            name = "앱"
            adapter = "debugpy"
            arguments = { program = "${workspaceFolder}/app.py", args = ["--port", "8000"] }

            [[debug]]
            name = "붙기"
            adapter = "debugpy"
            request = "attach"
            arguments = { connect = { host = "127.0.0.1", port = 5678 } }
            "#,
        )
        .unwrap()
        .debug;
        assert!(!configs[0].attach() && configs[1].attach());
        let arguments = configs[0]
            .resolved_arguments(Path::new("/w"), None)
            .unwrap();
        assert_eq!(arguments["program"], "/w/app.py");
        assert_eq!(arguments["args"], json!(["--port", "8000"]));
        assert_eq!(configs[1].arguments["connect"]["port"], 5678);

        assert!(
            parse_custom(CUSTOM_TEMPLATE).unwrap().debug.is_empty(),
            "견본은 모두 주석"
        );
        assert!(
            parse_custom("[[debug]]\nname = \"a\"").is_err(),
            "adapter 빠짐"
        );
        assert!(
            parse_custom("[[debug]]\nname = \"a\"\nadapter = \"x\"\nrequest = \"run\"").is_err()
        );
        assert!(parse_custom("[[debug]]\nname = \"a\"\nadapter = \"x\"\narguments = 3").is_err());
        assert!(load_custom(Path::new("없는-폴더")).unwrap().is_empty());
    }
}
