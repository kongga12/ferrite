//! 디버거: 디버그 세션 하나와 그 화면(도구 막대·호출 스택·변수 창, 디버그 출력 창).
//! 멈추면 호출 스택과 맨 위 프레임의 변수를 스스로 불러오고, 앱에 멈춘 자리를 알린다.
//! 로컬 파일이 없는 스크립트(브라우저 화면의 인라인 스크립트)는 어댑터에서 내용을 받아 임시 폴더에
//! 담아 읽기 전용으로 연다. 그 파일에 건 중단점은 원래 소스로 건다.
//! js-debug면 그 스크립트를 만든 JSP를 내용으로 찾아, JSP에 건 중단점을 화면 스크립트의 줄로 바꿔 걸고 멈춘
//! 자리도 JSP의 줄로 보인다. 화면에 인라인 스크립트가 여럿이면(Tiles·`<jsp:include>`·`<script>` 여럿) 블록마다
//! 그것을 만든 JSP를 찾는다. 블록의 글은 js-debug의 CDP 프록시로 받은 화면의 원래 HTML에서 잘라 낸다(원래
//! HTML을 주지 않는 프레임 안 화면은 브라우저의 디버거에서 블록마다 받는다).
//! 화면을 불러올 때 도는 코드에 건 JSP 중단점도 걸리게 화면마다 처음 맞춘 뒤 한 번 다시 부른다.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use eframe::egui::text_selection::{
    CCursorRange, TextCursorState, accesskit_text, text_cursor_state, visuals,
};
use ferrite_core::console_link;
use ferrite_core::debug_config::{self, CustomAdapter, DebugConfig};
use ferrite_core::search;
use ferrite_core::test_report::{Frame, without_json};
use ferrite_dap::cdp::{self, Proxy};
use ferrite_dap::page_lines::{self, PageMap};
use ferrite_dap::{
    Adapter, Breakpoint, BreakpointState, DebugEvent, DebugSession, Launch, Scope, Source,
    StackFrame, State, Variable, adapters, types,
};
use ferrite_term::Step as FindStep;
use serde_json::{Value, json};

use crate::terminal_ui::{COPY, FIND, Find, Matches};

/// 디버그 출력 창에 남길 최대 글자 수(넘으면 앞에서 버린다).
// ponytail: 문자열 하나에 이어 붙인다. 출력이 아주 많으면 줄 단위 가상 스크롤로 바꾼다.
const CONSOLE_LIMIT: usize = 1 << 20;
/// 멈춤을 누른 뒤 어댑터가 대상을 끝내고 알려 주기를 기다리는 시간. 넘으면 어댑터를 끝낸다.
const STOP_GRACE: Duration = Duration::from_secs(3);
/// 어댑터가 띄우기·붙기에 이만큼 답하지 않으면 알린다. java-debug가 띄운 JVM을 기다리는 10초보다 길다.
const SLOW_START: Duration = Duration::from_secs(20);

/// 응답을 기다리는 요청.
enum Request {
    Threads,
    StackTrace,
    Scopes,
    Variables(i64),
    Evaluate(String),
    /// 그 세션이 불러온 스크립트 목록("화면 스크립트").
    LoadedSources(u64),
    /// 로컬 파일이 없는 소스의 내용.
    Source(Source),
    /// 화면(열쇠)의 인라인 스크립트 글들. js-debug는 같은 화면의 스크립트를 하나만 남겨 내용을 다 줄 수
    /// 없으므로 화면에서 읽는다(CDP 프록시로 원래 HTML을 받지 못할 때).
    PageScripts(String),
    /// 그 세션의 js-debug CDP 프록시 주소(그 세션의 화면을 다룬다: 원래 HTML, 다시 부르기).
    CdpProxy(u64),
}

/// 로컬 파일이 없는 소스를 담아 두는 폴더(이 앱 프로세스의 것). 앱을 닫을 때 지운다.
pub fn sources_dir() -> PathBuf {
    std::env::temp_dir().join(format!("ferrite-debug-sources-{}", std::process::id()))
}

/// 디버그 창이 이만큼 넓으면 호출 스택과 변수를 나란히 둔다.
const SIDE_BY_SIDE: f32 = 600.0;

/// 어댑터에 내용을 물어야 하는 소스(로컬 파일이 없다). 기계어는 묻지 않는다: 호출 스택에 늘 있는 C 런타임 함수의 것을
/// 물으면 codelldb(1.12.3, Windows)가 접근 위반으로 죽어 세션이 끊긴다.
fn is_remote(source: &Source) -> bool {
    source.source_reference > 0
        && source.origin.as_deref() != Some("disassembly")
        && !source
            .path
            .as_ref()
            .is_some_and(|p| p.is_absolute() && p.is_file())
}

/// java-debug가 준 라이브러리·JDK 클래스의 주소(`jdt://contents/…/Integer.class?=…`). 파일이 아니라 jdt.ls에 내용을
/// 물어야 한다.
fn class_uri(source: &Source) -> Option<&str> {
    source
        .path
        .as_ref()?
        .to_str()
        .filter(|path| path.starts_with("jdt:"))
}

/// jdt.ls가 소스 대신 디컴파일한 글에 붙이는 첫 줄의 앞. 원래 소스와 줄이 맞지 않는다.
const DECOMPILED: &str = "// Source code is decompiled";

/// 디컴파일한 글에서 멈춘 메서드(`InvocableHandlerMethod.doInvoke(Object[])`)를 선언한 줄(0부터). 못 찾으면 0.
/// 오버로드는 매개변수 수, 그다음 맞는 형 이름 수로 고른다.
fn declaration_line(content: &str, frame: &str) -> usize {
    let (path, parameters) = frame.split_once('(').unwrap_or((frame, ""));
    let (class, method) = path.rsplit_once('.').unwrap_or(("", path));
    let constructor = method == "<init>";
    let name = match method {
        "<init>" => class.rsplit(['.', '$']).next().unwrap_or(class),
        "<clinit>" => "static",
        // 람다는 품은 메서드를 보인다: `lambda$list$0`.
        _ => method
            .strip_prefix("lambda$")
            .and_then(|rest| rest.split('$').next())
            .unwrap_or(method),
    };
    let wanted = split_parameters(parameters.split(')').next().unwrap_or_default());
    let mut best = None;
    for (i, line) in content.lines().enumerate() {
        let line = line.trim();
        if !line.ends_with('{') {
            continue;
        }
        if method == "<clinit>" {
            if line == "static {" {
                return i;
            }
            continue;
        }
        let Some(at) = line.find(&format!("{name}(")) else {
            continue;
        };
        // 선언이면 이름 앞에 제어자와 형만 있다. 부르는 자리(`x.list(…)`, `return list(…)`)는 아니다.
        let before = &line[..at];
        let first = before.split_whitespace().next().unwrap_or_default();
        if before.contains(['(', '=', '"', '/'])
            || !(before.is_empty() || before.ends_with(' '))
            || before.is_empty() && !constructor
            || before.ends_with("new ")
            || matches!(first, "return" | "throw" | "else" | "yield" | "case")
        {
            continue;
        }
        let rest = &line[at + name.len() + 1..];
        let found = split_parameters(rest.rsplit_once(')').map_or(rest, |(inside, _)| inside));
        let same = wanted
            .iter()
            .zip(&found)
            .filter(|(wanted, found)| {
                let name = wanted.rsplit('.').next().unwrap_or(wanted);
                found.contains(name.trim_end_matches("[]"))
            })
            .count();
        let score = (wanted.len() == found.len(), same);
        if best.is_none_or(|(top, _)| score > top) {
            best = Some((score, i));
        }
    }
    best.map_or(0, |(_, i)| i)
}

/// 매개변수 목록을 쉼표로 나눈다. `Map<K, V>` 안의 쉼표는 나누지 않는다.
fn split_parameters(text: &str) -> Vec<&str> {
    let mut depth = 0;
    text.split(|c| {
        match c {
            '<' | '(' => depth += 1,
            '>' | ')' => depth -= 1,
            _ => {}
        }
        c == ',' && depth == 0
    })
    .map(str::trim)
    .filter(|p| !p.is_empty())
    .collect()
}

/// 식 칸에 친 식으로 만든 스크립트. js-debug는 식에 `eval-….repl` 주소를 붙여 "repl"이란 이름으로 알린다
/// (js-debug 1.140.0). 화면이 불러온 스크립트가 아니라 "화면 스크립트" 목록에서 뺀다.
fn is_console_input(source: &Source) -> bool {
    source.name.as_deref() == Some("repl")
}

/// 어댑터가 준 소스 이름을 보일 글. js-debug는 경로에 쓸 수 없는 `:` 대신 `꞉`(U+A789)을 쓰는데 글꼴에 없다.
fn shown(name: &str) -> String {
    name.replace('\u{a789}', ":")
}

/// 클래스 주소로 만든 소스.
fn class_at(uri: &str) -> Source {
    Source {
        path: Some(PathBuf::from(uri)),
        ..Source::default()
    }
}

/// 안쪽 클래스의 주소를 바깥 클래스의 것으로(`Integer$IntegerCache.class` → `Integer.class`). 소스 파일은 하나다.
fn outer_class(uri: &str) -> String {
    let outer = |part: &str| {
        let start = [("/", 1), ("(", 1), ("%28", 3)]
            .iter()
            .filter_map(|(mark, length)| Some(part.rfind(mark)? + length))
            .max()
            .unwrap_or(0);
        let name = &part[start..];
        // 이름이 `$`로 시작하는 클래스는 안쪽 클래스가 아니다.
        match name.find('$').or(name.find("%24")).filter(|&at| at > 0) {
            Some(at) => {
                let extension = name.rfind('.').map_or("", |dot| &name[dot..]);
                format!("{}{extension}", &part[..start + at])
            }
            None => part.to_owned(),
        }
    };
    uri.split('?').map(outer).collect::<Vec<_>>().join("?")
}

/// 클래스 주소로 담을 파일 이름: `…/java.lang/Integer.class?=…`(정의 이동은 `Integer.java?=…`) → `Integer.java`.
fn class_file_name(uri: &str) -> String {
    let path = uri.split('?').next().unwrap_or_default();
    let last = path.rsplit('/').next().unwrap_or_default();
    let name: String = last
        .strip_suffix(".class")
        .or(last.strip_suffix(".java"))
        .unwrap_or(last)
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, '$' | '_' | '-'))
        .collect();
    format!("{name}.java")
}

/// 소스를 담을 파일 이름: 경로의 마지막 조각에서 파일 이름에 못 쓰는 글자를 빼고, HTML이면 `.html`을 붙인다.
fn stored_name(source: &Source, content: &str) -> String {
    let text = source
        .path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|| source.name.clone())
        .unwrap_or_default();
    let last = text.rsplit(['/', '\\']).next().unwrap_or_default();
    let mut name: String = last
        .chars()
        .map(|c| match c {
            '\u{a789}' | ':' | '<' | '>' | '"' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    if name.trim_matches(['_', '.']).is_empty() {
        name = "script".into();
    }
    // 화면이면 HTML, 아니면 스크립트로 강조한다(js-debug는 인라인 스크립트를 화면 줄에 맞춰 빈 줄을
    // 채운 스크립트로 준다).
    let lower = name.to_ascii_lowercase();
    let (extension, known): (&str, &[&str]) = if content.trim_start().starts_with('<') {
        (".html", &[".html", ".htm"])
    } else {
        (".js", &[".js", ".mjs", ".cjs", ".ts", ".jsx", ".tsx"])
    };
    if !known.iter().any(|e| lower.ends_with(e)) {
        name.push_str(extension);
    }
    name
}

/// 아직 화면 스크립트에 걸지 못한 JSP 중단점(디버그 중에는 빈 점으로 보인다).
static UNBOUND: BreakpointState = BreakpointState {
    id: None,
    verified: false,
    line: None,
    message: None,
};

/// js-debug 세션에서 JSP와 화면 스크립트를 잇는다. js-debug는 화면 주소를 만든 JSP를 모르므로 JSP에 건
/// 중단점을 걸지 못한다. 그래서 화면 스크립트를 불러올 때마다 내용으로 JSP를 찾아 그 줄로 바꿔 건다.
struct Pages {
    /// JSP 파일에 건 중단점.
    breakpoints: BTreeMap<PathBuf, Vec<Breakpoint>>,
    /// 담은 파일에 직접 건 중단점.
    direct: HashMap<PathBuf, Vec<Breakpoint>>,
    /// 담은 파일 → 그 화면 스크립트(블록마다)를 만든 JSP와 줄.
    lines: HashMap<PathBuf, PageMap>,
    /// 담은 파일에 보낸 중단점 중 JSP에서 온 것(직접 건 것 뒤에 붙인다): (JSP, 그 JSP의 중단점 번호).
    sent: HashMap<PathBuf, Vec<(PathBuf, usize)>>,
    /// 내용을 묻고 있는 소스(같은 소스를 거듭 묻지 않는다).
    asking: HashSet<String>,
    /// 화면(열쇠)마다 알려 온 인라인 스크립트.
    inline: HashMap<String, Inline>,
    /// 세션마다의 js-debug CDP 프록시(처음 쓸 때 묻는다). 프록시는 그것을 준 세션의 대상(페이지나 다른 사이트의
    /// `<iframe>`)만 다룬다.
    proxies: HashMap<u64, ProxyState>,
    /// 품은 세션의 CDP 프록시를 기다려 다시 불러도 되는지 아직 보지 않은 화면들(다른 사이트의 `<iframe>`).
    checks: Vec<String>,
    /// CDP 프록시로 따로 한 일의 결과.
    events: (Sender<PageEvent>, Receiver<PageEvent>),
    /// 화면(열쇠)마다 처음 맞춘 뒤 다시 부르는 일.
    reloads: HashMap<String, Reload>,
    /// 화면을 읽는 중에 멈춰 미룬 원래 HTML 받기(그동안은 CDP가 답하지 않는다). 이어 가면 받는다.
    deferred: Vec<String>,
    /// 사용자가 계속을 눌렀다(다음 `continued`에 미룬 다시 부르기를 한다).
    continuing: bool,
    /// 다시 부른 화면 → 그때 있던 가장 새 세션의 번호. 다른 사이트의 `<iframe>`은 품은 화면을 다시 부르면 새
    /// 세션으로 열리는데, 새 세션은 앞 세션의 소스 번호로 건 중단점을 화면이 돈 뒤에야 걸어 맨 위 코드를
    /// 지나친다. 그래서 이보다 새 세션의 화면은 품은 화면을 다시 불렀어도 따로 다시 연다.
    reload_marks: HashMap<String, u64>,
}

impl Default for Pages {
    fn default() -> Self {
        Self {
            breakpoints: BTreeMap::new(),
            direct: HashMap::new(),
            lines: HashMap::new(),
            sent: HashMap::new(),
            asking: HashSet::new(),
            inline: HashMap::new(),
            proxies: HashMap::new(),
            checks: Vec::new(),
            events: channel(),
            reloads: HashMap::new(),
            deferred: Vec::new(),
            continuing: false,
            reload_marks: HashMap::new(),
        }
    }
}

impl Pages {
    /// 다시 부를지 아직 정하지 않은 화면들: 정하는 중이거나, 처음 맞추는 중이라 아직 보지도 않은 것.
    fn undecided(&self) -> impl Iterator<Item = &String> {
        let deciding = self.reloads.iter().filter(|(_, reload)| reload.pending());
        let matching = self.asking.iter().chain(&self.checks);
        deciding
            .map(|(key, _)| key)
            .chain(matching.filter(|key| !self.reloads.contains_key(*key)))
    }
}

/// CDP 프록시로 따로(UI를 막지 않게) 한 일의 결과. 화면 열쇠와 함께 온다.
enum PageEvent {
    /// 화면의 블록들(시작 줄·칸은 1부터, 글): 원래 HTML에서 잘랐거나 브라우저의 디버거에서 받았다. 물은 세션과
    /// 함께 온다.
    Blocks(String, u64, Result<Vec<(usize, usize, String)>, String>),
    /// 화면을 읽는 중에 멈춰 있어 HTML을 받지 않았다.
    Deferred(String),
    /// 화면을 다 읽었다(다시 불러도 되는지). 물은 세션과 함께 온다.
    Loaded(String, u64, Result<cdp::Loaded, String>),
    /// 다시 불렀다.
    Reloaded(String, Result<(), String>),
}

/// 화면을 다 읽기를 기다리는 시간(다시 부르기 전).
const LOAD_WAIT: Duration = Duration::from_secs(10);
/// 원래 HTML을 받기 전에 화면을 다 읽기를 기다리는 시간. 넘으면 미뤄 다시 묻는다(멈춰 있으면 이어 간 뒤에).
const HTML_WAIT: Duration = Duration::from_secs(1);

/// 처음 맞춘 화면을 한 번 다시 부르는 일. 화면을 불러올 때 도는 코드(맨 위 코드, `$(function () { … })`)는
/// JSP 중단점을 화면 줄로 바꿔 걸기 전에 돌아 버리므로, 화면마다 처음 맞춘 뒤 한 번 다시 불러 그 코드에서도
/// 멈추게 한다. 프레임 안의 프레임은 품은 화면을 다시 부르면 함께 다시 열리므로 가장 바깥 것만 부른다.
#[derive(Clone, PartialEq, Eq)]
enum Reload {
    /// 화면을 다 읽기를 기다리며 다시 불러도 되는지 보는 중.
    Checking,
    /// 맞춤이 끝나고 보낸 중단점의 답을 받으면 그곳(맨 위 화면이나 그 프레임)을 부른다(그래야 어댑터가
    /// 중단점을 건 뒤에 부른다).
    Deciding(cdp::Target),
    /// 품은 화면이 다시 부를지 정하는 중이다. 그 화면을 부르면 이 화면도 다시 열리므로 기다린다.
    Waiting(cdp::Target),
    /// 멈춰 있다. 사용자가 계속을 누르면 부른다.
    AfterContinue(cdp::Target),
    /// 다시 불렀다.
    Reloaded,
    /// 부르지 않기로 했다(품은 화면을 다시 불러 함께 열렸어도).
    Done,
}

impl Reload {
    /// 아직 다시 부를지 정하지 않았다(정하면 품은 프레임도 다시 열릴 수 있다).
    fn pending(&self) -> bool {
        !matches!(self, Self::Reloaded | Self::Done)
    }
}

/// CDP 프록시를 아는지.
#[derive(Default)]
enum ProxyState {
    #[default]
    Unknown,
    /// 묻는 중. 답을 받으면 HTML을 받을 화면들.
    Asking(Vec<String>),
    Ready(Proxy),
    /// 없다(js-debug가 아니거나 옛 판). 화면에서 글을 읽는다.
    Missing,
}

/// 한 화면의 인라인 스크립트들. js-debug는 같은 화면 주소의 스크립트가 새로 오면 앞의 것을 지우지만(번호도
/// 다시 쓴다), 중단점은 화면 주소와 화면 줄로 걸어 모든 블록에 걸린다.
#[derive(Default)]
struct Inline {
    /// 블록의 시작 (줄, 칸), 1부터. 이름 끝의 `꞉줄:칸`에서 읽는다.
    starts: BTreeSet<(usize, usize)>,
    /// 마지막으로 알려 온 블록(js-debug에 살아 있는 것). 담은 파일의 중단점은 이것으로 보낸다.
    live: Option<Source>,
    /// 글을 묻는 동안 블록이 더 왔다(답을 받으면 다시 묻는다).
    again: bool,
}

/// 멈춘 프레임이 JSP가 만든 화면 스크립트면 그 줄이 든 블록의 JSP와 그 줄로 바꾼다.
fn to_jsp(frame: &mut StackFrame, map: &PageMap) {
    let Some((file, line)) = map.to_file(frame.line.max(1) as usize - 1) else {
        return;
    };
    let Some(source) = frame.source.as_mut() else {
        return;
    };
    source.path = Some(file.to_path_buf());
    source.name = file.file_name().map(|n| n.to_string_lossy().into_owned());
    frame.line = line as i64 + 1;
}

/// 빌드가 끝나기를 기다리는 시작. 빌드에 성공하면 세션을 띄운다.
struct PendingLaunch {
    adapter: Adapter,
    launch: Launch,
    breakpoints: BTreeMap<PathBuf, Vec<Breakpoint>>,
    /// 빌드 출력. 실패(0이 아닌 종료 코드)면 Err.
    build: Receiver<Result<String, String>>,
}

/// 앱이 할 일.
pub enum DebugNotice {
    /// 이 파일의 이 줄(0부터)을 보여 준다.
    Reveal(PathBuf, usize),
    /// 멈춘 자리가 이 라이브러리 클래스다(`class_uri`). jdt.ls에 소스를 물어 [`Debugger::class_source`]로 넘긴다.
    ClassSource(String),
    /// 상태바에 보일 글.
    Status(String),
}

#[derive(Default)]
pub struct Debugger {
    session: Option<DebugSession>,
    pending: Option<PendingLaunch>,
    /// 다시 그리게 할 때 쓴다(어댑터의 답, 시작과 멈춤의 기다림이 끝날 때).
    ctx: Option<egui::Context>,
    /// 멈춤을 누른 때. 그동안은 세션을 살려 두어 어댑터가 대상을 끝내게 한다.
    stopping: Option<Instant>,
    /// 상태바에 멈춤을 알렸다. 이어 가면(버튼·키, 어댑터의 `continued` 어느 길이든) "디버그 중"으로 되돌린다.
    stop_shown: bool,
    /// 스레드를 모를 때 누른 일시 정지. 스레드 목록을 받으면 보낸다.
    pause_requested: bool,
    /// 지금 세션의 구성 이름과 어댑터 이름.
    name: String,
    adapter: String,
    started: bool,
    /// 어댑터에 시작을 보낸 때. 시작했거나 늦는다고 알렸으면 None.
    launched: Option<Instant>,
    thread_id: Option<i64>,
    frames: Vec<StackFrame>,
    /// 고른 프레임(호출 스택 창에서 누른 것).
    frame: usize,
    scopes: Vec<Scope>,
    /// 불러온 변수(참조 번호 → 자식).
    children: HashMap<i64, Vec<Variable>>,
    requests: HashMap<i64, Request>,
    /// 어댑터가 확인한 중단점(파일별, 보낸 순서).
    states: HashMap<PathBuf, Vec<BreakpointState>>,
    console: String,
    /// 디버그 출력에서 고른 글자.
    picked: TextCursorState,
    /// 디버그 출력에서 찾기.
    find: Option<Find>,
    /// 찾은 것 가운데 지금 자리(`console`의 바이트).
    found: Option<Range<usize>>,
    /// 디버그 출력에서 보이는 마지막 줄의 끝(`console`의 바이트). 지금 자리가 없으면 여기서 위로 찾는다.
    seen: usize,
    /// 이번 프레임에 [`FIND`]를 디버그 출력이 받는지(앱이 에디터의 찾기로 가로채지 않게 다음 프레임에 본다).
    takes_find: bool,
    expression: String,
    /// 담아 둔 소스: 어댑터의 소스 경로(글) → 로컬 파일.
    stored: HashMap<String, PathBuf>,
    /// 담아 둔 것 중 라이브러리·JDK 클래스(로컬 파일 → `jdt:` 주소).
    classes: HashMap<PathBuf, String>,
    /// 담아 둔 클래스 중 소스가 없어 디컴파일한 것(로컬 파일 → 글). 멈춘 줄이 이 글과 맞지 않는다.
    decompiled: HashMap<PathBuf, String>,
    /// 불러온 스크립트 중 로컬 파일이 없는 것(디버그 창 목록).
    scripts: Vec<Source>,
    /// 내용을 받으면 열 소스(목록에서 누른 것).
    open_after: Option<String>,
    /// 어댑터에 준 세션 임시 폴더(js-debug). 세션이 끝나면 지운다.
    scratch: Option<PathBuf>,
    /// 담아 둔 소스를 둘 폴더(없으면 `sources_dir()`). 시험은 시험마다 따로 준다(같은 프로세스에서 함께 돌아
    /// 한 폴더를 쓰면 먼저 끝난 시험이 지운다).
    sources: Option<PathBuf>,
    /// 프로젝트 폴더(화면 스크립트를 만든 JSP를 찾는다).
    root: Option<PathBuf>,
    /// 대상의 작업 폴더(빌드하는 동안은 프로젝트 폴더). 출력에 적힌 상대 경로의 기준이다.
    cwd: PathBuf,
    /// js-debug 세션의 JSP 잇기. 다른 어댑터면 None.
    pages: Option<Pages>,
    /// 소스(열쇠)를 알린 세션. js-debug는 다른 사이트의 `<iframe>`을 페이지 세션 아래의 세션으로 따로 열고, 소스
    /// 번호와 CDP 프록시는 세션마다 따로다. 그 소스의 내용·그 화면은 그 세션에 묻는다.
    owners: HashMap<String, u64>,
    /// 호출 스택을 물은 세션(멈춘 세션). 스택의 소스는 그 세션의 것이다.
    stack_session: Option<u64>,
}

/// 어댑터가 준 소스의 경로(없으면 이름, 그것도 없으면 번호).
fn source_text(source: &Source) -> String {
    source
        .path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|| source.name.clone())
        .unwrap_or_else(|| source.source_reference.to_string())
}

/// 담아 둔 소스를 찾는 열쇠(같은 화면을 다시 불러도 같다. 번호는 바뀐다). 인라인 스크립트는 화면 주소로
/// 묶는다(블록마다 이름 끝에 `꞉줄:칸`이 붙는다). 클래스는 `?` 뒤의 식별자로 묶는다: java-debug와 jdt.ls가 같은
/// 클래스를 다르게 적는다(`Integer.class?…(Integer.class`와 `Integer.java?…%28Integer.class`).
fn source_key(source: &Source) -> String {
    let text = source_text(source);
    if class_uri(source).is_some() {
        let handle = text.split_once('?').map_or(text.as_str(), |(_, h)| h);
        let handle = ferrite_lsp::uri::percent_decode(handle);
        return handle.map_or(text, |handle| format!("jdt:{handle}"));
    }
    match page_lines::inline_script(&text) {
        Some((page, ..)) if page.contains('/') => page.to_owned(),
        _ => text,
    }
}

