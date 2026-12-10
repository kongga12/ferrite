//! 파일 변경 감시. 화면용(`FsWatcher`)은 열린 문서의 폴더와 펼친 트리 폴더만 비재귀로 감시한다
//! (저장소 전체를 재귀로 감시하면 Linux inotify 감시 개수 한도에 걸릴 수 있다).
//! 언어 서버에 알릴 프로젝트 전체 감시는 `ProjectWatcher`가 따로 한다.

use std::cell::Cell;
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use eframe::egui;
use ferrite_lsp::watch::FileChange;
use notify::event::ModifyKind;
use notify::{EventKind, RecursiveMode, Watcher};

/// 감시를 걸고 푸는 일을 맡는 스레드. notify의 Windows 구현은 `watch()`가 감시 스레드의 답을 시간 제한 없이
/// 기다리고, 감시 스레드는 감시를 풀 때 완료를 끝없이 기다릴 수 있다. 화면 스레드에서 바로 부르면 앱이 굳을 수
/// 있어(Windows CI의 앱 시험이 2시간 넘게 멈춘 적이 있다) 여기서 부르고 답은 `WATCH_WAIT`까지만 기다린다.
/// 그 안에 답이 없으면 막힌 것으로 보고 그 뒤로는 기다리지 않는다(감시는 그대로 맡긴다).
struct WatchThread {
    commands: Sender<(WatchCommand, Sender<notify::Result<()>>)>,
    wait: Duration,
    stuck: Cell<bool>,
}

enum WatchCommand {
    Watch(PathBuf, RecursiveMode),
    Unwatch(PathBuf),
}

/// 평소 감시 걸기는 수 ms다. 넘으면 막힌 것으로 본다.
const WATCH_WAIT: Duration = Duration::from_secs(2);

impl WatchThread {
    fn new(handler: impl notify::EventHandler) -> notify::Result<Self> {
        let mut watcher = notify::recommended_watcher(handler)?;
        Self::spawn(WATCH_WAIT, move |command| match command {
            WatchCommand::Watch(path, mode) => watcher.watch(&path, mode),
            WatchCommand::Unwatch(path) => watcher.unwatch(&path),
        })
    }

    /// `apply`를 스레드에서 차례로 부른다. 보내는 쪽이 사라지면 `apply`(감시자)를 버리고 끝난다.
    fn spawn(
        wait: Duration,
        mut apply: impl FnMut(WatchCommand) -> notify::Result<()> + Send + 'static,
    ) -> notify::Result<Self> {
        let (commands, received) = channel::<(WatchCommand, Sender<notify::Result<()>>)>();
        std::thread::Builder::new()
            .name("ferrite-watch".into())
            .spawn(move || {
                for (command, answer) in received {
                    let _ = answer.send(apply(command));
                }
            })
            .map_err(notify::Error::io)?;
        Ok(Self {
            commands,
            wait,
            stuck: Cell::new(false),
        })
    }

    fn send(&self, command: WatchCommand) -> notify::Result<()> {
        let (answer, result) = channel();
        if self.commands.send((command, answer)).is_err() {
            return Err(notify::Error::generic("감시 스레드가 끝났습니다"));
        }
        if self.stuck.get() {
            return Ok(());
        }
        result.recv_timeout(self.wait).unwrap_or_else(|_| {
            self.stuck.set(true);
            Err(notify::Error::generic("감시 스레드가 답하지 않습니다"))
        })
    }

    fn watch(&self, path: &Path, mode: RecursiveMode) -> notify::Result<()> {
        self.send(WatchCommand::Watch(path.to_path_buf(), mode))
    }

    fn unwatch(&self, path: &Path) -> notify::Result<()> {
        self.send(WatchCommand::Unwatch(path.to_path_buf()))
    }

    /// 감시 스레드가 답하지 않아 그 뒤의 걸기·풀기를 기다리지 않는 중인지.
    fn stuck(&self) -> bool {
        self.stuck.get()
    }
}

pub struct FsWatcher {
    watcher: WatchThread,
    events: Receiver<notify::Result<notify::Event>>,
    watched: HashSet<PathBuf>,
}

impl FsWatcher {
    /// 변경이 생기면 화면을 다시 그리도록 `ctx`를 깨운다.
    pub fn new(ctx: egui::Context) -> notify::Result<Self> {
        let (tx, events) = channel();
        let watcher = WatchThread::new(move |event| {
            // 받는 쪽이 이미 없으면(앱 종료 중) 버린다.
            let _ = tx.send(event);
            ctx.request_repaint();
        })?;
        Ok(Self {
            watcher,
            events,
            watched: HashSet::new(),
        })
    }

