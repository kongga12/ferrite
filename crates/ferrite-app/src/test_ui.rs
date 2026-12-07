//! "테스트" 창: 실행 구성의 테스트 명령을 직접 띄워 출력을 보이고, 끝나면 보고서(JUnit XML, `go test
//! -json`, `cargo test`의 출력)를 읽어 결과 트리로 보인다. 실패를 누르면 스택의 테스트 줄로 가고, 실패한 것만 다시 돌린다.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Weak};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use eframe::egui;
use ferrite_core::run::RunConfig;
use ferrite_core::test_report::{self, Case, Frame, GradlePathProblem, Outcome, Tool};
use serde_json::Value;

/// 출력 창에 남길 최대 글자 수(넘으면 앞에서 버린다).
const OUTPUT_LIMIT: usize = 1 << 20;

/// pom.xml의 surefire `skipTests=true`를 지운다(UTF-8 파일만).
fn enable_tests(pom: &Path) -> Result<(), String> {
    let bytes =
        std::fs::read(pom).map_err(|e| format!("{}을(를) 읽지 못했습니다: {e}", pom.display()))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| "pom.xml이 UTF-8이 아니어서 고치지 않았습니다".to_owned())?;
    let enabled = test_report::enable_tests(&text)
        .ok_or_else(|| "pom.xml에서 skipTests 설정을 찾지 못했습니다".to_owned())?;
    std::fs::write(pom, enabled).map_err(|e| format!("{}에 쓰지 못했습니다: {e}", pom.display()))
}

/// 디버그로 띄운 테스트 JVM이 기다리는 곳(`test_report::with_jvm_debug`, 둘 다 기본 5005).
fn jdwp_address() -> SocketAddr {
    ([127, 0, 0, 1], ferrite_core::run::JDWP_PORT).into()
}

/// 그곳에서 누가 기다리는가. Surefire는 JVM의 "Listening for transport" 줄을 디버거가 붙은 뒤에야 내보내므로 줄 대신
/// 연결해 본다. JDWP는 인사(handshake) 없이 끊은 연결을 버리고 계속 기다린다(JDK 8·21에서 확인, 출력에 "Debugger
/// failed to attach: handshake failed" 한 줄이 남는다).
fn jdwp_listening() -> bool {
    TcpStream::connect_timeout(&jdwp_address(), Duration::from_millis(200)).is_ok()
}

/// 다른 것(실행의 "디버그 5005" 등)이 그 포트를 쓰면 테스트 JVM이 뜨지 못하고 그것에 붙고 만다.
fn jdwp_free() -> Result<(), String> {
    if jdwp_listening() {
        return Err(format!(
            "{} 포트를 이미 쓰고 있습니다(실행의 \"디버그 {}\" 등). 그것을 끝낸 뒤 다시 하세요",
            ferrite_core::run::JDWP_PORT,
            ferrite_core::run::JDWP_PORT
        ));
    }
    Ok(())
}

/// 테스트 JVM이 기다리기 시작하면 `listening`을 세운다. 실행이 끝나 `listening`을 버리면 그만둔다.
fn watch_jdwp(listening: Weak<AtomicBool>, ctx: egui::Context) {
    thread::spawn(move || {
        while let Some(flag) = listening.upgrade() {
            if jdwp_listening() {
                flag.store(true, Ordering::Relaxed);
                ctx.request_repaint();
                return;
            }
            drop(flag);
            thread::sleep(Duration::from_millis(250));
        }
    });
}

/// pytest·CTest 보고서를 쓰는 폴더(이 앱 프로세스의 것). 앱을 닫을 때 지운다.
pub fn reports_dir() -> PathBuf {
    std::env::temp_dir().join(format!("ferrite-test-reports-{}", std::process::id()))
}

/// 앱이 할 일.
pub enum TestAction {
    /// 이 파일의 이 줄(0부터)을 보인다.
    Go(PathBuf, usize),
}

enum Msg {
    /// 출력 한 줄(표준 출력이면 true).
    Line(String, bool),
    Done(Option<i32>),
}

struct Running {
    rx: Receiver<Msg>,
    pid: u32,
    tool: Tool,
    /// pytest·CTest가 보고서를 쓰는 폴더.
    report: PathBuf,
    started: (SystemTime, Instant),
    /// 실패한 것만 다시 돌리는 중(결과를 앞 결과에 덮어 쓴다).
    rerun: bool,
    /// 실패한 것만 고르지 못해 구성의 명령 그대로 다시 돌리는 중(결과는 앞 결과를 바꾼다).
    whole: bool,
    /// 결과에서 고른 테스트만 돌리는 중(그 테스트들). 결과에 없으면 지운 것으로 볼 테스트가 이것뿐이다.
    targets: Option<Vec<Case>>,
    /// `go test -json`·`cargo test`의 표준 출력.
    json: String,
    /// 사용자가 멈췄다(끝난 테스트의 결과만 있다).
    stopped: bool,
    /// 테스트 JVM을 디버거를 기다리게 띄웠고 아직 붙지 않았다. 기다리기 시작하면 참이 된다(`watch_jdwp`).
    debug_wait: Option<Arc<AtomicBool>>,
}

/// 창 아래쪽에 보일 것. 창이 낮아도 다 보이게 하나씩 보인다.
#[derive(Clone, Copy, Default, PartialEq)]
enum View {
    #[default]
    Results,
    Output,
}

#[derive(Default)]
pub struct TestPanel {
    view: View,
    /// 테스트 구성을 찾은 프로젝트 루트(바뀌면 다시 찾는다).
    root: Option<PathBuf>,
    configs: Vec<RunConfig>,
    chosen: usize,
    running: Option<Running>,
    /// 마지막으로 돌린 구성과 도구, 돌린 폴더(실패만 다시, 줄 찾기).
    last: Option<(RunConfig, Tool, PathBuf)>,
    cases: Vec<Case>,
    selected: Option<usize>,
    output: String,
    status: Option<(String, bool)>,
    /// 테스트를 건너뛰게 하는 pom.xml(egov 템플릿의 `skipTests=true`). [pom.xml에서 테스트 켜기]를 보인다.
    skipping: Option<PathBuf>,
    /// Gradle이 경로(프로젝트, Gradle 홈)의 한글 때문에 테스트를 돌리지 못했다(Windows). 까닭과 해법을 보인다.
    path_problem: Option<GradlePathProblem>,
    /// 결과 트리에서 고른 테스트만 돌려 달라는 요청(다음 그리기에서 띄운다).
    run_request: Option<Vec<Case>>,
    /// 결과 트리에서 고른 테스트를 디버거로 띄워 달라는 요청과 그 테스트를 돌린 도구·폴더(앱이 가져간다).
    debug_request: Option<(Case, Tool, PathBuf)>,
}

