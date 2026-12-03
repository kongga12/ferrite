//! 디버그 구성의 어댑터 이름으로 어댑터를 띄울 방법을 고른다. 어댑터 목록과 설치는 언어 서버와 같은 것을
//! 쓴다(`ferrite_lsp::catalog::ADAPTERS`, `ferrite_lsp::install`). Ferrite가 설치한 것이 없으면 PATH에서
//! 찾는다.

use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ferrite_lsp::catalog::{ADAPTERS, Server};
use ferrite_lsp::client::find_program;
use ferrite_lsp::install;
use serde_json::{Value, json};

use crate::Adapter;

pub fn find(name: &str) -> Option<&'static Server> {
    ADAPTERS.iter().find(|s| s.name == name)
}

/// 어댑터를 띄울 방법. `servers`는 언어 서버·어댑터 설치 폴더, `cwd`는 프로젝트 루트.
/// 쓸 수 없으면 사용자에게 보일 안내.
pub fn resolve(name: &str, servers: &Path, cwd: &Path) -> Result<Adapter, String> {
    let server = find(name).ok_or_else(|| format!("알 수 없는 디버그 어댑터입니다: {name}"))?;
    let command = install::command(servers, server, cwd)
        .ok_or_else(|| format!("{name}이(가) 없습니다. 도구 > 언어 서버에서 설치하세요"))??;
    let mut env = Vec::new();
    // Ferrite가 설치하지 않았으면 PATH의 Python으로 띄운다. 따로 둔 debugpy는 FERRITE_DEBUGPY_PATH로 알린다.
    if name == "debugpy"
        && install::installed(servers, server).is_none()
        && let Ok(path) = std::env::var("FERRITE_DEBUGPY_PATH")
    {
        env.push(("PYTHONPATH".to_owned(), path));
    }
    // js-debug는 임시 폴더에 브라우저 프로필(한 번에 약 6MB)을 만들고 지우지 않는다. 세션마다 이 앱의
    // 폴더를 임시 폴더로 주고 세션이 끝나면 지운다([`scratch_of`], [`remove_later`]).
    if name == "js-debug" {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = scratch_dir().join(nanos.to_string());
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("{} 폴더를 만들지 못했습니다: {e}", dir.display()))?;
        for key in ["TEMP", "TMP", "TMPDIR"] {
            env.push((key.to_owned(), dir.to_string_lossy().into_owned()));
        }
    }
    let (program, mut args, cwd) = (command.program, command.args, Some(cwd.to_path_buf()));
    // Windows의 codelldb는 디버그 대상에 자기 표준 입출력을 물려준다. 그것으로 DAP를 주고받으면 대상이 찍은 글이
    // 메시지 사이에 섞여, 빈 줄 하나(Rust 테스트의 첫 줄)에도 연결이 끊긴다. TCP로 주고받고 출력은 대상의 것으로 읽는다.
    if cfg!(windows) && name == "codelldb" {
        let address = free_address().map_err(|e| format!("빈 포트를 얻지 못했습니다: {e}"))?;
        args.extend(["--port".to_owned(), address.port().to_string()]);
        return Ok(Adapter::Listening {
            program,
            args,
            cwd,
            env,
            address: Some(address),
        });
    }
    // 빈 포트로 듣게 하고, 알린 주소로 붙는다(정해 둔 포트가 이미 쓰이는 일이 없다).
    let listen: &[&str] = match name {
        "delve" => &["--listen=127.0.0.1:0"],
        "js-debug" => &["0", "127.0.0.1"],
        _ => &[],
    };
    Ok(if !listen.is_empty() {
        args.extend(listen.iter().map(|a| a.to_string()));
        Adapter::Listening {
            program,
            args,
            cwd,
            env,
            address: None,
        }
    } else {
        Adapter::Stdio {
            program,
            args,
            cwd,
            env,
        }
    })
}