impl Debugger {
    /// 에이전트(MCP)에 보일 상태: 구성·상태·호출 스택·고른 프레임의 불러온 변수.
    pub fn mcp_state(&self) -> Option<ferrite_mcp::Debug> {
        if !self.is_active() {
            return None;
        }
        let state = if self.session.is_none() {
            "starting"
        } else if self.is_stopped() {
            "stopped"
        } else {
            "running"
        };
        let frames = self
            .frames
            .iter()
            .map(|f| ferrite_mcp::Frame {
                name: f.name.clone(),
                path: f
                    .source
                    .as_ref()
                    .and_then(|s| s.path.as_ref())
                    .map(|p| p.display().to_string()),
                line: f.line,
            })
            .collect();
        let variables = self
            .scopes
            .iter()
            .flat_map(|scope| {
                self.children
                    .get(&scope.variables_reference)
                    .into_iter()
                    .flatten()
                    .map(move |v| ferrite_mcp::Variable {
                        scope: scope.name.clone(),
                        name: v.name.clone(),
                        value: v.value.clone(),
                        type_name: v.type_name.clone(),
                    })
            })
            .collect();
        Some(ferrite_mcp::Debug {
            name: self.name.clone(),
            adapter: self.adapter.clone(),
            state: state.into(),
            frames,
            variables,
        })
    }

    /// 세션이 있거나 시작 전 빌드 중.
    pub fn is_active(&self) -> bool {
        self.session.is_some() || self.pending.is_some()
    }

    pub fn is_stopped(&self) -> bool {
        matches!(
            self.session.as_ref().map(DebugSession::state),
            Some(State::Stopped(_))
        )
    }

    /// 구성으로 세션을 시작한다. 빌드 명령이 있으면 먼저 별도 스레드에서 빌드하고, 성공하면 띄운다.
    /// 돌고 있는 세션은 먼저 끝낸다. 어댑터는 부르는 쪽이 고른다(`adapters::resolve`, java-debug는 jdt.ls가
    /// 연 포트).
    pub fn start(
        &mut self,
        config: &DebugConfig,
        root: &Path,
        file: Option<&Path>,
        breakpoints: BTreeMap<PathBuf, Vec<Breakpoint>>,
        adapter: Adapter,
        ctx: &egui::Context,
    ) -> Result<(), String> {
        // 인자 문제는 빌드하기 전에 알린다.
        let mut arguments = config.resolved_arguments(root, file)?;
        adapters::complete_arguments(&config.adapter, &mut arguments);
        let launch = Launch {
            adapter_id: config.adapter.clone(),
            attach: config.attach(),
            arguments,
        };
        *self = Self {
            ctx: Some(ctx.clone()),
            name: config.name.clone(),
            adapter: config.adapter.clone(),
            console: format!("[디버그 시작: {}]\n", config.name),
            root: Some(root.to_path_buf()),
            cwd: root.to_path_buf(),
            ..Default::default()
        };
        // JSP 중단점은 js-debug에 보내지 않고 화면 스크립트를 불러올 때 그 줄로 바꿔 건다.
        let mut breakpoints = breakpoints;
        if config.adapter == "js-debug" {
            let (jsp, rest): (BTreeMap<_, _>, _) = breakpoints
                .into_iter()
                .partition(|(path, _)| page_lines::is_page_file(path));
            breakpoints = rest;
            // 맞춘 JSP는 실제 경로로 적으므로 같은 꼴로 둔다(macOS `/var` 링크, Windows 짧은 이름).
            self.pages = Some(Pages {
                breakpoints: jsp
                    .into_iter()
                    .map(|(path, list)| (crate::app::real_path(&path), list))
                    .collect(),
                ..Default::default()
            });
        }
        let Some(build) = &config.build else {
            return self.launch(&adapter, launch, breakpoints);
        };
        self.push_console(&format!("[빌드: {build}]\n"));
        let (done, result) = channel();
        let (line, dir, wake) = (build.clone(), root.to_path_buf(), ctx.clone());
        thread::spawn(move || {
            let _ = done.send(run_build(&line, &dir));
            wake.request_repaint();
        });
        self.pending = Some(PendingLaunch {
            adapter,
            launch,
            breakpoints,
            build: result,
        });
        Ok(())
    }

    fn launch(
        &mut self,
        adapter: &Adapter,
        launch: Launch,
        breakpoints: BTreeMap<PathBuf, Vec<Breakpoint>>,
    ) -> Result<(), String> {
        let wake = self.ctx.clone();
        self.scratch = adapters::scratch_of(adapter);
        if let Some(cwd) = launch.arguments["cwd"].as_str() {
            self.cwd = self.cwd.join(cwd);
        }
        let mut session = DebugSession::start(adapter, launch, breakpoints, move || {
            if let Some(ctx) = &wake {
                ctx.request_repaint();
            }
        })?;
        // 앞 세션에서 담아 둔 클래스의 중단점도 그 클래스에 건다.
        for (local, uri) in &self.classes {
            session.map_source(local, &class_at(uri));
        }
        self.session = Some(session);
        self.launched = Some(Instant::now());
        Ok(())
    }

    /// 시작에 답이 늦으면 한 번 알릴 글(상태줄용)과 덧붙일 까닭(디버그 출력용). 앱은 어댑터가 죽지 않는 한 계속 기다린다.
    fn slow_start(&mut self) -> Option<(String, &'static str)> {
        self.launched
            .take_if(|at| at.elapsed() >= SLOW_START)
            .filter(|_| self.stopping.is_none())?;
        // java-debug 0.53.1은 띄운 JVM이 10초 안에 붙지 못하면 서로 기다리며 영원히 멈춘다(WORKFLOW.md "앱에서 본 Java
        // 디버그").
        let why = match self.adapter.as_str() {
            "java-debug" => "프로그램이 늦게 떠 java-debug가 멈췄을 수 있습니다.",
            "delve" => "Go 빌드가 길면 더 기다리세요.",
            _ => "프로그램이 느리게 뜨는 것이면 더 기다리세요.",
        };
        // 좁은 창에서는 뒤가 잘리므로 할 일까지 짧게 적는다.
        let message = format!(
            "{}가 {}초째 답이 없습니다. 멈춤(Shift+F5) 뒤 다시 시작하세요",
            self.adapter,
            SLOW_START.as_secs()
        );
        Some((message, why))
    }

    /// 대상을 끝낸다. 바로 세션을 버리면 어댑터가 대상을 끝내기 전에 죽어 대상이 남을 수 있으므로,
    /// 끝났다는 알림을 기다리고 `STOP_GRACE`가 지나면 어댑터를 끝낸다.
    pub fn stop(&mut self) {
        // 빌드 중이면 시작만 취소한다(빌드 명령은 끝까지 돌고 결과는 버린다).
        if self.pending.take().is_some() {
            self.push_console("[시작을 취소했습니다]\n");
            return;
        }
        let Some(session) = &mut self.session else {
            return;
        };
        if self.stopping.is_none() {
            session.stop();
            self.stopping = Some(Instant::now());
            self.clear_stop();
            self.push_console("[멈추는 중…]\n");
        }
    }

    /// 앱을 닫을 때: 대상을 끝내라고 하고 끝났다는 알림을 잠깐(`STOP_GRACE`) 기다린 뒤 세션을 버린다.
    /// 바로 버리면 어댑터만 죽고, 어댑터가 띄운 브라우저가 늦게 끝나 임시 폴더를 쥐고 있다.
    pub fn shutdown(&mut self) {
        self.pending = None;
        if let Some(session) = &mut self.session {
            session.stop();
            let deadline = Instant::now() + STOP_GRACE;
            while Instant::now() < deadline && *session.state() != State::Terminated {
                session.poll();
                thread::sleep(Duration::from_millis(50));
            }
        }
        self.session = None;
    }

    fn end(&mut self, note: &str) {
        self.session = None;
        if let Some(dir) = self.scratch.take() {
            adapters::remove_later(dir);
        }
        self.stopping = None;
        self.clear_stop();
        self.push_console(&format!("{note}\n"));
    }

    fn clear_stop(&mut self) {
        self.frames.clear();
        self.frame = 0;
        self.scopes.clear();
        self.children.clear();
    }

    /// 계속(F5)·한 줄씩(F10)·들어가기(F11)·나오기(Shift+F11). 멈춘 스레드에 보낸다.
    pub fn resume(&mut self, how: Step) {
        let (Some(session), Some(thread)) = (&mut self.session, self.thread_id) else {
            return;
        };
        if self.stopping.is_some() || !matches!(session.state(), State::Stopped(_)) {
            return;
        }
        match how {
            Step::Continue => session.resume(thread),
            Step::Over => session.step_over(thread),
            Step::In => session.step_in(thread),
            Step::Out => session.step_out(thread),
        }
        // 미룬 다시 부르기는 계속을 누른 뒤에만 한다(한 줄씩 가는 중에 화면이 바뀌지 않게).
        if matches!(how, Step::Continue)
            && let Some(pages) = &mut self.pages
        {
            pages.continuing = true;
        }
        self.clear_stop();
    }

    pub fn pause(&mut self) {
        let Some(session) = &mut self.session else {
            return;
        };
        match self.thread_id {
            Some(thread) => session.pause(thread),
            None => {
                self.pause_requested = true;
                self.send(Request::Threads);
            }
        }
    }

    pub fn set_breakpoints(&mut self, path: &Path, breakpoints: Vec<Breakpoint>) {
        let stored = self.is_stored(path);
        if let Some(pages) = &mut self.pages {
            if page_lines::is_page_file(path) {
                let path = crate::app::real_path(path);
                pages.breakpoints.insert(path.clone(), breakpoints);
                let scripts: Vec<PathBuf> = pages
                    .lines
                    .iter()
                    .filter(|(_, map)| map.files().contains(&path.as_path()))
                    .map(|(local, _)| local.clone())
                    .collect();
                for local in scripts {
                    self.send_page(&local);
                }
                return;
            }
            if stored {
                pages.direct.insert(path.to_path_buf(), breakpoints);
                self.send_page(path);
                return;
            }
        }
        self.states.remove(path);
        if let Some(session) = &mut self.session {
            session.set_breakpoints(path, breakpoints);
        }
    }

    /// 담은 화면 스크립트의 중단점을 보낸다: 직접 건 것과, 그 스크립트를 만든 JSP에 건 것을 화면 줄로
    /// 바꾼 것(화면에 그대로 나온 줄만).
    fn send_page(&mut self, local: &Path) {
        let Some(pages) = &mut self.pages else {
            return;
        };
        let mut list = pages.direct.get(local).cloned().unwrap_or_default();
        let mut origins = Vec::new();
        if let Some(map) = pages.lines.get(local) {
            for file in map.files() {
                for (i, b) in pages
                    .breakpoints
                    .get(file)
                    .into_iter()
                    .flatten()
                    .enumerate()
                {
                    // 반복으로 여러 번 나온 블록이면 나온 곳마다 건다.
                    for line in map.to_pages(file, b.line.saturating_sub(1)) {
                        list.push(Breakpoint {
                            line: line + 1,
                            condition: b.condition.clone(),
                        });
                        origins.push((file.to_path_buf(), i));
                    }
                }
            }
        }
        // 보낸 적이 없고 보낼 것도 없으면 보내지 않는다(화면을 불러올 때마다 스크립트가 여럿이다).
        if list.is_empty() && !pages.sent.contains_key(local) {
            return;
        }
        pages.sent.insert(local.to_path_buf(), origins);
        self.states.remove(local);
        if let Some(session) = &mut self.session {
            session.set_breakpoints(local, list);
        }
    }

    /// 어댑터가 확인한 그 파일 `index`번째 중단점(세션이 없으면 None). JSP면 그 중단점을 바꿔 건 화면
    /// 스크립트의 것(걸린 것이 먼저)이고, 아직 건 곳이 없으면 걸리지 않은 것으로 본다.
    pub fn breakpoint_state(&self, path: &Path, index: usize) -> Option<&BreakpointState> {
        self.session.as_ref()?;
        if let Some(pages) = &self.pages
            && page_lines::is_page_file(path)
        {
            let mut found = None;
            for (local, origins) in &pages.sent {
                let direct = pages.direct.get(local).map_or(0, Vec::len);
                // 반복으로 여러 곳에 건 것은 하나라도 걸리면 걸린 것이다.
                for (k, _) in origins
                    .iter()
                    .enumerate()
                    .filter(|(_, (f, i))| f == path && *i == index)
                {
                    if let Some(state) = self.states.get(local).and_then(|s| s.get(direct + k)) {
                        if state.verified {
                            return Some(state);
                        }
                        found = Some(state);
                    }
                }
            }
            return Some(found.unwrap_or(&UNBOUND));
        }
        self.states.get(path)?.get(index)
    }

    /// 프로젝트의 JSP(UTF-8·CP949로 읽고 경로는 열린 문서와 같은 꼴로).
    fn page_files(&self) -> Option<Vec<(PathBuf, String)>> {
        let root = self.root.as_ref()?;
        Some(
            page_lines::candidates(root)
                .into_iter()
                .filter_map(|path| {
                    let bytes = std::fs::read(&path).ok()?;
                    let text = ferrite_core::text_file::decode(&bytes).ok()?.text;
                    Some((crate::app::real_path(&path), text))
                })
                .collect(),
        )
    }

    /// 화면 스크립트 내용으로 그것을 만든 JSP와 줄을 찾는다.
    fn match_page(&self, source: &Source, content: &str) -> Option<PageMap> {
        let files = self.page_files()?;
        page_lines::find(content, &files, &shown(&source_key(source))).map(PageMap::single)
    }

    /// 어댑터에서 받아 담아 둔 소스 파일인지(읽기 전용으로 연다).
    pub fn is_stored(&self, path: &Path) -> bool {
        self.stored.values().any(|p| p == path)
    }

    /// 받은 소스 내용을 파일에 담는다. 이미 담은 소스면 내용만 고친다(화면을 다시 불렀을 때).
    fn store(&mut self, source: &Source, content: &str) -> std::io::Result<PathBuf> {
        let key = source_key(source);
        if let Some(local) = self.stored.get(&key) {
            std::fs::write(local, content)?;
            return Ok(local.clone());
        }
        let dir = self.sources.clone().unwrap_or_else(sources_dir);
        std::fs::create_dir_all(&dir)?;
        let dir = crate::app::real_path(&dir);
        let name = match class_uri(source) {
            Some(uri) => class_file_name(uri),
            None => stored_name(source, content),
        };
        let mut local = dir.join(&name);
        let mut n = 2;
        while self.stored.values().any(|p| *p == local) {
            local = dir.join(format!("{n}-{name}"));
            n += 1;
        }
        std::fs::write(&local, content)?;
        self.stored.insert(key, local.clone());
        Ok(local)
    }

    /// 고른 프레임의 파일과 줄(0부터). 멈춰 있을 때만. 디컴파일한 글이면 멈춘 줄 대신 메서드를 선언한 줄이다.
    pub fn location(&self) -> Option<(&Path, usize)> {
        let frame = self.frames.get(self.frame)?;
        let source = frame.source.as_ref()?;
        if class_uri(source).is_some() {
            return None;
        }
        let path = source.path.as_deref()?;
        let line = match self.decompiled.get(path) {
            Some(content) => declaration_line(content, &frame.name),
            None => frame.line.max(1) as usize - 1,
        };
        Some((path, line))
    }

    /// 고른 프레임이 디컴파일한 클래스면 그 주소. 그사이 jdt.ls가 소스를 받았을 수 있어 다시 물을 것이다.
    pub fn decompiled(&self) -> Option<&str> {
        let path = self
            .frames
            .get(self.frame)?
            .source
            .as_ref()?
            .path
            .as_ref()?;
        self.decompiled.get(path)?;
        self.class_of(path)
    }

    /// 담아 둔 라이브러리·JDK 클래스 파일의 주소.
    pub fn class_of(&self, path: &Path) -> Option<&str> {
        self.classes.get(path).map(String::as_str)
    }

    /// 이 주소의 클래스를 담아 둔 파일과, 디컴파일한 글인지. 안쪽 클래스는 바깥 클래스의 소스에 있다(디컴파일한
    /// 글은 클래스마다 다르다).
    pub fn class_file(&self, uri: &str) -> Option<(&Path, bool)> {
        let stored = |uri: &str| self.stored.get(&source_key(&class_at(uri)));
        let local = stored(uri).or_else(|| {
            stored(&outer_class(uri)).filter(|local| !self.decompiled.contains_key(*local))
        })?;
        Some((local, self.decompiled.contains_key(local)))
    }

    pub fn push_console(&mut self, text: &str) {
        // macOS·Linux의 codelldb는 대상을 터미널처럼 띄워 줄 끝이 `\r\n`이다. 둘이 나뉘어 올 수도 있다.
        if text.starts_with('\n') && self.console.ends_with('\r') {
            self.console.pop();
        }
        self.console.push_str(&text.replace("\r\n", "\n"));
        if self.console.len() > CONSOLE_LIMIT {
            let mut cut = self.console.len() - CONSOLE_LIMIT;
            while !self.console.is_char_boundary(cut) {
                cut += 1;
            }
            let chars = self.console.drain(..cut).count();
            self.picked
                .set_char_range(self.picked.char_range().map(|mut range| {
                    range.primary -= chars;
                    range.secondary -= chars;
                    range
                }));
            self.found = self
                .found
                .take()
                .and_then(|f| Some(f.start.checked_sub(cut)?..f.end - cut));
        }
    }

    fn send(&mut self, request: Request) {
        let Some(session) = &mut self.session else {
            return;
        };
        let id = match &request {
            Request::Threads => Some(session.threads()),
            Request::StackTrace => match self.thread_id {
                Some(thread) => {
                    self.stack_session = Some(session.focus_id());
                    Some(session.stack_trace(thread))
                }
                None => return,
            },
            Request::Scopes => match self.frames.get(self.frame) {
                Some(frame) => Some(session.scopes(frame.id)),
                None => return,
            },
            Request::Variables(reference) => Some(session.variables(*reference)),
            // 멈춰 있으면 고른 프레임에서, 아니면 실행 중인 대상에서 계산한다(이어 간 뒤에 남은 프레임은 쓰지 않는다).
            Request::Evaluate(expression) => {
                let frame = matches!(session.state(), State::Stopped(_))
                    .then(|| self.frames.get(self.frame).map(|f| f.id))
                    .flatten();
                Some(session.evaluate(expression, frame))
            }
            Request::LoadedSources(owner) => session.request_in(*owner, "loadedSources", json!({})),
            Request::Source(source) => {
                session.source(source, self.owners.get(&source_key(source)).copied())
            }
            Request::PageScripts(key) => {
                let arguments =
                    json!({ "expression": page_lines::PAGE_SCRIPTS, "context": "clipboard" });
                match self.owners.get(key) {
                    Some(&owner) => session.request_in(owner, "evaluate", arguments),
                    None => Some(session.request("evaluate", arguments)),
                }
            }
            Request::CdpProxy(owner) => session.request_in(*owner, "requestCDPProxy", json!({})),
        };
        match id {
            Some(id) => {
                self.requests.insert(id, request);
            }
            // 그 소스·화면을 알린 세션이 끝났다(그사이 화면을 다시 불러 새 세션이 열렸다 등).
            None => {
                let _ = self.on_response(request, Err("디버그 세션이 끝났습니다".into()));
            }
        }
    }

    /// 물은 클래스의 소스를 받았다. 담아 두고(읽기 전용, 중단점은 그 클래스에 건다), 그 클래스에 멈춰 있으면 보여 준다.
    pub fn class_source(&mut self, uri: &str, content: &str) -> Vec<DebugNotice> {
        let key = source_key(&class_at(uri));
        // 다시 물었는데 그대로면 보던 자리를 옮기지 않는다.
        let before = self.stored.get(&key).and_then(|p| self.decompiled.get(p));
        if before.is_some_and(|before| before == content) {
            return Vec::new();
        }
        let refreshed = self
            .decompiled()
            .is_some_and(|shown| source_key(&class_at(shown)) == key);
        // 디컴파일한 글을 담아 둔 것이면 그 파일을 고쳐 쓴다.
        let source = if content.starts_with(DECOMPILED) || self.stored.contains_key(&key) {
            class_at(uri)
        } else {
            class_at(&outer_class(uri))
        };
        let local = match self.store(&source, content) {
            Ok(local) => local,
            Err(e) => {
                return vec![DebugNotice::Status(format!(
                    "클래스 소스를 담지 못했습니다: {e}"
                ))];
            }
        };
        if let Some(session) = &mut self.session {
            session.map_source(&local, &source);
        }
        let uri = class_uri(&source).unwrap_or(uri);
        self.classes.insert(local.clone(), uri.to_owned());
        if content.starts_with(DECOMPILED) {
            self.decompiled.insert(local.clone(), content.to_owned());
        } else {
            self.decompiled.remove(&local);
        }
        let selected = self.use_class_files() || refreshed;
        if !selected {
            return Vec::new();
        }
        self.reveal_frame().into_iter().collect()
    }

    /// 프레임의 클래스 주소를 담아 둔 파일로 바꾼다(아직 없으면 주소로 둔다). 고른 프레임이 바뀌었는지 돌려준다.
    fn use_class_files(&mut self) -> bool {
        let mut selected = false;
        for i in 0..self.frames.len() {
            let local = self.frames[i]
                .source
                .as_ref()
                .and_then(class_uri)
                .and_then(|uri| self.class_file(uri))
                .map(|(local, _)| local.to_path_buf());
            if let (Some(local), Some(source)) = (local, &mut self.frames[i].source) {
                source.path = Some(local);
                selected |= i == self.frame;
            }
        }
        selected
    }

    fn reveal_frame(&self) -> Option<DebugNotice> {
        if let Some(uri) = self
            .frames
            .get(self.frame)
            .and_then(|f| class_uri(f.source.as_ref()?))
        {
            return Some(DebugNotice::ClassSource(uri.to_owned()));
        }
        self.location()
            .map(|(path, line)| DebugNotice::Reveal(path.to_path_buf(), line))
    }

    /// 세션 이벤트를 처리한다. 매 프레임 부른다.
    pub fn poll(&mut self) -> Vec<DebugNotice> {
        let mut notices = Vec::new();
        // 이어 갔으면(계속·한 줄씩, 어댑터의 `continued`) 상태바를 되돌린다. 이번에 받을 이벤트보다 먼저 알려, 곧바로
        // 다시 멈추면 그 멈춤이 뒤에 온다.
        if self.stop_shown
            && self
                .session
                .as_ref()
                .is_some_and(|s| matches!(s.state(), State::Running))
        {
            self.stop_shown = false;
            notices.push(DebugNotice::Status(format!("디버그 중: {}", self.name)));
        }
        if let Some(result) = self.pending.as_ref().and_then(|p| p.build.try_recv().ok()) {
            let Some(mut pending) = self.pending.take() else {
                return notices;
            };
            match result {
                Ok(output) => {
                    self.push_console(&without_json(&output));
                    let launched =
                        debug_config::use_built_program(&mut pending.launch.arguments, &output)
                            .and_then(|()| {
                                self.launch(&pending.adapter, pending.launch, pending.breakpoints)
                            });
                    if let Err(e) = launched {
                        self.push_console(&format!("[오류] {e}\n"));
                        notices.push(DebugNotice::Status(format!(
                            "디버그를 시작하지 못했습니다: {e}"
                        )));
                    }
                }
                Err(output) => {
                    self.push_console(&without_json(&output));
                    notices.push(DebugNotice::Status(
                        "빌드에 실패해 디버그를 시작하지 않았습니다(디버그 출력 참고)".into(),
                    ));
                }
            }
        }
        let Some(session) = &mut self.session else {
            return notices;
        };
        let events = session.poll();
        // 기다리는 때가 되면 다시 그린다. egui는 가장 이른 예약 하나만 남기므로(커서 깜박임 등에 지워진다) 그릴 때마다
        // 남은 시간으로 다시 예약한다. 조금 일찍 그려도 다음에 또 예약한다.
        if let Some(ctx) = &self.ctx {
            let waits = [(self.launched, SLOW_START), (self.stopping, STOP_GRACE)];
            for (at, limit) in waits {
                if let Some(left) = at.and_then(|at| limit.checked_sub(at.elapsed())) {
                    ctx.request_repaint_after(left);
                }
            }
        }
        if let Some((message, why)) = self.slow_start() {
            self.push_console(&format!("[{message}. {why}]\n"));
            notices.push(DebugNotice::Status(message));
        }
        if self.stopping.is_some_and(|at| at.elapsed() >= STOP_GRACE) {
            self.end("[디버그를 멈췄습니다]");
            notices.push(DebugNotice::Status("디버그를 멈췄습니다".into()));
            return notices;
        }
        // CDP 프록시로 따로 한 일: 받은 화면 HTML로 블록을 맞추고, 처음 맞춘 화면을 다시 부른다.
        let done: Vec<PageEvent> = self
            .pages
            .as_ref()
            .map_or_else(Vec::new, |pages| pages.events.1.try_iter().collect());
        for event in done {
            match event {
                // 그사이 다른 세션이 다시 알려 왔으면 앞 세션의 글은 버린다(새 세션에 다시 물었다).
                PageEvent::Blocks(key, owner, blocks) => {
                    if self.owners.get(&key) == Some(&owner) {
                        notices.extend(self.on_page_blocks(key, blocks));
                    }
                }
                PageEvent::Deferred(key) => self.defer_page(key),
                // 앞 세션의 답에 든 프레임은 없어졌다. 새 세션이 같은 것을 묻는 중이어도 그 답을 기다린다.
                PageEvent::Loaded(key, owner, loaded) => {
                    if self.owners.get(&key) == Some(&owner) {
                        self.on_page_loaded(key, loaded);
                    }
                }
                PageEvent::Reloaded(key, result) => {
                    let page = shown(&key);
                    self.push_console(&match result {
                        Ok(()) => format!(
                            "[화면을 다시 불렀습니다: {page}] 화면을 불러올 때 도는 코드에 건 JSP 중단점도 걸리게 \
                             처음 맞춘 뒤 한 번 다시 부릅니다.\n"
                        ),
                        Err(e) => format!("[화면을 다시 부르지 못했습니다: {page}] {e}\n"),
                    });
                }
            }
        }
        for event in events {
            match event {
                DebugEvent::Started => {
                    self.started = true;
                    self.launched = None;
                    notices.push(DebugNotice::Status(format!("디버그 중: {}", self.name)));
                }
                DebugEvent::Stopped(stopped) => {
                    self.clear_stop();
                    let reason = match stopped.reason.as_str() {
                        "breakpoint" => "중단점",
                        "step" => "단계 실행",
                        "pause" => "일시 정지",
                        "exception" => "예외",
                        "entry" => "시작",
                        other => other,
                    };
                    notices.push(DebugNotice::Status(format!("멈춤: {reason}")));
                    self.stop_shown = true;
                    match stopped.thread_id {
                        Some(thread) => {
                            self.thread_id = Some(thread);
                            self.send(Request::StackTrace);
                        }
                        // 스레드를 알려 주지 않으면 스레드 목록에서 첫 스레드를 쓴다.
                        None => self.send(Request::Threads),
                    }
                }
                DebugEvent::Continued => {
                    self.clear_stop();
                    self.continued();
                }
                DebugEvent::Output { category, text } => {
                    if category != "telemetry" {
                        self.push_console(&text);
                    }
                }
                DebugEvent::Breakpoints { path, states } => {
                    self.states.insert(path.clone(), states);
                    self.breakpoints_answered(&path);
                }
                DebugEvent::Response { id, result, .. } => {
                    if let Some(request) = self.requests.remove(&id) {
                        notices.extend(self.on_response(request, result));
                    }
                }
                DebugEvent::Error(message) => {
                    self.push_console(&format!("[오류] {message}\n"));
                    notices.push(DebugNotice::Status(message));
                }
                DebugEvent::Exited { code } => {
                    self.push_console(&format!("[종료 코드 {code}]\n"));
                }
                // 화면을 불러오면 인라인 스크립트의 글을 받아 JSP를 찾는다(JSP 중단점을 걸려고). 화면
                // 주소가 있는 소스만 묻는다(`eval`로 만든 스크립트 등은 뺀다).
                DebugEvent::LoadedSource {
                    reason,
                    source,
                    session,
                } => {
                    let key = source_key(&source);
                    if reason == "removed" || !is_remote(&source) {
                        continue;
                    }
                    // 화면 주소가 없는 소스(디버그 출력의 식 `repl`, `eval` 등)도 알린 세션을 적는다. 그 세션 밖에서
                    // 멈춘 스택에 나와도(워커에서 멈추면 그 워커를 부른 식이 비동기 스택으로 나온다) 내용은 그
                    // 세션에 묻는다.
                    if !key.contains('/') {
                        self.owners.insert(key, session);
                        continue;
                    }
                    let previous = self.owners.insert(key.clone(), session);
                    // 다른 세션이 다시 알려 왔다(다른 사이트의 프레임이 품은 화면과 함께 새로 열렸다). 앞
                    // 세션은 없어지므로 그 세션에 물은 글·다시 부르기는 버리고 새 세션으로 새로 본다.
                    if previous.is_some_and(|previous| previous != session)
                        && let Some(pages) = &mut self.pages
                    {
                        pages.reloads.remove(&key);
                        pages.asking.remove(&key);
                    }
                    self.loaded(key, source);
                }
                DebugEvent::Terminated => {
                    self.end("[디버그를 마쳤습니다]");
                    notices.push(DebugNotice::Status("디버그를 마쳤습니다".into()));
                    break;
                }
                DebugEvent::Closed(stderr) => {
                    let stderr = stderr.unwrap_or_default();
                    // 시작도 못 하고 끊겼으면 어댑터 문제다. stderr로 고칠 방법을 짐작한다.
                    if !self.started {
                        let hint = adapters::hint(&self.adapter, &stderr)
                            .map(str::to_owned)
                            .unwrap_or_else(|| {
                                stderr.lines().last().unwrap_or("").trim().to_owned()
                            });
                        let message =
                            format!("디버그 어댑터가 끝났습니다({}): {hint}", self.adapter);
                        self.push_console(&format!("{stderr}\n"));
                        notices.push(DebugNotice::Status(message.clone()));
                        self.end(&format!("[{message}]"));
                    } else {
                        self.end("[디버그 어댑터 연결이 끊겼습니다]");
                    }
                    break;
                }
            }
        }
        // 품은 화면을 맞추지 못하고 그만두었을 수도 있다(그때는 정했다고 따로 알리는 곳이 없다).
        self.recheck_waiting();
        notices
    }