/// Gradle 홈이 한글 경로일 때의 안내(`{home}`에 그 경로가 든다).
pub(crate) const GRADLE_HOME_PROBLEM: &str = "Gradle이 테스트를 띄우지 못했습니다. Windows에서 JDK 18 이상으로 \
Gradle을 돌리면 Gradle 홈({home})에 한글 등 영문이 아닌 글자가 있을 때 이렇게 됩니다(Windows 사용자 이름이 한글이면 \
기본 홈이 그렇습니다). Gradle은 테스트 JVM의 클래스 경로를 파일에 UTF-8로 적어 넘기는데, Windows의 java는 그 파일을 \
시스템 코드 페이지로 읽어 Gradle 홈에 받아 둔 클래스를 찾지 못합니다. 환경 변수 GRADLE_USER_HOME을 영문 경로(예: \
C:\\gradle)로 정하고 Ferrite를 다시 여세요(받은 의존성은 그 폴더에 다시 받습니다). 이 프로젝트만 바꾸려면 \
.ferrite/run.toml의 실행 구성에 env = { GRADLE_USER_HOME = \"C:/gradle\" }를 적으세요. 옮길 수 없으면 Gradle을 \
JDK 17로 돌려도 되지만(JAVA_HOME), 그때는 빌드 파일에 소스 문자셋을 UTF-8로 적어야 한글이 깨지지 않습니다.";

/// 경로의 한글 때문에 Gradle 테스트가 돌지 못했을 때 보일 안내.
pub(crate) fn path_problem_text(problem: &GradlePathProblem) -> String {
    match problem {
        GradlePathProblem::Project => GRADLE_PATH_PROBLEM.to_owned(),
        GradlePathProblem::Home(home) => {
            GRADLE_HOME_PROBLEM.replace("{home}", &home.display().to_string())
        }
    }
}

pub(crate) const GRADLE_PATH_PROBLEM: &str = "Gradle이 테스트 클래스를 찾지 못했습니다. Windows에서 JDK 18 이상으로 \
Gradle을 돌리면 프로젝트 경로에 한글 등 영문이 아닌 글자가 있을 때 이렇게 됩니다. Gradle은 테스트 JVM의 \
클래스 경로를 파일에 UTF-8로 적어 넘기는데, Windows의 java는 그 파일을 시스템 코드 페이지로 읽습니다. \
프로젝트를 영문 경로(예: C:\\work\\board)로 옮겨 돌리세요. 옮길 수 없으면 Gradle을 JDK 17로 돌려도 되지만\
(JAVA_HOME), 그때는 빌드 파일에 소스 문자셋을 UTF-8로 적어야 한글이 깨지지 않습니다.";

impl TestPanel {
    pub fn is_running(&self) -> bool {
        self.running.is_some()
    }

    /// 프로젝트의 테스트 구성(자동 감지와 사용자 구성 중 테스트 도구로 알 수 있는 것).
    fn refresh(&mut self, root: &Path) {
        let mut configs = ferrite_core::run::detect(root);
        configs.extend(ferrite_core::run::load_custom(root).unwrap_or_default());
        configs.retain(|c| Tool::of(&c.command).is_some());
        self.configs = configs;
        self.chosen = self.chosen.min(self.configs.len().saturating_sub(1));
        self.root = Some(root.to_path_buf());
    }