    /// 감시 목록을 `dirs`와 같게 맞춘다. 감시에 실패한 폴더(삭제됨 등)도 목록에 남겨 매번 다시 시도하지 않는다.
    // ponytail: 매 프레임 호출. 폴더가 수천 개로 늘면 변경이 있을 때만 맞추도록.
    pub fn sync(&mut self, dirs: HashSet<PathBuf>) {
        for gone in self.watched.difference(&dirs).cloned().collect::<Vec<_>>() {
            let _ = self.watcher.unwatch(&gone);
            self.watched.remove(&gone);
        }
        for dir in dirs {
            if !self.watched.contains(&dir) {
                let _ = self.watcher.watch(&dir, RecursiveMode::NonRecursive);
                self.watched.insert(dir);
            }
        }
    }

    /// 감시 스레드가 막혔는지(그 뒤로 새로 거는 감시는 걸리지 않을 수 있다).
    pub fn stuck(&self) -> bool {
        self.watcher.stuck()
    }

    /// 시험용: 감시 스레드가 막힌 것으로 둔다.
    #[cfg(test)]
    pub fn mark_stuck(&self) {
        self.watcher.stuck.set(true);
    }

    /// 마지막 호출 이후 내용·이름이 바뀐 경로들. 읽기 접근 이벤트는 뺀다.
    pub fn changed_paths(&self) -> HashSet<PathBuf> {
        self.events
            .try_iter()
            .filter_map(Result::ok)
            .filter(|e| !matches!(e.kind, EventKind::Access(_)))
            .flat_map(|e| e.paths)
            .collect()
    }
}

/// 프로젝트 전체에서 이름만 보고 감시하지 않는 폴더(버전 관리·의존성·도구, `target`). 바뀜이 많고 언어 서버가
/// 볼 일이 없다. `bin`·`build`·`out`은 이름으로 빼지 않고 빌드 결과물(`project_search::build_outputs`)일 때만
/// 뺀다(Python·Go의 `bin` 스크립트, `docs/build`는 소스다).
const SKIP_DIRS: [&str; 4] = [".git", ".gradle", "node_modules", "target"];

/// 프로젝트 밖에서 이보다 얕은 폴더(홈 아래면 홈부터, 아니면 드라이브부터 센 깊이)는 감시하지 않는다.
/// TS 서버는 프로젝트 밖 파일들의 공통 부모로 `C:\Users\<이름>\AppData` 같은 넓은 폴더를 등록하기도 한다.
/// 타입 캐시는 충분히 깊다(`AppData\Local\Microsoft\TypeScript\7.0`, `~/.cache/typescript/7.0`).
const MIN_OUTSIDE_DEPTH: usize = 3;

/// `path`가 `dir` 아래(같은 것 포함)인지. Windows는 대소문자를 가리지 않는다(TS 서버는 소문자 경로도 보낸다).
fn under(path: &Path, dir: &Path) -> bool {
    if cfg!(windows) {
        let lower = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
        lower(path).starts_with(lower(dir))
    } else {
        path.starts_with(dir)
    }
}

/// 홈 아래면 홈부터, 아니면 드라이브(루트)부터 센 폴더 깊이.
fn outside_depth(dir: &Path) -> usize {
    let depth = |p: &Path| {
        p.components()
            .filter(|c| matches!(c, Component::Normal(_)))
            .count()
    };
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    match home.map(PathBuf::from).filter(|home| under(dir, home)) {
        Some(home) => depth(dir).saturating_sub(depth(&home)),
        None => depth(dir),
    }
}

/// 프로젝트 전체 감시. 에이전트·git·다른 도구가 디스크에 쓴 것을 언어 서버에 알리는 데 쓴다.
/// Windows·macOS는 재귀 감시 하나로 보고, Linux는 inotify 감시 수 한도 때문에 뺄 폴더를 건너뛰며
/// 폴더마다 감시한다(새로 생긴 폴더도 더한다).
/// 서버가 감시를 등록한 프로젝트 밖 폴더(TS 서버의 타입 캐시 등)도 재귀로 본다(`watch_outside`).
pub struct ProjectWatcher {
    watcher: WatchThread,
    events: Receiver<notify::Result<notify::Event>>,
    root: PathBuf,
    outside: BTreeSet<PathBuf>,
    /// 빌드 결과물 폴더. 설정 파일(`project_search::OUTPUT_CONFIGS`)이 바뀌면 다시 구한다.
    outputs: Vec<PathBuf>,
}