    fn on_response(
        &mut self,
        request: Request,
        result: Result<Value, String>,
    ) -> Option<DebugNotice> {
        let body = match result {
            Ok(body) => body,
            // 화면에서 글을 읽지 못하면 살아 있는 블록의 내용으로 맞춘다(그 블록만 JSP를 찾는다).
            Err(_) if matches!(request, Request::PageScripts(_)) => {
                if let Request::PageScripts(key) = request {
                    self.page_fallback(&key);
                }
                return None;
            }
            // 화면의 살아 있는 블록이 그사이 지워졌다(화면을 다시 불렀다). 맞추기를 그만둔다(블록이 다시 오면
            // 다시 묻는다). 사용자가 목록에서 연 스크립트면 알린다.
            Err(_)
                if matches!(&request, Request::Source(source)
                if self.pages.is_some()
                    && page_lines::inline_script(&source_text(source)).is_some()
                    && self.open_after.as_deref() != Some(source_key(source).as_str())) =>
            {
                if let Request::Source(source) = request {
                    self.page_gone(&source_key(&source));
                }
                return None;
            }
            // CDP 프록시가 없으면 화면에서 글을 읽는다.
            Err(_) if matches!(request, Request::CdpProxy(_)) => {
                if let Request::CdpProxy(session) = request {
                    self.proxy_answered(session, None);
                }
                return None;
            }
            // 변수 등을 읽는 중에 이어 가면 어댑터가 남은 요청을 거둔다(DAP는 "cancelled", codelldb는 "<cancelled>").
            // 사용자가 친 식이 아니면 알릴 것이 없다.
            Err(e)
                if e.trim_matches(['<', '>']) == "cancelled"
                    && !matches!(request, Request::Evaluate(_)) =>
            {
                return None;
            }
            Err(e) => {
                self.push_console(&format!("[오류] {e}\n"));
                return None;
            }
        };
        match request {
            Request::Threads => {
                self.thread_id = types::threads(&body).first().map(|t| t.id);
                // 스레드가 없으면 다시 묻지 않는다(되풀이 방지).
                if std::mem::take(&mut self.pause_requested) && self.thread_id.is_some() {
                    self.pause();
                } else if self.is_stopped() {
                    self.send(Request::StackTrace);
                }
                None
            }
            Request::StackTrace => {
                self.frames = types::stack_frames(&body);
                // 어댑터가 준 경로(드라이브 글자 대소문자 등)를 열린 문서 경로와 같은 꼴로 맞춘다. 로컬 파일이
                // 없는 소스는 담아 둔 파일로 바꾸고, 아직 없으면 내용을 묻는다.
                let mut fetch: Vec<Source> = Vec::new();
                for frame in &mut self.frames {
                    let Some(source) = frame.source.as_mut() else {
                        continue;
                    };
                    if is_remote(source) {
                        match self.stored.get(&source_key(source)) {
                            Some(local) => {
                                source.path = Some(local.clone());
                                if let Some(map) =
                                    self.pages.as_ref().and_then(|p| p.lines.get(local))
                                {
                                    to_jsp(frame, map);
                                }
                            }
                            None if !fetch.iter().any(|f| source_key(f) == source_key(source)) => {
                                fetch.push(source.clone());
                            }
                            None => {}
                        }
                    } else if class_uri(source).is_some() {
                        // 아래에서 담아 둔 파일로 바꾼다.
                    } else if let Some(path) = source.path.as_mut() {
                        *path = crate::app::real_path(path);
                    }
                }
                self.use_class_files();
                for source in fetch {
                    let key = source_key(&source);
                    // 스택에는 멈춘 세션 밖의 소스도 있다(워커에서 멈추면 그 워커에 메시지를 보낸 화면 스크립트가
                    // 비동기 스택으로 나온다). 그 소스를 알린 세션을 알면 그대로 둔다.
                    if let Some(owner) = self.stack_session {
                        self.owners.entry(key.clone()).or_insert(owner);
                    }
                    // 인라인 스크립트는 화면의 글로 맞춘다(지워진 블록은 내용을 물을 수 없다).
                    if self.pages.is_some()
                        && page_lines::inline_script(&source_text(&source)).is_some()
                    {
                        self.loaded(key, source);
                    } else {
                        self.send(Request::Source(source));
                    }
                }
                self.frame = 0;
                self.send(Request::Scopes);
                self.reveal_frame()
            }
            Request::Scopes => {
                self.scopes = types::scopes(&body);
                // 비싸지 않은 범위(지역 변수 등)는 바로 불러와 펼쳐 둔다.
                let cheap: Vec<i64> = self
                    .scopes
                    .iter()
                    .filter(|s| !s.expensive)
                    .map(|s| s.variables_reference)
                    .collect();
                for reference in cheap {
                    self.send(Request::Variables(reference));
                }
                None
            }
            Request::Variables(reference) => {
                self.children.insert(reference, types::variables(&body));
                None
            }
            Request::Evaluate(expression) => {
                let value = body.get("result").and_then(Value::as_str).unwrap_or("");
                self.push_console(&format!("> {expression}\n{value}\n"));
                None
            }
            // 세션마다 온 목록을 모은다. 연 스크립트의 내용은 그 스크립트를 알린 세션에 묻는다.
            Request::LoadedSources(owner) => {
                for source in types::sources(&body).into_iter().filter(is_remote) {
                    let key = source_key(&source);
                    self.owners.entry(key.clone()).or_insert(owner);
                    if !is_console_input(&source)
                        && !self.scripts.iter().any(|s| source_key(s) == key)
                    {
                        self.scripts.push(source);
                    }
                }
                self.scripts.sort_by_key(source_key);
                None
            }
            Request::Source(source) => {
                let content = body.get("content").and_then(Value::as_str).unwrap_or("");
                let local = match self.store(&source, content) {
                    Ok(local) => local,
                    Err(e) => {
                        self.push_console(&format!("[오류] 스크립트를 담지 못했습니다: {e}\n"));
                        self.page_gone(&source_key(&source));
                        return None;
                    }
                };
                if let Some(session) = &mut self.session {
                    session.map_source(&local, &source);
                }
                let key = source_key(&source);
                // js-debug면 이 스크립트를 만든 JSP를 찾아 그 JSP의 중단점을 건다.
                let map = self
                    .pages
                    .is_some()
                    .then(|| self.match_page(&source, content));
                if let Some(pages) = &mut self.pages {
                    pages.asking.remove(&key);
                }
                self.placed(&key, local, map)
            }
            Request::PageScripts(key) => {
                // 화면의 글이 알려 온 블록과 같은 수면 차례로 짝짓는다(화면에는 스크립트가 끼워 넣은 것도
                // 있어 수가 다르면 어느 것이 블록인지 모른다).
                let texts = body
                    .get("result")
                    .and_then(Value::as_str)
                    .and_then(page_lines::page_scripts);
                let inline = self.pages.as_mut()?.inline.get_mut(&key)?;
                let starts: Vec<(usize, usize)> = inline.starts.iter().copied().collect();
                match texts.filter(|t| t.len() == starts.len()) {
                    Some(texts) => {
                        let blocks: Vec<(usize, usize, &str)> = starts
                            .iter()
                            .zip(&texts)
                            .map(|(&(line, column), text)| (line, column, text.as_str()))
                            .collect();
                        self.place_blocks(&key, &blocks)
                    }
                    None => {
                        if std::mem::take(&mut inline.again) {
                            self.send(Request::PageScripts(key));
                        } else {
                            self.page_fallback(&key);
                        }
                        None
                    }
                }
            }
            Request::CdpProxy(session) => {
                self.proxy_answered(session, Proxy::from_json(&body));
                None
            }
        }
    }

    /// 화면 스크립트 블록이 알려 왔다. 처음 보는 화면이면 글을 묻는다(묻는 중이면 답을 받은 뒤 다시 묻게
    /// 한다). 인라인 스크립트가 아니면 그 소스의 내용을 묻는다.
    fn loaded(&mut self, key: String, source: Source) {
        let Some(pages) = self.pages.as_mut() else {
            return;
        };
        let Some((_, line, column)) = page_lines::inline_script(&source_text(&source)) else {
            if pages.asking.insert(key) {
                self.send(Request::Source(source));
            }
            return;
        };
        let asking = pages.asking.insert(key.clone());
        let inline = pages.inline.entry(key.clone()).or_default();
        inline.starts.insert((line, column));
        inline.live = Some(source);
        if asking {
            self.ask_page(key);
        } else {
            inline.again = true;
        }
    }

    /// "화면 스크립트" 목록을 다시 묻는다: 화면이 있는 세션마다(다른 사이트의 `<iframe>`, 워커도) 묻고 모은다.
    /// 멈추지 않았을 때 요청을 받는 세션(페이지)만 물으면 그 아래 세션의 스크립트는 목록에 없어 열 수 없다.
    fn ask_scripts(&mut self) {
        let Some(session) = &self.session else {
            return;
        };
        let sessions = session.target_sessions();
        self.scripts.clear();
        for owner in sessions {
            self.send(Request::LoadedSources(owner));
        }
    }

    /// 화면의 블록 글을 묻는다: 그 화면을 알린 세션의 CDP 프록시가 있으면 따로 받고(처음이면 프록시부터
    /// 묻는다), 없으면 화면에서 읽는다.
    fn ask_page(&mut self, key: String) {
        let owner = self.owners.get(&key).copied();
        let Some(pages) = self.pages.as_mut() else {
            return;
        };
        let Some(owner) = owner else {
            return self.send(Request::PageScripts(key));
        };
        let proxy = match pages.proxies.entry(owner).or_default() {
            ProxyState::Ready(proxy) => proxy.clone(),
            ProxyState::Asking(waiting) => return waiting.push(key),
            state @ ProxyState::Unknown => {
                *state = ProxyState::Asking(vec![key]);
                return self.send(Request::CdpProxy(owner));
            }
            ProxyState::Missing => return self.send(Request::PageScripts(key)),
        };
        let starts: Vec<(usize, usize)> = pages
            .inline
            .get(&key)
            .map(|inline| inline.starts.iter().copied().collect())
            .unwrap_or_default();
        let page = shown(&key);
        self.spawn_cdp(move || {
            // 화면을 다 읽은 뒤에 받는다(HTML이 다 왔다). 읽는 중에 멈춰 있으면(다시 부른 화면의 맨 위 코드에서
            // 멈췄을 때) CDP가 HTML에 답하지 않으므로, 오래 읽는 중이면 미뤄 둔다(멈춰 있으면 이어 간 뒤에 받는다).
            if cdp::wait_loaded(&proxy, HTML_WAIT) == Ok(false) {
                return PageEvent::Deferred(key);
            }
            // 원래 HTML에서 블록 자리의 글을 자른다. 프레임 안 화면처럼 HTML을 받지 못하면(자리가 맞지 않아도)
            // 블록마다 브라우저의 디버거에서 받는다.
            let from_html = cdp::page_html(&proxy, &page).ok().and_then(|html| {
                page_lines::scripts_at(&html, &starts).map(|blocks| {
                    blocks
                        .into_iter()
                        .map(|(line, column, text)| (line, column, text.to_owned()))
                        .collect()
                })
            });
            let blocks = match from_html {
                Some(blocks) => Ok(blocks),
                None => cdp::script_blocks(&proxy, &page, &starts),
            };
            PageEvent::Blocks(key, owner, blocks)
        });
    }

    /// CDP 프록시로 할 일을 따로 돌린다(UI를 막지 않는다). 결과는 `poll`에서 받는다.
    fn spawn_cdp(&self, work: impl FnOnce() -> PageEvent + Send + 'static) {
        let Some(pages) = &self.pages else {
            return;
        };
        let (sender, ctx) = (pages.events.0.clone(), self.ctx.clone());
        thread::spawn(move || {
            let _ = sender.send(work());
            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
        });
    }

    /// 화면을 다 읽지 않아 HTML을 받지 않았다: 멈춰 있으면 이어 갈 때까지 미루고, 아니면 다시 묻는다.
    fn defer_page(&mut self, key: String) {
        let stopped = self.is_stopped();
        let Some(pages) = self.pages.as_mut() else {
            return;
        };
        if !stopped {
            self.ask_page(key);
        } else if !pages.deferred.contains(&key) {
            pages.deferred.push(key);
        }
    }

    /// 대상이 이어 갔다: 미룬 HTML을 받고, 사용자가 계속을 눌렀으면 미룬 다시 부르기를 한다.
    fn continued(&mut self) {
        let Some(pages) = self.pages.as_mut() else {
            return;
        };
        let deferred = std::mem::take(&mut pages.deferred);
        let after: Vec<(String, cdp::Target)> = if std::mem::take(&mut pages.continuing) {
            pages
                .reloads
                .iter()
                .filter_map(|(key, reload)| match reload {
                    Reload::AfterContinue(target) => Some((key.clone(), target.clone())),
                    _ => None,
                })
                .collect()
        } else {
            Vec::new()
        };
        for key in deferred {
            self.ask_page(key);
        }
        for (key, target) in after {
            self.reload_when_ready(key, target);
        }
    }

    /// 화면(`key`)을 맞춘 담은 파일에 JSP에서 온 중단점을 보냈는지.
    fn has_page_breakpoints(&self, key: &str) -> bool {
        let (Some(pages), Some(local)) = (&self.pages, self.stored.get(key)) else {
            return false;
        };
        pages
            .sent
            .get(local)
            .is_some_and(|origins| !origins.is_empty())
    }

    /// 화면(`key`)을 처음 맞췄다: 화면을 다 읽기를 기다려 다시 불러도 되는지 본다(화면마다 한 번). 다른 사이트의
    /// `<iframe>`이면 품은 세션들의 CDP 프록시도 쓴다(없으면 물어 둔 뒤 다시 본다).
    fn check_reload(&mut self, key: &str) {
        let has_breakpoints = self.has_page_breakpoints(key);
        let owner = self.owners.get(key).copied();
        let parents = match (&self.session, owner) {
            (Some(session), Some(owner)) => session.parents(owner),
            _ => Vec::new(),
        };
        let Some(pages) = self.pages.as_mut() else {
            return;
        };
        if !pages.inline.contains_key(key) || pages.reloads.contains_key(key) {
            return;
        }
        // 그 화면을 알린 세션과 품은 세션들의 프록시가 다 있어야 본다(아직 묻는 중이면 답을 받은 뒤 다시 본다).
        let mut outer = Vec::new();
        let mut ask = Vec::new();
        for session in owner.into_iter().chain(parents.iter().copied()) {
            match pages.proxies.entry(session).or_default() {
                ProxyState::Ready(proxy) if Some(session) != owner => outer.push(proxy.clone()),
                ProxyState::Ready(_) | ProxyState::Missing => {}
                ProxyState::Asking(_) => ask.push(None),
                state @ ProxyState::Unknown => {
                    *state = ProxyState::Asking(Vec::new());
                    ask.push(Some(session));
                }
            }
        }
        if !ask.is_empty() {
            if !pages.checks.iter().any(|k| k == key) {
                pages.checks.push(key.to_owned());
            }
            for session in ask.into_iter().flatten() {
                self.send(Request::CdpProxy(session));
            }
            return;
        }
        let Some((owner, ProxyState::Ready(proxy))) =
            owner.and_then(|owner| Some((owner, pages.proxies.get(&owner)?)))
        else {
            // 옛 js-debug(CDP 프록시 없음): 폼을 보내 연 화면인지 알 수 없어 다시 부르지 않는다.
            self.settle(key.to_owned(), Reload::Done);
            if has_breakpoints {
                self.push_console(&format!(
                    "[화면을 다시 부르지 않았습니다: {}] 이 js-debug에는 CDP 프록시가 없습니다. 화면을 불러올 때 \
                     도는 코드에 건 JSP 중단점은 화면을 다시 불러야 걸립니다.\n",
                    shown(key)
                ));
            }
            return;
        };
        let (proxy, page, key) = (proxy.clone(), shown(key), key.to_owned());
        pages.reloads.insert(key.clone(), Reload::Checking);
        self.spawn_cdp(move || {
            let loaded = cdp::page_loaded(&proxy, &page, LOAD_WAIT, &outer);
            PageEvent::Loaded(key, owner, loaded)
        });
    }

    /// 화면을 다 읽었다: 다시 불러도 되면 맞춘 중단점을 다시 보내 그 답을 받은 뒤 부른다(프레임 안 화면은 그
    /// 프레임만). 폼을 보내 연 화면, 처음 주소에서 다른 화면으로 간 프레임은 부르지 않고 알린다.
    fn on_page_loaded(&mut self, key: String, loaded: Result<cdp::Loaded, String>) {
        // 그사이 다른 세션에서 다시 알려 와 새로 본다(앞 세션의 프레임은 없다).
        if self.pages.as_ref().and_then(|p| p.reloads.get(&key)) != Some(&Reload::Checking) {
            return;
        }
        let target = match loaded {
            Ok(cdp::Loaded::Reload(target)) => Ok(target),
            Ok(cdp::Loaded::FormSubmit) => {
                Err("폼을 보내 연 화면이라 다시 부르면 폼을 다시 보낼 수 있습니다".to_owned())
            }
            Ok(cdp::Loaded::FrameMoved) => Err(
                "프레임이 처음 주소(src)에서 링크나 폼으로 다른 화면으로 가 있어 같은 화면을 다시 열 수 \
                 없을 수 있습니다"
                    .to_owned(),
            ),
            Err(e) => Err(e),
        };
        let has_breakpoints = self.has_page_breakpoints(&key);
        let Some(pages) = self.pages.as_mut() else {
            return;
        };
        let target = match target {
            Ok(target) => target,
            Err(why) => {
                self.settle(key.clone(), Reload::Done);
                if has_breakpoints {
                    self.push_console(&format!(
                        "[화면을 다시 부르지 않았습니다: {}] {why}. 화면을 불러올 때 도는 코드에 건 JSP 중단점은 \
                         화면을 다시 불러야 걸립니다.\n",
                        shown(&key)
                    ));
                }
                return;
            }
        };
        // 블록이 더 와서 다시 맞추는 중이면 그 맞춤이 보낸 중단점의 답을 기다린다.
        if pages.asking.contains(&key) {
            pages.reloads.insert(key, Reload::Deciding(target));
        } else if has_breakpoints {
            pages.reloads.insert(key.clone(), Reload::Deciding(target));
            if let Some(local) = self.stored.get(&key).cloned() {
                self.send_page(&local);
            }
        } else {
            self.settle(key, Reload::Done);
        }
    }

    /// 어댑터가 담은 파일(`local`)의 중단점에 답했다: 다시 부르기로 한 화면이면 이제 부른다(멈춰 있으면
    /// 사용자가 계속을 누른 뒤에).
    fn breakpoints_answered(&mut self, local: &Path) {
        let Some(key) = self
            .stored
            .iter()
            .find(|(_, path)| *path == local)
            .map(|(key, _)| key.clone())
        else {
            return;
        };
        let has_breakpoints = self.has_page_breakpoints(&key);
        let Some(pages) = self.pages.as_mut() else {
            return;
        };
        let Some(Reload::Deciding(target)) = pages.reloads.get(&key).cloned() else {
            return;
        };
        if pages.asking.contains(&key) {
            return;
        }
        if has_breakpoints {
            self.reload_when_ready(key, target);
        } else {
            self.settle(key, Reload::Done);
        }
    }

    /// 다시 부르기로 한 화면(`key`)을 부른다. 다만 그 화면을 품은 화면이 아직 다시 부를지 정하는 중이면 그
    /// 결정을 기다리고, 품은 화면을 이미 다시 불렀으면(그때 이 화면도 다시 열렸다) 부르지 않는다. 그래야 프레임
    /// 안의 프레임이 두 번 다시 열리지 않는다(맨 위 코드에서 두 번 멈추거나, 바뀐 프레임을 열려다 실패한다).
    /// 멈춰 있으면 사용자가 계속을 누른 뒤에 부른다.
    fn reload_when_ready(&mut self, key: String, target: cdp::Target) {
        let stopped = self.is_stopped();
        let owner = self.owners.get(&key).copied().unwrap_or_default();
        let Some(pages) = self.pages.as_ref() else {
            return;
        };
        let ancestor = |other: &str| target.ancestors().contains(&shown(other));
        // 품은 화면을 다시 불렀을 때 이 화면의 세션이 이미 있었으면 함께 다시 열렸다. 그 뒤에 열린 세션(다른 사이트의
        // 프레임이 새 세션으로 다시 열렸다)이면 맨 위 코드를 지나쳤으므로 따로 연다.
        let reopened = pages.reloads.iter().any(|(other, reload)| {
            *reload == Reload::Reloaded
                && ancestor(other)
                && pages
                    .reload_marks
                    .get(other)
                    .is_none_or(|&mark| owner <= mark)
        });
        if reopened {
            self.settle(key, Reload::Done);
        } else if pages.undecided().any(|other| ancestor(other)) {
            self.settle(key, Reload::Waiting(target));
        } else if stopped {
            self.settle(key, Reload::AfterContinue(target));
        } else {
            self.reload_page(key, target);
        }
    }

    /// 화면(`key`)의 다시 부르기를 `reload`로 바꾼다. 정해졌으면(불렀거나 부르지 않기로 했으면) 그 화면을
    /// 기다리던 프레임들을 다시 본다.
    fn settle(&mut self, key: String, reload: Reload) {
        let Some(pages) = self.pages.as_mut() else {
            return;
        };
        let settled = !reload.pending();
        pages.reloads.insert(key, reload);
        if settled {
            self.recheck_waiting();
        }
    }

    /// 품은 화면의 결정을 기다리던 프레임들을 다시 본다.
    fn recheck_waiting(&mut self) {
        let Some(pages) = &self.pages else {
            return;
        };
        let waiting: Vec<(String, cdp::Target)> = pages
            .reloads
            .iter()
            .filter_map(|(key, reload)| match reload {
                Reload::Waiting(target) => Some((key.clone(), target.clone())),
                _ => None,
            })
            .collect();
        for (key, target) in waiting {
            // 앞의 것을 다시 부르며 이미 정해졌을 수 있다.
            if matches!(
                self.pages.as_ref().and_then(|p| p.reloads.get(&key)),
                Some(Reload::Waiting(_))
            ) {
                self.reload_when_ready(key, target);
            }
        }
    }