/// 지금 비어 있는 이 컴퓨터의 주소. codelldb는 듣는 포트를 알리지 않아 미리 정해 준다.
// ponytail: 닫고 어댑터가 열기까지의 짧은 사이에 다른 프로그램이 가져가면 붙지 못한다. 그런 일이 있으면 codelldb의
// `--connect`(어댑터가 이쪽으로 붙음)로 바꾼다.
fn free_address() -> std::io::Result<SocketAddr> {
    TcpListener::bind("127.0.0.1:0")?.local_addr()
}

/// 이 앱 프로세스가 디버그 어댑터에 임시 폴더로 주는 폴더들의 부모. 앱을 닫을 때 지운다.
pub fn scratch_dir() -> PathBuf {
    std::env::temp_dir().join(format!("ferrite-js-debug-{}", std::process::id()))
}

/// 그 어댑터에 준 세션 임시 폴더(있으면).
pub fn scratch_of(adapter: &Adapter) -> Option<PathBuf> {
    let (Adapter::Stdio { env, .. } | Adapter::Listening { env, .. }) = adapter else {
        return None;
    };
    env.iter()
        .find(|(key, _)| key == "TMPDIR")
        .map(|(_, value)| PathBuf::from(value))
        .filter(|dir| dir.starts_with(scratch_dir()))
}

/// 세션이 끝난 뒤 그 임시 폴더를 지운다. 브라우저가 늦게 끝나 파일을 쥐고 있을 수 있어 잠깐 되풀이한다.
pub fn remove_later(dir: PathBuf) {
    std::thread::spawn(move || {
        for _ in 0..40 {
            if !dir.exists() || std::fs::remove_dir_all(&dir).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    });
}

/// 구성 인자에 어댑터별 기본값을 채운다. 사용자가 적은 값은 그대로 둔다.
pub fn complete_arguments(name: &str, arguments: &mut Value) {
    let Some(map) = arguments.as_object_mut() else {
        return;
    };
    let (key, program) = match name {
        // 디버그 대상은 사용자의 Python으로 띄운다. 설치한 debugpy 가상환경에는 프로젝트 패키지가 없다. 작업 폴더
        // (`cwd`, 없으면 `program`의 폴더)나 그 위의 가상 환경을 먼저 본다(패키지·pytest가 거기에만 있는 프로젝트).
        "debugpy" => {
            let start = map
                .get("cwd")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .or_else(|| {
                    map.get("program")
                        .and_then(Value::as_str)
                        .and_then(|p| Path::new(p).parent().map(Path::to_path_buf))
                });
            ("python", python_for(start.as_deref()))
        }
        "php-debug" => ("runtimeExecutable", find_program("php")),
        _ => return,
    };
    if !map.contains_key(key)
        && let Some(program) = program
    {
        map.insert(key.to_owned(), json!(program));
    }
}

/// 디버그 출력의 식을 보낼 DAP 문맥. 보통은 REPL(`repl`: 함수를 부르는 등 부수 효과가 있는 식)이다. codelldb는
/// REPL 문맥이면 입력을 LLDB 명령으로 읽어(`1 + 2` → "'1' is not a valid command") 식은 감시 식 문맥(`watch`)으로
/// 보낸다(실제 어댑터 시험으로 확인).
pub fn console_context(name: &str) -> &'static str {
    if name == "codelldb" { "watch" } else { "repl" }
}

/// 멈추지 않았을 때도(프레임 없이) 식을 계산하는 어댑터(실제 어댑터 시험으로 확인). js-debug는 화면(페이지)에서,
/// debugpy는 프로그램에서 계산한다. delve("debuggee is running")·java-debug("thread is not suspended")·
/// codelldb·php-debug("without a connection")는 멈춰 있어야 계산한다.
pub fn evaluates_while_running(name: &str) -> bool {
    matches!(name, "js-debug" | "debugpy")
}

/// 어댑터가 곧바로 끝났을 때 stderr로 이유를 짐작해 고칠 방법을 덧붙인다.
pub fn hint(name: &str, stderr: &str) -> Option<&'static str> {
    (name == "debugpy" && stderr.contains("No module named debugpy"))
        .then_some("debugpy가 없습니다. 도구 > 언어 서버에서 debugpy를 설치하세요")
}