    fn start(
        &mut self,
        ctx: &egui::Context,
        root: &Path,
        config: RunConfig,
        rerun: Option<String>,
    ) {
        let Some(tool) = Tool::of(&config.command) else {
            return;
        };
        let dir = config.working_directory(root);
        let report = reports_dir().join(format!(
            "{}",
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
        ));
        if let Err(e) = std::fs::create_dir_all(&report) {
            self.status = Some((format!("보고서 폴더를 만들지 못했습니다: {e}"), true));
            return;
        }
        let line =
            test_report::with_report(tool, rerun.as_deref().unwrap_or(&config.command), &report);
        let mut command = crate::debug_ui::shell(&line);
        command
            .current_dir(&dir)
            .envs(&config.env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        ferrite_lsp::client::hide_console(&mut command);
        // 멈출 때 셸이 띄운 자식(Maven의 JVM 등)까지 끝내도록 프로세스 묶음을 따로 만든다.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(e) => {
                self.status = Some((format!("테스트를 띄우지 못했습니다: {e}"), true));
                return;
            }
        };
        let (tx, rx) = mpsc::channel();
        let readers = [
            child
                .stdout
                .take()
                .map(|o| read_lines(o, true, tx.clone(), ctx.clone())),
            child
                .stderr
                .take()
                .map(|e| read_lines(e, false, tx.clone(), ctx.clone())),
        ];
        let pid = child.id();
        let wake = ctx.clone();
        thread::spawn(move || {
            let code = child.wait().ok().and_then(|s| s.code());
            // 출력을 다 읽은 뒤에 끝을 알린다.
            for reader in readers.into_iter().flatten() {
                let _ = reader.join();
            }
            let _ = tx.send(Msg::Done(code));
            wake.request_repaint();
        });
        self.skipping = None;
        self.path_problem = None;
        self.output = format!("> {line}\n");
        self.view = View::Output;
        self.status = Some((format!("실행 중: {}", config.name), false));
        if rerun.is_none() {
            self.cases.clear();
            self.selected = None;
        }
        self.running = Some(Running {
            rx,
            pid,
            tool,
            report: report.clone(),
            started: (SystemTime::now(), Instant::now()),
            rerun: rerun.is_some(),
            whole: rerun.as_deref() == Some(config.command.as_str()),
            targets: None,
            json: String::new(),
            stopped: false,
            debug_wait: None,
        });
        self.last = Some((config, tool, dir));
    }

    /// 돌고 있는 테스트를 끝낸다(셸이 띄운 자식까지).
    pub fn stop(&mut self) {
        if let Some(running) = &mut self.running {
            running.stopped = true;
            kill_tree(running.pid);
        }
    }

    fn poll(&mut self, ctx: &egui::Context, root: &Path) {
        let Some(running) = &mut self.running else {
            return;
        };
        let mut done = None;
        loop {
            match running.rx.try_recv() {
                Ok(Msg::Line(line, stdout)) => {
                    if matches!(running.tool, Tool::Go | Tool::Cargo) && stdout {
                        running.json.push_str(&line);
                        running.json.push('\n');
                    }
                    // `go test -json`의 표준 출력은 사건(JSON)이다. 그 안의 출력만 보인다.
                    let shown = if running.tool == Tool::Go && stdout {
                        match serde_json::from_str::<Value>(&line) {
                            Ok(event) => event
                                .get("Output")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            Err(_) => format!("{line}\n"),
                        }
                    } else if running.tool == Tool::Cargo && line.starts_with("{\"reason\":") {
                        // cargo가 빌드한 것을 알리는 JSON.
                        String::new()
                    } else {
                        format!("{line}\n")
                    };
                    push_limited(&mut self.output, &shown);
                }
                Ok(Msg::Done(code)) => {
                    done = Some(code);
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    done = Some(None);
                    break;
                }
            }
        }
        let Some(code) = done else {
            return;
        };
        let Some(running) = self.running.take() else {
            return;
        };
        if running.debug_wait.is_some() && !running.stopped {
            push_limited(
                &mut self.output,
                "[테스트 JVM이 디버거를 기다리지 않고 끝났습니다. 빌드 설정이 테스트를 따로 띄우지 않으면(Surefire \
                 forkCount=0) 디버그 인자가 먹지 않습니다]\n",
            );
        }
        let found = match running.tool {
            Tool::Go => test_report::parse_go_json(&running.json),
            Tool::Cargo => test_report::parse_cargo(&running.json),
            tool => {
                let mut cases = Vec::new();
                let mut files =
                    test_report::report_files(tool, root, &running.report, running.started.0);
                if tool == Tool::Gradle {
                    for file in test_report::gradle_skipped_reports(root, &self.output) {
                        if !files.contains(&file) {
                            files.push(file);
                        }
                    }
                }
                for file in files {
                    match test_report::read_report(&file) {
                        Ok(found) => cases.extend(found),
                        Err(e) => push_limited(
                            &mut self.output,
                            &format!("[보고서를 읽지 못했습니다: {}: {e}]\n", file.display()),
                        ),
                    }
                }
                cases
            }
        };
        let found = test_report::dedup(found);
        // 실패만 다시가 돌 테스트를 찾지 못하면 구성의 명령 그대로 전체를 다시 돌린다. 빌드 설정이 묶음만 돌리거나
        // (Gradle "No tests found"), 실패한 테스트를 지우거나 이름을 바꿨다(Gradle은 같은 오류, Maven은 아무것도
        // 돌지 않고 0으로 끝난다).
        // 고른 테스트만 돌렸으면 넘어가지 않는다(고른 것을 지웠으면 결과에서 뺀다).
        if running.rerun
            && !running.whole
            && !running.stopped
            && running.targets.is_none()
            && (test_report::gradle_rerun_found_nothing(running.tool, &self.output)
                || (found.is_empty() && code == Some(0)))
            && let Some((config, ..)) = self.last.clone()
        {
            let command = config.command.clone();
            self.start(ctx, root, config, Some(command));
            push_limited(
                &mut self.output,
                "[실패한 테스트만 골라 돌리지 못해(빌드 설정의 거르기, 지우거나 이름을 바꾼 테스트) 전체를 다시 돌립니다]\n",
            );
            return;
        }
        let found_any = !found.is_empty();
        if found_any {
            self.view = View::Results;
        }
        // 전체를 다시 돌린 결과는 앞 결과를 바꾼다(지운 테스트가 남지 않게). Gradle이 최신으로 건너뛴 작업의
        // 보고서도 위에서 읽었다. 실패만 다시의 결과는 앞 결과에 넣는다(지운 실패는 빼고, 멈췄으면 그대로 둔다).
        // 실패만 다시에서 넘어간 전체 실행은 결과를 내지 못한 Gradle 작업(빌드가 깨짐)의 앞 결과를 남긴다.
        if running.rerun && running.whole && !running.stopped {
            test_report::apply_whole_rerun(running.tool, &mut self.cases, found);
            self.selected = self.cases.iter().position(|c| c.outcome == Outcome::Failed);
        } else if running.rerun && !running.whole {
            if running.stopped {
                test_report::merge_rerun(&mut self.cases, found);
            } else {
                // 지운 실패를 빼면 줄 번호가 바뀌므로 고른 테스트를 다시 찾는다(빠졌으면 첫 실패).
                let chosen = self.selected.and_then(|i| self.cases.get(i)).cloned();
                match &running.targets {
                    Some(targets) => test_report::apply_selected(
                        running.tool,
                        code,
                        &self.output,
                        &mut self.cases,
                        found,
                        targets,
                    ),
                    None => test_report::apply_rerun(
                        running.tool,
                        code,
                        &self.output,
                        &mut self.cases,
                        found,
                    ),
                }
                self.selected = chosen
                    .and_then(|c| self.cases.iter().position(|x| x.same_test(&c)))
                    .or_else(|| self.cases.iter().position(|c| c.outcome == Outcome::Failed));
            }
        } else {
            self.cases = found;
            self.selected = self.cases.iter().position(|c| c.outcome == Outcome::Failed);
        }
        self.path_problem = self.last.as_ref().and_then(|(config, tool, dir)| {
            let home = test_report::gradle_user_home(&config.env).unwrap_or_default();
            test_report::gradle_path_problem(*tool, dir, &home, &self.cases, &self.output)
        });
        let count = |o| self.cases.iter().filter(|c| c.outcome == o).count();
        let previous = self.cases.iter().filter(|c| c.previous).count();
        let (passed, failed, skipped) = (
            count(Outcome::Passed),
            count(Outcome::Failed),
            count(Outcome::Skipped),
        );
        let seconds = running.started.1.elapsed().as_secs_f64();
        let unreported =
            !running.stopped && test_report::unreported_failure(running.tool, code, failed);
        let code = code.map_or_else(|| "끊김".to_owned(), |c| c.to_string());
        let stopped = if running.stopped { "멈춤 · " } else { "" };
        // egov 템플릿은 pom이 테스트를 건너뛰게 해 보고서가 없다. 까닭을 알리고 켜기를 권한다.
        if !found_any
            && running.tool == Tool::Maven
            && let Some((_, _, dir)) = &self.last
        {
            let pom = dir.join("pom.xml");
            if std::fs::read_to_string(&pom)
                .is_ok_and(|text| test_report::pom_skips_tests(&text).is_some())
            {
                self.skipping = Some(pom);
            }
        }
        // 실패만 다시가 새 보고서를 내지 못해도(빌드가 깨진 모듈만 남았다) 앞 결과는 고쳐 보이므로 그 수를 알린다.
        let kept = !found_any && running.rerun && !self.cases.is_empty();
        self.status = Some(if found_any || kept {
            // 알림은 하나만 붙인다(앞 결과를 남긴 것이 빌드 오류와 새 보고서가 없는 것을 함께 말한다).
            let note = if previous > 0 {
                format!(" · {previous}개는 빌드가 깨져 돌지 못해 앞 결과입니다(출력을 보세요)")
            } else if unreported {
                " · 보고서에 없는 실패가 있습니다(빌드 오류 등, 출력을 보세요)".to_owned()
            } else if kept {
                " · 이번에는 새 보고서가 없습니다".to_owned()
            } else {
                String::new()
            };
            (
                format!(
                    "{stopped}통과 {passed} · 실패 {failed} · 건너뜀 {skipped} · {seconds:.1}초 · 종료 코드 {code}{note}"
                ),
                failed > 0 || unreported || kept,
            )
        } else if self.skipping.is_some() {
            (
                "테스트를 건너뛰었습니다: pom.xml의 maven-surefire-plugin 설정이 skipTests=true입니다\
                 (egov 템플릿 기본값). 명령 줄로는 켤 수 없습니다."
                    .to_owned(),
                true,
            )
        } else {
            (
                format!(
                    "{stopped}결과 보고서가 없습니다(컴파일 실패 등, 출력을 보세요) · 종료 코드 {code}"
                ),
                true,
            )
        });
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, root: Option<&Path>) -> Option<TestAction> {
        let Some(root) = root else {
            ui.weak("폴더를 열면 프로젝트의 테스트 명령(mvn test·gradle test·pytest·ctest·go test·cargo test)을 돌립니다");
            return None;
        };
        if self.root.as_deref() != Some(root) {
            self.refresh(root);
        }
        self.poll(ui.ctx(), root);
        if let Some(targets) = self.run_request.take() {
            self.run_only(ui.ctx(), root, targets, false);
        }
        let running = self.is_running();
        let mut run = None;
        ui.horizontal(|ui| {
            let names: Vec<String> = self.configs.iter().map(|c| c.name.clone()).collect();
            let label = ui.label("구성");
            egui::ComboBox::from_id_salt("test_config")
                .selected_text(
                    names
                        .get(self.chosen)
                        .cloned()
                        .unwrap_or_else(|| "(테스트 구성 없음)".into()),
                )
                .show_ui(ui, |ui| {
                    for (i, name) in names.iter().enumerate() {
                        ui.selectable_value(&mut self.chosen, i, name);
                    }
                })
                .response
                .labelled_by(label.id);
            if ui
                .add_enabled(!running && !names.is_empty(), egui::Button::new("실행"))
                .clicked()
            {
                run = Some(false);
            }
            let failed: Vec<&Case> = self
                .cases
                .iter()
                .filter(|c| c.outcome == Outcome::Failed)
                .collect();
            if ui
                .add_enabled(
                    !running && !failed.is_empty() && self.last.is_some(),
                    egui::Button::new("실패만 다시"),
                )
                .clicked()
            {
                run = Some(true);
            }
            let chosen = self.selected.and_then(|i| self.cases.get(i)).cloned();
            if ui
                .add_enabled(
                    !running && chosen.is_some() && self.last.is_some(),
                    egui::Button::new("고른 테스트만"),
                )
                .on_hover_text("결과에서 고른 테스트만 다시 돌린다(묶음은 트리에서 오른쪽 단추)")
                .clicked()
            {
                self.run_request = chosen.map(|case| vec![case]);
            }
            if ui.add_enabled(running, egui::Button::new("멈춤")).clicked() {
                self.stop();
            }
            if ui
                .small_button("새로 고침")
                .on_hover_text("실행 구성을 다시 찾는다")
                .clicked()
            {
                self.refresh(root);
            }
            if running {
                ui.spinner();
            }
            ui.separator();
            ui.selectable_value(&mut self.view, View::Results, "결과");
            ui.selectable_value(&mut self.view, View::Output, "출력");
        });
        match run {
            Some(false) => {
                self.refresh(root);
                if let Some(config) = self.configs.get(self.chosen).cloned() {
                    self.start(ui.ctx(), root, config, None);
                }
            }
            Some(true) => {
                if let Some((config, tool, _)) = self.last.clone() {
                    let failed: Vec<&Case> = self
                        .cases
                        .iter()
                        .filter(|c| c.outcome == Outcome::Failed)
                        .collect();
                    if let Some(line) = test_report::rerun(tool, &config.command, &failed) {
                        self.start(ui.ctx(), root, config, Some(line));
                    }
                }
            }
            None => {}
        }
        if let Some((text, bad)) = &self.status {
            let color = if *bad {
                ui.visuals().error_fg_color
            } else {
                ui.visuals().weak_text_color()
            };
            ui.colored_label(color, text);
        }
        if let Some(problem) = &self.path_problem {
            ui.colored_label(ui.visuals().warn_fg_color, path_problem_text(problem));
        }
        if let Some(pom) = self.skipping.clone()
            && ui
                .button("pom.xml에서 테스트 켜기")
                .on_hover_text(
                    "pom.xml의 <skipTests>true</skipTests>를 지웁니다. 그 뒤로 mvn test·package가 \
                     테스트를 돌리고, 건너뛰려면 -DskipTests를 씁니다.",
                )
                .clicked()
        {
            self.skipping = None;
            self.status = Some(match enable_tests(&pom) {
                Ok(()) => (
                    "pom.xml에서 테스트를 켰습니다. [실행]을 다시 누르세요.".to_owned(),
                    false,
                ),
                Err(e) => (e, true),
            });
        }
        ui.separator();

        let mut action = None;
        match self.view {
            View::Results if self.cases.is_empty() => {
                ui.weak("결과가 없습니다. 테스트 구성을 골라 [실행]을 누르세요.");
            }
            View::Results => {
                ui.columns(2, |columns| {
                    egui::ScrollArea::vertical()
                        .id_salt("test_tree")
                        .auto_shrink([false, false])
                        .show(&mut columns[0], |ui| {
                            if let Some(go) = self.tree_ui(ui, root) {
                                action = Some(go);
                            }
                        });
                    egui::ScrollArea::vertical()
                        .id_salt("test_detail")
                        .auto_shrink([false, false])
                        .show(&mut columns[1], |ui| {
                            if let Some(go) = self.detail_ui(ui, root) {
                                action = Some(go);
                            }
                        });
                });
            }
            View::Output => {
                egui::ScrollArea::vertical()
                    .id_salt("test_output_scroll")
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.add(
                            egui::TextEdit::multiline(&mut self.output.as_str())
                                .code_editor()
                                .desired_width(f32::INFINITY),
                        );
                    });
            }
        }
        action
    }

    /// 에디터 커서가 든 테스트(`path` 파일의 `line` 줄, 0부터)만 돌린다. 구성은 테스트 창에서 고른 것이 그 파일의
    /// 도구면 그것을, 아니면 그 도구의 첫 테스트 구성을 쓴다. Gradle은 파일이 든 프로젝트·소스 세트의 테스트 작업만
    /// 돌린다(`gradle check` 구성도 된다). 돌리지 못하면 까닭을 상태에 알린다.
    pub fn run_at(
        &mut self,
        ctx: &egui::Context,
        root: &Path,
        path: &Path,
        text: &str,
        line: usize,
    ) {
        if let Err(e) = self.try_run_at(ctx, root, path, text, line, false) {
            self.status = Some((e, true));
        }
    }

    /// `run_at`처럼 커서의 Java·Kotlin 테스트만 돌리되 테스트 JVM이 시작에서 멈춰 디버거를 기다리게 띄운다. 기다리기
    /// 시작하면 `take_attach_ready`가 참이 된다.
    pub fn debug_at(
        &mut self,
        ctx: &egui::Context,
        root: &Path,
        path: &Path,
        text: &str,
        line: usize,
    ) {
        if let Err(e) = self.try_run_at(ctx, root, path, text, line, true) {
            self.status = Some((e, true));
        }
    }

    /// 결과 트리에서 고른 테스트를 마지막 구성으로 돌리되 테스트 JVM이 디버거를 기다리게 띄운다(Maven·Gradle).
    pub fn debug_case(&mut self, ctx: &egui::Context, root: &Path, case: Case) {
        if self.is_running() {
            return;
        }
        if let Err(e) = jdwp_free() {
            self.status = Some((e, true));
            return;
        }
        self.run_only(ctx, root, vec![case], true);
    }

    /// 결과 트리에서 [이 테스트 디버그]를 눌렀다(한 번만).
    pub fn take_debug_request(&mut self) -> Option<(Case, Tool, PathBuf)> {
        self.debug_request.take()
    }

    /// 디버그로 띄운 테스트 JVM이 디버거를 기다리기 시작했는가(한 번만 참). 창이 가려져도 앱이 늘 묻는다.
    pub fn take_attach_ready(&mut self) -> bool {
        let Some(running) = &mut self.running else {
            return false;
        };
        let ready = running
            .debug_wait
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed));
        if ready {
            running.debug_wait = None;
        }
        ready
    }

    /// `path`의 `lang` 테스트를 돌릴 테스트 구성. 작업 폴더가 `path`를 품은 구성 가운데 가장 깊은 것(하위 폴더의
    /// Python 프로젝트 `backend/`·`api/`가 따로 구성을 가진다. 같은 깊이면 고른 구성), 없으면 고른 구성이 맞으면
    /// 그것, 아니면 맞는 첫 구성.
    fn config_for(
        &mut self,
        root: &Path,
        path: &Path,
        lang: ferrite_core::test_at::TestLang,
    ) -> Option<RunConfig> {
        use ferrite_core::test_at::TestLang;
        let fits = |tool: Tool| match lang {
            TestLang::Jvm => matches!(tool, Tool::Maven | Tool::Gradle),
            TestLang::Python => tool == Tool::Pytest,
            TestLang::Go => tool == Tool::Go,
            TestLang::Rust => tool == Tool::Cargo,
            TestLang::Cpp => tool == Tool::Ctest,
        };
        if self.root.as_deref() != Some(root) || self.configs.is_empty() {
            self.refresh(root);
        }
        let fitting = |c: &&RunConfig| Tool::of(&c.command).is_some_and(fits);
        self.configs
            .iter()
            .enumerate()
            .filter(|(_, c)| fitting(c))
            .filter_map(|(i, c)| {
                let dir = c.working_directory(root);
                path.starts_with(&dir)
                    .then(|| ((dir.components().count(), i == self.chosen), c))
            })
            .max_by_key(|(key, _)| *key)
            .map(|(_, c)| c)
            .or_else(|| self.configs.get(self.chosen).filter(fitting))
            .or_else(|| {
                self.configs
                    .iter()
                    .find(|c| Tool::of(&c.command).is_some_and(fits))
            })
            .cloned()
    }

    /// `path`의 `lang` 테스트를 돌리는 폴더: 그 테스트 구성의 작업 폴더, 구성이 없으면 `root`. 커서의 테스트
    /// 디버그(pytest)가 테스트 창으로 돌릴 때와 같은 폴더(노드 ID의 기준, 작업 폴더)로 띄우게 한다.
    pub fn test_dir(
        &mut self,
        root: &Path,
        path: &Path,
        lang: ferrite_core::test_at::TestLang,
    ) -> PathBuf {
        self.config_for(root, path, lang)
            .map_or_else(|| root.to_path_buf(), |c| c.working_directory(root))
    }

    fn try_run_at(
        &mut self,
        ctx: &egui::Context,
        root: &Path,
        path: &Path,
        text: &str,
        line: usize,
        debug: bool,
    ) -> Result<(), String> {
        use ferrite_core::test_at::{TestLang, test_at};
        if self.is_running() {
            return Err("테스트가 돌고 있습니다. 끝나거나 멈춘 뒤에 다시 하세요".into());
        }
        let lang = TestLang::of(path)
            .ok_or("Java·Kotlin·Python·Go·Rust·C·C++ 테스트 파일에서 돌릴 수 있습니다")?;
        if debug && lang != TestLang::Jvm {
            return Err("테스트 창은 Java·Kotlin 테스트만 디버거를 기다리게 띄웁니다".into());
        }
        if debug {
            jdwp_free()?;
        }
        let config = self.config_for(root, path, lang).ok_or(
            "이 파일의 테스트를 돌릴 테스트 구성(mvn test·gradle test·pytest·go test·cargo test·ctest)이 없습니다",
        )?;
        let tool = Tool::of(&config.command).ok_or("테스트 구성이 아닙니다")?;
        let dir = config.working_directory(root);
        let found = test_at(path, text, line, &dir).ok_or(
            "이 파일에서 테스트(@Test 메서드, test 함수, TestX, #[test], TEST(…))를 찾지 못했습니다",
        )?;
        let case = Case {
            suite: found.suite,
            name: found.name,
            outcome: Outcome::Passed,
            seconds: None,
            message: None,
            detail: String::new(),
            file: None,
            line: None,
            integration: false,
            // 작업을 알면 그 작업에만 `--tests`를 붙인다(명령의 `check`·`build` 같은 작업은 뺀다).
            task: (tool == Tool::Gradle)
                .then(|| test_report::gradle_test_task(path))
                .flatten(),
            previous: false,
            label: None,
            suite_label: None,
        };
        self.last = Some((config, tool, dir));
        self.run_only(ctx, root, vec![case], debug);
        Ok(())
    }

    /// 결과에서 고른 테스트만 마지막 구성으로 돌린다. 결과는 앞 결과에 넣는다(고르지 않은 테스트는 그대로).
    /// `debug`면 테스트 JVM이 디버거를 기다리게 띄운다(Maven·Gradle만).
    fn run_only(&mut self, ctx: &egui::Context, root: &Path, targets: Vec<Case>, debug: bool) {
        if self.is_running() {
            return;
        }
        let Some((config, tool, dir)) = self.last.clone() else {
            return;
        };
        let picked: Vec<&Case> = targets.iter().collect();
        let Some(mut line) = test_report::run_only(tool, &config.command, &picked, &dir) else {
            return;
        };
        if debug {
            let Some(debugged) = test_report::with_jvm_debug(tool, &line) else {
                return;
            };
            line = debugged;
        }
        self.start(ctx, root, config, Some(line));
        if let Some(running) = &mut self.running {
            running.targets = Some(targets);
            if debug {
                let listening = Arc::new(AtomicBool::new(false));
                watch_jdwp(Arc::downgrade(&listening), ctx.clone());
                running.debug_wait = Some(listening);
                push_limited(
                    &mut self.output,
                    &format!(
                        "[테스트 JVM이 {} 포트에서 디버거를 기다리면 붙습니다. 붙지 못하면 [멈춤]으로 끝내세요]\n",
                        ferrite_core::run::JDWP_PORT
                    ),
                );
            }
        }
    }

    /// 결과 트리: 묶음(클래스·모듈·패키지)마다 테스트. 실패가 있는 묶음은 펼쳐 둔다. 실패를 두 번 누르면
    /// 테스트 줄로 간다. 오른쪽 단추로 그 테스트나 묶음만 돌린다.
    fn tree_ui(&mut self, ui: &mut egui::Ui, root: &Path) -> Option<TestAction> {
        let can_run = !self.is_running() && self.last.is_some();
        let can_debug = can_run;
        // CTest의 테스트는 저마다 다른 프로세스라 묶음을 한 디버거로 띄우지 못한다.
        let can_debug_suite = can_run
            && self
                .last
                .as_ref()
                .is_some_and(|(_, tool, _)| *tool != Tool::Ctest);
        let mut suites: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (i, case) in self.cases.iter().enumerate() {
            suites.entry(&case.suite).or_default().push(i);
        }
        let mut picked = None;
        let mut jump = None;
        let mut run: Option<Vec<usize>> = None;
        let mut debug = None;
        let mut debug_suite = None;
        for (suite, indices) in suites {
            let failed = indices
                .iter()
                .filter(|&&i| self.cases[i].outcome == Outcome::Failed)
                .count();
            // 클래스의 `@DisplayName`이 있으면 그것을 보인다(묶음은 진짜 이름으로 가른다).
            let suite = indices
                .iter()
                .find_map(|&i| self.cases[i].suite_label.as_deref())
                .unwrap_or(suite);
            let title = if failed > 0 {
                egui::RichText::new(format!("{suite} (실패 {failed}/{})", indices.len()))
                    .color(ui.visuals().error_fg_color)
            } else {
                egui::RichText::new(format!("{suite} ({})", indices.len()))
            };
            let shown = egui::CollapsingHeader::new(title)
                .id_salt(("test_suite", suite))
                .default_open(failed > 0)
                .show(ui, |ui| {
                    for &i in &indices {
                        let case = &self.cases[i];
                        ui.horizontal(|ui| {
                            let (word, color) = outcome_label(ui, case.outcome);
                            ui.colored_label(color, word);
                            let time = case
                                .seconds
                                .map(|s| format!("  {s:.3}초"))
                                .unwrap_or_default();
                            let row = ui.selectable_label(
                                self.selected == Some(i),
                                format!("{}{}{time}", shown_name(case), runner_tag(case)),
                            );
                            if row.clicked() {
                                picked = Some(i);
                            }
                            if row.double_clicked() {
                                jump = Some(i);
                            }
                            row.context_menu(|ui| {
                                if ui
                                    .add_enabled(can_run, egui::Button::new("이 테스트만 돌리기"))
                                    .clicked()
                                {
                                    run = Some(vec![i]);
                                    ui.close();
                                }
                                if ui
                                    .add_enabled(can_debug, egui::Button::new("이 테스트 디버그"))
                                    .clicked()
                                {
                                    debug = Some(i);
                                    ui.close();
                                }
                            });
                        });
                    }
                });
            shown.header_response.context_menu(|ui| {
                if ui
                    .add_enabled(can_run, egui::Button::new("이 묶음만 돌리기"))
                    .clicked()
                {
                    run = Some(indices.clone());
                    ui.close();
                }
                // 이름이 빈 것은 묶음 전체다(`run_only`의 클래스 거르기, `debug_target`의 파일·클래스·패키지).
                if ui
                    .add_enabled(can_debug_suite, egui::Button::new("이 묶음 디버그"))
                    .clicked()
                {
                    debug_suite = Some(indices[0]);
                    ui.close();
                }
            });
        }
        if let Some(indices) = run {
            self.run_request = Some(indices.iter().map(|&i| self.cases[i].clone()).collect());
            ui.ctx().request_repaint();
        }
        if let Some(i) = picked {
            self.selected = Some(i);
        }
        if let (Some(i), Some((_, tool, dir))) = (debug, &self.last) {
            self.debug_request = Some((self.cases[i].clone(), *tool, dir.clone()));
            ui.ctx().request_repaint();
        }
        if let (Some(i), Some((_, tool, dir))) = (debug_suite, &self.last) {
            let suite = Case {
                name: String::new(),
                label: None,
                ..self.cases[i].clone()
            };
            self.debug_request = Some((suite, *tool, dir.clone()));
            ui.ctx().request_repaint();
        }
        let i = jump?;
        let case = &self.cases[i];
        let frames = test_report::frames(case);
        let frame = &frames[test_report::test_frame(case, &frames)?];
        self.go(root, frame)
    }

    fn detail_ui(&mut self, ui: &mut egui::Ui, root: &Path) -> Option<TestAction> {
        let case = self.selected.and_then(|i| self.cases.get(i))?.clone();
        ui.strong(format!("{}{}", shown_name(&case), runner_tag(&case)));
        // 표시 이름을 보이면 진짜 이름(거르는 이름)도 적는다.
        match (&case.label, &case.suite_label) {
            (None, None) => ui.weak(&case.suite),
            (Some(_), _) => ui.weak(format!("{}.{}", case.suite, case.name)),
            (None, Some(label)) => ui.weak(format!("{label} · {}", case.suite)),
        };
        ui.horizontal(|ui| {
            let (word, color) = outcome_label(ui, case.outcome);
            ui.colored_label(color, word);
            if let Some(s) = case.seconds {
                ui.weak(format!("{s:.3}초"));
            }
        });
        if let Some(message) = &case.message {
            ui.label(message);
        }
        let frames = test_report::frames(&case);
        let first = test_report::test_frame(&case, &frames);
        let mut go = None;
        if !frames.is_empty() {
            ui.separator();
            ui.weak("스택(눌러서 그 줄로)");
            // 긴 프레임은 한 줄로 자른다(전체는 아래 "전체").
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
            for (i, frame) in frames.iter().enumerate() {
                let text = egui::RichText::new(&frame.text).monospace();
                let text = if Some(i) == first {
                    text.strong()
                } else {
                    text
                };
                if ui.selectable_label(false, text).clicked() {
                    go = self.go(root, frame);
                }
            }
        }
        if !case.detail.trim().is_empty() {
            egui::CollapsingHeader::new("전체")
                .id_salt(("test_detail_text", case.suite.as_str(), case.name.as_str()))
                .show(ui, |ui| {
                    ui.add(
                        egui::TextEdit::multiline(&mut case.detail.as_str())
                            .code_editor()
                            .desired_width(f32::INFINITY),
                    );
                });
        }
        go
    }

    /// 프레임의 파일을 찾아 그 줄로 간다. 못 찾으면 상태에 알린다.
    fn go(&mut self, root: &Path, frame: &Frame) -> Option<TestAction> {
        let dir = self
            .last
            .as_ref()
            .map_or_else(|| root.to_path_buf(), |(_, _, dir)| dir.clone());
        match test_report::resolve(root, &dir, frame) {
            Some(path) => Some(TestAction::Go(
                crate::app::real_path(&path),
                frame.line.saturating_sub(1) as usize,
            )),
            None => {
                self.status = Some((
                    format!("프로젝트에서 {}을(를) 찾지 못했습니다", frame.file),
                    true,
                ));
                None
            }
        }
    }

    /// 시험용: 상태와 출력(시험이 깨졌을 때 까닭을 적는다).
    #[cfg(test)]
    pub fn report(&self) -> String {
        format!(
            "{:?}
{}",
            self.status, self.output
        )
    }

    /// 시험용: 이 결과를 받은 것처럼 보인다.
    #[cfg(test)]
    pub fn show_results(
        &mut self,
        config: RunConfig,
        dir: PathBuf,
        cases: Vec<Case>,
        output: &str,
    ) {
        let tool = Tool::of(&config.command).expect("테스트 명령");
        self.selected = cases.iter().position(|c| c.outcome == Outcome::Failed);
        let home = test_report::gradle_user_home(&config.env).unwrap_or_default();
        self.path_problem = test_report::gradle_path_problem(tool, &dir, &home, &cases, output);
        self.output = output.to_owned();
        self.cases = cases;
        self.last = Some((config, tool, dir));
    }
}