    /// 화면을 다시 부른다(맨 위 화면이나 그 프레임, 한 번).
    fn reload_page(&mut self, key: String, target: cdp::Target) {
        let owner = self.owners.get(&key).copied();
        let Some(ProxyState::Ready(proxy)) =
            owner.and_then(|owner| self.pages.as_ref().and_then(|p| p.proxies.get(&owner)))
        else {
            return;
        };
        let (proxy, reloading) = (proxy.clone(), key.clone());
        let newest = self.session.as_ref().map(DebugSession::newest_session);
        if let (Some(pages), Some(newest)) = (self.pages.as_mut(), newest) {
            pages.reload_marks.insert(key.clone(), newest);
        }
        self.spawn_cdp(move || {
            let result = cdp::reload(&proxy, &target);
            PageEvent::Reloaded(reloading, result)
        });
        self.settle(key, Reload::Reloaded);
    }

    /// 세션(`session`)의 CDP 프록시 답을 받았다: 기다리던 화면들의 글을 묻고, 품은 세션의 프록시를 기다리던
    /// 화면들을 다시 본다.
    fn proxy_answered(&mut self, session: u64, proxy: Option<Proxy>) {
        let Some(pages) = self.pages.as_mut() else {
            return;
        };
        let state = proxy.map_or(ProxyState::Missing, ProxyState::Ready);
        let waiting = match pages.proxies.insert(session, state) {
            Some(ProxyState::Asking(waiting)) => waiting,
            _ => Vec::new(),
        };
        let checks = std::mem::take(&mut pages.checks);
        for key in waiting {
            self.ask_page(key);
        }
        for key in checks {
            self.check_reload(&key);
        }
    }

    /// 따로 받은 화면의 블록들로 맞춘다. 받지 못했으면(그사이 화면이 바뀌었다) 화면에서 글을 읽는다.
    fn on_page_blocks(
        &mut self,
        key: String,
        blocks: Result<Vec<(usize, usize, String)>, String>,
    ) -> Option<DebugNotice> {
        match blocks {
            Ok(blocks) if !blocks.is_empty() => {
                let blocks: Vec<(usize, usize, &str)> = blocks
                    .iter()
                    .map(|(line, column, text)| (*line, *column, text.as_str()))
                    .collect();
                self.place_blocks(&key, &blocks)
            }
            // 화면이 지금 열려 있지 않다(품은 화면이 다시 열리는 중 등). 다른 화면의 글로 맞추지 않는다.
            Err(e) if e == cdp::NOT_OPEN => {
                self.page_gone(&key);
                None
            }
            _ => {
                self.send(Request::PageScripts(key));
                None
            }
        }
    }

    /// 화면(`key`)의 블록을 맞추지 못했다: 묻기를 그만둔다. 화면이 다시 열려 블록이 오면 다시 묻고, 그사이
    /// 블록이 더 왔으면 바로 다시 묻는다(그대로 두면 이 화면을 다시는 묻지 않는다).
    fn page_gone(&mut self, key: &str) {
        let Some(pages) = self.pages.as_mut() else {
            return;
        };
        let again = pages
            .inline
            .get_mut(key)
            .is_some_and(|inline| std::mem::take(&mut inline.again));
        if again {
            self.ask_page(key.to_owned());
        } else {
            pages.asking.remove(key);
        }
    }

    /// 화면(`key`)의 블록들(시작 줄·칸은 1부터, 글)을 화면 줄에 놓아 담고, 블록마다 JSP를 찾는다. 담은 파일은
    /// 살아 있는 블록으로 잇는다(중단점이 화면 주소로 걸려 모든 블록에 든다). 묻는 사이 블록이 더 왔으면
    /// 다시 묻는다.
    fn place_blocks(&mut self, key: &str, blocks: &[(usize, usize, &str)]) -> Option<DebugNotice> {
        let inline = self.pages.as_mut()?.inline.get_mut(key)?;
        let again = std::mem::take(&mut inline.again);
        let live = inline.live.clone()?;
        let named = Source {
            name: Some(key.to_owned()),
            path: Some(PathBuf::from(key)),
            source_reference: live.source_reference,
            origin: None,
        };
        let local = match self.store(&named, &page_lines::assemble(blocks)) {
            Ok(local) => local,
            Err(e) => {
                self.push_console(&format!("[오류] 스크립트를 담지 못했습니다: {e}\n"));
                // 묻는 중으로 남기면 이 화면을 다시는 묻지 않고, 안의 프레임은 이 화면의 결정을 끝없이 기다린다.
                self.page_gone(key);
                return None;
            }
        };
        if let Some(session) = &mut self.session {
            session.map_source(&local, &live);
        }
        let map = self
            .page_files()
            .map(|files| PageMap::find(blocks, &files, &shown(key)));
        if again {
            self.ask_page(key.to_owned());
        } else if let Some(pages) = &mut self.pages {
            pages.asking.remove(key);
        }
        self.placed(key, local, map)
    }

    /// 화면에서 글을 읽지 못했다: 살아 있는 블록의 내용으로 맞춘다.
    fn page_fallback(&mut self, key: &str) {
        let live = self
            .pages
            .as_ref()
            .and_then(|pages| pages.inline.get(key)?.live.clone());
        match live {
            Some(live) => self.send(Request::Source(live)),
            None => {
                if let Some(pages) = &mut self.pages {
                    pages.asking.remove(key);
                }
            }
        }
    }

    /// 담은 화면 스크립트(`key`)의 JSP 맞춤을 바꾸고 중단점을 다시 보낸다(화면을 다시 불렀으면 소스 번호가
    /// 바뀌었다). 멈춘 프레임이 이 소스면 담은 파일(JSP를 찾았으면 JSP)을 가리키게 한다.
    fn placed(
        &mut self,
        key: &str,
        local: PathBuf,
        map: Option<Option<PageMap>>,
    ) -> Option<DebugNotice> {
        if let Some(map) = map {
            if let Some(pages) = &mut self.pages {
                match map {
                    Some(map) => pages.lines.insert(local.clone(), map),
                    None => pages.lines.remove(&local),
                };
            }
            self.send_page(&local);
            self.check_reload(key);
        }
        let map = self
            .pages
            .as_ref()
            .and_then(|p| p.lines.get(&local))
            .cloned();
        for frame in &mut self.frames {
            let Some(frame_source) = frame.source.as_mut() else {
                continue;
            };
            if is_remote(frame_source) && source_key(frame_source) == key {
                frame_source.path = Some(local.clone());
                if let Some(map) = &map {
                    to_jsp(frame, map);
                }
            }
        }
        if self.open_after.as_deref() == Some(key) {
            self.open_after = None;
            return Some(DebugNotice::Reveal(local, 0));
        }
        self.reveal_frame()
    }

    /// "디버그" 창: 도구 막대, 호출 스택, 변수.
    pub fn panel_ui(&mut self, ui: &mut egui::Ui) -> Option<DebugNotice> {
        let mut step = None;
        let mut script = None;
        let active = self.is_active() && self.stopping.is_none();
        let stopped = active && self.is_stopped();
        ui.horizontal(|ui| {
            for (label, shortcut, how, enabled) in [
                ("계속", "F5", Step::Continue, stopped),
                ("한 줄씩", "F10", Step::Over, stopped),
                ("들어가기", "F11", Step::In, stopped),
                ("나오기", "Shift+F11", Step::Out, stopped),
            ] {
                if ui
                    .add_enabled(enabled, egui::Button::new(label))
                    .on_hover_text(shortcut)
                    .clicked()
                {
                    step = Some(how);
                }
            }
            if ui
                .add_enabled(active && !stopped, egui::Button::new("일시 정지"))
                .on_hover_text("F6")
                .clicked()
            {
                self.pause();
            }
            if ui
                .add_enabled(active, egui::Button::new("멈춤"))
                .on_hover_text("Shift+F5")
                .clicked()
            {
                self.stop();
            }
            // 로컬 파일이 없는 스크립트(JSP 인라인 스크립트 등)를 열어 중단점을 건다. 창이 낮아도 보이게
            // 펼침 메뉴로 두고, 펼칠 때 목록을 묻는다.
            let loadable = active
                && self
                    .session
                    .as_ref()
                    .is_some_and(|s| s.capabilities().supports_loaded_sources_request);
            if loadable {
                let menu = ui.menu_button("화면 스크립트", |ui| {
                    if self.scripts.is_empty() {
                        ui.weak("프로젝트 파일이 없는 스크립트가 아직 없습니다");
                    }
                    for source in &self.scripts {
                        let mut name = shown(source.name.as_deref().unwrap_or("(이름 없음)"));
                        // JSP를 찾은 스크립트는 그 JSP 이름도 보인다(블록마다 다르면 모두).
                        if let Some(map) = self
                            .stored
                            .get(&source_key(source))
                            .and_then(|local| self.pages.as_ref()?.lines.get(local))
                        {
                            let jsps: Vec<String> = map
                                .files()
                                .iter()
                                .filter_map(|f| f.file_name())
                                .map(|n| n.to_string_lossy().into_owned())
                                .collect();
                            name.push_str(&format!(" → {}", jsps.join(", ")));
                        }
                        if ui.selectable_label(false, name).clicked() {
                            script = Some(source.clone());
                            ui.close();
                        }
                    }
                    ui.separator();
                    if ui.button("새로 고침").clicked() {
                        self.ask_scripts();
                    }
                });
                if menu.response.clicked() {
                    self.ask_scripts();
                }
                menu.response.on_hover_text(
                    "브라우저가 불러온 스크립트 중 프로젝트 파일이 없는 것. 열어서 중단점을 건다",
                );
            }
        });
        if let Some(how) = step {
            self.resume(how);
        }
        match (active, stopped) {
            (false, _) if self.stopping.is_some() => ui.weak("멈추는 중…"),
            (false, _) => ui.weak("디버그 중이 아닙니다. F5로 시작하세요."),
            (true, false) if !self.started => ui.weak(format!("시작하는 중: {}", self.name)),
            (true, false) => ui.weak(format!("실행 중: {}", self.name)),
            // 줄을 더하면 아래 호출 스택이 밀려 잘못 누르게 된다. 같은 줄에 붙인다.
            (true, true) if self.decompiled().is_some() => ui.label(format!(
                "멈춤: {} · 소스가 없어 디컴파일했습니다(멈춘 줄 대신 메서드를 선언한 줄)",
                self.name
            )),
            (true, true) => ui.label(format!("멈춤: {}", self.name)),
        };
        ui.separator();

        let mut notice = None;
        let mut load = Vec::new();
        // 스택이 깊어도(Rust는 main 아래로 20칸쯤) 변수가 보이게 나란히 두고 따로 굴린다. 좁으면 위아래로 나눈다.
        let picked = if ui.available_width() >= SIDE_BY_SIDE {
            ui.columns(2, |columns| {
                let picked = self.stack_ui(&mut columns[0], f32::INFINITY);
                self.scopes_ui(&mut columns[1], &mut load);
                picked
            })
        } else {
            let picked = self.stack_ui(ui, ui.available_height() / 2.0);
            ui.separator();
            self.scopes_ui(ui, &mut load);
            picked
        };
        if let Some(i) = picked.filter(|&i| i != self.frame) {
            self.frame = i;
            self.scopes.clear();
            self.children.clear();
            // 앞 프레임의 변수는 더 묻지 않는다.
            load.clear();
            self.send(Request::Scopes);
            notice = self.reveal_frame();
        } else if picked.is_some() {
            notice = self.reveal_frame();
        }

        if let Some(source) = script {
            let key = source_key(&source);
            match self.stored.get(&key) {
                Some(local) => notice = Some(DebugNotice::Reveal(local.clone(), 0)),
                None => {
                    self.open_after = Some(key);
                    self.send(Request::Source(source));
                }
            }
        }

        for reference in load {
            self.send(Request::Variables(reference));
        }
        notice
    }

    /// 호출 스택. 누른 프레임의 자리를 돌려준다.
    fn stack_ui(&self, ui: &mut egui::Ui, max_height: f32) -> Option<usize> {
        ui.strong("호출 스택");
        let mut picked = None;
        egui::ScrollArea::both()
            .id_salt("debug_stack")
            .max_height(max_height)
            .auto_shrink([false, max_height.is_finite()])
            .show(ui, |ui| {
                for (i, frame) in self.frames.iter().enumerate() {
                    let place = frame
                        .source
                        .as_ref()
                        .and_then(|s| {
                            s.name.clone().or_else(|| {
                                s.path
                                    .as_ref()
                                    .and_then(|p| p.file_name())
                                    .map(|n| n.to_string_lossy().into_owned())
                            })
                        })
                        .unwrap_or_default();
                    let text = format!("{}  {}:{}", frame.name, shown(&place), frame.line);
                    if ui.selectable_label(i == self.frame, text).clicked() {
                        picked = Some(i);
                    }
                }
            });
        picked
    }

    /// 고른 프레임의 변수. 펼쳤는데 아직 받지 않은 것은 `load`에 담는다.
    fn scopes_ui(&self, ui: &mut egui::Ui, load: &mut Vec<i64>) {
        ui.strong("변수");
        egui::ScrollArea::both()
            .id_salt("debug_variables")
            .auto_shrink(false)
            .show(ui, |ui| {
                for scope in &self.scopes {
                    egui::CollapsingHeader::new(&scope.name)
                        .id_salt(("scope", scope.variables_reference))
                        .default_open(!scope.expensive)
                        .show(ui, |ui| {
                            variables_ui(
                                ui,
                                scope.variables_reference,
                                &self.children,
                                &self.requests,
                                load,
                            );
                        });
                }
            });
    }

    /// 디버그 출력에서 식을 계산할 수 있는지: 대상을 띄웠고 끝내는 중이 아니며, 멈춰 있거나 멈추지 않아도 계산하는
    /// 어댑터다(js-debug·debugpy. 나머지는 멈춰 있어야 한다는 오류로 답한다).
    fn can_evaluate(&self) -> bool {
        self.session.is_some()
            && self.started
            && self.stopping.is_none()
            && (self.is_stopped() || adapters::evaluates_while_running(&self.adapter))
    }

    /// 디버그 출력의 식을 계산한다: 멈춰 있으면 그 자리에서, 아니면 실행 중인 대상(js-debug: 화면)에서.
    fn evaluate_console(&mut self) {
        if !self.can_evaluate() || self.expression.trim().is_empty() {
            return;
        }
        let expression = std::mem::take(&mut self.expression);
        self.send(Request::Evaluate(expression));
    }

    /// 지난 프레임에 [`FIND`]를 디버그 출력이 받았는지(읽으면 지운다).
    pub fn take_takes_find(&mut self) -> bool {
        std::mem::take(&mut self.takes_find)
    }

    /// "디버그 출력" 창: 대상의 출력과 식 계산, 찾기.
    /// Ctrl+클릭한 소스 자리와 그 기준 폴더를 돌려준다.
    pub fn console_ui(&mut self, ui: &mut egui::Ui) -> Option<(Frame, PathBuf)> {
        let (mut evaluate, mut typing) = (false, false);
        let hint = if self.is_stopped() || !adapters::evaluates_while_running(&self.adapter) {
            "멈춘 자리에서 계산할 식"
        } else {
            "실행 중인 대상(화면 등)에서 계산할 식"
        };
        ui.horizontal(|ui| {
            let label = ui.label("식");
            let field = ui
                .add_enabled(
                    self.can_evaluate(),
                    egui::TextEdit::singleline(&mut self.expression)
                        .hint_text(hint)
                        .desired_width(f32::INFINITY),
                )
                .labelled_by(label.id);
            evaluate = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            typing = field.has_focus();
        });
        if evaluate {
            self.evaluate_console();
        }
        let area = ui.available_rect_before_wrap();
        // 레이블은 키보드 포커스를 받지 않는다. 출력을 누르면 이 자리가 받아, Ctrl+F가 이 창의 찾기가 된다.
        let output = ui.interact(
            area,
            ui.make_persistent_id("debug_output"),
            egui::Sense::focusable_noninteractive(),
        );
        if output.contains_pointer() && ui.input(|i| i.pointer.any_released()) {
            output.request_focus();
        }
        let mut reveal = None;
        self.find_ui(ui, area, &output, typing, &mut reveal);
        let focused = output.has_focus();
        if focused {
            // 화살표로 고르는 동안 포커스가 옆 위젯으로 넘어가지 않게 한다.
            let filter = egui::EventFilter {
                horizontal_arrows: true,
                vertical_arrows: true,
                ..Default::default()
            };
            ui.memory_mut(|m| m.set_focus_lock_filter(output.id, filter));
        }
        egui::ScrollArea::vertical()
            .id_salt("debug_console")
            .auto_shrink(false)
            .stick_to_bottom(true)
            .show_viewport(ui, |ui, viewport| {
                let galley = egui::WidgetText::from(egui::RichText::new(&self.console).monospace())
                    .into_galley(
                        ui,
                        Some(egui::TextWrapMode::Wrap),
                        ui.available_width(),
                        egui::TextStyle::Monospace,
                    );
                let marks = ui.painter().add(egui::Shape::Noop);
                // 글이 짧아도 빈 자리까지 눌러 고르고 메뉴를 띄울 수 있게 보이는 만큼 채운다.
                let size = galley
                    .size()
                    .max(egui::vec2(ui.available_width(), viewport.height()));
                let (_, response) =
                    ui.allocate_exact_size(size, egui::Sense::CLICK | egui::Sense::DRAG);
                self.pick_ui(ui, &response, &galley, focused);
                if response.drag_stopped() || self.menu_ui(ui, &response) {
                    output.request_focus();
                }
                if let Some(find) = &self.find {
                    let origin = response.rect.min.to_vec2();
                    let clip = ui.clip_rect().translate(-origin);
                    let none: Matches = Box::new(|_| Vec::new());
                    let matches = find.matches.as_ref().unwrap_or(&none);
                    let (cells, seen) = found_cells(&galley, clip.y_range(), matches);
                    self.seen = seen;
                    let current = self.found.as_ref().map(|f| f.start);
                    let cells = cells.into_iter().map(|(at, cell)| {
                        let fill = match current == Some(at) {
                            true => ui.visuals().selection.bg_fill,
                            false => crate::editor_view::match_fill(),
                        };
                        egui::Shape::rect_filled(cell.translate(origin), 0.0, fill)
                    });
                    ui.painter().set(marks, egui::Shape::Vec(cells.collect()));
                    if let (Some(at), Some(covered)) = (current, reveal) {
                        let index = galley.text()[..at].chars().count();
                        let cell = galley.pos_from_cursor(egui::text::CCursor::new(index));
                        let top = clip.top() + covered as f32 * cell.height();
                        if cell.top() < top || cell.bottom() > clip.bottom() {
                            ui.scroll_to_rect(cell.translate(origin), Some(egui::Align::Center));
                        }
                    }
                }
                if !response.contains_pointer() || !crate::editor_view::click_modifiers(ui).command
                {
                    return None;
                }
                let pointer = response.interact_pointer_pos().or(response.hover_pos())?;
                let origin = response.rect.min;
                let (cells, frame) = link_at(&galley, pointer - origin)?;
                ui.set_cursor_icon(egui::CursorIcon::PointingHand);
                let stroke = egui::Stroke::new(1.0, ui.visuals().hyperlink_color);
                for cell in cells {
                    let cell = cell.translate(origin.to_vec2());
                    ui.painter()
                        .line_segment([cell.left_bottom(), cell.right_bottom()], stroke);
                }
                response.clicked().then(|| (frame, self.cwd.clone()))
            })
            .inner
    }

    /// 출력을 그리고, 끌거나 눌러 고른다. egui의 레이블은 오른쪽 단추를 눌러도 고른 것을 풀고, 고른 글자를 알려
    /// 주지 않아 메뉴를 붙일 수 없다.
    fn pick_ui(
        &mut self,
        ui: &egui::Ui,
        response: &egui::Response,
        galley: &std::sync::Arc<egui::Galley>,
        focused: bool,
    ) {
        use egui::PointerButton::Primary;
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::accesskit::Role::Label, true, galley.text())
        });
        if response.hovered() {
            ui.set_cursor_icon(egui::CursorIcon::Text);
        }
        let origin = response.rect.min;
        let before = self.picked.range(galley);
        if ui.input(|i| i.pointer.button_down(Primary) || i.pointer.button_released(Primary))
            && let Some(pointer) = ui.ctx().pointer_interact_pos()
        {
            let at = galley.cursor_from_pos(pointer - origin);
            self.picked
                .pointer_interaction(ui, response, at, galley, response.dragged());
        }
        if focused && let Some(mut range) = self.picked.range(galley) {
            let os = ui.ctx().os();
            let events = ui.input(|i| i.events.clone());
            for event in &events {
                if range.on_event(os, event, galley, response.id) {
                    self.picked.set_char_range(Some(range));
                }
            }
            if events.contains(&egui::Event::Copy)
                && let Some(text) = self.selected()
            {
                ui.copy_text(text.to_owned());
            }
        }
        let range = self.picked.range(galley);
        let mut painted = galley.clone();
        if let Some(range) = range {
            if before.map(|b| b.primary) != Some(range.primary) {
                let cursor = galley.pos_from_cursor(range.primary);
                ui.scroll_to_rect(cursor.translate(origin.to_vec2()), None);
            }
            visuals::paint_text_selection(&mut painted, ui.visuals(), &range, None);
        }
        ui.painter()
            .galley(origin, painted, ui.visuals().text_color());
        let transform = egui::emath::TSTransform::from_translation(origin.to_vec2());
        accesskit_text::update_accesskit_for_text_widget(
            ui.ctx(),
            response.id,
            range,
            transform,
            galley,
        );
    }

    /// 출력을 오른쪽 클릭한 메뉴. 항목을 누르거나 `Esc`로 닫아 출력에 포커스를 돌려줘야 하면 true.
    fn menu_ui(&mut self, ui: &egui::Ui, response: &egui::Response) -> bool {
        let (mut copy, mut sql, mut find, mut clear) = (false, false, false, false);
        let menu = response.context_menu(|ui| {
            let item = |ui: &mut egui::Ui, enabled, label, key: Option<&egui::KeyboardShortcut>| {
                let key = key.map_or_else(String::new, |key| ui.ctx().format_shortcut(key));
                let button = egui::Button::new(label).shortcut_text(key);
                ui.add_enabled(enabled, button).clicked()
            };
            copy = item(ui, self.selected().is_some(), "복사", Some(&COPY));
            find = item(ui, true, "찾기", Some(&FIND));
            sql = crate::sql_console::log_sql_item(ui, self.selected().unwrap_or_default());
            ui.separator();
            clear = item(ui, !self.console.is_empty(), "출력 지우기", None);
        });
        if copy && let Some(text) = self.selected() {
            ui.copy_text(text.to_owned());
        }
        if find {
            self.open_find(true);
            ui.ctx().request_repaint();
        }
        if clear {
            self.console.clear();
            self.picked = TextCursorState::default();
            self.find = None;
            self.found = None;
        }
        let escape = menu.is_some() && ui.input(|i| i.key_pressed(egui::Key::Escape));
        copy || sql || find || clear || escape
    }

    /// 디버그 출력에서 고른 글자.
    pub fn selected(&self) -> Option<&str> {
        let range = self.picked.char_range()?;
        Some(range.slice_str(&self.console)).filter(|text| !text.is_empty())
    }

    /// 찾기 줄을 연다. `fill`이면 끌어서 고른 글자가 한 줄일 때 그것을 찾는다.
    fn open_find(&mut self, fill: bool) {
        let picked = self.selected().filter(|text| fill && !text.contains('\n'));
        let picked = picked.map(str::to_owned);
        let find = self.find.get_or_insert_default();
        find.focus = true;
        if let (Some(text), Some(range)) = (picked, self.picked.char_range()) {
            let first = range.sorted_cursors()[0].index;
            let start = text_cursor_state::byte_index_from_char_index(&self.console, first).0;
            self.found = Some(start..start + text.len());
            find.fill(text);
        }
    }

    /// 디버그 출력의 찾기 줄. 옮긴 자리를 보여야 하면 `reveal`에 찾기 줄이 가린 윗줄 수를 둔다.
    fn find_ui(
        &mut self,
        ui: &egui::Ui,
        area: egui::Rect,
        output: &egui::Response,
        typing: bool,
        reveal: &mut Option<usize>,
    ) {
        let field = output.id.with("find");
        let typing = typing || self.find.is_some() && ui.memory(|m| m.has_focus(field));
        self.takes_find = typing || output.has_focus();
        if self.takes_find && ui.input_mut(|i| i.consume_shortcut(&FIND)) {
            self.open_find(output.has_focus());
        }
        let Some(find) = &mut self.find else {
            return;
        };
        let row = ui.text_style_height(&egui::TextStyle::Monospace);
        let (console, found, seen) = (&self.console, &mut self.found, self.seen);
        let picked = &mut self.picked;
        let close = find.ui(
            ui,
            field,
            area,
            row,
            "디버그 출력에서 찾기",
            |matches, step, covered| {
                let all: Vec<_> = matches.map_or_else(Vec::new, |m| found_in(console, m).collect());
                let at = found.as_ref().map_or(seen, |f| f.start);
                // 끝에 닿으면 반대쪽 끝으로 간다.
                *found = match step {
                    FindStep::Near => search::prev_match(&all, at + 1),
                    FindStep::Up => search::prev_match(&all, at),
                    FindStep::Down => search::next_match(&all, at + 1),
                };
                // 지금 자리가 고른 글자다. 앞서 고른 것을 남기면 같은 색이라 어디가 지금 자리인지 모른다.
                *picked = found.as_ref().map_or_else(Default::default, |found| {
                    let start = console[..found.start].chars().count();
                    let end = start + console[found.clone()].chars().count();
                    let cursor = |at: usize| egui::text::CCursor::new(at);
                    CCursorRange::two(cursor(start), cursor(end)).into()
                });
                *reveal = Some(covered);
                let i = all.iter().position(|m| Some(m) == found.as_ref())?;
                Some((i + 1, all.len()))
            },
        );
        if close {
            self.find = None;
            self.found = None;
            output.request_focus();
        }
    }

    #[cfg(test)]
    pub fn console(&self) -> &str {
        &self.console
    }

    /// 디버그 출력에서 찾은 지금 자리의 글과 그 앞의 줄 수.
    #[cfg(test)]
    pub fn found(&self) -> Option<(&str, usize)> {
        let found = self.found.clone()?;
        let line = self.console[..found.start].matches('\n').count();
        Some((&self.console[found], line))
    }

    #[cfg(test)]
    pub fn finding(&self) -> bool {
        self.find.is_some()
    }

    /// 어댑터 표준 오류의 마지막 줄들(시험이 시간 초과일 때 까닭을 보인다).
    #[cfg(test)]
    pub fn adapter_stderr(&self) -> Vec<String> {
        self.session
            .as_ref()
            .map(DebugSession::stderr_tail)
            .unwrap_or_default()
    }
}