impl ProjectWatcher {
    pub fn new(root: &Path, ctx: egui::Context) -> notify::Result<Self> {
        let (tx, events) = channel();
        let watcher = WatchThread::new(move |event| {
            let _ = tx.send(event);
            ctx.request_repaint();
        })?;
        let mut this = Self {
            watcher,
            events,
            root: root.to_path_buf(),
            outside: BTreeSet::new(),
            outputs: ferrite_core::project_search::build_outputs(root),
        };
        if cfg!(target_os = "linux") {
            this.watch_tree(root);
        } else {
            this.watcher.watch(root, RecursiveMode::Recursive)?;
        }
        Ok(this)
    }

    /// 이 폴더와 그 아래 폴더마다 감시를 건다(뺄 폴더 아래로는 들어가지 않는다).
    // ponytail: 화면 스레드에서 폴더를 다 돈다. 폴더가 수만 개인 저장소에서 느리면 별도 스레드로.
    fn watch_tree(&mut self, dir: &Path) {
        let mut stack = vec![dir.to_path_buf()];
        while let Some(dir) = stack.pop() {
            if self
                .watcher
                .watch(&dir, RecursiveMode::NonRecursive)
                .is_err()
            {
                continue;
            }
            for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
                if entry.file_type().is_ok_and(|t| t.is_dir())
                    && !SKIP_DIRS.iter().any(|s| entry.file_name() == *s)
                    && !self.built(&entry.path())
                {
                    stack.push(entry.path());
                }
            }
        }
    }

    /// 서버가 등록한 감시 폴더(`LanguageServer::watched_dirs`) 중 프로젝트 밖의 것도 재귀로 감시한다(바뀐
    /// 것만 다시 건다). TS 서버는 받은 타입을 프로젝트 밖 캐시에 두고, 그 바뀜을 알려야 받는 중에 읽은 타입
    /// 파일을 다시 읽는다. 프로젝트 안(이미 본다), 프로젝트를 품은 폴더와 너무 얕은 폴더(넓다)는 뺀다.
    // ponytail: 감시를 걸지 못한 폴더(아직 없음)는 등록이 바뀔 때까지 다시 걸지 않는다.
    pub fn watch_outside(&mut self, dirs: impl IntoIterator<Item = PathBuf>) {
        let dirs: BTreeSet<PathBuf> = dirs
            .into_iter()
            .filter(|d| {
                !under(d, &self.root)
                    && !under(&self.root, d)
                    && outside_depth(d) >= MIN_OUTSIDE_DEPTH
            })
            .collect();
        // 다른 것 아래의 폴더는 재귀 감시가 이미 덮는다.
        let dirs: BTreeSet<PathBuf> = dirs
            .iter()
            .filter(|d| !dirs.iter().any(|o| o != *d && under(d, o)))
            .cloned()
            .collect();
        if dirs == self.outside {
            return;
        }
        for gone in self.outside.difference(&dirs) {
            let _ = self.watcher.unwatch(gone);
        }
        for new in dirs.difference(&self.outside) {
            let _ = self.watcher.watch(new, RecursiveMode::Recursive);
        }
        self.outside = dirs;
    }

    fn built(&self, path: &Path) -> bool {
        self.outputs.iter().any(|output| path.starts_with(output))
    }

    /// 감시 스레드가 막혔는지(그 뒤로 새로 거는 감시는 걸리지 않을 수 있다).
    pub fn stuck(&self) -> bool {
        self.watcher.stuck()
    }

    /// 시험용: 감시 스레드가 막힌 것으로 둔다.
    #[cfg(test)]
    pub fn mark_stuck(&self) {
        self.watcher.stuck.set(true);
    }

    fn ignored(&self, path: &Path) -> bool {
        match path.strip_prefix(&self.root) {
            Ok(relative) => {
                relative
                    .components()
                    .any(|c| SKIP_DIRS.iter().any(|s| c.as_os_str() == *s))
                    || self.built(path)
            }
            Err(_) => !self.outside.iter().any(|d| under(path, d)),
        }
    }

    /// 마지막 호출 이후 바뀐 것(같은 경로는 한 번). 종류는 지금 디스크 상태로 정한다:
    /// 없으면 지움, 만들기·이름 바꾸기 알림이 있었으면 만듦, 아니면 바뀜.
    pub fn changes(&mut self) -> Vec<(PathBuf, FileChange)> {
        let mut paths = BTreeSet::new();
        let mut created = HashSet::new();
        for event in self.events.try_iter().filter_map(Result::ok) {
            if matches!(event.kind, EventKind::Access(_)) {
                continue;
            }
            let create = matches!(
                event.kind,
                EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(_))
            );
            for path in event.paths {
                if self.ignored(&path) {
                    continue;
                }
                if create {
                    created.insert(path.clone());
                }
                paths.insert(path);
            }
        }
        let config = paths.iter().any(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| ferrite_core::project_search::OUTPUT_CONFIGS.contains(&n))
        });
        if config {
            self.outputs = ferrite_core::project_search::build_outputs(&self.root);
        }
        let mut changes = Vec::new();
        for path in paths {
            let change = if !path.exists() {
                FileChange::Deleted
            } else if created.contains(&path) {
                FileChange::Created
            } else {
                FileChange::Changed
            };
            // 프로젝트 밖은 재귀 감시라 새 폴더를 notify가 더한다.
            if cfg!(target_os = "linux")
                && change == FileChange::Created
                && path.starts_with(&self.root)
                && path.is_dir()
            {
                self.watch_tree(&path);
            }
            changes.push((path, change));
        }
        changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn 감시_스레드가_막혀도_화면_스레드는_잠깐만_기다린다() {
        // 평소에는 답(실패 포함)을 그대로 돌려준다.
        let normal = WatchThread::spawn(Duration::from_secs(5), |command| match command {
            WatchCommand::Watch(..) => Ok(()),
            WatchCommand::Unwatch(_) => Err(notify::Error::generic("없음")),
        })
        .unwrap();
        assert!(
            normal
                .watch(Path::new("a"), RecursiveMode::NonRecursive)
                .is_ok()
        );
        assert!(normal.unwatch(Path::new("a")).is_err());

        // 감시를 풀다 영영 멈추는 감시 스레드(notify Windows의 `stop_watch`).
        let stuck = WatchThread::spawn(Duration::from_millis(200), |_| {
            loop {
                std::thread::park();
            }
        })
        .unwrap();
        let started = Instant::now();
        assert!(stuck.unwatch(Path::new("a")).is_err());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "기다림 제한을 넘김"
        );
        // 막힌 것을 안 뒤로는 기다리지 않는다.
        let started = Instant::now();
        let _ = stuck.watch(Path::new("b"), RecursiveMode::NonRecursive);
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    /// `want`가 나올 때까지 모은다.
    fn wait_for(
        watcher: &mut ProjectWatcher,
        want: &(PathBuf, FileChange),
    ) -> Vec<(PathBuf, FileChange)> {
        let started = Instant::now();
        let mut seen = Vec::new();
        while !seen.contains(want) {
            seen.extend(watcher.changes());
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "{want:?}가 오지 않음: {seen:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        seen
    }

    #[test]
    fn 프로젝트의_바뀐_파일을_모으고_빌드_결과물은_뺀다() {
        let dir = std::env::temp_dir().join(format!("ferrite-watch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src/a")).unwrap();
        fs::create_dir_all(dir.join("target/classes")).unwrap();
        // Gradle이 출력 폴더를 `gen`으로 바꿨다. `build`·`bin`은 이름만 같은 소스다.
        fs::write(
            dir.join("build.gradle.kts"),
            "layout.buildDirectory = file(\"gen\")
",
        )
        .unwrap();
        fs::create_dir_all(dir.join("gen/classes")).unwrap();
        fs::create_dir_all(dir.join("docs/build")).unwrap();
        fs::create_dir_all(dir.join("tools/bin")).unwrap();
        fs::create_dir_all(dir.join("rs/.cargo")).unwrap();
        fs::create_dir_all(dir.join("rs/out")).unwrap();
        fs::write(dir.join("rs/Cargo.toml"), "[package]\nname = \"rs\"\n").unwrap();
        let root = crate::app::real_path(&dir);
        let mut watcher = ProjectWatcher::new(&root, egui::Context::default()).unwrap();

        let java = root.join("src").join("a").join("A.java");
        fs::write(root.join("target/classes/A.class"), "x").unwrap();
        fs::write(root.join("gen/classes/A.class"), "x").unwrap();
        fs::write(&java, "class A {}").unwrap();
        let script = root.join("tools").join("bin").join("run.sh");
        fs::write(&script, "echo").unwrap();
        let guide = root.join("docs").join("build").join("guide.md");
        fs::write(&guide, "# 안내").unwrap();
        // 셋이 한 번에 올 수 있으니 다 올 때까지 함께 모은다.
        let wants = [
            (java.clone(), FileChange::Created),
            (script, FileChange::Created),
            (guide, FileChange::Created),
        ];
        let started = Instant::now();
        let mut seen = Vec::new();
        while !wants.iter().all(|want| seen.contains(want)) {
            seen.extend(watcher.changes());
            assert!(started.elapsed() < Duration::from_secs(10), "{seen:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            seen.iter()
                .all(|(p, _)| !p.starts_with(root.join("target"))
                    && !p.starts_with(root.join("gen"))),
            "{seen:?}"
        );

        // 새로 만든 폴더 안의 파일도 본다(Linux는 폴더마다 감시를 더한다).
        let new_dir = root.join("src").join("b");
        fs::create_dir_all(&new_dir).unwrap();
        wait_for(&mut watcher, &(new_dir.clone(), FileChange::Created));
        let mapper = new_dir.join("BoardMapper.xml");
        fs::write(&mapper, "<mapper/>").unwrap();
        wait_for(&mut watcher, &(mapper, FileChange::Created));

        fs::remove_file(&java).unwrap();
        wait_for(&mut watcher, &(java, FileChange::Deleted));

        // 설정 파일이 바뀌면 빌드 결과물을 다시 구한다(`.classpath`의 출력 폴더 `classes`).
        fs::create_dir_all(root.join("classes")).unwrap();
        let classpath = root.join(".classpath");
        fs::write(
            &classpath,
            r#"<classpath><classpathentry kind="output" path="classes"/></classpath>"#,
        )
        .unwrap();
        wait_for(&mut watcher, &(classpath, FileChange::Created));
        fs::write(root.join("classes/A.class"), "x").unwrap();
        let after = root.join("src").join("a").join("B.java");
        fs::write(&after, "class B {}").unwrap();
        let seen = wait_for(&mut watcher, &(after, FileChange::Created));
        assert!(
            seen.iter()
                .all(|(p, _)| !p.starts_with(root.join("classes"))),
            "{seen:?}"
        );

        // `.cargo/config.toml`이 빌드 폴더를 옮겨도 다시 구한다.
        let cargo_config = root.join("rs").join(".cargo").join("config.toml");
        fs::write(&cargo_config, "[build]\ntarget-dir = \"out\"\n").unwrap();
        wait_for(&mut watcher, &(cargo_config, FileChange::Created));
        fs::write(root.join("rs/out/lib.rlib"), "x").unwrap();
        let after = root.join("src").join("a").join("C.java");
        fs::write(&after, "class C {}").unwrap();
        let seen = wait_for(&mut watcher, &(after, FileChange::Created));
        assert!(
            seen.iter()
                .all(|(p, _)| !p.starts_with(root.join("rs").join("out"))),
            "{seen:?}"
        );
        drop(watcher);
        crate::app::remove_project(&dir);
    }

    #[test]
    fn 서버가_등록한_프로젝트_밖_폴더도_감시하되_넓은_폴더는_뺀다() {
        let dir = std::env::temp_dir().join(format!("ferrite-watch-out-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let base = crate::app::real_path(&dir);
        let root = base.join("project");
        // TS 서버의 타입 캐시처럼 node_modules 아래에 받은 타입이 있다.
        let cache = base.join("cache");
        let types = cache.join("node_modules").join("@types").join("jquery");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(&types).unwrap();
        let mut watcher = ProjectWatcher::new(&root, egui::Context::default()).unwrap();
        let shallow = base.ancestors().last().unwrap().join("ferrite-shallow");
        watcher.watch_outside([
            cache.join("node_modules"), // 캐시 감시가 덮는다
            cache.clone(),
            base.clone(),     // 프로젝트를 품었다
            root.join("src"), // 이미 본다
            shallow,          // 너무 얕다
        ]);
        assert_eq!(watcher.outside, BTreeSet::from([cache.clone()]));

        fs::write(base.join("other.txt"), "x").unwrap();
        let typing = types.join("index.d.ts");
        fs::write(&typing, "declare var $: any;").unwrap();
        let seen = wait_for(&mut watcher, &(typing.clone(), FileChange::Created));
        // 넓은 폴더(`base`)의 바뀜은 오지 않는다. 프로젝트 안의 것은 와도 된다: macOS(FSEvents)는 감시를
        // 걸기 직전에 만든 `project`·`project/src`의 만듦을 늦게 알리기도 한다.
        assert!(
            seen.iter()
                .all(|(p, _)| p.starts_with(&cache) || p.starts_with(&root)),
            "{seen:?}"
        );
        // 다시 쓴 것은 macOS(FSEvents)에서 만듦 표시가 이어 붙어 만듦으로 올 수 있어, 어느 OS에서나
        // 같게 나오는 지움으로 다음 바뀜을 본다.
        fs::remove_file(&typing).unwrap();
        wait_for(&mut watcher, &(typing, FileChange::Deleted));

        // 등록이 사라지면 감시를 푼다.
        watcher.watch_outside([]);
        assert!(watcher.outside.is_empty());
        drop(watcher);
        crate::app::remove_project(&dir);
    }
}