fn outcome_label(ui: &egui::Ui, outcome: Outcome) -> (&'static str, egui::Color32) {
    match outcome {
        Outcome::Passed => ("통과", crate::theme::passed(ui.visuals())),
        Outcome::Failed => ("실패", ui.visuals().error_fg_color),
        Outcome::Skipped => ("건너뜀", ui.visuals().weak_text_color()),
    }
}

/// 출력을 줄마다 읽어 보낸다. 문자 집합은 줄마다 맞춘다(Windows의 Maven·javac는 CP949로 쓴다).
fn read_lines(
    output: impl Read + Send + 'static,
    stdout: bool,
    tx: Sender<Msg>,
    ctx: egui::Context,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut reader = BufReader::new(output);
        let mut bytes = Vec::new();
        while reader.read_until(b'\n', &mut bytes).is_ok_and(|n| n > 0) {
            let line = ferrite_core::text_file::decode(&bytes)
                .map(|c| c.text)
                .unwrap_or_else(|_| String::from_utf8_lossy(&bytes).into_owned());
            if tx
                .send(Msg::Line(
                    line.trim_end_matches(['\r', '\n']).to_owned(),
                    stdout,
                ))
                .is_err()
            {
                return;
            }
            ctx.request_repaint();
            bytes.clear();
        }
    })
}