/// 빌드 명령을 플랫폼 셸로 돌려 출력을 모은다. 실패(0이 아닌 종료 코드)면 Err.
fn run_build(line: &str, dir: &Path) -> Result<String, String> {
    let output = run_hidden(line, dir, &BTreeMap::new())
        .map_err(|e| format!("빌드 명령을 실행하지 못했습니다: {e}\n"))?;
    let text = output.stdout + &output.stderr;
    if output.status.success() {
        Ok(text)
    } else {
        Err(format!("{text}[빌드 실패: {}]\n", output.status))
    }
}

/// 숨겨 돌린 명령의 결과. 출력은 UTF-8·CP949를 가려 읽는다.
pub(crate) struct Output {
    pub status: std::process::ExitStatus,
    pub stdout: String,
    pub stderr: String,
}

/// 명령 줄을 콘솔 창 없이 플랫폼 셸로 돌려 끝날 때까지 기다린다(빌드·의존성 풀기·저장 시 작업).
pub(crate) fn run_hidden(
    line: &str,
    dir: &Path,
    env: &BTreeMap<String, String>,
) -> std::io::Result<Output> {
    let mut command = shell(line);
    command.current_dir(dir).envs(env);
    ferrite_lsp::client::hide_console(&mut command);
    let output = command.output()?;
    let decode = |bytes: &[u8]| {
        ferrite_core::text_file::decode(bytes)
            .map(|c| c.text)
            .unwrap_or_else(|_| String::from_utf8_lossy(bytes).into_owned())
    };
    Ok(Output {
        status: output.status,
        stdout: decode(&output.stdout),
        stderr: decode(&output.stderr),
    })
}

/// 출력의 끝 몇 줄(빈 줄은 빼고 ` / `로 잇는다). 실패를 한 줄로 알릴 때.
pub(crate) fn tail(text: &str, lines: usize) -> String {
    let mut tail: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .rev()
        .take(lines)
        .collect();
    tail.reverse();
    tail.join(" / ")
}

/// `text`의 줄마다 찾은 자리(바이트).
fn found_in<'a>(text: &'a str, matches: &'a Matches) -> impl Iterator<Item = Range<usize>> + 'a {
    let mut next = 0;
    text.split('\n').flat_map(move |line| {
        let start = next;
        next += line.len() + 1;
        matches(line)
            .into_iter()
            .map(move |m| start + m.start..start + m.end)
    })
}

/// 배치한 출력에서 높이 `seen`에 드는 줄의 찾은 자리(시작 바이트)와 그 네모, 보이는 마지막 줄의 끝(바이트).
/// 접힌 줄에 걸친 것은 네모가 여럿이다.
fn found_cells(
    galley: &egui::Galley,
    seen: egui::Rangef,
    matches: &Matches,
) -> (Vec<(usize, egui::Rect)>, usize) {
    let text = galley.text();
    // 보이는 행과 그 첫 글자, 첫 행이 든 줄의 첫 글자.
    let (mut rows, mut start) = (Vec::new(), 0);
    let (mut first, mut line) = (0, 0);
    for row in &galley.rows {
        if row.rect().top() > seen.max {
            break;
        }
        if row.rect().bottom() >= seen.min {
            if rows.is_empty() {
                start = line;
            }
            rows.push((first, row));
        }
        first += row.char_count_including_newline().0;
        if row.ends_with_newline {
            line = first;
        }
    }
    let byte = |index| {
        text.char_indices()
            .nth(index)
            .map_or(text.len(), |(i, _)| i)
    };
    let from = byte(start);
    let end = byte(first);
    let end = match text[..end].strip_suffix('\n') {
        Some(lines) => lines.len(),
        None => text[end..].find('\n').map_or(text.len(), |i| end + i),
    };
    let mut cells = Vec::new();
    let (mut at, mut index) = (from, start);
    for found in found_in(&text[from..end], matches) {
        let found = from + found.start..from + found.end;
        let left = index + text[at..found.start].chars().count();
        let right = left + text[found.clone()].chars().count();
        (at, index) = (found.end, right);
        for (first, row) in &rows {
            let last = first + row.char_count_excluding_newline().0;
            let (left, right) = (left.max(*first), right.min(last));
            if left < right {
                let x = |index: usize| row.pos.x + row.x_offset((index - first).into());
                let cell = egui::Rect::from_x_y_ranges(x(left)..=x(right), row.rect().y_range());
                cells.push((found.start, cell));
            }
        }
    }
    (cells, end)
}

/// 배치한 출력의 `at`에 적힌 소스 자리와 그 글자들의 네모.
fn link_at(galley: &egui::Galley, at: egui::Vec2) -> Option<(Vec<egui::Rect>, Frame)> {
    let text = galley.text();
    let index = galley.cursor_from_pos(at).index.0;
    let byte = text
        .char_indices()
        .nth(index)
        .map_or(text.len(), |(byte, _)| byte);
    let start = text[..byte].rfind('\n').map_or(0, |i| i + 1);
    let end = text[byte..].find('\n').map_or(text.len(), |i| byte + i);
    let line = &text[start..end];
    let first = text[..start].chars().count();
    // 접힌 줄에서는 글자의 왼쪽은 다음 행, 오른쪽은 앞 행의 자리다.
    let edge = |index: usize, prefer_next_row| {
        galley.pos_from_cursor(egui::text::CCursor {
            index: index.into(),
            prefer_next_row,
        })
    };
    console_link::links(line)
        .into_iter()
        .find_map(|(range, frame)| {
            let from = first + line[..range.start].chars().count();
            let cells: Vec<_> = (from..from + line[range].chars().count())
                .map(|i| egui::Rect::from_min_max(edge(i, true).min, edge(i + 1, false).max))
                .collect();
            cells
                .iter()
                .any(|cell| cell.contains(at.to_pos2()))
                .then_some((cells, frame))
        })
}

/// 구성의 어댑터를 띄울 방법. `debug.toml`의 `[[adapter]]`가 먼저이고, 없으면 목록의 어댑터(설치한 것,
/// 없으면 PATH).
pub(crate) fn resolve_adapter(name: &str, servers: &Path, root: &Path) -> Result<Adapter, String> {
    let custom = debug_config::load_adapters(root)?;
    match custom.iter().find(|a| a.name == name) {
        Some(adapter) => custom_adapter(adapter, root),
        None => adapters::resolve(name, servers, root),
    }
}

/// 사용자 어댑터: command만이면 표준 입출력, address만이면 붙기, 둘 다면 띄우고 그 주소에 붙기.
fn custom_adapter(adapter: &CustomAdapter, root: &Path) -> Result<Adapter, String> {
    let address = adapter.socket()?;
    let root_text = root.to_string_lossy();
    let command = adapter
        .command
        .as_deref()
        .map(|c| c.trim().replace("${workspaceFolder}", &root_text))
        .filter(|c| !c.is_empty());
    let program = match command {
        None => None,
        // 경로로 적었으면 프로젝트 루트 기준, 이름만 적었으면 PATH에서 찾는다.
        Some(command) if command.contains(['/', '\\']) => Some(root.join(command)),
        Some(command) => Some(ferrite_lsp::client::find_program(&command).ok_or_else(|| {
            format!(
                "디버그 어댑터 {}의 {command}을(를) PATH에서 찾지 못했습니다",
                adapter.name
            )
        })?),
    };
    let args = adapter.resolved_args(root);
    let env: Vec<(String, String)> = adapter.env.clone().into_iter().collect();
    let cwd = Some(root.to_path_buf());
    match (program, address) {
        (Some(program), None) => Ok(Adapter::Stdio {
            program,
            args,
            cwd,
            env,
        }),
        (None, Some(address)) => Ok(Adapter::Tcp(address)),
        (Some(program), Some(address)) => Ok(Adapter::Listening {
            program,
            args,
            cwd,
            env,
            address: Some(address),
        }),
        (None, None) => Err(format!(
            "디버그 어댑터 {}에는 command나 address가 있어야 합니다",
            adapter.name
        )),
    }
}

/// 명령 줄을 실행할 플랫폼 셸(터미널의 실행 구성과 같다).
pub(crate) fn shell(line: &str) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut command = Command::new("cmd.exe");
        command
            .args(["/d", "/s", "/c"])
            .raw_arg(format!("\"{line}\""));
        command
    }
    #[cfg(not(windows))]
    {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_owned());
        let mut command = Command::new(shell);
        command.args(["-l", "-c", line]);
        command
    }
}

#[derive(Clone, Copy)]
pub enum Step {
    Continue,
    Over,
    In,
    Out,
}

/// 화면에 보일 변수 이름. java-debug는 방금 나온 메서드가 돌려준 값을 `⎯►이름()`(Linux는 `->이름()`)으로 준다. 앞의 것은
/// 글꼴에 없는 글자라 둘 다 `→ 이름()`으로 보인다.
fn variable_name(name: &str) -> std::borrow::Cow<'_, str> {
    match name.strip_prefix("⎯►").or(name.strip_prefix("->")) {
        Some(method) => format!("→ {method}").into(),
        None => name.into(),
    }
}

/// 변수 목록. 펼칠 수 있는 변수는 펼칠 때 자식을 불러온다(`load`에 모아 그린 뒤 요청한다).
fn variables_ui(
    ui: &mut egui::Ui,
    reference: i64,
    children: &HashMap<i64, Vec<Variable>>,
    requests: &HashMap<i64, Request>,
    load: &mut Vec<i64>,
) {
    let Some(variables) = children.get(&reference) else {
        let requested = requests
            .values()
            .any(|r| matches!(r, Request::Variables(x) if *x == reference));
        if !requested {
            load.push(reference);
        }
        ui.weak("불러오는 중…");
        return;
    };
    if variables.is_empty() {
        ui.weak("(없음)");
    }
    for variable in variables {
        let text = format!("{} = {}", variable_name(&variable.name), variable.value);
        let hover = variable.type_name.as_deref().unwrap_or("");
        if variable.variables_reference > 0 {
            egui::CollapsingHeader::new(text)
                .id_salt(("variable", variable.variables_reference))
                .show(ui, |ui| {
                    variables_ui(ui, variable.variables_reference, children, requests, load);
                })
                .header_response
                .on_hover_text(hover);
        } else {
            let label = ui.label(text);
            if !hover.is_empty() {
                label.on_hover_text(hover);
            }
        }
    }
}

#[cfg(test)]
impl Debugger {
    /// 시험용: 어댑터에서 받은 것처럼 그 파일을 담아 둔 소스로 둔다.
    pub(crate) fn mark_stored(&mut self, path: PathBuf) {
        self.stored
            .insert(path.to_string_lossy().into_owned(), path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 창이 좁아 접힌 줄에서도 글자마다 제자리를 찾는다. 한글이 앞에 있어도 같다.
    #[test]
    fn 접힌_출력에서도_누른_자리를_찾는다() {
        let ctx = egui::Context::default();
        ctx.run_ui(egui::RawInput::default(), |_| {})
            .textures_delta
            .clear();
        let text = "시작\n가나다 src/main/java/egov/board/a.js:12 과 web/b.js:3\n끝 c.js:9\n";
        for width in [f32::INFINITY, 200.0, 60.0] {
            let galley = ctx.fonts_mut(|f| {
                f.layout(
                    text.to_owned(),
                    egui::FontId::monospace(13.0),
                    egui::Color32::WHITE,
                    width,
                )
            });
            assert_eq!(galley.rows.len() > 4, width < 300.0, "{width}");
            let mut index = 0;
            let mut read = String::new();
            for row in &galley.rows {
                for glyph in &row.glyphs {
                    let center = row.pos.to_vec2() + glyph.logical_rect().center().to_vec2();
                    if let Some((cells, frame)) = link_at(&galley, center) {
                        read.push(glyph.chr);
                        let shown = format!("{}:{}", frame.file, frame.line);
                        assert_eq!(cells.len(), shown.chars().count(), "{width}");
                    } else {
                        read.push(' ');
                    }
                    index += 1;
                }
            }
            assert_eq!(index, text.chars().filter(|&c| c != '\n').count());
            assert_eq!(
                read.split_whitespace().collect::<Vec<_>>(),
                ["src/main/java/egov/board/a.js:12", "web/b.js:3", "c.js:9"],
                "{width}"
            );
        }
        // 줄 끝 오른쪽의 빈 곳은 자리가 아니다.
        let galley = ctx.fonts_mut(|f| {
            f.layout_no_wrap(
                "a.js:1".into(),
                egui::FontId::monospace(13.0),
                egui::Color32::WHITE,
            )
        });
        assert!(link_at(&galley, galley.size() + egui::vec2(20.0, -2.0)).is_none());
    }

    #[test]
    fn debug_toml의_사용자_어댑터를_먼저_고른다() {
        let root = std::env::temp_dir().join(format!("ferrite-custom-dap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".ferrite")).unwrap();
        std::fs::write(
            root.join(".ferrite/debug.toml"),
            "[[adapter]]\nname = \"vendor-stdio\"\ncommand = \"tools/dap\"\nargs = [\"--root\", \"${workspaceFolder}\"]\n\
             env = { VENDOR = \"1\" }\n\n\
             [[adapter]]\nname = \"vendor-tcp\"\naddress = \"127.0.0.1:4711\"\n\n\
             [[adapter]]\nname = \"vendor-server\"\ncommand = \"${workspaceFolder}/tools/server\"\naddress = \"127.0.0.1:4712\"\n\n\
             [[adapter]]\nname = \"없는 프로그램\"\ncommand = \"ferrite-no-such-dap\"\n",
        )
        .unwrap();
        let servers = root.join("servers");
        let resolve = |name: &str| resolve_adapter(name, &servers, &root);
        match resolve("vendor-stdio").unwrap() {
            Adapter::Stdio {
                program, args, env, ..
            } => {
                assert_eq!(program, root.join("tools/dap"));
                assert_eq!(
                    args,
                    ["--root".to_owned(), root.to_string_lossy().into_owned()]
                );
                assert_eq!(env, [("VENDOR".to_owned(), "1".to_owned())]);
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            resolve("vendor-tcp").unwrap(),
            Adapter::Tcp(a) if a.port() == 4711
        ));
        match resolve("vendor-server").unwrap() {
            Adapter::Listening {
                program, address, ..
            } => {
                assert_eq!(program, root.join("tools/server"));
                assert_eq!(address.map(|a| a.port()), Some(4712));
            }
            other => panic!("{other:?}"),
        }
        let error = resolve("없는 프로그램").err().unwrap();
        assert!(error.contains("ferrite-no-such-dap"), "{error}");
        // 적지 않은 이름은 목록의 어댑터로 고른다.
        let error = resolve("vendor-없음").err().unwrap();
        assert!(error.contains("알 수 없는 디버그 어댑터"), "{error}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn source(path: &str, reference: i64) -> Source {
        Source {
            name: Some(path.into()),
            path: Some(path.into()),
            source_reference: reference,
            origin: None,
        }
    }

    #[test]
    fn 줄_끝을_맞추고_거둔_요청은_알리지_않는다() {
        let mut debugger = Debugger::default();
        for text in ["\r\n사과 84\r\n", "결과", " 42\r", "\n진행 1\r진행 2\n"] {
            debugger.push_console(text);
        }
        assert_eq!(debugger.console(), "\n사과 84\n결과 42\n진행 1\r진행 2\n");
        debugger.console.clear();
        for cancelled in ["<cancelled>", "cancelled"] {
            assert!(
                debugger
                    .on_response(Request::Variables(7), Err(cancelled.into()))
                    .is_none()
            );
        }
        assert_eq!(debugger.console(), "");
        debugger.on_response(Request::Variables(7), Err("invalid".into()));
        debugger.on_response(Request::Evaluate("a".into()), Err("<cancelled>".into()));
        assert_eq!(debugger.console(), "[오류] invalid\n[오류] <cancelled>\n");
    }

    #[test]
    fn 접힌_줄의_가운데만_보여도_줄_전체에서_찾는다() {
        let text = format!("앞\n{}z\n끝", "a".repeat(60));
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let font = egui::FontId::monospace(12.0);
            let color = egui::Color32::WHITE;
            let galley = ui.fonts_mut(|f| f.layout(text.clone(), font, color, 100.0));
            assert!(galley.rows.len() > 5, "여러 행으로 접힌다");
            let row = galley.rows[2].rect();
            let matches: Matches =
                Box::new(|line| Vec::from_iter(line.starts_with('a').then_some(0..line.len())));
            let (cells, end) = found_cells(&galley, row.y_range().shrink(1.0), &matches);
            let [(at, cell)] = cells[..] else {
                panic!("{cells:?}");
            };
            assert_eq!(at, text.find('a').unwrap());
            assert!(
                (cell.left() - row.left()).abs() < 1.0 && (cell.right() - row.right()).abs() < 1.0
            );
            assert_eq!(cell.y_range(), row.y_range());
            assert_eq!(&text[end..], "\n끝");
        });
        output.textures_delta.clear();
    }

    #[test]
    fn 앞을_버려도_찾은_자리는_같은_글이다() {
        let mut debugger = Debugger::default();
        debugger.push_console("첫 줄\n둘째 줄\n");
        let at = debugger.console.find("둘째").unwrap();
        debugger.found = Some(at..at + "둘째".len());
        let pick = |from: usize| egui::text::CCursor::new(from);
        debugger.picked = CCursorRange::two(pick(4), pick(6)).into();
        assert_eq!(debugger.selected(), Some("둘째"));
        debugger.push_console(&"x".repeat(CONSOLE_LIMIT + at - debugger.console.len()));
        assert_eq!(debugger.found(), Some(("둘째", 0)));
        assert_eq!(debugger.selected(), Some("둘째"));
        debugger.push_console("넘친다");
        assert_eq!(debugger.found(), None);
        assert_eq!(debugger.selected(), None);
    }

    #[test]
    fn 라이브러리_클래스에_멈추면_jdtls에_소스를_물어_보인다() {
        const URI: &str = "jdt://contents/java.base/java.lang/Integer.class?=demo/C:%5C/jdk%5C/lib%5C/jrt-fs.jar%60java.base=/<java.lang(Integer.class";
        let dir = std::env::temp_dir().join(format!("ferrite-class-{}", std::process::id()));
        let mut debugger = Debugger {
            sources: Some(dir.clone()),
            ..Debugger::default()
        };
        let stack = json!({ "stackFrames": [
            { "id": 1, "name": "Integer.valueOf(int)", "line": 1081, "source": { "name": "Integer.java", "path": URI } },
            { "id": 2, "name": "Main.main(String[])", "line": 22, "source": { "name": "Main.java", "path": dir.join("Main.java") } },
        ] });
        let notice = debugger.on_response(Request::StackTrace, Ok(stack.clone()));
        assert!(matches!(notice, Some(DebugNotice::ClassSource(uri)) if uri == URI));
        assert_eq!(debugger.location(), None, "주소를 파일로 열지 않는다");

        let notices = debugger.class_source(URI, "package java.lang;\n");
        assert_eq!(notices.len(), 1);
        let Some((local, 1080)) = debugger.location() else {
            panic!("{:?}", debugger.location());
        };
        let local = local.to_path_buf();
        assert!(matches!(&notices[0], DebugNotice::Reveal(path, 1080) if *path == local));
        assert_eq!(local.file_name().unwrap(), "Integer.java");
        assert!(debugger.is_stored(&local));

        // 다시 멈추면 묻지 않고 담아 둔 것을 보인다.
        let notice = debugger.on_response(Request::StackTrace, Ok(stack));
        assert!(matches!(notice, Some(DebugNotice::Reveal(path, 1080)) if path == local));
        // jdt.ls의 정의는 같은 클래스를 다른 주소로 준다. 같은 파일에 담는다.
        let definition = "jdt://contents/java.base/java.lang/Integer.java?=demo/C:%5C/jdk%5C/lib%5C/jrt-fs.jar%60java.base=/%3Cjava.lang%28Integer.class";
        assert_eq!(
            debugger.class_file(definition),
            Some((local.as_path(), false))
        );
        assert_eq!(debugger.class_of(&local), Some(URI));
        // 안쪽 클래스도 같은 파일이다.
        let cache = definition.replace("Integer.class", "Integer$IntegerCache.class");
        assert_eq!(outer_class(&cache), definition);
        assert_eq!(
            outer_class("jdt://x/$Proxy.class?=(a/b$C/D.class"),
            "jdt://x/$Proxy.class?=(a/b$C/D.class"
        );
        assert_eq!(debugger.class_file(&cache), Some((local.as_path(), false)));

        // 그사이 다른 프레임을 골랐으면 담아만 둔다.
        let other = "jdt://contents/lib.jar/a.b/Outer$Inner.class?=demo";
        assert!(debugger.class_source(other, "").is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn 소스가_없는_클래스는_메서드를_보이고_소스를_받으면_바꾼다() {
        const URI: &str = "jdt://contents/lib.jar/a.b/Handler.class?=demo";
        let dir = std::env::temp_dir().join(format!("ferrite-decompiled-{}", std::process::id()));
        let mut debugger = Debugger {
            sources: Some(dir.clone()),
            ..Debugger::default()
        };
        let stack = json!({ "stackFrames": [
            { "id": 1, "name": "Handler.doInvoke(Object[])", "line": 205, "source": { "name": "Handler.java", "path": URI } },
        ] });
        debugger.on_response(Request::StackTrace, Ok(stack.clone()));
        assert_eq!(debugger.decompiled(), None);
        let text = "// Source code is decompiled from a .class file using FernFlower decompiler\nclass Handler {\n   protected Object doInvoke(Object... args) {\n   }\n}\n";
        let notices = debugger.class_source(URI, text);
        assert!(matches!(&notices[..], [DebugNotice::Reveal(_, 2)]));
        assert_eq!(debugger.decompiled(), Some(URI));
        // 다시 멈춰도 같은 자리다. 다시 물은 답이 그대로면 보던 자리를 옮기지 않는다.
        let notice = debugger.on_response(Request::StackTrace, Ok(stack));
        assert!(matches!(notice, Some(DebugNotice::Reveal(_, 2))));
        assert!(debugger.class_source(URI, text).is_empty());
        // jdt.ls가 소스를 받아 왔으면 멈춘 줄을 보인다.
        let notices = debugger.class_source(URI, "package a.b;\n");
        let [DebugNotice::Reveal(local, 204)] = &notices[..] else {
            panic!("{:?}", debugger.location());
        };
        assert_eq!(std::fs::read_to_string(local).unwrap(), "package a.b;\n");
        assert_eq!(debugger.decompiled(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn 디컴파일한_글에서_멈춘_메서드를_선언한_줄을_찾는다() {
        let text = [
            "public class Outer {",
            "   static {",
            "   Outer(int size) {",
            "   public Outer(String name, Map<String, Integer> sizes) {",
            "      this.list(new Runnable() {",
            "      return list(() -> {",
            "      if (list(1)) {",
            "   public List<String> list(int page) {",
            "   public List<String> list(String name) throws IOException {",
            "   public static <T> T list(@Nullable String name, Map<String, T> all) {",
            "   abstract void run(int x);",
            "   void myList(int page) {",
        ]
        .join("\n");
        for (frame, line) in [
            ("Outer.<clinit>()", 1),
            ("Outer.<init>(int)", 2),
            ("Outer.<init>(String,Map)", 3),
            ("a.b.Outer.list(int)", 7),
            ("Outer.list(String)", 8),
            ("Outer.list(String,Map)", 9),
            ("Outer.lambda$list$0(String)", 8),
            ("Outer.myList(int)", 11),
            ("Outer.run(int)", 0),
            ("이름만", 0),
        ] {
            assert_eq!(declaration_line(&text, frame), line, "{frame}");
        }
    }

    #[test]
    fn 시작에_답이_없으면_한_번_알리고_멈출_수_있다() {
        // 붙기는 받지만 아무 요청에도 답하지 않는 어댑터.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let adapter = Adapter::Tcp(listener.local_addr().unwrap());
        let mut debugger = Debugger {
            adapter: "java-debug".into(),
            ..Debugger::default()
        };
        let launch = Launch {
            adapter_id: "java".into(),
            attach: false,
            arguments: json!({}),
        };
        debugger.launch(&adapter, launch, BTreeMap::new()).unwrap();
        let _held = listener.accept().unwrap();
        assert!(debugger.poll().is_empty(), "아직 늦지 않았다");

        debugger.launched = Instant::now().checked_sub(SLOW_START);
        let notices = debugger.poll();
        assert!(
            matches!(&notices[..], [DebugNotice::Status(s)] if s.contains("20초째") && s.contains("Shift+F5")),
            "{}",
            debugger.console()
        );
        assert!(debugger.console().contains("java-debug가 멈췄을 수"));
        assert!(debugger.poll().is_empty(), "한 번만 알린다");
        assert!(debugger.is_active(), "기다리는 것은 그대로다");

        debugger.stop();
        debugger.stopping = Instant::now().checked_sub(STOP_GRACE);
        debugger.poll();
        assert!(!debugger.is_active(), "답이 없어도 멈춘다");
    }

    /// 기다리는 동안 다른 까닭으로 화면을 그려도 기다림이 끝날 때 다시 그린다.
    #[test]
    fn 시작과_멈춤을_기다리는_동안_그릴_때마다_다시_그리기를_예약한다() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let adapter = Adapter::Tcp(listener.local_addr().unwrap());
        let ctx = egui::Context::default();
        let mut debugger = Debugger {
            ctx: Some(ctx.clone()),
            ..Debugger::default()
        };
        let launch = Launch {
            adapter_id: "java".into(),
            attach: false,
            arguments: json!({}),
        };
        debugger.launch(&adapter, launch, BTreeMap::new()).unwrap();
        let _held = listener.accept().unwrap();
        // 한 번 그리고, 다음에 언제 그릴지.
        let next = |debugger: &mut Debugger| {
            let mut output = ctx.run_ui(egui::RawInput::default(), |_| {
                debugger.poll();
            });
            output.textures_delta.clear();
            output.viewport_output[&egui::ViewportId::ROOT].repaint_delay
        };
        // 처음 몇 화면은 egui가 저 때문에 곧바로 다시 그린다.
        for _ in 0..5 {
            next(&mut debugger);
        }
        for _ in 0..2 {
            let delay = next(&mut debugger);
            assert!(delay <= SLOW_START && delay > SLOW_START / 2, "{delay:?}");
        }
        debugger.stop();
        for _ in 0..2 {
            let delay = next(&mut debugger);
            assert!(delay <= STOP_GRACE && delay > STOP_GRACE / 2, "{delay:?}");
        }
    }

    #[test]
    fn 돌려준_값의_이름을_os와_상관없이_같게_보인다() {
        for name in ["⎯►valueOf()", "->valueOf()"] {
            assert_eq!(variable_name(name), "→ valueOf()");
        }
        assert_eq!(variable_name("total"), "total");
    }

    #[test]
    fn 스택이_깊어도_변수가_보인다() {
        use egui_kittest::kittest::Queryable;
        let debugger = || Debugger {
            frames: (0..25)
                .map(|i| {
                    serde_json::from_value(json!({
                        "id": i, "line": i, "name": format!("frame{i}::{}", "long".repeat(60)),
                    }))
                    .unwrap()
                })
                .collect(),
            scopes: types::scopes(&json!({
                "scopes": [{ "name": "Local", "variablesReference": 7, "expensive": false }],
            })),
            children: HashMap::from([(
                7,
                types::variables(&json!({
                    "variables": [{ "name": "sum", "value": "42", "variablesReference": 0 }],
                })),
            )]),
            ..Debugger::default()
        };
        // 에디터 아래의 넓고 낮은 창과, 옆에 붙인 좁은 창.
        for size in [egui::vec2(1100.0, 220.0), egui::vec2(320.0, 400.0)] {
            // 한글 글꼴은 다음 화면부터 쓰이므로 첫 화면은 글꼴만 둔다(앱은 시작할 때 둔다).
            let mut harness = egui_kittest::Harness::builder()
                .with_size(size)
                .build_ui_state(
                    |ui, (fonts, debugger): &mut (bool, Debugger)| {
                        if !std::mem::replace(fonts, true) {
                            crate::fonts::install_korean_font(ui.ctx());
                            return;
                        }
                        debugger.panel_ui(ui);
                    },
                    (false, debugger()),
                );
            harness.run();
            let window = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
            for label in ["호출 스택", "변수", "sum = 42"] {
                let rect = harness.get_by_label(label).rect();
                assert!(window.contains_rect(rect), "{size}: {label} {rect}");
            }
        }
    }

    #[test]
    fn 화면_스크립트를_담을_이름과_로컬_파일이_없는_소스를_가린다() {
        let page = source("127.0.0.1\u{a789}8080/app/list.do\u{a789}5:9", 7);
        assert!(is_remote(&page));
        assert_eq!(
            shown(page.name.as_deref().unwrap()),
            "127.0.0.1:8080/app/list.do:5:9"
        );
        assert_eq!(stored_name(&page, "<!doctype html>"), "list.do_5_9.html");
        assert_eq!(stored_name(&page, "\n\nvar x;"), "list.do_5_9.js");
        assert_eq!(stored_name(&source("eval-1", 3), "x()"), "eval-1.js");
        assert_eq!(stored_name(&source("a/b.mjs", 3), "x()"), "b.mjs");
        assert_eq!(stored_name(&source("/", 3), ""), "script.js");
        // 로컬 파일이 있거나 번호가 없으면 어댑터에 묻지 않는다.
        let here = std::env::current_dir().unwrap().join("Cargo.toml");
        assert!(!is_remote(&source(&here.to_string_lossy(), 3)));
        assert!(!is_remote(&source("x.js", 0)));
        // codelldb가 소스 없는 함수에 주는 꼴.
        let disassembly: Source = serde_json::from_value(json!({
            "name": "@invoke_main", "origin": "disassembly", "sourceReference": 1002,
        }))
        .unwrap();
        assert!(!is_remote(&disassembly));
        // 인라인 스크립트는 블록 자리(`꞉5:9`)를 뗀 화면 주소로 묶고, 다른 소스는 경로 그대로다.
        assert_eq!(source_key(&page), "127.0.0.1\u{a789}8080/app/list.do");
        assert_eq!(
            source_key(&source("127.0.0.1\u{a789}8080/app/js/app.js", 3)),
            "127.0.0.1\u{a789}8080/app/js/app.js"
        );
    }

    /// 가짜 CDP 프록시(웹소켓): 손짓에 101로 답하고, 프레임 트리(맨 위 화면 list.do)와 화면의 원래
    /// HTML(`html`), 다 읽은 화면, 탐색 기록(지금 화면을 연 방식 `transition`)을 준다. 받은 명령 이름을
    /// 돌려준다.
    fn fake_cdp(
        html: &'static str,
        transition: &'static str,
    ) -> (u16, std::sync::mpsc::Receiver<String>) {
        fake_cdp_frame(html, transition, &[], true)
    }

    /// `fake_cdp`에 자식 프레임(detail.do)과 그 안의 프레임(inner.do)을 더한 것. 실제 브라우저처럼 자식 프레임의 원래 HTML은 주지 않고,
    /// 블록 글은 디버거로(시작 줄 → 글, `frame_blocks`) 준다. 자식 프레임이 처음 주소(src)를 보이는지는
    /// `from_src`다.
    fn fake_cdp_frame(
        html: &'static str,
        transition: &'static str,
        frame_blocks: &'static [(u64, &'static str)],
        from_src: bool,
    ) -> (u16, std::sync::mpsc::Receiver<String>) {
        fake_cdp_with(move |method, params| match method {
            "Page.getFrameTree" => json!({ "frameTree": {
                                "frame": { "id": "top", "url": "http://127.0.0.1:8080/app/list.do" },
                                "childFrames": [{
                                    "frame": { "id": "child", "url": "http://127.0.0.1:8080/app/detail.do" },
                                    "childFrames": [{ "frame": {
                                        "id": "grand", "url": "http://127.0.0.1:8080/app/inner.do" } }] }] } }),
            "Runtime.evaluate"
                if params["expression"] == format!("document.readyState{}", cdp::HIDDEN) =>
            {
                json!({ "result": { "type": "string", "value": "complete" } })
            }
            "Runtime.evaluate" => {
                json!({ "result": { "type": "boolean", "value": from_src } })
            }
            "Page.createIsolatedWorld" => json!({ "executionContextId": 7 }),
            "Page.getNavigationHistory" => json!({ "currentIndex": 0, "entries": [
                                { "id": 1, "url": "http://127.0.0.1:8080/app/list.do",
                                  "transitionType": transition }] }),
            "Page.reload" => json!({}),
            "Page.navigate" => json!({ "frameId": params["frameId"] }),
            "Debugger.setBreakpointByUrl" => {
                let line = params["lineNumber"].as_u64().unwrap_or_default() + 1;
                json!({ "breakpointId": format!("bp{line}"), "locations": [
                                    { "scriptId": format!("{line}"), "lineNumber": line, "columnNumber": 0 }] })
            }
            "Debugger.getScriptSource" => {
                let line: u64 = params["scriptId"].as_str().unwrap().parse().unwrap();
                let text = frame_blocks
                    .iter()
                    .find(|(l, _)| *l == line)
                    .map(|(_, t)| *t);
                json!({ "scriptSource": text })
            }
            "Debugger.removeBreakpoint" => json!({}),
            _ if params["frameId"] == "child" || params["frameId"] == "grand" => {
                json!(null)
            }
            _ => json!({ "content": html, "base64Encoded": false }),
        })
    }

    /// 가짜 CDP 프록시(웹소켓)의 틀: 손짓에 101로 답하고, 명령마다 `answer`(이름, 인자)의 결과로 답한다. 결과가
    /// null이면 실제 브라우저처럼 원래 HTML이 없다는 오류로 답한다. 받은 명령 이름을 돌려준다(프레임을 다시 열면
    /// 그 프레임도).
    fn fake_cdp_with(
        answer: impl Fn(&str, &Value) -> Value + Send + Sync + 'static,
    ) -> (u16, std::sync::mpsc::Receiver<String>) {
        use std::io::{BufRead, Read, Write};

        let answer = std::sync::Arc::new(answer);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen, methods) = channel();
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let (seen, answer) = (seen.clone(), answer.clone());
                thread::spawn(move || {
                    let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                        line.clear();
                    }
                    stream
                        .write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
                        .unwrap();
                    loop {
                        let mut head = [0u8; 2];
                        if reader.read_exact(&mut head).is_err() {
                            return;
                        }
                        let mut len = usize::from(head[1] & 0x7f);
                        if len == 126 {
                            let mut short = [0u8; 2];
                            reader.read_exact(&mut short).unwrap();
                            len = usize::from(u16::from_be_bytes(short));
                        }
                        let mut mask = [0u8; 4];
                        reader.read_exact(&mut mask).unwrap();
                        let mut payload = vec![0u8; len];
                        reader.read_exact(&mut payload).unwrap();
                        payload
                            .iter_mut()
                            .enumerate()
                            .for_each(|(i, b)| *b ^= mask[i % 4]);
                        let request: Value = serde_json::from_slice(&payload).unwrap();
                        let method = request["method"].as_str().unwrap_or_default().to_owned();
                        let params = &request["params"];
                        let result = answer(&method, params);
                        // 프레임을 다시 열면 어느 프레임인지도 남긴다.
                        let _ = seen.send(match params["frameId"].as_str() {
                            Some(frame) if method == "Page.navigate" => format!("{method} {frame}"),
                            _ => method,
                        });
                        // 자식 프레임의 원래 HTML은 실제 브라우저처럼 주지 않는다.
                        let body = if result.is_null() {
                            json!({ "id": request["id"], "error": { "code": -32000,
                                "message": "Content unavailable. Resource was not cached" } })
                        } else {
                            json!({ "id": request["id"], "result": result })
                        }
                        .to_string();
                        let mut frame = vec![0x81u8];
                        if body.len() < 126 {
                            frame.push(body.len() as u8);
                        } else {
                            frame.push(126);
                            frame.extend((body.len() as u16).to_be_bytes());
                        }
                        frame.extend(body.as_bytes());
                        stream.write_all(&frame).unwrap();
                    }
                });
            }
        });
        (port, methods)
    }