/// `start` 폴더나 그 위 폴더의 가상 환경(`run::venv_in`)의 Python, 없으면 PATH의 Python. 디버그 대상(debugpy)과
/// 노트북 커널이 쓴다. `start`는 `${workspaceFolder}/backend`를 바꾼 꼴처럼 구분자가 섞여도 되고, 돌려주는
/// 경로는 플랫폼 구분자로 다시 적는다.
pub fn python_for(start: Option<&Path>) -> Option<PathBuf> {
    use ferrite_core::run::{venv_in, venv_python_of};
    let start: Option<PathBuf> = start.map(|s| s.components().collect());
    start
        .iter()
        .flat_map(|s| s.ancestors())
        .find_map(|dir| venv_in(dir).map(|env| venv_python_of(&dir.join(env))))
        .or_else(python)
}

fn python() -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["python", "python3"]
    } else {
        &["python3", "python"]
    };
    names.iter().find_map(|name| find_program(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 어댑터마다_식을_보낼_문맥과_실행_중_계산을_가린다() {
        assert_eq!(console_context("codelldb"), "watch");
        assert_eq!(console_context("debugpy"), "repl");
        assert_eq!(console_context("js-debug"), "repl");
        assert!(evaluates_while_running("js-debug") && evaluates_while_running("debugpy"));
        for name in ["delve", "java", "codelldb", "php-debug"] {
            assert!(!evaluates_while_running(name), "{name}");
        }
    }

    #[test]
    fn 모르는_어댑터와_없는_어댑터를_알린다() {
        let empty = std::env::temp_dir().join(format!("ferrite-adapters-{}", std::process::id()));
        assert!(
            resolve("없는-어댑터", &empty, Path::new("."))
                .unwrap_err()
                .contains("없는-어댑터")
        );
        // php-debug는 PATH에서 찾을 이름이 없으므로 설치하지 않았으면 쓸 수 없다.
        assert!(
            resolve("php-debug", &empty, Path::new("."))
                .unwrap_err()
                .contains("도구 > 언어 서버")
        );
        assert!(hint("debugpy", "ModuleNotFoundError: No module named debugpy").is_some());
        assert!(hint("debugpy", "다른 오류").is_none());
    }

    #[test]
    fn 사용자가_적은_인자는_두고_빠진_기본값만_채운다() {
        let mut arguments = json!({ "python": "/my/python", "program": "a.py" });
        complete_arguments("debugpy", &mut arguments);
        assert_eq!(arguments["python"], "/my/python");
        let mut arguments = json!({ "program": "main.go" });
        complete_arguments("delve", &mut arguments);
        assert_eq!(arguments, json!({ "program": "main.go" }));
    }

    #[test]
    fn debugpy는_작업_폴더나_위_폴더의_가상_환경_python을_쓴다() {
        let dir = std::env::temp_dir().join(format!("ferrite-debug-venv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let python = ferrite_core::run::venv_python_of(&dir.join("backend").join(".venv"));
        std::fs::create_dir_all(python.parent().unwrap()).unwrap();
        std::fs::write(&python, "").unwrap();
        // 작업 폴더(pytest 테스트 디버그의 `cwd`)와 그 아래 폴더의 프로그램(현재 파일 디버그의 `program`).
        let mut arguments = json!({ "module": "pytest", "cwd": dir.join("backend") });
        complete_arguments("debugpy", &mut arguments);
        assert_eq!(arguments["python"], json!(python));
        // 현재 파일 디버그의 `${workspaceFolder}/backend`를 바꾼 꼴(Windows면 `\`와 `/`가 섞인다).
        let mut arguments = json!({ "cwd": format!("{}/backend", dir.to_string_lossy()) });
        complete_arguments("debugpy", &mut arguments);
        assert_eq!(arguments["python"], json!(python));
        let mut arguments = json!({ "program": dir.join("backend/app/main.py") });
        complete_arguments("debugpy", &mut arguments);
        assert_eq!(arguments["python"], json!(python));
        // 가상 환경 밖이면 PATH의 Python(없을 수도 있다).
        let mut arguments = json!({ "cwd": dir.join("frontend") });
        complete_arguments("debugpy", &mut arguments);
        assert_ne!(arguments.get("python"), Some(&json!(python)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