fn push_limited(output: &mut String, text: &str) {
    output.push_str(text);
    if output.len() > OUTPUT_LIMIT {
        let mut cut = output.len() - OUTPUT_LIMIT;
        while !output.is_char_boundary(cut) {
            cut += 1;
        }
        output.drain(..cut);
    }
}

/// 결과 트리에 보일 테스트 이름: `@DisplayName`이 있으면 그것.
fn shown_name(case: &Case) -> &str {
    case.label.as_deref().unwrap_or(&case.name)
}

/// 결과 트리에서 테스트 이름 뒤에 붙이는 표시: Maven 통합 테스트 단계(Failsafe)에서 돈 것, 이번에 돌지 못해
/// (빌드가 깨짐) 앞 실행의 결과를 남긴 것.
fn runner_tag(case: &Case) -> String {
    let mut tag = String::new();
    if case.integration {
        tag.push_str("  (통합)");
    }
    if case.previous {
        tag.push_str("  (앞 결과)");
    }
    tag
}

/// 프로세스와 그 자식을 모두 끝낸다(셸 → Maven → JVM).
fn kill_tree(pid: u32) {
    #[cfg(windows)]
    let mut command = {
        let mut command = Command::new("taskkill");
        command.args(["/T", "/F", "/PID", &pid.to_string()]);
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut command = Command::new("kill");
        command.args(["-TERM", "--", &format!("-{pid}")]);
        command
    };
    ferrite_lsp::client::hide_console(&mut command);
    let _ = command.stdout(Stdio::null()).stderr(Stdio::null()).status();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn case(name: &str, outcome: Outcome, integration: bool, task: Option<&str>) -> Case {
        Case {
            suite: "com.example.board.BoardIT".into(),
            name: name.into(),
            outcome,
            integration,
            task: task.map(str::to_owned),
            previous: false,
            label: None,
            suite_label: None,
            seconds: None,
            message: None,
            detail: String::new(),
            file: None,
            line: None,
        }
    }

    #[test]
    fn 다시_돌린_결과는_돌린_곳까지_같은_것에만_덮어_쓴다() {
        // 같은 통합 테스트를 Surefire·Failsafe가 둘 다 돌렸다. 다시 돌린 Failsafe의 것은 Failsafe의 것에만 덮어 쓴다.
        let mut cases = vec![
            case("savesWrong", Outcome::Failed, false, None),
            case("savesWrong", Outcome::Failed, true, None),
            case("checks", Outcome::Failed, false, Some(":app:test")),
        ];
        test_report::merge_rerun(
            &mut cases,
            vec![
                case("savesWrong", Outcome::Passed, true, None),
                case(
                    "checks",
                    Outcome::Passed,
                    false,
                    Some(":app:integrationTest"),
                ),
            ],
        );
        let seen: Vec<(bool, Option<&str>, Outcome)> = cases
            .iter()
            .map(|c| (c.integration, c.task.as_deref(), c.outcome))
            .collect();
        assert_eq!(
            seen,
            [
                (false, None, Outcome::Failed),
                (true, None, Outcome::Passed),
                (false, Some(":app:test"), Outcome::Failed),
                (false, Some(":app:integrationTest"), Outcome::Passed),
            ]
        );
        assert_eq!(runner_tag(&cases[1]), "  (통합)");
        assert_eq!(runner_tag(&cases[0]), "");
        let mut kept = cases[1].clone();
        kept.previous = true;
        assert_eq!(runner_tag(&kept), "  (통합)  (앞 결과)");
    }

    #[test]
    fn 커서의_테스트_디버그는_테스트_구성의_작업_폴더로_띄운다() {
        use ferrite_core::test_at::TestLang;
        let root = std::env::temp_dir().join(format!("ferrite-test-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".ferrite")).unwrap();
        std::fs::write(
            root.join(ferrite_core::run::CUSTOM_FILE),
            "[[run]]\nname = \"백엔드 테스트\"\ncommand = \"python -m pytest\"\ncwd = \"backend\"\n",
        )
        .unwrap();
        let mut panel = TestPanel::default();
        let test = root.join("backend/tests/test_api.py");
        assert_eq!(
            panel.test_dir(&root, &test, TestLang::Python),
            root.join("backend")
        );
        // 맞는 테스트 구성이 없으면 루트.
        assert_eq!(panel.test_dir(&root, &test, TestLang::Go), root);
        let _ = std::fs::remove_dir_all(&root);

        // 사용자 구성 없이 자동으로 만든 하위 폴더 구성이 둘이면, 그 파일을 품은 폴더의 구성.
        for dir in ["api", "backend"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            std::fs::write(root.join(dir).join("requirements.txt"), "").unwrap();
            std::fs::write(root.join(dir).join("pytest.ini"), "").unwrap();
        }
        let mut panel = TestPanel::default();
        for dir in ["api", "backend"] {
            let test = root.join(dir).join("tests/test_api.py");
            assert_eq!(
                panel.test_dir(&root, &test, TestLang::Python),
                root.join(dir)
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn 묶음의_오른쪽_단추로_그_묶음_전체를_디버그한다() {
        use egui_kittest::kittest::Queryable;
        let root = std::env::temp_dir();
        let mut panel = TestPanel::default();
        let config = RunConfig {
            name: "gradle test".into(),
            command: "gradle test".into(),
            cwd: None,
            env: Default::default(),
        };
        let mut failed = case("adds()", Outcome::Failed, false, Some(":app:test"));
        failed.label = Some("두 수를 더한다".into());
        let cases = vec![
            failed,
            case("lists()", Outcome::Passed, false, Some(":app:test")),
        ];
        panel.show_results(config, root.clone(), cases, "");
        // 한글 글꼴은 다음 화면부터 쓰이므로 첫 화면은 글꼴만 둔다(앱은 시작할 때 둔다).
        let mut harness = egui_kittest::Harness::new_ui_state(
            |ui, (fonts, panel): &mut (bool, TestPanel)| {
                if !std::mem::replace(fonts, true) {
                    crate::fonts::install_korean_font(ui.ctx());
                    return;
                }
                panel.ui(ui, Some(&std::env::temp_dir()));
            },
            (false, panel),
        );
        harness.run();
        harness
            .get_by_label("com.example.board.BoardIT (실패 1/2)")
            .click_secondary();
        harness.run();
        harness.get_by_label("이 묶음 디버그").click();
        harness.run();
        // 이름이 빈 것(묶음 전체)을 첫 테스트가 돈 곳(Gradle 작업)과 함께 넘긴다.
        let (suite, tool, dir) = harness
            .state_mut()
            .1
            .take_debug_request()
            .expect("디버그 요청");
        assert_eq!(
            (
                suite.suite.as_str(),
                suite.name.as_str(),
                suite.label,
                suite.task.as_deref()
            ),
            ("com.example.board.BoardIT", "", None, Some(":app:test"))
        );
        assert_eq!((tool, dir), (Tool::Gradle, root));
    }
}