    /// 각본대로 답하는 가짜 js-debug: 시작한 뒤 화면의 인라인 스크립트 블록들(소스, 화면에서의 글)을
    /// 불러왔다고 알린다. 실제 js-debug처럼 내용은 마지막 블록만 주고, 화면에서 읽히는 글(`dom`, 없으면
    /// 블록의 글)은 `evaluate`로 준다. `cdp`(가짜 CDP 프록시의 포트)가 있으면 CDP 프록시를 알려 준다. 마지막
    /// 블록으로 건 중단점에 `stop`(블록 번호, 화면 줄)이 들면 그 블록의 그 줄에서 멈춘다. 받은 중단점은 (소스
    /// 번호 또는 경로, 줄들)로 돌려준다.
    fn fake_js_debug(
        blocks: Vec<(Source, &'static str)>,
        dom: Option<Vec<&'static str>>,
        cdp_port: Option<u16>,
        stop: (usize, i64),
    ) -> (
        std::net::SocketAddr,
        std::sync::mpsc::Receiver<(String, Vec<i64>)>,
    ) {
        use ferrite_lsp::transport::{read_message, write_message};
        use serde_json::json;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (sent, received) = channel();
        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(&stream);
            let mut writer = &stream;
            let mut seq = 0;
            let mut send = |message: Value| {
                seq += 1;
                let mut message = message;
                message["seq"] = json!(seq);
                write_message(&mut writer, &serde_json::to_vec(&message).unwrap()).unwrap();
            };
            let live = blocks.last().unwrap().0.clone();
            let (_, line, column) =
                page_lines::inline_script(live.name.as_deref().unwrap()).unwrap();
            let live_content = page_lines::assemble(&[(line, column, blocks.last().unwrap().1)]);
            let texts: Vec<&str> =
                dom.unwrap_or_else(|| blocks.iter().map(|(_, text)| *text).collect());
            let scripts = serde_json::to_string(&serde_json::to_string(&texts).unwrap()).unwrap();
            while let Ok(Some(body)) = read_message(&mut reader) {
                let request: Value = serde_json::from_slice(&body).unwrap();
                let command = request["command"].as_str().unwrap_or_default().to_owned();
                let mut body = json!({});
                let mut after = Vec::new();
                match command.as_str() {
                    "initialize" => {
                        body = json!({ "supportsConfigurationDoneRequest": true, "supportsLoadedSourcesRequest": true });
                        after.push(json!({ "type": "event", "event": "initialized", "body": {} }));
                    }
                    "setBreakpoints" => {
                        let source = &request["arguments"]["source"];
                        let lines: Vec<i64> = request["arguments"]["breakpoints"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|b| b["line"].as_i64().unwrap())
                            .collect();
                        let name = match source["sourceReference"].as_i64() {
                            Some(reference) => format!("#{reference}"),
                            None => source["path"].as_str().unwrap_or_default().to_owned(),
                        };
                        body = json!({ "breakpoints": lines.iter().enumerate()
                            .map(|(i, l)| json!({ "id": i + 1, "verified": true, "line": l }))
                            .collect::<Vec<_>>() });
                        if name == format!("#{}", live.source_reference) && lines.contains(&stop.1)
                        {
                            after.push(json!({ "type": "event", "event": "stopped",
                                "body": { "reason": "breakpoint", "threadId": 1 } }));
                        }
                        let _ = sent.send((name, lines));
                    }
                    "configurationDone" => {
                        for (source, _) in &blocks {
                            after.push(json!({ "type": "event", "event": "loadedSource",
                                "body": { "reason": "new", "source": source.to_json() } }));
                        }
                    }
                    "source" => body = json!({ "content": live_content }),
                    "requestCDPProxy" if cdp_port.is_some() => {
                        body = json!({ "host": "127.0.0.1", "port": cdp_port, "path": "/cdp" });
                    }
                    // 디버그 출력의 식: 식을 그대로 돌려주고, (식, 받은 프레임 번호)를 알린다.
                    "evaluate" if request["arguments"]["context"] == "repl" => {
                        let expression = request["arguments"]["expression"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned();
                        body =
                            json!({ "result": format!("= {expression}"), "variablesReference": 0 });
                        let frame = request["arguments"]["frameId"].as_i64();
                        let _ = sent.send((
                            format!("evaluate {expression}"),
                            frame.into_iter().collect(),
                        ));
                    }
                    "evaluate" if request["arguments"]["context"] == "clipboard" => {
                        body =
                            json!({ "result": scripts, "type": "string", "variablesReference": 0 });
                    }
                    "stackTrace" => {
                        body = json!({ "stackFrames": [{ "id": 1, "name": "fn_egov_link_page",
                            "source": blocks[stop.0].0.to_json(), "line": stop.1, "column": 5 }] });
                    }
                    "scopes" => body = json!({ "scopes": [] }),
                    "threads" => body = json!({ "threads": [{ "id": 1, "name": "main" }] }),
                    "continue" => after.push(
                        json!({ "type": "event", "event": "continued", "body": { "threadId": 1 } }),
                    ),
                    _ => {}
                }
                send(
                    json!({ "type": "response", "request_seq": request["seq"], "success": true,
                    "command": command, "body": body }),
                );
                for event in after {
                    send(event);
                }
                if command == "disconnect" {
                    break;
                }
            }
        });
        (address, received)
    }

    #[test]
    fn js_debug에서_jsp_중단점을_화면_스크립트_줄로_걸고_멈춘_자리를_jsp로_보인다() {
        let root = std::env::temp_dir().join(format!("ferrite-jsp-debug-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let jsp = root.join("src/main/webapp/WEB-INF/jsp/board/BoardList.jsp");
        std::fs::create_dir_all(jsp.parent().unwrap()).unwrap();
        // CP949로 저장한 JSP(지시자 둘, `<c:url>`, 한글 문자열).
        let text = "<%@ page contentType=\"text/html; charset=euc-kr\" %>\r\n<%@ taglib prefix=\"c\" uri=\"http://java.sun.com/jsp/jstl/core\" %>\r\n<script>\r\nfunction fn_egov_link_page(pageNo) {\r\n    alert(\"쪽 \" + pageNo);\r\n    location.href = \"<c:url value='/board/list.do'/>?pageIndex=\" + pageNo;\r\n}\r\n</script>\r\n";
        let (bytes, _, _) = encoding_rs::EUC_KR.encode(text);
        std::fs::write(&jsp, &bytes).unwrap();
        // 그 JSP가 만든 화면의 인라인 스크립트(화면 13줄의 `<script>` 뒤에서 시작해 열 줄 아래). JSP 5줄은
        // 화면 15줄이다.
        static SCRIPT: &str = "\nfunction fn_egov_link_page(pageNo) {\n    alert(\"쪽 \" + pageNo);\n    location.href = \"/app/board/list.do?pageIndex=\" + pageNo;\n}\n";
        let page = source("127.0.0.1\u{a789}8080/app/board/list.do\u{a789}13:9", 7);
        let (address, received) = fake_js_debug(vec![(page, SCRIPT)], None, None, (0, 15));

        let config = DebugConfig {
            name: "화면".into(),
            adapter: "js-debug".into(),
            request: "launch".into(),
            arguments: serde_json::json!({}),
            build: None,
        };
        // 실제 경로가 아닌 꼴로 준다(macOS 임시 폴더의 `/var` 링크, Windows CI의 짧은 이름 `RUNNER~1`처럼).
        let breakpoints = BTreeMap::from([(
            root.join("src/main/webapp/WEB-INF/../WEB-INF/jsp/board/BoardList.jsp"),
            vec![Breakpoint {
                line: 5,
                condition: None,
            }],
        )]);
        let mut debugger = Debugger::default();
        debugger
            .start(
                &config,
                &root,
                None,
                breakpoints,
                Adapter::Tcp(address),
                &egui::Context::default(),
            )
            .unwrap();
        // 담아 둔 화면 스크립트는 앱이 닫힐 때 지운다. 시험은 프로젝트 폴더에 두어 함께 지운다.
        debugger.sources = Some(root.join("sources"));
        let deadline = Instant::now() + Duration::from_secs(10);
        while debugger
            .location()
            .is_none_or(|(path, _)| path.extension().is_none_or(|e| e != "jsp"))
        {
            assert!(
                Instant::now() < deadline,
                "JSP에서 멈추지 않음: {:?}",
                debugger.location()
            );
            debugger.poll();
            thread::sleep(Duration::from_millis(10));
        }
        let (path, line) = debugger.location().unwrap();
        assert_eq!(path, crate::app::real_path(&jsp));
        assert_eq!(line, 4, "JSP 5줄(0부터 4)");
        // JSP는 어댑터에 보내지 않고 화면 스크립트 15줄로 걸었다. 어댑터가 확인한 것을 JSP의 점으로 보인다.
        let sent: Vec<(String, Vec<i64>)> = received.try_iter().collect();
        assert!(
            sent.iter().all(|(name, _)| !name.ends_with(".jsp")),
            "{sent:?}"
        );
        assert!(sent.contains(&("#7".to_owned(), vec![15])), "{sent:?}");
        assert!(
            debugger
                .breakpoint_state(&crate::app::real_path(&jsp), 0)
                .unwrap()
                .verified
        );
        // 호출 스택에는 JSP 이름으로 보인다.
        assert_eq!(
            debugger.frames[0].source.as_ref().unwrap().name.as_deref(),
            Some("BoardList.jsp")
        );

        // JSP의 중단점을 옮기면 화면 스크립트 줄로 다시 건다. 화면에 나오지 않는 줄(지시자)은 걸 곳이 없다.
        let jsp_path = crate::app::real_path(&jsp);
        debugger.set_breakpoints(
            &jsp_path,
            vec![
                Breakpoint {
                    line: 1,
                    condition: None,
                },
                Breakpoint {
                    line: 6,
                    condition: None,
                },
            ],
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        let moved = loop {
            debugger.poll();
            if let Some(found) = received.try_iter().find(|(name, _)| name == "#7") {
                break found;
            }
            assert!(Instant::now() < deadline, "다시 걸지 않음");
            thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(moved.1, [16]);
        while !debugger
            .states
            .contains_key(debugger.stored.values().next().unwrap())
        {
            debugger.poll();
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!debugger.breakpoint_state(&jsp_path, 0).unwrap().verified);
        assert!(debugger.breakpoint_state(&jsp_path, 1).unwrap().verified);
        debugger.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn 디버그_출력의_식은_실행_중에는_대상에서_멈췄으면_그_자리에서_계산한다() {
        let root = std::env::temp_dir().join(format!("ferrite-repl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let jsp = root.join("src/main/webapp/WEB-INF/jsp/board/list.jsp");
        std::fs::create_dir_all(jsp.parent().unwrap()).unwrap();
        std::fs::write(
            &jsp,
            "<script>\nfunction fn_egov_link_page(pageNo) {\n    alert(\"쪽 \" + pageNo);\n}\n</script>\n",
        )
        .unwrap();
        // 화면 13줄의 `<script>` 뒤에서 시작하는 블록. JSP 3줄(`alert`)은 화면 15줄이다.
        static SCRIPT: &str =
            "\nfunction fn_egov_link_page(pageNo) {\n    alert(\"쪽 \" + pageNo);\n}\n";
        let page = source("127.0.0.1\u{a789}8080/app/board/list.do\u{a789}13:9", 7);
        let (address, received) = fake_js_debug(vec![(page, SCRIPT)], None, None, (0, 15));
        let config = DebugConfig {
            name: "식".into(),
            adapter: "js-debug".into(),
            request: "launch".into(),
            arguments: serde_json::json!({}),
            build: None,
        };
        let mut debugger = Debugger::default();
        debugger
            .start(
                &config,
                &root,
                None,
                BTreeMap::new(),
                Adapter::Tcp(address),
                &egui::Context::default(),
            )
            .unwrap();
        debugger.sources = Some(root.join("sources"));
        // 실행 중: 멈춘 자리가 없어도 계산한다(프레임 없이, 대상에서).
        pump(&mut debugger, "대상을 띄우지 않음", Debugger::can_evaluate);
        assert!(!debugger.is_stopped());
        debugger.expression = "ask(21)".into();
        debugger.evaluate_console();
        pump(&mut debugger, "실행 중에 계산하지 않음", |d| {
            d.console.contains("> ask(21)\n= ask(21)")
        });
        let sent: Vec<(String, Vec<i64>)> = received.try_iter().collect();
        assert!(
            sent.contains(&("evaluate ask(21)".to_owned(), Vec::new())),
            "{sent:?}"
        );
        // 멈추면 고른 프레임에서 계산한다.
        let jsp_path = crate::app::real_path(&jsp);
        debugger.set_breakpoints(
            &jsp_path,
            vec![Breakpoint {
                line: 3,
                condition: None,
            }],
        );
        pump(&mut debugger, "멈추지 않음", |d| {
            d.is_stopped() && !d.frames.is_empty()
        });
        debugger.expression = "pageNo".into();
        debugger.evaluate_console();
        pump(
            &mut debugger,
            "멈춘 자리에서 계산하지 않음",
            |d| d.console.contains("> pageNo\n= pageNo"),
        );
        let sent: Vec<(String, Vec<i64>)> = received.try_iter().collect();
        assert!(
            sent.contains(&("evaluate pageNo".to_owned(), vec![1])),
            "{sent:?}"
        );
        // 빈 식은 보내지 않는다.
        debugger.expression = "  ".into();
        debugger.evaluate_console();
        assert_eq!(debugger.expression, "  ");
        debugger.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn 실행_중_식을_계산하지_못하는_어댑터는_멈췄을_때만_식을_보낸다() {
        // delve·java-debug·codelldb·php-debug는 실행 중에 식을 보내면 멈춰 있어야 한다는 오류로 답한다.
        let root = std::env::temp_dir().join(format!("ferrite-repl-delve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let page = source("127.0.0.1\u{a789}8080/app/x.do\u{a789}1:9", 3);
        let (address, received) =
            fake_js_debug(vec![(page, "\nvar x = 1;\n")], None, None, (0, 999));
        let config = DebugConfig {
            name: "Go".into(),
            adapter: "delve".into(),
            request: "launch".into(),
            arguments: serde_json::json!({}),
            build: None,
        };
        let mut debugger = Debugger::default();
        debugger
            .start(
                &config,
                &root,
                None,
                BTreeMap::new(),
                Adapter::Tcp(address),
                &egui::Context::default(),
            )
            .unwrap();
        pump(&mut debugger, "대상을 띄우지 않음", |d| d.started);
        assert!(!debugger.is_stopped());
        assert!(!debugger.can_evaluate());
        debugger.expression = "1 + 2".into();
        debugger.evaluate_console();
        let until = Instant::now() + Duration::from_millis(200);
        while Instant::now() < until {
            debugger.poll();
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(debugger.expression, "1 + 2", "보내지 않고 남겨 둔다");
        assert!(
            !received
                .try_iter()
                .any(|(name, _)| name.starts_with("evaluate")),
            "실행 중에 식을 보냈다"
        );
        debugger.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn js_debug에서_여러_jsp로_합친_화면의_블록마다_jsp_중단점을_건다() {
        let root =
            std::env::temp_dir().join(format!("ferrite-jsp-tiles-debug-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let jsp = root.join("src/main/webapp/WEB-INF/jsp");
        let header = jsp.join("layout/header.jsp");
        let body = jsp.join("board/BoardList.jsp");
        for (path, text) in [
            (
                &header,
                "<%@ page contentType=\"text/html; charset=UTF-8\" %>\n<div id=\"header\">머리글</div>\n<script>\nfunction headerClock() {\n  var now = new Date();\n  return now.getTime();\n}\n</script>\n",
            ),
            (
                &body,
                "<%@ page contentType=\"text/html; charset=UTF-8\" %>\n<h1>${title}</h1>\n<script>\nvar ticks = 0;\nfunction tick() {\n  ticks = ticks + 1;\n  headerClock();\n}\nsetInterval(tick, 200);\n</script>\n",
            ),
        ] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        // Tiles로 합친 화면: 머리글 블록(화면 11줄)과 본문 블록(화면 18줄). 실제 js-debug처럼 뒤의 블록이
        // 앞의 것을 지우고 그 번호를 다시 쓴다(머리글 8은 지워진 번호).
        let blocks = vec![
            (
                source("127.0.0.1\u{a789}8080/app/tiles.do\u{a789}11:9", 8),
                "\nfunction headerClock() {\n  var now = new Date();\n  return now.getTime();\n}\n",
            ),
            (
                source("127.0.0.1\u{a789}8080/app/tiles.do\u{a789}18:9", 7),
                "\nvar ticks = 0;\nfunction tick() {\n  ticks = ticks + 1;\n  headerClock();\n}\nsetInterval(tick, 200);\n",
            ),
        ];
        let (address, received) = fake_js_debug(blocks, None, None, (0, 13));
        let config = DebugConfig {
            name: "화면".into(),
            adapter: "js-debug".into(),
            request: "launch".into(),
            arguments: serde_json::json!({}),
            build: None,
        };
        // 머리글 JSP 5줄(`var now`)은 화면 13줄, 본문 JSP 6줄(`ticks = ticks + 1`)은 화면 21줄이다.
        let breakpoints = BTreeMap::from([
            (
                header.clone(),
                vec![Breakpoint {
                    line: 5,
                    condition: None,
                }],
            ),
            (
                body.clone(),
                vec![Breakpoint {
                    line: 6,
                    condition: None,
                }],
            ),
        ]);
        let mut debugger = Debugger::default();
        debugger
            .start(
                &config,
                &root,
                None,
                breakpoints,
                Adapter::Tcp(address),
                &egui::Context::default(),
            )
            .unwrap();
        // 담아 둔 화면 스크립트는 앱이 닫힐 때 지운다. 시험은 프로젝트 폴더에 두어 함께 지운다.
        debugger.sources = Some(root.join("sources"));
        let header = crate::app::real_path(&header);
        let body = crate::app::real_path(&body);
        let deadline = Instant::now() + Duration::from_secs(10);
        while debugger.location().is_none_or(|(path, _)| path != header) {
            assert!(
                Instant::now() < deadline,
                "머리글 JSP에서 멈추지 않음: {:?}",
                debugger.location()
            );
            debugger.poll();
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(debugger.location().unwrap().1, 4, "머리글 JSP 5줄");
        assert_eq!(
            debugger.frames[0].source.as_ref().unwrap().name.as_deref(),
            Some("header.jsp")
        );
        // 두 JSP의 중단점을 살아 있는 블록(7)으로 화면 줄에 건다.
        let sent: Vec<(String, Vec<i64>)> = received.try_iter().collect();
        assert!(sent.contains(&("#7".to_owned(), vec![13, 21])), "{sent:?}");
        while debugger.states.is_empty() {
            debugger.poll();
            thread::sleep(Duration::from_millis(10));
        }
        assert!(debugger.breakpoint_state(&header, 0).unwrap().verified);
        assert!(debugger.breakpoint_state(&body, 0).unwrap().verified);
        debugger.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn js_debug에서_반복된_블록마다_jsp_중단점을_걸고_덧붙인_스크립트는_건너뛴다() {
        let root =
            std::env::temp_dir().join(format!("ferrite-jsp-foreach-debug-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let jsp = root.join("src/main/webapp/WEB-INF/jsp/board/list.jsp");
        std::fs::create_dir_all(jsp.parent().unwrap()).unwrap();
        // `<c:forEach>` 안의 스크립트: 항목마다 화면에 나온다.
        std::fs::write(
            &jsp,
            "<c:forEach var=\"item\" items=\"${items}\">\n<script>\nregister(\"${item.id}\");\nlistReady = true;\n</script>\n</c:forEach>\n",
        )
        .unwrap();
        // 항목 둘의 블록(화면 2줄·6줄). 화면에는 스크립트가 끝에 덧붙인 인라인 스크립트도 있다(알리지 않는다).
        let blocks = vec![
            (
                source("127.0.0.1\u{a789}8080/app/list.do\u{a789}2:9", 8),
                "\nregister(\"a\");\nlistReady = true;\n",
            ),
            (
                source("127.0.0.1\u{a789}8080/app/list.do\u{a789}6:9", 7),
                "\nregister(\"b\");\nlistReady = true;\n",
            ),
        ];
        let dom = vec![
            "\nregister(\"a\");\nlistReady = true;\n",
            "\nregister(\"b\");\nlistReady = true;\n",
            "\nadded();\n",
        ];
        // 화면의 원래 HTML(CDP 프록시로 받는다). 화면의 글만으로는 덧붙인 스크립트 때문에 수가 달라 짝짓지
        // 못한다.
        static HTML: &str = "<ul>\n<script>\nregister(\"a\");\nlistReady = true;\n</script>\n<script>\nregister(\"b\");\nlistReady = true;\n</script>\n</ul>\n";
        let (cdp_port, _) = fake_cdp(HTML, "link");
        let (address, received) = fake_js_debug(blocks, Some(dom), Some(cdp_port), (1, 7));
        let config = DebugConfig {
            name: "화면".into(),
            adapter: "js-debug".into(),
            request: "launch".into(),
            arguments: serde_json::json!({}),
            build: None,
        };
        // JSP 3줄(`register`)은 화면 3줄과 7줄이다.
        let breakpoints = BTreeMap::from([(
            jsp.clone(),
            vec![Breakpoint {
                line: 3,
                condition: None,
            }],
        )]);
        let mut debugger = Debugger::default();
        debugger
            .start(
                &config,
                &root,
                None,
                breakpoints,
                Adapter::Tcp(address),
                &egui::Context::default(),
            )
            .unwrap();
        // 담아 둔 화면 스크립트는 앱이 닫힐 때 지운다. 시험은 프로젝트 폴더에 두어 함께 지운다.
        debugger.sources = Some(root.join("sources"));
        let jsp = crate::app::real_path(&jsp);
        let deadline = Instant::now() + Duration::from_secs(10);
        while debugger.location().is_none_or(|(path, _)| path != jsp) {
            assert!(
                Instant::now() < deadline,
                "JSP에서 멈추지 않음: {:?}",
                debugger.location()
            );
            debugger.poll();
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            debugger.location().unwrap().1,
            2,
            "두 번째 항목의 블록도 JSP 3줄"
        );
        let sent: Vec<(String, Vec<i64>)> = received.try_iter().collect();
        assert!(sent.contains(&("#7".to_owned(), vec![3, 7])), "{sent:?}");
        while debugger.states.is_empty() {
            debugger.poll();
            thread::sleep(Duration::from_millis(10));
        }
        assert!(debugger.breakpoint_state(&jsp, 0).unwrap().verified);
        debugger.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 띄운 다시 부르기 시험: 디버거, 프로젝트 폴더, 가짜 js-debug가 받은 중단점, 가짜 CDP가 받은 명령.
    type ReloadPage = (
        Debugger,
        PathBuf,
        std::sync::mpsc::Receiver<(String, Vec<i64>)>,
        std::sync::mpsc::Receiver<String>,
    );

    /// 다시 부르기 시험의 화면: 맨 위 코드(`var count = 0;`, JSP 5줄 → 화면 6줄)와 함수가 든 JSP 하나.
    /// JSP 5줄에 중단점을 걸고 가짜 CDP 프록시(`transition`)와 함께 띄운다. `stop`은 가짜 js-debug가
    /// 멈출 (블록, 화면 줄)이다.
    fn start_reload_page(name: &str, transition: &'static str, stop: (usize, i64)) -> ReloadPage {
        let root = std::env::temp_dir().join(format!("ferrite-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let jsp = root.join("src/main/webapp/WEB-INF/jsp/board/list.jsp");
        std::fs::create_dir_all(jsp.parent().unwrap()).unwrap();
        std::fs::write(
            &jsp,
            "<script>\nfunction tick() {\n  count = count + 1;\n}\nvar count = 0;\n</script>\n",
        )
        .unwrap();
        static HTML: &str = "<html><body>\n<script>\nfunction tick() {\n  count = count + 1;\n}\nvar count = 0;\n</script>\n</body></html>\n";
        let blocks = vec![(
            source("127.0.0.1\u{a789}8080/app/list.do\u{a789}2:9", 7),
            "\nfunction tick() {\n  count = count + 1;\n}\nvar count = 0;\n",
        )];
        let (cdp_port, methods) = fake_cdp(HTML, transition);
        let (address, received) = fake_js_debug(blocks, None, Some(cdp_port), stop);
        let config = DebugConfig {
            name: "화면".into(),
            adapter: "js-debug".into(),
            request: "launch".into(),
            arguments: serde_json::json!({}),
            build: None,
        };
        let breakpoints = BTreeMap::from([(
            jsp,
            vec![Breakpoint {
                line: 5,
                condition: None,
            }],
        )]);
        let mut debugger = Debugger::default();
        debugger
            .start(
                &config,
                &root,
                None,
                breakpoints,
                Adapter::Tcp(address),
                &egui::Context::default(),
            )
            .unwrap();
        // 담아 둔 화면 스크립트는 앱이 닫힐 때 지운다. 시험은 프로젝트 폴더에 두어 함께 지운다.
        debugger.sources = Some(root.join("sources"));
        (debugger, root, received, methods)
    }

    /// `done`이 참이 될 때까지 디버거를 돌린다(10초).
    fn pump(debugger: &mut Debugger, what: &str, mut done: impl FnMut(&Debugger) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done(debugger) {
            assert!(Instant::now() < deadline, "{what}: {}", debugger.console);
            debugger.poll();
            thread::sleep(Duration::from_millis(10));
        }
    }

    const RELOAD_KEY: &str = "127.0.0.1\u{a789}8080/app/list.do";

    #[test]
    fn js_debug에서_처음_맞춘_화면을_한_번_다시_불러_맨_위_코드에도_걸리게_한다() {
        let (mut debugger, root, received, methods) =
            start_reload_page("reload-page", "link", (0, 999));
        let mut seen = Vec::new();
        pump(&mut debugger, "다시 부르지 않음", |_| {
            seen.extend(methods.try_iter());
            seen.iter().any(|m| m == "Page.reload")
        });
        // 화면을 다 읽은 것을 보고, 맞춘 중단점(JSP 5줄 → 화면 6줄)을 다시 보내 답을 받은 뒤에 불렀다.
        let sent: Vec<(String, Vec<i64>)> = received.try_iter().collect();
        assert!(
            sent.iter()
                .filter(|s| *s == &("#7".to_owned(), vec![6]))
                .count()
                >= 2,
            "{sent:?}"
        );
        assert!(
            seen.iter().position(|m| m == "Page.getNavigationHistory")
                < seen.iter().position(|m| m == "Page.reload"),
            "{seen:?}"
        );
        pump(
            &mut debugger,
            "다시 부른 것을 알리지 않음",
            |d| {
                d.console
                    .contains("[화면을 다시 불렀습니다: 127.0.0.1:8080/app/list.do]")
            },
        );
        // 화면마다 한 번만 부른다(다시 부른 화면을 또 맞춰도 부르지 않는다).
        debugger.loaded(
            RELOAD_KEY.to_owned(),
            source("127.0.0.1\u{a789}8080/app/list.do\u{a789}2:9", 9),
        );
        // 명령마다 새로 이어 느린 PC에서는 한참 걸린다. 다시 맞출 때까지 기다린 뒤, 더 부르지 않는지 본다.
        pump(&mut debugger, "다시 맞추지 않음", |_| {
            seen.extend(methods.try_iter());
            seen.iter()
                .filter(|m| *m == "Page.getResourceContent")
                .count()
                >= 2
        });
        let until = Instant::now() + Duration::from_millis(500);
        while Instant::now() < until {
            debugger.poll();
            seen.extend(methods.try_iter());
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            seen.iter().filter(|m| *m == "Page.reload").count(),
            1,
            "{seen:?}"
        );
        debugger.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn js_debug에서_폼을_보내_연_화면은_다시_부르지_않고_알린다() {
        let (mut debugger, root, _received, methods) =
            start_reload_page("reload-form", "form_submit", (0, 999));
        pump(&mut debugger, "알리지 않음", |d| {
            d.console
                .contains("[화면을 다시 부르지 않았습니다: 127.0.0.1:8080/app/list.do]")
        });
        assert!(
            debugger.console.contains("폼을 보내 연 화면"),
            "{}",
            debugger.console
        );
        let seen: Vec<String> = methods.try_iter().collect();
        assert!(!seen.iter().any(|m| m == "Page.reload"), "{seen:?}");
        debugger.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn js_debug에서_멈춰_있으면_계속을_누른_뒤에_다시_부른다() {
        // 건 중단점(화면 6줄)에서 바로 멈춘다.
        let (mut debugger, root, _received, methods) =
            start_reload_page("reload-stopped", "link", (0, 6));
        pump(&mut debugger, "계속을 기다리지 않음", |d| {
            d.pages.as_ref().is_some_and(|p| {
                matches!(p.reloads.get(RELOAD_KEY), Some(Reload::AfterContinue(_)))
            })
        });
        assert!(debugger.is_stopped());
        let mut seen: Vec<String> = methods.try_iter().collect();
        assert!(!seen.iter().any(|m| m == "Page.reload"), "{seen:?}");
        // 한 줄씩 가는 것으로는 부르지 않는다. 계속을 누르면 부른다.
        debugger.resume(Step::Continue);
        // 상태바도 멈춤에서 "디버그 중"으로 돌아온다.
        assert!(
            debugger
                .poll()
                .iter()
                .any(|n| matches!(n, DebugNotice::Status(s) if s.starts_with("디버그 중"))),
            "이어 간 뒤에도 상태바가 멈춤으로 남음"
        );
        pump(
            &mut debugger,
            "계속 뒤에 다시 부르지 않음",
            |_| {
                seen.extend(methods.try_iter());
                seen.iter().any(|m| m == "Page.reload")
            },
        );
        debugger.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 프레임 안 화면(detail.do) 시험: 블록 둘(화면 2·8줄)이 든 JSP의 두 블록에 중단점을 걸고, 자식 프레임이 처음
    /// 주소를 보이는지(`from_src`)를 정해 띄운다.
    fn start_frame_page(name: &str, from_src: bool) -> ReloadPage {
        start_frames(name, from_src, false)
    }

    /// `start_frame_page`에 `nested`면 detail.do 안의 프레임(inner.do, 블록 하나가 화면 20줄)과 그 JSP 2줄(화면
    /// 21줄)의 중단점을 더한다.
    fn start_frames(name: &str, from_src: bool, nested: bool) -> ReloadPage {
        let root = std::env::temp_dir().join(format!("ferrite-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let jsp = root.join("src/main/webapp/WEB-INF/jsp/board/detail.jsp");
        std::fs::create_dir_all(jsp.parent().unwrap()).unwrap();
        std::fs::write(
            &jsp,
            "<script>\nfunction first() {\n  return 1;\n}\n</script>\n<p>상세</p>\n<script>\nvar second = 2;\n</script>\n",
        )
        .unwrap();
        const FIRST: &str = "\nfunction first() {\n  return 1;\n}\n";
        const SECOND: &str = "\nvar second = 2;\n";
        const INNER: &str = "\nvar inner = 3;\n";
        static FRAME_BLOCKS: &[(u64, &str)] = &[(2, FIRST), (8, SECOND), (20, INNER)];
        let inner = root.join("src/main/webapp/WEB-INF/jsp/board/inner.jsp");
        if nested {
            std::fs::write(&inner, "<script>\nvar inner = 3;\n</script>\n").unwrap();
        }
        let mut blocks = vec![
            (
                source("127.0.0.1\u{a789}8080/app/detail.do\u{a789}2:9", 6),
                FIRST,
            ),
            (
                source("127.0.0.1\u{a789}8080/app/detail.do\u{a789}8:9", 7),
                SECOND,
            ),
        ];
        if nested {
            blocks.push((
                source("127.0.0.1\u{a789}8080/app/inner.do\u{a789}20:9", 8),
                INNER,
            ));
        }
        // 화면에서 읽히는 글은 맨 위 화면의 것이라(evaluate는 맨 위 화면에서 돈다) 블록과 맞지 않는다.
        let (cdp_port, methods) = fake_cdp_frame("<html></html>", "link", FRAME_BLOCKS, from_src);
        let (address, received) = fake_js_debug(
            blocks,
            Some(vec!["\nvar top = 1;\n"]),
            Some(cdp_port),
            (0, 999),
        );
        let config = DebugConfig {
            name: "프레임 화면".into(),
            adapter: "js-debug".into(),
            request: "launch".into(),
            arguments: serde_json::json!({}),
            build: None,
        };
        // JSP 3줄(`return 1;`)은 화면 4줄, JSP 8줄(`var second`)은 화면 9줄이다.
        let mut breakpoints = BTreeMap::from([(
            jsp,
            vec![
                Breakpoint {
                    line: 3,
                    condition: None,
                },
                Breakpoint {
                    line: 8,
                    condition: None,
                },
            ],
        )]);
        if nested {
            breakpoints.insert(
                inner,
                vec![Breakpoint {
                    line: 2,
                    condition: None,
                }],
            );
        }
        let mut debugger = Debugger::default();
        debugger
            .start(
                &config,
                &root,
                None,
                breakpoints,
                Adapter::Tcp(address),
                &egui::Context::default(),
            )
            .unwrap();
        // 담아 둔 화면 스크립트는 앱이 닫힐 때 지운다. 시험은 프로젝트 폴더에 두어 함께 지운다.
        debugger.sources = Some(root.join("sources"));
        (debugger, root, received, methods)
    }

    #[test]
    fn js_debug에서_프레임_안_화면도_블록마다_맞추고_그_프레임만_다시_연다() {
        let (mut debugger, root, received, methods) = start_frame_page("frame-page", true);
        let mut seen = Vec::new();
        pump(&mut debugger, "프레임을 다시 열지 않음", |_| {
            seen.extend(methods.try_iter());
            seen.iter().any(|m| m == "Page.navigate child")
        });
        // 원래 HTML을 받지 못해 블록 글을 디버거에서 받아, 두 블록의 JSP 중단점을 화면 4·9줄에 걸었다.
        assert!(
            seen.iter().any(|m| m == "Debugger.getScriptSource"),
            "{seen:?}"
        );
        let sent: Vec<(String, Vec<i64>)> = received.try_iter().collect();
        assert!(sent.contains(&("#7".to_owned(), vec![4, 9])), "{sent:?}");
        // 맨 위 화면은 다시 부르지 않는다.
        assert!(!seen.iter().any(|m| m == "Page.reload"), "{seen:?}");
        pump(&mut debugger, "다시 연 것을 알리지 않음", |d| {
            d.console
                .contains("[화면을 다시 불렀습니다: 127.0.0.1:8080/app/detail.do]")
        });
        debugger.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn js_debug에서_처음_주소에서_다른_화면으로_간_프레임은_다시_열지_않고_알린다() {
        let (mut debugger, root, _received, methods) = start_frame_page("frame-moved", false);
        pump(&mut debugger, "알리지 않음", |d| {
            d.console
                .contains("[화면을 다시 부르지 않았습니다: 127.0.0.1:8080/app/detail.do]")
        });
        assert!(
            debugger.console.contains("처음 주소(src)"),
            "{}",
            debugger.console
        );
        let seen: Vec<String> = methods.try_iter().collect();
        assert!(
            !seen
                .iter()
                .any(|m| m.starts_with("Page.navigate") || m == "Page.reload"),
            "{seen:?}"
        );
        debugger.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn js_debug에서_프레임_안의_프레임은_품은_프레임만_다시_연다() {
        let (mut debugger, root, received, methods) = start_frames("frame-nested", true, true);
        let inner = "127.0.0.1\u{a789}8080/app/inner.do";
        let detail = "127.0.0.1\u{a789}8080/app/detail.do";
        let mut seen = Vec::new();
        // 두 화면 모두 JSP 중단점이 있지만, inner.do는 detail.do를 다시 열면 함께 열리므로 부르지 않는다.
        pump(&mut debugger, "다시 부를지 정하지 않음", |d| {
            seen.extend(methods.try_iter());
            d.pages.as_ref().is_some_and(|p| {
                p.reloads.get(detail) == Some(&Reload::Reloaded)
                    && p.reloads.get(inner) == Some(&Reload::Done)
            })
        });
        let sent: Vec<(String, Vec<i64>)> = received.try_iter().collect();
        assert!(sent.contains(&("#8".to_owned(), vec![21])), "{sent:?}");
        pump(&mut debugger, "프레임을 다시 열지 않음", |_| {
            seen.extend(methods.try_iter());
            seen.iter().any(|m| m == "Page.navigate child")
        });
        let until = Instant::now() + Duration::from_millis(300);
        while Instant::now() < until {
            debugger.poll();
            seen.extend(methods.try_iter());
            thread::sleep(Duration::from_millis(10));
        }
        let navigated: Vec<&String> = seen
            .iter()
            .filter(|m| m.starts_with("Page.navigate"))
            .collect();
        assert_eq!(navigated, ["Page.navigate child"], "{seen:?}");
        debugger.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 한 화면 세션: 알릴 블록들, 그 세션의 CDP 프록시 포트, 시작하자마자 멈추면 그때의 호출 스택(워커처럼).
    type FakePage = (Vec<(Source, &'static str)>, u16, Option<Value>);

    /// 세션이 겹친 가짜 js-debug: 브라우저 세션이 첫 화면의 세션을, 각 화면 세션이 다음 화면의 세션을 거꾸로
    /// 요청한다(페이지 안 다른 사이트의 `<iframe>`처럼). 화면 세션마다 그 블록들을 알리고 그 세션의 CDP 프록시
    /// (포트)를 준다. 소스 번호는 세션마다 따로라 겹쳐도 된다. `respawn`의 신호가 오면 마지막 화면을 품은 세션이
    /// 그 화면의 새 세션(`respawn`의 화면)을 다시 요청한다(품은 화면을 다시 불러 다른 사이트의 프레임이 새로
    /// 열린 것처럼). 실제처럼 앞 프레임의 블록을 다 알린 뒤에 요청한다. 세션마다 스레드가 따로라, 기다리지 않으면
    /// 바쁜 기계에서 새 세션이 먼저 알리고 없어졌어야 할 앞 세션이 나중에 알린다.
    fn fake_js_debug_nested(
        pages: Vec<FakePage>,
        respawn: Option<(std::sync::mpsc::Receiver<()>, FakePage)>,
    ) -> std::net::SocketAddr {
        use ferrite_lsp::transport::{read_message, write_message};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            let last = pages.len();
            let (mut signal, again) = match respawn {
                Some((signal, page)) => (Some(signal), Some(page)),
                None => (None, None),
            };
            let (announce, announced) = channel();
            let mut announced = Some(announced);
            let roles = std::iter::once(None)
                .chain(pages.into_iter().map(Some))
                .chain(again.map(Some));
            for (index, role) in roles.enumerate() {
                let (stream, _) = listener.accept().unwrap();
                // 세션 스레드와 아래 신호 스레드가 같은 연결에 쓴다. `write_message`는 머리글과 본문을 나눠
                // 쓰므로 잠가 쓰지 않으면 두 메시지가 섞여 새 세션 요청이 사라진다(2026-11-20 CI에서 그렇게 깨졌다).
                let writer =
                    std::sync::Arc::new(std::sync::Mutex::new(stream.try_clone().unwrap()));
                // 마지막 화면을 품은 세션: 신호가 오면 그 화면의 새 세션을 요청한다.
                if index + 1 == last
                    && let (Some(signal), Some(announced)) = (signal.take(), announced.take())
                {
                    let writer = writer.clone();
                    thread::spawn(move || {
                        if signal.recv().is_ok() && announced.recv().is_ok() {
                            let request = json!({ "seq": 1000, "type": "request",
                                "command": "startDebugging",
                                "arguments": { "request": "launch", "configuration": {} } });
                            let _ = write_message(
                                &mut *writer.lock().unwrap(),
                                &serde_json::to_vec(&request).unwrap(),
                            );
                        }
                    });
                }
                let announce = (index == last).then(|| announce.clone());
                thread::spawn(move || {
                    let (blocks, cdp, stack) = role.unwrap_or_default();
                    let mut reader = std::io::BufReader::new(&stream);
                    let mut seq = 0;
                    let mut send = |message: Value| {
                        seq += 1;
                        let mut message = message;
                        message["seq"] = json!(seq);
                        write_message(
                            &mut *writer.lock().unwrap(),
                            &serde_json::to_vec(&message).unwrap(),
                        )
                        .unwrap();
                    };
                    while let Ok(Some(body)) = read_message(&mut reader) {
                        let request: Value = serde_json::from_slice(&body).unwrap();
                        // 거꾸로 보낸 요청(startDebugging)의 답.
                        if request["type"] == "response" {
                            continue;
                        }
                        let command = request["command"].as_str().unwrap_or_default().to_owned();
                        let mut body = json!({});
                        let mut after = Vec::new();
                        match command.as_str() {
                            "initialize" => {
                                body = json!({ "supportsConfigurationDoneRequest": true });
                                after.push(
                                    json!({ "type": "event", "event": "initialized", "body": {} }),
                                );
                            }
                            "setBreakpoints" => {
                                let lines = &request["arguments"]["breakpoints"];
                                body = json!({ "breakpoints": lines.as_array().unwrap().iter()
                                    .map(|b| json!({ "verified": true, "line": b["line"] }))
                                    .collect::<Vec<_>>() });
                            }
                            "configurationDone" => {
                                for (source, _) in &blocks {
                                    after.push(json!({ "type": "event", "event": "loadedSource",
                                        "body": { "reason": "new", "source": source.to_json() } }));
                                }
                                if index < last {
                                    after.push(json!({ "type": "request", "command": "startDebugging",
                                        "arguments": { "request": "launch", "configuration": {} } }));
                                }
                                if stack.is_some() {
                                    after.push(json!({ "type": "event", "event": "stopped",
                                        "body": { "reason": "breakpoint", "threadId": 1 } }));
                                }
                            }
                            "stackTrace" => {
                                body = json!({ "stackFrames": stack.clone().unwrap_or_default() });
                            }
                            "scopes" => body = json!({ "scopes": [] }),
                            "loadedSources" => {
                                body = json!({ "sources": blocks.iter()
                                    .map(|(source, _)| source.to_json())
                                    .collect::<Vec<_>>() });
                            }
                            "source" => {
                                let reference = request["arguments"]["sourceReference"].as_i64();
                                let (source, text) = blocks
                                    .iter()
                                    .find(|(s, _)| Some(s.source_reference) == reference)
                                    .or(blocks.last())
                                    .expect("이 세션의 소스");
                                let content = match page_lines::inline_script(
                                    source.name.as_deref().unwrap_or_default(),
                                ) {
                                    Some((_, line, column)) => {
                                        page_lines::assemble(&[(line, column, *text)])
                                    }
                                    None => (*text).to_owned(),
                                };
                                body = json!({ "content": content });
                            }
                            "requestCDPProxy" => {
                                body = json!({ "host": "127.0.0.1", "port": cdp, "path": "/cdp" });
                            }
                            "threads" => body = json!({ "threads": [{ "id": 1, "name": "main" }] }),
                            _ => {}
                        }
                        send(json!({ "type": "response", "request_seq": request["seq"],
                            "success": true, "command": command, "body": body }));
                        for message in after {
                            send(message);
                        }
                        if command == "configurationDone"
                            && let Some(announce) = &announce
                        {
                            let _ = announce.send(());
                        }
                        if command == "disconnect" {
                            break;
                        }
                    }
                });
            }
        });
        address
    }

    /// 다른 사이트 프레임 시험: (디버거, 프로젝트, 맨 위 화면의 CDP 명령, 프레임의 CDP 명령, 다시 열린 프레임의
    /// CDP 명령).
    type CrossSite = (
        Debugger,
        PathBuf,
        std::sync::mpsc::Receiver<String>,
        std::sync::mpsc::Receiver<String>,
        std::sync::mpsc::Receiver<String>,
    );

    /// 늦게 답할 CDP 명령들: (세션의 맨 위 프레임, 명령, 늦출 밀리초).
    type Slow = &'static [(&'static str, &'static str, u64)];

    fn answer_late(slow: Slow, frame: &str, method: &str) {
        for (_, _, delay) in slow.iter().filter(|s| (s.0, s.1) == (frame, method)) {
            thread::sleep(Duration::from_millis(*delay));
        }
    }

    /// 다른 사이트 프레임 세션의 가짜 CDP: 트리는 그 프레임(`frame`)에서 시작하고 품은 프레임(top)을 `parentId`로
    /// 안다. 원래 HTML은 주지 않아 블록 글(`text`)은 디버거에서 준다.
    fn cross_frame_cdp(
        frame: &'static str,
        text: &'static str,
        slow: Slow,
    ) -> (u16, std::sync::mpsc::Receiver<String>) {
        let answer = move |method: &str, params: &Value| match method {
            "Page.getFrameTree" => json!({ "frameTree": { "frame": {
                "id": frame, "parentId": "top", "url": "http://localhost:8080/app/frag.do" } } }),
            "Runtime.evaluate"
                if params["expression"] == format!("document.readyState{}", cdp::HIDDEN) =>
            {
                json!({ "result": { "type": "string", "value": "complete" } })
            }
            "Page.createIsolatedWorld" => json!({ "executionContextId": 9 }),
            "Page.getResourceContent" => json!(null),
            "Debugger.setBreakpointByUrl" => json!({ "breakpointId": "bp", "locations": [
                { "scriptId": "s2", "lineNumber": 1, "columnNumber": 8 }] }),
            "Debugger.getScriptSource" => json!({ "scriptSource": text }),
            "Debugger.removeBreakpoint" => json!({}),
            "Page.navigate" => json!({ "frameId": params["frameId"] }),
            // 다른 사이트의 프레임은 맨 위 대상이 아니다(`Page.reload`·탐색 기록을 받지 않는다).
            other => panic!("프레임 세션에 물음: {other}"),
        };
        fake_cdp_with(move |method, params| {
            answer_late(slow, frame, method);
            answer(method, params)
        })
    }

    /// 맨 위 화면(list.do, 페이지 세션)이 다른 사이트의 화면(localhost의 frag.do)을 `<iframe>`으로 보이는 시험.
    /// 두 화면 모두 블록 하나(화면 2줄)를 JSP에서 받았고, `breakpoints`로 고른 JSP(화면 3줄 = JSP 3줄)에 중단점을
    /// 건다. 맨 위 화면을 다시 부르면 프레임이 새 세션(프레임 far2)으로 다시 열린다. `slow`의 CDP
    /// 명령은 늦게 답한다(맨 위 화면의 세션은 top, 처음 프레임 세션은 far).
    fn start_cross_site(name: &str, breakpoints: &[&str], slow: Slow) -> CrossSite {
        let root = std::env::temp_dir().join(format!("ferrite-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let jsp = root.join("src/main/webapp/WEB-INF/jsp/board");
        std::fs::create_dir_all(&jsp).unwrap();
        std::fs::write(
            jsp.join("list.jsp"),
            "<p>목록</p>\n<script>\nvar list = 1;\n</script>\n",
        )
        .unwrap();
        std::fs::write(
            jsp.join("frag.jsp"),
            "<p>조각</p>\n<script>\nvar frag = 2;\n</script>\n",
        )
        .unwrap();
        const LIST: &str = "\nvar list = 1;\n";
        const FRAG: &str = "\nvar frag = 2;\n";
        // 페이지 세션의 CDP: 그 트리에는 다른 사이트의 프레임이 없다. 품은 프레임에서 `src`를 물으면 frag.do다.
        // 다시 부르면 프레임이 새 세션으로 열린다.
        let (respawn, reloaded) = channel();
        let respawn = std::sync::Mutex::new(respawn);
        let answer = move |method: &str, params: &Value| match method {
            "Page.getFrameTree" => json!({ "frameTree": { "frame": {
                "id": "top", "url": "http://127.0.0.1:8080/app/list.do" } } }),
            "Runtime.evaluate"
                if params["expression"] == format!("document.readyState{}", cdp::HIDDEN) =>
            {
                json!({ "result": { "type": "string", "value": "complete" } })
            }
            "Runtime.evaluate" => json!({ "result": { "type": "boolean", "value": true } }),
            "Page.createIsolatedWorld" => json!({ "executionContextId": 7 }),
            "Page.getNavigationHistory" => json!({ "currentIndex": 0, "entries": [
                { "id": 1, "url": "http://127.0.0.1:8080/app/list.do", "transitionType": "link" }] }),
            "Page.reload" => {
                let _ = respawn.lock().unwrap().send(());
                json!({})
            }
            "Page.getResourceContent" => json!({ "content":
                "<p>목록</p>\n<script>\nvar list = 1;\n</script>\n<iframe src=\"http://localhost:8080/app/frag.do\"></iframe>\n",
                "base64Encoded": false }),
            // 페이지 세션은 다른 사이트 프레임의 블록을 모른다(여기로 물으면 틀린 것이다).
            other => panic!("페이지 세션에 물음: {other}"),
        };
        let (top_cdp, top_methods) = fake_cdp_with(move |method, params| {
            answer_late(slow, "top", method);
            answer(method, params)
        });
        let (frame_cdp, frame_methods) = cross_frame_cdp("far", FRAG, slow);
        let (again_cdp, again_methods) = cross_frame_cdp("far2", FRAG, slow);
        let frame_block = || {
            vec![(
                source("localhost\u{a789}8080/app/frag.do\u{a789}2:9", 5),
                FRAG,
            )]
        };
        let address = fake_js_debug_nested(
            vec![
                (
                    vec![(
                        source("127.0.0.1\u{a789}8080/app/list.do\u{a789}2:9", 5),
                        LIST,
                    )],
                    top_cdp,
                    None,
                ),
                (frame_block(), frame_cdp, None),
            ],
            Some((reloaded, (frame_block(), again_cdp, None))),
        );
        let config = DebugConfig {
            name: "다른 사이트 프레임".into(),
            adapter: "js-debug".into(),
            request: "launch".into(),
            arguments: serde_json::json!({}),
            build: None,
        };
        let breakpoints = breakpoints
            .iter()
            .map(|name| {
                (
                    jsp.join(name),
                    vec![Breakpoint {
                        line: 3,
                        condition: None,
                    }],
                )
            })
            .collect();
        let mut debugger = Debugger::default();
        debugger
            .start(
                &config,
                &root,
                None,
                breakpoints,
                Adapter::Tcp(address),
                &egui::Context::default(),
            )
            .unwrap();
        debugger.sources = Some(root.join("sources"));
        (debugger, root, top_methods, frame_methods, again_methods)
    }

    const CROSS_TOP: &str = "127.0.0.1\u{a789}8080/app/list.do";
    const CROSS_FRAME: &str = "localhost\u{a789}8080/app/frag.do";

    #[test]
    fn js_debug에서_다른_사이트_iframe은_그_세션의_cdp로_맞추고_그_프레임만_다시_연다() {
        let (mut debugger, root, top_methods, frame_methods, _) =
            start_cross_site("cross-frame", &["frag.jsp"], &[]);
        let (mut top_seen, mut frame_seen) = (Vec::new(), Vec::new());
        pump(&mut debugger, "프레임을 다시 열지 않음", |_| {
            top_seen.extend(top_methods.try_iter());
            frame_seen.extend(frame_methods.try_iter());
            frame_seen.iter().any(|m| m == "Page.navigate far")
        });
        // 두 화면 모두 알린 세션의 CDP로 맞췄다: 맨 위 화면은 원래 HTML에서, 프레임은 그 세션의 디버거에서.
        assert!(
            top_seen.iter().any(|m| m == "Page.getResourceContent"),
            "{top_seen:?}"
        );
        assert!(
            frame_seen.iter().any(|m| m == "Debugger.getScriptSource"),
            "{frame_seen:?}"
        );
        let local = |key: &str| debugger.stored.get(key).cloned();
        assert!(local(CROSS_TOP).is_some() && local(CROSS_FRAME).is_some());
        // 중단점이 없는 맨 위 화면은 다시 부르지 않는다. 프레임이 처음 주소인지는 페이지 세션의 품은 프레임에서 봤다.
        assert!(!top_seen.iter().any(|m| m == "Page.reload"), "{top_seen:?}");
        pump(&mut debugger, "다시 연 것을 알리지 않음", |d| {
            d.console
                .contains("[화면을 다시 불렀습니다: localhost:8080/app/frag.do]")
        });
        debugger.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn js_debug에서_다른_사이트_iframe을_품은_화면을_다시_부르면_새_세션에서_그_프레임을_한_번_더_연다()
     {
        let (mut debugger, root, top_methods, frame_methods, again_methods) =
            start_cross_site("cross-both", &["list.jsp", "frag.jsp"], &[]);
        let (mut top_seen, mut again_seen) = (Vec::new(), Vec::new());
        // 맨 위 화면을 다시 부르면 그 안의 프레임도 다시 열리므로, 앞 세션의 프레임은 따로 열지 않는다.
        pump(
            &mut debugger,
            "맨 위 화면을 다시 부르지 않음",
            |d| {
                top_seen.extend(top_methods.try_iter());
                top_seen.iter().any(|m| m == "Page.reload")
                    && d.pages
                        .as_ref()
                        .is_some_and(|p| p.reloads.get(CROSS_TOP) == Some(&Reload::Reloaded))
            },
        );
        // 다시 열린 프레임은 새 세션이라 앞 세션의 소스 번호로 건 중단점이 늦게 걸려 맨 위 코드를 지나친다. 새
        // 세션의 CDP로 다시 맞추고 그 세션에서 한 번 더 연다.
        pump(
            &mut debugger,
            "새 세션에서 프레임을 다시 열지 않음",
            |_| {
                again_seen.extend(again_methods.try_iter());
                again_seen.iter().any(|m| m == "Page.navigate far2")
            },
        );
        let frame_seen: Vec<String> = frame_methods.try_iter().collect();
        assert!(
            !frame_seen.iter().any(|m| m.starts_with("Page.navigate")),
            "{frame_seen:?}"
        );
        // 한 번만 연다.
        let until = Instant::now() + Duration::from_millis(300);
        while Instant::now() < until {
            debugger.poll();
            again_seen.extend(again_methods.try_iter());
            thread::sleep(Duration::from_millis(10));
        }
        let navigated = again_seen
            .iter()
            .filter(|m| m.starts_with("Page.navigate"))
            .count();
        assert_eq!(navigated, 1, "{again_seen:?}");
        debugger.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn js_debug에서_다른_사이트_iframe을_맞추는_중에_품은_화면을_다시_불러도_새_세션에서_그_프레임을_연다()
     {
        // 실제 js-debug에서 본 차례: 프레임 세션에 글을 묻는 동안 맨 위 화면을 다시 불러 프레임이 새 세션으로 열린다.
        // 앞 세션의 늦은 답은 버리고 새 세션에 바로 묻고, 새 세션의 프록시를 받은 뒤 다시 열지 정한다("CDP 프록시가
        // 없다"고 그만두지 않는다).
        reopens_once_in_new_session("cross-slow", &[("far", "Page.getFrameTree", 1500)]);
    }

    #[test]
    fn js_debug에서_앞_세션의_프레임을_다_읽었다는_늦은_답으로_새_세션의_프레임을_열지_않는다() {
        // 앞 세션에 다시 열어도 되는지 묻는 동안 프레임이 새 세션으로 열리고, 새 세션에 같은 것을 묻는 중에 앞 세션의
        // 답이 온다. 그 답의 프레임(far)은 이제 없다.
        reopens_once_in_new_session(
            "cross-late",
            &[
                ("far", "Page.createIsolatedWorld", 700),
                ("far2", "Page.createIsolatedWorld", 1000),
            ],
        );
    }

    #[test]
    fn js_debug에서_품은_화면을_아직_맞추는_중이면_다른_사이트_프레임을_먼저_열지_않는다() {
        // 맨 위 화면의 원래 HTML이 늦어 프레임을 먼저 맞춘다. 프레임을 바로 열면 맨 위 화면을 다시 부를 때 또 열린다.
        reopens_once_in_new_session("cross-top", &[("top", "Page.getResourceContent", 700)]);
    }

    /// 두 화면에 중단점이 있을 때 `slow`의 답이 늦어도 맨 위 화면을 다시 부르고, 프레임은 새 세션에서만 한 번 연다.
    fn reopens_once_in_new_session(name: &str, slow: Slow) {
        let (mut debugger, root, top_methods, frame_methods, again_methods) =
            start_cross_site(name, &["list.jsp", "frag.jsp"], slow);
        let mut again_seen = Vec::new();
        pump(
            &mut debugger,
            "맨 위 화면을 다시 부르지 않음",
            |_| top_methods.try_iter().any(|m| m == "Page.reload"),
        );
        pump(
            &mut debugger,
            "새 세션에서 프레임을 다시 열지 않음",
            |_| {
                again_seen.extend(again_methods.try_iter());
                again_seen.iter().any(|m| m == "Page.navigate far2")
            },
        );
        // 앞 세션의 늦은 답이 와도 다시 맞추거나 다시 열지 않는다.
        let until = Instant::now() + Duration::from_millis(2000);
        while Instant::now() < until {
            debugger.poll();
            again_seen.extend(again_methods.try_iter());
            thread::sleep(Duration::from_millis(10));
        }
        let frame_seen: Vec<String> = frame_methods.try_iter().collect();
        assert!(
            !frame_seen.iter().any(|m| m.starts_with("Page.navigate")),
            "{frame_seen:?}"
        );
        let navigated = again_seen
            .iter()
            .filter(|m| m.starts_with("Page.navigate"))
            .count();
        assert_eq!(navigated, 1, "{again_seen:?}");
        assert!(
            !debugger.console.contains("CDP 프록시가 없습니다"),
            "{}",
            debugger.console
        );
        debugger.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn js_debug에서_워커에서_멈춘_스택의_화면_스크립트는_그_화면을_알린_세션에_묻는다() {
        // 워커는 페이지 세션 아래의 세션이다. 워커에서 멈추면 그 워커에 메시지를 보낸 화면 스크립트가 비동기 스택으로
        // 나온다. 그 화면을 맞추는 중이어도 그 화면의 글·다시 부르기는 화면을 알린 세션(페이지)에 묻는다.
        let root =
            std::env::temp_dir().join(format!("ferrite-worker-stack-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let jsp = root.join("src/main/webapp/WEB-INF/jsp/board/list.jsp");
        std::fs::create_dir_all(jsp.parent().unwrap()).unwrap();
        std::fs::write(&jsp, "<p>목록</p>\n<script>\nvar list = 1;\n</script>\n").unwrap();
        let worker_js = root.join("src/main/webapp/js/worker.js");
        std::fs::create_dir_all(worker_js.parent().unwrap()).unwrap();
        std::fs::write(
            &worker_js,
            "self.onmessage = function (e) {\n  return e.data;\n};\n",
        )
        .unwrap();
        const LIST: &str = "\nvar list = 1;\n";
        let page = source("127.0.0.1\u{a789}8080/app/list.do\u{a789}2:9", 5);
        let repl = source("repl", 9);
        // 원래 HTML을 늦게 줘서 그 화면을 맞추기 전에 워커의 스택이 온다.
        let (top_cdp, _) = fake_cdp_with(|method, params| match method {
            "Page.getFrameTree" => json!({ "frameTree": { "frame": {
                "id": "top", "url": "http://127.0.0.1:8080/app/list.do" } } }),
            "Runtime.evaluate"
                if params["expression"] == format!("document.readyState{}", cdp::HIDDEN) =>
            {
                json!({ "result": { "type": "string", "value": "complete" } })
            }
            "Page.getNavigationHistory" => json!({ "currentIndex": 0, "entries": [
                { "id": 1, "url": "http://127.0.0.1:8080/app/list.do", "transitionType": "link" }] }),
            "Page.getResourceContent" => {
                thread::sleep(Duration::from_millis(500));
                json!({ "content": "<p>목록</p>\n<script>\nvar list = 1;\n</script>\n",
                    "base64Encoded": false })
            }
            other => panic!("페이지 세션에 물음: {other}"),
        });
        // 워커 세션에는 화면이 없다(여기로 물으면 틀린 것이다).
        let (worker_cdp, worker_methods) =
            fake_cdp_with(|method, _| panic!("워커 세션에 물음: {method}"));
        let stack = json!([
            { "id": 1, "name": "self.onmessage", "line": 2, "column": 3, "source": {
                "name": "127.0.0.1\u{a789}8080/app/js/worker.js", "path": worker_js, "sourceReference": 0 } },
            { "id": 2, "name": "Worker.postMessage", "line": 0, "column": 0, "presentationHint": "label" },
            { "id": 3, "name": "ask", "line": 3, "column": 1, "source": page.to_json() },
            // 그 함수를 부른 디버그 출력의 식(페이지 세션이 `repl`로 알린 스크립트).
            { "id": 4, "name": "<anonymous>", "line": 1, "column": 1, "source": repl.to_json() },
        ]);
        let address = fake_js_debug_nested(
            vec![
                (vec![(page, LIST), (repl, "ask(21)")], top_cdp, None),
                (Vec::new(), worker_cdp, Some(stack)),
            ],
            None,
        );
        let config = DebugConfig {
            name: "워커".into(),
            adapter: "js-debug".into(),
            request: "launch".into(),
            arguments: serde_json::json!({}),
            build: None,
        };
        let breakpoints = BTreeMap::from([(
            jsp,
            vec![Breakpoint {
                line: 3,
                condition: None,
            }],
        )]);
        let mut debugger = Debugger::default();
        debugger
            .start(
                &config,
                &root,
                None,
                breakpoints,
                Adapter::Tcp(address),
                &egui::Context::default(),
            )
            .unwrap();
        debugger.sources = Some(root.join("sources"));
        const KEY: &str = "127.0.0.1\u{a789}8080/app/list.do";
        // 워커에서 멈춰 있으니 화면은 계속을 누른 뒤에 다시 부른다(페이지 세션의 CDP로 정했다).
        pump(
            &mut debugger,
            "페이지 세션으로 다시 부를지 정하지 않음",
            |d| {
                d.pages
                    .as_ref()
                    .is_some_and(|p| matches!(p.reloads.get(KEY), Some(Reload::AfterContinue(_))))
            },
        );
        let worker = debugger.stack_session.expect("워커 세션의 스택");
        assert_ne!(debugger.owners.get(KEY), Some(&worker));
        // 화면 주소가 없는 식(`repl`)도 알린 세션(페이지)에 내용을 묻는다(워커 세션에 물으면 "Source not found").
        pump(&mut debugger, "식의 글을 담지 않음", |d| {
            d.stored.contains_key("repl")
        });
        assert_eq!(
            std::fs::read_to_string(&debugger.stored["repl"]).unwrap(),
            "ask(21)"
        );
        assert!(!debugger.console.contains("[오류]"), "{}", debugger.console);
        assert!(debugger.stored.contains_key(KEY));
        assert_eq!(worker_methods.try_iter().count(), 0);
        debugger.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn js_debug에서_화면_스크립트_목록은_세션마다_모으고_연_스크립트는_그_세션에_묻는다() {
        // 맞출 JSP가 없는 다른 사이트 프레임의 스크립트도 목록에 나와야 열어서 중단점을 건다.
        let root = std::env::temp_dir().join(format!("ferrite-scripts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        const LIST: &str = "\nvar list = 1;\n";
        const FRAG: &str = "\nvar frag = 2;\n";
        // 화면 글을 읽을 CDP 프록시는 없다(옛 js-debug처럼, 화면에서 읽는다).
        let address = fake_js_debug_nested(
            vec![
                (
                    vec![
                        (
                            source("127.0.0.1\u{a789}8080/app/list.do\u{a789}2:9", 5),
                            LIST,
                        ),
                        // 식 칸에 친 식(화면이 불러온 스크립트가 아니다).
                        (source("repl", 9), "1 + 2\n//# sourceURL=eval-1.repl\n"),
                    ],
                    0,
                    None,
                ),
                (
                    vec![(
                        source("localhost\u{a789}8080/app/frag.do\u{a789}2:9", 5),
                        FRAG,
                    )],
                    0,
                    None,
                ),
            ],
            None,
        );
        let config = DebugConfig {
            name: "화면 스크립트".into(),
            adapter: "js-debug".into(),
            request: "launch".into(),
            arguments: serde_json::json!({}),
            build: None,
        };
        let mut debugger = Debugger::default();
        debugger
            .start(
                &config,
                &root,
                None,
                BTreeMap::new(),
                Adapter::Tcp(address),
                &egui::Context::default(),
            )
            .unwrap();
        debugger.sources = Some(root.join("sources"));
        const FRAME: &str = "localhost\u{a789}8080/app/frag.do";
        pump(
            &mut debugger,
            "두 세션이 화면을 알리지 않음",
            |d| d.owners.len() == 3,
        );
        debugger.ask_scripts();
        pump(
            &mut debugger,
            "두 세션의 스크립트를 모으지 않음",
            |d| d.scripts.len() == 2,
        );
        let keys: Vec<String> = debugger.scripts.iter().map(source_key).collect();
        assert_eq!(
            keys,
            ["127.0.0.1\u{a789}8080/app/list.do", FRAME],
            "{keys:?}"
        );
        // 소스 번호가 같아도 프레임의 스크립트는 프레임 세션에 묻는다(페이지 세션에 물으면 목록 화면의 글이 온다).
        let frame = debugger.scripts[1].clone();
        debugger.open_after = Some(FRAME.to_owned());
        debugger.send(Request::Source(frame));
        pump(
            &mut debugger,
            "프레임 스크립트를 담지 않음",
            |d| d.stored.contains_key(FRAME),
        );
        let stored = std::fs::read_to_string(&debugger.stored[FRAME]).unwrap();
        assert!(stored.contains("var frag = 2;"), "{stored}");
        // 다시 물으면 목록을 새로 모은다(같은 스크립트를 두 번 보이지 않는다).
        debugger.ask_scripts();
        pump(&mut debugger, "다시 모으지 않음", |d| {
            d.scripts.len() == 2
        });
        debugger.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn js_debug에서_지금_열려_있지_않은_화면은_다른_화면의_글로_맞추지_않고_다시_오면_묻는다() {
        let root = std::env::temp_dir().join(format!("ferrite-page-gone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // 프레임 트리에 없는 화면(품은 화면이 다시 열리는 중이라 아직 프레임이 없다)의 블록.
        let gone = "127.0.0.1\u{a789}8080/app/gone.do";
        let blocks = vec![(
            source("127.0.0.1\u{a789}8080/app/gone.do\u{a789}3:9", 9),
            "\nvar gone = 1;\n",
        )];
        let (cdp_port, methods) = fake_cdp_frame("<html></html>", "link", &[], true);
        let (address, _received) = fake_js_debug(blocks, None, Some(cdp_port), (0, 999));
        let config = DebugConfig {
            name: "화면".into(),
            adapter: "js-debug".into(),
            request: "launch".into(),
            arguments: serde_json::json!({}),
            build: None,
        };
        let mut debugger = Debugger::default();
        debugger
            .start(
                &config,
                &root,
                None,
                BTreeMap::new(),
                Adapter::Tcp(address),
                &egui::Context::default(),
            )
            .unwrap();
        debugger.sources = Some(root.join("sources"));
        let asked = |d: &Debugger| d.pages.as_ref().is_some_and(|p| p.asking.contains(gone));
        let mut seen = Vec::new();
        pump(&mut debugger, "묻지 않음", |d| {
            seen.extend(methods.try_iter());
            asked(d)
        });
        // 묻기를 그만두고, 화면에서 읽거나(맨 위 화면의 글) 지워진 블록으로 맞추지 않는다.
        pump(&mut debugger, "묻기를 그만두지 않음", |d| {
            seen.extend(methods.try_iter());
            !asked(d)
        });
        assert!(!debugger.stored.contains_key(gone), "맞추지 않는다");
        assert!(!debugger.console.contains("[오류]"), "{}", debugger.console);
        let first = seen.iter().filter(|m| *m == "Page.getFrameTree").count();
        // 화면이 다시 열려 블록이 오면 다시 묻는다.
        debugger.loaded(
            gone.to_owned(),
            source("127.0.0.1\u{a789}8080/app/gone.do\u{a789}3:9", 10),
        );
        assert!(asked(&debugger));
        pump(&mut debugger, "다시 묻지 않음", |d| {
            seen.extend(methods.try_iter());
            !asked(d) && seen.iter().filter(|m| *m == "Page.getFrameTree").count() > first
        });
        debugger.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }
}
