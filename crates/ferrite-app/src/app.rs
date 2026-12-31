//! 메인 창: 메뉴바, 도킹 창(프로젝트 트리·탭 에디터·도구 창), 상태바, 미저장 변경 확인.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui::{self, Key, Modifiers, ViewportCommand};
use ferrite_core::buffer::{Buffer, Indent, Selection, detect_indent};
use ferrite_core::expand::expand;
use ferrite_core::settings::{self, Settings, Theme};
use ferrite_core::syntax::{Lang, MAX_SYNTAX_BYTES, Syntax};
use ferrite_core::test_report::{self, Frame};
use ferrite_core::text_file::{self, Encoding, LineEnding, TextContent, TextFileError};
use ferrite_core::{editorconfig, fs_ops, search};

use crate::dock::{self, Pane};
use crate::editor_view::{self, BreakpointMark, EditorOptions, EditorState, Styler};
use crate::file_tree::{FileTree, TreeAction};
use crate::find_bar::{FindAction, FindBar};
use crate::keymap::{Command, Keymap};
use crate::lsp_hub::{DocSync, HubUpdate, LspHub, ServerState};
use crate::lsp_ui::{
    ActionMenu, CallAction, CallTree, CompletionPopup, Pending, ReferenceList, find_name, shorten,
    word_at, word_start,
};
use crate::servers::{ServerAction, ServerManager, install_hint};
use crate::watcher::FsWatcher;
use ferrite_lsp::client::RpcError;
use ferrite_lsp::edits::{
    FileEdit, code_action_params, formatting_params, parse_code_actions, parse_resolved_action,
    parse_text_edits, parse_workspace_edit, rename_params,
};
use ferrite_lsp::features::{
    char_range, completion_params, parse_call_items, parse_calls, parse_completion, parse_hover,
    parse_library_location, parse_library_locations, parse_locations, position_params,
    references_params,
};
use ferrite_lsp::position::PositionEncoding;
use ferrite_lsp::problem::Severity;
use serde_json::Value;

/// 마우스가 한 자리에 이만큼 머물면 호버 정보를 요청한다.
const HOVER_DELAY: std::time::Duration = std::time::Duration::from_millis(400);

/// 언어 서버에 보낼 요청 종류. 위치(`pos`)와 함께 보내며, 위치를 쓰지 않는 요청도 있다.
#[derive(Clone, PartialEq)]
enum LspRequest {
    Completion(Option<char>),
    Hover,
    Definition,
    /// 인터페이스·추상 메서드의 구현(`textDocument/implementation`).
    Implementation,
    References,
    /// 커서 함수의 호출 계층(`textDocument/prepareCallHierarchy`).
    CallHierarchy,
    Format,
    Rename(String),
    CodeActions,
    /// 편집이 나중에 오는 코드 액션의 편집 받기(`codeAction/resolve`).
    Resolve(Value),
    /// 서버 명령 실행(`workspace/executeCommand`). 결과 편집은 서버가 applyEdit로 보낸다.
    Execute(Value),
}

impl LspRequest {
    /// 사용자가 직접 부른 요청이면 실패를 상태바에 알린다(호버·입력 중 자동완성은 조용히).
    fn is_explicit(&self) -> bool {
        !matches!(self, LspRequest::Hover | LspRequest::Completion(Some(_)))
    }
}

/// 요청은 맞지만 할 수 없다는 답(LSP RequestFailed). 고장이 아니라 사용자에게 할 말이다("이미 있는 이름" 등).
const REQUEST_FAILED: i64 = -32803;

/// 서버가 버린 요청(ContentModified 등)을 다시 보내는 최대 횟수.
const MAX_LSP_RETRIES: u8 = 3;

/// 요청을 다시 보낼 때 필요한 정보.
struct Retry {
    kind: LspRequest,
    pos: usize,
    path: PathBuf,
    attempts: u8,
    /// 요청을 보낸 시점의 버퍼 버전. 편집 응답이 그 사이 바뀐 문서에 적용되지 않게 비교한다.
    version: u64,
}

/// jdt.ls에 메인 클래스·클래스패스·디버그 포트를 묻는 중인 java-debug 시작.
struct JavaDebugPending {
    /// 기다리는 jdt.ls 요청 번호.
    id: i64,
    start: ferrite_dap::java::JavaStart,
    config: ferrite_core::debug_config::DebugConfig,
    file: Option<PathBuf>,
    ctx: egui::Context,
}

/// 인레이 힌트를 물을 (문서, (버퍼 판, 서버의 다시 묻기 수)).
type InlayAsk = (PathBuf, (u64, u64));

/// 고치기를 멈춘 뒤 인레이 힌트를 묻기까지 기다리는 시간.
const INLAY_DEBOUNCE: Duration = Duration::from_millis(400);

/// java-debug를 싣는 언어 서버.
const JDTLS: &str = "jdtls";

/// 되돌릴 선택 넓히기가 없을 때의 안내.
const NOTHING_TO_SHRINK: &str = "되돌릴 넓힌 선택이 없습니다";
const NO_BRACKET: &str = "옮겨 갈 짝 괄호가 없습니다";
const NO_LINE_BELOW: &str = "아래에 합칠 줄이 없습니다";
const NO_HIDDEN_SPACES: &str = "고칠 빈칸이 없습니다";
const NO_TRAILING_SPACES: &str = "줄 끝에 지울 빈칸이 없습니다";
const NO_SAME_LINES: &str = "고른 줄에 같은 줄이 없습니다";
const NO_NAMES: &str = "바꿀 영문 이름이 없습니다";
const NO_ESCAPES: &str = "바꿀 한글이나 \\uXXXX가 없습니다";
const NO_LINES_TO_SORT: &str = "정렬할 줄을 두 줄 이상 고르세요";

/// 그 언어의 괄호 짝(언어 확장이 적지 않았으면 기본).
fn brackets(ext: &Option<std::sync::Arc<ferrite_textmate::Language>>) -> &[(char, char)] {
    ext.as_ref()
        .map(|e| e.brackets.as_slice())
        .filter(|b| !b.is_empty())
        .unwrap_or(&editor_view::DEFAULT_BRACKETS)
}
/// Ferrite에 든 egov 언어 서버.
const EGOV: &str = "ferrite-egov";

/// 에디터를 그린 프레임에서 언어 서버 기능에 넘길 정보.
struct EditorFrame {
    path: PathBuf,
    focused: bool,
    cursor_rect: egui::Rect,
    hover_pos: Option<usize>,
    ctrl_click: Option<usize>,
    /// 이번 프레임에 입력된 글자.
    typed: String,
}

/// 마우스가 머문 위치와 그 호버 정보.
struct HoverState {
    path: PathBuf,
    pos: usize,
    since: Instant,
    requested: bool,
    text: Option<String>,
}

/// 이름을 입력받아 실행할 파일 작업.
enum NameTarget {
    NewFile(PathBuf),
    NewFolder(PathBuf),
    Rename(PathBuf),
    /// 코드 기호의 이름 바꾸기(F2). 위치는 활성 문서의 커서.
    Symbol {
        pos: usize,
    },
    /// 활성 문서의 줄로 가기. 줄 수.
    Line {
        lines: usize,
    },
}

struct NamePrompt {
    target: NameTarget,
    name: String,
    error: Option<String>,
    focus: bool,
}

/// 시험 폴더를 지운다. 서버 프로세스 등이 작업 폴더를 아직 쥐고 있으면(Windows는 쓰는 중인 폴더를
/// 못 지운다) 잠깐씩 다시 해 본다. 다른 스레드에서 지우고 10초만
/// 기다린다: Windows에서 파일 감시·DB 스레드가 그 폴더의 핸들을 닫는 중에 지우면, 폴더의 다음 항목
/// 읽기(`FindNextFileW`)가 드물게(수백 번에 한 번) 돌아오지 않아 시험이 끝나지 않았다.
/// 그때는 폴더를 남기고 시험을 끝낸다.
#[cfg(test)]
pub(crate) fn remove_project(dir: &std::path::Path) {
    let dir = dir.to_path_buf();
    let (done, wait) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for _ in 0..50 {
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => break,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(100)),
            }
        }
        let _ = done.send(());
    });
    if wait
        .recv_timeout(std::time::Duration::from_secs(10))
        .is_err()
    {
        eprintln!("시험 폴더를 10초 안에 지우지 못해 남깁니다");
    }
}

/// 글을 저장하면 인코딩마다 몇 바이트인지(줄바꿈은 빼고). 한글이 DB 컬럼(`VARCHAR2(n BYTE)`)에 들어가는지 볼 때 쓴다.
// ponytail: 마우스를 올린 동안 그릴 때마다 고른 글을 다시 인코딩한다. 수십 MB를 골라 느리면 결과를 담아 둔다.
fn byte_lengths(text: &str) -> String {
    let text = text.replace('\n', "");
    let lines = [Encoding::Utf8, Encoding::Cp949].map(|encoding| {
        let content = TextContent {
            text: text.clone(),
            encoding,
            line_ending: LineEnding::Lf,
        };
        let size = match text_file::encode(&content) {
            Ok(bytes) => format!("{}바이트", bytes.len()),
            Err(TextFileError::Unmappable { ch, .. }) => format!("'{ch}' 글자를 담을 수 없음"),
            Err(e) => e.to_string(),
        };
        format!("{}: {size}", encoding.label())
    });
    lines.join("\n")
}

/// OS별 설정 파일 위치(Windows `%APPDATA%`, macOS `~/Library/Application Support`, Linux `~/.config`).
/// 언어 서버 매니저가 서버를 설치하는 곳. Windows `%LOCALAPPDATA%\ferrite\servers`,
/// macOS `~/Library/Application Support/ferrite/servers`, Linux `~/.local/share/ferrite/servers`.
fn servers_root() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("ferrite")
        .join("servers")
}

/// 받거나 가져온 egov 템플릿을 두는 곳(언어 서버 옆). 새 프로젝트 템플릿은 `egov-<태그>/`,
/// 공통컴포넌트는 `commngt-<버전>/`에 둔다.
fn templates_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("ferrite")
        .join("templates")
}

fn templates_root() -> PathBuf {
    templates_dir().join(format!("egov-{}", ferrite_codegen::scaffold::RELEASE))
}

fn settings_path() -> Option<PathBuf> {
    // 시험은 사용자 설정(직접 정한 단축키 등)에 흔들리지 않는다.
    if cfg!(test) {
        return None;
    }
    Some(dirs::config_dir()?.join("ferrite").join("settings.toml"))
}

/// DB 연결 목록 파일. 테스트는 사용자 목록을 읽거나 덮어쓰지 않는다.
fn connections_path() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    Some(dirs::config_dir()?.join("ferrite").join("connections.toml"))
}

/// 파일 감시 스레드가 답하지 않을 때 상태 표시줄에 띄우는 글.
const WATCH_STUCK: &str = "파일 감시가 응답하지 않습니다. 밖에서 바꾼 파일이 트리·문서에 보이지 않을 수 있으니 앱을 다시 열어 주세요";

/// DB 비밀번호 저장소. 테스트는 사용자 키체인을 건드리지 않는다.
fn secret_store() -> std::sync::Arc<dyn ferrite_db::secret::SecretStore> {
    if cfg!(test) {
        std::sync::Arc::new(ferrite_db::secret::MemoryStore::default())
    } else {
        std::sync::Arc::new(ferrite_db::secret::Keychain)
    }
}

/// JDBC 사이드카(컴파일한 클래스)와 [받기]로 받은 드라이버를 두는 곳. 테스트는 사용자 폴더에 쓰지 않는다.
fn jdbc_dir() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    Some(dirs::data_local_dir()?.join("ferrite").join("jdbc"))
}

/// MCP 토큰 파일(설정 폴더). 시험은 사용자 폴더에 쓰지 않는다.
fn mcp_token_path() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    Some(dirs::config_dir()?.join("ferrite").join("mcp-token"))
}

/// 설정의 단축키 오류(상태바에 알린다).
fn keys_error(keys: &Keymap) -> Option<String> {
    (!keys.errors.is_empty()).then(|| format!("단축키 설정: {}", keys.errors.join(" · ")))
}

/// 받거나 들인 취약점 DB(OSV) 묶음을 두는 곳. 테스트는 사용자 폴더에 쓰지 않는다.
fn osv_dir() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    Some(dirs::data_local_dir()?.join("ferrite").join("osv"))
}

/// 문제 창이 보이는 것.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ProblemsView {
    /// 현재 문서의 언어 서버 진단.
    File,
    Sarif,
    Vuln,
}

/// 드라이버 jar를 찾는 로컬 Maven 저장소. 테스트는 사용자 저장소를 보지 않는다.
fn maven_repository() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    Some(dirs::home_dir()?.join(".m2").join("repository"))
}

/// 창 배치 파일. 테스트는 사용자 배치를 읽거나 덮어쓰지 않는다.
/// 북마크를 두는 파일(문서 경로 → 줄). 시험은 따로 정한다.
fn bookmarks_path() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    Some(dirs::config_dir()?.join("ferrite").join("bookmarks.json"))
}

fn read_bookmarks(path: &Path) -> Option<BTreeMap<PathBuf, Vec<usize>>> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

/// 프로젝트마다 열려 있던 탭을 두는 파일. 시험은 따로 정한다.
fn sessions_path() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    Some(dirs::config_dir()?.join("ferrite").join("sessions.json"))
}

/// 최근 연 프로젝트 폴더 목록 파일. 시험은 따로 정한다.
fn recent_path() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    Some(dirs::config_dir()?.join("ferrite").join("recent.json"))
}

/// 최근 파일 목록에 둘 개수.
const VISITED_MAX: usize = 50;

/// 최근 폴더 목록에 둘 개수.
const RECENT_MAX: usize = 10;

/// 한 프로젝트에서 열려 있던 탭: (파일, 커서 자리)와 고른 탭. 탭은 `files`의 번호로 적는다.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Session {
    files: Vec<(PathBuf, usize)>,
    active: Option<usize>,
    /// 고정한 탭. 나중에 더해 이것이 없는 파일도 읽는다.
    #[serde(default)]
    pinned: Vec<usize>,
    /// 나눈 에디터: (포커스가 없는 쪽의 탭, 오른쪽에 포커스가 있는가).
    split: Option<(usize, bool)>,
}

fn read_sessions(path: &Path) -> BTreeMap<PathBuf, Session> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn layout_path() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    Some(dirs::config_dir()?.join("ferrite").join("layout.json"))
}

/// 심볼릭 링크를 푼 실제 절대 경로. 파일 감시 알림은 실제 경로로 오므로(macOS의 `/var` →
/// `/private/var` 등) 문서·트리 경로를 이것으로 통일해야 알림과 비교할 수 있다.
/// 아직 없는 경로면 절대 경로만 만든다.
pub(crate) fn real_path(path: &Path) -> PathBuf {
    let Ok(real) = std::fs::canonicalize(path) else {
        return std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    };
    // Windows의 canonicalize는 `\\?\C:\…` 형태를 돌려준다. 드라이브 경로면 접두사를 떼어
    // 화면 표시와 감시 알림 경로(접두사 없음)에 맞춘다. 네트워크 경로(UNC)는 그대로 둔다.
    #[cfg(windows)]
    if let Some(plain) = real.to_str().and_then(|s| s.strip_prefix(r"\\?\"))
        && !plain.starts_with(r"UNC\")
    {
        return PathBuf::from(plain);
    }
    real
}

/// 업데이트 정보(latest.json) 주소: 설정(사내 미러) 또는 공식 릴리스.
fn update_url(settings: &Settings) -> String {
    match settings.update_url.trim() {
        "" => ferrite_update::MANIFEST_URL.to_owned(),
        url => url.to_owned(),
    }
}

/// 설정 파일을 읽는다. 없으면 기본값, 잘못되었으면 기본값과 오류 메시지.
fn load_settings() -> (Settings, Option<String>) {
    let Some(path) = settings_path() else {
        return (Settings::default(), None);
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => match Settings::parse(&text) {
            Ok(s) => (s, None),
            Err(e) => (
                Settings::default(),
                Some(format!("설정 오류(기본값 사용): {e}")),
            ),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => (Settings::default(), None),
        Err(e) => (
            Settings::default(),
            Some(format!("설정 파일을 읽지 못했습니다: {e}")),
        ),
    }
}

fn apply_settings(ctx: &egui::Context, settings: &Settings) {
    ctx.set_theme(match settings.theme {
        Theme::System => egui::ThemePreference::System,
        Theme::Dark => egui::ThemePreference::Dark,
        Theme::Light => egui::ThemePreference::Light,
    });
    crate::theme::apply(ctx);
    let size = settings.font_size;
    ctx.all_styles_mut(|style| {
        if let Some(font) = style.text_styles.get_mut(&egui::TextStyle::Monospace) {
            font.size = size;
        }
        // egui 0.37은 미끄러지는 동안 다시 스크롤을 청하면 목적지를 한 프레임 전 자리로 셈해 어긋난다.
        style.scroll_animation = egui::style::ScrollAnimation::none();
    });
}

/// 문서 경로를 바꾼다(이름 바꾸기, 다른 이름으로 저장). 언어 서버에서는 옛 경로를 닫고
/// 다음 동기화 때 새 경로로 다시 연다.
fn move_document(
    hub: &mut LspHub,
    languages: &ferrite_textmate::Registry,
    doc: &mut Document,
    path: PathBuf,
) {
    if let Some(lang) = doc.lang {
        hub.closed(&doc.path, lang);
    }
    doc.lsp = DocSync::default();
    doc.set_path(path);
    doc.set_extension(languages);
}

struct Document {
    path: PathBuf,
    buffer: Buffer,
    encoding: Encoding,
    line_ending: LineEnding,
    indent: Indent,
    /// 이 파일의 EditorConfig(들여쓰기·탭 폭·줄바꿈·끝 공백·마지막 줄바꿈).
    editorconfig: editorconfig::Properties,
    /// 마지막으로 열거나 저장한 시점의 버퍼 리비전.
    saved_revision: u64,
    /// 저장 인코딩·줄바꿈을 바꿨지만 아직 저장하지 않음.
    format_changed: bool,
    lang: Option<Lang>,
    /// 언어를 알고 파일이 크지 않을 때만 있다.
    syntax: Option<Syntax>,
    view: EditorState,
    /// 마지막으로 읽거나 쓴 디스크 내용의 해시. 자기 저장으로 생긴 변경 알림을 걸러낸다.
    disk_hash: u64,
    /// 저장하지 않은 변경이 있는데 디스크 파일이 밖에서 바뀌었다(사용자 선택 대기).
    external_change: bool,
    /// 고정한 탭. 앞쪽에 모이고 "다른 탭 모두 닫기"에서 닫지 않는다.
    pinned: bool,
    /// 언어 서버 동기화 상태와 진단.
    lsp: DocSync,
    /// git 인덱스 대비 줄 변경(거터 표시).
    git_marks: Vec<(usize, ferrite_core::git::LineChange)>,
    /// git_marks를 계산한 (버퍼 버전, 기준 내용 세대). 바뀌면 다시 계산한다.
    git_key: Option<(u64, u64)>,
    /// `.http` 파일이면 (센 버퍼 버전, 요청 줄). 거터에 ▶를 그린다.
    http_runs: Option<(u64, Vec<usize>)>,
    /// 이 문서에 해당하는 정적 분석(SARIF)·취약점 결과(에디터 물결선)와 그것을 만든
    /// (SARIF 세대, 취약점 세대, 버퍼 버전).
    analysis_problems: Vec<ferrite_lsp::problem::Problem>,
    analysis_key: Option<(u64, u64, u64)>,
    /// .ipynb면 노트북 보기(버퍼 위에 셀을 보인다).
    notebook: Option<crate::notebook_ui::NotebookView>,
    /// tree-sitter 언어가 없는 파일의 언어 확장(플러그인 폴더)과 그 TextMate 강조.
    ext: Option<std::sync::Arc<ferrite_textmate::Language>>,
    textmate: Option<ferrite_textmate::TextMateSyntax>,
    /// 언어 서버의 인레이 힌트와, 마지막으로 물은 (버퍼 판, 서버의 다시 묻기 수).
    inlay_hints: Option<editor_view::InlayHints>,
    inlay_key: Option<(u64, u64)>,
}

impl Document {
    fn open(path: PathBuf, default_indent: Indent) -> Result<Self, TextFileError> {
        let bytes = text_file::read(&path)?;
        let content = text_file::decode(&bytes)?;
        let lang = Lang::from_path(&path);
        let notebook = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("ipynb"))
            .then(crate::notebook_ui::NotebookView::default);
        let mut doc = Self {
            path,
            buffer: Buffer::new(""),
            encoding: content.encoding,
            line_ending: content.line_ending,
            indent: default_indent,
            editorconfig: Default::default(),
            saved_revision: 0,
            format_changed: false,
            lang,
            syntax: None,
            view: EditorState::default(),
            disk_hash: 0,
            external_change: false,
            pinned: false,
            lsp: DocSync::default(),
            git_marks: Vec::new(),
            git_key: None,
            http_runs: None,
            analysis_problems: Vec::new(),
            analysis_key: None,
            notebook,
            ext: None,
            textmate: None,
            inlay_hints: None,
            inlay_key: None,
        };
        doc.replace_content(&content, &bytes, default_indent);
        Ok(doc)
    }

    /// 디스크에서 읽은 내용으로 버퍼를 새로 만든다(처음 열 때, 다시 불러올 때). 커서 위치는 최대한 유지한다.
    fn replace_content(&mut self, content: &TextContent, bytes: &[u8], default_indent: Indent) {
        let head = self.buffer.selection().head;
        let mut buffer = Buffer::new(&content.text);
        buffer.move_to(head.min(buffer.len_chars()), false);
        buffer.continue_from(&self.buffer);
        // EditorConfig가 감지한 것보다 앞선다. 줄바꿈이 파일과 다르면 저장할 때 바꾼다.
        self.editorconfig = editorconfig::properties(&self.path);
        self.indent = self
            .editorconfig
            .indent(detect_indent(buffer.rope(), default_indent));
        self.syntax = self
            .lang
            .filter(|_| buffer.rope().len_bytes() <= MAX_SYNTAX_BYTES)
            .and_then(|l| Syntax::new(l).ok());
        buffer.set_track_syntax_edits(self.syntax.is_some());
        self.saved_revision = buffer.revision();
        self.buffer = buffer;
        self.encoding = content.encoding;
        self.line_ending = self.editorconfig.end_of_line.unwrap_or(content.line_ending);
        self.format_changed = false;
        self.disk_hash = text_file::content_hash(bytes);
        self.external_change = false;
        self.lsp.content_replaced();
        self.reset_textmate();
    }

    /// 언어 확장을 붙인다(tree-sitter 언어가 없는 파일만).
    fn set_extension(&mut self, languages: &ferrite_textmate::Registry) {
        self.ext = self
            .lang
            .is_none()
            .then(|| languages.language_for(&self.path))
            .flatten();
        self.reset_textmate();
    }

    /// 언어 확장의 강조를 처음부터 다시 만든다. 큰 파일은 tree-sitter처럼 강조하지 않는다.
    fn reset_textmate(&mut self) {
        self.textmate = self
            .ext
            .as_ref()
            .and_then(|e| e.grammar())
            .filter(|_| self.buffer.rope().len_bytes() <= MAX_SYNTAX_BYTES)
            .map(ferrite_textmate::TextMateSyntax::new);
        self.buffer
            .set_track_syntax_edits(self.syntax.is_some() || self.textmate.is_some());
    }

    fn reload(&mut self, default_indent: Indent) -> Result<(), TextFileError> {
        let bytes = text_file::read(&self.path)?;
        let content = text_file::decode(&bytes)?;
        self.replace_content(&content, &bytes, default_indent);
        Ok(())
    }

    /// 묻지 않고 저장해도 남의 것을 덮지 않는가: 밖에서 바뀌어 충돌 중이거나 고치는 사이 지워진 파일이 아니다.
    fn safe_to_write(&self) -> bool {
        !self.external_change && self.path.is_file()
    }

    fn save(&mut self) -> Result<(), TextFileError> {
        // EditorConfig의 끝 공백·마지막 줄바꿈을 버퍼에 고쳐 저장한다(실행 취소할 수 있다). 다른 이름으로
        // 저장했거나 .editorconfig가 바뀌었을 수 있어 다시 읽는다. 노트북은 Jupyter가 쓴 모양을 지킨다.
        self.editorconfig = editorconfig::properties(&self.path);
        if self.notebook.is_none() {
            let now = Instant::now();
            if self.editorconfig.trim_trailing_whitespace == Some(true) {
                self.buffer.trim_trailing_whitespace(now);
            }
            if let Some(wanted) = self.editorconfig.insert_final_newline {
                self.buffer.set_final_newline(wanted, now);
            }
        }
        let content = TextContent {
            text: self.buffer.text(),
            encoding: self.encoding,
            line_ending: self.line_ending,
        };
        let bytes = text_file::encode(&content)?;
        text_file::write_atomic(&self.path, &bytes)?;
        self.saved_revision = self.buffer.revision();
        self.format_changed = false;
        self.disk_hash = text_file::content_hash(&bytes);
        self.external_change = false;
        Ok(())
    }

    /// 디스크 파일이 바뀌었다는 알림을 처리하고, 사용자에게 알릴 내용을 돌려준다.
    /// 저장하지 않은 변경이 없으면 다시 불러오고, 있으면 충돌로 표시해 사용자가 고르게 한다.
    fn on_disk_changed(&mut self, default_indent: Indent) -> Option<String> {
        let name = self.name();
        let bytes = match text_file::read(&self.path) {
            Ok(bytes) => bytes,
            Err(TextFileError::Io(e)) if e.kind() == io::ErrorKind::NotFound => {
                return Some(format!(
                    "디스크에서 삭제되었습니다: {name} (저장하면 다시 만듭니다)"
                ));
            }
            Err(e) => return Some(format!("바뀐 파일을 읽지 못했습니다: {name}: {e}")),
        };
        let hash = text_file::content_hash(&bytes);
        if hash == self.disk_hash {
            return None;
        }
        if self.is_dirty() {
            self.disk_hash = hash;
            self.external_change = true;
            return Some(format!(
                "디스크의 {name}이(가) 바뀌었습니다. 저장하지 않은 변경과 충돌합니다"
            ));
        }
        match text_file::decode(&bytes) {
            Ok(content) => {
                self.replace_content(&content, &bytes, default_indent);
                Some(format!("디스크에서 다시 불러왔습니다: {name}"))
            }
            Err(e) => Some(format!("바뀐 파일을 읽지 못했습니다: {name}: {e}")),
        }
    }

    fn is_dirty(&self) -> bool {
        self.buffer.revision() != self.saved_revision || self.format_changed
    }

    fn name(&self) -> String {
        self.path.file_name().map_or_else(
            || self.path.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        )
    }

    fn title(&self) -> String {
        let name = self.name();
        if self.is_dirty() {
            format!("● {name}")
        } else {
            name
        }
    }

    /// 이름 바꾸기·다른 이름으로 저장 뒤 경로를 바꾼다. 확장자가 바뀌어 언어가 달라지면 구문 분석도 새로 한다.
    fn set_path(&mut self, path: PathBuf) {
        let lang = Lang::from_path(&path);
        if lang != self.lang {
            self.lang = lang;
            self.syntax = lang
                .filter(|_| self.buffer.rope().len_bytes() <= MAX_SYNTAX_BYTES)
                .and_then(|l| Syntax::new(l).ok());
            self.buffer.set_track_syntax_edits(self.syntax.is_some());
        }
        self.path = path;
    }
}

/// 저장하지 않은 변경 때문에 사용자 확인을 기다리는 닫기 요청.
enum PendingClose {
    Tab(usize),
    App,
}

enum CloseChoice {
    Save,
    Discard,
    Cancel,
}

/// 라이브러리·JDK 클래스로 간 정의 이동. 소스 내용을 기다리거나, 디컴파일한 글을 보이며 jdt.ls가 소스를 받기를 기다린다.
struct LibraryJump {
    /// 다시 물을 요청(정의·구현)과 그 매개변수. 소스가 오면 줄이 바뀌어 자리를 다시 물어야 한다.
    method: &'static str,
    params: Value,
    /// 정의를 물은 이름.
    name: String,
    uri: String,
    range: lsp_types::Range,
    step: LibraryStep,
    /// 이미 보인 디컴파일한 글.
    shown: Option<String>,
    /// 마지막에 물을 때 본 jdt.ls의 끝난 일 수와, 다시 물은 횟수.
    asked: (usize, u8),
}

enum LibraryStep {
    /// 자리를 다시 물었다(요청 번호).
    Definition(i64),
    /// 소스 내용을 물었다(요청 번호).
    Source(i64),
    /// 디컴파일한 글을 보이고 있다.
    Shown,
}

/// 몸통 없는 메서드 선언(`List<X> select(Y y);`)인지. 인터페이스·추상 메서드다.
fn is_bodiless_declaration(line: &str) -> bool {
    // 이름 앞에 반환 형이 있다. 부르는 자리(`list.add(x);`, `run(x);`, `return f(x);`, `new A();`)는 아니다.
    let Some((head, _)) = line.trim().split_once('(') else {
        return false;
    };
    let words: Vec<&str> = head.split_whitespace().collect();
    line.trim_end().ends_with(';')
        && words.len() >= 2
        && !head.contains(['.', '='])
        && !matches!(words[0], "return" | "new" | "throw")
}

/// 디컴파일한 클래스를 다시 묻는 횟수. 묻는 것이 또 일을 만들어도 되풀이하지 않게 한다.
const CLASS_ASKS: u8 = 10;

pub struct FerriteApp {
    tree: Option<FileTree>,
    docs: Vec<Document>,
    /// 보이는 문서. 에디터를 나눴으면 포커스가 있는 쪽의 것이다.
    active: Option<usize>,
    /// 나눈 에디터. 없으면 에디터가 하나다.
    split: Option<Split>,
    /// 오고 있는 정의 이동을 옆 에디터에 연다(`navigate_to`가 쓴다).
    beside: bool,
    /// 닫은 탭(파일, 커서 자리)을 닫은 차례로. 다시 열기는 뒤에서부터 꺼낸다.
    closed_tabs: Vec<(PathBuf, usize)>,
    /// 창을 그리는 도중에 앞으로 가져오게 한 창(그리는 동안 배치를 바꿀 수 없어 그린 뒤 가져온다).
    show_later: Option<Pane>,
    pending_close: Option<PendingClose>,
    name_prompt: Option<NamePrompt>,
    /// 휴지통으로 옮기기 전 확인을 기다리는 경로.
    confirm_delete: Option<PathBuf>,
    hub: LspHub,
    servers: ServerManager,
    /// egov CRUD 코드 생성 창.
    codegen: crate::codegen::CodegenWindow,
    /// egov 설정 파일 생성 창.
    config_gen: crate::config_gen::ConfigWindow,
    /// 새 egov 프로젝트 창.
    new_project: crate::new_project::NewProjectWindow,
    /// 공통컴포넌트 추가 창.
    commngt: crate::commngt_ui::CommngtWindow,
    /// DB 연결 창.
    db: crate::db_ui::DbWindow,
    sql: crate::sql_console::SqlConsole,
    schema: crate::schema_ui::SchemaBrowser,
    /// 스키마 브라우저가 맡긴 일. 배치를 바꾸므로 창 밖에서 처리한다.
    schema_action: Option<crate::schema_ui::Action>,
    /// 매퍼 SQL을 스키마와 맞춰 본 문서: 경로 → (문서 버전, 스키마 세대).
    mapper_checked: HashMap<PathBuf, (u64, u64)>,
    /// 창 배치. 그리는 동안에는 창들이 앱을 빌려 쓰므로 잠시 밖으로 꺼낸다(`ui`).
    layout: dock::Layout,
    /// 응답을 기다리는 언어 서버 요청.
    pending: std::collections::HashMap<(Lang, i64), (Pending, Retry)>,
    completion: Option<CompletionPopup>,
    actions: Option<ActionMenu>,
    hover: Option<HoverState>,
    references: Option<ReferenceList>,
    /// 문서마다 북마크한 줄(0부터). 열린 문서는 버퍼가 편집을 따라 옮기고, 닫거나 고칠 때 여기 적어 파일에 둔다.
    bookmarks: BTreeMap<PathBuf, Vec<usize>>,
    bookmarks_file: Option<PathBuf>,
    /// 프로젝트마다 열려 있던 탭을 두는 파일(다시 열면 되살린다).
    sessions_file: Option<PathBuf>,
    /// 최근 연 프로젝트 폴더(최근 것이 먼저)와 그 목록을 두는 파일.
    recent: Vec<PathBuf>,
    recent_file: Option<PathBuf>,
    /// 호출 계층 창의 트리.
    calls: Option<CallTree>,
    /// 사용자가 종료를 확정했으면 true. 이후의 창 닫기 요청은 막지 않는다.
    allow_close: bool,
    status: String,
    /// 줄 다루기 명령이 `status`에 띄운 안내와 그때의 문서·본문 판. 본문이 또 바뀌면(되돌리기 포함) 맞지 않는
    /// 말이 되므로 지운다.
    edit_notice: Option<(PathBuf, u64, String)>,
    find: Option<FindBar>,
    /// 파일로 이동(Ctrl+P).
    quick_open: crate::quick_open::QuickOpen,
    /// 파일에서 찾기(Ctrl+Shift+F) 패널.
    find_in_files: crate::find_in_files::FindInFiles,
    /// 통합 터미널(Ctrl+`) 패널.
    terminal: crate::terminal_ui::TerminalPanel,
    /// 실행 구성 고르기(Ctrl+F5).
    run: crate::picker::Picker<ferrite_core::run::RunConfig>,
    /// 디버그 구성 고르기(F5).
    debug_picker: crate::picker::Picker<ferrite_core::debug_config::DebugConfig>,
    debugger: crate::debug_ui::Debugger,
    /// 파일별 중단점(줄 순, 1부터). 디버그하지 않을 때도 둔다.
    breakpoints: std::collections::BTreeMap<PathBuf, Vec<ferrite_dap::Breakpoint>>,
    /// 조건을 고치고 있는 중단점(파일, 줄(1부터), 조건식).
    breakpoint_condition: Option<(PathBuf, usize, String)>,
    /// jdt.ls에 묻는 중인 java-debug 시작.
    java_debug: Option<JavaDebugPending>,
    /// jdt.ls에 소스를 물은 라이브러리 클래스(요청 번호, 주소).
    class_source: Option<(i64, String)>,
    /// 디컴파일한 클래스를 다시 물을 때 본 jdt.ls의 끝난 일 수와, 그 자리를 보인 뒤 다시 물은 횟수.
    class_asked: (usize, u8),
    library: Option<LibraryJump>,
    history: crate::nav_history::NavHistory,
    /// git 상태·소스 제어 창(Ctrl+Shift+G).
    git: crate::git_ui::GitPanel,
    /// 다음 프레임에 에디터로 키보드 포커스를 돌려준다(찾기 막대를 닫은 뒤 등).
    focus_editor: bool,
    /// 에디터에 포커스를 줄 때까지 더 물을 프레임 수. 대화 상자(줄로 가기 등)가 닫힌 바로 다음 프레임에는 egui가
    /// 그 밑의 위젯에 포커스를 주지 않아 한 번 물은 것이 사라진다.
    focus_retry: u8,
    settings: Settings,
    /// 인레이 힌트를 물으려고 마지막으로 본 (문서, (버퍼 판, 다시 묻기 수))와 그때. 고치는 동안은 기다린다.
    inlay_seen: Option<(InlayAsk, Instant)>,
    /// 지난 프레임의 활성 문서 경로. 자동 저장이 탭을 떠난 것을 알아챈다.
    auto_save_last: Option<PathBuf>,
    /// 본 파일들(최근 것이 먼저, `VISITED_MAX`개까지). 닫은 파일도 남는다.
    visited: Vec<PathBuf>,
    /// 설정 파일을 저장해 다음 프레임에 다시 적용해야 한다.
    settings_changed: bool,
    /// 자동 업데이트(새 판 확인, 받기, 닫을 때 설치).
    updater: crate::update_ui::Updater,
    /// WASM 플러그인(메뉴 명령, 플러그인 창).
    plugins: crate::plugin_ui::Plugins,
    /// 개요 창, 기호 찾기(Ctrl+T), 엔드포인트 창.
    outline: crate::symbols_ui::Outline,
    symbol_search: crate::symbols_ui::SymbolSearch,
    endpoints: crate::symbols_ui::Endpoints,
    /// HTTP 요청 파일 실행과 응답 창. 창을 다 그린 뒤에 할 요청 일.
    http: crate::http_ui::HttpPanel,
    http_task: Option<crate::http_ui::Task>,
    /// 테스트 창(테스트 명령 실행, 결과 트리).
    tests: crate::test_ui::TestPanel,
    /// 문제 창의 정적 분석(SARIF)과 의존성 취약점, 문제 창이 무엇을 보이는지.
    sarif: crate::sarif_ui::SarifPanel,
    vuln: crate::vuln_ui::VulnPanel,
    problems_view: ProblemsView,
    /// 단축키 배치(설정의 keymap·[keys]).
    keys: Keymap,
    /// 지난 프레임에 에디터가 키보드 포커스를 가졌는지(에디터 전용 단축키).
    editor_focused: bool,
    /// 단축키 목록 창과 그 찾기 글.
    keys_window: Option<String>,
    /// 저장 시 작업(`.ferrite/run.toml`의 `[[on_save]]`).
    on_save: crate::on_save::OnSave,
    /// AI 에이전트 연결(MCP 서버).
    mcp: crate::mcp_ui::McpPanel,
    /// 에이전트 창(ACP).
    agent: crate::agent_ui::AgentPanel,
    title_bar: crate::theme::TitleBar,
    /// jsconfig.json을 만들자고 할지 본 문서와 그 결과(웹 프로젝트 폴더, 그 화면 폴더). 문서가 바뀌면 다시 본다.
    jsconfig: Option<(PathBuf, Option<(PathBuf, &'static str)>)>,
    /// jsconfig.json 제안을 닫은 프로젝트 루트(앱이 켜진 동안).
    jsconfig_dismissed: std::collections::HashSet<PathBuf>,
    /// 감시를 시작하지 못한 환경(권한 등)에서는 없다. 그래도 편집은 된다.
    watcher: Option<FsWatcher>,
    /// 감시 스레드가 막힌 것을 상태 표시줄에 알렸는지(한 번만 알린다).
    watch_stuck_noted: bool,
}

impl FerriteApp {
    /// `start`는 명령줄로 받은 시작 경로. 폴더면 프로젝트로, 파일이면 상위 폴더를 프로젝트로 열고 파일을 연다.
    pub fn new(cc: &eframe::CreationContext<'_>, start: Option<PathBuf>) -> Self {
        crate::fonts::install_korean_font(&cc.egui_ctx);
        if let Some(dir) = jdbc_dir() {
            ferrite_db::jdbc::set_home(dir);
        }
        let (settings, settings_error) = load_settings();
        apply_settings(&cc.egui_ctx, &settings);
        let keys = Keymap::new(settings.keymap, &settings.keys);
        let start = start.map(|p| real_path(&p));
        let file = start.as_ref().filter(|p| p.is_file()).cloned();
        let project = match &file {
            Some(f) => f.parent().map(PathBuf::from),
            None => start,
        };
        let (tree, status) = match project {
            Some(dir) if dir.is_dir() => (
                Some(FileTree::new(dir.clone())),
                format!("프로젝트: {}", dir.display()),
            ),
            Some(path) => (None, format!("열 수 없는 경로입니다: {}", path.display())),
            None => (
                None,
                // Context::format_shortcut은 macOS에서 ⌘ 기호를 그릴 수 있는지 글꼴로 확인하는데, 첫 프레임 전에는
                // 글꼴이 없어 패닉한다. 그래서 기호 대신 이름(Cmd·Ctrl)으로 직접 만든다.
                match keys.keys(Command::OpenFolder).next() {
                    Some(shortcut) => format!(
                        "폴더를 열어 시작하세요 ({})",
                        shortcut.format(&egui::ModifierNames::NAMES, cfg!(target_os = "macos"))
                    ),
                    None => "폴더를 열어 시작하세요".to_owned(),
                },
            ),
        };
        let settings_failed = settings_error.is_some();
        let mcp_start = settings.mcp_server.then_some(settings.mcp_port);
        let mut app = Self {
            tree,
            docs: Vec::new(),
            active: None,
            split: None,
            beside: false,
            closed_tabs: Vec::new(),
            show_later: None,
            pending_close: None,
            allow_close: false,
            edit_notice: None,
            status: settings_error
                .or_else(|| keys_error(&keys))
                .unwrap_or(status),
            find: None,
            quick_open: Default::default(),
            find_in_files: Default::default(),
            terminal: Default::default(),
            run: crate::picker::Picker::new("실행", ferrite_core::run::CUSTOM_FILE),
            debug_picker: crate::picker::Picker::new(
                "디버그",
                ferrite_core::debug_config::CUSTOM_FILE,
            ),
            debugger: Default::default(),
            breakpoints: Default::default(),
            breakpoint_condition: None,
            java_debug: None,
            class_source: None,
            class_asked: (0, 0),
            library: None,
            history: Default::default(),
            git: Default::default(),
            focus_editor: false,
            focus_retry: 0,
            settings,
            auto_save_last: None,
            visited: Vec::new(),
            inlay_seen: None,
            settings_changed: false,
            updater: Default::default(),
            plugins: crate::plugin_ui::Plugins::load(crate::plugin_ui::plugins_dir()),
            outline: Default::default(),
            symbol_search: Default::default(),
            endpoints: Default::default(),
            http: Default::default(),
            http_task: None,
            tests: Default::default(),
            sarif: Default::default(),
            vuln: crate::vuln_ui::VulnPanel::new(osv_dir()),
            problems_view: ProblemsView::File,
            keys,
            editor_focused: false,
            keys_window: None,
            on_save: crate::on_save::OnSave::new(&cc.egui_ctx),
            mcp: crate::mcp_ui::McpPanel::new(mcp_token_path()),
            agent: Default::default(),
            title_bar: Default::default(),
            jsconfig: None,
            jsconfig_dismissed: Default::default(),
            watcher: FsWatcher::new(cc.egui_ctx.clone()).ok(),
            watch_stuck_noted: false,
            name_prompt: None,
            confirm_delete: None,
            hub: LspHub::new(cc.egui_ctx.clone(), servers_root()),
            servers: ServerManager::new(servers_root()),
            codegen: Default::default(),
            config_gen: Default::default(),
            new_project: crate::new_project::NewProjectWindow::new(templates_root()),
            commngt: crate::commngt_ui::CommngtWindow::new(templates_dir()),
            db: crate::db_ui::DbWindow::new(connections_path(), secret_store())
                .with_driver_dirs(maven_repository(), jdbc_dir().map(|d| d.join("drivers"))),
            sql: Default::default(),
            schema: Default::default(),
            schema_action: None,
            mapper_checked: HashMap::new(),
            layout: dock::load(layout_path().as_deref()),
            pending: std::collections::HashMap::new(),
            completion: None,
            actions: None,
            hover: None,
            references: None,
            bookmarks: bookmarks_path()
                .and_then(|p| read_bookmarks(&p))
                .unwrap_or_default(),
            bookmarks_file: bookmarks_path(),
            sessions_file: sessions_path(),
            recent: recent_path()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_default(),
            recent_file: recent_path(),
            calls: None,
        };
        let root = app.tree.as_ref().map(|t| t.root().to_path_buf());
        app.git.set_root(root.as_deref());
        let outdated = app.servers.outdated();
        // 설정 오류 안내가 더 급하므로 그때는 덮어쓰지 않는다.
        if !outdated.is_empty() && !settings_failed {
            app.status = format!(
                "언어 서버 업데이트 있음: {} (도구 > 언어 서버)",
                outdated.join(", ")
            );
        }
        match file {
            Some(file) => app.open_file(file),
            // 폴더로 켜면 그 프로젝트에서 열려 있던 탭을 되살린다.
            None => app.restore_session(),
        }
        app.remember_folder();
        if let Some(port) = mcp_start
            && let Err(e) = app.mcp.start(port)
        {
            app.status = format!("AI 에이전트 연결(MCP)을 켜지 못했습니다: {e}");
        }
        // 테스트는 밖에 묻지 않는다.
        if !cfg!(test) {
            crate::update_ui::clean_downloads();
        }
        if app.settings.update_check && !cfg!(test) {
            app.updater
                .check(&update_url(&app.settings), false, &cc.egui_ctx);
        }
        app
    }

    /// 대화상자가 떠 있으면 단축키로 문서 목록이 바뀌지 않게 막는다.
    fn modal_open(&self) -> bool {
        self.pending_close.is_some() || self.name_prompt.is_some() || self.confirm_delete.is_some()
    }

    fn handle_tree_action(&mut self, action: TreeAction) {
        let prompt = |target, name: String| {
            Some(NamePrompt {
                target,
                name,
                error: None,
                focus: true,
            })
        };
        match action {
            TreeAction::Open(path) => self.open_file(path),
            TreeAction::NewFile(dir) => {
                self.name_prompt = prompt(NameTarget::NewFile(dir), String::new())
            }
            TreeAction::NewFolder(dir) => {
                self.name_prompt = prompt(NameTarget::NewFolder(dir), String::new());
            }
            TreeAction::Rename(path) => {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.name_prompt = prompt(NameTarget::Rename(path), name);
            }
            TreeAction::Delete(path) => self.confirm_delete = Some(path),
        }
    }

    /// 트리의 폴더 목록 캐시를 버려 바로 다시 읽게 한다(감시 알림보다 먼저 반영).
    fn invalidate_tree(&mut self, dir: Option<&Path>) {
        if let (Some(tree), Some(dir)) = (&mut self.tree, dir) {
            tree.invalidate(dir);
        }
    }

    fn name_prompt_dialog(&mut self, ctx: &egui::Context) {
        let Some(prompt) = &mut self.name_prompt else {
            return;
        };
        let title = match prompt.target {
            NameTarget::NewFile(_) => "새 파일",
            NameTarget::NewFolder(_) => "새 폴더",
            NameTarget::Rename(_) => "이름 바꾸기",
            NameTarget::Symbol { .. } => "기호 이름 바꾸기 (모든 사용처)",
            NameTarget::Line { .. } => "줄로 가기",
        };
        let label = match prompt.target {
            NameTarget::Line { lines } => format!("줄 번호 (1~{lines})"),
            _ => "이름".to_owned(),
        };
        let (mut submit, mut cancel) = (false, false);
        let modal = egui::Modal::new(egui::Id::unique("name_prompt")).show(ctx, |ui| {
            ui.heading(title);
            let label = ui.label(label);
            let mut field = egui::TextEdit::singleline(&mut prompt.name)
                .desired_width(320.0)
                .show(ui);
            if std::mem::take(&mut prompt.focus) {
                field.response.request_focus();
                // 처음 열면 원래 이름을 골라 두어 바로 치면 바뀐다. 파일은 확장자를 뺀다. 틀려서 돌아왔으면 친 것을 둔다.
                if prompt.error.is_none() {
                    let dot = match prompt.target {
                        NameTarget::Rename(_) => prompt.name.rfind('.').filter(|&dot| dot > 0),
                        _ => None,
                    };
                    let picked = &prompt.name[..dot.unwrap_or(prompt.name.len())];
                    let range = egui::text::CCursorRange::select_all_str(picked);
                    field.state.cursor.set_char_range(Some(range));
                    field.state.store(ui.ctx(), field.response.id);
                }
            }
            let field = field.response.response.labelled_by(label.id);
            submit = field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            if let Some(e) = &prompt.error {
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
            ui.horizontal(|ui| {
                submit |= ui.button("확인").clicked();
                cancel = ui.button("취소").clicked();
            });
        });
        if cancel || (modal.should_close() && !submit) {
            self.name_prompt = None;
            return;
        }
        if !submit {
            return;
        }
        let name = prompt.name.trim_end_matches(['\r', '\n']).to_owned();
        if let NameTarget::Line { lines } = prompt.target {
            match name.trim().parse::<usize>() {
                Ok(line) if (1..=lines).contains(&line) => {
                    self.name_prompt = None;
                    if let Some(i) = self.active {
                        let doc = &mut self.docs[i];
                        let pos = doc.buffer.line_col_to_pos(line - 1, 0);
                        doc.buffer.move_to(pos, false);
                        doc.view.reveal_cursor();
                        self.focus_editor = true;
                    }
                }
                _ => {
                    prompt.error = Some(format!("1~{lines} 사이의 줄 번호를 입력하세요"));
                    prompt.focus = true;
                }
            }
            return;
        }
        // 기호 이름 바꾸기는 파일 작업이 아니라 언어 서버에 맡긴다(결과는 응답에서 적용).
        if let NameTarget::Symbol { pos } = prompt.target {
            if name.trim().is_empty() {
                prompt.error = Some("이름을 입력하세요".into());
                prompt.focus = true;
                return;
            }
            self.name_prompt = None;
            self.lsp_request(LspRequest::Rename(name), pos);
            return;
        }
        let result = match &prompt.target {
            NameTarget::Symbol { .. } | NameTarget::Line { .. } => return,
            NameTarget::NewFile(dir) => fs_ops::create_file(dir, &name).map(|p| (None, p)),
            NameTarget::NewFolder(dir) => fs_ops::create_dir(dir, &name).map(|p| (None, p)),
            NameTarget::Rename(old) => fs_ops::rename(old, &name).map(|p| (Some(old.clone()), p)),
        };
        let (renamed_from, path) = match result {
            Ok(done) => done,
            Err(e) => {
                prompt.error = Some(e);
                prompt.focus = true;
                return;
            }
        };
        let is_new_file = matches!(prompt.target, NameTarget::NewFile(_));
        self.name_prompt = None;
        self.invalidate_tree(path.parent());
        if let Some(old) = renamed_from {
            // 열린 문서(폴더 이름을 바꿨으면 그 안의 문서들)의 경로도 새 이름으로 옮긴다.
            for doc in &mut self.docs {
                if let Ok(rest) = doc.path.strip_prefix(&old) {
                    let moved = if rest.as_os_str().is_empty() {
                        path.clone()
                    } else {
                        path.join(rest)
                    };
                    move_document(&mut self.hub, self.plugins.languages(), doc, moved);
                }
            }
            self.status = format!("이름을 바꿨습니다: {}", path.display());
        } else if is_new_file {
            self.open_file(path);
        } else {
            self.status = format!("폴더를 만들었습니다: {}", path.display());
        }
    }

    fn delete_dialog(&mut self, ctx: &egui::Context) {
        let Some(path) = &self.confirm_delete else {
            return;
        };
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let what = if path.is_dir() {
            format!("'{name}' 폴더와 그 안의 모든 항목을")
        } else {
            format!("'{name}'을(를)")
        };
        let (mut confirm, mut cancel) = (false, false);
        let modal = egui::Modal::new(egui::Id::unique("confirm_delete")).show(ctx, |ui| {
            ui.heading("휴지통으로 삭제");
            ui.label(format!(
                "{what} 휴지통으로 옮길까요? 휴지통에서 되살릴 수 있습니다."
            ));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                confirm = ui.button("휴지통으로 이동").clicked();
                cancel = ui.button("취소").clicked();
            });
        });
        if cancel || (modal.should_close() && !confirm) {
            self.confirm_delete = None;
            return;
        }
        if !confirm {
            return;
        }
        let Some(path) = self.confirm_delete.take() else {
            return;
        };
        if let Err(e) = fs_ops::move_to_trash(&path) {
            self.status = e;
            return;
        }
        self.invalidate_tree(path.parent());
        // 지운 항목의 탭은 닫는다. 저장하지 않은 변경이 있는 탭은 내용을 잃지 않도록 남긴다.
        let mut kept = 0;
        for i in (0..self.docs.len()).rev() {
            if self.docs[i].path.starts_with(&path) {
                if self.docs[i].is_dirty() {
                    kept += 1;
                } else {
                    self.close_tab(i);
                }
            }
        }
        self.status = if kept > 0 {
            format!("휴지통으로 옮겼습니다: {name} (저장하지 않은 탭 {kept}개는 열어 둠)")
        } else {
            format!("휴지통으로 옮겼습니다: {name}")
        };
    }

    /// 저장 위치를 고르게 해 빈 파일을 만들고 연다. 이미 있는 파일을 고르면 덮어쓰지 않고 연다.
    fn new_file_dialog(&mut self) {
        let mut dialog = rfd::FileDialog::new().set_title("새 파일");
        if let Some(tree) = &self.tree {
            dialog = dialog.set_directory(tree.root());
        }
        let Some(path) = dialog.save_file() else {
            return;
        };
        if !path.exists() {
            let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
                return;
            };
            if let Err(e) = fs_ops::create_file(dir, &name.to_string_lossy()) {
                self.status = e;
                return;
            }
            self.invalidate_tree(Some(dir));
        }
        self.open_file(path);
    }

    fn save_as_dialog(&mut self, index: usize) {
        let doc = &self.docs[index];
        let mut dialog = rfd::FileDialog::new()
            .set_title("다른 이름으로 저장")
            .set_file_name(doc.name());
        if let Some(dir) = doc.path.parent() {
            dialog = dialog.set_directory(dir);
        }
        let Some(target) = dialog.save_file() else {
            return;
        };
        let target = real_path(&target);
        if self
            .docs
            .iter()
            .enumerate()
            .any(|(i, d)| i != index && d.path == target)
        {
            self.status = format!("다른 탭에 이미 열려 있는 파일입니다: {}", target.display());
            return;
        }
        let doc = &mut self.docs[index];
        let old = std::mem::replace(&mut doc.path, target.clone());
        match doc.save() {
            Ok(()) => {
                // 이제 파일이 있으니 실제 경로로 확정하고 언어도 다시 고른다.
                move_document(
                    &mut self.hub,
                    self.plugins.languages(),
                    doc,
                    real_path(&target),
                );
                self.invalidate_tree(target.parent());
                self.status = format!("저장됨: {}", target.display());
            }
            Err(e) => {
                doc.path = old;
                self.status = format!("저장 실패: {}: {e}", target.display());
            }
        }
    }

    /// 설정 파일이 없으면 템플릿으로 만들고 에디터로 연다.
    fn open_settings(&mut self) {
        let Some(path) = settings_path() else {
            self.status = "이 OS에서는 설정 폴더를 찾을 수 없습니다".into();
            return;
        };
        if !path.exists() {
            let created = path
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| text_file::write_atomic(&path, settings::TEMPLATE.as_bytes()));
            if let Err(e) = created {
                self.status = format!("설정 파일을 만들지 못했습니다: {e}");
                return;
            }
        }
        self.open_file(path);
    }

    /// 감시 알림을 처리하고 감시 목록을 지금 열린 문서·펼친 폴더에 맞춘다.
    fn process_fs_events(&mut self) {
        // 감시 스레드가 막히면 앱이 굳는 대신 바뀜을 놓칠 수 있다. 처음 알게 될 때 한 번 알린다.
        if !self.watch_stuck_noted
            && (self.watcher.as_ref().is_some_and(FsWatcher::stuck) || self.hub.disk_stuck())
        {
            self.watch_stuck_noted = true;
            self.status = WATCH_STUCK.to_owned();
        }
        let Some(watcher) = &mut self.watcher else {
            return;
        };
        let changed = watcher.changed_paths();
        if let Some(tree) = &mut self.tree {
            tree.changed(&changed);
        }
        let default_indent = self.settings.default_indent();
        for doc in self.docs.iter_mut().filter(|d| changed.contains(&d.path)) {
            if let Some(message) = doc.on_disk_changed(default_indent) {
                self.status = message;
            }
        }
        let mut dirs: HashSet<PathBuf> = self
            .docs
            .iter()
            .filter_map(|d| d.path.parent().map(Path::to_path_buf))
            .collect();
        if let Some(tree) = &self.tree {
            dirs.extend(tree.loaded_dirs().cloned());
        }
        watcher.sync(dirs);
    }

    fn open_folder_dialog(&mut self) {
        if let Some(dir) = rfd::FileDialog::new().pick_folder() {
            self.open_folder(&dir);
        }
    }

    fn open_folder(&mut self, dir: &Path) {
        let dir = real_path(dir);
        // 떠나는 프로젝트의 탭을 적어 두고, 여는 프로젝트의 탭을 되살린다.
        self.save_session();
        self.status = format!("프로젝트: {}", dir.display());
        self.git.set_root(Some(&dir));
        self.tree = Some(FileTree::new(dir));
        self.restore_session();
        self.remember_folder();
    }

    /// 지금 프로젝트 폴더를 최근 폴더 목록의 맨 앞에 둔다.
    fn remember_folder(&mut self) {
        let Some(root) = self.tree.as_ref().map(|t| t.root().to_path_buf()) else {
            return;
        };
        self.recent.retain(|p| *p != root);
        self.recent.insert(0, root);
        self.recent.truncate(RECENT_MAX);
        self.write_recent();
    }

    fn write_recent(&mut self) {
        let Some(file) = &self.recent_file else {
            return;
        };
        let written = serde_json::to_vec_pretty(&self.recent)
            .map_err(|e| e.to_string())
            .and_then(|json| {
                file.parent()
                    .map_or(Ok(()), std::fs::create_dir_all)
                    .and_then(|()| text_file::write_atomic(file, &json))
                    .map_err(|e| e.to_string())
            });
        if let Err(e) = written {
            self.status = format!("최근 폴더를 적지 못했습니다({}): {e}", file.display());
        }
    }

    /// 최근 폴더 목록에서 고른 폴더를 연다. 없어진 폴더는 목록에서 뺀다.
    fn open_recent(&mut self, dir: PathBuf) {
        if dir.is_dir() {
            self.open_folder(&dir);
        } else {
            self.recent.retain(|p| *p != dir);
            self.write_recent();
            self.status = format!("폴더가 없어 최근 목록에서 뺐습니다: {}", dir.display());
        }
    }

    /// 지금 프로젝트에서 열려 있는 탭(커서 자리, 고른 탭)을 적어 둔다. 디버거가 담아 둔 라이브러리 소스는
    /// 끌 때 지워지므로 뺀다.
    fn save_session(&mut self) {
        let (Some(file), Some(root)) = (&self.sessions_file, self.tree.as_ref().map(|t| t.root()))
        else {
            return;
        };
        let kept: Vec<usize> = (0..self.docs.len())
            .filter(|&i| !self.debugger.is_stored(&self.docs[i].path))
            .collect();
        let at = |shown: Option<usize>| kept.iter().position(|&i| Some(i) == shown);
        let split = self.split.as_ref();
        let session = Session {
            files: kept
                .iter()
                .map(|&i| {
                    (
                        self.docs[i].path.clone(),
                        self.docs[i].buffer.selection().head,
                    )
                })
                .collect(),
            active: at(self.active),
            pinned: (0..kept.len())
                .filter(|&n| self.docs[kept[n]].pinned)
                .collect(),
            split: split.and_then(|s| Some((at(s.other)?, s.right))),
        };
        let mut sessions = read_sessions(file);
        sessions.insert(root.to_path_buf(), session);
        let written = serde_json::to_vec_pretty(&sessions)
            .map_err(|e| e.to_string())
            .and_then(|json| {
                file.parent()
                    .map_or(Ok(()), std::fs::create_dir_all)
                    .and_then(|()| text_file::write_atomic(file, &json))
                    .map_err(|e| e.to_string())
            });
        if let Err(e) = written {
            self.status = format!("열린 탭을 적지 못했습니다({}): {e}", file.display());
        }
    }

    /// 지금 프로젝트에서 열려 있던 탭을 커서 자리, 고정, 나눈 상태까지 되살린다. 지워진 파일은 건너뛴다.
    fn restore_session(&mut self) {
        let (Some(file), Some(root)) = (&self.sessions_file, self.tree.as_ref().map(|t| t.root()))
        else {
            return;
        };
        let Some(session) = read_sessions(file).remove(root) else {
            return;
        };
        // 적힌 번호 → 연 문서의 경로. 고정하면 탭의 자리가 밀리므로 번호로 기억하지 않는다.
        let mut opened = BTreeMap::new();
        for (n, (path, pos)) in session.files.into_iter().enumerate() {
            if !path.is_file() {
                continue;
            }
            let path = real_path(&path);
            self.open_file(path.clone());
            let Some(i) = self.active.filter(|&i| self.docs[i].path == path) else {
                continue;
            };
            self.docs[i].buffer.set_selection(Selection::caret(pos));
            self.docs[i].view.reveal_cursor();
            if session.pinned.contains(&n) && !self.docs[i].pinned {
                self.toggle_pin(i);
            }
            opened.insert(n, path);
        }
        let tab = |docs: &[Document], n: usize| {
            let path = opened.get(&n)?;
            docs.iter().position(|d| d.path == *path)
        };
        if let Some(i) = session.active.and_then(|n| tab(&self.docs, n)) {
            self.active = Some(i);
        }
        if let Some((other, right)) = session.split
            && let Some(other) = tab(&self.docs, other)
        {
            if self.split.is_none() {
                self.toggle_split();
            }
            if let Some(split) = &mut self.split {
                split.other = Some(other);
                split.right = right;
            }
        }
    }

    /// 터미널이나 디버그 출력에 찍힌 소스 자리를 연다. 없으면 상태 표시줄에 알린다.
    fn open_console_link(&mut self, frame: &Frame, dir: &Path) {
        let path = match &self.tree {
            Some(tree) => test_report::resolve(tree.root(), dir, frame),
            // 연 프로젝트가 없으면 어디서 찾을지 모른다(홈 폴더를 다 뒤지지 않는다).
            None => Some(dir.join(&frame.file)).filter(|path| path.is_file()),
        };
        match path {
            Some(path) => {
                // 앞에서 누른 것을 못 찾았다는 안내가 남지 않게 한다.
                self.status.clear();
                self.on_debug_notice(crate::debug_ui::DebugNotice::Reveal(
                    real_path(&path),
                    frame.line.saturating_sub(1) as usize,
                ));
                self.focus_editor = true;
            }
            None => self.status = format!("프로젝트에서 {}을(를) 찾지 못했습니다", frame.file),
        }
    }

    fn open_file(&mut self, path: PathBuf) {
        // 링크로 연 파일과 실제 파일을 같은 문서로 보고, 감시 알림 경로와도 맞춘다.
        let path = real_path(&path);
        if let Some(i) = self.docs.iter().position(|d| d.path == path) {
            self.active = Some(i);
            return;
        }
        match Document::open(path.clone(), self.settings.default_indent()) {
            Ok(mut doc) => {
                doc.set_extension(self.plugins.languages());
                // 디버거가 담아 둔 클래스 소스는 프로젝트의 것이 아니라 jdt.ls가 오류만 잔뜩 알린다.
                doc.lsp.detached = doc.lang == Some(Lang::Java) && self.debugger.is_stored(&path);
                if let Some(lines) = self.bookmarks.get(&path) {
                    doc.buffer.set_marked_lines(lines);
                }
                self.docs.push(doc);
                self.active = Some(self.docs.len() - 1);
                // 거터 변경 표시의 기준(인덱스 내용)을 바로 읽는다.
                self.git.request_refresh();
            }
            Err(e) => self.status = format!("열기 실패: {}: {e}", path.display()),
        }
    }

    /// 설정 `auto_save`가 켜져 있으면 창이 포커스를 잃을 때 고친 파일을 모두, 다른 탭으로 옮길 때 떠난
    /// 파일을 저장한다. 밖에서 바뀌어 충돌한 파일은 덮어쓰지 않고, 확인 대화 상자가 떠 있으면 기다린다.
    fn auto_save(&mut self, ctx: &egui::Context) {
        let now = self
            .active
            .and_then(|i| self.docs.get(i))
            .map(|d| d.path.clone());
        let left = std::mem::replace(&mut self.auto_save_last, now.clone())
            .filter(|p| Some(p) != now.as_ref());
        if !self.settings.auto_save || self.modal_open() {
            return;
        }
        let blurred = ctx.input(|i| i.events.contains(&egui::Event::WindowFocused(false)));
        let targets: Vec<usize> = (0..self.docs.len())
            .filter(|&i| {
                let doc = &self.docs[i];
                doc.is_dirty()
                    && doc.safe_to_write()
                    && (blurred || left.as_ref() == Some(&doc.path))
            })
            .collect();
        for i in targets {
            self.save(i);
        }
    }

    /// 고친 파일을 모두 저장한다. 밖에서 바뀌거나 지워진 파일은 남기고 알린다(하나씩 저장하면 덮는다).
    fn save_all(&mut self) {
        let (targets, skipped): (Vec<usize>, Vec<usize>) = (0..self.docs.len())
            .filter(|&i| self.docs[i].is_dirty())
            .partition(|&i| self.docs[i].safe_to_write());
        let mut saved = 0;
        let mut notes = Vec::new();
        for i in targets {
            match self.save(i) {
                true => saved += 1,
                false => notes.push(self.status.clone()),
            }
        }
        let (changed, removed): (Vec<&Document>, Vec<&Document>) = skipped
            .iter()
            .map(|&i| &self.docs[i])
            .partition(|doc| doc.path.is_file());
        for (docs, why) in [
            (changed, "밖에서 바뀌어 남긴 파일"),
            (removed, "지워져 남긴 파일(하나씩 저장하면 다시 만듭니다)"),
        ] {
            if !docs.is_empty() {
                let names: Vec<String> = docs.iter().map(|doc| doc.name()).collect();
                notes.push(format!("{why}: {}", names.join(", ")));
            }
        }
        if saved > 0 {
            notes.insert(0, format!("파일 {saved}개를 저장했습니다"));
        }
        self.status = match notes.is_empty() {
            true => "저장할 파일이 없습니다".into(),
            false => notes.join(" · "),
        };
    }

    /// 저장 성공 여부를 돌려준다. 실패 사유는 상태바에 표시한다.
    fn save(&mut self, index: usize) -> bool {
        let doc = &mut self.docs[index];
        match doc.save() {
            Ok(()) => {
                if let Some(lang) = doc.lang {
                    self.hub.saved(&doc.path, lang, &doc.buffer, &mut doc.lsp);
                }
                self.status = format!("저장됨: {}", doc.path.display());
                if let Some(root) = self.tree.as_ref().map(|t| t.root())
                    && let Some(started) = self.on_save.saved(root, &doc.path)
                {
                    self.status = format!("{} · {started}", self.status);
                }
                self.git.request_refresh();
                if settings_path().is_some_and(|p| real_path(&p) == doc.path) {
                    self.settings_changed = true;
                }
                if doc.path.file_name().is_some_and(|n| n == ".editorconfig") {
                    for doc in &mut self.docs {
                        doc.editorconfig = editorconfig::properties(&doc.path);
                        doc.indent = doc.editorconfig.indent(doc.indent);
                        if let Some(eol) = doc.editorconfig.end_of_line {
                            doc.line_ending = eol;
                        }
                    }
                    self.status = "EditorConfig를 열린 파일에 다시 적용했습니다".into();
                }
                true
            }
            Err(e) => {
                self.status = format!("저장 실패: {}: {e}", doc.path.display());
                false
            }
        }
    }

    /// 프로젝트 트리를 그 파일까지 펼쳐 고르고 프로젝트 창을 앞으로 가져온다(창을 다 그린 뒤).
    fn reveal_in_tree(&mut self, path: &Path) {
        if let Some(tree) = &mut self.tree {
            tree.reveal(path);
            self.show_later = Some(Pane::Project);
        }
    }

    /// 탭을 고정하면 고정한 탭들의 끝으로, 풀면 고정한 탭들 바로 뒤로 옮긴다.
    fn toggle_pin(&mut self, i: usize) {
        let pinned = self.docs.iter().filter(|d| d.pinned).count();
        let doc = &mut self.docs[i];
        doc.pinned = !doc.pinned;
        let to = match doc.pinned {
            true => pinned,
            false => pinned - 1,
        };
        self.move_tab(i, to);
    }

    /// 탭의 자리를 옮긴다. 양쪽 에디터가 보이던 문서는 그대로 보인다.
    fn move_tab(&mut self, from: usize, to: usize) {
        if from == to || from >= self.docs.len() || to >= self.docs.len() {
            return;
        }
        let doc = self.docs.remove(from);
        self.docs.insert(to, doc);
        let after = |x: usize| match x {
            _ if x == from => to,
            _ if from < x && x <= to => x - 1,
            _ if to <= x && x < from => x + 1,
            _ => x,
        };
        self.active = self.active.map(after);
        if let Some(split) = &mut self.split {
            split.other = split.other.map(after);
        }
    }

    /// 다음(앞) 탭으로 간다. 끝에서는 반대쪽 끝으로 돈다. 나눠 있으면 포커스가 있는 쪽의 탭이다.
    fn cycle_tab(&mut self, forward: bool) {
        let (Some(a), n) = (self.active, self.docs.len()) else {
            return;
        };
        self.active = Some(match forward {
            true => (a + 1) % n,
            false => (a + n - 1) % n,
        });
        self.focus_editor = true;
    }

    /// 마지막에 닫은 탭을 그 커서 자리로 다시 연다. 지워진 파일은 건너뛴다.
    fn reopen_tab(&mut self) {
        while let Some((path, pos)) = self.closed_tabs.pop() {
            if !path.is_file() {
                continue;
            }
            self.open_file(path.clone());
            if let Some(i) = self.active.filter(|&i| self.docs[i].path == path) {
                let doc = &mut self.docs[i];
                doc.buffer.set_selection(Selection::caret(pos));
                doc.view.reveal_cursor();
                self.focus_editor = true;
            }
            return;
        }
        self.status = "다시 열 탭이 없습니다".into();
    }

    /// `keep` 말고 다른 탭을 모두 닫는다. 저장하지 않은 탭은 묻지 않고 남긴다.
    fn close_others(&mut self, keep: usize) {
        let mut kept = 0;
        // 뒤에서부터 닫아 앞 탭의 번호가 그대로다.
        for i in (0..self.docs.len()).rev().filter(|&i| i != keep) {
            if self.docs[i].pinned {
                continue;
            }
            if self.docs[i].is_dirty() {
                kept += 1;
            } else {
                self.close_tab(i);
            }
        }
        if kept > 0 {
            self.status = format!("저장하지 않은 탭 {kept}개는 닫지 않았습니다");
        }
    }

    fn request_close_tab(&mut self, index: usize) {
        if self.docs[index].is_dirty() {
            self.pending_close = Some(PendingClose::Tab(index));
        } else {
            self.close_tab(index);
        }
    }

    /// 북마크 켜고 끄기, 다음·이전 북마크로 가기(지금 문서 안, 끝에 닿으면 반대쪽 끝부터).
    fn bookmark_command(&mut self, command: Command) {
        let Some(i) = self.active else {
            return;
        };
        let doc = &mut self.docs[i];
        let line = doc.buffer.pos_to_line_col(doc.buffer.selection().head).0;
        if command == Command::ToggleBookmark {
            let on = doc.buffer.toggle_mark(line);
            self.status = format!(
                "{}번째 줄 북마크를 {}",
                line + 1,
                if on {
                    "달았습니다"
                } else {
                    "뗐습니다"
                }
            );
            self.save_bookmarks(i);
            return;
        }
        match doc.buffer.next_mark(line, command == Command::NextBookmark) {
            Some(target) => {
                let pos = doc.buffer.line_start(target);
                doc.buffer.move_to(pos, false);
                doc.view.reveal_cursor();
                self.focus_editor = true;
            }
            None => self.status = "이 파일에 북마크가 없습니다".into(),
        }
    }

    /// 열린 문서의 북마크를 적고 파일에 쓴다.
    fn save_bookmarks(&mut self, index: usize) {
        let doc = &self.docs[index];
        // 그사이 다른 창이 적은 것 위에 이 문서의 것만 고쳐 쓴다.
        if let Some(saved) = self.bookmarks_file.as_deref().and_then(read_bookmarks) {
            self.bookmarks = saved;
        }
        let lines = doc.buffer.marked_lines();
        let before = self.bookmarks.get(&doc.path).map_or(&[][..], Vec::as_slice);
        if before == lines {
            return;
        }
        if lines.is_empty() {
            self.bookmarks.remove(&doc.path);
        } else {
            self.bookmarks.insert(doc.path.clone(), lines);
        }
        let Some(path) = &self.bookmarks_file else {
            return;
        };
        let written = serde_json::to_vec_pretty(&self.bookmarks)
            .map_err(|e| e.to_string())
            .and_then(|json| {
                path.parent()
                    .map_or(Ok(()), std::fs::create_dir_all)
                    .and_then(|()| text_file::write_atomic(path, &json))
                    .map_err(|e| e.to_string())
            });
        if let Err(e) = written {
            self.status = format!("북마크를 저장하지 못했습니다({}): {e}", path.display());
        }
    }

    fn close_tab(&mut self, index: usize) {
        // 저장하지 않고 버리는 편집 기준의 줄은 적지 않는다(앞서 적은 것을 둔다).
        if !self.docs[index].is_dirty() {
            self.save_bookmarks(index);
        }
        let doc = self.docs.remove(index);
        self.history.closed(&doc.path);
        self.closed_tabs.retain(|(path, _)| *path != doc.path);
        self.closed_tabs
            .push((doc.path.clone(), doc.buffer.selection().head));
        // 오래된 것은 버린다.
        if self.closed_tabs.len() > 20 {
            self.closed_tabs.remove(0);
        }
        if let Some(lang) = doc.lang {
            self.hub.closed(&doc.path, lang);
        }
        let len = self.docs.len();
        let after = |shown: Option<usize>| match shown {
            _ if len == 0 => None,
            Some(a) if a > index => Some(a - 1),
            Some(a) if a == index => Some(index.min(len - 1)),
            other => other,
        };
        self.active = after(self.active);
        if let Some(split) = &mut self.split {
            split.other = after(split.other);
        }
    }

    /// 에디터를 오른쪽에 하나 더 나눈다. 나눠 있으면 합친다(포커스가 있던 쪽의 문서가 남는다).
    fn toggle_split(&mut self) {
        if self.split.take().is_some() {
            dock::hide(&mut self.layout, Pane::Editor2);
            return;
        }
        // 오른쪽은 처음에 다음 탭(없으면 앞 탭, 하나뿐이면 같은 파일)을 보인다.
        let other = self.active.map(|a| match a + 1 < self.docs.len() {
            true => a + 1,
            false => a.saturating_sub(1),
        });
        self.split = Some(Split {
            other,
            right: false,
            view: EditorState::default(),
        });
        dock::split_editor(&mut self.layout);
    }

    /// 포커스를 다른 쪽 에디터로 옮긴다. 나눠 있지 않으면 나눠 오른쪽으로 간다(왼쪽은 보던 것을 둔다).
    fn focus_other_pane(&mut self) {
        match &self.split {
            Some(split) => {
                let right = split.right;
                self.focus_pane(!right);
            }
            None => {
                self.toggle_split();
                self.focus_pane(true);
            }
        }
    }

    /// 나눈 에디터의 한쪽(`second`면 오른쪽)으로 포커스를 옮긴다. 두 쪽의 문서를 맞바꾼다.
    fn focus_pane(&mut self, second: bool) {
        let Some(split) = &mut self.split else {
            return;
        };
        if split.right == second {
            return;
        }
        std::mem::swap(&mut self.active, &mut split.other);
        split.right = second;
        self.focus_editor = true;
        // 같은 문서면 문서의 커서·화면 상태도 새로 포커스를 받은 쪽의 것으로 바꾼다.
        if let Some(i) = self.active.filter(|_| split.other == self.active) {
            self.swap_aside(i);
        }
    }

    /// 나눈 양쪽이 같은 문서(`i`)를 볼 때 문서의 커서·화면 상태를 포커스가 없는 쪽의 것과 맞바꾼다.
    /// 두 번 부르면 제자리다.
    fn swap_aside(&mut self, i: usize) {
        let Some(split) = &mut self.split else {
            return;
        };
        let doc = &mut self.docs[i];
        doc.buffer.swap_parked();
        std::mem::swap(&mut doc.view, &mut split.view);
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        // 지난 프레임의 포커스로 거른다: 에디터 전용 명령은 에디터에 포커스가 있을 때만, 터미널에
        // 포커스가 있으면 셸이 쓰는 Ctrl+글자는 터미널에 둔다.
        let editor = std::mem::take(&mut self.editor_focused);
        let terminal = self.terminal.take_focused();
        let pane_find = self.terminal.take_takes_find() | self.debugger.take_takes_find();
        let finding = self.find.is_some();
        let pressed = self.keys.pressed(ctx, |command, shortcut| {
            // `.http` 요청 보내기는 에디터가 그 파일에서 받는다.
            command != Command::SendRequest
                && (editor || !command.editor_only())
                && (finding || !matches!(command, Command::FindNext | Command::FindPrevious))
                && !(terminal && crate::keymap::is_terminal_control(shortcut))
                && !(pane_find && *shortcut == crate::terminal_ui::FIND)
        });
        for command in pressed {
            self.run_command(ctx, command);
        }
        // 마우스 옆 단추.
        let [back, forward] = [egui::PointerButton::Extra1, egui::PointerButton::Extra2]
            .map(|button| ctx.input(|i| i.pointer.button_pressed(button)));
        if back || forward {
            self.navigate_history(back);
        }
    }

    /// 전에 보던 자리로 돌아가거나 다시 앞으로 간다.
    fn navigate_history(&mut self, back: bool) {
        let Some(place) = self.history.go(back) else {
            self.status = match back {
                true => "뒤로 갈 자리가 없습니다".into(),
                false => "앞으로 갈 자리가 없습니다".into(),
            };
            return;
        };
        self.open_file(place.path.clone());
        if let Some(i) = self.active.filter(|&i| self.docs[i].path == place.path) {
            let doc = &mut self.docs[i];
            let line = place.line_in(&doc.buffer);
            let pos = doc.buffer.line_col_to_pos(line, place.column);
            doc.buffer.set_selection(Selection::caret(pos));
            doc.view.reveal_cursor();
            self.focus_editor = true;
        }
    }

    /// 단축키나 메뉴의 명령을 한다.
    fn run_command(&mut self, ctx: &egui::Context, command: Command) {
        use crate::debug_ui::Step;
        match command {
            Command::NewFile => self.new_file_dialog(),
            Command::OpenFolder => self.open_folder_dialog(),
            Command::Save => {
                if let Some(i) = self.active {
                    self.save(i);
                }
            }
            Command::SaveAs => {
                if let Some(i) = self.active {
                    self.save_as_dialog(i);
                }
            }
            Command::SaveAll => self.save_all(),
            Command::CloseTab => {
                if let Some(i) = self.active {
                    self.request_close_tab(i);
                }
            }
            Command::ReopenTab => self.reopen_tab(),
            Command::NextTab => self.cycle_tab(true),
            Command::PrevTab => self.cycle_tab(false),
            Command::Find => self.open_find(false),
            Command::Replace => self.open_find(true),
            Command::FindNext => self.run_find_action(FindAction::Next),
            Command::FindPrevious => self.run_find_action(FindAction::Prev),
            Command::GotoLine => self.open_goto_line(),
            Command::AddNextOccurrence | Command::AddCursorBelow | Command::AddCursorAbove => {
                let Some(doc) = self.active.and_then(|i| self.docs.get_mut(i)) else {
                    return;
                };
                let added = match command {
                    Command::AddNextOccurrence => doc.buffer.add_next_occurrence(),
                    _ => doc
                        .buffer
                        .add_cursor_vertical(command == Command::AddCursorBelow),
                };
                if added {
                    doc.view.reveal_cursor();
                } else {
                    self.status = "커서를 더할 곳이 없습니다".into();
                }
            }
            Command::ExpandSelection => {
                let Some(doc) = self.active.and_then(|i| self.docs.get_mut(i)) else {
                    return;
                };
                if let Some(syntax) = &mut doc.syntax {
                    syntax.update(&mut doc.buffer);
                }
                let syntax = doc.syntax.as_ref();
                // 이제는 되돌릴 것이 있으므로 앞서 띄운 안내를 지운다.
                if doc.buffer.grow_selections(|b, r| expand(b, syntax, r))
                    && self.status == NOTHING_TO_SHRINK
                {
                    self.status.clear();
                }
            }
            Command::ShrinkSelection => {
                let Some(doc) = self.active.and_then(|i| self.docs.get_mut(i)) else {
                    return;
                };
                if !doc.buffer.shrink_selections() {
                    self.status = NOTHING_TO_SHRINK.into();
                }
            }
            Command::JumpToBracket => {
                let Some(doc) = self.active.and_then(|i| self.docs.get_mut(i)) else {
                    return;
                };
                let done = doc.buffer.jump_to_bracket(brackets(&doc.ext));
                if done {
                    doc.view.reveal_cursor();
                }
                self.notice_unless(done, NO_BRACKET);
            }
            Command::ToggleBookmark | Command::NextBookmark | Command::PrevBookmark => {
                self.bookmark_command(command);
            }
            Command::Fold | Command::Unfold | Command::FoldAll | Command::UnfoldAll => {
                let Some(doc) = self.active.and_then(|i| self.docs.get_mut(i)) else {
                    return;
                };
                let tab = doc.editorconfig.tab_width.unwrap_or(self.settings.tab_size);
                let (buffer, view) = (&mut doc.buffer, &mut doc.view);
                let done = match command {
                    Command::Fold => editor_view::fold_at_cursor(buffer, view, tab, true),
                    Command::Unfold => editor_view::fold_at_cursor(buffer, view, tab, false),
                    Command::FoldAll => editor_view::fold_all(buffer, view, tab, true),
                    _ => editor_view::fold_all(buffer, view, tab, false),
                };
                if !done {
                    self.status = match command {
                        Command::Fold => "커서 자리에 접을 블록이 없습니다",
                        Command::Unfold => "커서 줄에 접힌 블록이 없습니다",
                        Command::FoldAll => "접을 블록이 없습니다",
                        _ => "접힌 블록이 없습니다",
                    }
                    .into();
                }
            }
            Command::DeleteLine
            | Command::DuplicateDown
            | Command::DuplicateUp
            | Command::JoinLines
            | Command::SortLines
            | Command::UniqueLines
            | Command::ToggleNames
            | Command::ToggleEscapes
            | Command::TrimLines
            | Command::FixSpaces => {
                let Some(i) = self.active else {
                    return;
                };
                // 디버거가 받아 둔 소스는 읽기 전용이다.
                if self.debugger.is_stored(&self.docs[i].path) {
                    return;
                }
                let doc = &mut self.docs[i];
                let now = Instant::now();
                let (mut done, mut why) = (true, NO_LINE_BELOW);
                match command {
                    Command::DeleteLine => doc.buffer.delete_lines(now),
                    Command::DuplicateDown => doc.buffer.duplicate_lines(true, now),
                    Command::DuplicateUp => doc.buffer.duplicate_lines(false, now),
                    Command::JoinLines => done = doc.buffer.join_lines(now),
                    Command::SortLines => {
                        (done, why) = (doc.buffer.sort_lines(now), NO_LINES_TO_SORT)
                    }
                    Command::UniqueLines => {
                        let removed = doc.buffer.unique_lines(now);
                        (done, why) = (removed > 0, NO_SAME_LINES);
                        if done {
                            self.status = format!("같은 줄 {removed}개를 지웠습니다");
                        }
                    }
                    Command::ToggleNames => {
                        let toggle = ferrite_codegen::crud::toggle_names;
                        (done, why) = (doc.buffer.change_picked(toggle, now), NO_NAMES)
                    }
                    Command::ToggleEscapes => {
                        let (to_text, count) = doc.buffer.toggle_unicode_escapes(now);
                        (done, why) = (count > 0, NO_ESCAPES);
                        if done {
                            self.status = match to_text {
                                true => format!("\\uXXXX {count}개를 글자로 바꿨습니다"),
                                false => format!("글자 {count}개를 \\uXXXX로 바꿨습니다"),
                            };
                        }
                    }
                    Command::TrimLines => {
                        let trimmed = doc.buffer.trim_picked_lines(now);
                        (done, why) = (trimmed > 0, NO_TRAILING_SPACES);
                        if done {
                            self.status = format!("{trimmed}줄의 끝 빈칸을 지웠습니다");
                        }
                    }
                    _ => {
                        let fixed = doc.buffer.fix_hidden_spaces(now);
                        (done, why) = (fixed > 0, NO_HIDDEN_SPACES);
                        // 고친 자리가 화면 밖이거나 표시를 꺼 두었으면 눈으로는 알 수 없다.
                        if done {
                            self.status = format!("눈에 안 띄는 빈칸 {fixed}개를 고쳤습니다");
                        }
                    }
                }
                doc.view.reveal_cursor();
                let (path, version) = (doc.path.clone(), doc.buffer.version());
                self.notice_unless(done, why);
                if !done
                    || matches!(
                        command,
                        Command::UniqueLines
                            | Command::ToggleEscapes
                            | Command::TrimLines
                            | Command::FixSpaces
                    )
                {
                    self.edit_notice = Some((path, version, self.status.clone()));
                }
            }
            Command::FindInFiles => self.open_find_in_files(),
            Command::Todo => {
                if let Some(root) = self.tree.as_ref().map(|t| t.root().to_path_buf()) {
                    self.find_in_files.todo(&root, ctx);
                    dock::show(&mut self.layout, Pane::Search);
                }
            }
            Command::QuickOpen => self.open_quick_open(ctx),
            Command::RecentFiles => self.open_recent_files(),
            Command::SymbolSearch => self.symbol_search.show(),
            Command::Outline => self.show_outline(),
            Command::Terminal => self.toggle_terminal(),
            Command::SplitEditor => self.toggle_split(),
            Command::RevealInTree => {
                if let Some(path) = self.active.map(|i| self.docs[i].path.clone()) {
                    self.reveal_in_tree(&path);
                }
            }
            Command::SourceControl => self.git.toggle(),
            Command::Keys => self.keys_window = Some(String::new()),
            Command::Whitespace => self.settings.show_whitespace ^= true,
            Command::Complete => self.request_at_cursor(LspRequest::Completion(None)),
            Command::Definition => self.request_at_cursor(LspRequest::Definition),
            Command::DefinitionBeside => self.definition_beside(),
            Command::Implementation => self.request_at_cursor(LspRequest::Implementation),
            Command::Back => self.navigate_history(true),
            Command::Forward => self.navigate_history(false),
            Command::References => self.request_at_cursor(LspRequest::References),
            Command::CallHierarchy => self.request_at_cursor(LspRequest::CallHierarchy),
            Command::Format => self.request_at_cursor(LspRequest::Format),
            Command::Rename => self.open_symbol_rename(),
            Command::CodeAction => self.request_at_cursor(LspRequest::CodeActions),
            Command::SendRequest => {}
            Command::Run => self.open_run_picker(ctx),
            Command::RunTest => self.run_test_at_cursor(ctx),
            Command::DebugTest => self.debug_test_at_cursor(ctx),
            Command::Debug => self.debug_continue_or_start(ctx),
            Command::DebugStop => self.debugger.stop(),
            Command::DebugPause => self.debugger.pause(),
            Command::StepOver => self.debugger.resume(Step::Over),
            Command::StepIn => self.debugger.resume(Step::In),
            Command::StepOut => self.debugger.resume(Step::Out),
            Command::Breakpoint => {
                if let Some(i) = self.active {
                    let doc = &self.docs[i];
                    let line = doc.buffer.pos_to_line_col(doc.buffer.selection().head).0 + 1;
                    let path = doc.path.clone();
                    self.toggle_breakpoint(&path, line);
                }
            }
        }
    }

    /// 에이전트(MCP)가 읽을 상태: 열린 문서(내용은 바뀐 것만 다시 옮긴다), 활성 에디터, 진단(열린 문서의
    /// 언어 서버·정적 분석·취약점, 열지 않은 파일의 정적 분석·취약점), 디버거.
    fn mcp_snapshot(&mut self) -> ferrite_mcp::Snapshot {
        use ferrite_lsp::problem::Severity as S;
        let text = |p: &Path| p.display().to_string();
        let severity = |s: S| {
            match s {
                S::Error => "error",
                S::Warning => "warning",
                S::Info => "info",
                S::Hint => "hint",
            }
            .to_owned()
        };
        let mut documents = Vec::new();
        let mut diagnostics = Vec::new();
        for (i, doc) in self.docs.iter().enumerate() {
            let content = self
                .mcp
                .text(&doc.path, doc.buffer.version(), || doc.buffer.text());
            documents.push(ferrite_mcp::Document {
                path: text(&doc.path),
                language: match (doc.lang, &doc.ext) {
                    (Some(lang), _) => lang.name().to_owned(),
                    (None, Some(ext)) => ext.name.clone(),
                    (None, None) => "일반 텍스트".to_owned(),
                },
                dirty: doc.is_dirty(),
                active: self.active == Some(i),
                lines: doc.buffer.line_count(),
                text: content,
            });
            for problem in doc.lsp.problems.iter().chain(&doc.analysis_problems) {
                let start = problem.range.start.min(doc.buffer.len_chars());
                let (line, column) = doc.buffer.pos_to_line_col(start);
                diagnostics.push(ferrite_mcp::Diagnostic {
                    path: text(&doc.path),
                    line: line + 1,
                    column: column + 1,
                    severity: severity(problem.severity),
                    message: problem.message.clone(),
                    source: problem.source.clone(),
                });
            }
        }
        let open = |p: &Path| self.docs.iter().any(|d| d.path == p);
        for finding in self.sarif.findings() {
            if let Some(path) = finding.path.as_deref().filter(|p| !open(p)) {
                diagnostics.push(ferrite_mcp::Diagnostic {
                    path: text(path),
                    line: finding.line.max(1) as usize,
                    column: finding.column.max(1) as usize,
                    severity: format!("{:?}", finding.level).to_lowercase(),
                    message: format!("{} ({})", finding.message, finding.rule),
                    source: finding.tool.clone(),
                });
            }
        }
        for finding in self.vuln.findings() {
            let dependency = &finding.dependency;
            if !open(&dependency.file) {
                diagnostics.push(ferrite_mcp::Diagnostic {
                    path: text(&dependency.file),
                    line: dependency.line + 1,
                    column: 1,
                    severity: finding.severity.label().to_owned(),
                    message: format!(
                        "{} {} {}: {}{}",
                        finding.title(),
                        dependency.name,
                        dependency.version,
                        finding.summary,
                        finding
                            .fixed
                            .as_ref()
                            .map(|f| format!(" ({f}에서 고침)"))
                            .unwrap_or_default()
                    ),
                    source: "OSV".into(),
                });
            }
        }
        let active = self.active.map(|i| {
            let doc = &self.docs[i];
            let (line, column) = doc.buffer.pos_to_line_col(doc.buffer.selection().head);
            ferrite_mcp::Active {
                path: text(&doc.path),
                line: line + 1,
                column: column + 1,
                selection: doc.buffer.selected_text(),
            }
        });
        ferrite_mcp::Snapshot {
            root: self.tree.as_ref().map(|t| text(t.root())),
            active,
            documents,
            diagnostics,
            debug: self.debugger.mcp_state(),
        }
    }

    /// 에이전트의 파일 읽기·쓰기. 프로젝트 안 파일만 다루고, 열린 문서는 버퍼(저장 안 한 내용)로 답한다.
    fn agent_action(&mut self, action: crate::agent_ui::AgentAction) {
        use crate::agent_ui::AgentAction;
        let root = self.tree.as_ref().map(|t| t.root().to_path_buf());
        let resolve = |path: PathBuf| -> Result<PathBuf, String> {
            let root = root.as_deref().ok_or("열린 프로젝트가 없습니다")?;
            let path = real_path(&root.join(path));
            if path.starts_with(root) {
                Ok(path)
            } else {
                Err(format!(
                    "프로젝트 밖 파일은 다루지 않습니다: {}",
                    path.display()
                ))
            }
        };
        match action {
            AgentAction::Read {
                id,
                path,
                line,
                limit,
            } => {
                let result = resolve(path)
                    .and_then(|path| self.current_text(&path))
                    .map(|text| {
                        let start = line.unwrap_or(1).max(1) - 1;
                        let lines = text.split_inclusive('\n').skip(start);
                        match limit {
                            Some(limit) => lines.take(limit).collect(),
                            None => lines.collect(),
                        }
                    });
                self.agent.answer_read(&id, result);
            }
            AgentAction::Write { id, path, content } => match resolve(path) {
                Ok(path) => {
                    let old = self.current_text(&path).ok();
                    self.agent.propose_write(id, path, old, content);
                    dock::show(&mut self.layout, Pane::Agent);
                }
                Err(e) => self.agent.answer_write(&id, Err(e)),
            },
            AgentAction::Apply { id, path, content } => {
                let result = self.apply_agent_write(&path, &content);
                if let Err(e) = &result {
                    self.status = e.clone();
                }
                self.agent.answer_write(&id, result);
            }
        }
    }

    /// 열린 문서면 버퍼(저장 안 한 내용), 아니면 디스크의 글(문자 집합을 가려 읽는다).
    fn current_text(&self, path: &Path) -> Result<String, String> {
        if let Some(doc) = self.docs.iter().find(|d| d.path == path) {
            return Ok(doc.buffer.text());
        }
        let bytes = text_file::read(path)
            .map_err(|e| format!("{}을(를) 읽지 못했습니다: {e}", path.display()))?;
        text_file::decode(&bytes)
            .map(|c| c.text)
            .map_err(|e| format!("{}을(를) 읽지 못했습니다: {e}", path.display()))
    }

    /// 사용자가 받은 에이전트의 쓰기. 있는 파일은 열어 버퍼를 바꾸고(실행 취소할 수 있고 저장은 사용자가),
    /// 새 파일은 그 내용으로 만들어 연다.
    fn apply_agent_write(&mut self, path: &Path, content: &str) -> Result<(), String> {
        if !path.exists() {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            }
            text_file::write_atomic(path, content.as_bytes())
                .map_err(|e| format!("{}을(를) 만들지 못했습니다: {e}", path.display()))?;
            self.open_file(path.to_path_buf());
            self.status = format!("에이전트가 만든 파일을 열었습니다: {}", path.display());
            return Ok(());
        }
        self.open_file(path.to_path_buf());
        let i = self
            .docs
            .iter()
            .position(|d| d.path == path)
            .ok_or_else(|| format!("{}을(를) 열지 못했습니다", path.display()))?;
        let doc = &mut self.docs[i];
        let len = doc.buffer.len_chars();
        doc.buffer.replace_ranges(
            vec![(0..len, content.replace("\r\n", "\n"))],
            Instant::now(),
        );
        doc.view.reveal_cursor();
        self.status = format!(
            "에이전트의 쓰기를 적용했습니다(저장은 직접): {}",
            path.display()
        );
        Ok(())
    }

    /// 활성 문서의 줄 번호를 묻는다(지금 줄을 채워 둔다).
    /// 하지 못했으면 까닭을 상태줄에 띄우고, 했으면 앞서 띄운 그 까닭을 지운다.
    fn notice_unless(&mut self, done: bool, why: &str) {
        if !done {
            self.status = why.into();
        } else if self.status == why {
            self.status.clear();
        }
    }

    fn open_goto_line(&mut self) {
        let Some(i) = self.active else {
            return;
        };
        let buffer = &self.docs[i].buffer;
        let line = buffer.pos_to_line_col(buffer.selection().head).0 + 1;
        self.name_prompt = Some(NamePrompt {
            target: NameTarget::Line {
                lines: buffer.line_count(),
            },
            name: line.to_string(),
            error: None,
            focus: true,
        });
        self.focus_editor = true;
    }

    /// 단축키 목록 창: 배치, 명령마다 키와 겹침, 설정의 오류. 바꾸기는 settings.toml로.
    fn keys_window(&mut self, ctx: &egui::Context) {
        let Some(filter) = &mut self.keys_window else {
            return;
        };
        let mut open = true;
        let mut open_settings = false;
        let keys = &self.keys;
        egui::Window::new("단축키 목록")
            .open(&mut open)
            .default_size([560.0, 480.0])
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(match keys.preset {
                        settings::Keymap::Default => "배치: 기본(VS Code식)",
                        settings::Keymap::Eclipse => "배치: Eclipse",
                    });
                    if ui.button("설정 열기").clicked() {
                        open_settings = true;
                    }
                });
                ui.weak(
                    "settings.toml의 keymap(\"default\"·\"eclipse\")과 [keys]로 바꿉니다. \
                     예: \"edit.deleteLine\" = \"Ctrl+D\"",
                );
                for error in &keys.errors {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                }
                let label = ui.label("찾기");
                ui.add(egui::TextEdit::singleline(filter).hint_text("명령·이름·키"))
                    .labelled_by(label.id);
                ui.separator();
                let needle = filter.to_lowercase();
                egui::ScrollArea::vertical()
                    .auto_shrink(false)
                    .show(ui, |ui| {
                        egui::Grid::new("keys_grid")
                            .striped(true)
                            .num_columns(4)
                            .show(ui, |ui| {
                                for (command, shortcuts, clashes) in keys.rows() {
                                    let text = shortcuts
                                        .iter()
                                        .map(|s| crate::keymap::shown(ctx, s))
                                        .collect::<Vec<_>>()
                                        .join(", ");
                                    let shown = [command.label(), command.id(), text.as_str()]
                                        .iter()
                                        .any(|s| s.to_lowercase().contains(&needle));
                                    if !shown {
                                        continue;
                                    }
                                    ui.label(command.label());
                                    ui.weak(command.id());
                                    if text.is_empty() {
                                        ui.weak("(없음)");
                                    } else {
                                        ui.label(text);
                                    }
                                    if clashes.is_empty() {
                                        ui.label("");
                                    } else {
                                        let names: Vec<&str> =
                                            clashes.iter().map(|c| c.label()).collect();
                                        ui.colored_label(
                                            ui.visuals().warn_fg_color,
                                            format!("겹침: {}", names.join(", ")),
                                        );
                                    }
                                    ui.end_row();
                                }
                            });
                    });
            });
        if !open {
            self.keys_window = None;
        }
        if open_settings {
            self.open_settings();
        }
    }

    /// 커서 위치 기호의 새 이름을 묻는다(F2).
    fn open_symbol_rename(&mut self) {
        let Some(i) = self.active else {
            return;
        };
        let buffer = &self.docs[i].buffer;
        let pos = buffer.selection().head;
        let name = word_at(buffer, pos);
        if name.is_empty() {
            self.status = "이름을 바꿀 기호 위에 커서를 두세요".into();
            return;
        }
        self.name_prompt = Some(NamePrompt {
            target: NameTarget::Symbol { pos },
            name,
            error: None,
            focus: true,
        });
        self.focus_editor = true;
    }

    /// 활성 문서에서 커서가 든 테스트만 테스트 창에서 돌린다.
    fn run_test_at_cursor(&mut self, ctx: &egui::Context) {
        let (Some(i), Some(root)) = (
            self.active,
            self.tree.as_ref().map(|t| t.root().to_path_buf()),
        ) else {
            return;
        };
        let doc = &self.docs[i];
        let rope = doc.buffer.rope();
        let line = rope.char_to_line(doc.buffer.selection().head);
        let text = rope.to_string();
        let path = doc.path.clone();
        dock::show(&mut self.layout, Pane::Tests);
        self.tests.run_at(ctx, &root, &path, &text, line);
    }

    /// 활성 문서에서 커서가 든 테스트를 디버거로 띄운다(Python은 debugpy로 pytest, Go는 delve test 모드). Java·Kotlin은
    /// 테스트 창이 테스트 JVM을 디버거를 기다리게 띄우고, 기다리기 시작하면 java-debug로 붙는다(`logic`).
    fn debug_test_at_cursor(&mut self, ctx: &egui::Context) {
        use ferrite_core::test_at::{TestLang, debug_config, test_at};
        let (Some(i), Some(root)) = (
            self.active,
            self.tree.as_ref().map(|t| t.root().to_path_buf()),
        ) else {
            return;
        };
        if self.debugger.is_active() {
            self.status = "디버그 중입니다. 멈춘 뒤에 다시 하세요".into();
            return;
        }
        let doc = &self.docs[i];
        let rope = doc.buffer.rope();
        let line = rope.char_to_line(doc.buffer.selection().head);
        let text = rope.to_string();
        let path = doc.path.clone();
        // pytest는 테스트 구성의 작업 폴더(`backend/`)에서 돈다. 디버그도 그 폴더를 노드 ID의 기준·작업 폴더로 띄워야
        // 테스트 창으로 돌릴 때와 같은 설정 파일·import 경로를 쓴다.
        let dir = match TestLang::of(&path) {
            Some(lang @ TestLang::Python) => self.tests.test_dir(&root, &path, lang),
            _ => root.clone(),
        };
        let Some(at) = test_at(&path, &text, line, &dir) else {
            self.status =
                "이 파일에서 테스트(@Test 메서드, test 함수, TestX, #[test], TEST(…))를 찾지 못했습니다"
                    .into();
            return;
        };
        if at.lang == TestLang::Jvm {
            if !self.jdtls_ready_for_test_debug() {
                return;
            }
            dock::show(&mut self.layout, Pane::Tests);
            self.tests.debug_at(ctx, &root, &path, &text, line);
            return;
        }
        match debug_config(&at, &path, &dir) {
            Some(config) => self.start_debug(&config, ctx),
            None => self.status = "이 테스트를 디버거로 띄우지 못했습니다".into(),
        }
    }

    /// java-debug는 jdt.ls에 실린 번들이라 붙을 때 jdt.ls가 있어야 한다. 없으면 테스트 JVM이 헛되이 기다리므로 알린다.
    fn jdtls_ready_for_test_debug(&mut self) -> bool {
        let ready = self.hub.is_ready(JDTLS);
        if !ready {
            self.status = "Java·Kotlin 테스트 디버그는 jdt.ls로 붙습니다. Java 파일을 열어 jdt.ls가 준비되면 \
                           다시 하세요"
                .into();
        }
        ready
    }

    /// 테스트 창 결과 트리의 테스트(`case`, 도구 `tool`로 `dir`에서 돌린 것)를 디버거로 띄운다. Maven·Gradle은 테스트
    /// 창이 디버거를 기다리게 다시 돌리고(`logic`이 붙는다), pytest·Go는 커서의 테스트 디버그와 같은 구성을 쓴다.
    fn debug_test_from_results(
        &mut self,
        case: ferrite_core::test_report::Case,
        tool: ferrite_core::test_report::Tool,
        dir: &Path,
        ctx: &egui::Context,
    ) {
        use ferrite_core::test_at::{TestLang, debug_config, debug_target};
        use ferrite_core::test_report::Tool;
        let Some(root) = self.tree.as_ref().map(|t| t.root().to_path_buf()) else {
            return;
        };
        if self.debugger.is_active() {
            self.status = "디버그 중입니다. 멈춘 뒤에 다시 하세요".into();
            return;
        }
        let lang = match tool {
            Tool::Maven | Tool::Gradle => {
                if self.jdtls_ready_for_test_debug() {
                    self.tests.debug_case(ctx, &root, case);
                }
                return;
            }
            Tool::Pytest => TestLang::Python,
            Tool::Go => TestLang::Go,
            Tool::Cargo => TestLang::Rust,
            Tool::Ctest => {
                match ferrite_core::test_at::ctest_debug_config(&case.name, dir) {
                    Some(config) => self.start_debug(&config, ctx),
                    None => {
                        self.status = format!(
                            "{}에서 CTest 빌드 폴더(CTestTestfile.cmake)를 찾지 못했습니다",
                            dir.display()
                        );
                    }
                }
                return;
            }
        };
        match debug_target(lang, &case.suite, &case.name, dir)
            .and_then(|(at, file)| debug_config(&at, &file, dir))
        {
            Some(config) => self.start_debug(&config, ctx),
            None => {
                self.status = format!(
                    "{}의 소스 파일을 찾지 못해 디버거로 띄우지 못했습니다",
                    case.suite
                )
            }
        }
    }

    fn request_at_cursor(&mut self, kind: LspRequest) {
        if let Some(i) = self.active {
            let pos = self.docs[i].buffer.selection().head;
            self.lsp_request(kind, pos);
        }
    }

    /// 활성 문서의 `pos` 위치로 언어 서버 요청을 보낸다. 응답은 `on_lsp_response`에서 처리한다.
    fn lsp_request(&mut self, kind: LspRequest, pos: usize) {
        self.beside = false;
        // 이 요청들은 잘되면 말없이 옮기거나 목록을 연다. 앞의 "찾지 못했습니다"가 남으면 실패한 것처럼 보인다.
        if matches!(
            kind,
            LspRequest::Definition
                | LspRequest::Implementation
                | LspRequest::References
                | LspRequest::CallHierarchy
                | LspRequest::CodeActions
        ) {
            self.status.clear();
        }
        if matches!(kind, LspRequest::Definition) && self.ask_handlers(pos) {
            return;
        }
        self.send_lsp_request(kind, pos, 0);
    }

    /// 커서의 정의를 옆 에디터에 연다(나눠 있지 않으면 나눈다). 물은 요청이 없으면(언어 서버가 없으면) 다음
    /// 이동이 엉뚱하게 옆에 열리지 않게 표시하지 않는다.
    fn definition_beside(&mut self) {
        self.request_at_cursor(LspRequest::Definition);
        self.beside = self
            .pending
            .values()
            .any(|(pending, _)| matches!(pending, Pending::Definition { .. }));
    }

    /// `.js`의 요청 주소(`$.post("/member/list.do")`) 위면 그것을 처리하는 컨트롤러를 egov 서버에 묻고 true.
    /// 그 서버에 JS 문서를 열지는 않는다(모든 JS 프로젝트에서 뜨고, 자동완성 여는 글자와 위치 단위가 TypeScript
    /// 서버와 얽힌다).
    fn ask_handlers(&mut self, pos: usize) -> bool {
        use ferrite_egov::url;

        let Some(i) = self.active.filter(|_| self.tree.is_some()) else {
            return false;
        };
        let doc = &self.docs[i];
        if doc.lang != Some(Lang::JavaScript) {
            return false;
        }
        let (text, offset) = (doc.buffer.text(), doc.buffer.rope().char_to_byte(pos));
        let Some((address, range)) = url::addresses(&text)
            .into_iter()
            .find(|(_, range)| range.start <= offset && offset <= range.end)
        else {
            return false;
        };
        let name = text[range].to_owned();
        self.hub.ensure_builtin();
        // 요청 번호는 서버마다 센다. TypeScript 서버의 것과 겹치지 않게 egov 서버만 맡는 JSP의 것으로 적는다.
        let lang = Lang::Jsp;
        let params = |_| Some(serde_json::json!({ "address": name }));
        let id = self
            .hub
            .request_to(EGOV, lang, ferrite_egov::server::HANDLERS, params);
        let Some(id) = id else {
            // `import`의 모듈 경로일 수 있는 상대 주소는 언어 서버에 묻는다.
            if address.absolute {
                self.status =
                    "요청 주소를 찾는 서버를 띄우고 있습니다. 잠시 뒤 다시 해 보세요".into();
            }
            return address.absolute;
        };
        let pending = Pending::Definition {
            name,
            params: Value::Null,
            method: ferrite_egov::server::HANDLERS,
        };
        let retry = Retry {
            kind: LspRequest::Definition,
            pos,
            path: doc.path.clone(),
            attempts: 0,
            version: doc.buffer.version(),
        };
        self.pending.insert((lang, id), (pending, retry));
        true
    }

    /// 매퍼 XML SQL의 DB 표·열 항목(스키마 브라우저가 읽은 스키마). 범위는 문서 글자 자리다.
    fn mapper_completions(&self, doc: &Document) -> Vec<ferrite_lsp::features::Completion> {
        let tables = self.schema.tables();
        if doc.lang != Some(Lang::Xml) || tables.is_empty() {
            return Vec::new();
        }
        let rope = doc.buffer.rope();
        let cursor = rope.char_to_byte(doc.buffer.selection().head);
        let Some((range, mut items)) =
            crate::mapper_db::completions(&rope.to_string(), cursor, tables)
        else {
            return Vec::new();
        };
        let range = rope.byte_to_char(range.start)..rope.byte_to_char(range.end);
        for item in &mut items {
            item.range = Some(range.clone());
        }
        items
    }

    /// 열린 매퍼 XML의 SQL을 스키마 브라우저가 읽은 스키마와 맞춰 본다. 문서나 스키마가 바뀐 것만.
    fn check_mapper_sql(&mut self) {
        let Self {
            docs,
            schema,
            mapper_checked,
            ..
        } = self;
        let generation = schema.generation();
        for doc in docs.iter_mut().filter(|d| d.lang == Some(Lang::Xml)) {
            let key = (doc.buffer.version(), generation);
            if mapper_checked.get(&doc.path) == Some(&key) {
                continue;
            }
            mapper_checked.insert(doc.path.clone(), key);
            let rope = doc.buffer.rope();
            let encoding = PositionEncoding::Utf16;
            let position = |byte: usize| {
                ferrite_lsp::position::to_lsp(rope, rope.byte_to_char(byte), encoding)
            };
            let diagnostics: Vec<lsp_types::Diagnostic> = crate::mapper_db::problems(
                &rope.to_string(),
                schema.tables(),
                schema.connection_name(),
            )
            .into_iter()
            .map(|problem| lsp_types::Diagnostic {
                range: lsp_types::Range::new(
                    position(problem.range.start),
                    position(problem.range.end),
                ),
                severity: Some(lsp_types::DiagnosticSeverity::WARNING),
                source: Some("ferrite-db".into()),
                message: problem.message,
                ..Default::default()
            })
            .collect();
            doc.lsp
                .set_problems("ferrite-db", false, rope, &diagnostics, encoding);
        }
    }

    fn send_lsp_request(&mut self, kind: LspRequest, pos: usize, attempts: u8) {
        let Some(i) = self.active else {
            return;
        };
        // 매퍼 SQL의 DB 표·열은 언어 서버를 기다리지 않고 바로 보인다(서버 응답이 오면 합친다).
        let mut shown = false;
        if matches!(kind, LspRequest::Completion(_)) {
            let items = self.mapper_completions(&self.docs[i]);
            if !items.is_empty() {
                let doc = &self.docs[i];
                let mut popup = CompletionPopup::new(
                    doc.path.clone(),
                    word_start(&doc.buffer, pos),
                    items,
                    false,
                );
                if popup.refilter(&doc.buffer) {
                    self.completion = Some(popup);
                    shown = true;
                }
            }
        }
        let doc = &mut self.docs[i];
        let Some(lang) = doc.lang else {
            return;
        };
        let path = doc.path.clone();
        // 로프 복제는 내부 노드를 공유하므로 싸다.
        let rope = doc.buffer.rope().clone();
        let (method, pending) = match &kind {
            LspRequest::Completion(_) => (
                "textDocument/completion",
                Pending::Completion {
                    path: path.clone(),
                    anchor: word_start(&doc.buffer, pos),
                },
            ),
            LspRequest::Hover => (
                "textDocument/hover",
                Pending::Hover {
                    path: path.clone(),
                    pos,
                },
            ),
            LspRequest::Definition => (
                "textDocument/definition",
                Pending::Definition {
                    name: word_at(&doc.buffer, pos),
                    params: Value::Null,
                    method: "textDocument/definition",
                },
            ),
            LspRequest::Implementation => (
                "textDocument/implementation",
                Pending::Definition {
                    name: word_at(&doc.buffer, pos),
                    params: Value::Null,
                    method: "textDocument/implementation",
                },
            ),
            LspRequest::References => (
                "textDocument/references",
                Pending::References {
                    name: word_at(&doc.buffer, pos),
                },
            ),
            LspRequest::CallHierarchy => {
                ("textDocument/prepareCallHierarchy", Pending::CallHierarchy)
            }
            LspRequest::Format => (
                "textDocument/formatting",
                Pending::Format { path: path.clone() },
            ),
            LspRequest::Rename(_) => ("textDocument/rename", Pending::Rename),
            LspRequest::CodeActions => (
                "textDocument/codeAction",
                Pending::CodeActions { path: path.clone() },
            ),
            LspRequest::Resolve(_) => ("codeAction/resolve", Pending::Resolve),
            LspRequest::Execute(_) => ("workspace/executeCommand", Pending::Execute),
        };
        // 코드 액션은 선택 범위(없으면 커서)에 걸친 진단 원본을 함께 보낸다.
        let selection = doc.buffer.selection().range();
        let diagnostics: Vec<lsp_types::Diagnostic> = doc
            .lsp
            .problems
            .iter()
            .filter(|p| p.range.start <= selection.end && selection.start <= p.range.end)
            .map(|p| p.raw.clone())
            .collect();
        let (tab_size, insert_spaces) =
            (self.settings.tab_size, !matches!(doc.indent, Indent::Tabs));
        let params = |encoding: PositionEncoding| match &kind {
            LspRequest::Completion(trigger) => {
                completion_params(&path, &rope, pos, encoding, *trigger)
            }
            LspRequest::References => references_params(&path, &rope, pos, encoding),
            LspRequest::Hover
            | LspRequest::Definition
            | LspRequest::Implementation
            | LspRequest::CallHierarchy => position_params(&path, &rope, pos, encoding),
            LspRequest::Format => formatting_params(&path, tab_size, insert_spaces),
            LspRequest::Rename(name) => rename_params(&path, &rope, pos, encoding, name),
            LspRequest::CodeActions => {
                code_action_params(&path, &rope, selection.clone(), encoding, &diagnostics)
            }
            LspRequest::Resolve(action) => Some(action.clone()),
            LspRequest::Execute(command) => Some(command.clone()),
        };
        // 담아 둔 라이브러리 클래스는 언어 서버에 열지 않는다. 그 클래스의 주소로 jdt.ls에 바로 묻는다.
        let class = self.debugger.class_of(&doc.path).filter(|_| {
            matches!(
                kind,
                LspRequest::Definition
                    | LspRequest::Implementation
                    | LspRequest::Hover
                    | LspRequest::References
            )
        });
        let mut sent = Value::Null;
        let id = match class {
            Some(uri) => self.hub.request_to(JDTLS, lang, method, |encoding| {
                let mut params = params(encoding)?;
                params["textDocument"]["uri"] = uri.into();
                sent = params.clone();
                Some(params)
            }),
            None => self.hub.request(
                &doc.path,
                lang,
                &doc.buffer,
                &mut doc.lsp,
                method,
                |encoding| {
                    let params = params(encoding)?;
                    sent = params.clone();
                    Some(params)
                },
            ),
        };
        match id {
            Some(id) => {
                let mut pending = pending;
                if let Pending::Definition { params, .. } = &mut pending {
                    *params = sent;
                }
                let retry = Retry {
                    kind,
                    pos,
                    path: doc.path.clone(),
                    attempts,
                    version: doc.buffer.version(),
                };
                self.pending.insert((lang, id), (pending, retry));
            }
            None if kind.is_explicit() && !shown => {
                self.status = "언어 서버가 준비되지 않았습니다".into();
            }
            None => {}
        }
    }

    fn on_lsp_response(
        &mut self,
        lang: Lang,
        server: &'static str,
        id: i64,
        result: Result<Value, RpcError>,
        encoding: PositionEncoding,
    ) {
        if server == JDTLS
            && let Some(java) = self.java_debug.as_mut().filter(|j| j.id == id)
        {
            let next = java.start.answer(result.map_err(|e| e.to_string()));
            self.continue_java_debug(next);
            return;
        }
        if server == JDTLS
            && let Some((_, uri)) = self.class_source.take_if(|(asked, _)| *asked == id)
        {
            match result.as_ref().ok().and_then(Value::as_str) {
                Some(content) if !content.is_empty() => {
                    for notice in self.debugger.class_source(&uri, content) {
                        self.on_debug_notice(notice);
                    }
                }
                // 디컴파일한 글이라도 보이고 있으면 다시 물은 것이다.
                _ if self.debugger.decompiled().is_some() => {}
                _ => self.status = "멈춘 클래스의 소스를 받지 못했습니다".into(),
            }
            return;
        }
        if server == JDTLS
            && let Some(jump) = self.library.take_if(|jump| {
                matches!(jump.step, LibraryStep::Definition(asked) | LibraryStep::Source(asked) if asked == id)
            })
        {
            self.continue_library_jump(jump, result.ok(), encoding);
            return;
        }
        if let Some(tree) = self.calls.as_mut().filter(|t| t.waits_for((server, id))) {
            let calls = match result {
                Ok(result) => Some(parse_calls(&result, tree.incoming)),
                Err(e) => {
                    self.status = format!("호출 계층을 받지 못했습니다: {e}");
                    None
                }
            };
            tree.answer((server, id), calls);
            return;
        }
        let Some((pending, retry)) = self.pending.remove(&(lang, id)) else {
            return;
        };
        let result = match result {
            Ok(result) => result,
            // 서버가 "내용이 바뀌었다"며 요청을 버리면 다시 보낸다. 단, 처음 요청한 문서 버전
            // 그대로일 때만. 그 사이 문서가 바뀌었으면 처음 위치가 지금 문서와 맞지 않고,
            // 지금 버전을 붙여 보내면 오래된 편집 거부까지 우회해 엉뚱한 곳을 고친다.
            Err(e) if e.is_retryable() && retry.attempts < MAX_LSP_RETRIES => {
                if self.request_still_current(&retry)
                    && self.active.is_some_and(|i| self.docs[i].path == retry.path)
                {
                    self.send_lsp_request(retry.kind, retry.pos, retry.attempts + 1);
                }
                return;
            }
            Err(e) => {
                // 호버·자동완성 실패는 흔하고(위치가 맞지 않음 등) 알릴 필요가 없다.
                if !matches!(pending, Pending::Hover { .. } | Pending::Completion { .. }) {
                    self.status = match e.code {
                        REQUEST_FAILED => e.to_string(),
                        _ => format!("언어 서버 오류: {e}"),
                    };
                }
                return;
            }
        };
        let active = self.active.map(|i| &self.docs[i]);
        match pending {
            Pending::Completion { path, anchor } => {
                // 응답이 오기 전에 다른 문서로 옮겼으면 버린다.
                let Some(doc) = active.filter(|d| d.path == path) else {
                    return;
                };
                let mut list = parse_completion(&result, doc.buffer.rope(), encoding);
                list.items.extend(self.mapper_completions(doc));
                let mut popup = CompletionPopup::new(path, anchor, list.items, list.incomplete);
                self.completion = popup.refilter(&doc.buffer).then_some(popup);
            }
            Pending::Hover { path, pos } => {
                if let Some(hover) = &mut self.hover
                    && hover.path == path
                    && hover.pos == pos
                {
                    hover.text = parse_hover(&result);
                }
            }
            Pending::Definition {
                name,
                params,
                method,
            } => {
                self.library = None;
                // 옆에 열기는 이 응답으로 바로 여는 곳(하나뿐인 대상, 다시 묻기)에만 남긴다.
                let beside = std::mem::take(&mut self.beside);
                // 조사를 붙인 이름: (목록 제목, ~을/를, ~이/가).
                let (what, object, subject) = match method {
                    "textDocument/implementation" => ("구현", "구현을", "구현이"),
                    _ => ("정의", "정의를", "정의가"),
                };
                // 선언 위에서 부르면 jdt.ls가 선언 자신을 돌려준다. 다른 서버(egov)가 찾은 곳이
                // 있으면 그쪽이 가고 싶은 곳이므로 커서가 있던 자리는 뺀다.
                let mut targets = parse_locations(&result);
                let here = |target: &ferrite_lsp::features::Target| {
                    active.is_some_and(|doc| {
                        doc.path == real_path(&target.path)
                            && char_range(doc.buffer.rope(), target.range, encoding)
                                .contains(&retry.pos)
                    })
                };
                if targets.len() > 1 {
                    targets.retain(|t| !here(t));
                }
                // jdt.ls는 구현이 없으면 인터페이스의 선언 자신을 준다. 다른 서버가 구현을 찾았으면(Mapper 메서드의
                // XML 문장) 몸통 없는 선언은 뺀다.
                if what == "구현" && targets.len() > 1 {
                    let docs = &self.docs;
                    let line = |target: &ferrite_lsp::features::Target| {
                        let path = real_path(&target.path);
                        let text = match docs.iter().find(|d| d.path == path) {
                            Some(doc) => doc.buffer.rope().to_string(),
                            None => std::fs::read_to_string(&path).unwrap_or_default(),
                        };
                        let line = text.lines().nth(target.range.start.line as usize);
                        line.unwrap_or_default().trim_end().to_owned()
                    };
                    targets.retain(|t| !is_bodiless_declaration(&line(t)));
                }
                match targets.len() {
                    // 라이브러리에 여럿이면(JDK의 `List`를 구현한 클래스 수십 개 등) 열지 않는다. 구현 찾기는
                    // 프로젝트만 보는 설정(`java.search.scope`)을 따르지 않는다.
                    0 => match &parse_library_locations(&result)[..] {
                        [(uri, range)] => self.ask_library_source(LibraryJump {
                            method,
                            params,
                            name,
                            uri: uri.clone(),
                            range: *range,
                            step: LibraryStep::Shown,
                            shown: None,
                            asked: (self.hub.finished_tasks(JDTLS), 0),
                        }),
                        [] if method == ferrite_egov::server::HANDLERS => {
                            let absolute =
                                ferrite_egov::url::parse(&name).is_some_and(|a| a.absolute);
                            if absolute {
                                self.status = format!(
                                    "요청 주소를 처리하는 컨트롤러를 찾지 못했습니다: {name}"
                                );
                            } else if self.request_still_current(&retry)
                                && self.active.is_some_and(|i| self.docs[i].path == retry.path)
                            {
                                // `import "./util.js"` 같은 모듈 경로는 언어 서버가 안다.
                                self.send_lsp_request(retry.kind, retry.pos, 0);
                                self.beside = beside;
                            }
                        }
                        [] => self.status = format!("{object} 찾지 못했습니다"),
                        many => {
                            self.status = format!(
                                "'{name}'의 {subject} 프로젝트에는 없고 라이브러리에 {}개 있습니다",
                                many.len()
                            );
                        }
                    },
                    1 => {
                        let target = &targets[0];
                        self.beside = beside;
                        self.navigate_to(&target.path, target.range, encoding);
                    }
                    _ => {
                        let root = self.tree.as_ref().map(FileTree::root);
                        let list = ReferenceList::new(what, &name, targets, encoding, root);
                        self.show_references(list);
                    }
                }
            }
            Pending::CallHierarchy => match parse_call_items(&result).into_iter().next() {
                Some(root) => {
                    self.calls = Some(CallTree::new(root, encoding));
                    self.expand_call(0);
                    dock::show(&mut self.layout, Pane::Calls);
                }
                // Java 메서드는 jdt.ls만 안다(egov 서버는 매퍼 XML의 문장을 안다).
                None if lang == Lang::Java && server != JDTLS => {
                    self.status = "언어 서버(jdt.ls)가 준비되지 않았습니다".into();
                }
                None => {
                    self.status = "커서 자리에 호출 계층을 볼 함수나 SQL 문장이 없습니다".into();
                }
            },
            Pending::References { name } => {
                let targets = parse_locations(&result);
                if targets.is_empty() {
                    self.status = format!("'{name}'의 참조가 없습니다");
                } else {
                    let root = self.tree.as_ref().map(FileTree::root);
                    let list = ReferenceList::new("참조", &name, targets, encoding, root);
                    self.show_references(list);
                }
            }
            Pending::Format { path } => {
                let edits = parse_text_edits(&result);
                if edits.is_empty() {
                    self.status = "포맷할 내용이 없습니다".into();
                } else if self.request_still_current(&retry) {
                    let file = FileEdit {
                        path,
                        edits,
                        version: None,
                    };
                    if self
                        .apply_workspace_edit(server, vec![file], encoding)
                        .is_some()
                    {
                        self.status = "포맷했습니다".into();
                    }
                }
            }
            Pending::Rename => {
                if !self.request_still_current(&retry) {
                    return;
                }
                let edits = parse_workspace_edit(&result);
                match self.apply_workspace_edit(server, edits, encoding) {
                    Some((_, 0)) => self.status = "바꿀 곳이 없습니다".into(),
                    Some((files, changes)) => {
                        self.status = format!(
                            "이름을 바꿨습니다: 파일 {files}개, {changes}곳(저장하지 않음)"
                        );
                    }
                    None => {}
                }
            }
            Pending::CodeActions { path } => {
                let items = parse_code_actions(&result);
                if items.is_empty() {
                    self.status = "가능한 코드 액션이 없습니다".into();
                } else {
                    let menu = ActionMenu::new(path, items, encoding, retry.version, server);
                    self.actions = Some(menu);
                }
            }
            Pending::Resolve => {
                if !self.request_still_current(&retry) {
                    return;
                }
                let (edits, command) = parse_resolved_action(&result);
                match (self.apply_workspace_edit(server, edits, encoding), command) {
                    (Some(_), Some(command)) => self.execute_command(server, command, encoding),
                    (Some((_, 0)), None) => {
                        self.status = "코드 액션에 적용할 편집이 없습니다".into();
                    }
                    _ => {}
                }
            }
            // 명령의 결과 편집은 서버가 workspace/applyEdit로 따로 보낸다.
            Pending::Execute => {}
        }
    }

    /// 요청한 뒤 그 문서가 바뀌지 않았는지. 바뀌었으면 서버가 옛 내용 기준으로 계산한 결과라
    /// 적용하면 엉뚱한 곳을 고치게 되므로(실제로 겹친 응답에서 코드가 깨졌다) 버린다.
    /// 사용자가 직접 한 요청일 때만 알린다(타이핑 중 자동완성·호버가 버려지는 것은 흔하다).
    fn request_still_current(&mut self, retry: &Retry) -> bool {
        let unchanged = self
            .docs
            .iter()
            .find(|d| d.path == retry.path)
            .is_some_and(|d| d.buffer.version() == retry.version);
        if !unchanged && retry.kind.is_explicit() {
            self.status =
                "요청 뒤에 문서가 바뀌어 결과를 적용하지 않았습니다. 다시 시도하세요".into();
        }
        unchanged
    }

    /// 고른 코드 액션을 실행한다: 편집이 있으면 적용하고, 명령이 있으면 서버에 실행을 요청하고,
    /// 편집이 아직 없으면 resolve로 받아 온다.
    fn run_code_action(&mut self, menu: ActionMenu) {
        let (path, encoding, version, server) =
            (menu.path.clone(), menu.encoding, menu.version, menu.server);
        let Some(action) = menu.take_selected() else {
            return;
        };
        let Some(doc) = self.docs.iter().find(|d| d.path == path) else {
            return;
        };
        if doc.buffer.version() != version {
            self.status = "메뉴를 연 뒤 문서가 바뀌었습니다. 코드 액션을 다시 여세요".into();
            return;
        }
        if !action.edit.is_empty()
            && self
                .apply_workspace_edit(server, action.edit, encoding)
                .is_none()
        {
            return;
        }
        if let Some(unresolved) = action.unresolved {
            self.request_at_cursor(LspRequest::Resolve(unresolved));
        } else if let Some(command) = action.command {
            self.execute_command(server, command, encoding);
        }
    }

    /// 코드 액션의 명령을 실행한다. jdt.ls의 `java.apply.workspaceEdit`는 클라이언트가 처리하는
    /// 명령이라(서버로 보내면 처리기가 없다는 오류) 인자로 온 편집을 직접 적용한다.
    fn execute_command(
        &mut self,
        server: &'static str,
        command: Value,
        encoding: PositionEncoding,
    ) {
        if command.get("command").and_then(Value::as_str) != Some("java.apply.workspaceEdit") {
            self.request_at_cursor(LspRequest::Execute(command));
            return;
        }
        let arguments = command.get("arguments").and_then(Value::as_array);
        for edit in arguments.into_iter().flatten() {
            self.apply_workspace_edit(server, parse_workspace_edit(edit), encoding);
        }
    }

    /// 여러 파일 편집을 적용한다. 열려 있지 않은 파일은 탭으로 열어 버퍼에만 반영하고
    /// 저장하지 않는다(사용자가 확인하고 저장하도록). 원래 보던 탭으로 돌아온다.
    /// `server`(편집을 준 서버)가 편집에 붙인 문서 버전이 지금과 다르면 하나도 적용하지 않고 None.
    /// 적용했으면 (바뀐 파일 수, 바뀐 곳 수).
    fn apply_workspace_edit(
        &mut self,
        server: &'static str,
        edits: Vec<FileEdit>,
        encoding: PositionEncoding,
    ) -> Option<(usize, usize)> {
        let stale = edits.iter().any(|f| {
            f.version.is_some_and(|v| {
                self.hub
                    .document_version(server, &real_path(&f.path))
                    .is_some_and(|current| current != v)
            })
        });
        if stale {
            self.status =
                "서버의 편집이 지금 문서와 맞지 않아 적용하지 않았습니다. 다시 시도하세요".into();
            return None;
        }
        let original = self.active.map(|i| self.docs[i].path.clone());
        let (mut files, mut changes) = (0, 0);
        for file in edits.into_iter().filter(|f| !f.edits.is_empty()) {
            self.open_file(file.path.clone());
            let target = real_path(&file.path);
            let Some(doc) = self.docs.iter_mut().find(|d| d.path == target) else {
                continue;
            };
            let rope = doc.buffer.rope().clone();
            let ranges: Vec<(std::ops::Range<usize>, String)> = file
                .edits
                .into_iter()
                .map(|(range, text)| (char_range(&rope, range, encoding), text))
                .collect();
            files += 1;
            changes += ranges.len();
            doc.buffer.replace_ranges(ranges, Instant::now());
        }
        if let Some(original) = original {
            self.active = self.docs.iter().position(|d| d.path == original);
        }
        Some((files, changes))
    }

    /// 다른 파일일 수도 있는 위치로 이동한다(열려 있지 않으면 연다).
    /// 라이브러리 클래스의 내용을 jdt.ls에 묻는다.
    fn ask_library_source(&mut self, mut jump: LibraryJump) {
        let arguments = vec![Value::from(jump.uri.as_str())];
        let id = self
            .hub
            .execute_command(JDTLS, Lang::Java, "java.decompile", arguments);
        if let Some(id) = id {
            jump.step = LibraryStep::Source(id);
            self.library = Some(jump);
        }
    }

    /// 라이브러리 클래스의 자리를 다시 묻는다.
    fn ask_library_definition(&mut self, mut jump: LibraryJump) {
        jump.asked = (self.hub.finished_tasks(JDTLS), jump.asked.1 + 1);
        let params = jump.params.clone();
        let id = self
            .hub
            .request_to(JDTLS, Lang::Java, jump.method, |_| Some(params));
        if let Some(id) = id {
            jump.step = LibraryStep::Definition(id);
            self.library = Some(jump);
        }
    }

    fn continue_library_jump(
        &mut self,
        mut jump: LibraryJump,
        result: Option<Value>,
        encoding: PositionEncoding,
    ) {
        if matches!(jump.step, LibraryStep::Definition(_)) {
            if let Some((uri, range)) = result.as_ref().and_then(parse_library_location) {
                (jump.uri, jump.range) = (uri, range);
                self.ask_library_source(jump);
            }
            return;
        }
        let content = result.as_ref().and_then(Value::as_str).unwrap_or_default();
        if content.is_empty() {
            self.status = "라이브러리의 소스를 받지 못했습니다".into();
            return;
        }
        let found = find_name(content, jump.range, &jump.name);
        // 자리를 답한 뒤 소스가 왔으면 줄이 맞지 않는다. 한 번 다시 묻는다.
        if found.is_none() && jump.asked.1 == 0 {
            self.ask_library_definition(jump);
            return;
        }
        let notices = self.debugger.class_source(&jump.uri, content);
        let Some((local, decompiled)) = self
            .debugger
            .class_file(&jump.uri)
            .map(|(path, decompiled)| (path.to_path_buf(), decompiled))
        else {
            // 담지 못한 까닭을 알린다.
            for notice in notices {
                self.on_debug_notice(notice);
            }
            return;
        };
        if jump.shown.as_deref() != Some(content)
            && let Some(i) = self.open_stored(&local)
        {
            let doc = &mut self.docs[i];
            let at = match found {
                Some((line, column)) => {
                    let line = line.min(doc.buffer.line_count().saturating_sub(1));
                    doc.buffer.line_start(line) + column
                }
                None => char_range(doc.buffer.rope(), jump.range, encoding).start,
            };
            doc.buffer.set_selection(Selection::caret(at));
            doc.view.reveal_cursor();
            self.focus_editor = true;
            self.status = match decompiled {
                true => "소스가 없어 디컴파일했습니다. jdt.ls가 소스를 받으면 바꿉니다".into(),
                false => format!("라이브러리 소스: {}", jump.name),
            };
        }
        if decompiled {
            jump.shown = Some(content.to_owned());
            jump.step = LibraryStep::Shown;
            self.library = Some(jump);
        }
    }

    /// 담아 둔 소스를 열고 그 문서의 번호를 돌려준다. 내용을 새로 받아 고쳐 썼을 수 있어 다시 읽는다.
    fn open_stored(&mut self, path: &Path) -> Option<usize> {
        self.open_file(path.to_path_buf());
        let default_indent = self.settings.default_indent();
        let i = self.active.filter(|&i| self.docs[i].path == path)?;
        if let Some(message) = self.docs[i].on_disk_changed(default_indent) {
            self.status = message;
        }
        Some(i)
    }

    fn navigate_to(&mut self, path: &Path, range: lsp_types::Range, encoding: PositionEncoding) {
        if std::mem::take(&mut self.beside) {
            self.focus_other_pane();
        }
        self.open_file(path.to_path_buf());
        let target = real_path(path);
        let Some(i) = self.docs.iter().position(|d| d.path == target) else {
            return;
        };
        self.active = Some(i);
        let doc = &mut self.docs[i];
        let start = char_range(doc.buffer.rope(), range, encoding).start;
        doc.buffer.set_selection(Selection::caret(start));
        doc.view.reveal_cursor();
        self.focus_editor = true;
    }

    /// 자동완성 팝업을 닫고, 아직 오지 않은 자동완성 응답도 버린다. 그러지 않으면 늦게 온 응답이
    /// 적용하거나 닫은 팝업을 다시 연다(Ctrl+Space를 여러 번 눌렀을 때 등).
    fn close_completion(&mut self) -> Option<CompletionPopup> {
        self.pending
            .retain(|_, (pending, _)| !matches!(pending, Pending::Completion { .. }));
        self.completion.take()
    }

    /// 코드 액션 메뉴를 닫고, 아직 오지 않은 코드 액션 응답도 버린다(자동완성과 같은 이유:
    /// Ctrl+.를 여러 번 누르면 실행하거나 닫은 메뉴를 늦게 온 응답이 다시 연다).
    fn close_actions(&mut self) -> Option<ActionMenu> {
        self.pending
            .retain(|_, (pending, _)| !matches!(pending, Pending::CodeActions { .. }));
        self.actions.take()
    }

    fn accept_completion(&mut self) {
        let (Some(popup), Some(i)) = (self.close_completion(), self.active) else {
            return;
        };
        let doc = &mut self.docs[i];
        if let Some(item) = popup.selected()
            && doc.path == popup.path
        {
            let edits = popup.edits(item, &doc.buffer);
            doc.buffer.replace_ranges(edits, Instant::now());
            doc.view.reveal_cursor();
        }
    }

    /// 지금 보는 파일을 최근 파일의 맨 앞에 둔다. 프레임마다 한 번 보므로, 이름 바꾸기처럼 잠깐 열었다 돌아온 파일은
    /// 들지 않는다.
    fn note_visited(&mut self) {
        let Some(path) = self.active.and_then(|i| self.docs.get(i)).map(|d| &d.path) else {
            return;
        };
        if self.visited.first() != Some(path) {
            let path = path.clone();
            self.visited.retain(|p| *p != path);
            self.visited.insert(0, path);
            self.visited.truncate(VISITED_MAX);
        }
    }

    /// 최근에 본 파일을 골라 연다. 아직 보지 않은 탭(되살린 것 등)은 뒤에 붙이고, 없어진 파일은 뺀다.
    fn open_recent_files(&mut self) {
        self.note_visited();
        let mut files = self.visited.clone();
        for doc in &self.docs {
            if !files.contains(&doc.path) {
                files.push(doc.path.clone());
            }
        }
        files.retain(|p| p.is_file());
        if files.is_empty() {
            self.status = "최근에 본 파일이 없습니다".into();
            return;
        }
        let root = self.tree.as_ref().map(|t| t.root().to_path_buf());
        self.quick_open
            .show_recent(&root.unwrap_or_default(), &files);
    }

    fn open_quick_open(&mut self, ctx: &egui::Context) {
        match self.tree.as_ref().map(|t| t.root().to_path_buf()) {
            Some(root) => self.quick_open.show(&root, ctx),
            None => self.status = "먼저 프로젝트 폴더를 여세요".into(),
        }
    }

    fn toggle_terminal(&mut self) {
        dock::toggle(&mut self.layout, Pane::Terminal);
        self.terminal.request_focus();
    }

    fn open_run_picker(&mut self, ctx: &egui::Context) {
        let Some(root) = self.tree.as_ref().map(|t| t.root().to_path_buf()) else {
            self.status = "먼저 프로젝트 폴더를 여세요".into();
            return;
        };
        let (custom, error) = match ferrite_core::run::load_custom(&root) {
            Ok(custom) => (custom, None),
            Err(e) => (Vec::new(), Some(e)),
        };
        self.run
            .show(custom, ferrite_core::run::detect(&root), error, ctx);
    }

    /// F5: 멈춰 있으면 계속, 디버그 중이 아니면 구성을 고르게 한다.
    fn debug_continue_or_start(&mut self, ctx: &egui::Context) {
        if self.debugger.is_stopped() {
            self.debugger.resume(crate::debug_ui::Step::Continue);
        } else if !self.debugger.is_active() {
            self.open_debug_picker(ctx);
        }
    }

    fn open_debug_picker(&mut self, ctx: &egui::Context) {
        let Some(root) = self.tree.as_ref().map(|t| t.root().to_path_buf()) else {
            self.status = "먼저 프로젝트 폴더를 여세요".into();
            return;
        };
        let (custom, error) = match ferrite_core::debug_config::load_custom(&root) {
            Ok(custom) => (custom, None),
            Err(e) => (Vec::new(), Some(e)),
        };
        let file = self.active.map(|i| self.docs[i].path.as_path());
        let detected = ferrite_core::debug_config::detect(file, &root);
        self.debug_picker.show(custom, detected, error, ctx);
    }

    fn start_debug(
        &mut self,
        config: &ferrite_core::debug_config::DebugConfig,
        ctx: &egui::Context,
    ) {
        let Some(root) = self.tree.as_ref().map(|t| t.root().to_path_buf()) else {
            return;
        };
        let file = self.active.map(|i| self.docs[i].path.clone());
        if config.adapter == "java-debug" {
            self.begin_java_debug(config, &root, file, ctx);
            return;
        }
        self.launch_debug(config, &root, file.as_deref(), None, ctx);
    }

    fn launch_debug(
        &mut self,
        config: &ferrite_core::debug_config::DebugConfig,
        root: &Path,
        file: Option<&Path>,
        adapter: Option<ferrite_dap::Adapter>,
        ctx: &egui::Context,
    ) {
        // 어댑터 문제(설치 안 됨 등)는 빌드하기 전에 알린다.
        let adapter = match adapter {
            Some(adapter) => Ok(adapter),
            None => crate::debug_ui::resolve_adapter(&config.adapter, self.servers.root(), root),
        };
        let started = adapter.and_then(|adapter| {
            self.debugger
                .start(config, root, file, self.breakpoints.clone(), adapter, ctx)
        });
        match started {
            Ok(()) => {
                dock::show(&mut self.layout, Pane::DebugConsole);
                dock::show(&mut self.layout, Pane::Debug);
                self.status = format!("디버그 시작: {}", config.name);
            }
            Err(e) => self.status = format!("디버그를 시작하지 못했습니다: {e}"),
        }
    }

    /// java-debug는 jdt.ls에 실린 번들이라 jdt.ls에 차례로 묻고(메인 클래스·클래스패스·Java·빌드) 받은
    /// 디버그 포트로 붙는다. jdt.ls는 Java 파일을 열면 뜬다.
    fn begin_java_debug(
        &mut self,
        config: &ferrite_core::debug_config::DebugConfig,
        root: &Path,
        file: Option<PathBuf>,
        ctx: &egui::Context,
    ) {
        let arguments = match config.resolved_arguments(root, file.as_deref()) {
            Ok(arguments) => arguments,
            Err(e) => {
                self.status = format!("디버그를 시작하지 못했습니다: {e}");
                return;
            }
        };
        let start = ferrite_dap::java::JavaStart::new(arguments, config.attach(), file.as_deref());
        let pending = JavaDebugPending {
            id: 0,
            start,
            config: config.clone(),
            file,
            ctx: ctx.clone(),
        };
        let next = pending.start.command();
        self.java_debug = Some(pending);
        self.status = format!("디버그 준비 중(jdt.ls): {}", config.name);
        self.continue_java_debug(next);
    }

    fn continue_java_debug(&mut self, next: ferrite_dap::java::Next) {
        use ferrite_dap::java::Next;
        match next {
            Next::Command(command, arguments) => {
                match self
                    .hub
                    .execute_command(JDTLS, Lang::Java, command, arguments)
                {
                    Some(id) => {
                        if let Some(pending) = &mut self.java_debug {
                            pending.id = id;
                        }
                    }
                    None => {
                        self.java_debug = None;
                        self.status = "jdt.ls가 준비되지 않았습니다. Java 파일을 열고 jdt.ls가 \
                                       준비되면 다시 시작하세요"
                            .into();
                    }
                }
            }
            Next::Ready { port, arguments } => {
                let Some(mut pending) = self.java_debug.take() else {
                    return;
                };
                let Some(root) = self.tree.as_ref().map(|t| t.root().to_path_buf()) else {
                    return;
                };
                pending.config.arguments = arguments;
                let adapter = ferrite_dap::Adapter::Tcp(([127, 0, 0, 1], port).into());
                self.launch_debug(
                    &pending.config,
                    &root,
                    pending.file.as_deref(),
                    Some(adapter),
                    &pending.ctx,
                );
            }
            Next::Failed(message) => {
                self.java_debug = None;
                self.status = format!("디버그를 시작하지 못했습니다: {message}");
            }
        }
    }

    /// 디버거가 알린 일(멈춘 자리 보이기, 상태 글)을 한다.
    fn process_debug_notices(&mut self) {
        for notice in self.debugger.poll() {
            self.on_debug_notice(notice);
        }
        self.refresh_decompiled();
    }

    /// 소스가 없어 디컴파일한 클래스를 보이는 동안 jdt.ls가 일을 하나 끝내면 다시 묻는다: 소스 jar를 뒤에서 받아
    /// 붙인다.
    fn refresh_decompiled(&mut self) {
        let finished = self.hub.finished_tasks(JDTLS);
        // 정의 이동으로 연 것은 그 문서를 보는 동안만.
        let active = self.active.map(|i| &self.docs[i].path);
        if let Some(jump) = self.library.take_if(|jump| {
            let file = self.debugger.class_file(&jump.uri);
            matches!(jump.step, LibraryStep::Shown)
                && jump.asked.0 != finished
                && jump.asked.1 < CLASS_ASKS
                && file.is_some_and(|(path, _)| active.is_some_and(|active| active == path))
        }) {
            self.ask_library_definition(jump);
        }
        let (seen, asks) = self.class_asked;
        if finished == seen || asks >= CLASS_ASKS || self.class_source.is_some() {
            return;
        }
        if let Some(uri) = self.debugger.decompiled().map(str::to_owned) {
            self.class_asked = (finished, asks + 1);
            self.ask_class(uri);
        }
    }

    fn ask_class(&mut self, uri: String) {
        let arguments = vec![Value::from(uri.as_str())];
        self.class_source = self
            .hub
            .execute_command(JDTLS, Lang::Java, "java.decompile", arguments)
            .map(|id| (id, uri));
    }

    fn on_debug_notice(&mut self, notice: crate::debug_ui::DebugNotice) {
        match notice {
            crate::debug_ui::DebugNotice::Reveal(path, line) => {
                // 새 자리를 보였으니 다시 물을 수 있다.
                self.class_asked.1 = 0;
                let i = if self.debugger.is_stored(&path) {
                    self.open_stored(&path)
                } else {
                    self.open_file(path.clone());
                    self.active.filter(|&i| self.docs[i].path == path)
                };
                if let Some(i) = i {
                    let doc = &mut self.docs[i];
                    let line = line.min(doc.buffer.line_count().saturating_sub(1));
                    doc.buffer.move_to(doc.buffer.line_start(line), false);
                    doc.view.reveal_cursor();
                }
            }
            crate::debug_ui::DebugNotice::ClassSource(uri) => self.ask_class(uri),
            crate::debug_ui::DebugNotice::Status(text) => self.status = text,
        }
    }

    /// 그 줄(1부터)의 중단점을 켜고 끈다.
    fn toggle_breakpoint(&mut self, path: &Path, line: usize) {
        let list = self.breakpoints.entry(path.to_path_buf()).or_default();
        match list.iter().position(|b| b.line == line) {
            Some(i) => {
                list.remove(i);
            }
            None => {
                list.push(ferrite_dap::Breakpoint {
                    line,
                    condition: None,
                });
                list.sort_by_key(|b| b.line);
            }
        }
        self.sync_breakpoints(path);
    }

    /// 바뀐 중단점을 디버그 중인 어댑터에 보낸다. 빈 목록은 지운다.
    fn sync_breakpoints(&mut self, path: &Path) {
        let list = self.breakpoints.get(path).cloned().unwrap_or_default();
        if list.is_empty() {
            self.breakpoints.remove(path);
        }
        self.debugger.set_breakpoints(path, list);
    }

    /// 중단점 조건 창. 빈 조건이면 보통 중단점이 된다. 닫으면 에디터로 돌아간다.
    fn breakpoint_condition_dialog(&mut self, ctx: &egui::Context) {
        let Some((path, line, condition)) = &mut self.breakpoint_condition else {
            return;
        };
        // 위에 뜬 메뉴가 있으면 Esc는 그 메뉴를 닫는다.
        let escape = !egui::Popup::is_any_open(ctx)
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
        let (mut apply, mut remove, mut open) = (false, false, !escape);
        egui::Window::new("중단점 조건")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_TOP, [0.0, 80.0])
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(format!(
                    "{}:{line}",
                    path.file_name().unwrap_or_default().to_string_lossy()
                ));
                let label = ui.label("조건식(참일 때만 멈춤)");
                let field = ui
                    .add(egui::TextEdit::singleline(condition).desired_width(320.0))
                    .labelled_by(label.id);
                if !field.has_focus() && !field.lost_focus() {
                    field.request_focus();
                }
                // 남겨 두면 곧 포커스를 받는 에디터가 줄을 바꾼다.
                apply = field.lost_focus()
                    && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter));
                ui.horizontal(|ui| {
                    apply |= ui.button("확인").clicked();
                    remove = ui.button("중단점 지우기").clicked();
                });
            });
        if apply || remove || !open {
            self.focus_editor = true;
        }
        if !(apply || remove) {
            if !open {
                self.breakpoint_condition = None;
            }
            return;
        }
        let Some((path, line, condition)) = self.breakpoint_condition.take() else {
            return;
        };
        let list = self.breakpoints.entry(path.clone()).or_default();
        list.retain(|b| b.line != line);
        if apply {
            let condition = condition.trim();
            list.push(ferrite_dap::Breakpoint {
                line,
                condition: (!condition.is_empty()).then(|| condition.to_owned()),
            });
            list.sort_by_key(|b| b.line);
        }
        self.sync_breakpoints(&path);
    }

    /// 거터 클릭: 왼쪽 단추는 중단점 켜고 끄기, 오른쪽 단추는 조건 고치기.
    fn on_gutter_click(&mut self, path: PathBuf, line: usize, secondary: bool) {
        if let Some(doc) = self.docs.iter().find(|d| d.path == path)
            && let Some((_, runs)) = &doc.http_runs
        {
            // 요청 파일의 거터는 중단점 대신 ▶(요청 보내기)다.
            if !secondary && runs.contains(&line) {
                self.http_task = Some(crate::http_ui::Task::Run { path, line });
            }
            return;
        }
        let line = line + 1;
        if secondary {
            let condition = self
                .breakpoints
                .get(&path)
                .and_then(|list| list.iter().find(|b| b.line == line))
                .and_then(|b| b.condition.clone())
                .unwrap_or_default();
            self.breakpoint_condition = Some((path, line, condition));
        } else {
            self.toggle_breakpoint(&path, line);
        }
    }

    /// 사용자 디버그 구성 파일을 연다. 없으면 견본(모두 주석)으로 만든다.
    fn edit_debug_configs(&mut self) {
        let Some(root) = self.tree.as_ref().map(|t| t.root().to_path_buf()) else {
            return;
        };
        let path = root.join(ferrite_core::debug_config::CUSTOM_FILE);
        if !path.exists() {
            let created = path
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| {
                    text_file::write_atomic(
                        &path,
                        ferrite_core::debug_config::CUSTOM_TEMPLATE.as_bytes(),
                    )
                });
            if let Err(e) = created {
                self.status = format!("디버그 구성 파일을 만들지 못했습니다: {e}");
                return;
            }
        }
        self.open_file(path);
        self.focus_editor = true;
    }

    /// 실행 구성을 터미널 탭에서 돌리고 터미널 창을 앞으로 가져온다.
    fn start_run(&mut self, config: &ferrite_core::run::RunConfig, ctx: &egui::Context) {
        let Some(root) = self.tree.as_ref().map(|t| t.root().to_path_buf()) else {
            return;
        };
        self.terminal.run(config, &root, ctx);
        dock::show(&mut self.layout, Pane::Terminal);
        self.status = format!("실행: {}", config.name);
    }

    /// 사용자 실행 구성 파일을 연다. 없으면 견본(모두 주석)으로 만든다.
    fn edit_run_configs(&mut self) {
        let Some(root) = self.tree.as_ref().map(|t| t.root().to_path_buf()) else {
            return;
        };
        let path = root.join(ferrite_core::run::CUSTOM_FILE);
        if !path.exists() {
            let created = path
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| {
                    text_file::write_atomic(&path, ferrite_core::run::CUSTOM_TEMPLATE.as_bytes())
                });
            if let Err(e) = created {
                self.status = format!("실행 구성 파일을 만들지 못했습니다: {e}");
                return;
            }
        }
        self.open_file(path);
        self.focus_editor = true;
    }

    /// 호출 계층 노드의 자식(부르는 곳이나 부르는 함수)을 아직 모르면 그 파일을 맡은 서버들에 묻는다.
    fn expand_call(&mut self, node: usize) {
        let Some(tree) = self.calls.as_mut().filter(|t| t.unknown(node)) else {
            return;
        };
        let method = if tree.incoming {
            "callHierarchy/incomingCalls"
        } else {
            "callHierarchy/outgoingCalls"
        };
        let item = tree.item(node);
        let java = Lang::from_path(&item.target.path) == Some(Lang::Java);
        let asked = if tree.incoming && crate::lsp_ui::is_page_file(item) {
            // 화면 파일을 부르는 것은 그것을 싣는(스크립트)·넣는(JSP) 화면이다. egov 서버만 안다.
            self.hub.ensure_builtin();
            // 요청 번호는 서버마다 센다. 답은 (서버, 번호)로 맞추니 JSP로 적어도 된다.
            let params = |_| Some(serde_json::json!({ "item": item.raw }));
            self.hub
                .request_to(EGOV, Lang::Jsp, method, params)
                .map(|id| vec![(EGOV, id)])
                .unwrap_or_default()
        } else {
            self.hub
                .call_hierarchy(&item.target.path, method, &item.raw)
        };
        if asked.is_empty() {
            tree.close(node);
            self.status = "언어 서버가 준비되지 않았습니다".into();
            return;
        }
        // egov 서버는 매퍼 문장과 화면만 안다. jdt.ls 없이 받은 답을 다인 것처럼 보이지 않는다.
        if java && !asked.iter().any(|(server, _)| *server == JDTLS) {
            self.status = "jdt.ls가 준비되지 않아 Java끼리의 호출은 빠졌습니다".into();
        }
        tree.asked(node, asked);
    }

    /// "호출 계층" 창. 노드를 펼치면 묻고, 이름을 누르면 그 자리로 간다.
    fn calls_panel(&mut self, ui: &mut egui::Ui) {
        let root = self.tree.as_ref().map(|t| t.root().to_path_buf());
        let Some(tree) = &mut self.calls else {
            ui.weak("함수나 매퍼 XML 문장에서 호출 계층(Shift+Alt+H)을 부르면 부르는 곳과 부르는 함수를 보입니다");
            return;
        };
        let encoding = tree.encoding;
        let beside = editor_view::click_modifiers(ui).command;
        match tree.ui(ui, root.as_deref()) {
            Some(CallAction::Expand(node)) => self.expand_call(node),
            Some(CallAction::Jump(target)) => {
                self.open_listed(beside, &target.path, target.range, encoding)
            }
            Some(CallAction::Flip) => {
                tree.flip();
                self.expand_call(0);
            }
            None => {}
        }
    }

    /// 목록(참조·호출 계층·검색 결과)에서 고른 곳으로 간다. Ctrl(macOS는 Cmd)을 누른 채 골랐으면 옆 에디터에
    /// 연다(나눠 있지 않으면 나눠서).
    fn open_listed(
        &mut self,
        beside: bool,
        path: &Path,
        range: lsp_types::Range,
        encoding: PositionEncoding,
    ) {
        self.beside = beside;
        self.navigate_to(path, range, encoding);
    }

    fn show_references(&mut self, list: ReferenceList) {
        self.references = Some(list);
        dock::show(&mut self.layout, Pane::References);
    }

    fn open_find_in_files(&mut self) {
        let selected = self
            .active
            .map(|i| self.docs[i].buffer.selected_text())
            .filter(|s| !s.is_empty());
        self.find_in_files.show(selected);
        dock::show(&mut self.layout, Pane::Search);
    }

    fn find_in_files_panel(&mut self, ui: &mut egui::Ui) {
        let root = self.tree.as_ref().map(|t| t.root().to_path_buf());
        if let Some(jump) = self.find_in_files.ui(ui, root.as_deref()) {
            let at = lsp_types::Position::new(jump.line as u32, jump.column as u32);
            // 검색과 버퍼가 같은 방식(UTF-8·CP949, CRLF → LF)으로 읽으므로 바이트 위치가 맞는다.
            let beside = editor_view::click_modifiers(ui).command;
            self.open_listed(
                beside,
                &jump.path,
                lsp_types::Range::new(at, at),
                PositionEncoding::Utf8,
            );
        }
        if let Some(request) = self.find_in_files.take_replace()
            && let Some(root) = root
        {
            self.replace_in_files(request);
            self.find_in_files.refresh(&root, ui.ctx());
        }
    }

    /// 파일에서 찾은 일치를 바꾼다. 저장하지 않은 변경이 있는 열린 문서는 덮지 않게 건너뛰고, 바꾼 열린 문서는
    /// 곧바로 다시 불러온다.
    // ponytail: 화면 스레드에서 차례로 읽고 쓴다. 찾기 상한(일치 2만 개) 안이라 짧다. 느리면 작업 스레드로.
    fn replace_in_files(&mut self, request: crate::find_in_files::ReplaceRequest) {
        let dirty: HashSet<&Path> = self
            .docs
            .iter()
            .filter(|d| d.is_dirty())
            .map(|d| d.path.as_path())
            .collect();
        let (skipped, paths): (Vec<PathBuf>, Vec<PathBuf>) = request
            .paths
            .into_iter()
            .partition(|p| dirty.contains(p.as_path()));
        let results = match ferrite_core::project_search::replace_in_files(
            &paths,
            &request.query,
            &request.replacement,
        ) {
            Ok(results) => results,
            Err(e) => {
                self.status = format!("바꾸지 못했습니다: {e}");
                return;
            }
        };
        let (mut files, mut count) = (0, 0);
        let mut failed = Vec::new();
        let mut changed = HashSet::new();
        for (path, result) in results {
            match result {
                Ok(0) => {}
                Ok(n) => {
                    files += 1;
                    count += n;
                    changed.insert(path);
                }
                Err(e) => failed.push(format!("{}: {e}", path.display())),
            }
        }
        let default_indent = self.settings.default_indent();
        for doc in self.docs.iter_mut().filter(|d| changed.contains(&d.path)) {
            doc.on_disk_changed(default_indent);
        }
        let mut status = format!("파일 {files}개에서 {count}곳을 바꿨습니다");
        if !skipped.is_empty() {
            status += &format!(
                ". 저장하지 않은 열린 파일 {}개는 건너뛰었습니다",
                skipped.len()
            );
        }
        if let Some(first) = failed.first() {
            status += &format!(". {}개는 바꾸지 못했습니다({first})", failed.len());
        }
        self.status = status;
    }

    fn open_find(&mut self, replace: bool) {
        match &mut self.find {
            Some(find) => find.focus(replace),
            None => {
                let selected = self
                    .active
                    .map(|i| self.docs[i].buffer.selected_text())
                    .filter(|s| !s.is_empty());
                self.find = Some(FindBar::new(replace, selected));
            }
        }
    }

    fn run_find_action(&mut self, action: FindAction) {
        if matches!(action, FindAction::Close) {
            self.find = None;
            self.focus_editor = true;
            return;
        }
        let (Some(find), Some(i)) = (&mut self.find, self.active) else {
            return;
        };
        let doc = &mut self.docs[i];
        let now = Instant::now();
        match action {
            FindAction::ReplaceOne => {
                if let Err(e) =
                    search::replace_selection(&mut doc.buffer, &find.query, &find.replacement, now)
                {
                    self.status = format!("바꾸기 실패: {e}");
                    return;
                }
                find.refresh(&doc.path, &doc.buffer);
            }
            FindAction::ReplaceAll => {
                self.status =
                    match search::replace_all(&mut doc.buffer, &find.query, &find.replacement, now)
                    {
                        Ok(n) => format!("{n}개를 바꿨습니다"),
                        Err(e) => format!("바꾸기 실패: {e}"),
                    };
                return;
            }
            _ => {}
        }
        let sel = doc.buffer.selection().range();
        let target = if matches!(action, FindAction::Prev) {
            search::prev_match(find.matches(), sel.start)
        } else {
            search::next_match(find.matches(), sel.end)
        };
        if let Some(m) = target {
            doc.buffer.set_selection(Selection {
                anchor: m.start,
                head: m.end,
            });
            doc.view.reveal_cursor();
        }
    }

    fn menu_bar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        egui::Panel::top("menu_bar").show(ui, |ui| {
            egui::MenuBar::new().ui(ui, |ui| {
                ui.menu_button("파일", |ui| {
                    let new_file = egui::Button::new("새 파일…")
                        .shortcut_text(self.keys.text(&ctx, Command::NewFile));
                    if ui.add(new_file).clicked() {
                        ui.close();
                        self.new_file_dialog();
                    }
                    let open = egui::Button::new("폴더 열기…")
                        .shortcut_text(self.keys.text(&ctx, Command::OpenFolder));
                    if ui.add(open).clicked() {
                        ui.close();
                        self.open_folder_dialog();
                    }
                    let mut recent = None;
                    ui.add_enabled_ui(!self.recent.is_empty(), |ui| {
                        ui.menu_button("최근 폴더", |ui| {
                            for dir in &self.recent {
                                if ui.button(dir.display().to_string()).clicked() {
                                    recent = Some(dir.clone());
                                }
                            }
                        });
                    });
                    if let Some(dir) = recent {
                        ui.close();
                        self.open_recent(dir);
                    }
                    ui.separator();
                    let save = egui::Button::new("저장")
                        .shortcut_text(self.keys.text(&ctx, Command::Save));
                    if ui.add_enabled(self.active.is_some(), save).clicked()
                        && let Some(i) = self.active
                    {
                        ui.close();
                        self.save(i);
                    }
                    let save_as = egui::Button::new("다른 이름으로 저장…")
                        .shortcut_text(self.keys.text(&ctx, Command::SaveAs));
                    if ui.add_enabled(self.active.is_some(), save_as).clicked()
                        && let Some(i) = self.active
                    {
                        ui.close();
                        self.save_as_dialog(i);
                    }
                    let save_all = egui::Button::new("모두 저장")
                        .shortcut_text(self.keys.text(&ctx, Command::SaveAll));
                    let dirty = self.docs.iter().any(Document::is_dirty);
                    if ui.add_enabled(dirty, save_all).clicked() {
                        ui.close();
                        self.save_all();
                    }
                    let close = egui::Button::new("탭 닫기")
                        .shortcut_text(self.keys.text(&ctx, Command::CloseTab));
                    if ui.add_enabled(self.active.is_some(), close).clicked()
                        && let Some(i) = self.active
                    {
                        ui.close();
                        self.request_close_tab(i);
                    }
                    let reopen = egui::Button::new(Command::ReopenTab.label())
                        .shortcut_text(self.keys.text(&ctx, Command::ReopenTab));
                    if ui.add_enabled(!self.closed_tabs.is_empty(), reopen).clicked() {
                        ui.close();
                        self.reopen_tab();
                    }
                    if ui
                        .add_enabled(self.tree.is_some(), egui::Button::new("트리 새로고침"))
                        .clicked()
                        && let Some(tree) = &mut self.tree
                    {
                        ui.close();
                        tree.refresh();
                    }
                    ui.separator();
                    if ui.button("설정 열기").clicked() {
                        ui.close();
                        self.open_settings();
                    }
                    ui.separator();
                    if ui.button("종료").clicked() {
                        ui.close();
                        ctx.send_viewport_cmd(ViewportCommand::Close);
                    }
                });
                ui.menu_button("편집", |ui| {
                    for (label, shortcut, replace) in [
                        ("찾기", Command::Find, false),
                        ("바꾸기", Command::Replace, true),
                    ] {
                        let item =
                            egui::Button::new(label).shortcut_text(self.keys.text(&ctx, shortcut));
                        if ui.add_enabled(self.active.is_some(), item).clicked() {
                            ui.close();
                            self.open_find(replace);
                        }
                    }
                    ui.separator();
                    for command in [
                        Command::GotoLine,
                        Command::JumpToBracket,
                        Command::ToggleBookmark,
                        Command::NextBookmark,
                        Command::PrevBookmark,
                        Command::Fold,
                        Command::Unfold,
                        Command::FoldAll,
                        Command::UnfoldAll,
                        Command::AddNextOccurrence,
                        Command::AddCursorBelow,
                        Command::AddCursorAbove,
                        Command::ExpandSelection,
                        Command::ShrinkSelection,
                        Command::DeleteLine,
                        Command::DuplicateDown,
                        Command::DuplicateUp,
                        Command::JoinLines,
                        Command::SortLines,
                        Command::UniqueLines,
                        Command::TrimLines,
                        Command::FixSpaces,
                        Command::ToggleNames,
                        Command::ToggleEscapes,
                    ] {
                        let item = egui::Button::new(command.label())
                            .shortcut_text(self.keys.text(&ctx, command));
                        if ui.add_enabled(self.active.is_some(), item).clicked() {
                            ui.close();
                            self.run_command(&ctx, command);
                            self.focus_editor = true;
                        }
                    }
                    ui.separator();
                    let project = self.tree.is_some();
                    let item = egui::Button::new("파일로 이동…")
                        .shortcut_text(self.keys.text(&ctx, Command::QuickOpen));
                    if ui.add_enabled(project, item).clicked() {
                        ui.close();
                        self.open_quick_open(&ctx);
                    }
                    let item = egui::Button::new("최근 파일…")
                        .shortcut_text(self.keys.text(&ctx, Command::RecentFiles));
                    if ui.add(item).clicked() {
                        ui.close();
                        self.open_recent_files();
                    }
                    let item = egui::Button::new("파일에서 찾기…")
                        .shortcut_text(self.keys.text(&ctx, Command::FindInFiles));
                    if ui.add_enabled(project, item).clicked() {
                        ui.close();
                        self.open_find_in_files();
                    }
                    let item = egui::Button::new("TODO 목록")
                        .shortcut_text(self.keys.text(&ctx, Command::Todo));
                    if ui.add_enabled(project, item).clicked() {
                        ui.close();
                        self.run_command(&ctx, Command::Todo);
                    }
                    ui.separator();
                    let item = egui::Button::new("기호로 이동…")
                        .shortcut_text(self.keys.text(&ctx, Command::SymbolSearch));
                    if ui.add(item).clicked() {
                        ui.close();
                        self.symbol_search.show();
                    }
                    let item = egui::Button::new("개요")
                        .shortcut_text(self.keys.text(&ctx, Command::Outline));
                    if ui.add(item).clicked() {
                        ui.close();
                        self.show_outline();
                    }
                });
                ui.menu_button("코드", |ui| {
                    let items: [(&str, Command, Option<LspRequest>); 8] = [
                        (
                            "정의로 이동",
                            Command::Definition,
                            Some(LspRequest::Definition),
                        ),
                        (
                            "구현으로 이동",
                            Command::Implementation,
                            Some(LspRequest::Implementation),
                        ),
                        (
                            "참조 찾기",
                            Command::References,
                            Some(LspRequest::References),
                        ),
                        (
                            "호출 계층",
                            Command::CallHierarchy,
                            Some(LspRequest::CallHierarchy),
                        ),
                        (
                            "자동완성",
                            Command::Complete,
                            Some(LspRequest::Completion(None)),
                        ),
                        (
                            "코드 액션",
                            Command::CodeAction,
                            Some(LspRequest::CodeActions),
                        ),
                        ("문서 포맷", Command::Format, Some(LspRequest::Format)),
                        ("기호 이름 바꾸기", Command::Rename, None),
                    ];
                    for (label, shortcut, request) in items {
                        let item =
                            egui::Button::new(label).shortcut_text(self.keys.text(&ctx, shortcut));
                        if ui.add_enabled(self.active.is_some(), item).clicked() {
                            ui.close();
                            match request {
                                Some(request) => self.request_at_cursor(request),
                                None => self.open_symbol_rename(),
                            }
                        }
                    }
                    let item = egui::Button::new(Command::DefinitionBeside.label())
                        .shortcut_text(self.keys.text(&ctx, Command::DefinitionBeside));
                    if ui.add_enabled(self.active.is_some(), item).clicked() {
                        ui.close();
                        self.definition_beside();
                    }
                    ui.separator();
                    for command in [Command::Back, Command::Forward] {
                        let item = egui::Button::new(command.label())
                            .shortcut_text(self.keys.text(&ctx, command));
                        if ui.add(item).clicked() {
                            ui.close();
                            self.run_command(&ctx, command);
                        }
                    }
                });
                ui.menu_button("보기", |ui| {
                    let item = egui::Button::new("단축키 목록")
                        .shortcut_text(self.keys.text(&ctx, Command::Keys));
                    if ui.add(item).clicked() {
                        ui.close();
                        self.keys_window = Some(String::new());
                    }
                    let item = egui::Button::new(Command::RevealInTree.label())
                        .shortcut_text(self.keys.text(&ctx, Command::RevealInTree));
                    if ui.add_enabled(self.active.is_some(), item).clicked() {
                        ui.close();
                        self.run_command(&ctx, Command::RevealInTree);
                    }
                    let label = match self.split {
                        Some(_) => "에디터 합치기",
                        None => "에디터 나누기",
                    };
                    let item = egui::Button::new(label)
                        .shortcut_text(self.keys.text(&ctx, Command::SplitEditor));
                    if ui.add(item).clicked() {
                        ui.close();
                        self.toggle_split();
                    }
                    let label = match self.settings.show_whitespace {
                        true => "공백 문자 숨기기",
                        false => "공백 문자 보이기",
                    };
                    let item = egui::Button::new(label)
                        .shortcut_text(self.keys.text(&ctx, Command::Whitespace));
                    if ui.add(item).clicked() {
                        ui.close();
                        self.run_command(&ctx, Command::Whitespace);
                    }
                    if ui.button("창 배치 초기화").clicked() {
                        ui.close();
                        self.find_in_files.stop();
                        self.references = None;
                        self.split = None;
                        self.layout = dock::default_layout();
                    }
                });
                ui.menu_button("실행", |ui| {
                    let project = self.tree.is_some();
                    let item = egui::Button::new("실행…")
                        .shortcut_text(self.keys.text(&ctx, Command::Run));
                    if ui.add_enabled(project, item).clicked() {
                        ui.close();
                        self.open_run_picker(&ctx);
                    }
                    if ui
                        .add_enabled(project, egui::Button::new("실행 구성 편집…"))
                        .clicked()
                    {
                        ui.close();
                        self.edit_run_configs();
                    }
                    if ui
                        .add_enabled(project, egui::Button::new("테스트"))
                        .clicked()
                    {
                        ui.close();
                        dock::show(&mut self.layout, Pane::Tests);
                    }
                    let item = egui::Button::new("커서의 테스트 돌리기")
                        .shortcut_text(self.keys.text(&ctx, Command::RunTest));
                    if ui
                        .add_enabled(project && self.active.is_some(), item)
                        .on_hover_text(
                            "에디터 커서가 든 테스트 메서드(Java·Kotlin @Test, Python test_ 함수, Go TestX)만 돌린다. \
                             메서드 밖이면 그 테스트 클래스(Python은 파일, Go는 패키지) 전체를 돌린다",
                        )
                        .clicked()
                    {
                        ui.close();
                        self.run_test_at_cursor(&ctx);
                    }
                    let item = egui::Button::new("커서의 테스트 디버그")
                        .shortcut_text(self.keys.text(&ctx, Command::DebugTest));
                    if ui
                        .add_enabled(
                            project && self.active.is_some() && !self.debugger.is_active(),
                            item,
                        )
                        .on_hover_text(
                            "에디터 커서가 든 테스트를 디버거로 띄운다(Python은 debugpy로 pytest, Go는 delve). \
                             걸어 둔 중단점에서 멈춘다. Java·Kotlin은 아직 없다",
                        )
                        .clicked()
                    {
                        ui.close();
                        self.debug_test_at_cursor(&ctx);
                    }
                    ui.separator();
                    let debugging = self.debugger.is_active();
                    let stopped = self.debugger.is_stopped();
                    let label = if stopped {
                        "계속"
                    } else {
                        "디버그 시작…"
                    };
                    let item = egui::Button::new(label)
                        .shortcut_text(self.keys.text(&ctx, Command::Debug));
                    if ui
                        .add_enabled(project && (stopped || !debugging), item)
                        .clicked()
                    {
                        ui.close();
                        self.debug_continue_or_start(&ctx);
                    }
                    let steps = [
                        ("한 줄씩", Command::StepOver, crate::debug_ui::Step::Over),
                        ("들어가기", Command::StepIn, crate::debug_ui::Step::In),
                        ("나오기", Command::StepOut, crate::debug_ui::Step::Out),
                    ];
                    for (label, shortcut, step) in steps {
                        let item =
                            egui::Button::new(label).shortcut_text(self.keys.text(&ctx, shortcut));
                        if ui.add_enabled(stopped, item).clicked() {
                            ui.close();
                            self.debugger.resume(step);
                        }
                    }
                    let item = egui::Button::new("디버그 멈춤")
                        .shortcut_text(self.keys.text(&ctx, Command::DebugStop));
                    if ui.add_enabled(debugging, item).clicked() {
                        ui.close();
                        self.debugger.stop();
                    }
                    let item = egui::Button::new("중단점 켜기/끄기")
                        .shortcut_text(self.keys.text(&ctx, Command::Breakpoint));
                    if ui.add_enabled(self.active.is_some(), item).clicked() {
                        ui.close();
                        if let Some(i) = self.active {
                            let doc = &self.docs[i];
                            let line =
                                doc.buffer.pos_to_line_col(doc.buffer.selection().head).0 + 1;
                            let path = doc.path.clone();
                            self.toggle_breakpoint(&path, line);
                        }
                    }
                    if ui
                        .add_enabled(project, egui::Button::new("디버그 구성 편집…"))
                        .clicked()
                    {
                        ui.close();
                        self.edit_debug_configs();
                    }
                });
                ui.menu_button("도구", |ui| {
                    let item = egui::Button::new("터미널")
                        .shortcut_text(self.keys.text(&ctx, Command::Terminal));
                    if ui.add(item).clicked() {
                        ui.close();
                        self.toggle_terminal();
                    }
                    let item = egui::Button::new("소스 제어")
                        .shortcut_text(self.keys.text(&ctx, Command::SourceControl));
                    if ui.add(item).clicked() {
                        ui.close();
                        self.git.toggle();
                    }
                    if ui.button("에이전트").clicked() {
                        ui.close();
                        dock::show(&mut self.layout, Pane::Agent);
                    }
                    if ui.button("AI 에이전트 연결(MCP)…").clicked() {
                        ui.close();
                        self.mcp.show();
                    }
                    if ui.button("언어 서버…").clicked() {
                        ui.close();
                        self.servers.show();
                    }
                    if ui.button("업데이트 확인…").clicked() {
                        ui.close();
                        self.updater.check(&update_url(&self.settings), true, &ctx);
                    }
                    if ui.button("egov CRUD 코드 생성…").clicked() {
                        ui.close();
                        let root = self.tree.as_ref().map(|t| t.root().to_path_buf());
                        self.codegen.show(root.as_deref(), self.active.map(|i| self.docs[i].path.as_path()));
                    }
                    if ui.button("egov 설정 파일 생성…").clicked() {
                        ui.close();
                        let root = self.tree.as_ref().map(|t| t.root().to_path_buf());
                        self.config_gen.show(root.as_deref(), self.active.map(|i| self.docs[i].path.as_path()));
                    }
                    if ui.button("새 egov 프로젝트…").clicked() {
                        ui.close();
                        let root = self.tree.as_ref().map(|t| t.root().to_path_buf());
                        self.new_project.show(root.as_deref());
                    }
                    if ui.button("공통컴포넌트 추가…").clicked() {
                        ui.close();
                        let root = self.tree.as_ref().map(|t| t.root().to_path_buf());
                        self.commngt.show(root.as_deref(), self.active.map(|i| self.docs[i].path.as_path()));
                    }
                    ui.separator();
                    if ui.button("DB 연결…").clicked() {
                        ui.close();
                        let root = self.tree.as_ref().map(|t| t.root().to_path_buf());
                        self.db.show(root.as_deref());
                    }
                    if ui.button("스키마 브라우저").clicked() {
                        ui.close();
                        dock::show(&mut self.layout, Pane::Schema);
                    }
                    if ui.button("SQL 콘솔").clicked() {
                        ui.close();
                        dock::show(&mut self.layout, Pane::Sql);
                    }
                    ui.separator();
                    if ui
                        .add_enabled(self.tree.is_some(), egui::Button::new("엔드포인트"))
                        .clicked()
                    {
                        ui.close();
                        dock::show(&mut self.layout, Pane::Endpoints);
                    }
                    if ui.button("HTTP 응답").clicked() {
                        ui.close();
                        dock::show(&mut self.layout, Pane::Http);
                    }
                });
                ui.menu_button("플러그인", |ui| {
                    if let Some(choice) = self.plugins.menu_ui(ui) {
                        self.on_plugin_menu(choice);
                    }
                });
            });
        });
    }

    fn on_plugin_menu(&mut self, choice: crate::plugin_ui::MenuChoice) {
        use crate::plugin_ui::MenuChoice;
        match choice {
            MenuChoice::Command(plugin, id) => {
                let snapshot = plugin_snapshot(&self.docs, self.active);
                self.plugins.run_command(plugin, &id, snapshot.as_ref());
            }
            MenuChoice::Panel(plugin, id) => {
                self.plugins.select(plugin, &id);
                dock::show(&mut self.layout, Pane::Plugins);
            }
            MenuChoice::Window => dock::show(&mut self.layout, Pane::Plugins),
            MenuChoice::Reload => {
                self.status = self.plugins.reload();
                for doc in &mut self.docs {
                    doc.set_extension(self.plugins.languages());
                }
            }
        }
    }

    /// 웹 프로젝트 폴더에 jsconfig.json을 만들고, JS 언어 서버를 내려 새 설정으로 다시 띄우게 한다.
    fn create_jsconfig(&mut self) {
        let (Some(root), Some((_, Some((project, dir))))) = (
            self.tree.as_ref().map(|t| t.root().to_path_buf()),
            self.jsconfig.take(),
        ) else {
            return;
        };
        let path = project.join("jsconfig.json");
        if path.exists() {
            self.status = format!("이미 있습니다: {}", path.display());
            return;
        }
        match text_file::write_atomic(
            &path,
            ferrite_core::web::jsconfig_text(&project, dir).as_bytes(),
        ) {
            Ok(()) => {
                self.status = format!(
                    "jsconfig.json을 만들었습니다({}의 스크립트). JS 언어 서버를 다시 띄웁니다",
                    ferrite_core::web::shown_web_dir(&root, &project, dir)
                );
                if let Some(server) = ferrite_lsp::catalog::for_language("javascript") {
                    self.hub.stop(server.name);
                }
            }
            Err(e) => self.status = format!("jsconfig.json을 만들지 못했습니다: {e}"),
        }
    }

    /// HTTP 요청 일을 한다. 응답 창을 앞으로 가져오므로 창을 다 그린 뒤에 부른다.
    fn apply_http_task(&mut self, ctx: &egui::Context) {
        match self.http_task.take() {
            Some(crate::http_ui::Task::Run { path, line }) => {
                let Some(doc) = self.docs.iter().find(|d| d.path == path) else {
                    return;
                };
                let root = self.tree.as_ref().map(|t| t.root().to_path_buf());
                self.http
                    .run(ctx, &path, &doc.buffer.text(), line, root.as_deref());
                dock::show(&mut self.layout, Pane::Http);
            }
            Some(crate::http_ui::Task::History {
                path,
                line,
                name,
                send,
            }) => {
                // 닫은 파일은 연다. 다시 보낼 때 이미 연 파일이면 탭을 바꾸지 않는다.
                let path = real_path(&path);
                if !send || !self.docs.iter().any(|d| d.path == path) {
                    self.open_file(path.clone());
                }
                let Some(doc) = self.docs.iter().find(|d| d.path == path) else {
                    return;
                };
                let line = crate::http_ui::locate(&doc.buffer.text(), line, name.as_deref());
                if send {
                    self.http_task = Some(crate::http_ui::Task::Run { path, line });
                    self.apply_http_task(ctx);
                } else {
                    let at = lsp_types::Position::new(line as u32, 0);
                    self.navigate_to(
                        &path,
                        lsp_types::Range::new(at, at),
                        PositionEncoding::Utf16,
                    );
                }
            }
            Some(crate::http_ui::Task::Make {
                controller,
                path,
                methods,
            }) => self.make_request(&controller, &path, &methods),
            None => {}
        }
    }

    /// 엔드포인트의 요청을 `http/<컨트롤러>.http` 끝에 더하고(이미 있으면 찾기만) 그 줄로 간다. 환경
    /// 파일이 없으면 견본을 만든다. 더한 요청은 사용자가 저장한다.
    fn make_request(&mut self, controller: &str, path: &str, methods: &str) {
        let Some(root) = self.tree.as_ref().map(|t| t.root().to_path_buf()) else {
            return;
        };
        let dir = root.join("http");
        let file = dir.join(crate::http_ui::request_file_name(controller));
        let created = std::fs::create_dir_all(&dir).and_then(|()| {
            if ferrite_http::env::load(&dir, Some(&root)).0.dir.is_none() {
                text_file::write_atomic(
                    &dir.join(ferrite_http::env::PUBLIC),
                    crate::http_ui::ENV_TEMPLATE.as_bytes(),
                )?;
            }
            if !file.exists() {
                text_file::write_atomic(&file, b"")?;
            }
            Ok(())
        });
        if let Err(e) = created {
            self.status = format!("요청 파일을 만들지 못했습니다: {e}");
            return;
        }
        self.open_file(file.clone());
        let target = real_path(&file);
        let Some(i) = self.docs.iter().position(|d| d.path == target) else {
            return;
        };
        let (block, request_line) = crate::http_ui::request_block(controller, path, methods);
        let find = |text: &str| text.lines().position(|l| l.trim() == request_line);
        let doc = &mut self.docs[i];
        let line = match find(&doc.buffer.text()) {
            Some(line) => line,
            None => {
                let text = doc.buffer.text();
                let gap = if text.is_empty() || text.ends_with("\n\n") {
                    ""
                } else if text.ends_with('\n') {
                    "\n"
                } else {
                    "\n\n"
                };
                doc.buffer
                    .set_selection(Selection::caret(doc.buffer.len_chars()));
                doc.buffer.insert(&format!("{gap}{block}"), Instant::now());
                find(&doc.buffer.text()).unwrap_or(0)
            }
        };
        let pos = doc.buffer.line_col_to_pos(line, 0);
        doc.buffer.set_selection(Selection::caret(pos));
        doc.view.reveal_cursor();
        self.focus_editor = true;
    }

    /// 플러그인이 시킨 일을 한다. 창 배치를 바꾸므로 창을 다 그린 뒤에 부른다.
    fn apply_plugin_actions(&mut self) {
        use ferrite_plugin::Action;
        for (plugin, action) in self.plugins.take_actions() {
            let name = self.plugins.name(plugin).to_owned();
            match action {
                Action::ReplaceSelection { text } => {
                    let doc = self
                        .active
                        .and_then(|i| self.docs.get_mut(i))
                        .filter(|d| d.notebook.is_none());
                    match doc {
                        Some(doc) => {
                            doc.buffer.insert(&text, Instant::now());
                            doc.view.reveal_cursor();
                            self.focus_editor = true;
                        }
                        None => self.status = format!("{name}: 바꿀 문서가 없습니다"),
                    }
                }
                Action::Message { text } => self.status = format!("{name}: {text}"),
                Action::ShowPanel { panel } => {
                    if self.plugins.select(plugin, &panel) {
                        dock::show(&mut self.layout, Pane::Plugins);
                    } else {
                        self.status = format!("{name}: 없는 패널입니다: {panel}");
                    }
                }
                Action::Unknown => {}
            }
        }
    }

    /// 언어 서버 설치·삭제를 시작한다. 지울 때는 실행 중인 서버를 먼저 내린다(Windows는
    /// 실행 중인 파일을 못 지운다). 설치는 그대로 두고 끝난 뒤 새 실행 파일로 다시 띄운다.
    fn start_server_action(&mut self, action: ServerAction, ctx: &egui::Context) {
        if let ServerAction::Uninstall(server) = &action {
            self.hub.stop(server.name);
        }
        self.servers.start(action, ctx);
    }

    /// 끝난 설치·삭제를 알리고, 그 서버를 쓰던 언어를 다시 띄우게 한다.
    fn finish_server_jobs(&mut self) {
        for done in self.servers.poll() {
            self.hub.stop(done.server.name);
            // jdt.ls 번들(java-debug)은 jdt.ls를 다시 띄워야 싣거나 뺀다.
            if done.server.launch == ferrite_lsp::catalog::Launch::JdtlsBundle {
                self.hub.stop(JDTLS);
            }
            self.status = match done.result {
                Ok(()) => format!("{} {}를 마쳤습니다", done.server.name, done.verb),
                Err(e) => format!("{} {} 실패: {e}", done.server.name, done.verb),
            };
        }
    }

    /// 열린 문서를 언어 서버와 맞추고, 서버에서 온 진단·메시지를 반영한다.
    fn sync_language_servers(&mut self) {
        self.hub.set_root(self.tree.as_ref().map(FileTree::root));
        // 트리의 감시(`FsWatcher`)는 펼친 폴더만 본다. 펼치지 않은 하위 폴더의 빌드 설정(`rs/.cargo/config.toml` 등)이
        // 바뀐 것은 프로젝트 전체를 보는 이 감시로 알린다.
        let disk = self.hub.forward_disk_changes();
        if let Some(tree) = &mut self.tree {
            tree.changed(&disk);
        }
        self.hub.set_json_schemas(&self.settings.json_schemas);
        for doc in &mut self.docs {
            if let Some(lang) = doc.lang {
                self.hub.sync(&doc.path, lang, &doc.buffer, &mut doc.lsp);
            }
        }
        for update in self.hub.process_events() {
            match update {
                HubUpdate::Diagnostics {
                    path,
                    server,
                    pulled,
                    diagnostics,
                    encoding,
                } => {
                    if let Some(doc) = self.docs.iter_mut().find(|d| d.path == path) {
                        let rope = doc.buffer.rope();
                        doc.lsp
                            .set_problems(server, pulled, rope, &diagnostics, encoding);
                    }
                }
                HubUpdate::Message(message) => self.status = message,
                HubUpdate::Response {
                    lang,
                    server,
                    id,
                    result,
                    encoding,
                } => self.on_lsp_response(lang, server, id, result, encoding),
                HubUpdate::ApplyEdit {
                    server,
                    id,
                    edits,
                    encoding,
                } => {
                    self.apply_workspace_edit(server, edits, encoding);
                    self.hub
                        .reply(server, id, serde_json::json!({ "applied": true }));
                }
                HubUpdate::Outline {
                    path,
                    result,
                    encoding,
                } => self.outline.receive(&path, &result, encoding),
                HubUpdate::InlayHints {
                    path,
                    version,
                    result,
                    encoding,
                } => {
                    // 그사이 고쳤으면 위치가 맞지 않아 버린다(판이 바뀌어 곧 다시 묻는다).
                    if let Some(doc) = self
                        .docs
                        .iter_mut()
                        .find(|d| d.path == path && d.buffer.version() == version)
                    {
                        let hints = ferrite_lsp::features::parse_inlay_hints(
                            &result,
                            doc.buffer.rope(),
                            encoding,
                        );
                        doc.inlay_hints = Some(editor_view::InlayHints::new(&doc.buffer, hints));
                    }
                }
                HubUpdate::WorkspaceSymbols {
                    generation,
                    server,
                    result,
                    encoding,
                } => {
                    self.symbol_search.receive(generation, &result, encoding);
                    self.endpoints
                        .receive(generation, server, &result, encoding);
                }
            }
        }
        self.ask_symbols();
    }

    fn show_outline(&mut self) {
        dock::show_beside(&mut self.layout, Pane::Outline, Pane::Project);
        self.outline.focus = true;
    }

    /// 활성 문서의 인레이 힌트를 묻는다. 고치는 동안은 잠깐 멈춘 뒤에, 서버가 다시 물으라고 하면 그때 묻는다.
    /// 물을 서버가 없으면 잠시 뒤 다시 본다(서버가 늦게 준비된다).
    fn ask_inlay_hints(&mut self, ctx: &egui::Context) {
        if !self.settings.inlay_hints {
            // 끄면 받아 둔 것도 버린다. 다시 켜면 처음부터 묻는다.
            for doc in &mut self.docs {
                doc.inlay_hints = None;
                doc.inlay_key = None;
            }
            return;
        }
        let refreshes = self.hub.inlay_refreshes();
        let Some(doc) = self
            .active
            .and_then(|i| self.docs.get_mut(i))
            .filter(|d| d.notebook.is_none())
        else {
            return;
        };
        let Some(lang) = doc.lang else {
            return;
        };
        let key = (doc.buffer.version(), refreshes);
        if doc.inlay_key == Some(key) {
            return;
        }
        let seen = (doc.path.clone(), key);
        let waited = match &self.inlay_seen {
            Some((at_key, at)) if *at_key == seen => at.elapsed(),
            _ => {
                self.inlay_seen = Some((seen.clone(), Instant::now()));
                Duration::ZERO
            }
        };
        if waited < INLAY_DEBOUNCE {
            ctx.request_repaint_after(INLAY_DEBOUNCE - waited);
            return;
        }
        if self
            .hub
            .inlay_hints(&doc.path, lang, &doc.buffer, &mut doc.lsp)
        {
            doc.inlay_key = Some(key);
        } else {
            // 여기서 다시 그리기를 예약하지 않는다(힌트를 주는 서버가 없는 파일에서 쉬는 앱이 계속 깨어난다).
            // 서버가 준비되면 그 알림이 화면을 깨운다.
            self.inlay_seen = Some((seen, Instant::now()));
        }
    }

    /// 보이는 개요·엔드포인트 창에 필요한 기호를 묻는다.
    fn ask_symbols(&mut self) {
        if dock::is_shown(&self.layout, Pane::Outline) {
            let doc = self
                .active
                .and_then(|i| self.docs.get_mut(i))
                .filter(|d| d.notebook.is_none());
            let key = doc.as_ref().map(|d| (d.path.clone(), d.buffer.version()));
            if self.outline.due(key.clone())
                && let (Some(doc), Some(key)) = (doc, key)
            {
                let sent = doc.lang.is_some_and(|lang| {
                    self.hub.outline(&doc.path, lang, &doc.buffer, &mut doc.lsp)
                });
                self.outline.asked(key, sent);
            }
        }
        // 창을 처음 열 때, 그리고 Java 파일이 바뀌면(편집한 내용이 서버에 가거나 디스크에서 바뀌면) 묻는다.
        let changes = self.hub.java_changes();
        if dock::is_shown(&self.layout, Pane::Endpoints) && self.endpoints.due(changes) {
            self.hub.ensure_builtin();
            let (generation, asked) = self.hub.workspace_symbols("@/");
            self.endpoints.started(generation, asked, changes);
        }
    }

    /// "문제" 창: 현재 문서의 진단, 프로젝트의 정적 분석(SARIF) 또는 의존성 취약점. 항목을 누르면 그
    /// 위치로 이동한다.
    fn problems_panel(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.problems_view, ProblemsView::File, "이 파일");
            ui.selectable_value(
                &mut self.problems_view,
                ProblemsView::Sarif,
                format!("정적 분석 ({})", self.sarif.findings().len()),
            );
            ui.selectable_value(
                &mut self.problems_view,
                ProblemsView::Vuln,
                format!("취약점 ({})", self.vuln.findings().len()),
            );
        });
        if self.problems_view != ProblemsView::File {
            let root = self.tree.as_ref().map(|t| t.root().to_path_buf());
            let go = if self.problems_view == ProblemsView::Sarif {
                self.sarif.ui(ui, root.as_deref()).map(
                    |crate::sarif_ui::SarifAction::Go(path, line, column)| (path, line, column),
                )
            } else {
                self.vuln
                    .ui(ui, root.as_deref())
                    .map(|crate::vuln_ui::VulnAction::Go(path, line)| (path, line, 0))
            };
            if let Some((path, line, column)) = go {
                self.open_file(path.clone());
                if let Some(i) = self.active.filter(|&i| self.docs[i].path == path) {
                    let doc = &mut self.docs[i];
                    let pos = doc.buffer.line_col_to_pos(line, column);
                    doc.buffer.move_to(pos, false);
                    doc.view.reveal_cursor();
                    self.focus_editor = true;
                }
            }
            return;
        }
        let Some(index) = self.active else {
            ui.weak("열린 파일이 없습니다");
            return;
        };
        let mut jump = None;
        let doc = &self.docs[index];
        ui.strong(format!("문제 — {}", doc.name()));
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                if doc.lsp.problems.is_empty() {
                    ui.weak("문제가 없습니다");
                }
                for problem in &doc.lsp.problems {
                    let start = problem.range.start.min(doc.buffer.len_chars());
                    let (line, col) = doc.buffer.pos_to_line_col(start);
                    let message = problem.message.lines().next().unwrap_or_default();
                    let text = egui::RichText::new(format!(
                        "{}:{}  [{}] {message}",
                        line + 1,
                        col + 1,
                        problem.severity.label()
                    ))
                    .color(editor_view::severity_color(ui.visuals(), problem.severity));
                    if ui.selectable_label(false, text).clicked() {
                        jump = Some(start);
                    }
                }
            });
        if let Some(pos) = jump {
            let doc = &mut self.docs[index];
            doc.buffer.move_to(pos, false);
            doc.view.reveal_cursor();
            self.focus_editor = true;
        }
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let mut restart = None;
        let mut install = None;
        egui::Panel::bottom("status_bar").show(ui, |ui| {
            let narrow = ui.available_width() < 1000.0;
            if narrow {
                ui.add(egui::Label::new(&self.status).truncate());
            }
            let mut items = |ui: &mut egui::Ui| {
                self.updater.status_ui(ui);
                if let Some(doc) = self.active.map(|i| &mut self.docs[i]) {
                    let count = |s| {
                        doc.lsp
                            .problems
                            .iter()
                            .chain(&doc.analysis_problems)
                            .filter(|p| p.severity == s)
                            .count()
                    };
                    let (errors, warnings) = (count(Severity::Error), count(Severity::Warning));
                    if ui
                        .selectable_label(
                            dock::is_shown(&self.layout, Pane::Problems),
                            format!("오류 {errors} · 경고 {warnings}"),
                        )
                        .on_hover_text("문제 목록 보기/숨기기")
                        .clicked()
                    {
                        dock::toggle(&mut self.layout, Pane::Problems);
                    }
                    if let Some(lang) = doc.lang
                        && let Some((server, state)) = self.hub.status(&doc.path, lang)
                    {
                        let name = server.name;
                        match state {
                            ServerState::Starting => {
                                ui.label(format!("{name}: 준비 중…"));
                            }
                            // 서버가 진행을 알리는 일(jdt.ls의 Maven 가져오기, rust-analyzer의 색인 등)이
                            // 있으면 그것을 보인다. rust-analyzer는 작업 공간을 읽는 동안 기능 요청에 빈
                            // 결과를 주므로, 진행 알림이 없어도 할 일이 남았으면 "색인 중"이다. 긴 글은
                            // 줄이고 전체와 서버가 붙인 설명은 걸면 보인다.
                            ServerState::Ready => {
                                let activity = self.hub.activity(&doc.path, lang);
                                let task = self.hub.task(&doc.path, lang).map(|t| t.label());
                                let text = match &task {
                                    Some(task) => format!("{name}: {}…", shorten(task, 40)),
                                    None if activity.is_some_and(|a| !a.quiescent) => {
                                        format!("{name}: 색인 중…")
                                    }
                                    None => format!("{name}: 준비됨"),
                                };
                                let hover: Vec<&str> = task
                                    .as_deref()
                                    .into_iter()
                                    .chain(activity.and_then(|a| a.message.as_deref()))
                                    .collect();
                                let label = ui.label(text);
                                if !hover.is_empty() {
                                    label.on_hover_text(hover.join("\n"));
                                }
                            }
                            ServerState::NotInstalled => {
                                if let Some(progress) = self.servers.progress_text(name) {
                                    ui.label(format!("{name}: {progress}"));
                                } else if ferrite_lsp::install::installable(server) {
                                    let hint = install_hint(server);
                                    if ui
                                        .button(format!("{name} 설치"))
                                        .on_hover_text(format!(
                                            "언어 서버가 없습니다. Ferrite가 {name} {}을(를) \
                                             설치합니다({hint}). 도구 > 언어 서버에서 관리",
                                            server.version
                                        ))
                                        .clicked()
                                    {
                                        install = Some(server);
                                    }
                                } else {
                                    ui.label(format!("{name}: 설치 안 됨"))
                                        .on_hover_text(format!(
                                            "PATH에서 {name}을(를) 찾지 못했고, \
                                             이 OS·CPU용 배포본도 없습니다"
                                        ));
                                }
                            }
                            ServerState::Restarting(reason) => {
                                ui.label(format!("{name}: 다시 시작하는 중…"))
                                    .on_hover_text(reason.as_str());
                            }
                            ServerState::Failed(reason) => {
                                let text =
                                    egui::RichText::new(format!("{name}: 오류 (눌러서 다시 시작)"))
                                        .color(ui.visuals().error_fg_color);
                                if ui.link(text).on_hover_text(reason.as_str()).clicked() {
                                    restart = Some((doc.path.clone(), lang));
                                }
                            }
                        }
                    }
                    let before = (doc.encoding, doc.line_ending);
                    egui::ComboBox::new("line_ending", "줄바꿈")
                        .selected_text(doc.line_ending.label())
                        .show_ui(ui, |ui| {
                            for le in LineEnding::ALL {
                                ui.selectable_value(&mut doc.line_ending, le, le.label());
                            }
                        });
                    egui::ComboBox::new("encoding", "인코딩")
                        .selected_text(doc.encoding.label())
                        .show_ui(ui, |ui| {
                            for enc in Encoding::ALL {
                                ui.selectable_value(&mut doc.encoding, enc, enc.label());
                            }
                        })
                        .response
                        .on_hover_text("저장할 때 사용할 인코딩");
                    if (doc.encoding, doc.line_ending) != before {
                        doc.format_changed = true;
                    }
                    let indent = ui.label(match doc.indent {
                        Indent::Tabs => "탭".to_owned(),
                        Indent::Spaces(n) => format!("공백: {n}"),
                    });
                    if !doc.editorconfig.files.is_empty() {
                        let files: Vec<String> = doc
                            .editorconfig
                            .files
                            .iter()
                            .map(|f| f.display().to_string())
                            .collect();
                        indent.on_hover_text(format!("EditorConfig: {}", files.join(", ")));
                    }
                    ui.label(match (doc.lang, &doc.syntax, &doc.ext) {
                        (Some(lang), Some(_), _) => lang.name().to_owned(),
                        (Some(lang), None, _) => {
                            format!("{} (대용량: 구문 강조 꺼짐)", lang.name())
                        }
                        (None, _, Some(ext))
                            if doc.textmate.is_none() && ext.grammar().is_some() =>
                        {
                            format!("{} (대용량: 구문 강조 꺼짐)", ext.name)
                        }
                        (None, _, Some(ext)) => ext.name.clone(),
                        (None, _, None) => "일반 텍스트".to_owned(),
                    });
                    let (line, col) = doc.buffer.pos_to_line_col(doc.buffer.selection().head);
                    let picked = match doc.buffer.picked() {
                        (0, ..) => String::new(),
                        (1, 1, chars) => format!(" ({chars}자 고름)"),
                        (1, lines, chars) => format!(" ({lines}줄, {chars}자 고름)"),
                        (places, _, chars) => format!(" ({places}곳, {chars}자 고름)"),
                    };
                    let place = ui.label(format!("줄 {}, 열 {}{picked}", line + 1, col + 1));
                    if !picked.is_empty() {
                        place.on_hover_ui(|ui| {
                            ui.label(byte_lengths(&doc.buffer.selected_text()));
                        });
                    }
                }
                self.git.status_bar(ui);
                // 남은 폭에 상태 메시지를 둔다. 길면 말줄임으로 잘라 오른쪽 항목과 겹치지 않게 한다.
                if !narrow {
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(egui::Label::new(&self.status).truncate());
                    });
                }
            };
            // 창이 좁으면 항목이 줄을 다 써 상태 메시지가 사라진다. 메시지를 윗줄에 따로 두고 항목은 넘치면 줄을 바꾼다
            // (오른쪽부터 놓는 배치는 줄을 바꾸면 패널이 그만큼 커지지 않아 왼쪽부터 놓는다).
            if narrow {
                ui.horizontal_wrapped(|ui| {
                    // 이름표 가운데("줄 1, 열 / 1")에서 꺾지 않고 통째로 다음 줄로 보낸다.
                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                    items(ui);
                });
            } else {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), items);
            }
        });
        if let Some((path, lang)) = restart {
            self.hub.restart(&path, lang);
        }
        if let Some(server) = install {
            let ctx = ui.ctx().clone();
            let action = ServerAction::Install {
                server,
                files: Vec::new(),
            };
            self.start_server_action(action, &ctx);
        }
    }

    fn project_panel(&mut self, ui: &mut egui::Ui) {
        let mut tree_action = None;
        let mut pick_folder = false;
        egui::ScrollArea::both()
            .auto_shrink(false)
            .show(ui, |ui| match &mut self.tree {
                Some(tree) => {
                    tree_action = tree.ui(ui);
                }
                None => {
                    pick_folder = ui.button("폴더 열기…").clicked();
                }
            });
        if pick_folder {
            self.open_folder_dialog();
        }
        if let Some(action) = tree_action {
            // Ctrl(macOS는 Cmd)을 누른 채 연 파일은 옆 에디터에 연다(나눠 있지 않으면 나눠서).
            if matches!(action, TreeAction::Open(_)) && editor_view::click_modifiers(ui).command {
                self.focus_other_pane();
            }
            self.handle_tree_action(action);
        }
    }

    /// 자동완성 팝업·코드 액션 메뉴가 열려 있으면 이동·적용·닫기 키를 에디터보다 먼저 가로챈다.
    fn handle_popup_keys(&mut self, ctx: &egui::Context) {
        let pressed = |key| ctx.input_mut(|i| i.consume_key(Modifiers::NONE, key));
        if let Some(menu) = &mut self.actions {
            if pressed(Key::ArrowDown) {
                menu.move_selection(true);
            }
            if pressed(Key::ArrowUp) {
                menu.move_selection(false);
            }
            if pressed(Key::Escape) {
                self.close_actions();
            } else if pressed(Key::Enter)
                && let Some(menu) = self.close_actions()
            {
                self.run_code_action(menu);
            }
            return;
        }
        if self.completion.is_none() {
            return;
        }
        if pressed(Key::Escape) {
            self.close_completion();
            return;
        }
        if pressed(Key::Enter) || pressed(Key::Tab) {
            self.accept_completion();
            return;
        }
        if let Some(popup) = &mut self.completion {
            if pressed(Key::ArrowDown) {
                popup.move_selection(true);
            }
            if pressed(Key::ArrowUp) {
                popup.move_selection(false);
            }
        }
    }

    /// 에디터를 그린 뒤 언어 서버 기능을 이어 붙인다: Ctrl+클릭 정의 이동, 입력에 따른
    /// 자동완성 요청·다시 거르기, 팝업 그리기, 마우스가 머물면 호버 요청.
    fn after_editor(&mut self, ctx: &egui::Context, frame: EditorFrame) {
        let Some(i) = self.active else {
            return;
        };
        if let Some(pos) = frame.ctrl_click {
            self.lsp_request(LspRequest::Definition, pos);
        }
        let lang = self.docs[i].lang;
        // 매퍼 XML은 스키마를 읽었으면 언어 서버 없이도 DB 표·열을 자동 완성한다.
        let server_ready = lang.is_some_and(|l| {
            matches!(
                self.hub.status(&frame.path, l),
                Some((_, ServerState::Ready))
            ) || (l == Lang::Xml && !self.schema.tables().is_empty())
        });
        // 커서가 여럿이면 자동 완성을 띄우지 않는다(고른 것은 주 커서에만 들어간다).
        let single = self.docs[i].buffer.extra_selections().is_empty();
        if !single {
            self.completion = None;
        }
        if frame.focused
            && server_ready
            && single
            && let (Some(lang), Some(last)) = (lang, frame.typed.chars().last())
        {
            let pos = self.docs[i].buffer.selection().head;
            let popup_open = self
                .completion
                .as_ref()
                .is_some_and(|p| p.path == frame.path);
            let incomplete = self.completion.as_ref().is_some_and(|p| p.incomplete);
            if self
                .hub
                .trigger_characters(&frame.path, lang)
                .contains(&last)
            {
                self.lsp_request(LspRequest::Completion(Some(last)), pos);
            } else if crate::lsp_ui::is_identifier_char(last) && (!popup_open || incomplete) {
                self.lsp_request(LspRequest::Completion(None), pos);
            }
        }
        if let Some(popup) = &mut self.completion {
            let doc = &self.docs[i];
            // 여기서는 요청을 버리지 않는다: 같은 프레임에 막 보낸 새 요청(미완성 목록 갱신)일 수 있다.
            if popup.path != doc.path || !popup.refilter(&doc.buffer) {
                self.completion = None;
            }
        }
        if let Some(popup) = &mut self.completion
            && popup.ui(ctx, frame.cursor_rect.left_bottom())
        {
            self.accept_completion();
            self.focus_editor = true;
        }
        if self.actions.as_ref().is_some_and(|m| m.path != frame.path) {
            self.actions = None;
        }
        if let Some(menu) = &mut self.actions
            && menu.ui(ctx, frame.cursor_rect.left_bottom())
            && let Some(menu) = self.close_actions()
        {
            self.run_code_action(menu);
            self.focus_editor = true;
        }
        match frame.hover_pos {
            None => self.hover = None,
            Some(pos) => {
                let same = self
                    .hover
                    .as_ref()
                    .is_some_and(|h| h.path == frame.path && h.pos == pos);
                if !same {
                    self.hover = Some(HoverState {
                        path: frame.path.clone(),
                        pos,
                        since: Instant::now(),
                        requested: false,
                        text: None,
                    });
                }
                if let Some(hover) = &mut self.hover
                    && !hover.requested
                {
                    if hover.since.elapsed() >= HOVER_DELAY {
                        hover.requested = true;
                        self.lsp_request(LspRequest::Hover, pos);
                    } else {
                        ctx.request_repaint_after(HOVER_DELAY);
                    }
                }
            }
        }
    }

    /// "참조" 창(정의·참조 찾기 결과). 항목을 누르면 그 위치로 이동한다.
    fn references_panel(&mut self, ui: &mut egui::Ui) {
        let Some(list) = &self.references else {
            ui.weak("결과가 없습니다");
            return;
        };
        let mut jump = None;
        ui.strong(&list.title);
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                for (n, item) in list.items.iter().enumerate() {
                    if ui
                        .selectable_label(false, egui::RichText::new(&item.label).monospace())
                        .clicked()
                    {
                        jump = Some(n);
                    }
                }
            });
        if let Some(n) = jump {
            let item = &list.items[n];
            let (path, range, encoding) =
                (item.target.path.clone(), item.target.range, list.encoding);
            let beside = editor_view::click_modifiers(ui).command;
            self.open_listed(beside, &path, range, encoding);
        }
    }

    /// 에디터 창(`second`면 나눈 오른쪽). 포커스가 있는 쪽이 `active`를, 다른 쪽이 `split.other`를
    /// 보인다. 포커스가 없는 쪽은 찾기·자동완성·git blame·이동 기록 같은 것을 하지 않고 그리기만 한다.
    fn editor(&mut self, ui: &mut egui::Ui, second: bool) {
        let focus = self.split.as_ref().map_or(!second, |s| s.right == second);
        let shown = match focus {
            true => self.active,
            false => self.split.as_ref().and_then(|s| s.other),
        };
        if focus {
            self.handle_popup_keys(ui.ctx());
        }
        // 포커스가 없는 쪽이 같은 문서를 보이면 그쪽의 커서·화면 상태로 그리고 끝나면 되돌린다.
        let aside = shown.filter(|_| !focus && shown == self.active);
        if let Some(i) = aside {
            self.swap_aside(i);
        }
        // 에디터가 처리하기 전에 이번 프레임에 입력된 글자를 본다(자동완성 트리거 판단용).
        let typed: String = ui.input(|i| {
            i.events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::Text(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect()
        });
        let mut frame = None;
        let mut close = None;
        let mut find_action = None;
        let mut reload = false;
        // 스크린리더가 에디터를 "현재 탭 이름"으로 읽도록 에디터를 활성 탭에 연결한다.
        let mut active_tab = None;
        let mut gutter_click = None;
        let mut run_request = None;
        let mut jsconfig_action = None;
        // 포커스가 없던 쪽에서 고른 탭이나 누른 에디터.
        let mut picked = None;
        let mut tab_menu = None;
        let mut menu_command = None;
        let modal = self.modal_open();
        // 끌어 놓은 탭(옮길 탭, 놓은 자리의 탭).
        let mut moved = None;
        let mut grabbed = false;
        // 창 배치가 바뀌어도(참조·터미널 창이 열리는 등) 스크롤과 포커스가 남게 식별자를 배치와 떼어 둔다.
        let scope = egui::UiBuilder::new().scope_id(egui::Id::unique(match second {
            true => "editor2",
            false => "editor",
        }));
        ui.scope_builder(scope, |ui| {
            let last_seen = ui.scope_id().with("shown tab");
            let width = ui.available_width();
            // 스크롤 막대는 마우스를 올리면 굵어져 탭의 아래쪽을 덮고 클릭을 가로챈다. 숨기고 휠로 민다.
            ui.style_mut().always_scroll_the_only_direction = true;
            egui::ScrollArea::horizontal()
                .id_salt("tabs")
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let mut rects = Vec::new();
                        let mut dropped = None;
                        let start = ui.min_rect().left();
                        for (i, doc) in self.docs.iter().enumerate() {
                            let title = match doc.pinned {
                                true => format!("◆ {}", doc.title()),
                                false => doc.title(),
                            };
                            let tab = egui::Button::selectable(shown == Some(i), title)
                                .sense(egui::Sense::click_and_drag());
                            let tab = ui.add(tab).on_hover_text(doc.path.display().to_string());
                            rects.push(tab.rect);
                            if tab.dragged() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                            }
                            if tab.drag_stopped() {
                                dropped = Some(i);
                            }
                            if shown == Some(i) {
                                active_tab = Some(tab.id);
                                // 고른 탭, 탭 줄 안의 자리와 폭(`●`·`◆`가 붙거나 앞의 탭이 바뀐다), 창의 폭이 바뀌면 그 탭이
                                // 보이게 민다. 그대로면 휠로 밀어 둔 자리를 둔다.
                                let place = [tab.rect.left() - start, tab.rect.right() - start, width];
                                let seen = (doc.path.clone(), place.map(|x| x.round() as i32));
                                if ui.data_mut(|d| d.get_temp(last_seen).as_ref() != Some(&seen)) {
                                    ui.data_mut(|d| d.insert_temp(last_seen, seen));
                                    tab.scroll_to_me(None);
                                }
                            }
                            if tab.clicked() {
                                picked = Some(i);
                            }
                            if tab.middle_clicked() || ui.small_button("×").clicked() {
                                close = Some(i);
                            }
                            tab.context_menu(|ui| {
                                let pin = match doc.pinned {
                                    true => "고정 풀기",
                                    false => "탭 고정",
                                };
                                let items = [
                                    ("닫기", TabMenu::Close),
                                    (pin, TabMenu::Pin),
                                    ("다른 탭 모두 닫기", TabMenu::CloseOthers),
                                    ("옆 에디터에 열기", TabMenu::Beside),
                                    ("트리에서 보기", TabMenu::Reveal),
                                    ("경로 복사", TabMenu::CopyPath),
                                    ("상대 경로 복사", TabMenu::CopyRelative),
                                ];
                                for (label, item) in items {
                                    if ui.button(label).clicked() {
                                        tab_menu = Some((i, item));
                                        ui.close();
                                    }
                                }
                            });
                        }
                        // 놓은 자리: 놓은 곳보다 오른쪽 끝이 먼저 나오는 탭(끝을 넘으면 마지막).
                        if let (Some(from), Some(pos)) =
                            (dropped, ui.ctx().input(|i| i.pointer.latest_pos()))
                        {
                            let to = rects
                                .iter()
                                .position(|r| pos.x <= r.max.x)
                                .unwrap_or(rects.len() - 1);
                            moved = Some((from, to));
                        }
                    });
                });
            ui.separator();

            let Some(doc) = shown.map(|i| &mut self.docs[i]) else {
                ui.centered_and_justified(|ui| ui.label("열린 파일이 없습니다"));
                return;
            };
            let place = |doc: &Document| crate::nav_history::Place::of(&doc.path, &doc.buffer);
            if focus {
                self.history.arrive(place(doc));
            }
            if doc.external_change {
                ui.horizontal(|ui| {
                    ui.colored_label(
                        ui.visuals().warn_fg_color,
                        "디스크의 파일이 바뀌었습니다. 저장하지 않은 변경이 있습니다.",
                    );
                    reload = ui
                        .button("디스크 내용으로 다시 불러오기 (내 변경 버림)")
                        .clicked();
                    if ui.button("무시 (저장하면 디스크 내용을 덮어씀)").clicked() {
                        doc.external_change = false;
                    }
                });
                ui.separator();
            }
            // JS 언어 서버가 jQuery 같은 전역 라이브러리를 모르는 웹 프로젝트면 jsconfig.json을 만들자고 한다.
            if focus && let Some(root) = self.tree.as_ref().map(|t| t.root()) {
                if self.jsconfig.as_ref().is_none_or(|(path, _)| *path != doc.path) {
                    self.jsconfig = Some((
                        doc.path.clone(),
                        ferrite_core::web::jsconfig_target(root, &doc.path)
                            .map(|(project, dir)| (project.to_path_buf(), dir)),
                    ));
                }
                if let Some((_, Some((project, dir)))) = &self.jsconfig
                    && !self.jsconfig_dismissed.contains(root)
                {
                    ui.horizontal_wrapped(|ui| {
                        ui.colored_label(
                            ui.visuals().warn_fg_color,
                            "jsconfig.json이 없어 JS 언어 서버가 다른 스크립트의 전역 함수와 jQuery 같은 라이브러리를 모릅니다(자동완성·정의 이동).",
                        );
                        if ui
                            .button("jsconfig.json 만들기")
                            .on_hover_text(format!(
                                "{}의 스크립트를 한 프로젝트로 묶는다. 언어 서버가 라이브러리 파일 이름을 보고 타입 정보(@types)를 인터넷에서 받는다",
                                ferrite_core::web::shown_web_dir(root, project, dir)
                            ))
                            .clicked()
                        {
                            jsconfig_action = Some(true);
                        }
                        if ui.button("닫기").clicked() {
                            jsconfig_action = Some(false);
                        }
                    });
                    ui.separator();
                }
            }
            if let Some(notebook) = doc.notebook.as_mut() {
                if notebook.ui(ui, &mut doc.buffer, &doc.path) {
                    return;
                }
                if ui.button("노트북 보기").clicked() {
                    notebook.show_json = false;
                }
            }
            if focus && let Some(find) = &mut self.find {
                find.refresh(&doc.path, &doc.buffer);
                find_action = find.ui(ui, &doc.buffer);
                ui.separator();
            }
            let generation = self.git.generation();
            let key = (doc.buffer.version(), generation);
            if doc.git_key != Some(key) {
                doc.git_marks = self.git.base(&doc.path).map_or_else(Vec::new, |base| {
                    ferrite_core::git::line_changes(base, &doc.buffer.text())
                });
                doc.git_key = Some(key);
            }
            let bookmarks = doc.buffer.marked_lines();
            let blame = if focus && doc.notebook.is_none() && self.settings.git_blame {
                let line = doc.buffer.pos_to_line_col(doc.buffer.selection().head).0;
                let note = self.git.blame_note(ui.ctx(), &doc.path, line, doc.buffer.version(), || {
                    text_file::encode(&TextContent {
                        text: doc.buffer.text(),
                        encoding: doc.encoding,
                        line_ending: doc.line_ending,
                    })
                    .unwrap_or_default()
                });
                note.map(|note| (line, note))
            } else {
                None
            };
            let analysis_key = (
                self.sarif.generation(),
                self.vuln.generation(),
                doc.buffer.version(),
            );
            if doc.analysis_key != Some(analysis_key) {
                let rope = doc.buffer.rope();
                doc.analysis_problems =
                    crate::sarif_ui::problems_for(self.sarif.findings(), &doc.path, rope);
                doc.analysis_problems.extend(crate::vuln_ui::problems_for(
                    self.vuln.findings(),
                    &doc.path,
                    rope,
                ));
                doc.analysis_key = Some(analysis_key);
            }
            // 언어 서버 진단과 정적 분석·취약점 결과를 위치 순으로 합친다(없으면 그대로).
            let merged: Vec<ferrite_lsp::problem::Problem>;
            let problems = if doc.analysis_problems.is_empty() {
                &doc.lsp.problems
            } else {
                let mut all = doc.lsp.problems.clone();
                all.extend(doc.analysis_problems.iter().cloned());
                // 같은 자리면 심각한 것을 나중에 그려 위에 보이게 한다.
                all.sort_by_key(|p| (p.range.start, std::cmp::Reverse(p.severity)));
                merged = all;
                &merged
            };
            if crate::http_ui::is_http_file(&doc.path)
                && doc
                    .http_runs
                    .as_ref()
                    .is_none_or(|(version, _)| *version != doc.buffer.version())
            {
                doc.http_runs = Some((
                    doc.buffer.version(),
                    crate::http_ui::run_lines(&doc.buffer.text()),
                ));
            }
            // 어댑터가 걸 수 없다고 한 중단점은 빈 점으로 보인다(디버그 중일 때).
            let marks: Vec<(usize, BreakpointMark)> = self
                .breakpoints
                .get(&doc.path)
                .into_iter()
                .flatten()
                .enumerate()
                .map(|(i, b)| {
                    let verified = self
                        .debugger
                        .breakpoint_state(&doc.path, i)
                        .is_none_or(|s| s.verified);
                    let mark = match (verified, &b.condition) {
                        (false, _) => BreakpointMark::Unverified,
                        (true, Some(_)) => BreakpointMark::Conditional,
                        (true, None) => BreakpointMark::Set,
                    };
                    (b.line.saturating_sub(1), mark)
                })
                .collect();
            let opts = EditorOptions {
                tab_size: doc.editorconfig.tab_width.unwrap_or(self.settings.tab_size),
                indent: doc.indent,
                comment_token: doc
                    .lang
                    .and_then(Lang::line_comment)
                    .or_else(|| doc.ext.as_ref()?.line_comment.as_deref()),
                brackets: brackets(&doc.ext),
                search_matches: self
                    .find
                    .as_ref()
                    .filter(|_| focus)
                    .map_or(&[], |f| f.matches()),
                problems,
                hover: self
                    .hover
                    .as_ref()
                    .filter(|h| h.path == doc.path)
                    .and_then(|h| Some((h.pos, h.text.as_deref()?))),
                line_changes: &doc.git_marks,
                breakpoints: &marks,
                debug_line: self
                    .debugger
                    .location()
                    .filter(|(path, _)| *path == doc.path)
                    .map(|(_, line)| line),
                run_lines: doc
                    .http_runs
                    .as_ref()
                    .map_or(&[], |(_, lines)| lines.as_slice()),
                read_only: self.debugger.is_stored(&doc.path),
                inlay_hints: doc.inlay_hints.as_ref(),
                bookmarks: &bookmarks,
                show_whitespace: self.settings.show_whitespace,
                line_note: blame.as_ref().map(|(line, note)| (*line, note.as_str())),
            };
            let id = ui.make_persistent_id(&doc.path);
            // 에디터가 Enter를 받기 전에 가로챈다.
            if focus
                && doc.http_runs.is_some()
                && ui.memory(|m| m.has_focus(id))
                && ui.input_mut(|i| self.keys.consume(i, Command::SendRequest))
            {
                let line = doc.buffer.pos_to_line_col(doc.buffer.selection().head).0;
                run_request = Some((doc.path.clone(), line));
            }
            // 메뉴를 닫는 Esc가 에디터에도 가면 고른 글자가 풀리고 포커스를 잃는다.
            let menu = id.with("menu");
            if egui::Popup::is_id_open(ui.ctx(), menu)
                && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
            {
                egui::Popup::close_id(ui.ctx(), menu);
                self.focus_editor = true;
            }
            // 대화상자의 입력칸에서 포커스를 뺏지 않는다. 닫히면 그때 가져온다.
            if focus && !modal && std::mem::take(&mut self.focus_editor) {
                self.focus_retry = 3;
            }
            if focus && self.focus_retry > 0 {
                self.focus_retry -= 1;
                ui.memory_mut(|m| m.request_focus(id));
                ui.ctx().request_repaint();
            }
            let styler: Option<&mut dyn Styler> = match (&mut doc.syntax, &mut doc.textmate) {
                (Some(s), _) => Some(s),
                (None, Some(t)) => Some(t),
                (None, None) => None,
            };
            let output = editor_view::show(ui, id, &mut doc.buffer, &mut doc.view, &opts, styler);
            let version = doc.buffer.version();
            if let Some((.., text)) = self
                .edit_notice
                .take_if(|(path, at, _)| *path == doc.path && *at != version)
                && self.status == text
            {
                self.status.clear();
                ui.ctx().request_repaint();
            }
            egui::Popup::menu(&output.response)
                .id(menu)
                .open_memory(output.menu_click.then_some(egui::SetOpenCommand::Bool(true)))
                .at_pointer_fixed()
                .show(|ui| {
                    let editable = !opts.read_only;
                    let selected = doc.buffer.selections().any(|s| !s.is_empty());
                    // 에디터는 다음 프레임에 단축키를 눌렀을 때와 같은 이벤트를 받는다.
                    for (label, key, request, enabled) in [
                        ("잘라내기", Key::X, ViewportCommand::RequestCut, selected && editable),
                        ("복사", Key::C, ViewportCommand::RequestCopy, selected),
                        ("붙여넣기", Key::V, ViewportCommand::RequestPaste, editable),
                    ] {
                        let key = egui::KeyboardShortcut::new(Modifiers::COMMAND, key);
                        let item = egui::Button::new(label)
                            .shortcut_text(ui.ctx().format_shortcut(&key));
                        if ui.add_enabled(enabled, item).clicked() {
                            ui.send_viewport_cmd(request);
                            self.focus_editor = true;
                        }
                    }
                    self.focus_editor |=
                        crate::sql_console::log_sql_item(ui, &doc.buffer.selected_text());
                    ui.separator();
                    for (command, enabled) in [
                        (Command::Definition, true),
                        (Command::References, true),
                        (Command::Rename, editable),
                    ] {
                        let item = egui::Button::new(command.label())
                            .shortcut_text(self.keys.text(ui.ctx(), command));
                        if ui.add_enabled(enabled, item).clicked() {
                            menu_command = Some(command);
                        }
                    }
                });
            if focus {
                self.history.stay(place(doc));
            }
            // 언어 확장 강조가 앞 줄을 다 세지 못했으면 다음 프레임에 이어 센다.
            if doc.textmate.as_ref().is_some_and(|t| t.is_pending()) {
                ui.ctx().request_repaint();
            }
            let focused = output.response.has_focus();
            let gained = output.response.gained_focus();
            if let Some(tab) = active_tab {
                output.response.labelled_by(tab);
            }
            if !focus {
                // 다른 쪽 에디터가 포커스를 받으면(누르거나 Tab) 다음 프레임부터 그쪽이 `active`다. 단축키로 포커스를
                // 옮긴 프레임에는 떠난 쪽에 아직 포커스가 남아 있으므로 새로 받은 것만 본다.
                grabbed = gained;
                return;
            }
            if focused {
                self.focus_retry = 0;
            }
            self.editor_focused |= focused;
            if let Some((line, secondary)) = output.gutter_click {
                gutter_click = Some((doc.path.clone(), line, secondary));
            }
            frame = Some(EditorFrame {
                path: doc.path.clone(),
                focused,
                cursor_rect: output.cursor_rect,
                hover_pos: output.hover_pos,
                ctrl_click: output.ctrl_click,
                typed,
            });
        });
        if let Some(i) = aside {
            self.swap_aside(i);
        }
        if grabbed || (picked.is_some() && !focus) {
            self.focus_pane(second);
        }
        if let Some(i) = picked {
            self.active = Some(i);
        }
        if let Some((from, to)) = moved {
            self.move_tab(from, to);
        }
        if let Some((i, item)) = tab_menu {
            let path = self.docs[i].path.clone();
            match item {
                TabMenu::Close => close = Some(i),
                TabMenu::Pin => self.toggle_pin(i),
                TabMenu::CloseOthers => self.close_others(i),
                // 이 탭이 든 쪽의 반대쪽에 연다.
                TabMenu::Beside => {
                    self.focus_pane(second);
                    self.focus_other_pane();
                    self.active = Some(i);
                }
                TabMenu::Reveal => self.reveal_in_tree(&path),
                TabMenu::CopyPath => ui.ctx().copy_text(path.display().to_string()),
                TabMenu::CopyRelative => {
                    let root = self.tree.as_ref().map(|t| t.root().to_path_buf());
                    let shown = root.and_then(|r| path.strip_prefix(r).ok().map(Path::to_path_buf));
                    ui.ctx()
                        .copy_text(shown.unwrap_or(path).display().to_string());
                }
            }
        }
        if let Some(frame) = frame {
            self.after_editor(ui.ctx(), frame);
        }
        if let Some(command) = menu_command {
            // 항목을 누르면 에디터가 포커스를 잃는다.
            self.focus_editor = true;
            self.run_command(ui.ctx(), command);
        }
        if let Some((path, line, secondary)) = gutter_click {
            self.on_gutter_click(path, line, secondary);
        }
        if let Some((path, line)) = run_request {
            self.http_task = Some(crate::http_ui::Task::Run { path, line });
        }
        match jsconfig_action {
            Some(true) => self.create_jsconfig(),
            Some(false) => {
                if let Some(root) = self.tree.as_ref().map(|t| t.root().to_path_buf()) {
                    self.jsconfig_dismissed.insert(root);
                }
            }
            None => {}
        }
        if let Some(action) = find_action {
            self.run_find_action(action);
        }
        if reload && let Some(i) = shown {
            let default_indent = self.settings.default_indent();
            let doc = &mut self.docs[i];
            self.status = match doc.reload(default_indent) {
                Ok(()) => format!("디스크에서 다시 불러왔습니다: {}", doc.name()),
                Err(e) => format!("다시 불러오기 실패: {e}"),
            };
        }
        if let Some(i) = close {
            self.request_close_tab(i);
        }
    }

    /// 창 닫기 요청을 가로채, 저장하지 않은 문서가 있으면 확인 대화상자로 넘긴다.
    fn intercept_close(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.viewport().close_requested())
            && !self.allow_close
            && self.docs.iter().any(Document::is_dirty)
        {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.pending_close = Some(PendingClose::App);
        }
    }

    fn pending_close_dialog(&mut self, ctx: &egui::Context) {
        let Some(pending) = &self.pending_close else {
            return;
        };
        let message = match pending {
            PendingClose::Tab(i) => {
                format!("'{}'의 변경 사항을 저장할까요?", self.docs[*i].name())
            }
            PendingClose::App => format!(
                "저장하지 않은 파일이 {}개 있습니다. 저장할까요?",
                self.docs.iter().filter(|d| d.is_dirty()).count()
            ),
        };
        let mut choice = None;
        let modal = egui::Modal::new(egui::Id::unique("pending_close")).show(ctx, |ui| {
            ui.heading("저장하지 않은 변경 사항");
            ui.label(message);
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("저장").clicked() {
                    choice = Some(CloseChoice::Save);
                }
                if ui.button("저장 안 함").clicked() {
                    choice = Some(CloseChoice::Discard);
                }
                if ui.button("취소").clicked() {
                    choice = Some(CloseChoice::Cancel);
                }
            });
        });
        if modal.should_close() && choice.is_none() {
            choice = Some(CloseChoice::Cancel);
        }
        let Some(choice) = choice else {
            return;
        };

        match (self.pending_close.take(), choice) {
            (_, CloseChoice::Cancel) | (None, _) => {}
            // 밖에서 바뀐 것을 이 창에서는 알 수 없다. 덮지 않고 그 파일을 보여 고르게 한다.
            (Some(PendingClose::Tab(i)), CloseChoice::Save) if self.docs[i].external_change => {
                self.active = Some(i);
                self.status = format!(
                    "닫지 않았습니다 · 밖에서 바뀌어 남긴 파일: {}",
                    self.docs[i].name()
                );
            }
            (Some(PendingClose::Tab(i)), CloseChoice::Save) => {
                if self.save(i) {
                    self.close_tab(i);
                }
            }
            (Some(PendingClose::Tab(i)), CloseChoice::Discard) => self.close_tab(i),
            (Some(PendingClose::App), CloseChoice::Save) => {
                // 하나라도 저장하지 못했거나 밖에서 바뀌어 남겼으면 종료하지 않고 그 파일을 보인다(사유는 상태바에).
                self.save_all();
                match self.docs.iter().position(Document::is_dirty) {
                    Some(left) => {
                        self.active = Some(left);
                        self.status = format!("끝내지 않았습니다 · {}", self.status);
                    }
                    None => {
                        self.allow_close = true;
                        ctx.send_viewport_cmd(ViewportCommand::Close);
                    }
                }
            }
            (Some(PendingClose::App), CloseChoice::Discard) => {
                self.allow_close = true;
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
        }
    }
}

/// 플러그인에 넘기는 활성 문서. 노트북은 버퍼가 JSON이라 넘기지 않는다.
fn plugin_doc(docs: &[Document], active: Option<usize>) -> Option<&Document> {
    docs.get(active?).filter(|d| d.notebook.is_none())
}

fn plugin_snapshot(docs: &[Document], active: Option<usize>) -> Option<crate::plugin_ui::Snapshot> {
    plugin_doc(docs, active).map(|d| crate::plugin_ui::Snapshot {
        path: d.path.clone(),
        language: d
            .lang
            .map(|l| l.name().to_owned())
            .or_else(|| d.ext.as_ref().map(|e| e.name.clone())),
        text: d.buffer.text(),
        selection: d.buffer.selected_text(),
    })
}

/// 창마다 앱의 해당 화면을 그린다. 그리는 동안 배치는 앱 밖에 있으므로 여기서 `layout`을 바꾸면
/// 사라진다(배치를 바꾸는 일은 단축키·메뉴·응답 처리처럼 창 밖에서 한다).
/// 에디터 탭의 오른쪽 클릭 메뉴.
#[derive(Clone, Copy)]
enum TabMenu {
    Close,
    Pin,
    CloseOthers,
    Beside,
    Reveal,
    CopyPath,
    CopyRelative,
}

/// 나눈 에디터의 상태. 포커스가 있는 쪽의 문서는 `active`다.
struct Split {
    /// 포커스가 없는 쪽이 보이는 문서.
    other: Option<usize>,
    /// 오른쪽(`Pane::Editor2`)에 포커스가 있는가.
    right: bool,
    /// 양쪽이 같은 문서를 볼 때 포커스가 없는 쪽의 화면 상태(커서는 버퍼가 따로 둔다).
    view: EditorState,
}

struct Dock<'a>(&'a mut FerriteApp);

impl egui_tiles::Behavior<Pane> for Dock<'_> {
    fn pane_ui(
        &mut self,
        ui: &mut egui::Ui,
        _tile: egui_tiles::TileId,
        pane: &mut Pane,
    ) -> egui_tiles::UiResponse {
        let app = &mut *self.0;
        egui::CentralPanel::default().show(ui, |ui| match pane {
            Pane::Project => app.project_panel(ui),
            Pane::Editor => app.editor(ui, false),
            Pane::Editor2 => app.editor(ui, true),
            Pane::Terminal => {
                let root = app.tree.as_ref().map(|t| t.root().to_path_buf());
                if let Some((frame, dir)) = app.terminal.ui(ui, root.as_deref()) {
                    app.open_console_link(&frame, &dir);
                }
            }
            Pane::Problems => app.problems_panel(ui),
            Pane::Search => app.find_in_files_panel(ui),
            Pane::References => app.references_panel(ui),
            Pane::Calls => app.calls_panel(ui),
            Pane::Debug => {
                if let Some(notice) = app.debugger.panel_ui(ui) {
                    app.on_debug_notice(notice);
                }
            }
            Pane::DebugConsole => {
                if let Some((frame, dir)) = app.debugger.console_ui(ui) {
                    app.open_console_link(&frame, &dir);
                }
            }
            Pane::Sql => app.sql.ui(ui, &app.db),
            Pane::Schema => {
                if let Some(action) = app.schema.ui(ui, &app.db) {
                    app.schema_action = Some(action);
                }
            }
            Pane::Outline => {
                if let Some((range, encoding)) = app.outline.ui(ui)
                    && let Some(path) = app.active.map(|i| app.docs[i].path.clone())
                {
                    app.navigate_to(&path, range, encoding);
                }
            }
            Pane::Endpoints => match app.endpoints.ui(ui) {
                Some(crate::symbols_ui::EndpointAction::Refresh) => app.endpoints.refresh(),
                Some(crate::symbols_ui::EndpointAction::Go((path, range, encoding))) => {
                    app.navigate_to(&path, range, encoding);
                }
                Some(crate::symbols_ui::EndpointAction::MakeRequest {
                    controller,
                    path,
                    methods,
                }) => {
                    app.http_task = Some(crate::http_ui::Task::Make {
                        controller,
                        path,
                        methods,
                    });
                }
                None => {}
            },
            Pane::Http => {
                if let Some(task) = app.http.ui(ui) {
                    app.http_task = Some(task);
                }
            }
            Pane::Agent => {
                let root = app.tree.as_ref().map(|t| t.root().to_path_buf());
                let mcp = app.mcp.agent_server();
                if let Some(action) = app.agent.ui(
                    ui,
                    root.as_deref(),
                    &app.settings.agents,
                    &app.settings.agent_mode,
                    mcp,
                ) {
                    app.agent_action(action);
                }
            }
            Pane::Tests => {
                let root = app.tree.as_ref().map(|t| t.root().to_path_buf());
                if let Some(crate::test_ui::TestAction::Go(path, line)) =
                    app.tests.ui(ui, root.as_deref())
                {
                    app.on_debug_notice(crate::debug_ui::DebugNotice::Reveal(path, line));
                }
            }
            Pane::Plugins => {
                let key =
                    plugin_doc(&app.docs, app.active).map(|d| (d.path.clone(), d.buffer.version()));
                app.plugins
                    .panel_ui(ui, key, || plugin_snapshot(&app.docs, app.active));
            }
        });
        egui_tiles::UiResponse::None
    }

    fn tab_title_for_pane(&mut self, pane: &Pane) -> egui::WidgetText {
        pane.title().into()
    }

    fn is_tab_closable(
        &self,
        tiles: &egui_tiles::Tiles<Pane>,
        tile_id: egui_tiles::TileId,
    ) -> bool {
        matches!(tiles.get(tile_id), Some(egui_tiles::Tile::Pane(pane)) if pane.closable())
    }

    fn on_tab_close(
        &mut self,
        tiles: &mut egui_tiles::Tiles<Pane>,
        tile_id: egui_tiles::TileId,
    ) -> bool {
        match tiles.get(tile_id) {
            Some(egui_tiles::Tile::Pane(Pane::Search)) => self.0.find_in_files.stop(),
            Some(egui_tiles::Tile::Pane(Pane::References)) => self.0.references = None,
            Some(egui_tiles::Tile::Pane(Pane::Calls)) => self.0.calls = None,
            Some(egui_tiles::Tile::Pane(Pane::Editor2)) => {
                // 창은 다 그린 뒤 `dock::hide`가 없앤다(에디터에 폭을 돌려준다).
                self.0.split = None;
                return false;
            }
            _ => {}
        }
        true
    }

    fn simplification_options(&self) -> egui_tiles::SimplificationOptions {
        // 창 하나만 있어도 탭 머리를 남겨, 끌어 옮길 손잡이와 창 이름을 보인다.
        egui_tiles::SimplificationOptions {
            all_panes_must_have_tabs: true,
            ..Default::default()
        }
    }
}

impl eframe::App for FerriteApp {
    fn on_exit(&mut self) {
        self.updater.on_exit();
        self.save_session();
        for i in 0..self.docs.len() {
            if !self.docs[i].is_dirty() {
                self.save_bookmarks(i);
            }
        }
        // 디버그 중이면 대상을 끝낸다(어댑터가 띄운 브라우저 등). 그 뒤 어댑터에서 받아 담아 둔 화면
        // 스크립트와 어댑터 임시 폴더를 지운다. 브라우저가 늦게 끝나 폴더를 쥐고 있으면 잠깐 기다린다.
        self.debugger.shutdown();
        self.tests.stop();
        // 셸을 끝내고 잠깐 기다린다(`TerminalPanel`의 drop).
        self.terminal = Default::default();
        let _ = std::fs::remove_dir_all(crate::test_ui::reports_dir());
        let _ = std::fs::remove_dir_all(crate::debug_ui::sources_dir());
        let scratch = ferrite_dap::adapters::scratch_dir();
        for _ in 0..20 {
            if !scratch.exists() || std::fs::remove_dir_all(&scratch).is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
        if let Some(path) = layout_path()
            && let Err(e) = dock::save(&path, &self.layout)
        {
            eprintln!("창 배치를 저장하지 못했습니다({}): {e}", path.display());
        }
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.title_bar.tick(ctx);
        self.git
            .tick(ctx, self.docs.iter().map(|d| d.path.clone()).collect());
        self.process_fs_events();
        self.process_debug_notices();
        // 테스트 창이 디버그로 띄운 테스트 JVM이 기다린다.
        if self.tests.take_attach_ready() {
            self.start_debug(&ferrite_core::test_at::jvm_attach_config(), ctx);
        }
        if let Some((case, tool, dir)) = self.tests.take_debug_request() {
            self.debug_test_from_results(case, tool, &dir, ctx);
        }
        self.finish_server_jobs();
        self.sync_language_servers();
        self.ask_inlay_hints(ctx);
        if dock::is_shown(&self.layout, Pane::Endpoints)
            && let Some(wait) = self.endpoints.until_due()
        {
            ctx.request_repaint_after(wait);
        }
        self.check_mapper_sql();
        self.updater.poll();
        let root = self.tree.as_ref().map(|t| t.root().to_path_buf());
        self.sarif.poll(ctx, root.as_deref());
        self.vuln.poll();
        if let Some(message) = self.on_save.poll() {
            self.status = message;
        }
        for action in self.agent.poll() {
            self.agent_action(action);
        }
        if self.mcp.due() {
            let snapshot = self.mcp_snapshot();
            self.mcp.publish(snapshot);
        } else if let Some(wait) = self.mcp.until_due() {
            ctx.request_repaint_after(wait);
        }
        if std::mem::take(&mut self.settings_changed) {
            let (settings, error) = load_settings();
            self.keys = Keymap::new(settings.keymap, &settings.keys);
            self.status = error
                .or_else(|| keys_error(&self.keys))
                .unwrap_or_else(|| "설정을 적용했습니다".into());
            apply_settings(ctx, &settings);
            self.settings = settings;
        }
        self.auto_save(ctx);
        self.note_visited();
        self.intercept_close(ctx);
        // 확인 대화상자가 떠 있는 동안에는 단축키로 탭 목록이 바뀌지 않게 한다.
        if !self.modal_open() {
            self.handle_shortcuts(ctx);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.menu_bar(ui);
        self.status_bar(ui);
        // 고르기 창과 중단점 조건 창은 위에 뜨지만, 키(Enter·Esc·화살표)를 창들보다 먼저 받도록 먼저 그린다.
        let ctx = ui.ctx().clone();
        match self.run.ui(&ctx) {
            Some(crate::picker::PickerAction::Pick(config)) => self.start_run(&config, &ctx),
            Some(crate::picker::PickerAction::Edit) => self.edit_run_configs(),
            None => {}
        }
        match self.debug_picker.ui(&ctx) {
            Some(crate::picker::PickerAction::Pick(config)) => self.start_debug(&config, &ctx),
            Some(crate::picker::PickerAction::Edit) => self.edit_debug_configs(),
            None => {}
        }
        self.breakpoint_condition_dialog(&ctx);
        let mut layout = std::mem::replace(
            &mut self.layout,
            egui_tiles::Tree::empty(egui::Id::unique("dock")),
        );
        layout.ui(&mut Dock(self), ui);
        self.layout = layout;
        // 창을 그리는 동안 배치는 빌려 나가 있어, 그 안에서 나눈 에디터(목록·트리·탭에서 옆에 열기)와 앞으로
        // 가져오게 한 창은 여기서 배치에 넣는다.
        match self.split {
            Some(_) => dock::split_editor(&mut self.layout),
            None => dock::hide(&mut self.layout, Pane::Editor2),
        }
        if let Some(pane) = self.show_later.take() {
            dock::show(&mut self.layout, pane);
        }
        self.apply_plugin_actions();
        self.apply_http_task(&ctx);
        let root = self.tree.as_ref().map(|t| t.root().to_path_buf());
        match self.symbol_search.ui(&ctx, root.as_deref()) {
            Some(crate::symbols_ui::SearchAction::Query(query)) => {
                let (generation, asked) = self.hub.workspace_symbols(&query);
                self.symbol_search.started(generation, asked);
            }
            Some(crate::symbols_ui::SearchAction::Go((path, range, encoding))) => {
                self.navigate_to(&path, range, encoding);
            }
            None => {}
        }
        if let Some(path) = self.quick_open.ui(ui.ctx()) {
            self.open_file(path);
            self.focus_editor = true;
        }
        self.pending_close_dialog(ui.ctx());
        if self.updater.window(&ctx) {
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
        self.name_prompt_dialog(ui.ctx());
        self.delete_dialog(ui.ctx());
        self.mcp.ui(ui.ctx(), self.settings.mcp_port);
        self.keys_window(ui.ctx());
        if let Some(action) = self.servers.ui(&ctx) {
            self.start_server_action(action, &ctx);
        }
        if let Some(dir) = self.new_project.ui(&ctx) {
            self.open_folder(&dir);
        }
        self.commngt.ui(&ctx);
        if let Some(config) = self.db.ui(&ctx) {
            self.sql.connect(&config, &self.db, &ctx);
            dock::show(&mut self.layout, Pane::Sql);
        }
        if let Some(crate::schema_ui::Action::Query(config, sql)) = self.schema_action.take() {
            self.sql.connect(&config, &self.db, &ctx);
            self.sql.query(sql);
            dock::show(&mut self.layout, Pane::Sql);
        }
        self.git.ui(&ctx);
        if let Some(path) = self.config_gen.ui(&ctx) {
            self.status = format!("설정 파일을 만들었습니다: {}", path.display());
            self.open_file(path);
        }
        if let Some(written) = self.codegen.ui(&ctx) {
            self.status = format!("코드를 만들었습니다: 파일 {}개", written.len());
            // 만든 Controller를 연다(흐름의 시작점). 트리는 파일 감시로 갱신된다.
            if let Some(controller) = written
                .iter()
                .find(|p| p.to_string_lossy().ends_with("Controller.java"))
                .or(written.first())
            {
                self.open_file(controller.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use egui_kittest::Harness;
    use egui_kittest::kittest::{NodeT, Queryable};

    use super::*;

    /// 앱 하네스. 파일 감시 알림이 다른 스레드에서 와 다시 그리는 프레임이 늘 수 있어(CI에서 기본 상한
    /// 4프레임을 넘김) 여유를 둔다.
    fn harness_builder() -> egui_kittest::HarnessBuilder<FerriteApp> {
        Harness::builder().with_max_steps(32)
    }

    fn request_window_close(harness: &mut Harness<'_, FerriteApp>) {
        harness
            .input_mut()
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .events
            .push(egui::ViewportEvent::Close);
    }

    #[test]
    fn 미저장_문서가_있으면_창_닫기_전에_저장을_확인한다() {
        let dir = std::env::temp_dir().join(format!("ferrite-app-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        fs::write(&file, "hello").unwrap();

        let mut harness = harness_builder()
            .with_size(egui::vec2(1000.0, 700.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));

        // 트리에서 파일 열기
        harness.get_by_label("a.txt").click();
        harness.run();
        assert_eq!(harness.state().docs.len(), 1);

        // 편집하면 탭에 미저장 표시가 붙는다
        let editor = harness.get_by_role(egui::accesskit::Role::MultilineTextInput);
        editor.focus();
        editor.type_text("!");
        harness.run();
        assert!(harness.state().docs[0].is_dirty());
        harness.get_by_label("● a.txt");

        // 창 닫기 요청은 막히고 확인 대화상자가 뜬다
        request_window_close(&mut harness);
        harness.run();
        assert!(!harness.state().allow_close);
        harness.get_by_label("저장하지 않은 변경 사항");

        // 저장을 고르면 파일에 기록되고 종료가 허용된다
        harness.get_by_label("저장").click();
        harness.run();
        assert!(harness.state().allow_close);
        assert!(!harness.state().docs[0].is_dirty());
        let saved = fs::read_to_string(&file).unwrap();
        assert!(
            saved.contains('!') && saved.contains("hello"),
            "저장 내용: {saved}"
        );

        remove_project(&dir);
    }

    #[test]
    fn 찾기로_일치_항목을_오가고_모두_바꾼다() {
        use egui::accesskit::Role;

        let dir = std::env::temp_dir().join(format!("ferrite-find-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        fs::write(&file, "foo bar foo").unwrap();

        let mut harness = harness_builder()
            .with_size(egui::vec2(1000.0, 700.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(file.clone())));
        let selection = |h: &Harness<'_, FerriteApp>| h.state().docs[0].buffer.selection().range();

        // Ctrl/Cmd+F로 열면 검색어 칸에 포커스가 간다
        harness.key_press_modifiers(Modifiers::COMMAND, Key::F);
        harness.run();
        harness
            .get_by_role_and_label(Role::TextInput, "찾기")
            .type_text("foo");
        harness.run();
        assert_eq!(harness.state().find.as_ref().unwrap().matches().len(), 2);

        // F3은 다음, 끝에서는 처음으로 돌아간다
        harness.key_press(Key::F3);
        harness.run();
        assert_eq!(selection(&harness), 0..3);
        harness.key_press(Key::F3);
        harness.run();
        assert_eq!(selection(&harness), 8..11);
        harness.key_press(Key::F3);
        harness.run();
        assert_eq!(selection(&harness), 0..3);

        // 모두 바꾸기
        harness.key_press_modifiers(Modifiers::COMMAND, Key::H);
        harness.run();
        let field = harness.get_by_role_and_label(Role::TextInput, "바꾸기");
        field.focus();
        harness.run();
        harness
            .get_by_role_and_label(Role::TextInput, "바꾸기")
            .type_text("X");
        harness.run();
        harness.get_by_label("모두 바꾸기").click();
        harness.run();
        assert_eq!(harness.state().docs[0].buffer.text(), "X bar X");
        assert!(harness.state().docs[0].is_dirty());

        remove_project(&dir);
    }

    /// 파일 감시 알림은 OS 스레드에서 비동기로 오므로 조건이 맞을 때까지 프레임을 돌린다.
    fn run_until(
        harness: &mut Harness<'_, FerriteApp>,
        done: impl Fn(&FerriteApp) -> bool,
    ) -> bool {
        for _ in 0..50 {
            // 기다리는 동안 스피너 등이 계속 다시 그리기를 요청하므로 run()을 쓰면 패닉한다.
            harness.run_ok();
            if done(harness.state()) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        false
    }

    #[test]
    fn 디스크에서_바뀐_파일은_다시_불러오고_미저장_변경이_있으면_충돌로_표시한다() {
        let dir = std::env::temp_dir().join(format!("ferrite-watch-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        fs::write(&file, "v1").unwrap();

        let mut harness = harness_builder()
            .with_size(egui::vec2(1000.0, 700.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(file.clone())));
        harness.run(); // 감시 시작

        // 미저장 변경이 없으면 조용히 다시 불러온다
        fs::write(&file, "v2").unwrap();
        assert!(
            run_until(&mut harness, |app| app.docs[0].buffer.text() == "v2"),
            "외부 변경이 반영되지 않음"
        );
        assert!(!harness.state().docs[0].is_dirty());

        // 미저장 변경이 있으면 덮어쓰지 않고 충돌로 표시한다
        harness
            .get_by_role(egui::accesskit::Role::MultilineTextInput)
            .focus();
        harness.run();
        harness
            .get_by_role(egui::accesskit::Role::MultilineTextInput)
            .type_text("!");
        harness.run();
        fs::write(&file, "v3").unwrap();
        assert!(
            run_until(&mut harness, |app| app.docs[0].external_change),
            "충돌이 표시되지 않음"
        );
        assert!(
            harness.state().docs[0].buffer.text().contains('!'),
            "내 편집이 보존되어야 한다"
        );

        // 사용자가 다시 불러오기를 고르면 디스크 내용으로 바뀐다
        harness
            .get_by_label("디스크 내용으로 다시 불러오기 (내 변경 버림)")
            .click();
        harness.run();
        assert_eq!(harness.state().docs[0].buffer.text(), "v3");
        assert!(!harness.state().docs[0].external_change);

        remove_project(&dir);
    }

    #[test]
    fn 빌드_설정_파일이_바뀌면_트리가_빌드_결과물을_다시_흐린다() {
        let dir = real_path(&std::env::temp_dir())
            .join(format!("ferrite-tree-config-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("bin")).unwrap();
        fs::create_dir_all(dir.join("native")).unwrap();
        fs::write(dir.join("native/CMakeLists.txt"), "").unwrap();
        fs::create_dir_all(dir.join("native/cmake-build-debug")).unwrap();
        fs::create_dir_all(dir.join("lib/build")).unwrap();
        fs::write(dir.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        fs::create_dir_all(dir.join(".cargo")).unwrap();
        fs::create_dir_all(dir.join("out")).unwrap();
        fs::create_dir_all(dir.join("rs/.cargo")).unwrap();
        fs::create_dir_all(dir.join("rs/out")).unwrap();
        fs::write(dir.join("rs/Cargo.toml"), "[package]\nname = \"rs\"\n").unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1000.0, 700.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run(); // 감시 시작
        let built =
            |app: &FerriteApp, path: &str| app.tree.as_ref().unwrap().built(&dir.join(path));
        assert!(!built(harness.state(), "bin"));
        // 루트의 Eclipse 설정을 밖에서 만들면 새로 고치지 않아도 그 출력 폴더를 흐린다.
        fs::write(
            dir.join(".classpath"),
            r#"<classpath><classpathentry kind="output" path="bin"/></classpath>"#,
        )
        .unwrap();
        assert!(
            run_until(&mut harness, |app| built(app, "bin")),
            ".classpath를 다시 읽지 않음"
        );
        // 펼치지 않은 `.cargo`의 설정이 빌드 폴더를 옮겨도 그 폴더를 흐린다(트리 감시는 펼친 폴더만 보고, 프로젝트
        // 전체를 보는 감시가 알린다).
        assert!(!built(harness.state(), "out"));
        fs::write(
            dir.join(".cargo/config.toml"),
            "[build]\ntarget-dir = \"out\"\n",
        )
        .unwrap();
        assert!(
            run_until(&mut harness, |app| built(app, "out")),
            ".cargo/config.toml을 다시 읽지 않음"
        );
        // 펼치지 않은 하위 프로젝트 안쪽(`rs/.cargo`)의 변경은 어느 OS에서도 트리 감시에 안 잡힌다.
        assert!(!built(harness.state(), "rs/out"));
        fs::write(
            dir.join("rs/.cargo/config.toml"),
            "[build]\ntarget-dir = \"out\"\n",
        )
        .unwrap();
        assert!(
            run_until(&mut harness, |app| built(app, "rs/out")),
            "펼치지 않은 rs/.cargo/config.toml을 다시 읽지 않음"
        );
        // 펼친 하위 폴더의 CMake 프리셋도 같다.
        harness.get_by_label("native").click();
        harness.run();
        fs::write(
            dir.join("native/CMakePresets.json"),
            r#"{"version": 3, "configurePresets": [{"name": "x64-debug", "binaryDir": "${sourceDir}/out/build/${presetName}"}]}"#,
        )
        .unwrap();
        assert!(
            run_until(&mut harness, |app| built(app, "native/out/build/x64-debug")),
            "CMakePresets.json을 다시 읽지 않음"
        );
        // `-B`로 이름을 준 빌드 폴더는 CMake가 그 안에 CMakeCache.txt를 쓰면 흐린다.
        assert!(!built(harness.state(), "native/cmake-build-debug"));
        harness.get_by_label("cmake-build-debug").click();
        harness.run();
        fs::write(dir.join("native/cmake-build-debug/CMakeCache.txt"), "").unwrap();
        assert!(
            run_until(&mut harness, |app| built(app, "native/cmake-build-debug")),
            "구성한 빌드 폴더를 알아보지 않음"
        );
        // 펼치지 않은 하위 프로젝트에 생긴 설정은 감시에 안 잡혀도 펼칠 때 알아본다.
        fs::write(dir.join("lib/build.gradle"), "").unwrap();
        for _ in 0..10 {
            harness.step();
        }
        harness.get_by_label("lib").click();
        assert!(
            run_until(&mut harness, |app| built(app, "lib/build")),
            "펼친 하위 프로젝트의 build.gradle을 읽지 않음"
        );
        // 감시가 폴더를 쥐고 있으면 Windows에서 지우지 못한다.
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 파일_감시가_막히면_상태_표시줄에_한_번_알린다() {
        let dir = real_path(&std::env::temp_dir())
            .join(format!("ferrite-watch-stuck-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1000.0, 700.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run();
        assert!(
            harness
                .query_by_label_contains("파일 감시가 응답하지")
                .is_none()
        );
        harness.state().watcher.as_ref().unwrap().mark_stuck();
        harness.run();
        assert_eq!(harness.state().status, WATCH_STUCK);
        harness.get_by_label_contains("파일 감시가 응답하지");
        // 다른 알림으로 바뀐 뒤에는 다시 덮지 않는다.
        harness.state_mut().status = "다른 일".into();
        harness.run();
        assert_eq!(harness.state().status, "다른 일");
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 프로젝트_감시가_막혀도_상태_표시줄에_알린다() {
        let dir = real_path(&std::env::temp_dir())
            .join(format!("ferrite-disk-stuck-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1000.0, 700.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run();
        assert!(
            harness
                .query_by_label_contains("파일 감시가 응답하지")
                .is_none()
        );
        // 언어 서버에 알리는 프로젝트 전체 감시(트리 감시는 그대로).
        assert!(
            harness.state().hub.mark_disk_stuck(),
            "프로젝트 감시가 없음"
        );
        harness.run();
        assert_eq!(harness.state().status, WATCH_STUCK);
        harness.get_by_label_contains("파일 감시가 응답하지");
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 자기_저장은_외부_변경으로_취급하지_않는다() {
        let dir =
            std::env::temp_dir().join(format!("ferrite-selfsave-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        fs::write(&file, "x").unwrap();

        let mut harness = harness_builder()
            .with_size(egui::vec2(1000.0, 700.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(file.clone())));
        harness.run();
        let editor = harness.get_by_role(egui::accesskit::Role::MultilineTextInput);
        editor.focus();
        harness.run();
        harness
            .get_by_role(egui::accesskit::Role::MultilineTextInput)
            .type_text("y");
        harness.run();
        harness.key_press_modifiers(Modifiers::COMMAND, Key::S);
        harness.run();
        // 저장으로 생긴 알림이 처리될 시간(1초)을 준다
        for _ in 0..10 {
            harness.run();
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let doc = &harness.state().docs[0];
        assert!(!doc.external_change);
        assert!(!doc.is_dirty());
        assert_eq!(fs::read_to_string(&file).unwrap(), doc.buffer.text());

        remove_project(&dir);
    }

    /// 같은 이름이 탭과 트리에 함께 보일 때 트리(왼쪽) 항목을 고른다.
    fn tree_item<'a>(
        harness: &'a Harness<'_, FerriteApp>,
        label: &'a str,
    ) -> egui_kittest::Node<'a> {
        harness
            .get_all_by_label(label)
            .min_by(|a, b| a.rect().min.x.total_cmp(&b.rect().min.x))
            .expect("트리 항목이 없음")
    }

    #[test]
    fn 트리_우클릭으로_파일을_만들고_이름을_바꾼다() {
        use egui::accesskit::Role;

        let name = format!("ferrite-fileops-ui-{}", std::process::id());
        let dir = std::env::temp_dir().join(&name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut harness = harness_builder()
            .with_size(egui::vec2(1000.0, 700.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run();

        // 새 파일: 만들고 바로 연다
        harness.get_by_label(&name).click_secondary();
        harness.run();
        harness.get_by_label("새 파일…").click();
        harness.run();
        harness
            .get_by_role_and_label(Role::TextInput, "이름")
            .type_text("b.txt");
        harness.key_press(Key::Enter);
        harness.run();
        assert!(dir.join("b.txt").is_file());
        assert!(harness.state().docs[0].path.ends_with("b.txt"));

        // 잘못된 이름은 대화상자에 오류를 보이고 만들지 않는다
        harness.get_by_label(&name).click_secondary();
        harness.run();
        harness.get_by_label("새 폴더…").click();
        harness.run();
        harness
            .get_by_role_and_label(Role::TextInput, "이름")
            .type_text("bad:name");
        harness.key_press(Key::Enter);
        harness.run();
        harness.get_by_label_contains("문자는 이름에 쓸 수 없습니다");
        harness.get_by_label("취소").click();
        harness.run();
        assert!(harness.state().name_prompt.is_none());

        // 이름 바꾸기: 열린 탭의 경로도 따라 바뀐다
        tree_item(&harness, "b.txt").click_secondary();
        harness.run();
        harness.get_by_label("이름 바꾸기…").click();
        harness.run();
        harness.key_press_modifiers(Modifiers::COMMAND, Key::A);
        harness
            .get_by_role_and_label(Role::TextInput, "이름")
            .type_text("c.toml");
        harness.key_press(Key::Enter);
        harness.run();
        assert!(dir.join("c.toml").is_file() && !dir.join("b.txt").exists());
        let doc = &harness.state().docs[0];
        assert!(doc.path.ends_with("c.toml"));
        assert_eq!(
            doc.lang,
            Some(Lang::Toml),
            "확장자가 바뀌면 언어도 바뀐다(서버가 없는 언어로 골라 테스트가 서버를 띄우지 않게)"
        );

        // 삭제는 확인을 거친다(취소하면 그대로)
        tree_item(&harness, "c.toml").click_secondary();
        harness.run();
        harness.get_by_label("휴지통으로 삭제…").click();
        harness.run();
        harness.get_by_label("취소").click();
        harness.run();
        assert!(dir.join("c.toml").is_file());

        remove_project(&dir);
    }

    // 여기부터 rust-analyzer를 실제로 띄우는 테스트는 `run()` 대신 `run_ok()`를 쓴다. 서버 알림
    // (색인 진행률 등)마다 다시 그리기를 요청해, 알림이 몰리면 `run()`이 max_steps를 넘겨 패닉한다.
    #[test]
    fn 언어_서버_진단이_상태바와_문제_목록에_보이고_누르면_이동한다() {
        if !rust_analyzer_runs() {
            return;
        }
        let (dir, file) = cargo_project("diag", "fn main() {\n    let 값 = ;\n}\n");

        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(file.clone())));
        // 첫 실행은 rust-analyzer가 표준 라이브러리를 읽느라 오래 걸릴 수 있다
        let mut arrived = false;
        for _ in 0..1200 {
            harness.run_ok();
            if !harness.state().docs[0].lsp.problems.is_empty() {
                arrived = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(arrived, "진단이 오지 않음: {}", harness.state().status);

        let problem = harness.state().docs[0].lsp.problems[0].clone();
        assert_eq!(problem.severity, Severity::Error);
        assert_eq!(
            harness.state().docs[0]
                .buffer
                .pos_to_line_col(problem.range.start)
                .0,
            1,
            "둘째 줄의 문법 오류"
        );

        // 상태바의 개수를 눌러 문제 목록을 열고, 항목을 누르면 커서가 그 위치로 간다
        harness.get_by_label_contains(" · 경고").click();
        harness.run_ok();
        let (line, col) = harness.state().docs[0]
            .buffer
            .pos_to_line_col(problem.range.start);
        let entry = format!("{}:{}  [오류]", line + 1, col + 1);
        harness
            .get_all_by_label_contains(&entry)
            .next()
            .expect("문제 목록 항목")
            .click();
        harness.run_ok();
        assert_eq!(
            harness.state().docs[0].buffer.selection().head,
            problem.range.start
        );

        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn rust_analyzer의_인레이_힌트를_보이고_줄이_밀려도_따라가며_고친_줄은_다시_묻는다() {
        if !rust_analyzer_runs() {
            return;
        }
        let text = "fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\nfn main() {\n    let 합 = add(1, 2);\n    let _ = 합;\n}\n";
        let (dir, file) = cargo_project("inlay", text);
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(file.clone())));
        let hints = |app: &FerriteApp, line: usize| -> Vec<(usize, String)> {
            let doc = &app.docs[0];
            doc.inlay_hints
                .as_ref()
                .map_or(Vec::new(), |h| h.at_line(&doc.buffer, line).to_vec())
        };
        // "    let 합 = add(1, 2);": `합` 뒤(9)에 타입, `1`(16)·`2`(19) 앞에 매개변수 이름.
        let expected = |found: &[(usize, String)]| {
            found.iter().map(|(c, _)| *c).collect::<Vec<_>>() == [9, 16, 19]
                && found[0].1.contains("i32")
                && found[1].1.trim() == "a:"
                && found[2].1.trim() == "b:"
        };
        assert!(
            run_until_slow(&mut harness, |app| expected(&hints(app, 5))),
            "힌트가 오지 않음: {:?} / {}",
            hints(harness.state(), 5),
            ra_state(harness.state())
        );
        // 위에 줄을 더하면 다시 묻기 전에도 밀린 줄(6)에 그대로 보인다.
        let doc = &mut harness.state_mut().docs[0];
        doc.buffer.move_to(0, false);
        doc.buffer.insert("// 위\n", Instant::now());
        assert!(expected(&hints(harness.state(), 6)));
        harness.run_ok();
        // 그 줄을 고치면 그 줄의 힌트는 사라졌다가, 고친 내용으로 다시 물어 받는다.
        let doc = &mut harness.state_mut().docs[0];
        let end = doc.buffer.line_start(6) + doc.buffer.line_len(6);
        doc.buffer.move_to(end, false);
        doc.buffer.insert(" ", Instant::now());
        assert!(hints(harness.state(), 6).is_empty());
        // 어느 줄의 힌트든 비었거나 제자리여야 한다(옛 판의 위치로 지금 내용에 붙이지 않는다).
        let consistent = |app: &FerriteApp| {
            (0..app.docs[0].buffer.line_count()).all(|line| {
                let found = hints(app, line);
                found.is_empty() || expected(&found)
            })
        };
        let asked = |app: &FerriteApp| {
            let doc = &app.docs[0];
            doc.inlay_key.map(|k| k.0) == Some(doc.buffer.version())
        };
        // 고친 내용으로 물은 바로 뒤, 답이 오기 전에 위에 줄을 더 더한다. 그 답은 버리고 다시 묻는다.
        assert!(run_until_slow(&mut harness, |app| {
            assert!(consistent(app));
            asked(app)
        }));
        let doc = &mut harness.state_mut().docs[0];
        doc.buffer.move_to(0, false);
        doc.buffer.insert("// 둘\n", Instant::now());
        assert!(
            run_until_slow(&mut harness, |app| {
                assert!(consistent(app), "{:?}", hints(app, 7));
                asked(app) && expected(&hints(app, 7))
            }),
            "고친 뒤 힌트가 다시 오지 않음: {:?}",
            hints(harness.state(), 7)
        );
        // 설정에서 끄면 바로 사라지고, 다시 켜면 다시 묻는다.
        harness.state_mut().settings.inlay_hints = false;
        harness.run_ok();
        assert!(harness.state().docs[0].inlay_hints.is_none());
        harness.state_mut().settings.inlay_hints = true;
        assert!(run_until_slow(&mut harness, |app| expected(&hints(app, 7))));
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn rust_analyzer로_호출_계층을_펼치고_이동하고_방향을_바꾼다() {
        if !rust_analyzer_runs() {
            return;
        }
        let text = "fn leaf() -> i32 {\n    1\n}\n\nfn middle() -> i32 {\n    leaf() + leaf()\n}\n\nfn main() {\n    let _ = middle();\n}\n";
        let (dir, file) = cargo_project("calls", text);
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(file.clone())));
        assert!(
            run_until_slow(&mut harness, |app| {
                matches!(
                    app.hub.status(&app.docs[0].path, Lang::Rust),
                    Some((_, ServerState::Ready))
                )
            }),
            "서버 준비 시간 초과"
        );
        assert!(
            wait_quiescent(&mut harness),
            "{}",
            ra_state(harness.state())
        );
        let rows = |app: &FerriteApp| app.calls.as_ref().map_or_else(Vec::new, CallTree::rows);
        let row = |depth: usize, name: &str| (depth, name.to_owned());
        // `leaf` 이름 위에서 단축키로 연다. 부르는 곳(middle)이 보인다.
        harness.state_mut().docs[0].buffer.move_to(4, false);
        harness.key_press_modifiers(Modifiers::ALT.plus(Modifiers::SHIFT), Key::H);
        assert!(
            run_until_slow(&mut harness, |app| rows(app)
                == [row(0, "leaf"), row(1, "middle")]),
            "{:?} / {}",
            rows(harness.state()),
            harness.state().status
        );
        // middle을 펼치면 그것을 부르는 main을 묻는다.
        harness.get_by_label("▶").click();
        assert!(
            run_until_slow(&mut harness, |app| rows(app)
                == [row(0, "leaf"), row(1, "middle"), row(2, "main")]),
            "{:?}",
            rows(harness.state())
        );
        // 부르는 곳을 누르면 그 호출 자리(main 안의 `middle()`)로 간다.
        harness.get_by_label("main").click();
        harness.run_ok();
        let doc = &harness.state().docs[0];
        assert_eq!(doc.buffer.pos_to_line_col(doc.buffer.selection().head).0, 9);
        // 방향을 바꾸면 leaf가 부르는 함수(없음)를 묻고, 다시 바꾸면 부르는 곳으로 돌아온다.
        harness.get_by_label("부르는 함수").click();
        wait_for_label(&mut harness, "부르는 함수가 없습니다");
        assert_eq!(rows(harness.state()), [row(0, "leaf")]);
        harness.get_by_label("부르는 곳").click();
        assert!(run_until_slow(&mut harness, |app| rows(app)
            == [row(0, "leaf"), row(1, "middle")]));
        drop(harness);
        remove_project(&dir);
    }

    /// rust-analyzer가 실제로 실행되는지. 없으면 건너뛰되 CI에서는 실패시킨다.
    fn rust_analyzer_runs() -> bool {
        let runs = ferrite_lsp::client::find_program("rust-analyzer").is_some_and(|p| {
            std::process::Command::new(p)
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
        });
        if !runs {
            assert!(
                std::env::var_os("CI").is_none(),
                "CI에는 rust-analyzer가 있어야 합니다"
            );
            eprintln!("rust-analyzer가 없어 건너뜁니다");
        }
        runs
    }

    /// 임시 Cargo 프로젝트를 만들고 (폴더, src/main.rs)를 돌려준다.
    fn cargo_project(name: &str, main: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("ferrite-lsp-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        )
        .unwrap();
        let file = dir.join("src").join("main.rs");
        fs::write(&file, main).unwrap();
        (dir, file)
    }

    /// 조건이 맞을 때까지(최대 2분) 프레임을 돌린다. 첫 실행 rust-analyzer는 준비가 오래 걸린다.
    fn run_until_slow(
        harness: &mut Harness<'_, FerriteApp>,
        mut done: impl FnMut(&FerriteApp) -> bool,
    ) -> bool {
        for _ in 0..1200 {
            harness.run_ok();
            if done(harness.state()) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        false
    }

    #[test]
    fn 자동완성_적용과_정의_이동과_참조_목록() {
        if !rust_analyzer_runs() {
            return;
        }
        let text = "struct Point {\n    x: i32,\n}\n\nimpl Point {\n    fn length(&self) -> i32 {\n        self.x\n    }\n}\n\nfn main() {\n    let p = Point { x: 1 };\n    p.length();\n    p.le\n}\n";
        let (dir, file) = cargo_project("nav", text);
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(file.clone())));
        assert!(
            run_until_slow(&mut harness, |app| {
                matches!(
                    app.hub.status(&app.docs[0].path, Lang::Rust),
                    Some((_, ServerState::Ready))
                )
            }),
            "서버 준비 시간 초과"
        );
        assert!(
            wait_quiescent(&mut harness),
            "rust-analyzer가 작업 공간을 다 읽지 않음: {}",
            ra_state(harness.state())
        );
        // 이 테스트의 문서는 모두 ASCII라 바이트 위치 = 문자 위치
        let caret = |h: &mut Harness<'_, FerriteApp>, pos: usize| {
            h.state_mut().docs[0]
                .buffer
                .set_selection(Selection::caret(pos));
        };

        // 서버는 색인이 끝나기 전에 빈 결과를 돌려줄 수 있다(느린 CI 러너에서 실제로 발생).
        // 사용자가 다시 누르듯, 원하는 결과가 나올 때까지 같은 키를 다시 누른다(최대 약 60초).
        let retry_key = |h: &mut Harness<'_, FerriteApp>,
                         pos: usize,
                         modifiers: Modifiers,
                         key: Key,
                         done: &dyn Fn(&Harness<'_, FerriteApp>) -> bool| {
            for _ in 0..60 {
                caret(h, pos);
                h.key_press_modifiers(modifiers, key);
                for _ in 0..20 {
                    h.run_ok();
                    if done(h) {
                        return true;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            }
            false
        };

        // 자동완성
        let end_of_le = text.find("p.le\n").unwrap() + 4;
        assert!(
            retry_key(&mut harness, end_of_le, Modifiers::CTRL, Key::Space, &|h| {
                h.query_by_label_contains("length").is_some()
            }),
            "자동완성 팝업에 length가 없음"
        );
        harness.key_press(Key::Enter);
        harness.run_ok();
        let after = harness.state().docs[0].buffer.text();
        assert!(
            after.contains("p.length\n") || after.contains("p.length()\n"),
            "{after}"
        );
        assert!(harness.state().completion.is_none());

        // F12: 호출 위치에서 정의(impl 안의 fn length, 6번째 줄)로 이동
        let call = text.find("p.length();").unwrap() + 3;
        assert!(
            retry_key(&mut harness, call, Modifiers::NONE, Key::F12, &|h| {
                let buffer = &h.state().docs[0].buffer;
                buffer.pos_to_line_col(buffer.selection().head).0 == 5
            }),
            "정의로 이동하지 않음: {}",
            harness.state().status
        );

        // Shift+F12: 참조 목록(정의 + 호출들)
        assert!(
            retry_key(&mut harness, call, Modifiers::SHIFT, Key::F12, &|h| {
                h.state()
                    .references
                    .as_ref()
                    .is_some_and(|r| r.items.len() >= 2)
            }),
            "참조 목록이 열리지 않음: {}",
            harness.state().status
        );
        let refs = harness.state().references.as_ref().unwrap();
        assert!(refs.title.contains("length"), "{}", refs.title);
        assert!(refs.items.len() >= 2, "정의와 호출이 모두 있어야 한다");

        drop(harness);
        remove_project(&dir);
    }

    /// rust-analyzer가 작업 공간을 다 읽어 할 일이 없다고 알릴(`experimental/serverStatus`의 quiescent)
    /// 때까지 프레임을 돌린다(최대 2분). 읽는 동안에는 기능 요청에 빈 결과를 준다. 처음 `cargo metadata`가
    /// 만든 `Cargo.lock`을 알리면 작업 공간을 다시 읽으므로, 준비된 뒤에도 잠시 그럴 수 있다.
    fn wait_quiescent(harness: &mut Harness<'_, FerriteApp>) -> bool {
        run_until_slow(harness, |app| {
            app.hub
                .activity(&app.docs[0].path, Lang::Rust)
                .is_some_and(|a| a.quiescent)
        })
    }

    /// 실패 메시지에 붙일 rust-analyzer의 상태와 앱의 상태 줄.
    fn ra_state(app: &FerriteApp) -> String {
        format!(
            "{:?} / 상태 줄: {}",
            app.hub.activity(&app.docs[0].path, Lang::Rust),
            app.status
        )
    }

    /// `act`를 하고 몇 프레임 돌려 `done`이 될 때까지 되풀이한다(최대 약 60초).
    /// 서버가 준비 중이면 빈 결과나 일시적 오류를 주므로, 사용자가 다시 시도하듯 반복한다.
    fn retry_until(
        harness: &mut Harness<'_, FerriteApp>,
        act: &dyn Fn(&mut Harness<'_, FerriteApp>),
        done: &dyn Fn(&Harness<'_, FerriteApp>) -> bool,
    ) -> bool {
        for _ in 0..60 {
            act(harness);
            for _ in 0..20 {
                harness.run_ok();
                if done(harness) {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        false
    }

    #[test]
    fn 기호_이름_바꾸기와_포맷과_코드_액션() {
        use egui::accesskit::Role;

        if !rust_analyzer_runs() {
            return;
        }
        let text = "fn length() -> i32 {\n    1\n}\n\nfn main() {\n    let  n   =  length();\n    let _ = n;\n}\n";
        let (dir, file) = cargo_project("edits", text);
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(file.clone())));
        assert!(
            run_until_slow(&mut harness, |app| {
                matches!(
                    app.hub.status(&app.docs[0].path, Lang::Rust),
                    Some((_, ServerState::Ready))
                )
            }),
            "서버 준비 시간 초과"
        );
        assert!(
            wait_quiescent(&mut harness),
            "rust-analyzer가 작업 공간을 다 읽지 않음: {}",
            ra_state(harness.state())
        );
        let doc_text = |h: &Harness<'_, FerriteApp>| h.state().docs[0].buffer.text();

        // F2: 정의와 호출을 함께 바꾼다
        let on_name = text.find("fn length").unwrap() + 4;
        let renamed = retry_until(
            &mut harness,
            &|h| {
                h.state_mut().docs[0]
                    .buffer
                    .set_selection(Selection::caret(on_name));
                h.key_press(Key::F2);
                h.run_ok();
                h.key_press_modifiers(Modifiers::COMMAND, Key::A);
                h.get_by_role_and_label(Role::TextInput, "이름")
                    .type_text("size");
                h.key_press(Key::Enter);
            },
            &|h| doc_text(h).contains("fn size()") && doc_text(h).contains("size();"),
        );
        assert!(renamed, "이름 바꾸기 실패: {}", harness.state().status);
        assert!(
            harness.state().docs[0].is_dirty(),
            "바꾼 결과는 저장하지 않은 상태로 둔다"
        );

        // Shift+Alt+F: rustfmt 규칙으로 정리
        let formatted = retry_until(
            &mut harness,
            &|h| h.key_press_modifiers(Modifiers::SHIFT.plus(Modifiers::ALT), Key::F),
            &|h| doc_text(h).contains("    let n = size();"),
        );
        assert!(
            formatted,
            "포맷 실패: {}\n{}",
            harness.state().status,
            doc_text(&harness)
        );

        // Ctrl+.: 코드 액션 메뉴를 열고 첫 항목을 실행하면 문서가 바뀐다. 포맷 직후에는
        // rust-analyzer가 resolve에 빈 편집을 돌려줄 때가 있어(앱은 "적용할 편집이 없습니다"로
        // 알린다, CI에서 가끔 생김) 그때는 메뉴부터 다시 연다. Windows CI에서 1분 내내 "가능한 코드
        // 액션이 없습니다"였던 적이 있어(실행 42585461249), 묻기 전에 다시 읽기가 끝나기를 기다린다.
        assert!(
            wait_quiescent(&mut harness),
            "rust-analyzer가 일을 마치지 않음: {}",
            ra_state(harness.state())
        );
        let on_n = doc_text(&harness).find("let n").unwrap() + 4;
        let before = harness.state().docs[0].buffer.version();
        let changed = |app: &FerriteApp| app.docs[0].buffer.version() != before;
        let mut applied = false;
        for _ in 0..10 {
            let opened = retry_until(
                &mut harness,
                &|h| {
                    h.state_mut().docs[0]
                        .buffer
                        .set_selection(Selection::caret(on_n));
                    h.key_press_modifiers(Modifiers::COMMAND, Key::Period);
                },
                &|h| h.state().actions.is_some(),
            );
            assert!(
                opened,
                "코드 액션 메뉴가 열리지 않음: {}",
                ra_state(harness.state())
            );
            harness.state_mut().status.clear();
            harness.key_press(Key::Enter);
            run_until_slow(&mut harness, |app| {
                changed(app) || app.status.contains("적용할 편집이 없습니다")
            });
            applied = changed(harness.state());
            if applied {
                break;
            }
        }
        assert!(
            applied,
            "코드 액션이 적용되지 않음: {}",
            ra_state(harness.state())
        );
        assert!(harness.state().actions.is_none());

        drop(harness);
        remove_project(&dir);
    }

    /// 사용자의 실제 설치 폴더를 건드리지 않도록 언어 서버 설치 위치를 임시 폴더로 바꾼다.
    fn isolate_servers(harness: &mut Harness<'_, FerriteApp>, root: &Path) {
        let ctx = harness.ctx.clone();
        let app = harness.state_mut();
        app.servers = ServerManager::new(root.to_path_buf());
        app.hub = LspHub::new(ctx, root.to_path_buf());
    }

    #[test]
    fn 좁은_창에서도_상태_메시지와_항목이_모두_창_안에_보인다() {
        let dir = std::env::temp_dir().join(format!("ferrite-status-ui-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // Git 상태와 언어 서버 설치 단추까지 나오게 한다(항목이 가장 많은 때).
        git(&dir, &["init", "-q"]);
        let file = dir.join("Main.java");
        fs::write(&file, "class Main {}\n").unwrap();
        // 가장 좁은 창(main.rs), 150% 배율의 1280 창, 넓은 창.
        for width in [640.0, 853.0, 1280.0] {
            let mut harness = harness_builder()
                .with_size(egui::vec2(width, 500.0))
                .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
            isolate_servers(&mut harness, &dir.join("servers"));
            harness.state_mut().open_file(file.clone());
            let deadline = Instant::now() + std::time::Duration::from_secs(30);
            while harness.query_by_label_contains("Git: ").is_none() {
                assert!(Instant::now() < deadline, "Git 상태를 읽지 못함");
                std::thread::sleep(std::time::Duration::from_millis(25));
                harness.run_ok();
            }
            let message = "저장했습니다: Main.java";
            harness.state_mut().status = message.into();
            harness.run_ok();
            harness.run_ok();
            let mut rects: Vec<egui::Rect> =
                [message, "Java", "줄 1, 열 1", "공백: 4", "오류 0 · 경고 0"]
                    .into_iter()
                    .map(|label| harness.get_by_label(label).rect())
                    .collect();
            rects.push(harness.get_by_label_contains("Git: ").rect());
            for (i, rect) in rects.iter().enumerate() {
                assert!(
                    rect.min.x >= 0.0 && rect.max.x <= width && rect.max.y <= 500.0,
                    "{width}: {rects:?}"
                );
                assert!(
                    rects[..i].iter().all(|other| !other.intersects(*rect)),
                    "{width}: {rects:?}"
                );
            }
            assert!(rects[0].width() > 100.0, "{width}: 메시지가 잘림 {rects:?}");
        }
        remove_project(&dir);
    }

    #[test]
    fn 언어_서버_창은_업데이트를_알리고_설치본을_지운다() {
        let dir = std::env::temp_dir().join(format!("ferrite-servers-ui-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("servers");
        // 예전 버전 lemminx가 설치된 것처럼 꾸민다(실행하지는 않는다).
        let old = root.join("lemminx").join("0.1");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("lemminx"), "").unwrap();
        fs::write(old.join(ferrite_lsp::install::RECORD), "lemminx").unwrap();
        let lemminx = ferrite_lsp::catalog::for_language("xml").unwrap();

        let mut harness = harness_builder()
            .with_size(egui::vec2(1000.0, 700.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        isolate_servers(&mut harness, &root);
        assert_eq!(harness.state().servers.outdated(), ["lemminx"]);

        harness.get_by_label("도구").click();
        harness.run();
        harness.get_by_label("언어 서버…").click();
        harness.run();
        harness.get_by_label(&format!("업데이트 있음 (0.1 → {})", lemminx.version));
        // 디버그 어댑터도 같은 창에서 설치한다.
        harness.get_by_label("디버그 어댑터");
        for adapter in ferrite_lsp::catalog::ADAPTERS {
            harness.get_by_label(adapter.name);
        }

        harness.get_by_label("삭제").click();
        assert!(
            run_until(&mut harness, |app| app.status.contains("삭제를 마쳤습니다")),
            "삭제가 끝나지 않음: {}",
            harness.state().status
        );
        assert!(!root.join("lemminx").exists());
        harness.run();
        if ferrite_lsp::install::installable(lemminx) {
            harness.get_by_label(&format!("설치 ({})", install_hint(lemminx)));
        }

        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 언어_서버가_없으면_상태바에서_설치를_제안한다() {
        if ferrite_lsp::client::find_program("lemminx").is_some() {
            eprintln!("lemminx가 PATH에 있어 건너뜀");
            return;
        }
        let dir = std::env::temp_dir().join(format!("ferrite-servers-bar-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mapper = dir.join("mapper.xml");
        fs::write(&mapper, "<mapper namespace=\"a\"/>\n").unwrap();
        let config = dir.join("config.toml");
        fs::write(&config, "a = 1\n").unwrap();

        let mut harness = harness_builder()
            .with_size(egui::vec2(1000.0, 700.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(mapper.clone())));
        isolate_servers(&mut harness, &dir.join("servers"));
        assert!(run_until(&mut harness, |app| app
            .hub
            .status(&app.docs[0].path, Lang::Xml)
            .is_some()));
        let lemminx = ferrite_lsp::catalog::for_language("xml").unwrap();
        if ferrite_lsp::install::installable(lemminx) {
            harness.get_by_label("lemminx 설치");
        } else {
            harness.get_by_label("lemminx: 설치 안 됨");
        }

        // 맡을 서버가 없는 언어는 상태바에 서버 항목을 두지 않는다.
        harness.state_mut().open_file(config);
        harness.run();
        let config = harness.state().docs[1].path.clone();
        assert!(harness.state().hub.status(&config, Lang::Toml).is_none());
        assert!(harness.query_by_label_contains("설치 안 됨").is_none());

        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 실행_중에_죽은_서버는_기다렸다가_다시_띄운다() {
        let dir = std::env::temp_dir().join(format!("ferrite-crash-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("servers");
        // lemminx가 설치된 것처럼 꾸미되, 실행 파일은 잠깐 떠 있다가 끝나는 스크립트다
        // (초기화 요청을 받을 틈을 둬야 "실행 중에 죽음"이 된다).
        let lemminx = ferrite_lsp::catalog::for_language("xml").unwrap();
        let installed = root.join(lemminx.name).join(lemminx.version);
        fs::create_dir_all(&installed).unwrap();
        let (script, body) = if cfg!(windows) {
            ("crash.cmd", "@ping -n 2 127.0.0.1 >nul\r\n@exit /b 3\r\n")
        } else {
            ("crash.sh", "#!/bin/sh\nsleep 1\nexit 3\n")
        };
        fs::write(installed.join(script), body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(installed.join(script), fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(installed.join(ferrite_lsp::install::RECORD), script).unwrap();
        let mapper = dir.join("mapper.xml");
        fs::write(&mapper, "<mapper/>\n").unwrap();

        let mut harness = harness_builder()
            .with_size(egui::vec2(1000.0, 700.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        isolate_servers(&mut harness, &root);
        harness.state_mut().open_file(mapper);

        // 처음 실행이 죽고, 1초 뒤 다시 띄운 것도 죽으면 연달아 죽은 횟수가 2가 된다.
        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        while harness.state().hub.crash_count("lemminx") < 2 {
            harness.run_ok();
            assert!(
                Instant::now() < deadline,
                "30초 안에 다시 띄우지 않음: {}",
                harness.state().status
            );
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        harness.run_ok();
        assert!(
            harness.state().status.contains("2초 뒤 다시 시작"),
            "두 번째는 더 오래 기다린다: {}",
            harness.state().status
        );
        harness.get_by_label("lemminx: 다시 시작하는 중…");

        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn jdtls의_편집_적용_명령은_서버에_보내지_않고_직접_적용한다() {
        let dir = std::env::temp_dir().join(format!("ferrite-java-cmd-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("Hello.java");
        fs::write(&file, "class Hello {}\n").unwrap();

        let mut harness = harness_builder()
            .with_size(egui::vec2(1000.0, 700.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(file.clone())));
        isolate_servers(&mut harness, &dir.join("servers"));
        harness.run();
        let doc = &harness.state().docs[0];
        let (path, version) = (doc.path.clone(), doc.buffer.version());
        let uri = ferrite_lsp::uri::path_to_uri(&path).unwrap();
        // jdt.ls가 빠른 수정으로 돌려주는 모양: 편집 대신 클라이언트 명령에 WorkspaceEdit을 싣는다.
        let item = ferrite_lsp::edits::CodeActionItem {
            title: "public 붙이기".into(),
            preferred: true,
            edit: Vec::new(),
            unresolved: None,
            command: Some(serde_json::json!({
                "command": "java.apply.workspaceEdit",
                "arguments": [{ "changes": { uri.as_str(): [{
                    "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } },
                    "newText": "public ",
                }] } }],
            })),
        };
        harness.state_mut().actions = Some(ActionMenu::new(
            path,
            vec![item],
            PositionEncoding::Utf16,
            version,
            "jdtls",
        ));
        harness.run();
        harness.key_press(Key::Enter);
        harness.run();
        assert_eq!(
            harness.state().docs[0].buffer.text(),
            "public class Hello {}\n",
            "{}",
            harness.state().status
        );

        drop(harness);
        remove_project(&dir);
    }

    /// 실제 jdt.ls·Spring Boot LS를 받아 중계를 끝까지 확인한다. Spring Boot LS가 jdt.ls에게서
    /// 클래스패스를 받아야 `server.port` 같은 키를 알므로, 이 결과가 중계가 된다는 증거다.
    /// Java 21 이상과 로컬 Maven 저장소의 Spring Boot 3.5.6(없으면 내려받음)이 필요하다.
    /// `cargo test -p ferrite-app -- --ignored spring_boot --nocapture`
    #[test]
    #[ignore = "jdt.ls(53MB)와 Spring Boot LS(83MB)를 내려받는다"]
    fn spring_boot_ls가_jdtls_중계로_설정_키를_검사한다() {
        let dir = std::env::temp_dir().join(format!("ferrite-spring-e2e-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("servers");
        let started = Instant::now();
        for name in ["jdtls", "spring-boot"] {
            let server = ferrite_lsp::catalog::SERVERS
                .iter()
                .find(|s| s.name == name)
                .unwrap();
            ferrite_lsp::install::install(&root, server, &mut |_, _| {})
                .unwrap_or_else(|e| panic!("{name} 설치 실패: {e}"));
        }
        eprintln!("설치: {:.1}초", started.elapsed().as_secs_f64());

        let project = dir.join("demo");
        let java = project.join("src/main/java/demo");
        let resources = project.join("src/main/resources");
        fs::create_dir_all(&java).unwrap();
        fs::create_dir_all(&resources).unwrap();
        fs::write(
            project.join("pom.xml"),
            r#"<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <parent>
    <groupId>org.springframework.boot</groupId>
    <artifactId>spring-boot-starter-parent</artifactId>
    <version>3.5.6</version>
  </parent>
  <groupId>demo</groupId><artifactId>demo</artifactId><version>1.0</version>
  <dependencies>
    <dependency>
      <groupId>org.springframework.boot</groupId>
      <artifactId>spring-boot-starter-web</artifactId>
    </dependency>
  </dependencies>
</project>
"#,
        )
        .unwrap();
        fs::write(
            java.join("DemoApplication.java"),
            "package demo;\n\n@org.springframework.boot.autoconfigure.SpringBootApplication\npublic class DemoApplication {\n}\n",
        )
        .unwrap();
        let props = resources.join("application.properties");
        fs::write(&props, "server.port=8080\nferrite.unknown.key=1\n").unwrap();

        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(project.clone())));
        isolate_servers(&mut harness, &root);
        // 1) Java 파일만 열면 jdt.ls만 뜨고, jdt.ls 확장이 Spring 프로젝트를 알아본 뒤에 Spring Boot
        //    LS가 뜬다(vscode-spring-boot.ls.start).
        harness
            .state_mut()
            .open_file(java.join("DemoApplication.java"));
        let started = Instant::now();
        let deadline = started + std::time::Duration::from_secs(180);
        while !harness.state().hub.is_running("spring-boot") {
            harness.run_ok();
            assert!(
                Instant::now() < deadline,
                "3분 안에 jdt.ls가 Spring 프로젝트를 알리지 않음. 상태: {}",
                harness.state().status
            );
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        eprintln!(
            "jdt.ls가 Spring 프로젝트를 알려 Spring Boot LS가 뜸: {:.1}초",
            started.elapsed().as_secs_f64()
        );

        // 2) 설정 파일은 Spring Boot LS가 검사한다.
        harness.state_mut().open_file(props.clone());
        let props_doc = harness.state().docs.len() - 1;

        let started = Instant::now();
        let deadline = started + std::time::Duration::from_secs(300);
        let lines = |app: &FerriteApp| {
            let doc = &app.docs[props_doc];
            doc.lsp
                .problems
                .iter()
                .map(|p| {
                    (
                        doc.buffer.pos_to_line_col(p.range.start).0,
                        p.message.clone(),
                    )
                })
                .collect::<Vec<_>>()
        };
        loop {
            harness.run_ok();
            let problems = lines(harness.state());
            if problems
                .iter()
                .any(|(line, m)| *line == 1 && m.contains("ferrite.unknown.key"))
            {
                assert!(
                    problems.iter().all(|(line, _)| *line != 0),
                    "server.port는 알려진 키여야 한다(클래스패스 중계 실패): {problems:?}"
                );
                eprintln!(
                    "Spring 설정 검사 확인: {:.1}초, 진단: {problems:?}",
                    started.elapsed().as_secs_f64()
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "5분 안에 확인하지 못함. 진단: {problems:?}, 상태: {}",
                harness.state().status
            );
            std::thread::sleep(std::time::Duration::from_millis(200));
        }

        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn egov_crud_코드를_만들고_controller를_연다() {
        use egui::accesskit::Role;

        let dir = std::env::temp_dir().join(format!("ferrite-codegen-ui-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let write = |path: &str, text: &str| {
            let file = dir.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        };
        // egov 3.x 프로젝트 모양: 매퍼 폴더·이름 모양과 뷰 리졸버 접두사를 그대로 따라야 한다.
        write(
            "pom.xml",
            "<project><dependency><groupId>egovframework.rte</groupId></dependency></project>",
        );
        write(
            "src/main/java/egovframework/example/sample/service/SampleService.java",
            "package egovframework.example.sample.service;\n",
        );
        write(
            "src/main/resources/egovframework/sqlmap/example/mappers/EgovSample_Sample_SQL.xml",
            "<mapper namespace=\"x\"></mapper>",
        );
        write(
            "src/main/webapp/WEB-INF/config/springmvc/dispatcher-servlet.xml",
            "<beans><bean class=\"org.springframework.web.servlet.view.UrlBasedViewResolver\" p:prefix=\"/WEB-INF/jsp/egovframework/example/\" p:suffix=\".jsp\"/></beans>",
        );

        let mut harness = harness_builder()
            .with_size(egui::vec2(1400.0, 1300.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.get_by_label("도구").click();
        harness.run();
        harness.get_by_label("egov CRUD 코드 생성…").click();
        harness.run();

        let ddl = harness.get_by_role(Role::MultilineTextInput);
        ddl.focus();
        ddl.type_text("CREATE TABLE TB_NOTICE (NOTICE_ID VARCHAR2(20) PRIMARY KEY, TITLE VARCHAR2(100) NOT NULL)");
        harness.run();
        harness.get_by_label("DDL 읽기").click();
        harness.run();
        harness.get_by_label("열 2개를 읽었습니다");
        // 필드 표의 칸에 이름이 들어간다(표가 칸을 열 제목만 하게 줄이지 않는다).
        for (label, width) in [("열", 120.0), ("필드", 110.0), ("설명", 160.0)] {
            for cell in harness.get_all_by_role_and_label(Role::TextInput, label) {
                assert!(cell.rect().width() >= width, "{label}: {}", cell.rect());
            }
        }
        // 만들 파일은 `/`로 이어 보인다(Windows에서도).
        harness.get_by_label("src/main/java/egovframework/example/notice/service/NoticeVO.java");
        harness.get_by_label("생성").click();
        harness.run();

        let java = dir.join("src/main/java/egovframework/example/notice");
        assert!(java.join("service/NoticeVO.java").is_file());
        assert!(java.join("service/impl/NoticeServiceImpl.java").is_file());
        let mapper =
            dir.join("src/main/resources/egovframework/sqlmap/example/mappers/Notice_SQL.xml");
        assert!(
            mapper.is_file(),
            "기존 매퍼 폴더·이름 모양(_SQL.xml)을 따른다"
        );
        assert!(
            dir.join("src/main/webapp/WEB-INF/jsp/egovframework/example/notice/noticeList.jsp")
                .is_file(),
            "뷰 리졸버 접두사 아래"
        );
        let vo = fs::read_to_string(java.join("service/NoticeVO.java")).unwrap();
        assert!(vo.contains("private String noticeId;"));
        let app = harness.state();
        assert!(app.status.contains("파일 10개"), "{}", app.status);
        assert!(
            app.docs
                .iter()
                .any(|d| d.path.ends_with("NoticeController.java")),
            "만든 Controller를 연다"
        );

        // 다시 만들면 이미 있다고 막는다(덮어쓰기를 고르지 않았으므로).
        harness.get_by_label("생성").click();
        harness.run();
        harness.get_by_label_contains("이미 있는 파일:");
        harness.get_by_label("이미 있는 파일 덮어쓰기");
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 하위_폴더_프로젝트의_코드는_그_폴더에_만들고_여럿이면_고른다() {
        use egui::accesskit::Role;

        let dir =
            std::env::temp_dir().join(format!("ferrite-codegen-sub-ui-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let write = |path: &str, text: &str| {
            let file = dir.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        };
        write("package.json", "{}");
        for (name, package) in [("admin", "kr.admin"), ("user", "kr.user")] {
            write(&format!("{name}/pom.xml"), "<project/>");
            write(
                &format!(
                    "{name}/src/main/java/{}/sample/service/S.java",
                    package.replace('.', "/")
                ),
                &format!("package {package}.sample.service;\n"),
            );
            write(
                &format!("{name}/src/main/resources/sqlmap/Sample_SQL.xml"),
                "<mapper namespace=\"x\"></mapper>",
            );
            write(
                &format!("{name}/src/main/webapp/WEB-INF/dispatcher-servlet.xml"),
                "<beans><bean class=\"org.springframework.web.servlet.view.UrlBasedViewResolver\" p:prefix=\"/WEB-INF/jsp/\" p:suffix=\".jsp\"/></beans>",
            );
        }
        let mut harness = harness_builder()
            .with_size(egui::vec2(1400.0, 1300.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        // 열린 파일이 든 프로젝트를 고른다.
        harness
            .state_mut()
            .open_file(dir.join("user/src/main/java/kr/user/sample/service/S.java"));
        harness.run_ok();
        harness.get_by_label("도구").click();
        harness.run();
        harness.get_by_label("egov CRUD 코드 생성…").click();
        harness.run();
        let ddl = harness
            .get_all_by_role(Role::MultilineTextInput)
            .find(|node| {
                node.accesskit_node()
                    .label()
                    .unwrap_or_default()
                    .contains("표 정의")
            })
            .unwrap();
        ddl.focus();
        ddl.type_text("CREATE TABLE TB_NOTICE (NOTICE_ID VARCHAR2(20) PRIMARY KEY)");
        harness.run();
        harness.get_by_label("DDL 읽기").click();
        harness.run();
        harness.get_by_label("생성").click();
        harness.run();
        // Java·매퍼·JSP가 모두 그 프로젝트에 생기고, 연 폴더에는 아무것도 생기지 않는다.
        let made = |project: &str| {
            [
                format!("{project}/src/main/java/kr/{project}/notice/service/NoticeVO.java"),
                format!("{project}/src/main/resources/sqlmap/Notice_SQL.xml"),
                format!("{project}/src/main/webapp/WEB-INF/jsp/notice/noticeList.jsp"),
            ]
            .map(|path| dir.join(path).is_file())
        };
        assert_eq!(made("user"), [true; 3]);
        assert_eq!(made("admin"), [false; 3]);
        assert!(!dir.join("src").exists());

        // 다른 프로젝트를 고르면 그 프로젝트의 패키지·폴더로 바뀐다.
        harness
            .get_by_role_and_label(Role::ComboBox, "프로젝트")
            .click();
        harness.run();
        harness.get_by_role_and_label(Role::Button, "admin").click();
        harness.run();
        harness.get_by_label("생성").click();
        harness.run();
        assert_eq!(made("admin"), [true; 3]);
        assert!(!dir.join("src").exists());
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn egov_설정_파일을_만들고_연다() {
        let dir = std::env::temp_dir().join(format!("ferrite-config-ui-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let write = |path: &str, text: &str| {
            let file = dir.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        };
        // 프로젝트의 Spring 설정 폴더와 데이터소스 프로퍼티 키를 따라야 한다.
        write(
            "pom.xml",
            "<project><dependency><groupId>org.egovframe.rte</groupId></dependency></project>",
        );
        write(
            "src/main/java/egovframework/example/sample/service/SampleService.java",
            "package egovframework.example.sample.service;\n",
        );
        write(
            "src/main/resources/egovframework/spring/com/context-common.xml",
            "<beans></beans>",
        );
        write(
            "src/main/resources/egovframework/egovProps/globals.properties",
            "Globals.DriverClassName=org.h2.Driver\nGlobals.Url=jdbc:h2:mem:x\nGlobals.UserName=sa\nGlobals.Password=\n",
        );

        let mut harness = harness_builder()
            .with_size(egui::vec2(1400.0, 1300.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.get_by_label("도구").click();
        harness.run();
        harness.get_by_label("egov 설정 파일 생성…").click();
        harness.run();

        // 기본 종류(DBCP 데이터소스, XML)
        harness.get_by_label("생성").click();
        harness.run();
        let xml = dir.join("src/main/resources/egovframework/spring/com/context-datasource.xml");
        let text = fs::read_to_string(&xml).unwrap();
        assert!(
            text.contains("org.apache.commons.dbcp2.BasicDataSource"),
            "{text}"
        );
        assert!(
            text.contains(r#"value="${Globals.Url}""#),
            "프로젝트의 프로퍼티 키를 플레이스홀더로: {text}"
        );
        assert!(
            harness
                .state()
                .docs
                .iter()
                .any(|d| d.path.ends_with("context-datasource.xml"))
        );

        // 같은 종류를 Java Config로
        harness.get_by_label("Java Config").click();
        harness.run();
        harness.get_by_label("생성").click();
        harness.run();
        let java = dir.join("src/main/java/egovframework/example/config/EgovConfigDatasource.java");
        let text = fs::read_to_string(&java).unwrap();
        assert!(
            text.contains("package egovframework.example.config;"),
            "{text}"
        );
        assert!(text.contains(r#"@Value("${Globals.Url}")"#), "{text}");

        // 다른 종류(로그) 고르기
        harness
            .get_by_role_and_label(egui::accesskit::Role::ComboBox, "설정 종류")
            .click();
        harness.run();
        harness.get_by_label("Logging > 콘솔 로그").click();
        harness.run();
        harness.get_by_label("생성").click();
        harness.run();
        let log = fs::read_to_string(dir.join("src/main/resources/log4j2.xml")).unwrap();
        assert!(log.contains("<Console name=\"console\""), "{log}");
        drop(harness);
        remove_project(&dir);
    }

    fn open_new_project(harness: &mut Harness<'_, FerriteApp>, cache: PathBuf) {
        harness.state_mut().new_project = crate::new_project::NewProjectWindow::new(cache);
        harness.get_by_label("도구").click();
        harness.run();
        harness.get_by_label("새 egov 프로젝트…").click();
        harness.run();
    }

    #[test]
    fn 새_egov_프로젝트_창은_입력을_검사하고_받을_크기를_알린다() {
        use egui::accesskit::Role;
        let dir = std::env::temp_dir().join(format!("ferrite-new-project-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 900.0))
            .build_eframe(|cc| FerriteApp::new(cc, None));
        open_new_project(&mut harness, dir.join("cache"));

        // 기본 템플릿(웹 프로젝트): zip 15,547,491 + pom 5,794바이트를 받아야 한다.
        assert!(
            !harness
                .get_by_label("내려받아 만들기 (15.6MB)")
                .accesskit_node()
                .is_disabled()
        );
        harness.get_by_label("groupId");

        harness
            .get_by_role_and_label(Role::TextInput, "프로젝트 이름")
            .focus();
        harness.run();
        harness
            .get_by_role_and_label(Role::TextInput, "프로젝트 이름")
            .type_text("/x");
        harness.run();
        harness.get_by_label_contains("프로젝트 이름: 영문");
        harness.get_by_label_contains("artifactId: ");
        assert!(
            harness
                .get_by_label("내려받아 만들기 (15.6MB)")
                .accesskit_node()
                .is_disabled()
        );
        assert!(
            harness
                .get_by_label("파일에서…")
                .accesskit_node()
                .is_disabled()
        );

        // pom 틀이 없는 템플릿은 groupId 칸이 없다.
        harness
            .get_by_role_and_label(Role::ComboBox, "템플릿")
            .click();
        harness.run();
        harness
            .get_by_label("Boot > 심플 홈페이지(프런트엔드)")
            .click();
        harness.run();
        assert!(harness.query_by_label("groupId").is_none());
        harness.get_by_label("내려받아 만들기 (3.7MB)");
        drop(harness);
        remove_project(&dir);
    }

    /// `FERRITE_EGOV_VSIX=<vsix 절대 경로> cargo test -p ferrite-app 공식_템플릿 -- --ignored`
    #[test]
    #[ignore = "공식 확장 vsix가 필요하다(FERRITE_EGOV_VSIX)"]
    fn 공식_템플릿으로_새_프로젝트를_만들고_연다() {
        use egui::accesskit::Role;
        use ferrite_codegen::scaffold::{self, TEMPLATES};
        let Some(vsix) = std::env::var_os("FERRITE_EGOV_VSIX") else {
            eprintln!("FERRITE_EGOV_VSIX가 없어 건너뜁니다");
            return;
        };
        let dir =
            std::env::temp_dir().join(format!("ferrite-new-project-e2e-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cache = dir.join("cache");
        let out = dir.join("out");
        fs::create_dir_all(&out).unwrap();
        // 작은 템플릿(DeviceAPI 웹, 0.2MB)을 받아 둔 상태로 시작한다.
        let template = TEMPLATES
            .iter()
            .find(|t| t.zip.file == "egovframe-mobile-deviceapi.zip")
            .unwrap();
        scaffold::import(template, &[PathBuf::from(vsix)], &cache).unwrap();

        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 900.0))
            .build_eframe(|cc| FerriteApp::new(cc, None));
        open_new_project(&mut harness, cache);
        harness
            .get_by_role_and_label(Role::ComboBox, "템플릿")
            .click();
        harness.run();
        // 목록이 길어 아래쪽 항목은 스크롤해야 보인다.
        harness
            .get_by_label("모바일 > DeviceAPI 웹 프로젝트")
            .scroll_to_me();
        harness.run();
        harness
            .get_by_label("모바일 > DeviceAPI 웹 프로젝트")
            .click();
        harness.run();
        harness
            .get_by_role_and_label(Role::TextInput, "만들 위치")
            .set_text_value_accesskit(&out.to_string_lossy());
        harness.run();
        harness.get_by_label("만들기").click();
        // 작업 중에는 스피너가 계속 다시 그리므로 run_ok로 돌린다.
        assert!(run_until_slow(&mut harness, |_| out
            .join("egov-mobile-deviceapi/pom.xml")
            .is_file()));
        for _ in 0..50 {
            harness.run_ok();
            if harness.query_by_label("열기").is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        harness.get_by_label("열기").click();
        harness.run();
        let project = real_path(&out.join("egov-mobile-deviceapi"));
        assert_eq!(
            harness
                .state()
                .tree
                .as_ref()
                .map(|t| t.root().to_path_buf()),
            Some(project.clone())
        );
        let pom = fs::read_to_string(project.join("pom.xml")).unwrap();
        assert!(
            pom.contains("<groupId>egovframework.example</groupId>"),
            "{pom}"
        );
        assert!(
            pom.contains("<artifactId>egov-mobile-deviceapi</artifactId>"),
            "{pom}"
        );
        drop(harness);
        remove_project(&dir);
    }

    /// 공식 플러그인 jar 모양의 가짜(기본 묶음 cmm과 FAQ).
    fn fake_commngt_jar() -> Vec<u8> {
        use std::io::Write;
        let zip_of = |entries: &[(&str, &[u8])]| {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            for (name, data) in entries {
                zip.start_file(*name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                zip.write_all(data).unwrap();
            }
            zip.finish().unwrap().into_inner()
        };
        let catalog = r##"<components>
            <category name="#c1nam#" description="#c1des#"><component name="#c1p1nam#">
              <packageName>#c1p1pac#</packageName></component></category>
            <category name="#c2nam#" description="#c2des#"><component name="#c2p1nam#">
              <packageName>#c2p1pac#</packageName><dependencyPackage>#c2p1de1#</dependencyPackage>
            </component></category></components>"##;
        let labels = "c1nam=공통\nc1des=기본\nc1p1nam=공통\nc1p1pac=egovframework.com.cmm\n\
            c2nam=온라인도움말\nc2des=도움말\nc2p1nam=FAQ관리\nc2p1pac=egovframework.com.uss.olh.faq\n\
            c2p1de1=egovframework.com.cmm\n";
        let cmm = zip_of(&[
            ("src/main/java/egovframework/com/cmm/Base.java", b"class Base {}"),
            ("src/script/ddl/oracle/cmm_create_oracle.sql", b"CREATE TABLE A;"),
            ("pom.xml", b"<project><dependency><groupId>g</groupId><artifactId>a</artifactId></dependency></project>"),
        ]);
        let faq = zip_of(&[(
            "src/main/java/egovframework/com/uss/olh/faq/Faq.java",
            b"class Faq {}",
        )]);
        zip_of(&[
            ("examples/components.xml", catalog.as_bytes()),
            (
                "egovframework/dev/imp/commngt/common/components_ko.properties",
                labels.as_bytes(),
            ),
            ("examples/egovframework.com.cmm.Wizard.4.2.0.zip", &cmm),
            (
                "examples/egovframework.com.uss.olh.faq.Wizard.4.2.0.zip",
                &faq,
            ),
        ])
    }

    #[test]
    fn 공통컴포넌트를_골라_미리_보고_넣는다() {
        let dir = std::env::temp_dir().join(format!("ferrite-commngt-ui-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let project = dir.join("project");
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join("pom.xml"),
            "<project><groupId>org.egovframe.rte</groupId></project>",
        )
        .unwrap();
        let jar = dir.join("egovframework.dev.imp.commngt_4.2.0.jar");
        fs::write(&jar, fake_commngt_jar()).unwrap();
        let cache = dir.join("templates");
        ferrite_codegen::commngt::import(&jar, &cache).unwrap();

        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 1000.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(project.clone())));
        harness.state_mut().commngt = crate::commngt_ui::CommngtWindow::new(cache);
        harness.get_by_label("도구").click();
        harness.run();
        harness.get_by_label("공통컴포넌트 추가…").click();
        harness.run();
        harness.get_by_label("온라인도움말").click();
        harness.run();
        harness.get_by_label("FAQ관리").click();
        harness.run();
        harness.get_by_label("고른 컴포넌트 1개, 의존을 더해 패키지 2개");
        assert!(
            harness.get_by_label("추가").accesskit_node().is_disabled(),
            "미리 보기 전에는 쓰지 않는다"
        );

        let wait_for = |harness: &mut Harness<'_, FerriteApp>, text: &str| {
            for _ in 0..100 {
                harness.run_ok();
                if harness.query_by_label_contains(text).is_some() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            panic!("{text}가 나오지 않음");
        };
        harness.get_by_label("미리 보기").click();
        wait_for(&mut harness, "새 파일 3개, 같은 파일 0개, 다른 파일 1개");
        harness.get_by_label("다른 파일은 건너뜁니다:");
        harness.get_by_label("추가").click();
        wait_for(&mut harness, "넣었습니다");
        harness.get_by_label_contains("새 파일 3개");
        harness.get_by_label("g:a");
        harness.get_by_label("src/script/ddl/oracle/cmm_create_oracle.sql");
        harness.get_by_label("설치됨");
        assert!(
            project
                .join("src/main/java/egovframework/com/uss/olh/faq/Faq.java")
                .is_file()
        );
        assert_eq!(
            fs::read_to_string(project.join("pom.xml")).unwrap(),
            "<project><groupId>org.egovframe.rte</groupId></project>",
            "pom.xml은 덮어쓰지 않는다"
        );
        drop(harness);
        remove_project(&dir);
    }

    /// 검색 시험용 프로젝트: Java 두 개, CP949 JSP 하나, 무시되는 빌드 결과물.
    fn search_project(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ferrite-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let write = |path: &str, bytes: &[u8]| {
            let file = dir.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, bytes).unwrap();
        };
        write(
            "src/main/java/egov/web/SampleController.java",
            "class SampleController {\n    // 사용자 조회\n    void list() {}\n}\n".as_bytes(),
        );
        write(
            "src/main/java/egov/service/SampleService.java",
            b"interface SampleService {}\n",
        );
        let (jsp, _, _) = encoding_rs::EUC_KR.encode("<p>사용자 목록</p>\r\n");
        write("src/main/webapp/list.jsp", &jsp);
        write("target/classes/SampleController.class", b"\0\0");
        dir
    }

    /// 별도 스레드 작업이 끝나 `text`가 보일 때까지 돌린다(스피너가 계속 다시 그리므로 run_ok).
    fn wait_for_label(harness: &mut Harness<'_, FerriteApp>, text: &str) {
        for _ in 0..200 {
            harness.run_ok();
            if harness.query_by_label_contains(text).is_some() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        panic!("{text}가 나오지 않음");
    }

    #[test]
    fn 파일로_이동은_퍼지_검색해_연다() {
        use egui::accesskit::Role;
        let dir = search_project("quick-open");
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run();
        harness.key_press_modifiers(Modifiers::COMMAND, Key::P);
        wait_for_label(&mut harness, "파일 3개");
        harness
            .get_by_role_and_label(Role::TextInput, "파일 이름")
            .type_text("samplecon");
        harness.run();
        harness.get_by_label_contains("SampleController.java  src/main/java/egov/web");
        assert!(
            harness
                .query_by_label_contains("SampleController.class")
                .is_none(),
            "target은 뺀다"
        );
        harness.key_press(Key::Enter);
        harness.run();
        let app = harness.state();
        assert!(
            app.docs
                .iter()
                .any(|d| d.path.ends_with("SampleController.java"))
        );
        assert!(
            harness.query_by_label("파일로 이동").is_none(),
            "열면 닫힌다"
        );

        // Esc로 닫는다.
        harness.key_press_modifiers(Modifiers::COMMAND, Key::P);
        harness.run_ok();
        harness.get_by_label("파일로 이동");
        harness.key_press(Key::Escape);
        harness.run_ok();
        assert!(harness.query_by_label("파일로 이동").is_none());
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 파일에서_찾기는_결과를_눌러_그_줄로_간다() {
        use egui::accesskit::Role;
        let dir = search_project("find-in-files");
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run();
        harness.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::F);
        harness.run();
        assert!(harness.state().find.is_none(), "Ctrl+F 찾기 바가 아니다");
        harness
            .get_by_role_and_label(Role::TextInput, "파일에서 찾기")
            .type_text("사용자");
        harness.run();
        harness.key_press(Key::Enter);
        wait_for_label(&mut harness, "파일 2개에서 2개 찾음");
        harness.get_by_label_contains("<p>사용자 목록</p>");
        harness.get_by_label_contains("2: // 사용자 조회").click();
        harness.run();
        let app = harness.state();
        let i = app.active.unwrap();
        assert!(app.docs[i].path.ends_with("SampleController.java"));
        let rope = app.docs[i].buffer.rope();
        let head = app.docs[i].buffer.selection().head;
        assert_eq!(rope.char_to_line(head), 1);
        assert_eq!(head - rope.line_to_char(1), 7, "일치한 글자 앞");

        // 파일 패턴으로 좁힌다.
        harness
            .get_by_role_and_label(Role::TextInput, "파일")
            .focus();
        harness.run();
        harness
            .get_by_role_and_label(Role::TextInput, "파일")
            .type_text("*.jsp");
        harness.run();
        harness.get_by_label("찾기").click();
        wait_for_label(&mut harness, "파일 1개에서 1개 찾음");
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 파일에서_바꾸기는_확인한_뒤_바꾸고_저장하지_않은_문서는_건너뛴다() {
        use egui::accesskit::Role;
        let dir = real_path(&search_project("replace-in-files"));
        let java = dir.join("src/main/java/egov/web/SampleController.java");
        let jsp = dir.join("src/main/webapp/list.jsp");
        fs::write(dir.join("src/main/webapp/form.jsp"), "<p>사용자 등록</p>\n").unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run();
        // 저장하지 않은 변경이 있는 열린 Java, 깨끗하게 열린 JSP.
        harness.state_mut().open_file(java.clone());
        let i = harness.state().active.unwrap();
        harness.state_mut().docs[i]
            .buffer
            .insert("// 고치는 중\n", Instant::now());
        harness.state_mut().open_file(jsp.clone());
        harness.run();
        harness.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::F);
        harness.run();
        harness
            .get_by_role_and_label(Role::TextInput, "파일에서 찾기")
            .type_text("사용자");
        harness.run();
        harness.key_press(Key::Enter);
        wait_for_label(&mut harness, "파일 3개에서 3개 찾음");
        // 바꿀 내용이 비었으면 지운다고 알린다.
        harness.get_by_label("모두 바꾸기").click();
        harness.run();
        harness.get_by_label_contains("파일 3개의 3곳을 지웁니다");
        harness.get_by_label("취소").click();
        harness.run();
        type_into(&mut harness, "바꿀 내용", "회원");
        // 찾을 조건을 고치면(대소문자 구분을 켬) 다시 찾기 전에는 바꾸지 않는다. 되돌리면 다시 된다.
        harness.get_by_label("Aa").click();
        harness.run();
        harness.get_by_label("모두 바꾸기").click();
        harness.run();
        assert!(
            harness
                .query_by_label_contains("파일 3개의 3곳을")
                .is_none()
        );
        harness.get_by_label("Aa").click();
        harness.run();
        // 한 번 더 묻고, 취소하면 바꾸지 않는다.
        harness.get_by_label("모두 바꾸기").click();
        harness.run();
        harness.get_by_label_contains("파일 3개의 3곳을 \"회원\"(으)로 바꿉니다");
        harness.get_by_label("취소").click();
        harness.run();
        assert!(
            fs::read_to_string(dir.join("src/main/webapp/form.jsp"))
                .unwrap()
                .contains("사용자")
        );
        harness.get_by_label("모두 바꾸기").click();
        harness.run();
        harness.get_by_label("바꾸기").click();
        // 바꾼 뒤 뒤에서 다시 찾는다. 기계가 바쁘면 도는 표시가 `run()`의 프레임 수를 넘긴다.
        harness.run_ok();
        assert_eq!(
            harness.state().status,
            "파일 2개에서 2곳을 바꿨습니다. 저장하지 않은 열린 파일 1개는 건너뛰었습니다"
        );
        // 저장하지 않은 Java는 그대로, CP949·CRLF JSP는 인코딩을 지켜 바꾸고 열린 문서도 다시 불러온다.
        assert!(
            fs::read_to_string(&java)
                .unwrap()
                .contains("// 사용자 조회")
        );
        let (bytes, _, _) = encoding_rs::EUC_KR.encode("<p>회원 목록</p>\r\n");
        assert_eq!(fs::read(&jsp).unwrap(), bytes.into_owned());
        assert_eq!(
            fs::read_to_string(dir.join("src/main/webapp/form.jsp")).unwrap(),
            "<p>회원 등록</p>\n"
        );
        let app = harness.state();
        let doc = app.docs.iter().find(|d| d.path == jsp).unwrap();
        assert_eq!(doc.buffer.rope().to_string(), "<p>회원 목록</p>\n");
        // 바꾼 뒤 다시 찾아 남은 것(저장하지 않은 Java)만 보인다.
        wait_for_label(&mut harness, "파일 1개에서 1개 찾음");
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 북마크를_단축키로_달고_오가며_닫았다_열어도_편집한_줄을_따라간다() {
        use egui::accesskit::Role;
        let dir = real_path(&search_project("bookmarks"));
        let file = dir.join("a.txt");
        fs::write(&file, "0\n1\n2\n3\n4\n").unwrap();
        let store = dir.join("bookmarks.json");
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.state_mut().bookmarks_file = Some(store.clone());
        harness.state_mut().open_file(file.clone());
        harness.run();
        let caret = |harness: &mut Harness<'_, FerriteApp>, line: usize| {
            let doc = &mut harness.state_mut().docs[0];
            let pos = doc.buffer.line_start(line);
            doc.buffer.move_to(pos, false);
            harness.get_by_role(Role::MultilineTextInput).focus();
            harness.run();
        };
        let line = |harness: &Harness<'_, FerriteApp>| {
            let doc = &harness.state().docs[0];
            doc.buffer.pos_to_line_col(doc.buffer.selection().head).0
        };
        let key = |harness: &mut Harness<'_, FerriteApp>, key: Key| {
            harness.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::ALT), key);
            harness.run();
        };
        let saved = || -> BTreeMap<PathBuf, Vec<usize>> {
            serde_json::from_str(&fs::read_to_string(&store).unwrap()).unwrap()
        };
        caret(&mut harness, 1);
        key(&mut harness, Key::K);
        assert_eq!(harness.state().status, "2번째 줄 북마크를 달았습니다");
        caret(&mut harness, 3);
        key(&mut harness, Key::K);
        assert_eq!(saved()[&file], [1, 3]);
        // 다음(Ctrl+Alt+L)은 아래로, 끝에서는 처음으로. 이전(Ctrl+Alt+J)은 처음에서 끝으로.
        caret(&mut harness, 0);
        key(&mut harness, Key::L);
        assert_eq!(line(&harness), 1);
        key(&mut harness, Key::L);
        assert_eq!(line(&harness), 3);
        key(&mut harness, Key::L);
        assert_eq!(line(&harness), 1);
        key(&mut harness, Key::J);
        assert_eq!(line(&harness), 3);
        // 위에 줄을 더해 저장하고 닫으면 밀린 줄로 적고, 다시 열면 그 줄에 있다.
        let doc = &mut harness.state_mut().docs[0];
        doc.buffer.move_to(0, false);
        doc.buffer.insert("새 줄\n", Instant::now());
        assert!(harness.state_mut().save(0));
        harness.state_mut().close_tab(0);
        assert_eq!(saved()[&file], [2, 4]);
        harness.state_mut().open_file(file.clone());
        harness.run();
        assert_eq!(harness.state().docs[0].buffer.marked_lines(), [2, 4]);
        // 밖에서 바뀌어 다시 읽어도 남는다.
        fs::write(&file, "새 줄\n0\n1\n2!\n3\n4\n").unwrap();
        harness.state_mut().docs[0].on_disk_changed(Indent::Spaces(4));
        assert_eq!(
            harness.state().docs[0].buffer.text(),
            "새 줄\n0\n1\n2!\n3\n4\n"
        );
        assert_eq!(harness.state().docs[0].buffer.marked_lines(), [2, 4]);
        // 그사이 다른 창이 적은 것은 지우지 않는다.
        let other = dir.join("other.txt");
        let mut both = saved();
        both.insert(other.clone(), vec![7]);
        fs::write(&store, serde_json::to_string(&both).unwrap()).unwrap();
        // 둘 다 떼면 파일에서도 빠진다.
        for at in [2, 4] {
            caret(&mut harness, at);
            key(&mut harness, Key::K);
        }
        assert!(!saved().contains_key(&file));
        assert_eq!(saved()[&other], [7]);
        // 고치고 저장하지 않은 채 닫으면, 버린 편집 기준의 줄을 적지 않는다.
        caret(&mut harness, 1);
        key(&mut harness, Key::K);
        let doc = &mut harness.state_mut().docs[0];
        doc.buffer.move_to(0, false);
        doc.buffer.insert("버릴 줄\n", Instant::now());
        harness.state_mut().close_tab(0);
        assert_eq!(saved()[&file], [1]);
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 자동_저장은_떠난_탭과_포커스를_잃은_창의_파일을_저장하고_충돌한_파일은_건너뛴다() {
        let dir = real_path(&search_project("auto-save"));
        let [a, b, c] = ["a.txt", "b.txt", "c.txt"].map(|n| dir.join(n));
        for path in [&a, &b, &c] {
            fs::write(path, "처음\n").unwrap();
        }
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run();
        let edit = |harness: &mut Harness<'_, FerriteApp>, path: &Path| {
            let app = harness.state_mut();
            app.open_file(path.to_path_buf());
            let i = app.active.unwrap();
            app.docs[i].buffer.insert("고침 ", Instant::now());
        };
        let disk = |path: &Path| fs::read_to_string(path).unwrap();
        // 꺼져 있으면(기본) 탭을 옮겨도 저장하지 않는다.
        edit(&mut harness, &c);
        harness.run();
        edit(&mut harness, &a);
        harness.run();
        harness.state_mut().open_file(b.clone());
        harness.run();
        assert_eq!(disk(&a), "처음\n");
        // 켜면 떠난 탭(a)만 저장하고, 고쳤지만 떠나지 않은 c는 그대로 둔다.
        harness.state_mut().settings.auto_save = true;
        harness.state_mut().open_file(a.clone());
        harness.run();
        harness.state_mut().open_file(b.clone());
        harness.run();
        assert_eq!(disk(&a), "고침 처음\n");
        assert_eq!(disk(&c), "처음\n");
        // b는 고친 뒤 밖에서도 바뀌어 충돌 중이다. 창이 포커스를 잃으면 c만 저장한다.
        edit(&mut harness, &b);
        harness.run();
        fs::write(&b, "밖에서\n").unwrap();
        let app = harness.state_mut();
        let i = app.active.unwrap();
        app.docs[i].on_disk_changed(Indent::Spaces(4));
        assert!(app.docs[i].external_change);
        harness.event(egui::Event::WindowFocused(false));
        harness.run();
        assert_eq!(disk(&c), "고침 처음\n");
        assert_eq!(disk(&b), "밖에서\n");
        let app = harness.state();
        assert!(app.docs.iter().all(|d| d.is_dirty() == (d.path == b)));
        // 고친 채로 밖에서 지운 파일은 되살리지 않는다.
        edit(&mut harness, &a);
        harness.run();
        fs::remove_file(&a).unwrap();
        harness.event(egui::Event::WindowFocused(false));
        harness.run();
        assert!(!a.exists());
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 최근_파일을_본_차례로_띄워_고른다() {
        let dir = real_path(&search_project("recent-files"));
        let outside = real_path(&search_project("recent-files-outside")).join("밖.txt");
        let files = ["one.txt", "two.txt", "three.txt", "unseen.txt", "tab.txt"];
        let path = |name: &str| dir.join(name);
        for path in files.iter().map(|n| path(n)).chain([outside.clone()]) {
            fs::write(path, "글\n").unwrap();
        }
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        harness.state_mut().open_recent_files();
        assert_eq!(harness.state().status, "최근에 본 파일이 없습니다");
        // tab.txt는 열렸지만 보지는 않았다(같은 프레임에 다른 탭으로 넘어갔다).
        harness.state_mut().open_file(path("tab.txt"));
        for path in [
            path("one.txt"),
            outside.clone(),
            path("two.txt"),
            path("three.txt"),
        ] {
            harness.state_mut().open_file(path);
            harness.run_ok();
        }
        let recent = |h: &mut Harness<'_, FerriteApp>| {
            h.key_press_modifiers(Modifiers::COMMAND, Key::E);
            h.run_ok();
            let (files, selected) = h.state().quick_open.shown();
            let files: Vec<String> = files.into_iter().map(str::to_owned).collect();
            (files, selected)
        };
        let active = |h: &Harness<'_, FerriteApp>| h.state().docs[h.state().active.unwrap()].name();
        let far = outside.to_string_lossy().replace('\\', "/");
        let (shown, selected) = recent(&mut harness);
        assert_eq!(
            shown,
            ["three.txt", "two.txt", far.as_str(), "one.txt", "tab.txt"]
        );
        assert_eq!(selected, 1);
        // 바로 Enter를 누르면 앞에 본 파일로, 다시 하면 되돌아온다.
        harness.key_press(Key::Enter);
        harness.run_ok();
        assert_eq!(active(&harness), "two.txt");
        recent(&mut harness);
        harness.key_press(Key::Enter);
        harness.run_ok();
        assert_eq!(active(&harness), "three.txt");
        // 닫은 파일도 글자로 걸러 다시 열고, 프로젝트 밖의 파일도 연다.
        for (path, query) in [(path("one.txt"), "one"), (outside.clone(), "밖")] {
            let app = harness.state_mut();
            let i = app.docs.iter().position(|d| d.path == path).unwrap();
            app.close_tab(i);
            recent(&mut harness);
            harness.event(egui::Event::Text(query.to_owned()));
            harness.run_ok();
            harness.key_press(Key::Enter);
            harness.run_ok();
            let app = harness.state();
            assert_eq!(app.docs[app.active.unwrap()].path, path);
        }
        // 지워진 파일은 뺀다.
        fs::remove_file(path("two.txt")).unwrap();
        let (shown, _) = recent(&mut harness);
        assert_eq!(shown, [far.as_str(), "one.txt", "three.txt", "tab.txt"]);
        harness.key_press(Key::Escape);
        harness.run_ok();
        // 파일로 이동은 그대로 프로젝트의 모든 파일에서 찾는다.
        let ctx = harness.ctx.clone();
        harness.state_mut().open_quick_open(&ctx);
        // 새 목록이 오기 전에도 최근 파일이 남아 보이지 않는다.
        assert!(harness.state().quick_open.shown().0.is_empty());
        assert!(run_until_slow(&mut harness, |app| {
            let (files, _) = app.quick_open.shown();
            files.contains(&"unseen.txt") && !files.contains(&far.as_str())
        }));
        drop(harness);
        remove_project(&dir);
        remove_project(outside.parent().unwrap());
    }

    #[test]
    fn 닫을_때_저장을_골라도_밖에서_바뀐_파일은_덮지_않고_남긴다() {
        let dir = real_path(&search_project("close-conflict"));
        let [plain, conflict] = ["보통.txt", "충돌.txt"].map(|n| dir.join(n));
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run();
        for path in [&conflict, &plain] {
            fs::write(path, "처음\n").unwrap();
            let app = harness.state_mut();
            app.open_file(path.clone());
            let i = app.active.unwrap();
            app.docs[i].buffer.insert("고침 ", Instant::now());
        }
        fs::write(&conflict, "밖에서\n").unwrap();
        harness.state_mut().docs[0].on_disk_changed(Indent::Spaces(4));
        let disk = |path: &Path| fs::read_to_string(path).unwrap();
        let choose = |h: &mut Harness<'_, FerriteApp>, pending: PendingClose, choice: &str| {
            h.state_mut().pending_close = Some(pending);
            h.run();
            // 탭을 닫을 때 묻는 글에는 탭의 `●`가 아니라 파일 이름만 쓴다.
            assert!(h.query_by_label_contains("'●").is_none());
            h.get_by_label(choice).click();
            h.run();
        };
        // 탭을 닫을 때.
        choose(&mut harness, PendingClose::Tab(0), "저장");
        let app = harness.state();
        assert_eq!(disk(&conflict), "밖에서\n");
        assert_eq!(
            (app.docs.len(), app.active),
            (2, Some(0)),
            "닫지 않고 보인다"
        );
        assert!(app.status.starts_with("닫지 않았습니다"), "{}", app.status);
        // 앱을 끌 때: 나머지는 저장하고, 남은 것이 있어 끝내지 않는다.
        harness.state_mut().active = Some(1);
        choose(&mut harness, PendingClose::App, "저장");
        let app = harness.state();
        assert_eq!(disk(&conflict), "밖에서\n");
        assert_eq!(disk(&plain), "고침 처음\n");
        assert_eq!((app.allow_close, app.active), (false, Some(0)));
        let status = &app.status;
        assert!(
            status.starts_with("끝내지 않았습니다") && status.contains("충돌.txt"),
            "{status}"
        );
        // 버리고 끝낼 수 있다.
        choose(&mut harness, PendingClose::App, "저장 안 함");
        assert!(harness.state().allow_close);
        assert_eq!(disk(&conflict), "밖에서\n");
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 모두_저장은_고친_파일을_저장하고_밖에서_바뀐_파일은_남겨_알린다() {
        let dir = real_path(&search_project("save-all"));
        let names = [
            "a.txt",
            "b.txt",
            "충돌.txt",
            "지움.txt",
            "못씀.txt",
            "그대로.txt",
        ];
        let [a, b, conflict, removed, failing, clean] = names.map(|n| dir.join(n));
        for name in names {
            fs::write(dir.join(name), "처음\n").unwrap();
        }
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run();
        let edit = |harness: &mut Harness<'_, FerriteApp>, path: &Path, text: &str| {
            let app = harness.state_mut();
            app.open_file(path.to_path_buf());
            let i = app.active.unwrap();
            app.docs[i].buffer.insert(text, Instant::now());
            i
        };
        let disk = |path: &Path| fs::read_to_string(path).unwrap();
        harness.state_mut().open_file(clean);
        for path in [&a, &b, &removed] {
            edit(&mut harness, path, "고침 ");
        }
        fs::remove_file(&removed).unwrap();
        let i = edit(&mut harness, &conflict, "고침 ");
        fs::write(&conflict, "밖에서\n").unwrap();
        harness.state_mut().docs[i].on_disk_changed(Indent::Spaces(4));
        // 그 인코딩으로 쓸 수 없는 글자가 있으면 저장하지 못한다.
        let i = edit(&mut harness, &failing, "é");
        harness.state_mut().docs[i].encoding = Encoding::Cp949;
        // 화면을 그리면 늦게 온 파일 감시 알림("삭제되었습니다")이 상태 줄을 덮을 수 있어 바로 본다.
        harness.state_mut().save_all();
        assert_eq!([disk(&a), disk(&b)], ["고침 처음\n", "고침 처음\n"]);
        assert_eq!(disk(&conflict), "밖에서\n", "밖에서 바뀐 것을 덮지 않는다");
        assert!(!removed.exists(), "지운 파일을 되살리지 않는다");
        assert_eq!(disk(&failing), "처음\n");
        let status = &harness.state().status;
        assert!(
            status.starts_with("파일 2개를 저장했습니다 · 저장 실패: "),
            "{status}"
        );
        for part in [
            "못씀.txt",
            "밖에서 바뀌어 남긴 파일: 충돌.txt",
            "다시 만듭니다): 지움.txt",
        ] {
            assert!(status.contains(part), "{status}");
        }
        // 단축키로도 부른다.
        edit(&mut harness, &a, "또 ");
        harness.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::ALT), Key::S);
        harness.run();
        assert!(disk(&a).contains("또 "));
        // 남은 것이 없으면 그렇게 알린다.
        let app = harness.state_mut();
        app.docs.retain(|d| !d.is_dirty());
        app.active = Some(0);
        app.save_all();
        assert_eq!(app.status, "저장할 파일이 없습니다");
        drop(harness);
        remove_project(&dir);
    }

    /// 화면 읽기용으로 알린 터미널 글자.
    fn terminal_text(harness: &Harness<'_, FerriteApp>) -> String {
        harness
            .query_by_role(egui::accesskit::Role::Terminal)
            .and_then(|node| node.value())
            .unwrap_or_default()
    }

    /// 터미널 글자가 조건에 맞을 때까지(최대 60초) 기다린다. 시험이 함께 도는 Windows CI 러너에서는
    /// PowerShell이 20초 넘게 걸리기도 했다(셸은 살아 있었다).
    fn wait_for_terminal(harness: &mut Harness<'_, FerriteApp>, done: impl Fn(&str) -> bool) {
        for _ in 0..1200 {
            harness.run_ok();
            if done(&terminal_text(harness)) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let app = harness.state();
        panic!(
            "터미널 시간 초과({}, 창 보임 {}). 화면:\n{}",
            app.terminal.describe(),
            dock::is_shown(&app.layout, Pane::Terminal),
            terminal_text(harness)
        );
    }

    #[test]
    fn 도구_창은_탭으로_모이고_닫거나_배치를_초기화한다() {
        let dir = search_project("dock");
        let file = dir.join("src/main/java/egov/web/SampleController.java");
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(file.clone())));
        harness.run_ok();
        harness.get_by_label("프로젝트");
        harness.get_by_label("에디터");
        let shown = |h: &Harness<'_, FerriteApp>, pane| dock::is_shown(&h.state().layout, pane);
        let exists =
            |h: &Harness<'_, FerriteApp>, pane| h.state().layout.tiles.find_pane(&pane).is_some();

        // 검색 창을 열고, 상태바로 문제 창을 열면 같은 묶음의 앞 탭이 된다.
        harness.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::F);
        harness.run_ok();
        assert!(shown(&harness, Pane::Search));
        harness.get_by_label_contains(" · 경고").click();
        harness.run_ok();
        assert!(shown(&harness, Pane::Problems) && !shown(&harness, Pane::Search));

        // 탭을 누르면 앞으로 온다. 탭의 닫기 단추로 닫는다(검색이 먼저 열려 첫 탭).
        harness.get_by_label("검색").click();
        harness.run_ok();
        assert!(shown(&harness, Pane::Search) && !shown(&harness, Pane::Problems));
        harness.get_all_by_label("Close").next().unwrap().click();
        harness.run_ok();
        assert!(!exists(&harness, Pane::Search));
        assert!(shown(&harness, Pane::Problems));

        // 보기 > 창 배치 초기화는 도구 창을 모두 걷는다.
        harness.get_by_label("보기").click();
        harness.run_ok();
        harness.get_by_label("창 배치 초기화").click();
        harness.run_ok();
        assert!(!exists(&harness, Pane::Problems));
        harness.get_by_label("에디터");
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 에디터를_나누면_양쪽이_다른_파일을_보이고_고른_쪽이_포커스를_받는다() {
        let dir = real_path(&search_project("split"));
        let files = ["one.txt", "two.txt", "three.txt"].map(|n| dir.join(n));
        for path in &files {
            fs::write(path, "글\n").unwrap();
        }
        let mut harness = harness_builder()
            .with_size(egui::vec2(1400.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        for path in files.iter().chain([&files[0]]) {
            harness.state_mut().open_file(path.clone());
        }
        harness.run_ok();
        // (포커스 쪽 문서, (다른 쪽 문서, 오른쪽에 포커스))
        let state = |h: &Harness<'_, FerriteApp>| {
            let app = h.state();
            let name = |i: Option<usize>| i.map(|i| app.docs[i].name());
            let split = app.split.as_ref().map(|s| (name(s.other), s.right));
            (name(app.active), split)
        };
        let both = |focus: &str, other: &str, right: bool| {
            (
                Some(focus.to_owned()),
                Some((Some(other.to_owned()), right)),
            )
        };
        // 나누면 오른쪽에 다음 탭이 보인다. 탭은 양쪽에 다 있다(트리의 이름, 왼쪽 탭, 오른쪽 탭 순).
        harness.key_press_modifiers(Modifiers::COMMAND, Key::Backslash);
        harness.run_ok();
        assert_eq!(state(&harness), both("one.txt", "two.txt", false));
        harness.get_by_label("에디터 2");
        let tab = |h: &Harness<'_, FerriteApp>, name: &str, right: bool| {
            let tabs: Vec<_> = h.get_all_by_label(name).collect();
            assert_eq!(tabs.len(), 3, "{name}");
            tabs[if right { 2 } else { 1 }].click();
        };
        // 오른쪽 탭을 누르면 오른쪽이 포커스를 받고 그 파일을 보인다. 왼쪽은 보던 것을 그대로 보인다.
        tab(&harness, "three.txt", true);
        harness.run_ok();
        assert_eq!(state(&harness), both("three.txt", "one.txt", true));
        tab(&harness, "two.txt", false);
        harness.run_ok();
        assert_eq!(state(&harness), both("two.txt", "three.txt", false));
        // 앞의 탭을 닫아도 양쪽이 보던 파일은 그대로다.
        harness.state_mut().close_tab(0);
        harness.run_ok();
        assert_eq!(state(&harness), both("two.txt", "three.txt", false));
        // 다른 쪽 에디터를 누르면 그쪽이 포커스를 받는다.
        let editors = || egui::accesskit::Role::MultilineTextInput;
        let right = harness.get_all_by_role(editors()).last().unwrap();
        right.click();
        harness.run_ok();
        assert_eq!(state(&harness), both("three.txt", "two.txt", true));
        // 보기 메뉴로 합치면 포커스가 있던 쪽의 파일이 남는다.
        harness.get_by_label("보기").click();
        harness.run_ok();
        harness.get_by_label_contains("에디터 합치기").click();
        harness.run_ok();
        assert_eq!(state(&harness), (Some("three.txt".to_owned()), None));
        assert!(
            harness
                .state()
                .layout
                .tiles
                .find_pane(&Pane::Editor2)
                .is_none()
        );
        // 다시 나눠 둘째 에디터 탭을 닫아도 합쳐진다.
        harness.key_press_modifiers(Modifiers::COMMAND, Key::Backslash);
        harness.run_ok();
        assert!(harness.state().split.is_some());
        harness.get_by_label("Close").click();
        harness.run_ok();
        assert!(harness.state().split.is_none());
        assert!(
            harness
                .state()
                .layout
                .tiles
                .find_pane(&Pane::Editor2)
                .is_none()
        );
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 이름과_줄_번호_창은_메뉴로_열어도_입력을_받고_닫으면_에디터로_돌아온다() {
        let (mut harness, dir) = open_text("prompt-focus", "a.txt", "word\n둘\n");
        for (menu, item) in [("편집", "줄로 가기"), ("코드", "기호 이름 바꾸기")] {
            harness.get_by_label(menu).click();
            harness.run_ok();
            harness.get_by_label_contains(item).click();
            harness.run_ok();
            harness.event(egui::Event::Text("2".into()));
            harness.run_ok();
            let name = harness.state().name_prompt.as_ref().map(|p| p.name.clone());
            assert_eq!(name.as_deref(), Some("2"), "{item}");
            harness.key_press(Key::Escape);
            harness.run_ok();
            assert!(harness.state().name_prompt.is_none());
            let editor = harness.get_by_role(egui::accesskit::Role::MultilineTextInput);
            assert!(editor.is_focused(), "{item}");
        }
        harness.key_press_modifiers(Modifiers::COMMAND, Key::G);
        harness.run_ok();
        assert!(harness.state().name_prompt.is_some());
        harness.key_press(Key::Escape);
        harness.run_ok();
        let editor = harness.get_by_role(egui::accesskit::Role::MultilineTextInput);
        assert!(editor.is_focused());
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 이름_창은_원래_이름을_골라_두어_바로_치면_바뀐다() {
        let dir = real_path(&search_project("name-prompt"));
        let file = dir.join("회원.목록.txt");
        fs::write(&file, "이름 = 1\n").unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        harness.state_mut().open_file(file.clone());
        harness.run_ok();
        let typed = |h: &mut Harness<'_, FerriteApp>| {
            h.run_ok();
            h.event(egui::Event::Text("새".to_owned()));
            h.run_ok();
            h.state().name_prompt.as_ref().unwrap().name.clone()
        };
        harness.state_mut().open_symbol_rename();
        assert_eq!(typed(&mut harness), "새");
        // 이어 치면 고른 것이 없으니 뒤에 붙는다.
        assert_eq!(typed(&mut harness), "새새");
        harness.state_mut().name_prompt = None;
        harness.run_ok();
        // 파일 이름은 확장자를 남긴다.
        let rename = TreeAction::Rename(file);
        harness.state_mut().handle_tree_action(rename);
        assert_eq!(typed(&mut harness), "새.txt");
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn alt_단축키의_글자는_본문에_들어가지_않는다() {
        let dir = real_path(&search_project("alt-text"));
        let file = dir.join("one.txt");
        fs::write(&file, "글\n").unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        harness.state_mut().open_file(file);
        harness.state_mut().focus_editor = true;
        harness.run_ok();
        assert!(harness.state().editor_focused);
        // egui-winit처럼 키 바로 뒤에 글자를 보낸다.
        let press = |h: &mut Harness<'_, FerriteApp>, modifiers, key, text: &str| {
            h.input_mut().events.extend([
                egui::Event::ModifiersChanged(modifiers),
                egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers,
                },
                egui::Event::Text(text.to_owned()),
                egui::Event::ModifiersChanged(Modifiers::NONE),
            ]);
            h.run_ok();
            h.state().docs[0].buffer.text().to_string()
        };
        let alt_shift = Modifiers::ALT.plus(Modifiers::SHIFT);
        assert_eq!(press(&mut harness, alt_shift, Key::H, "H"), "글\n");
        assert_eq!(press(&mut harness, alt_shift, Key::F, "F"), "글\n");
        // 단축키가 아닌 글자는 그대로 들어간다.
        assert_eq!(press(&mut harness, Modifiers::SHIFT, Key::H, "H"), "H글\n");
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 나눴다_합치면_프로젝트_창의_폭이_그대로다() {
        let dir = real_path(&search_project("split-width"));
        fs::write(dir.join("one.txt"), "글\n").unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1400.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        harness.state_mut().open_file(dir.join("one.txt"));
        harness.run_ok();
        let width = |h: &Harness<'_, FerriteApp>| {
            let tiles = &h.state().layout.tiles;
            let project = tiles.find_pane(&Pane::Project).unwrap();
            tiles.rect(project).unwrap().width()
        };
        let before = width(&harness);
        // 명령으로 합칠 때와 둘째 에디터 탭의 ×로 닫을 때.
        for close in [false, true] {
            harness.state_mut().toggle_split();
            harness.run_ok();
            assert!((width(&harness) - before).abs() < 2.0, "나눌 때");
            match close {
                true => harness.get_by_label("Close").click(),
                false => harness.state_mut().toggle_split(),
            }
            harness.run_ok();
            let editor2 = harness.state().layout.tiles.find_pane(&Pane::Editor2);
            assert!(harness.state().split.is_none() && editor2.is_none());
            let after = width(&harness);
            assert!((after - before).abs() < 2.0, "{close}: {before} → {after}");
        }
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 탭이_넘치면_고른_탭이_보이게_탭_줄을_민다() {
        let dir = real_path(&search_project("tabs-overflow"));
        let files: Vec<_> = (0..12)
            .map(|i| dir.join(format!("long-file-name-{i:02}.txt")))
            .collect();
        for path in &files {
            fs::write(path, "글\n").unwrap();
        }
        let mut harness = harness_builder()
            .with_size(egui::vec2(1000.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        for path in &files {
            harness.state_mut().open_file(path.clone());
        }
        // 고른 탭은 에디터의 이름이라 이름으로는 찾지 못한다. 트리의 이름 다음에 나오는 단추를 찾는다.
        let visible = |h: &Harness<'_, FerriteApp>, name: &str| {
            let tab = h
                .get_all_by_role(egui::accesskit::Role::Button)
                .rfind(|n| n.accesskit_node().label().as_deref() == Some(name))
                .unwrap()
                .rect();
            let tiles = &h.state().layout.tiles;
            let editor = tiles.rect(tiles.find_pane(&Pane::Editor).unwrap()).unwrap();
            // 창의 안쪽 여백을 뺀 탭 줄의 폭.
            let row = editor.x_range().expand(-8.0);
            row.contains(tab.min.x) && row.contains(tab.max.x)
        };
        harness.run_ok();
        assert!(visible(&harness, "long-file-name-11.txt"));
        assert!(!visible(&harness, "long-file-name-00.txt"));
        // 고쳐서 탭이 넓어져도 끝이 잘리지 않는다.
        harness.state_mut().docs[11]
            .buffer
            .insert("고침 ", Instant::now());
        harness.run_ok();
        assert!(visible(&harness, "● long-file-name-11.txt"));
        // 앞의 탭을 고정해 줄이 밀려도 마찬가지다.
        harness.state_mut().toggle_pin(0);
        harness.run_ok();
        assert!(visible(&harness, "● long-file-name-11.txt"));
        harness.state_mut().toggle_pin(0);
        harness.state_mut().open_file(files[0].clone());
        harness.run_ok();
        assert!(visible(&harness, "long-file-name-00.txt"));
        // 스크롤 막대가 탭을 덮지 않는다: 마우스를 올려 둔 탭의 아래쪽을 오른쪽 클릭해도 메뉴가 뜬다.
        let tab = harness
            .get_all_by_label("long-file-name-01.txt")
            .last()
            .unwrap()
            .rect();
        let pos = egui::pos2(tab.center().x, tab.max.y - 3.0);
        harness.event(egui::Event::PointerMoved(pos));
        harness.run_ok();
        for pressed in [true, false] {
            harness.event(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Secondary,
                pressed,
                modifiers: Modifiers::NONE,
            });
        }
        harness.run_ok();
        assert!(harness.query_by_label("탭 고정").is_some());
        harness.key_press(Key::Escape);
        harness.run_ok();
        // 막대가 없는 대신 휠로 민다.
        harness.event(egui::Event::PointerMoved(pos));
        harness.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -300.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: Modifiers::NONE,
        });
        harness.run_ok();
        assert!(!visible(&harness, "long-file-name-00.txt"));
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 나눈_양쪽이_같은_파일이면_커서를_따로_두고_편집을_따라간다() {
        let dir = real_path(&search_project("split-same"));
        let file = dir.join("long.txt");
        let text: String = (0..10).map(|i| format!("줄{i}\n")).collect();
        fs::write(&file, text).unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1400.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        harness.state_mut().open_file(file.clone());
        // 탭이 하나뿐이라 양쪽이 같은 파일을 보인다.
        harness.state_mut().toggle_split();
        harness.run_ok();
        let split = harness.state().split.as_ref().map(|s| s.other);
        assert_eq!(split, Some(harness.state().active));
        let line = |h: &Harness<'_, FerriteApp>| {
            let app = h.state();
            let buffer = &app.docs[app.active.unwrap()].buffer;
            buffer.pos_to_line_col(buffer.selection().head).0
        };
        let caret = |h: &mut Harness<'_, FerriteApp>, line: usize| {
            let app = h.state_mut();
            let buffer = &mut app.docs[app.active.unwrap()].buffer;
            buffer.move_to(buffer.line_start(line), false);
            h.run_ok();
        };
        // 왼쪽에서 다섯째 줄로 가도 오른쪽은 처음 자리(맨 앞)에 있다.
        caret(&mut harness, 5);
        harness.state_mut().focus_pane(true);
        harness.run_ok();
        assert_eq!(line(&harness), 0);
        // 오른쪽에서 맨 앞에 줄을 넣으면 왼쪽 커서도 한 줄 내려간다.
        let app = harness.state_mut();
        app.docs[app.active.unwrap()]
            .buffer
            .insert("새 줄\n", Instant::now());
        harness.run_ok();
        assert_eq!(line(&harness), 1);
        harness.state_mut().focus_pane(false);
        harness.run_ok();
        assert_eq!(line(&harness), 6);
        // 왼쪽에서 움직여도 오른쪽 자리는 남는다.
        caret(&mut harness, 9);
        harness.state_mut().focus_pane(true);
        harness.run_ok();
        assert_eq!(line(&harness), 1);
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 탭을_오른쪽_클릭해_닫고_옆에_열고_경로를_복사한다() {
        let dir = real_path(&search_project("tab-menu"));
        let files = ["one.txt", "two.txt", "three.txt"].map(|n| dir.join(n));
        for path in &files {
            fs::write(path, "글\n").unwrap();
        }
        let mut harness = harness_builder()
            .with_size(egui::vec2(1400.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        for path in files.iter().chain([&files[0]]) {
            harness.state_mut().open_file(path.clone());
        }
        harness.run_ok();
        // 트리의 이름 다음에 탭이 나온다(나누면 왼쪽 탭, 오른쪽 탭).
        let menu = |h: &mut Harness<'_, FerriteApp>, name: &str, item: &str| {
            h.get_all_by_label(name).nth(1).unwrap().click_secondary();
            h.run_ok();
            h.get_by_label(item).click();
            h.step();
        };
        let copied = |h: &Harness<'_, FerriteApp>| {
            h.output()
                .platform_output
                .commands
                .iter()
                .find_map(|c| match c {
                    egui::OutputCommand::CopyText(text) => Some(text.clone()),
                    _ => None,
                })
        };
        menu(&mut harness, "two.txt", "상대 경로 복사");
        assert_eq!(copied(&harness).as_deref(), Some("two.txt"));
        harness.run_ok();
        menu(&mut harness, "two.txt", "경로 복사");
        assert_eq!(copied(&harness), Some(files[1].display().to_string()));
        harness.run_ok();
        // 옆 에디터에 열면 나눠 오른쪽에 그 파일, 왼쪽은 보던 파일이다.
        menu(&mut harness, "three.txt", "옆 에디터에 열기");
        harness.run_ok();
        let state = |h: &Harness<'_, FerriteApp>| {
            let app = h.state();
            let name = |i: Option<usize>| i.map(|i| app.docs[i].name());
            let split = app.split.as_ref().map(|s| (name(s.other), s.right));
            (name(app.active), split)
        };
        let both = (
            Some("three.txt".to_owned()),
            Some((Some("one.txt".to_owned()), true)),
        );
        assert_eq!(state(&harness), both);
        assert!(
            harness
                .state()
                .layout
                .tiles
                .find_pane(&Pane::Editor2)
                .is_some()
        );
        // 포커스가 없는 왼쪽의 탭에서 열어도 그 반대쪽(오른쪽)에 연다.
        menu(&mut harness, "two.txt", "옆 에디터에 열기");
        harness.run_ok();
        let both = (
            Some("two.txt".to_owned()),
            Some((Some("one.txt".to_owned()), true)),
        );
        assert_eq!(state(&harness), both);
        // 다른 탭 모두 닫기는 저장하지 않은 탭을 남긴다.
        let app = harness.state_mut();
        app.docs[0].buffer.insert("고침 ", Instant::now());
        harness.run_ok();
        menu(&mut harness, "two.txt", "다른 탭 모두 닫기");
        harness.run_ok();
        let names: Vec<String> = harness.state().docs.iter().map(Document::name).collect();
        assert_eq!(names, ["one.txt", "two.txt"]);
        assert_eq!(
            harness.state().status,
            "저장하지 않은 탭 1개는 닫지 않았습니다"
        );
        menu(&mut harness, "two.txt", "닫기");
        harness.run_ok();
        let names: Vec<String> = harness.state().docs.iter().map(Document::name).collect();
        assert_eq!(names, ["one.txt"]);
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 고정한_탭은_앞으로_모이고_다른_탭_모두_닫기에서_남는다() {
        let dir = real_path(&search_project("pin-tab"));
        let files = ["one.txt", "two.txt", "three.txt"].map(|n| dir.join(n));
        for path in &files {
            fs::write(path, "글\n").unwrap();
        }
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        // one.txt를 고른 탭으로 둔다(고른 탭은 에디터의 이름이 되어 이름으로 찾지 못한다).
        for path in files.iter().chain([&files[0]]) {
            harness.state_mut().open_file(path.clone());
        }
        harness.run_ok();
        // 트리의 이름 다음에 탭이 나온다.
        let menu = |h: &mut Harness<'_, FerriteApp>, tab: &str, item: &str| {
            h.get_all_by_label(tab).last().unwrap().click_secondary();
            h.run_ok();
            h.get_by_label(item).click();
            h.run_ok();
        };
        let state = |h: &Harness<'_, FerriteApp>| -> Vec<(String, bool)> {
            h.state()
                .docs
                .iter()
                .map(|d| (d.name(), d.pinned))
                .collect()
        };
        let row = |name: &str, pinned: bool| (name.to_owned(), pinned);
        // 고정한 탭에는 ◆가 붙는다(트리의 이름은 그대로).
        menu(&mut harness, "three.txt", "탭 고정");
        assert_eq!(
            state(&harness),
            [
                row("three.txt", true),
                row("one.txt", false),
                row("two.txt", false)
            ]
        );
        assert_eq!(
            harness.state().docs[harness.state().active.unwrap()].name(),
            "one.txt"
        );
        // 고정한 탭은 다른 탭 모두 닫기에서 남는다.
        menu(&mut harness, "two.txt", "다른 탭 모두 닫기");
        assert_eq!(
            state(&harness),
            [row("three.txt", true), row("two.txt", false)]
        );
        // 풀면 고정한 탭들 바로 뒤(여기서는 맨 앞)에 남는다.
        menu(&mut harness, "◆ three.txt", "고정 풀기");
        assert_eq!(
            state(&harness),
            [row("three.txt", false), row("two.txt", false)]
        );
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 탭을_끌어_놓으면_그_자리로_옮긴다() {
        let dir = real_path(&search_project("tab-drag"));
        let files = ["one.txt", "two.txt", "three.txt"].map(|n| dir.join(n));
        for path in &files {
            fs::write(path, "글\n").unwrap();
        }
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        for path in &files {
            harness.state_mut().open_file(path.clone());
        }
        harness.run_ok();
        let names = |h: &Harness<'_, FerriteApp>| -> Vec<String> {
            h.state().docs.iter().map(Document::name).collect()
        };
        // 트리의 이름 다음에 탭이 나온다(고른 탭 three.txt는 에디터의 이름이 되어 찾지 않는다).
        let tab = |h: &Harness<'_, FerriteApp>, name: &str| {
            h.get_all_by_label(name).nth(1).unwrap().rect()
        };
        let (from, to) = (
            tab(&harness, "one.txt").center(),
            tab(&harness, "two.txt").center(),
        );
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        harness.event(egui::Event::PointerMoved(from));
        harness.step();
        harness.event(button(from, true));
        harness.step();
        for k in 1..=5 {
            harness.event(egui::Event::PointerMoved(
                from + (to - from) * (k as f32 / 5.0),
            ));
            harness.step();
        }
        harness.event(button(to, false));
        harness.run_ok();
        assert_eq!(names(&harness), ["two.txt", "one.txt", "three.txt"]);
        assert_eq!(harness.state().active, Some(2), "고른 탭은 그대로");
        // 나눠 있으면 양쪽이 보이던 문서가 그대로다.
        let app = harness.state_mut();
        app.toggle_split();
        let shown = |app: &FerriteApp| {
            let name = |i: Option<usize>| i.map(|i| app.docs[i].name());
            (
                name(app.active),
                name(app.split.as_ref().and_then(|s| s.other)),
            )
        };
        let before = shown(app);
        app.move_tab(2, 0);
        assert_eq!(shown(app), before);
        let order: Vec<String> = app.docs.iter().map(Document::name).collect();
        assert_eq!(order, ["three.txt", "two.txt", "one.txt"]);
        app.move_tab(0, 2);
        assert_eq!(shown(app), before, "오른쪽으로 옮겨도");
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn ctrl_tab으로_탭을_돌며_넘긴다() {
        let dir = real_path(&search_project("tab-cycle"));
        let files = ["one.txt", "two.txt", "three.txt"].map(|n| dir.join(n));
        for path in &files {
            fs::write(path, "글\n").unwrap();
        }
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        for path in &files {
            harness.state_mut().open_file(path.clone());
        }
        harness.run_ok();
        // 에디터에 포커스가 있어도(Tab은 들여쓰기다) 탭을 넘긴다.
        harness
            .get_by_role(egui::accesskit::Role::MultilineTextInput)
            .focus();
        harness.run_ok();
        let name = |h: &Harness<'_, FerriteApp>| {
            let app = h.state();
            app.docs[app.active.unwrap()].name()
        };
        let press = |h: &mut Harness<'_, FerriteApp>, shift: bool| {
            let modifiers = match shift {
                true => Modifiers::CTRL.plus(Modifiers::SHIFT),
                false => Modifiers::CTRL,
            };
            h.key_press_modifiers(modifiers, Key::Tab);
            h.run_ok();
        };
        assert_eq!(name(&harness), "three.txt");
        press(&mut harness, false);
        assert_eq!(name(&harness), "one.txt", "끝에서 처음으로 돈다");
        press(&mut harness, false);
        assert_eq!(name(&harness), "two.txt");
        press(&mut harness, true);
        press(&mut harness, true);
        assert_eq!(name(&harness), "three.txt", "처음에서 끝으로 돈다");
        let texts: Vec<String> = harness
            .state()
            .docs
            .iter()
            .map(|d| d.buffer.text())
            .collect();
        assert_eq!(texts, ["글\n"; 3], "Tab이 에디터에 들어가지 않는다");
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 최근_폴더를_파일_메뉴에서_골라_연다() {
        let a = real_path(&search_project("recent-a"));
        let b = real_path(&search_project("recent-b"));
        let store_dir = real_path(&search_project("recent-store"));
        let store = store_dir.join("recent.json");
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(a.clone())));
        harness.run_ok();
        // 켤 때 연 폴더가 맨 앞에 있다. 다른 폴더를 열면 그것이 맨 앞이 된다.
        assert_eq!(harness.state().recent, vec![a.clone()]);
        let app = harness.state_mut();
        app.recent_file = Some(store.clone());
        app.open_folder(&b);
        assert_eq!(app.recent, [b.clone(), a.clone()]);
        let saved: Vec<PathBuf> =
            serde_json::from_str(&fs::read_to_string(&store).unwrap()).unwrap();
        assert_eq!(saved, [b.clone(), a.clone()]);
        harness.run_ok();
        let pick = |h: &mut Harness<'_, FerriteApp>, dir: &Path| {
            h.get_by_label("파일").click();
            h.run_ok();
            h.get_by_label("최근 폴더").click();
            h.run_ok();
            h.get_by_label(&dir.display().to_string()).click();
            h.run_ok();
        };
        pick(&mut harness, &a);
        let root = harness
            .state()
            .tree
            .as_ref()
            .map(|t| t.root().to_path_buf());
        assert_eq!(root, Some(a.clone()));
        assert_eq!(harness.state().recent, [a.clone(), b.clone()]);
        // 없어진 폴더를 고르면 목록에서 뺀다.
        let gone = store_dir.join("gone");
        harness.state_mut().recent.push(gone.clone());
        harness.run_ok();
        pick(&mut harness, &gone);
        assert_eq!(harness.state().recent, [a.clone(), b.clone()]);
        assert!(harness.state().status.starts_with("폴더가 없어"));
        drop(harness);
        for dir in [&a, &b, &store_dir] {
            remove_project(dir);
        }
    }

    #[test]
    fn 프로젝트를_다시_열면_열려_있던_탭을_커서_자리까지_되살린다() {
        let dir = real_path(&search_project("session"));
        let other = real_path(&search_project("session-other"));
        let store = other.join("sessions.json");
        let files = ["one.txt", "two.txt", "gone.txt"].map(|n| dir.join(n));
        for path in &files {
            fs::write(path, "첫\n둘\n셋\n").unwrap();
        }
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        let app = harness.state_mut();
        app.sessions_file = Some(store.clone());
        for path in &files {
            app.open_file(path.clone());
        }
        let buffer = &mut app.docs[1].buffer;
        buffer.move_to(buffer.line_start(2), false);
        // 마지막에 연 것(gone.txt)이 아닌 탭을 고른다.
        app.open_file(files[0].clone());
        // 다른 폴더를 열면 떠나는 프로젝트의 탭을 적어 둔다(그 폴더에는 적어 둔 것이 없다).
        app.open_folder(&other);
        let saved = fs::read_to_string(&store).unwrap();
        assert!(saved.contains("two.txt"), "{saved}");
        // 탭을 모두 닫고 파일 하나를 지운 뒤 처음 프로젝트를 다시 연다.
        while !app.docs.is_empty() {
            app.close_tab(0);
        }
        fs::remove_file(&files[2]).unwrap();
        app.open_folder(&dir);
        harness.run_ok();
        let app = harness.state();
        let names: Vec<String> = app.docs.iter().map(Document::name).collect();
        assert_eq!(names, ["one.txt", "two.txt"], "지워진 파일은 건너뛴다");
        assert!(!app.status.starts_with("열기 실패"), "{}", app.status);
        assert_eq!(app.docs[app.active.unwrap()].name(), "one.txt", "고른 탭");
        let two = &app.docs[1].buffer;
        assert_eq!(two.pos_to_line_col(two.selection().head).0, 2, "커서 자리");
        drop(harness);
        remove_project(&dir);
        remove_project(&other);
    }

    #[test]
    fn 프로젝트를_다시_열면_고정한_탭과_나눈_에디터도_되살린다() {
        let dir = real_path(&search_project("session-split"));
        let other = real_path(&search_project("session-split-other"));
        let store = other.join("sessions.json");
        let files = ["one.txt", "two.txt", "three.txt"].map(|n| dir.join(n));
        let stays = other.join("stays.txt");
        for path in files.iter().chain([&stays]) {
            fs::write(path, "글\n").unwrap();
        }
        let mut harness = harness_builder()
            .with_size(egui::vec2(1400.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        let app = harness.state_mut();
        app.sessions_file = Some(store.clone());
        for path in &files {
            app.open_file(path.clone());
        }
        // three.txt를 고정하고, 왼쪽에 그것을, 오른쪽(포커스)에 two.txt를 둔다.
        // 고정해 맨 앞으로 간 것을 다시 고른다.
        app.toggle_pin(2);
        app.open_file(files[2].clone());
        app.toggle_split();
        app.focus_pane(true);
        app.open_file(files[1].clone());
        let state = |app: &FerriteApp| {
            let name = |i: Option<usize>| i.map(|i| app.docs[i].name());
            let tabs: Vec<_> = app.docs.iter().map(|d| (d.name(), d.pinned)).collect();
            let split = app.split.as_ref().map(|s| (name(s.other), s.right));
            (tabs, name(app.active), split)
        };
        let leave = |app: &mut FerriteApp| {
            app.open_folder(&other);
            while !app.docs.is_empty() {
                app.close_tab(0);
            }
            if app.split.is_some() {
                app.toggle_split();
            }
        };
        leave(app);
        // 다른 프로젝트의 탭이 남아 있어도 고정한 탭은 그 앞으로 가고, 나머지는 제 파일을 찾는다.
        app.open_file(stays.clone());
        app.open_folder(&dir);
        harness.run_ok();
        let tab = |name: &str, pinned: bool| (name.to_owned(), pinned);
        assert_eq!(
            state(harness.state()),
            (
                vec![
                    tab("three.txt", true),
                    tab("stays.txt", false),
                    tab("one.txt", false),
                    tab("two.txt", false)
                ],
                Some("two.txt".to_owned()),
                Some((Some("three.txt".to_owned()), true))
            )
        );
        let layout = &harness.state().layout;
        assert!(layout.tiles.find_pane(&Pane::Editor2).is_some());
        // 다른 쪽에 있던 파일이 지워졌으면 나누지 않는다.
        leave(harness.state_mut());
        fs::remove_file(&files[2]).unwrap();
        harness.state_mut().open_folder(&dir);
        harness.run_ok();
        assert_eq!(state(harness.state()).2, None);
        // 고정과 나눈 상태가 없던 때 적은 파일도 읽는다.
        leave(harness.state_mut());
        let root = dir.to_str().unwrap();
        let old =
            serde_json::json!({ root: { "files": [[files[0], 0], [files[1], 0]], "active": 0 } });
        fs::write(&store, old.to_string()).unwrap();
        harness.state_mut().open_folder(&dir);
        harness.run_ok();
        assert_eq!(
            state(harness.state()),
            (
                vec![tab("one.txt", false), tab("two.txt", false)],
                Some("one.txt".to_owned()),
                None
            )
        );
        drop(harness);
        remove_project(&dir);
        remove_project(&other);
    }

    #[test]
    fn 닫은_탭을_닫은_차례의_거꾸로_커서_자리까지_다시_연다() {
        let dir = real_path(&search_project("reopen"));
        let files = ["one.txt", "two.txt", "three.txt"].map(|n| dir.join(n));
        for path in &files {
            fs::write(path, "첫\n둘\n셋\n").unwrap();
        }
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        for path in &files {
            harness.state_mut().open_file(path.clone());
        }
        let app = harness.state_mut();
        let buffer = &mut app.docs[1].buffer;
        buffer.move_to(buffer.line_start(2), false);
        // two.txt, three.txt 차례로 닫는다.
        app.close_tab(1);
        app.close_tab(1);
        harness.run_ok();
        let active = |h: &Harness<'_, FerriteApp>| {
            let app = h.state();
            let doc = &app.docs[app.active.unwrap()];
            (
                doc.name(),
                doc.buffer.pos_to_line_col(doc.buffer.selection().head).0,
            )
        };
        let reopen = |h: &mut Harness<'_, FerriteApp>| {
            h.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::T);
            h.run_ok();
        };
        reopen(&mut harness);
        assert_eq!(active(&harness), ("three.txt".to_owned(), 0));
        reopen(&mut harness);
        assert_eq!(active(&harness), ("two.txt".to_owned(), 2), "커서 자리까지");
        // 닫은 뒤 지워진 파일은 건너뛴다.
        harness.state_mut().close_tab(0);
        fs::remove_file(&files[0]).unwrap();
        reopen(&mut harness);
        assert_eq!(harness.state().status, "다시 열 탭이 없습니다");
        assert_eq!(harness.state().docs.len(), 2);
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 단축키로_지금_파일을_트리에서_본다() {
        let dir = real_path(&search_project("reveal-key"));
        let deep = dir.join("x/y/here.txt");
        fs::create_dir_all(deep.parent().unwrap()).unwrap();
        fs::write(&deep, "글\n").unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1400.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        harness.state_mut().open_file(deep.clone());
        dock::show_beside(
            &mut harness.state_mut().layout,
            Pane::Outline,
            Pane::Project,
        );
        harness.run_ok();
        assert!(!dock::is_shown(&harness.state().layout, Pane::Project));
        // 지금 파일의 이름은 에디터(고른 탭이 이름을 준다)에만 있다.
        assert_eq!(harness.get_all_by_label("here.txt").count(), 1);
        harness.key_press_modifiers(Modifiers::ALT, Key::F1);
        harness.run_ok();
        assert!(dock::is_shown(&harness.state().layout, Pane::Project));
        assert_eq!(
            harness.get_all_by_label("here.txt").count(),
            2,
            "트리에도 보인다"
        );
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 탭에서_트리에서_보기를_고르면_트리를_그_파일까지_펼친다() {
        let dir = real_path(&search_project("reveal"));
        let deep = dir.join("a/b/c/deep.txt");
        fs::create_dir_all(deep.parent().unwrap()).unwrap();
        fs::write(&deep, "글\n").unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1400.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        let other = dir.join("other.txt");
        fs::write(&other, "글\n").unwrap();
        harness.state_mut().open_file(deep.clone());
        // 고른 탭은 에디터의 이름이 되어 이름으로 찾을 수 없으므로 다른 파일을 앞에 둔다.
        harness.state_mut().open_file(other);
        // 개요를 프로젝트와 같은 묶음에 앞으로 두어 트리를 가린다.
        dock::show_beside(
            &mut harness.state_mut().layout,
            Pane::Outline,
            Pane::Project,
        );
        harness.run_ok();
        // 처음에는 폴더가 접혀 있어 그 이름은 탭에만 있다.
        assert_eq!(harness.get_all_by_label("deep.txt").count(), 1);
        harness.get_by_label("deep.txt").click_secondary();
        harness.run_ok();
        harness.get_by_label("트리에서 보기").click();
        harness.run_ok();
        // 프로젝트 창이 앞으로 오고, 트리가 a/b/c를 펼쳐 그 파일이 보인다(트리, 탭 순).
        assert!(dock::is_shown(&harness.state().layout, Pane::Project));
        let found: Vec<_> = harness.get_all_by_label("deep.txt").collect();
        assert_eq!(found.len(), 2);
        drop(found);
        // 프로젝트 밖의 파일은 아무것도 하지 않는다.
        let outside = std::env::temp_dir().join("ferrite-reveal-outside.txt");
        harness.state_mut().tree.as_mut().unwrap().reveal(&outside);
        harness.run_ok();
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn ctrl_클릭과_ctrl을_뗀_것이_한_프레임에_와도_옆_에디터에_연다() {
        let dir = real_path(&search_project("quick-ctrl-click"));
        let files = ["one.txt", "two.txt"].map(|n| dir.join(n));
        for path in &files {
            fs::write(path, "글\n").unwrap();
        }
        let mut harness = harness_builder()
            .with_size(egui::vec2(1400.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        harness.state_mut().open_file(files[0].clone());
        harness.run_ok();
        let pos = harness.get_by_label("two.txt").rect().center();
        harness.event(egui::Event::PointerMoved(pos));
        harness.run_ok();
        // 네 이벤트를 한 프레임에 넣는다. 프레임이 끝난 상태는 이미 Ctrl을 뗀 뒤다.
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::COMMAND,
        };
        harness.input_mut().events.extend([
            egui::Event::ModifiersChanged(Modifiers::COMMAND),
            button(true),
            button(false),
            egui::Event::ModifiersChanged(Modifiers::NONE),
        ]);
        harness.run_ok();
        let app = harness.state();
        assert_eq!(app.docs[app.active.unwrap()].name(), "two.txt");
        let other = app.split.as_ref().and_then(|s| s.other);
        assert_eq!(
            other.map(|i| app.docs[i].name()).as_deref(),
            Some("one.txt")
        );
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 트리에서_ctrl을_누른_채_파일을_누르면_옆_에디터에_연다() {
        let dir = real_path(&search_project("tree-beside"));
        let files = ["one.txt", "two.txt", "three.txt"].map(|n| dir.join(n));
        for path in &files {
            fs::write(path, "글\n").unwrap();
        }
        let mut harness = harness_builder()
            .with_size(egui::vec2(1400.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        harness.state_mut().open_file(files[0].clone());
        harness.run_ok();
        let state = |h: &Harness<'_, FerriteApp>| {
            let app = h.state();
            let name = |i: Option<usize>| i.map(|i| app.docs[i].name());
            let split = app.split.as_ref().map(|s| (name(s.other), s.right));
            (name(app.active), split)
        };
        // 트리의 이름이 탭보다 먼저 나온다.
        let node = |h: &Harness<'_, FerriteApp>, name: &str| {
            h.get_all_by_label(name)
                .next()
                .unwrap()
                .click_modifiers(Modifiers::NONE);
        };
        harness
            .get_all_by_label("two.txt")
            .next()
            .unwrap()
            .click_modifiers(Modifiers::COMMAND);
        harness.run_ok();
        let both = |focus: &str| {
            (
                Some(focus.to_owned()),
                Some((Some("one.txt".to_owned()), true)),
            )
        };
        assert_eq!(state(&harness), both("two.txt"));
        // 창 안에서 나눠도 배치에 둘째 에디터가 생긴다(그리는 동안 배치는 빌려 나가 있다).
        assert!(
            harness
                .state()
                .layout
                .tiles
                .find_pane(&Pane::Editor2)
                .is_some()
        );
        // 그냥 누르면 포커스가 있는 쪽(오른쪽)에 연다.
        node(&harness, "three.txt");
        harness.run_ok();
        assert_eq!(state(&harness), both("three.txt"));
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 목록에서_ctrl을_누른_채_고르면_옆_에디터에_연다() {
        let dir = real_path(&search_project("list-beside"));
        let files = ["one.txt", "two.txt", "three.txt"].map(|n| dir.join(n));
        for path in &files {
            fs::write(path, "첫 줄\n둘째 줄\n셋째 줄\n").unwrap();
        }
        let mut harness = harness_builder()
            .with_size(egui::vec2(1400.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        harness.state_mut().open_file(files[0].clone());
        let target = |path: &PathBuf, line: u32| ferrite_lsp::features::Target {
            path: path.clone(),
            range: lsp_types::Range::new(
                lsp_types::Position::new(line, 0),
                lsp_types::Position::new(line, 0),
            ),
        };
        let targets = vec![target(&files[1], 1), target(&files[2], 2)];
        let list = ReferenceList::new("참조", "x", targets, PositionEncoding::Utf16, Some(&dir));
        let labels: Vec<String> = list.items.iter().map(|i| i.label.clone()).collect();
        harness.state_mut().show_references(list);
        harness.run_ok();
        let state = |h: &Harness<'_, FerriteApp>| {
            let app = h.state();
            let name = |i: Option<usize>| i.map(|i| app.docs[i].name());
            let split = app.split.as_ref().map(|s| (name(s.other), s.right));
            (name(app.active), split)
        };
        // 그냥 고르면 보던 쪽에 연다.
        harness.get_by_label(&labels[0]).click();
        harness.run_ok();
        assert_eq!(state(&harness), (Some("two.txt".to_owned()), None));
        // Ctrl(macOS Cmd)을 누른 채 고르면 나눠서 오른쪽에 연다. 왼쪽은 보던 파일을 둔다.
        harness
            .get_by_label(&labels[1])
            .click_modifiers(Modifiers::COMMAND);
        harness.run_ok();
        let both = (
            Some("three.txt".to_owned()),
            Some((Some("two.txt".to_owned()), true)),
        );
        assert_eq!(state(&harness), both);
        assert!(
            harness
                .state()
                .layout
                .tiles
                .find_pane(&Pane::Editor2)
                .is_some()
        );
        let app = harness.state();
        let buffer = &app.docs[app.active.unwrap()].buffer;
        assert_eq!(buffer.pos_to_line_col(buffer.selection().head).0, 2);
        // 호출 계층도 같다: 나눠 있으면 다른 쪽(왼쪽)에 연다.
        let root = ferrite_lsp::features::CallItem {
            name: "부르는곳".into(),
            detail: String::new(),
            target: target(&files[0], 1),
            raw: serde_json::Value::Null,
        };
        let app = harness.state_mut();
        app.calls = Some(CallTree::new(root, PositionEncoding::Utf16));
        dock::show(&mut app.layout, Pane::Calls);
        harness.run_ok();
        // 이름은 제목과 줄에 두 번 나온다(줄이 뒤).
        let row = harness.get_all_by_label("부르는곳").last().unwrap();
        row.click_modifiers(Modifiers::COMMAND);
        harness.run_ok();
        let both = (
            Some("one.txt".to_owned()),
            Some((Some("three.txt".to_owned()), false)),
        );
        assert_eq!(state(&harness), both);
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 에디터에서_치던_중에_옆에_열면_포커스도_그쪽으로_가서_머문다() {
        let dir = real_path(&search_project("beside-focus"));
        let files = ["one.txt", "two.txt", "three.txt"].map(|n| dir.join(n));
        for path in &files {
            fs::write(path, "글\n").unwrap();
        }
        let mut harness = harness_builder()
            .with_size(egui::vec2(1400.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        for path in [&files[2], &files[0]] {
            harness.state_mut().open_file(path.clone());
        }
        harness.state_mut().toggle_split();
        harness.state_mut().focus_pane(false);
        harness.state_mut().focus_editor = true;
        harness.run_ok();
        assert!(harness.state().editor_focused);
        let start = lsp_types::Range::default();
        // 왼쪽에 키보드 포커스가 있는 채(단축키로) 오른쪽에 열고, 다시 왼쪽에 연다.
        for (file, right) in [(&files[1], true), (&files[0], false)] {
            let app = harness.state_mut();
            app.beside = true;
            app.navigate_to(file, start, PositionEncoding::Utf16);
            harness.run_ok();
            assert_eq!(harness.state().split.as_ref().map(|s| s.right), Some(right));
            harness.event(egui::Event::Text("가".to_owned()));
            harness.run_ok();
            let app = harness.state();
            let text = app.docs[app.active.unwrap()].buffer.text();
            assert_eq!(
                (app.docs[app.active.unwrap()].path.clone(), &*text),
                (real_path(file), "가글\n")
            );
        }
        // 다른 쪽(오른쪽)의 탭을 눌러도 그쪽에 바로 친다(트리의 이름, 왼쪽 탭, 오른쪽 탭 순).
        harness
            .get_all_by_label("three.txt")
            .nth(2)
            .unwrap()
            .click();
        harness.run_ok();
        harness.event(egui::Event::Text("가".to_owned()));
        harness.run_ok();
        let app = harness.state();
        assert_eq!(app.split.as_ref().map(|s| s.right), Some(true));
        let three = app.docs.iter().find(|d| d.path == real_path(&files[2]));
        assert_eq!(&*three.unwrap().buffer.text(), "가글\n");
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 정의를_옆에_열면_다른_쪽_에디터에_열고_물은_것이_없으면_표시하지_않는다() {
        let dir = real_path(&search_project("beside"));
        let files = ["one.txt", "two.txt", "three.txt"].map(|n| dir.join(n));
        for path in &files {
            fs::write(path, "첫 줄\n둘째 줄\n").unwrap();
        }
        let mut harness = harness_builder()
            .with_size(egui::vec2(1400.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        harness.state_mut().open_file(files[0].clone());
        harness.run_ok();
        let state = |h: &Harness<'_, FerriteApp>| {
            let app = h.state();
            let name = |i: Option<usize>| i.map(|i| app.docs[i].name());
            let split = app.split.as_ref().map(|s| (name(s.other), s.right));
            (name(app.active), split)
        };
        let both = |focus: &str, other: &str, right: bool| {
            (
                Some(focus.to_owned()),
                Some((Some(other.to_owned()), right)),
            )
        };
        // 언어 서버가 없는 파일이라 물은 것이 없다. 표시가 남으면 다음 이동이 엉뚱하게 옆에 열린다.
        harness.state_mut().definition_beside();
        harness.run_ok();
        assert!(!harness.state().beside);
        assert_eq!(state(&harness), (Some("one.txt".to_owned()), None));
        // 남은 표시도 다음 요청(F12, Ctrl+클릭 등)이 지운다.
        harness.state_mut().beside = true;
        harness
            .state_mut()
            .request_at_cursor(LspRequest::Definition);
        assert!(!harness.state().beside);
        let line = lsp_types::Range::new(
            lsp_types::Position::new(1, 0),
            lsp_types::Position::new(1, 0),
        );
        let go = |h: &mut Harness<'_, FerriteApp>, file: &Path, beside: bool| {
            let app = h.state_mut();
            app.beside = beside;
            app.navigate_to(file, line, PositionEncoding::Utf16);
            h.run_ok();
        };
        // 나눠 있지 않으면 나눠 오른쪽에 연다. 왼쪽은 보던 파일을 둔다.
        go(&mut harness, &files[1], true);
        assert_eq!(state(&harness), both("two.txt", "one.txt", true));
        assert!(!harness.state().beside);
        let app = harness.state();
        let buffer = &app.docs[app.active.unwrap()].buffer;
        assert_eq!(buffer.pos_to_line_col(buffer.selection().head).0, 1);
        // 나눠 있으면 다른 쪽(왼쪽)에 연다.
        go(&mut harness, &files[2], true);
        assert_eq!(state(&harness), both("three.txt", "two.txt", false));
        // 표시가 없으면 보던 쪽에 연다.
        go(&mut harness, &files[0], false);
        assert_eq!(state(&harness), both("one.txt", "two.txt", false));
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 실행_구성을_골라_터미널_탭에서_돌리고_다시_실행하면_그_탭을_바꾼다() {
        let dir = std::env::temp_dir().join(format!("ferrite-run-ui-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".ferrite")).unwrap();
        let command = if cfg!(windows) {
            "echo run-%FERRITE_RUN%"
        } else {
            "echo run-$FERRITE_RUN"
        };
        fs::write(
            dir.join(ferrite_core::run::CUSTOM_FILE),
            format!(
                "[[run]]\nname = \"인사\"\ncommand = '{command}'\nenv = {{ FERRITE_RUN = \"ok\" }}\n"
            ),
        )
        .unwrap();
        fs::write(
            dir.join("pom.xml"),
            "<project><artifactId>tomcat7-maven-plugin</artifactId></project>",
        )
        .unwrap();
        fs::create_dir_all(dir.join("frontend")).unwrap();
        fs::write(
            dir.join("frontend/package.json"),
            r#"{"scripts": {"dev": "vite"}}"#,
        )
        .unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();

        // 사용자 구성이 먼저, 그다음 자동 감지 구성. 하위 폴더 프로젝트는 폴더 머리 아래에 이름 끝의 폴더 없이
        // 보인다. Enter로 고른 구성을 돌린다.
        harness.key_press_modifiers(Modifiers::CTRL, Key::F5);
        harness.run_ok();
        harness.get_by_label("사용자 구성");
        harness.get_by_label("자동 감지");
        harness.get_by_label("mvn tomcat7:run (디버그 5005)");
        harness.get_by_label("frontend/");
        harness.get_by_label("npm run dev");
        assert!(harness.query_by_label("npm run dev (frontend)").is_none());
        harness.key_press(Key::Enter);
        wait_for_terminal(&mut harness, |text| {
            text.lines().any(|line| line.trim() == "run-ok")
        });
        assert!(
            harness.query_by_label("사용자 구성").is_none(),
            "고르면 닫힌다"
        );
        assert!(dock::is_shown(&harness.state().layout, Pane::Terminal));
        assert_eq!(
            harness.state().terminal.tab_count(),
            1,
            "기본 셸은 따로 띄우지 않는다"
        );
        harness.get_by_role_and_label(egui::accesskit::Role::Terminal, "인사");

        // 다시 열면 마지막 구성이 골라져 있고, 다시 돌리면 같은 탭을 바꾼다.
        harness.key_press_modifiers(Modifiers::CTRL, Key::F5);
        harness.run_ok();
        harness.key_press(Key::Enter);
        harness.run_ok();
        assert_eq!(harness.state().terminal.tab_count(), 1);
        wait_for_terminal(&mut harness, |text| {
            text.lines().any(|line| line.trim() == "run-ok")
        });

        // 구성 편집은 구성 파일을 에디터로 연다.
        harness.key_press_modifiers(Modifiers::CTRL, Key::F5);
        harness.run_ok();
        harness.get_by_label("구성 편집…").click();
        harness.run_ok();
        let app = harness.state();
        let doc = &app.docs[app.active.unwrap()];
        assert!(doc.path.ends_with("run.toml"), "{}", doc.path.display());
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 블록을_접고_펴며_숨은_줄은_건너뛰고_편집을_따라간다() {
        use egui::accesskit::Role;
        let dir = real_path(&search_project("fold"));
        let file = dir.join("A.java");
        fs::write(
            &file,
            "class A {\n    void f() {\n        one();\n        two();\n    }\n\n    void g() {\n        three();\n    }\n}\n",
        )
        .unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.state_mut().open_file(file.clone());
        harness.run_ok();
        let folds = |h: &Harness<'_, FerriteApp>| h.state().docs[0].buffer.folded_lines();
        let line = |h: &Harness<'_, FerriteApp>| {
            let buffer = &h.state().docs[0].buffer;
            buffer.pos_to_line_col(buffer.selection().head).0
        };
        let caret = |h: &mut Harness<'_, FerriteApp>, line: usize| {
            let buffer = &mut h.state_mut().docs[0].buffer;
            let pos = buffer.line_start(line);
            buffer.move_to(pos, false);
            h.get_by_role(Role::MultilineTextInput).focus();
            h.run_ok();
        };
        let fold = |h: &mut Harness<'_, FerriteApp>, open: bool| {
            let key = if open {
                Key::CloseBracket
            } else {
                Key::OpenBracket
            };
            h.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), key);
            h.run_ok();
        };
        // f 안에서 접으면 f(1)를 접고 커서를 그 줄로 옮긴다.
        caret(&mut harness, 2);
        fold(&mut harness, false);
        assert_eq!((folds(&harness), line(&harness)), (vec![1], 1));
        // 아래로 가면 숨은 2·3을 건너 4로, 위로 가면 다시 1로.
        harness.key_press(Key::ArrowDown);
        harness.run_ok();
        assert_eq!(line(&harness), 4);
        // 커서(입력기 자리)는 셋째 화면 줄에 그려진다.
        let rect = harness.get_by_role(Role::MultilineTextInput).rect();
        let font = egui::TextStyle::Monospace.resolve(&harness.ctx.global_style());
        let row = harness.ctx.fonts_mut(|f| f.row_height(&font));
        let ime = harness.output().platform_output.ime.unwrap();
        assert_eq!(((ime.cursor_rect.min.y - rect.min.y) / row).round(), 2.0);
        harness.key_press(Key::ArrowUp);
        harness.run_ok();
        assert_eq!(line(&harness), 1);
        // 셋째 화면 줄은 문서의 다섯째 줄이다(거터를 누르면 그 줄에 중단점).
        click_gutter(&mut harness, 2, false);
        assert_eq!(harness.state().breakpoints[&file][0].line, 5);
        // 거터의 ▶ 칸을 누르면 편다.
        let x = rect.min.x + editor_view::fold_column_center(&harness.ctx, 11);
        let pos = egui::pos2(x, rect.min.y + row * 1.5);
        harness.hover_at(pos);
        for pressed in [true, false] {
            harness.event(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            });
        }
        harness.run_ok();
        assert!(folds(&harness).is_empty());
        assert_eq!(
            harness.state().breakpoints[&file].len(),
            1,
            "접기 칸은 중단점이 아니다"
        );
        // 숨은 줄로 옮겨 가면(정의로 가기·찾기 등) 그 블록을 편다.
        fold(&mut harness, false);
        assert_eq!(folds(&harness), [1]);
        let buffer = &mut harness.state_mut().docs[0].buffer;
        buffer.move_to(buffer.line_start(3), false);
        harness.run_ok();
        assert!(folds(&harness).is_empty());
        // 위에 줄을 더하면 접은 곳이 따라 내려가고, 그 줄에서 펴기 단축키로 편다.
        caret(&mut harness, 1);
        fold(&mut harness, false);
        harness.state_mut().docs[0].buffer.move_to(0, false);
        harness.state_mut().docs[0]
            .buffer
            .insert("// 위\n", Instant::now());
        harness.run_ok();
        assert_eq!(folds(&harness), [2]);
        caret(&mut harness, 2);
        fold(&mut harness, true);
        assert!(folds(&harness).is_empty());
        // 커서를 품은 가장 안쪽 블록(g)을 접는다.
        caret(&mut harness, 8);
        fold(&mut harness, false);
        assert_eq!((folds(&harness), line(&harness)), (vec![7], 7));
        // f를 닫는 줄은 f 밖이라 그것을 품은 class를 접는다.
        caret(&mut harness, 5);
        fold(&mut harness, false);
        assert_eq!((folds(&harness), line(&harness)), (vec![1, 7], 1));
        // 더 둔 커서가 숨은 줄(f 안, class 안)에 있어도 그것을 품은 class를 편다. g는 그대로 접혀 있다.
        let buffer = &mut harness.state_mut().docs[0].buffer;
        buffer.toggle_cursor(buffer.line_start(3));
        buffer.toggle_cursor(0);
        harness.run_ok();
        assert_eq!(folds(&harness), [7]);
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 모두_접으면_안쪽까지_접고_커서를_바깥_블록으로_옮기며_모두_펴면_다_편다() {
        use egui::accesskit::Role;
        let dir = real_path(&search_project("fold-all"));
        let file = dir.join("A.java");
        fs::write(
            &file,
            "class A {\n    void f() {\n        one();\n    }\n\n    void g() {\n        two();\n    }\n}\n",
        )
        .unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.state_mut().open_file(file.clone());
        harness.run_ok();
        let folds = |h: &Harness<'_, FerriteApp>| h.state().docs[0].buffer.folded_lines();
        let line = |h: &Harness<'_, FerriteApp>| {
            let buffer = &h.state().docs[0].buffer;
            buffer.pos_to_line_col(buffer.selection().head).0
        };
        let press = |h: &mut Harness<'_, FerriteApp>, modifiers: Modifiers, key: Key| {
            h.key_press_modifiers(modifiers, key);
            h.run_ok();
        };
        let ctrl_alt = Modifiers::COMMAND.plus(Modifiers::ALT);
        let buffer = &mut harness.state_mut().docs[0].buffer;
        buffer.move_to(buffer.line_start(6), false);
        harness.get_by_role(Role::MultilineTextInput).focus();
        harness.run_ok();
        // g 안에서 모두 접으면 class·f·g를 접고 커서를 class 줄로 옮긴다(그대로 접혀 있다).
        press(&mut harness, ctrl_alt, Key::OpenBracket);
        assert_eq!((folds(&harness), line(&harness)), (vec![0, 1, 5], 0));
        press(&mut harness, Modifiers::NONE, Key::ArrowDown);
        assert_eq!(line(&harness), 8, "class를 건너 닫는 줄로");
        // class만 펴면 f·g는 접힌 채다.
        press(&mut harness, Modifiers::NONE, Key::ArrowUp);
        press(
            &mut harness,
            Modifiers::COMMAND.plus(Modifiers::SHIFT),
            Key::CloseBracket,
        );
        assert_eq!(folds(&harness), [1, 5]);
        press(&mut harness, Modifiers::NONE, Key::ArrowDown);
        press(&mut harness, Modifiers::NONE, Key::ArrowDown);
        assert_eq!(line(&harness), 3, "접힌 f를 건너");
        // 모두 펴기. 접힌 것이 없으면 알린다.
        press(&mut harness, ctrl_alt, Key::CloseBracket);
        assert!(folds(&harness).is_empty());
        press(&mut harness, ctrl_alt, Key::CloseBracket);
        assert_eq!(harness.state().status, "접힌 블록이 없습니다");
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 같은_단어를_고르고_alt_클릭으로_커서를_더해_한꺼번에_고친다() {
        use egui::accesskit::Role;
        let dir = real_path(&search_project("multi-cursor"));
        let file = dir.join("a.txt");
        fs::write(&file, "foo = 1\nfoo = 2\nbar\n").unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.state_mut().open_file(file.clone());
        harness.run_ok();
        harness.get_by_role(Role::MultilineTextInput).focus();
        harness.run_ok();
        let text = |h: &Harness<'_, FerriteApp>| h.state().docs[0].buffer.text();
        let cursors = |h: &Harness<'_, FerriteApp>| {
            let mut spans: Vec<_> = h.state().docs[0]
                .buffer
                .selections()
                .map(|s| (s.range().start, s.range().end))
                .collect();
            spans.sort_unstable();
            spans
        };
        let press = |h: &mut Harness<'_, FerriteApp>, modifiers: Modifiers, key: Key| {
            h.key_press_modifiers(modifiers, key);
            h.run_ok();
        };
        // Ctrl+D로 foo 둘을 고르고(셋째는 없다고 알린다) 한꺼번에 바꾼다.
        press(&mut harness, Modifiers::COMMAND, Key::D);
        press(&mut harness, Modifiers::COMMAND, Key::D);
        assert_eq!(cursors(&harness), [(0, 3), (8, 11)]);
        press(&mut harness, Modifiers::COMMAND, Key::D);
        assert_eq!(harness.state().status, "커서를 더할 곳이 없습니다");
        harness
            .get_by_role(Role::MultilineTextInput)
            .type_text("qux");
        harness.run_ok();
        assert_eq!(text(&harness), "qux = 1\nqux = 2\nbar\n");
        assert_eq!(cursors(&harness), [(3, 3), (11, 11)]);
        // Alt+클릭으로 셋째 줄 끝(bar 뒤)에 하나 더 두고 함께 친다.
        let rect = harness.get_by_role(Role::MultilineTextInput).rect();
        let font = egui::TextStyle::Monospace.resolve(&harness.ctx.global_style());
        let (row, char_width) = harness
            .ctx
            .fonts_mut(|f| (f.row_height(&font), f.glyph_width(&font, ' ')));
        let left = rect.min.x + editor_view::text_left(&harness.ctx, 4);
        let pos = egui::pos2(left + char_width * 3.1, rect.min.y + row * 2.5);
        harness.hover_at(pos);
        for pressed in [true, false] {
            harness.event(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Modifiers::ALT,
            });
        }
        harness.run_ok();
        assert_eq!(cursors(&harness), [(3, 3), (11, 11), (19, 19)]);
        harness.get_by_role(Role::MultilineTextInput).type_text("!");
        harness.run_ok();
        assert_eq!(text(&harness), "qux! = 1\nqux! = 2\nbar!\n");
        // Esc로 주 커서(마지막에 더한 것) 하나로 돌아간다.
        press(&mut harness, Modifiers::NONE, Key::Escape);
        assert_eq!(cursors(&harness), [(22, 22)]);
        harness.get_by_role(Role::MultilineTextInput).type_text("?");
        harness.run_ok();
        assert_eq!(text(&harness), "qux! = 1\nqux! = 2\nbar!?\n");
        // 위 줄에 커서를 하나씩 더해 함께 지운다.
        press(
            &mut harness,
            Modifiers::COMMAND.plus(Modifiers::ALT),
            Key::ArrowUp,
        );
        press(
            &mut harness,
            Modifiers::COMMAND.plus(Modifiers::ALT),
            Key::ArrowUp,
        );
        assert_eq!(cursors(&harness).len(), 3);
        press(&mut harness, Modifiers::NONE, Key::Backspace);
        assert_eq!(text(&harness), "qux!= 1\nqux!= 2\nbar!\n");
        // 다른 곳을 그냥 누르면 커서 하나.
        click_gutter(&mut harness, 0, false);
        drop(harness);
        remove_project(&dir);
    }

    /// 실제 키보드에서 Shift와 함께 누른 기호 키는 다른 기호(`\\` → `|`, `[` → `{`)로 온다.
    #[test]
    fn 실제_키보드의_키로_짝_괄호로_가고_접는다() {
        use egui::accesskit::Role;
        let dir = real_path(&search_project("jump-bracket"));
        let file = dir.join("A.java");
        let body = "        f(1);\n".repeat(200);
        fs::write(
            &file,
            format!("class A {{\n    void m() {{\n{body}    }}\n}}\n"),
        )
        .unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.state_mut().open_file(file);
        harness.run_ok();
        harness.get_by_role(Role::MultilineTextInput).focus();
        harness.run_ok();
        let press = |h: &mut Harness<'_, FerriteApp>, key: Key| {
            h.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, key);
            h.run_ok();
            let buffer = &h.state().docs[0].buffer;
            buffer.pos_to_line_col(buffer.selection().head)
        };
        let shows = |h: &Harness<'_, FerriteApp>, line: &str| {
            painted(h).iter().any(|(text, ..)| text == line)
        };
        let buffer = &mut harness.state_mut().docs[0].buffer;
        buffer.move_to(buffer.line_col_to_pos(100, 4), false);
        // 메서드의 여는 괄호로, 거기서 끝으로 가며 화면도 따라간다.
        assert_eq!(press(&mut harness, Key::Pipe), (1, 13));
        assert_eq!(press(&mut harness, Key::Pipe), (202, 4));
        assert!(shows(&harness, "204"), "끝 줄이 보인다");
        assert!(
            harness.state().split.is_none(),
            "에디터 나누기(Ctrl+\\)가 아니다"
        );
        // 접은 블록의 끝으로도 간다.
        let place = |h: &mut Harness<'_, FerriteApp>, line, column| {
            let buffer = &mut h.state_mut().docs[0].buffer;
            buffer.move_to(buffer.line_col_to_pos(line, column), false);
        };
        place(&mut harness, 1, 13);
        press(&mut harness, Key::OpenCurlyBracket);
        assert!(!shows(&harness, "5"), "접혔다");
        place(&mut harness, 1, 13);
        assert_eq!(press(&mut harness, Key::Pipe), (202, 4));
        place(&mut harness, 1, 13);
        press(&mut harness, Key::CloseCurlyBracket);
        assert!(shows(&harness, "5"), "펴졌다");
        place(&mut harness, 0, 0);
        assert_eq!(press(&mut harness, Key::Pipe), (0, 0));
        assert_eq!(harness.state().status, NO_BRACKET);
        place(&mut harness, 0, 8);
        assert_eq!(press(&mut harness, Key::Pipe), (203, 0));
        assert_eq!(harness.state().status, "");
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 단축키로_줄을_합친다() {
        use egui::accesskit::Role;
        let dir = real_path(&search_project("join-lines"));
        let file = dir.join("a.sql");
        fs::write(&file, "SELECT *\n  FROM BOARD\n").unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.state_mut().open_file(file);
        harness.run_ok();
        harness.get_by_role(Role::MultilineTextInput).focus();
        harness.run_ok();
        let press = |h: &mut Harness<'_, FerriteApp>, modifiers, key| {
            h.key_press_modifiers(modifiers, key);
            h.run_ok();
            (h.state().docs[0].buffer.text(), h.state().status.clone())
        };
        let shift = Modifiers::COMMAND | Modifiers::SHIFT;
        let joined = "SELECT * FROM BOARD\n".to_owned();
        let (text, _) = press(&mut harness, shift, Key::J);
        assert_eq!(text, joined);
        // 합칠 줄이 없으면 알리고, 다시 합치면 그 안내를 지운다.
        let none = (joined.clone(), NO_LINE_BELOW.to_owned());
        assert_eq!(press(&mut harness, shift, Key::J), none);
        let (text, _) = press(&mut harness, Modifiers::COMMAND, Key::Z);
        assert_eq!(text, "SELECT *\n  FROM BOARD\n");
        assert_eq!(press(&mut harness, shift, Key::J), (joined, String::new()));
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 메뉴로_고른_줄을_정렬한다() {
        let dir = real_path(&search_project("sort-lines"));
        let file = dir.join("a.properties");
        fs::write(&file, "b=2\na=1\n").unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.state_mut().open_file(file);
        harness.run_ok();
        let sort = |h: &mut Harness<'_, FerriteApp>| {
            h.get_by_label("편집").click();
            h.run_ok();
            h.get_by_label_contains("줄 정렬").click();
            h.run_ok();
            (h.state().docs[0].buffer.text(), h.state().status.clone())
        };
        // 고른 줄이 없으면 알리고, 골라 정렬하면 그 안내를 지운다.
        let none = ("b=2\na=1\n".to_owned(), NO_LINES_TO_SORT.to_owned());
        assert_eq!(sort(&mut harness), none);
        harness.state_mut().docs[0].buffer.select_all();
        assert_eq!(sort(&mut harness), ("a=1\nb=2\n".to_owned(), String::new()));
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 메뉴로_공백_문자를_보이고_숨긴다() {
        let (mut harness, dir) = open_text("whitespace", "a.txt", "a b\n\t c\n가 \t\n");
        // 그린 기호와 그 자리(줄, 줄 안의 x).
        let marks = |h: &Harness<'_, FerriteApp>| {
            let shapes = painted(h);
            let lines: Vec<_> = ["a b", "  c", "가  "]
                .iter()
                .map(|line| shapes.iter().find(|(text, ..)| text == line).unwrap())
                .collect();
            let mut found = Vec::new();
            for (row, (_, at, galley)) in lines.iter().enumerate() {
                for (text, pos, mark) in shapes.iter().filter(|(t, ..)| t == "·" || t == "→") {
                    if pos.y != at.y {
                        continue;
                    }
                    // 기호의 가운데가 놓인 글자
                    let x = pos.x + mark.size().x / 2.0 - at.x;
                    let col = galley.cursor_from_pos(egui::vec2(x - 0.5, 1.0)).index.0;
                    found.push((row, col, text.clone()));
                }
            }
            found
        };
        let toggle = |h: &mut Harness<'_, FerriteApp>, label: &str| {
            h.get_by_label("보기").click();
            h.run_ok();
            h.get_by_label_contains(label).click();
            h.run_ok();
        };
        assert_eq!(marks(&harness), []);
        toggle(&mut harness, "공백 문자 보이기");
        let mark = |row, col, text: &str| (row, col, text.to_owned());
        assert_eq!(
            marks(&harness),
            [
                mark(0, 1, "·"),
                mark(1, 0, "→"),
                mark(1, 1, "·"),
                mark(2, 1, "·"),
                mark(2, 2, "→"),
            ]
        );
        assert_eq!(harness.state().docs[0].buffer.text(), "a b\n\t c\n가 \t\n");
        // 기호가 네모로 나오지 않게 글꼴에 있어야 한다.
        let font = egui::TextStyle::Monospace.resolve(&harness.ctx.global_style());
        assert!(harness.ctx.fonts_mut(|f| f.has_glyphs(&font, "·→")));
        // 빈칸 앞에서 한글을 조합하면 점은 조합 글자 뒤로 밀린 빈칸에 있다.
        harness
            .get_by_role(egui::accesskit::Role::MultilineTextInput)
            .focus();
        harness.run_ok();
        harness.state_mut().docs[0].buffer.move_to(1, false);
        harness.event(egui::Event::Ime(egui::ImeEvent::Preedit {
            text: "한".to_owned(),
            active_range_chars: None,
        }));
        harness.run_ok();
        let shapes = painted(&harness);
        let (_, at, line) = shapes.iter().find(|(t, ..)| t == "a한 b").unwrap();
        let (_, dot, mark) = shapes
            .iter()
            .find(|(t, pos, _)| t == "·" && pos.y == at.y)
            .unwrap();
        let x = |col| line.pos_from_cursor(egui::text::CCursor::new(col)).min.x + at.x;
        let center = dot.x + mark.size().x / 2.0;
        assert!(x(2) < center && center < x(3), "{center}");
        harness.event(egui::Event::Ime(egui::ImeEvent::Preedit {
            text: String::new(),
            active_range_chars: None,
        }));
        toggle(&mut harness, "공백 문자 숨기기");
        assert_eq!(marks(&harness), []);
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 고른_글자_수에_마우스를_올리면_바이트_수를_보인다() {
        assert_eq!(byte_lengths("a가\n나"), "UTF-8: 7바이트\nCP949: 5바이트");
        assert_eq!(
            byte_lengths("가😀"),
            "UTF-8: 7바이트\nCP949: '😀' 글자를 담을 수 없음"
        );
        let (mut harness, dir) = open_text("picked-bytes", "a.txt", "홍길동 b\n");
        harness.get_by_label("줄 1, 열 1").hover();
        harness.run_ok();
        assert!(harness.query_by_label_contains("바이트").is_none());
        harness.key_press_modifiers(Modifiers::COMMAND, Key::D);
        harness.run_ok();
        harness.get_by_label("줄 1, 열 4 (3자 고름)").hover();
        harness.run_ok();
        harness.get_by_label("UTF-8: 9바이트\nCP949: 6바이트");
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 고른_줄과_글자_수를_상태_줄에_보인다() {
        let (mut harness, dir) = open_text("picked", "a.txt", "ab\ncd ab\n");
        harness.get_by_label("줄 1, 열 1");
        for (key, shown) in [
            (Key::D, "줄 1, 열 3 (2자 고름)"),
            (Key::D, "줄 2, 열 6 (2곳, 4자 고름)"),
            (Key::A, "줄 3, 열 1 (2줄, 7자 고름)"),
        ] {
            harness.key_press_modifiers(Modifiers::COMMAND, key);
            harness.run_ok();
            harness.get_by_label(shown);
        }
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 메뉴로_열_이름과_필드_이름을_서로_바꾼다() {
        let (mut harness, dir) = open_text("toggle-names", "a.txt", "USER_NAME = 가\n");
        let toggle = |h: &mut Harness<'_, FerriteApp>| {
            h.get_by_label("편집").click();
            h.run_ok();
            h.get_by_label_contains("USER_NAME, userName").click();
            h.run_ok();
            let app = h.state();
            (app.docs[0].buffer.text(), app.status.clone())
        };
        assert_eq!(toggle(&mut harness).0, "userName = 가\n");
        assert_eq!(toggle(&mut harness).0, "USER_NAME = 가\n");
        harness.key_press(Key::End);
        harness.run_ok();
        let none = ("USER_NAME = 가\n".into(), NO_NAMES.into());
        assert_eq!(toggle(&mut harness), none);
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 메뉴로_한글과_유니코드_이스케이프를_서로_바꾼다() {
        let escaped = "# ok\nmsg=\\uC800\\uC7A5\n";
        let (mut harness, dir) = open_text("toggle-escapes", "a.properties", escaped);
        let toggle = |h: &mut Harness<'_, FerriteApp>| {
            h.get_by_label("편집").click();
            h.run_ok();
            h.get_by_label_contains("한글, \\uXXXX").click();
            h.run_ok();
            let app = h.state();
            (app.docs[0].buffer.text(), app.status.clone())
        };
        let shown = "\\uXXXX 2개를 글자로 바꿨습니다";
        assert_eq!(
            toggle(&mut harness),
            ("# ok\nmsg=저장\n".into(), shown.into())
        );
        let back = "글자 2개를 \\uXXXX로 바꿨습니다";
        assert_eq!(toggle(&mut harness), (escaped.into(), back.into()));
        // 되돌리면 안내도 지운다.
        harness.key_press_modifiers(Modifiers::COMMAND, Key::Z);
        harness.run_ok();
        assert_eq!(harness.state().status, "");
        harness.state_mut().docs[0].buffer = Buffer::new("a=1\n");
        let none = ("a=1\n".into(), NO_ESCAPES.into());
        assert_eq!(toggle(&mut harness), none);
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 메뉴로_같은_줄을_지운다() {
        let (mut harness, dir) = open_text("unique-lines", "a.txt", "b\na\nb\n");
        let unique = |h: &mut Harness<'_, FerriteApp>| {
            h.get_by_label("편집").click();
            h.run_ok();
            h.get_by_label_contains("같은 줄 지우기").click();
            h.run_ok();
            let app = h.state();
            (app.docs[0].buffer.text(), app.status.clone())
        };
        let none = ("b\na\nb\n".into(), NO_SAME_LINES.into());
        assert_eq!(unique(&mut harness), none, "고른 줄이 없으면 알린다");
        harness.state_mut().docs[0].buffer.select_all();
        let removed = "같은 줄 1개를 지웠습니다";
        assert_eq!(unique(&mut harness), ("b\na\n".into(), removed.into()));
        // 되돌리면 안내도 지운다.
        harness.key_press_modifiers(Modifiers::COMMAND, Key::Z);
        harness.run_ok();
        let app = harness.state();
        assert_eq!(
            (app.docs[0].buffer.text(), app.status.clone()),
            (none.0, String::new())
        );
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 메뉴로_줄_끝_빈칸을_지운다() {
        let (mut harness, dir) = open_text("trim-lines", "a.txt", "a  \nb\n\tc\t\n");
        let trim = |h: &mut Harness<'_, FerriteApp>| {
            h.get_by_label("편집").click();
            h.run_ok();
            h.get_by_label_contains("줄 끝 빈칸 지우기").click();
            h.run_ok();
            let app = h.state();
            (app.docs[0].buffer.text(), app.status.clone())
        };
        let (text, trimmed) = ("a\nb\n\tc\n", "2줄의 끝 빈칸을 지웠습니다");
        assert_eq!(trim(&mut harness), (text.into(), trimmed.into()));
        assert_eq!(trim(&mut harness), (text.into(), NO_TRAILING_SPACES.into()));
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 줄을_고친_안내는_본문이_또_바뀌면_지운다() {
        let (mut harness, dir) = open_text("edit-notice", "a.txt", "a\u{a0}b  \n");
        let run = |h: &mut Harness<'_, FerriteApp>, command| {
            let ctx = h.ctx.clone();
            h.state_mut().run_command(&ctx, command);
            h.run_ok();
            h.state().status.clone()
        };
        let press = |h: &mut Harness<'_, FerriteApp>, key| {
            h.key_press_modifiers(Modifiers::COMMAND, key);
            h.run_ok();
            h.state().status.clone()
        };
        let trimmed = "1줄의 끝 빈칸을 지웠습니다";
        assert_eq!(run(&mut harness, Command::TrimLines), trimmed);
        assert_eq!(press(&mut harness, Key::A), trimmed, "고르기만 하면 둔다");
        assert_eq!(press(&mut harness, Key::Z), "", "되돌리면 지운다");
        assert_eq!(
            run(&mut harness, Command::FixSpaces),
            "눈에 안 띄는 빈칸 1개를 고쳤습니다"
        );
        // 할 것이 없다던 안내도 되돌리면 맞지 않는다.
        assert_eq!(run(&mut harness, Command::FixSpaces), NO_HIDDEN_SPACES);
        assert_eq!(press(&mut harness, Key::Z), "");
        // 그 뒤에 뜬 다른 안내는 지우지 않는다.
        run(&mut harness, Command::TrimLines);
        harness.state_mut().status = "저장하지 못했습니다".into();
        assert_eq!(press(&mut harness, Key::Z), "저장하지 못했습니다");
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 메뉴로_안_띄는_빈칸을_고친다() {
        let (mut harness, dir) = open_text("fix-spaces", "a.txt", "a\u{a0}b\u{200b}\n");
        let fix = |h: &mut Harness<'_, FerriteApp>| {
            h.get_by_label("편집").click();
            h.run_ok();
            h.get_by_label_contains("안 띄는 빈칸 고치기").click();
            h.run_ok();
            let app = h.state();
            (app.docs[0].buffer.text(), app.status.clone())
        };
        let fixed = "눈에 안 띄는 빈칸 2개를 고쳤습니다";
        assert_eq!(fix(&mut harness), ("a b\n".into(), fixed.into()));
        assert_eq!(fix(&mut harness), ("a b\n".into(), NO_HIDDEN_SPACES.into()));
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 눈에_안_띄는_빈칸은_네모로_보인다() {
        let text = "\u{200b}a\u{a0}b\u{3000}c\u{200b}d \te\u{feff}";
        let (mut harness, dir) = open_text("hidden-space", "a.txt", text);
        // 네모마다 (놓인 글자 자리, 네모의 왼쪽·오른쪽, 글자의 왼쪽·오른쪽). 가로는 줄 맨 앞에서 잰다.
        let boxes = |h: &Harness<'_, FerriteApp>| {
            let warn = h.ctx.global_style().visuals.warn_fg_color;
            let (_, at, galley) = painted(h)
                .into_iter()
                .find(|(t, ..)| t.contains('\u{3000}'))
                .unwrap();
            let x = |col| galley.pos_from_cursor(egui::text::CCursor::new(col)).min.x;
            let mut found = Vec::new();
            for clipped in &h.output().shapes {
                if let egui::Shape::Rect(r) = &clipped.shape
                    && r.stroke.color == warn
                    && r.rect.min.y >= at.y
                {
                    let (left, right) = (r.rect.min.x - at.x, r.rect.max.x - at.x);
                    let col = (0..text.chars().count())
                        .find(|c| ((x(*c) + x(*c + 1)) / 2.0 - (left + right) / 2.0).abs() < 1.5)
                        .unwrap();
                    found.push((col, (left, right), (x(col), x(col + 1))));
                }
            }
            found
        };
        assert_eq!(boxes(&harness), []);
        harness.state_mut().settings.show_whitespace = true;
        harness.run_ok();
        let found = boxes(&harness);
        let cols: Vec<_> = found.iter().map(|(col, ..)| *col).collect();
        assert_eq!(cols, [0, 2, 4, 6, 11]);
        // 네모는 글자 자리와 같다. 폭이 없는 글자는 양옆을 1픽셀쯤만 넘는 가는 막대이고, 줄 맨 앞에서도 잘리지 않는다.
        for (col, (left, right), (from, to)) in found {
            let near = |a: f32, b: f32| (a - b).abs() < 0.5;
            let ok = if to - from > 1.0 {
                near(left, from) && near(right, to)
            } else if col == 0 {
                near(left, 0.0) && near(right, 2.0)
            } else {
                near(left, from - 1.0) && near(right, from + 1.0)
            };
            assert!(ok, "{col}: {left}..{right} / {from}..{to}");
        }
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 단축키로_선택을_넓히고_되돌린다() {
        use egui::accesskit::Role;
        let dir = real_path(&search_project("expand-selection"));
        let file = dir.join("A.java");
        fs::write(&file, "class A { int a = f(1); }\n").unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.state_mut().open_file(file);
        harness.run_ok();
        harness.get_by_role(Role::MultilineTextInput).focus();
        harness.run_ok();
        // 그리기 전에 고친 글도 새 구문으로 넓힌다.
        let buffer = &mut harness.state_mut().docs[0].buffer;
        buffer.move_to(20, false);
        buffer.insert("g(x, ", Instant::now());
        buffer.move_to(26, false);
        buffer.insert(")", Instant::now());
        buffer.move_to(26, false);
        let ctx = harness.ctx.clone();
        for expected in ["1", "x, 1", "(x, 1)"] {
            harness
                .state_mut()
                .run_command(&ctx, Command::ExpandSelection);
            let buffer = &harness.state().docs[0].buffer;
            assert_eq!(buffer.selected_text(), expected);
        }
        harness.state_mut().docs[0].buffer.move_to(22, false);
        let press = |h: &mut Harness<'_, FerriteApp>, command: Command| {
            let key = *h.state().keys.keys(command).next().unwrap();
            h.key_press_modifiers(key.modifiers, key.logical_key);
            h.run_ok();
            h.state().docs[0].buffer.selected_text()
        };
        let wider = ["x", "x, 1", "(x, 1)", "g(x, 1)", "(g(x, 1))", "f(g(x, 1))"];
        for expected in wider {
            assert_eq!(press(&mut harness, Command::ExpandSelection), expected);
        }
        for expected in wider.iter().rev().skip(1).chain([&""]) {
            assert_eq!(press(&mut harness, Command::ShrinkSelection), *expected);
        }
        assert_eq!(harness.state().docs[0].buffer.selection().head, 22);
        press(&mut harness, Command::ShrinkSelection);
        assert_eq!(harness.state().status, NOTHING_TO_SHRINK);
        press(&mut harness, Command::ExpandSelection);
        assert_eq!(harness.state().status, "");
        press(&mut harness, Command::ShrinkSelection);
        // 다른 곳에 포커스가 있으면 듣지 않는다.
        harness.key_press_modifiers(Modifiers::COMMAND, Key::F);
        harness.run_ok();
        assert_eq!(press(&mut harness, Command::ExpandSelection), "");
        drop(harness);
        remove_project(&dir);
    }

    /// 그려진 글마다 (글, 자리, 글 배치).
    fn painted(
        harness: &Harness<'_, FerriteApp>,
    ) -> Vec<(String, egui::Pos2, std::sync::Arc<egui::Galley>)> {
        fn walk(
            shape: &egui::Shape,
            out: &mut Vec<(String, egui::Pos2, std::sync::Arc<egui::Galley>)>,
        ) {
            match shape {
                egui::Shape::Text(t) => {
                    out.push((t.galley.text().to_owned(), t.pos, t.galley.clone()))
                }
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, out)),
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in &harness.output().shapes {
            walk(&clipped.shape, &mut out);
        }
        out
    }

    /// 글 하나를 연 앱. 편집기에 포커스를 둔다.
    fn open_text(name: &str, file: &str, text: &str) -> (Harness<'static, FerriteApp>, PathBuf) {
        let dir = real_path(&search_project(name));
        let file = dir.join(file);
        fs::write(&file, text).unwrap();
        let root = dir.clone();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(move |cc| FerriteApp::new(cc, Some(root)));
        harness.state_mut().open_file(file);
        harness.run_ok();
        harness
            .get_by_role(egui::accesskit::Role::MultilineTextInput)
            .focus();
        harness.run_ok();
        (harness, dir)
    }

    /// 화면에 보이는 줄 `text`의 `col`째 글자 앞.
    fn char_pos(harness: &Harness<'_, FerriteApp>, text: &str, col: usize) -> egui::Pos2 {
        let painted = painted(harness);
        let (_, pos, galley) = painted.iter().find(|(t, ..)| t == text).unwrap();
        let cursor = egui::text::CCursor::new(col);
        *pos + galley.pos_from_cursor(cursor).center().to_vec2()
    }

    /// `pos`를 오른쪽 클릭한다. 누름과 뗌 사이에 `run_ok`로 기다리지 않는다. 한 프레임을 0.25초로 세므로 느린
    /// 기계에서 프레임이 더 돌면 0.8초를 넘어 클릭이 아니게 된다.
    fn right_click(harness: &mut Harness<'_, FerriteApp>, pos: egui::Pos2) {
        harness.hover_at(pos);
        for pressed in [true, false] {
            press(harness, pos, egui::PointerButton::Secondary, pressed);
        }
        harness.run_ok();
    }

    /// 줄 `text`의 `col`째 글자 앞을 오른쪽 클릭한다.
    fn right_click_on(harness: &mut Harness<'_, FerriteApp>, text: &str, col: usize) {
        let pos = char_pos(harness, text, col);
        right_click(harness, pos);
    }

    /// 메뉴 항목을 누르고, 앱이 창에 `request`를 청하면 창이 다음 프레임에 주는 `event`를 준다.
    fn pick(
        harness: &mut Harness<'_, FerriteApp>,
        item: &str,
        request: ViewportCommand,
        event: egui::Event,
    ) {
        harness.get_by_label_contains(item).click();
        harness.step();
        let output = harness.output();
        let mut asked = output.viewport_output.values().flat_map(|v| &v.commands);
        assert!(asked.any(|c| *c == request), "{request:?}");
        harness.event(event);
        harness.run_ok();
    }

    #[test]
    fn 화면이_따라오는_동안_다음_키를_눌러도_첫_글자가_가리지_않는다() {
        let long = "가나다라 ".repeat(100);
        let dir = real_path(&search_project("scroll-race"));
        let file = dir.join("a.txt");
        fs::write(&file, &long).unwrap();
        let root = dir.clone();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .with_step_dt(1.0 / 60.0)
            .build_eframe(move |cc| FerriteApp::new(cc, Some(root)));
        // 시험 도구는 앱을 만든 뒤 스크롤 애니메이션을 끈다. egui의 기본값으로 되돌리고 앱의 설정을 다시 입힌다.
        harness
            .ctx
            .all_styles_mut(|s| s.scroll_animation = Default::default());
        apply_settings(&harness.ctx, &Settings::default());
        harness.state_mut().open_file(file);
        harness.run_steps(5);
        harness
            .get_by_role(egui::accesskit::Role::MultilineTextInput)
            .focus();
        harness.run_steps(5);
        let start = char_pos(&harness, &long, 0);
        for key in [Key::Home, Key::Enter] {
            for frames in [0, 4, 9, 14] {
                harness.key_press(Key::End);
                harness.run_steps(frames);
                harness.key_press(key);
                harness.run_steps(30);
                let x = char_pos(&harness, &long, 0).x;
                assert_eq!(x, start.x, "{key:?}, {frames}프레임 뒤");
                harness.key_press_modifiers(Modifiers::COMMAND, Key::Home);
                harness.run_steps(30);
            }
        }
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 가로로_밀린_뒤_줄_처음으로_오면_첫_글자가_줄_번호에_가리지_않는다() {
        let long = "가나다라 ".repeat(100);
        let (mut harness, dir) = open_text("scroll-home", "a.txt", &long);
        let start = char_pos(&harness, &long, 0);
        // 줄 가운데서 왼쪽으로 갈 때도 커서가 줄 번호 뒤로 들어가지 않고, 앞의 몇 글자도 보인다.
        harness.key_press(Key::End);
        harness.run_ok();
        let middle = ferrite_core::buffer::Selection::caret(250);
        let buffer = &mut harness.state_mut().docs[0].buffer;
        buffer.set_selection(middle);
        harness.key_press(Key::ArrowLeft);
        harness.run_ok();
        assert!(char_pos(&harness, &long, 0).x < 0.0, "가로로 밀렸다");
        assert!(char_pos(&harness, &long, 249).x > start.x + 20.0);
        for key in [Key::Home, Key::Enter] {
            harness.key_press(Key::End);
            harness.run_ok();
            assert!(char_pos(&harness, &long, 0).x < 0.0, "가로로 밀렸다");
            harness.key_press(key);
            harness.run_ok();
            assert_eq!(char_pos(&harness, &long, 0).x, start.x, "{key:?}");
        }
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 에디터를_오른쪽_클릭해_잘라내고_붙여넣고_이름을_바꾼다() {
        use ferrite_core::buffer::Selection;
        let (mut harness, dir) = open_text("editor-menu", "a.txt", "one abc\ntwo word\n");
        let state = |h: &Harness<'_, FerriteApp>| {
            let buffer = &h.state().docs[0].buffer;
            (buffer.text(), buffer.selection().range())
        };
        let select = |h: &mut Harness<'_, FerriteApp>, anchor: usize, head: usize| {
            let buffer = &mut h.state_mut().docs[0].buffer;
            buffer.set_selection(Selection { anchor, head });
            h.run_ok();
        };
        let disabled = |h: &Harness<'_, FerriteApp>, item: &str| {
            let item = h.get_by_label_contains(item);
            item.accesskit_node().is_disabled()
        };
        let editor_focused = |h: &Harness<'_, FerriteApp>| {
            h.get_by_role(egui::accesskit::Role::MultilineTextInput)
                .is_focused()
        };

        // 고른 끝 글자의 오른쪽 절반을 눌러도, 오른쪽 단추로 끌려도 고른 것은 그대로다.
        select(&mut harness, 4, 7);
        let end = char_pos(&harness, "one abc", 7) - egui::vec2(2.0, 0.0);
        let away = char_pos(&harness, "two word", 2);
        harness.hover_at(end);
        press(&harness, end, egui::PointerButton::Secondary, true);
        harness.event(egui::Event::PointerMoved(away));
        harness.run_ok();
        press(&harness, away, egui::PointerButton::Secondary, false);
        harness.run_ok();
        assert_eq!(state(&harness).1, 4..7);
        // 다른 창에 있다가 눌러도 에디터로 온다.
        harness.ctx.memory_mut(|m| m.request_focus(egui::Id::NULL));
        right_click(&mut harness, end);
        assert_eq!(state(&harness).1, 4..7);
        assert!(editor_focused(&harness));

        // 메뉴를 닫는 Esc는 고른 것을 풀지 않고, 이어서 치는 글자는 에디터로 간다.
        harness.key_press(Key::Escape);
        harness.run_ok();
        assert!(harness.query_by_label_contains("붙여넣기").is_none());
        assert_eq!(state(&harness).1, 4..7);
        harness.event(egui::Event::Text("xyz".into()));
        harness.run_ok();
        assert_eq!(state(&harness).0, "one xyz\ntwo word\n");

        select(&mut harness, 4, 7);
        right_click_on(&mut harness, "one xyz", 5);
        let copy = (ViewportCommand::RequestCopy, egui::Event::Copy);
        pick(&mut harness, "복사", copy.0, copy.1);
        assert_eq!(state(&harness).1, 4..7);
        right_click_on(&mut harness, "one xyz", 5);
        let cut = (ViewportCommand::RequestCut, egui::Event::Cut);
        pick(&mut harness, "잘라내기", cut.0, cut.1);
        assert_eq!(state(&harness), ("one \ntwo word\n".into(), 4..4));

        // 고른 것 밖을 누르면 커서가 그리로 간다.
        select(&mut harness, 0, 3);
        right_click_on(&mut harness, "two word", 4);
        assert_eq!(state(&harness).1, 9..9);
        assert!(disabled(&harness, "잘라내기") && disabled(&harness, "복사"));
        let paste = egui::Event::Paste("pass".into());
        pick(
            &mut harness,
            "붙여넣기",
            ViewportCommand::RequestPaste,
            paste,
        );
        assert_eq!(state(&harness).0, "one \ntwo password\n");

        // 이동하면 에디터에 남고, 이름 바꾸기는 누른 낱말로 입력칸을 연다.
        right_click_on(&mut harness, "two password", 6);
        harness.get_by_label_contains("정의로 이동").click();
        harness.run_ok();
        assert!(editor_focused(&harness));
        right_click_on(&mut harness, "two password", 6);
        harness.get_by_label_contains("기호 이름 바꾸기").click();
        harness.run_ok();
        let name = harness.state().name_prompt.as_ref().map(|p| p.name.clone());
        assert_eq!(name.as_deref(), Some("password"));
        // 원래 이름이 골라져 있어 바로 치면 바뀐다. 닫으면 에디터로 돌아온다.
        harness.event(egui::Event::Text("pin".into()));
        harness.run_ok();
        let name = harness.state().name_prompt.as_ref().map(|p| p.name.clone());
        assert_eq!(name.as_deref(), Some("pin"));
        harness.key_press(Key::Escape);
        harness.run_ok();
        assert!(harness.state().name_prompt.is_none());
        assert!(editor_focused(&harness));

        // 메뉴를 연 채 본문을 누르면 메뉴만 닫히고 커서가 그리로 간다.
        right_click_on(&mut harness, "two password", 6);
        let pos = char_pos(&harness, "two password", 2);
        harness.hover_at(pos);
        for pressed in [true, false] {
            press(&harness, pos, egui::PointerButton::Primary, pressed);
        }
        harness.run_ok();
        assert!(harness.query_by_label_contains("붙여넣기").is_none());
        assert_eq!(state(&harness).1, 7..7);

        // 거터는 중단점 조건 창이다. 커서도 옮기지 않는다.
        let before = state(&harness);
        click_gutter(&mut harness, 0, true);
        assert!(harness.query_by_label_contains("붙여넣기").is_none());
        assert_eq!(state(&harness), before);
        harness.key_press(Key::Escape);
        harness.run_ok();

        // 디버거가 받아 둔 소스는 고치지 못한다.
        let path = harness.state().docs[0].path.clone();
        harness.state_mut().debugger.mark_stored(path);
        select(&mut harness, 0, 3);
        right_click_on(&mut harness, "one ", 1);
        for item in ["잘라내기", "붙여넣기", "기호 이름 바꾸기"] {
            assert!(disabled(&harness, item), "{item}");
        }
        assert!(!disabled(&harness, "복사"));
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 나눈_다른_쪽을_오른쪽_클릭하면_그쪽에_붙여넣는다() {
        let (mut harness, dir) = open_text("editor-menu-split", "a.txt", "left\n");
        let other = dir.join("b.txt");
        fs::write(&other, "right\n").unwrap();
        harness.state_mut().toggle_split();
        harness.state_mut().focus_pane(true);
        harness.state_mut().open_file(other);
        harness.state_mut().focus_pane(false);
        harness.run_ok();
        assert_eq!(harness.state().active, Some(0));
        right_click_on(&mut harness, "right", 5);
        let paste = egui::Event::Paste("!".into());
        pick(
            &mut harness,
            "붙여넣기",
            ViewportCommand::RequestPaste,
            paste,
        );
        let texts: Vec<_> = harness
            .state()
            .docs
            .iter()
            .map(|d| d.buffer.text())
            .collect();
        assert_eq!(texts, ["left\n", "right!\n"]);
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 파일_끝까지_접힌_블록에서_아래로_가거나_아래_빈_곳을_눌러도_그대로다() {
        // 마지막 줄에 줄바꿈이 없으면 접힌 블록 아래에 보이는 줄이 없다.
        let (mut harness, dir) = open_text("fold-end", "a.txt", "def f():\n    pass");
        harness.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::OpenBracket);
        harness.run_ok();
        harness.key_press(Key::ArrowDown);
        harness.run_ok();
        let state = |h: &Harness<'_, FerriteApp>| {
            let buffer = &h.state().docs[0].buffer;
            (
                buffer.folded_lines(),
                buffer.pos_to_line_col(buffer.selection().head).0,
            )
        };
        assert_eq!(state(&harness), (vec![0], 0));
        let rect = harness
            .get_by_role(egui::accesskit::Role::MultilineTextInput)
            .rect();
        let pos = egui::pos2(rect.min.x + 200.0, rect.min.y + 300.0);
        harness.hover_at(pos);
        for pressed in [true, false] {
            harness.event(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            });
        }
        harness.run_ok();
        assert_eq!(state(&harness), (vec![0], 0));
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 커서가_든_블록도_거터에서_접고_밖에서_바뀐_파일은_새_내용으로_접는다() {
        let (mut harness, dir) = open_text("fold-click", "a.txt", "a:\n  b\n  c\nd\n");
        let buffer = &mut harness.state_mut().docs[0].buffer;
        buffer.move_to(buffer.line_start(2), false);
        harness.run_ok();
        let rect = harness
            .get_by_role(egui::accesskit::Role::MultilineTextInput)
            .rect();
        let font = egui::TextStyle::Monospace.resolve(&harness.ctx.global_style());
        let row = harness.ctx.fonts_mut(|f| f.row_height(&font));
        let pos = egui::pos2(
            rect.min.x + editor_view::fold_column_center(&harness.ctx, 5),
            rect.min.y + row * 0.5,
        );
        harness.hover_at(pos);
        for pressed in [true, false] {
            harness.event(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            });
        }
        harness.run_ok();
        let buffer = &harness.state().docs[0].buffer;
        assert_eq!(buffer.folded_lines(), [0], "커서가 안에 있어도 접힌 채다");
        assert_eq!(buffer.pos_to_line_col(buffer.selection().head).0, 0);
        // 고치지 않은 채 밖에서 바뀌어 다시 읽으면 첫 줄은 더는 블록이 아니다(옛 내용으로 세면 1·2줄이 숨는다).
        let version = buffer.version();
        fs::write(dir.join("a.txt"), "x\ny\nz\nw:\n  v\n").unwrap();
        harness.state_mut().docs[0].on_disk_changed(Indent::Spaces(4));
        harness.run_ok();
        let buffer = &harness.state().docs[0].buffer;
        assert!(buffer.version() > version, "판은 되돌아가지 않는다");
        assert!(buffer.folded_lines().is_empty());
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 접은_곳이_없어도_거터에_마우스를_올리면_지금_블록에_펼친_표시가_보인다() {
        let (mut harness, dir) = open_text("fold-marks", "a.txt", "a:\n  b\nc\n");
        let rect = harness
            .get_by_role(egui::accesskit::Role::MultilineTextInput)
            .rect();
        let font = egui::TextStyle::Monospace.resolve(&harness.ctx.global_style());
        let row = harness.ctx.fonts_mut(|f| f.row_height(&font));
        harness.hover_at(egui::pos2(rect.min.x + 4.0, rect.min.y + row * 0.5));
        harness.run_ok();
        let marks = |h: &Harness<'_, FerriteApp>| -> Vec<usize> {
            painted(h)
                .into_iter()
                .filter(|(text, ..)| text == "▼")
                .map(|(_, pos, _)| ((pos.y - rect.min.y) / row) as usize)
                .collect()
        };
        assert_eq!(marks(&harness), [0]);
        // 위에 줄을 더하면 표시도 그 줄로 내려간다(옛 줄에 남지 않는다).
        let buffer = &mut harness.state_mut().docs[0].buffer;
        buffer.move_to(0, false);
        buffer.insert("x\n", Instant::now());
        harness.run_ok();
        assert_eq!(marks(&harness), [1]);
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 힌트를_주는_서버가_없는_파일을_열어_두어도_쉬는_앱을_깨우지_않는다() {
        let (mut harness, dir) = open_text("idle", "a.xml", "<a/>\n");
        // 앱이 예약한 때에만 그린다(쉬는 앱). 여는 일이 끝나면 1초 안의 예약이 더 없어야 한다.
        let wake = |h: &Harness<'_, FerriteApp>| {
            h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay
        };
        let started = Instant::now();
        while wake(&harness) < Duration::from_secs(1) {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "{:?}",
                wake(&harness)
            );
            std::thread::sleep(wake(&harness).max(Duration::from_millis(5)));
            harness.step();
        }
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 조합_중인_글자가_있어도_힌트는_제_글자_바로_앞에_그린다() {
        let (mut harness, dir) = open_text("preedit-hint", "a.txt", "ab cd\n");
        let doc = &mut harness.state_mut().docs[0];
        doc.buffer.move_to(1, false);
        let hint = ferrite_lsp::features::InlayHint {
            pos: 3,
            label: "힌트".into(),
        };
        doc.inlay_hints = Some(editor_view::InlayHints::new(&doc.buffer, vec![hint]));
        harness.event(egui::Event::Ime(egui::ImeEvent::Preedit {
            text: "한글".into(),
            active_range_chars: None,
        }));
        harness.run_ok();
        let shapes = painted(&harness);
        let (_, line, galley) = shapes.iter().find(|(t, ..)| t == "a한글b cd").unwrap();
        let (_, at, hint) = shapes.iter().find(|(t, ..)| t == "힌트").unwrap();
        // `c`는 조합 중인 두 글자만큼 밀려 다섯째 글자다.
        let c = line.x + galley.pos_from_cursor(egui::text::CCursor::new(5)).min.x;
        assert!(
            (at.x + hint.size().x - c).abs() < 0.5,
            "{} / {c}",
            at.x + hint.size().x
        );
        drop(harness);
        remove_project(&dir);
    }

    /// 거터의 줄(0부터) 가운데를 누른다. 오른쪽 단추면 조건 창을 연다.
    fn click_gutter(harness: &mut Harness<'_, FerriteApp>, line: usize, secondary: bool) {
        let rect = harness
            .get_by_role(egui::accesskit::Role::MultilineTextInput)
            .rect();
        // 글꼴 잠금 안에서 스타일을 읽으면 같은 잠금을 다시 잡아 멈춘다. 먼저 읽는다.
        let font = egui::TextStyle::Monospace.resolve(&harness.ctx.global_style());
        let row = harness.ctx.fonts_mut(|f| f.row_height(&font));
        let pos = egui::pos2(rect.min.x + 4.0, rect.min.y + row * (line as f32 + 0.5));
        let button = if secondary {
            egui::PointerButton::Secondary
        } else {
            egui::PointerButton::Primary
        };
        harness.hover_at(pos);
        for pressed in [true, false] {
            harness.event(egui::Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers: Modifiers::NONE,
            });
        }
        harness.run_ok();
    }

    #[test]
    fn 한_프레임에_누르고_떼도_커서를_옮긴다() {
        let dir = std::env::temp_dir().join(format!("ferrite-tap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        fs::write(
            &file,
            "first
second
third
",
        )
        .unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1000.0, 700.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(file.clone())));
        harness.run_ok();
        let rect = harness
            .get_by_role(egui::accesskit::Role::MultilineTextInput)
            .rect();
        let font = egui::TextStyle::Monospace.resolve(&harness.ctx.global_style());
        let row = harness.ctx.fonts_mut(|f| f.row_height(&font));
        // 터치패드를 톡 친 것처럼 누름과 뗌을 같은 프레임에 넣는다.
        let mut tap = |x: f32, modifiers: Modifiers| {
            let pos = egui::pos2(rect.min.x + x, rect.min.y + row * 2.5);
            harness.hover_at(pos);
            harness.run_ok();
            for pressed in [true, false] {
                harness.input_mut().events.push(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers,
                });
            }
            harness.run_ok();
            let app = harness.state();
            (app.docs[0].buffer.selection(), app.breakpoints.len())
        };
        // 거터는 중단점만 켜고 커서를 옮기지 않는다.
        assert_eq!(tap(4.0, Modifiers::NONE), (Selection::caret(0), 1));
        let end = "first
second
third"
            .len();
        // 누를 때의 Shift·Ctrl을 본다. 같은 프레임에 이미 뗐을 수 있다.
        let selected = Selection {
            anchor: 0,
            head: end,
        };
        assert_eq!(tap(600.0, Modifiers::SHIFT), (selected, 1));
        assert_eq!(tap(600.0, Modifiers::NONE), (Selection::caret(end), 1));
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 몸통_없는_메서드_선언을_가린다() {
        assert!(is_bodiless_declaration(
            "    List<String> selectBoardList(String title);"
        ));
        assert!(is_bodiless_declaration("abstract int size() ;"));
        for line in [
            "    public List<String> selectBoardList(String title) {",
            "        return mapper.select(title);",
            "        int n = size();",
            "        list.add(title);",
            "        run(title);",
            "        throw new IllegalStateException(e);",
            "<select id=\"selectBoardList\" resultType=\"string\">",
        ] {
            assert!(!is_bodiless_declaration(line), "{line}");
        }
    }

    #[test]
    fn 줄로_가기_뒤에_에디터에서_바로_입력한다() {
        let dir = std::env::temp_dir().join(format!("ferrite-goto-focus-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("long.txt");
        let text: String = (0..100).map(|i| format!("줄 {i:03}\n")).collect();
        fs::write(&file, text).unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1000.0, 700.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(file.clone())));
        harness.run_ok();
        harness
            .get_by_role(egui::accesskit::Role::MultilineTextInput)
            .focus();
        harness.run_ok();
        harness.key_press_modifiers(Modifiers::COMMAND, Key::G);
        harness.run_ok();
        harness.key_press_modifiers(Modifiers::COMMAND, Key::A);
        harness
            .get_by_role(egui::accesskit::Role::TextInput)
            .type_text("50");
        harness.run_ok();
        harness.key_press(Key::Enter);
        harness.run_ok();
        harness.run_ok();
        harness.key_press(Key::End);
        harness.run_ok();
        let buffer = &harness.state().docs[0].buffer;
        assert_eq!(buffer.pos_to_line_col(buffer.selection().head), (49, 5));
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 위에_줄을_더해도_뒤로_가면_떠난_줄로_간다() {
        let dir = std::env::temp_dir().join(format!("ferrite-back-edit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = real_path(&dir).join("long.txt");
        let text: String = (0..100).map(|i| format!("줄 번호 {i:03}\n")).collect();
        fs::write(&file, text).unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1000.0, 700.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(file.clone())));
        harness.run_ok();
        let line = |h: &Harness<'_, FerriteApp>| {
            let buffer = &h.state().docs[0].buffer;
            buffer.pos_to_line_col(buffer.selection().head).0
        };
        // 15줄에서 80줄로 옮겨 간 뒤, 맨 위에 두 줄을 더한다.
        let at = harness.state().docs[0].buffer.line_col_to_pos(15, 0);
        harness.state_mut().docs[0].buffer.move_to(at, false);
        harness.run_ok();
        harness
            .state_mut()
            .on_debug_notice(crate::debug_ui::DebugNotice::Reveal(file.clone(), 80));
        harness.run_ok();
        let buffer = &mut harness.state_mut().docs[0].buffer;
        let now = std::time::Instant::now();
        buffer.move_to(0, false);
        buffer.insert("새 줄 하나\n새 줄 둘\n", now);
        let at = buffer.line_col_to_pos(82, 0);
        buffer.move_to(at, false);
        harness.run_ok();
        harness.state_mut().navigate_history(true);
        harness.run_ok();
        assert_eq!(line(&harness), 17, "떠난 줄(줄 번호 015)이 두 줄 밀렸다");
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 옮겨_온_자리로_뒤로_가고_다시_앞으로_간다() {
        let dir = std::env::temp_dir().join(format!("ferrite-back-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // 앱은 실제 경로로 연다(임시 폴더가 링크나 짧은 이름일 수 있다).
        let [one, two] = ["one.txt", "two.txt"].map(|name| real_path(&dir).join(name));
        for file in [&one, &two] {
            fs::write(
                file,
                "줄
"
                .repeat(100),
            )
            .unwrap();
        }
        let mut harness = harness_builder()
            .with_size(egui::vec2(1000.0, 700.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(one.clone())));
        harness.run_ok();
        let at = |h: &Harness<'_, FerriteApp>| {
            let app = h.state();
            let doc = &app.docs[app.active.unwrap()];
            let line = doc.buffer.pos_to_line_col(doc.buffer.selection().head).0;
            (doc.name(), line)
        };
        let here = |name: &str, line| (name.to_owned(), line);
        harness
            .get_by_role(egui::accesskit::Role::MultilineTextInput)
            .focus();
        harness.run_ok();
        // 화살표로 옮긴 것은 적지 않고, 떠난 자리로는 쓴다.
        for _ in 0..15 {
            harness.key_press(Key::ArrowDown);
            harness.run_ok();
        }
        harness
            .state_mut()
            .on_debug_notice(crate::debug_ui::DebugNotice::Reveal(one.clone(), 80));
        harness.run_ok();
        // 옮겨 온 줄은 화면 가운데에 있다. 아래에 창이 열려도 보던 자리와 포커스가 그대로다.
        let editor = |h: &Harness<'_, FerriteApp>| {
            let node = h.get_by_role(egui::accesskit::Role::MultilineTextInput);
            (node.rect().min, node.is_focused())
        };
        let font = egui::TextStyle::Monospace.resolve(&harness.ctx.global_style());
        let row = harness.ctx.fonts_mut(|f| f.row_height(&font));
        let before = editor(&harness);
        let y = before.0.y + row * 80.0;
        assert!((250.0..450.0).contains(&y), "{y}");
        dock::show(&mut harness.state_mut().layout, Pane::Problems);
        harness.run_ok();
        assert_eq!(editor(&harness), before);
        assert!(before.1);
        harness.state_mut().open_file(two.clone());
        harness.run_ok();
        assert_eq!(at(&harness), here("two.txt", 0));

        let (back, forward) = match cfg!(target_os = "macos") {
            true => (
                (Modifiers::COMMAND, Key::OpenBracket),
                (Modifiers::COMMAND, Key::CloseBracket),
            ),
            false => (
                (Modifiers::ALT, Key::ArrowLeft),
                (Modifiers::ALT, Key::ArrowRight),
            ),
        };
        let mut go = |(modifiers, key)| {
            harness.key_press_modifiers(modifiers, key);
            harness.run_ok();
            at(&harness)
        };
        assert_eq!(go(back), here("one.txt", 80));
        assert_eq!(go(back), here("one.txt", 15));
        assert_eq!(go(back), here("one.txt", 15), "더 없다");
        assert_eq!(go(forward), here("one.txt", 80));
        // 마우스 옆 단추.
        for (button, expected) in [
            (egui::PointerButton::Extra2, here("two.txt", 0)),
            (egui::PointerButton::Extra1, here("one.txt", 80)),
        ] {
            for pressed in [true, false] {
                harness.event(egui::Event::PointerButton {
                    pos: egui::pos2(500.0, 300.0),
                    button,
                    pressed,
                    modifiers: Modifiers::NONE,
                });
            }
            harness.run_ok();
            assert_eq!(at(&harness), expected);
        }
        // 닫은 탭의 자리는 적지 않지만, 앞에 적어 둔 자리로 가면 다시 연다.
        harness.state_mut().request_close_tab(0);
        harness.run_ok();
        assert_eq!(at(&harness), here("two.txt", 0));
        harness.key_press_modifiers(back.0, back.1);
        harness.run_ok();
        assert_eq!(at(&harness), here("one.txt", 15));
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 거터를_눌러_중단점을_켜고_조건을_단다() {
        let dir = std::env::temp_dir().join(format!("ferrite-gutter-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("main.py");
        fs::write(&file, "a = 1\nb = 2\nc = a + b\n").unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1000.0, 700.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(file.clone())));
        harness.run_ok();
        let path = harness.state().docs[0].path.clone();
        let lines = |h: &Harness<'_, FerriteApp>| -> Vec<(usize, Option<String>)> {
            h.state()
                .breakpoints
                .get(&path)
                .into_iter()
                .flatten()
                .map(|b| (b.line, b.condition.clone()))
                .collect()
        };

        // 거터를 누르면 켜지고, 커서는 그대로다. 다시 누르면 꺼진다.
        click_gutter(&mut harness, 1, false);
        assert_eq!(lines(&harness), [(2, None)]);
        assert_eq!(
            harness.state().docs[0].buffer.selection().head,
            0,
            "커서는 그대로"
        );
        click_gutter(&mut harness, 1, false);
        assert!(lines(&harness).is_empty());
        assert!(
            harness.state().breakpoints.is_empty(),
            "빈 파일 항목은 지운다"
        );

        // 오른쪽 단추로 조건을 단다.
        click_gutter(&mut harness, 2, true);
        harness
            .get_by_role_and_label(egui::accesskit::Role::TextInput, "조건식(참일 때만 멈춤)")
            .type_text("a > 0");
        harness.key_press(Key::Enter);
        harness.run_ok();
        assert_eq!(lines(&harness), [(3, Some("a > 0".to_owned()))]);
        assert!(
            harness.query_by_label("중단점 조건").is_none(),
            "확인하면 닫힌다"
        );
        let editor_focused = |h: &Harness<'_, FerriteApp>| {
            h.get_by_role(egui::accesskit::Role::MultilineTextInput)
                .is_focused()
        };
        assert!(editor_focused(&harness));
        let text = harness.state().docs[0].buffer.text();
        assert_eq!(text, "a = 1\nb = 2\nc = a + b\n", "Enter는 창만 받는다");

        // Esc는 고치던 조건을 버리고 창만 닫는다. 찾기 줄은 남고 에디터로 돌아온다.
        harness.state_mut().open_find(false);
        harness.run_ok();
        click_gutter(&mut harness, 2, true);
        harness.event(egui::Event::Text("x".into()));
        harness.run_ok();
        let condition = harness.state().breakpoint_condition.clone().unwrap().2;
        assert!(condition.contains('x'), "{condition}");
        // 위에 뜬 메뉴가 있으면 메뉴부터 닫는다.
        let area = harness
            .get_by_role(egui::accesskit::Role::MultilineTextInput)
            .rect();
        right_click(&mut harness, area.max - egui::vec2(40.0, 40.0));
        assert!(harness.query_by_label_contains("붙여넣기").is_some());
        harness.key_press(Key::Escape);
        harness.run_ok();
        assert!(harness.query_by_label_contains("붙여넣기").is_none());
        assert!(harness.state().breakpoint_condition.is_some());
        assert!(harness.state().find.is_some());
        harness.key_press(Key::Escape);
        harness.run_ok();
        assert!(harness.state().breakpoint_condition.is_none());
        assert_eq!(lines(&harness), [(3, Some("a > 0".to_owned()))]);
        assert!(harness.state().find.is_some(), "찾기 줄은 남는다");
        assert!(editor_focused(&harness));
        harness.key_press(Key::Escape);
        harness.run_ok();
        assert!(harness.state().find.is_none());
        harness.state_mut().docs[0].buffer.move_to(0, false);

        // F9는 커서 줄을 켜고 끈다.
        harness.key_press(Key::F9);
        harness.run_ok();
        assert_eq!(lines(&harness), [(1, None), (3, Some("a > 0".to_owned()))]);
        drop(harness);
        remove_project(&dir);
    }

    /// debugpy를 쓸 수 있는지. 없으면 건너뛰되 CI에서는 실패시킨다.
    fn debugpy_available() -> bool {
        let python = if cfg!(windows) { "python" } else { "python3" };
        let mut command = std::process::Command::new(python);
        command.args(["-c", "import debugpy"]);
        if let Some(path) = std::env::var_os("FERRITE_DEBUGPY_PATH") {
            command.env("PYTHONPATH", path);
        }
        let found = command.output().is_ok_and(|o| o.status.success());
        if !found {
            assert!(
                std::env::var_os("CI").is_none(),
                "CI에는 debugpy가 설치되어 있어야 합니다"
            );
            eprintln!("debugpy가 없어 건너뜁니다");
        }
        found
    }

    /// 디버거 상태가 `done`이 될 때까지 돌린다(최대 60초, 처음 띄울 때 느리다).
    fn wait_debugger(
        harness: &mut Harness<'_, FerriteApp>,
        what: &str,
        done: impl Fn(&Harness<'_, FerriteApp>) -> bool,
    ) {
        let started = std::time::Instant::now();
        while started.elapsed() < std::time::Duration::from_secs(60) {
            harness.run_ok();
            if done(harness) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        panic!(
            "{what} 시간 초과. 상태: {}\n디버거: {:#?}\n출력:\n{}\n{}",
            harness.state().status,
            harness.state().debugger.mcp_state(),
            harness.state().debugger.console(),
            slow_python_report("어댑터", &harness.state().debugger.adapter_stderr())
        );
    }

    /// Python을 띄우는 시험이 시간 초과일 때 붙일 진단: 띄운 프로세스의 표준 오류 끝과, 지금 Python을 새로
    /// 띄우는 데 드는 시간(러너가 바빠 Python이 늦게 뜨는지 가린다). 두 Python 시험이 CI ubuntu에서 함께
    /// 시간 초과한 적이 있으나 까닭이 남지 않았다(WORKFLOW.md "바쁜 기계에서 줄 비교…"의 함께 본 것).
    fn slow_python_report(process: &str, stderr: &[String]) -> String {
        let python = if cfg!(windows) { "python" } else { "python3" };
        let started = std::time::Instant::now();
        let ran = std::process::Command::new(python)
            .args(["-c", "import json"])
            .output();
        let startup = match ran {
            Ok(o) if o.status.success() => format!("{}ms", started.elapsed().as_millis()),
            Ok(o) => format!("실패({})", o.status),
            Err(e) => format!("띄우지 못함({e})"),
        };
        let stderr = if stderr.is_empty() {
            "(없음)".to_owned()
        } else {
            stderr.join("\n")
        };
        format!("지금 {python} 띄우기: {startup}\n{process} 표준 오류 끝:\n{stderr}")
    }

    #[test]
    fn python_시간_초과_진단은_띄우기_시간과_표준_오류를_적는다() {
        let report = slow_python_report("커널", &["첫 줄".into(), "끝 줄".into()]);
        let python = if cfg!(windows) { "python" } else { "python3" };
        let first = report.lines().next().unwrap();
        assert!(
            first.starts_with(&format!("지금 {python} 띄우기: ")),
            "{report}"
        );
        // Python이 있으면 걸린 시간, 없으면 띄우지 못한 까닭이다.
        assert!(
            first.ends_with("ms") || first.contains("띄우지 못함"),
            "{report}"
        );
        assert!(
            report.ends_with("커널 표준 오류 끝:\n첫 줄\n끝 줄"),
            "{report}"
        );
        assert!(slow_python_report("어댑터", &[]).ends_with("어댑터 표준 오류 끝:\n(없음)"));
    }

    #[test]
    fn 디버그로_중단점에서_멈추고_변수를_보고_이어_간다() {
        if !debugpy_available() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("ferrite-debug-ui-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("main.py");
        fs::write(
            &file,
            "def add(a, b):\n    total = a + b\n    return total\n\n\nfor x in (1, 41):\n    y = add(x, 1)\nprint(\"결과\", y)\n",
        )
        .unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 900.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(file.clone())));
        harness.run_ok();

        // `return total` 줄에 F9로 중단점을 건다.
        {
            let doc = &mut harness.state_mut().docs[0];
            let start = doc.buffer.line_start(2);
            doc.buffer.move_to(start, false);
        }
        harness.key_press(Key::F9);
        harness.run_ok();

        // F5 → 고르기 창의 자동 구성(Python: 현재 파일) → Enter
        harness.key_press(Key::F5);
        harness.run_ok();
        harness.get_by_label("Python: 현재 파일");
        harness.key_press(Key::Enter);
        wait_debugger(&mut harness, "첫 멈춤", |h| {
            h.query_by_label("total = 2").is_some()
        });
        let path = harness.state().docs[0].path.clone();
        assert_eq!(
            harness.state().debugger.location(),
            Some((path.as_path(), 2)),
            "멈춘 줄을 에디터에 보인다"
        );
        assert!(dock::is_shown(&harness.state().layout, Pane::Debug));
        harness.get_by_label_contains("add  main.py:3");

        // 한 줄씩(F10): 함수에서 돌아와 호출한 줄에 멈춘다.
        harness.key_press(Key::F10);
        wait_debugger(&mut harness, "한 줄씩", |h| {
            h.state().debugger.is_stopped()
                && h.state()
                    .debugger
                    .location()
                    .is_some_and(|(_, line)| line == 6)
        });

        // 계속(F5): 두 번째 호출에서 다시 멈춘다.
        harness.key_press(Key::F5);
        wait_debugger(&mut harness, "두 번째 멈춤", |h| {
            h.query_by_label("total = 42").is_some()
        });

        // 멈춤(Shift+F5): 어댑터가 대상을 끝내고 세션이 닫힌다.
        harness.key_press_modifiers(Modifiers::SHIFT, Key::F5);
        wait_debugger(&mut harness, "멈춤", |h| !h.state().debugger.is_active());
        assert!(harness.state().debugger.location().is_none());
        assert!(harness.state().debugger.console().contains("[멈추는 중…]"));
        drop(harness);
        remove_project(&dir);
    }

    /// 시험 어댑터(`ferrite-dap`)는 앱이 멈춘 뒤 보내는 요청을 다 보내지 않아, codelldb가 소스 요청에 죽어 앱에서만
    /// 세션이 끊기던 것을 몰랐다(2026-12-03). 앱을 그대로 돌려 본다.
    #[test]
    #[ignore = "GitHub에서 codelldb(약 45~56MB)를 받는다(이 앱이 설치한 것이 있으면 그것을 쓴다). CMake와 C++ 컴파일러가 필요하다"]
    fn codelldb로_rust와_cpp를_f5로_멈춰_변수를_보고_끝까지_간다() {
        let dir = std::env::temp_dir().join(format!("ferrite-codelldb-ui-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let codelldb = ferrite_dap::adapters::find("codelldb").unwrap();
        let mut servers = servers_root();
        if ferrite_lsp::install::installed(&servers, codelldb).is_none() {
            servers = dir.join("servers");
            ferrite_lsp::install::install(&servers, codelldb, &mut |_, _| {})
                .unwrap_or_else(|e| panic!("codelldb 설치 실패: {e}"));
        }
        // 먼저 빈 줄을 찍고(Windows에서 DAP에 섞이던 것), 문자열이 든 구조체를 넘긴다.
        let project = dir.join("demo");
        for (file, text) in [
            (
                "rust/Cargo.toml",
                "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
            ),
            (
                "rust/src/main.rs",
                "struct Item {\n    name: String,\n    count: i32,\n}\n\nfn add(item: &Item, b: i32) -> i32 {\n    let total = item.count + b;\n    let doubled = total * 2; // 멈춤\n    println!(\"{} {doubled}\", item.name);\n    total\n}\n\nfn main() {\n    println!();\n    let item = Item { name: \"사과\".into(), count: 41 };\n    println!(\"결과 {}\", add(&item, 1));\n}\n",
            ),
            (
                "native/CMakeLists.txt",
                "cmake_minimum_required(VERSION 3.14)\nproject(shapes CXX)\nset(CMAKE_CXX_STANDARD 11)\nif(MSVC)\n  add_compile_options(/utf-8)\nendif()\nadd_executable(shapes main.cpp)\n",
            ),
            (
                "native/main.cpp",
                "#include <cstdio>\n#include <string>\n\nstruct Item {\n    std::string name;\n    int count;\n};\n\nint add(const Item &item, int b) {\n    int total = item.count + b;\n    int doubled = total * 2; // 멈춤\n    std::printf(\"%s %d\\n\", item.name.c_str(), doubled);\n    return total;\n}\n\nint main() {\n    std::printf(\"\\n\");\n    Item item{\"사과\", 41};\n    std::printf(\"결과 %d\\n\", add(item, 1));\n    return 0;\n}\n",
            ),
        ] {
            let path = project.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        for (file, config) in [
            ("rust/src/main.rs", "Rust: demo (cargo build 후)"),
            ("native/main.cpp", "C/C++: shapes (cmake 빌드 후)"),
        ] {
            let mut harness = harness_builder()
                .with_size(egui::vec2(1400.0, 1000.0))
                .build_eframe(|cc| FerriteApp::new(cc, Some(project.clone())));
            isolate_servers(&mut harness, &servers);
            harness.state_mut().open_file(project.join(file));
            harness.run_ok();
            let line = {
                let buffer = &mut harness.state_mut().docs[0].buffer;
                let text = buffer.rope().to_string();
                let line = text.lines().position(|l| l.contains("// 멈춤")).unwrap();
                let start = buffer.line_start(line);
                buffer.move_to(start, false);
                line
            };
            harness.key_press(Key::F9);
            harness.run_ok();
            harness.key_press(Key::F5);
            harness.run_ok();
            harness.get_by_label(config);
            harness.key_press(Key::Enter);
            wait_debugger(&mut harness, &format!("{file} 멈춤"), |h| {
                h.query_by_label("total = 42").is_some()
            });
            // 어댑터가 뒤늦게 죽지 않는지 잠시 더 본다.
            let settle = Instant::now() + std::time::Duration::from_secs(2);
            while Instant::now() < settle {
                harness.run_ok();
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let path = harness.state().docs[0].path.clone();
            let debugger = &harness.state().debugger;
            assert!(debugger.is_stopped(), "{file}: {}", debugger.console());
            assert_eq!(debugger.location(), Some((path.as_path(), line)), "{file}");

            harness.key_press(Key::F10);
            wait_debugger(&mut harness, &format!("{file} 한 줄씩"), |h| {
                h.query_by_label("doubled = 84").is_some()
            });
            harness.key_press(Key::F5);
            wait_debugger(&mut harness, &format!("{file} 끝"), |h| {
                !h.state().debugger.is_active()
            });
            let console = harness.state().debugger.console();
            for text in ["사과 84\n", "결과 42\n", "[종료 코드 0]"] {
                assert!(console.contains(text), "{file}: {text:?} 없음\n{console}");
            }
            assert!(!console.contains("[오류]"), "{file}: {console}");
        }
        remove_project(&dir);
    }

    /// 빌드 도구 없이 `.project`·`.classpath`만 둔 프로젝트(egov에 흔하다)를 앱 그대로 디버그한다: 띄워서 멈추고, JDK
    /// 안으로 들어가 소스를 보고, 나와서 끝까지 돌린 뒤, 따로 띄운 JVM의 5005 포트에 붙는다.
    /// jdt.ls와 Eclipse 형식 Java 프로젝트를 연 앱. 앱을 닫은 뒤 `clean`으로 프로젝트와 jdt.ls 작업 자료를 지운다.
    struct JavaProject {
        harness: Harness<'static, FerriteApp>,
        src: PathBuf,
        clean: Box<dyn FnOnce()>,
    }

    /// `sources`(`src/demo`의 파일)를 열고 jdt.ls가 모두 컴파일할 때까지 기다린다. jdt.ls는 이 앱이 설치한 것을
    /// 쓰고 없으면 받는다.
    fn java_project(tag: &str, sources: &[(&str, &str)]) -> JavaProject {
        let jdtls = ferrite_lsp::catalog::all()
            .find(|server| server.name == JDTLS)
            .unwrap();
        // jdt.ls의 작업 자료가 이 이름으로 설치 폴더에 남는다.
        let name = format!("ferrite-java-{tag}-{}", std::process::id());
        let dir = std::env::temp_dir().join(&name);
        let _ = fs::remove_dir_all(&dir);
        let mut servers = servers_root();
        if ferrite_lsp::install::installed(&servers, jdtls).is_none() {
            servers = dir.join("servers");
            ferrite_lsp::install::install(&servers, jdtls, &mut |_, _| {})
                .unwrap_or_else(|e| panic!("jdt.ls 설치 실패: {e}"));
        }
        let project = dir.join(&name);
        let src = project.join("src/demo");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            project.join(".project"),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<projectDescription><name>calls</name><comment></comment><projects></projects>\
             <buildSpec><buildCommand><name>org.eclipse.jdt.core.javabuilder</name><arguments></arguments></buildCommand></buildSpec>\
             <natures><nature>org.eclipse.jdt.core.javanature</nature></natures></projectDescription>\n",
        )
        .unwrap();
        fs::write(
            project.join(".classpath"),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<classpath><classpathentry kind=\"src\" path=\"src\"/>\
             <classpathentry kind=\"con\" path=\"org.eclipse.jdt.launching.JRE_CONTAINER\"/>\
             <classpathentry kind=\"output\" path=\"bin\"/></classpath>\n",
        )
        .unwrap();
        for (file, text) in sources {
            let file = src.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        }
        let root = project.clone();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1400.0, 1000.0))
            .build_eframe(move |cc| FerriteApp::new(cc, Some(root)));
        isolate_servers(&mut harness, &servers);
        harness.state_mut().open_file(src.join(sources[0].0));
        let classes: Vec<PathBuf> = sources
            .iter()
            .filter(|(file, _)| file.ends_with(".java"))
            .map(|(file, _)| project.join("bin/demo").join(file).with_extension("class"))
            .collect();
        assert!(
            run_until_slow(&mut harness, |app| app.hub.is_ready(JDTLS)
                && classes.iter().all(|c| c.is_file())),
            "jdt.ls 준비 시간 초과: {}",
            harness.state().status
        );
        let clean = move || {
            remove_project(&dir);
            let workspaces = fs::read_dir(servers.join(".workspaces/jdtls"));
            for entry in workspaces.into_iter().flatten().flatten() {
                if entry.file_name().to_string_lossy().starts_with(&name) {
                    remove_project(&entry.path());
                }
            }
        };
        JavaProject {
            harness,
            src,
            clean: Box::new(clean),
        }
    }

    /// `file`의 `line`줄(0부터) `col`열에서 호출 계층을 열고, `outgoing`이면 부르는 함수 쪽으로 바꾼 뒤 이름이
    /// `names` 차례(뿌리부터 한 단계씩)가 될 때까지 가장 안쪽 ▶를 펼친다.
    fn expect_calls(
        harness: &mut Harness<'_, FerriteApp>,
        (file, line, col): (&Path, usize, usize),
        outgoing: bool,
        names: &[&str],
    ) {
        harness.state_mut().open_file(file.to_path_buf());
        let app = harness.state_mut();
        app.calls = None;
        let buffer = &mut app.docs[app.active.unwrap()].buffer;
        buffer.move_to(buffer.line_start(line) + col, false);
        app.request_at_cursor(LspRequest::CallHierarchy);
        let rows = |app: &FerriteApp| -> Vec<(usize, String)> {
            let rows = app.calls.as_ref().map_or_else(Vec::new, CallTree::rows);
            let name = |label: String| label.split('(').next().unwrap_or_default().to_owned();
            rows.into_iter()
                .map(|(depth, label)| (depth, name(label)))
                .collect()
        };
        let wait = |h: &mut Harness<'_, FerriteApp>, count: usize| {
            let want: Vec<_> = names[..count]
                .iter()
                .map(|n| (*n).to_owned())
                .enumerate()
                .collect();
            assert!(
                run_until_slow(h, |app| rows(app) == want),
                "{want:?}가 아니라 {:?} / {}",
                rows(h.state()),
                h.state().status
            );
        };
        if outgoing {
            assert!(run_until_slow(harness, |app| !rows(app).is_empty()));
            harness.get_by_label("부르는 함수").click();
        }
        for count in 2..=names.len() {
            if count > 2 {
                let closed = harness.query_all_by_label("▶").last();
                closed.expect("펼칠 노드").click();
            }
            wait(harness, count);
        }
    }

    #[test]
    fn 이동을_다시_청하면_앞의_알림을_지우고_호버와_자동완성은_그대로_둔다() {
        let dir = real_path(&search_project("stale-notice"));
        let file = dir.join("a.txt");
        fs::write(&file, "글\n").unwrap();
        let mut harness =
            harness_builder().build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        let app = harness.state_mut();
        // 언어 서버가 없는 문서라 답이 오지 않는다. 남는 것은 청할 때 한 일뿐이다.
        app.open_file(file);
        let mut after = |kind: LspRequest| {
            app.status = "정의를 찾지 못했습니다".into();
            app.request_at_cursor(kind);
            app.status.clone()
        };
        for kind in [
            LspRequest::Definition,
            LspRequest::Implementation,
            LspRequest::References,
            LspRequest::CallHierarchy,
            LspRequest::CodeActions,
        ] {
            assert_eq!(after(kind), "");
        }
        for kind in [LspRequest::Hover, LspRequest::Completion(Some('.'))] {
            assert_eq!(
                after(kind),
                "정의를 찾지 못했습니다",
                "사용자가 청한 것이 아니다"
            );
        }
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    #[ignore = "`cargo build -p ferrite-egov`로 만든 ferrite-egov-ls가 PATH에 있어야 한다"]
    fn 내장_egov_서버로_매퍼_조각의_참조를_보이고_이름을_바꾼다() {
        assert!(ferrite_lsp::client::find_program("ferrite-egov-ls").is_some());
        let dir = real_path(&search_project("mapper-refs"));
        let mapper = dir.join("Member_SQL.xml");
        let text = "<mapper namespace=\"demo.MemberMapper\">\n  <sql id=\"cols\">ID</sql>\n  <select id=\"list\">\n    SELECT <include refid=\"cols\"/> FROM T\n  </select>\n</mapper>\n";
        fs::write(&mapper, text).unwrap();
        let java = dir.join("MemberDAO.java");
        fs::write(&java, "class MemberDAO {\n}\n").unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        harness.state_mut().open_file(mapper.clone());
        assert!(run_until_slow(&mut harness, |app| app.hub.is_ready(EGOV)));
        let ask = |h: &mut Harness<'_, FerriteApp>, line: usize, column: usize| {
            let app = h.state_mut();
            let buffer = &mut app.docs[app.active.unwrap()].buffer;
            buffer.move_to(buffer.line_start(line) + column, false);
            app.request_at_cursor(LspRequest::References);
        };
        ask(&mut harness, 1, 12);
        assert!(run_until_slow(&mut harness, |app| app.references.is_some()));
        let list = harness.state().references.as_ref().unwrap();
        let lines: Vec<u32> = list
            .items
            .iter()
            .map(|i| i.target.range.start.line)
            .collect();
        assert_eq!(lines, [1, 3], "정의와 쓰는 자리");
        // 같은 자리에서 이름을 바꾸면 두 곳을 한꺼번에 고친다(저장하지 않는다).
        let app = harness.state_mut();
        app.request_at_cursor(LspRequest::Rename("fields".to_owned()));
        assert!(run_until_slow(&mut harness, |app| app.docs[0].is_dirty()));
        let renamed = text.replace("\"cols\"", "\"fields\"");
        assert_eq!(&*harness.state().docs[0].buffer.text(), renamed);
        let status = &harness.state().status;
        assert!(status.contains("파일 1개, 2곳"), "{status}");
        // 정의를 찾지 못한 뒤 다시 가면 그 알림이 남지 않는다.
        let mut definition = |line: usize, column: usize, done: &dyn Fn(&FerriteApp) -> bool| {
            let app = harness.state_mut();
            let buffer = &mut app.docs[0].buffer;
            buffer.move_to(buffer.line_start(line) + column, false);
            app.request_at_cursor(LspRequest::Definition);
            assert!(
                run_until_slow(&mut harness, done),
                "{}",
                harness.state().status
            );
        };
        definition(3, 6, &|app| app.status == "정의를 찾지 못했습니다");
        definition(3, 28, &|app| {
            let buffer = &app.docs[0].buffer;
            buffer.pos_to_line_col(buffer.selection().head).0 == 1
        });
        assert_eq!(harness.state().status, "");
        // 이름 밖에서는 "참조가 없다"고 하지 않는다.
        ask(&mut harness, 3, 6);
        assert!(run_until_slow(&mut harness, |app| app
            .status
            .contains("문장 이름에서만")));
        // 고장이 아니라 안내이므로 "언어 서버 오류"라고 하지 않는다.
        let status = &harness.state().status;
        assert!(status.starts_with("매퍼 XML"), "{status}");
        // Java는 묻지 않는다(jdt.ls가 없으면 참조를 다 알 수 없다).
        harness.state_mut().open_file(java);
        harness.run_ok();
        ask(&mut harness, 0, 8);
        assert_eq!(harness.state().status, "언어 서버가 준비되지 않았습니다");
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    #[ignore = "jdt.ls(약 53MB)를 받는다(이 앱이 설치한 것이 있으면 그것을 쓴다). Java 21 이상이 필요하다"]
    fn jdtls로_주입과_인터페이스를_거친_호출을_화면에서_매퍼_sql까지_잇는다() {
        // egov 모양: Controller → Service(인터페이스) → ServiceImpl → Mapper(인터페이스). 필드는 주입이라 값을
        // 넣는 코드가 없다(어노테이션은 이름만 같은 것으로 둔다). Mapper 아래의 SQL과 Controller 위의 화면은
        // 내장 egov 서버가 잇는다.
        // 시험 실행 파일은 그 서버가 되지 못해 단독 실행 파일을 쓴다.
        assert!(
            ferrite_lsp::client::find_program("ferrite-egov-ls").is_some(),
            "`cargo build -p ferrite-egov`로 만든 ferrite-egov-ls가 PATH에 있어야 한다"
        );
        let JavaProject {
            mut harness,
            src,
            clean,
        } = java_project(
            "spring",
            &[
                (
                    "Autowired.java",
                    "package demo;\n\npublic @interface Autowired {\n}\n",
                ),
                (
                    "Controller.java",
                    "package demo;\n\npublic @interface Controller {\n}\n",
                ),
                (
                    "RequestMapping.java",
                    "package demo;\n\npublic @interface RequestMapping {\n    String value();\n}\n",
                ),
                (
                    "../../webapp/WEB-INF/jsp/main.jsp",
                    "<h1>회원</h1>\n<a href=\"<c:url value='/member/list.do'/>\">목록</a>\n",
                ),
                (
                    "../../webapp/WEB-INF/jsp/layout.jsp",
                    "<script src=\"${ctx}/js/member.js\"></script>\n<%@ include file=\"/WEB-INF/jsp/main.jsp\" %>\n",
                ),
                (
                    "../../webapp/js/member.js",
                    "function reload(page) {\n    $.get(ctx + '/member/list.do?page=' + page);\n    $.get('/member/none.do');\n}\nimport u from './util.js';\n",
                ),
                (
                    "MemberMapper.java",
                    "package demo;\n\npublic interface MemberMapper {\n    int selectCount();\n}\n",
                ),
                (
                    "Member_SQL.xml",
                    "<mapper namespace=\"demo.MemberMapper\">\n  <select id=\"selectCount\" resultType=\"int\">\n    SELECT COUNT(*) FROM TB_MEMBER\n  </select>\n</mapper>\n",
                ),
                (
                    "MemberService.java",
                    "package demo;\n\npublic interface MemberService {\n    int total();\n}\n",
                ),
                (
                    "MemberServiceImpl.java",
                    "package demo;\n\npublic class MemberServiceImpl implements MemberService {\n    @Autowired\n    private MemberMapper memberMapper;\n\n    @Override\n    public int total() {\n        return memberMapper.selectCount();\n    }\n}\n",
                ),
                (
                    "MemberController.java",
                    "package demo;\n\n@Controller\npublic class MemberController {\n    @Autowired\n    private MemberService memberService;\n\n    @RequestMapping(\"/member/list.do\")\n    public int list() {\n        return memberService.total();\n    }\n}\n",
                ),
            ],
        );
        // 아래에서 위로: Mapper를 부르는 곳을 따라 Controller까지.
        let mapper = src.join("MemberMapper.java");
        expect_calls(
            &mut harness,
            (&mapper, 3, 9),
            false,
            &["selectCount", "total", "list"],
        );
        // 구현에서 열어도 인터페이스로 부른 곳이 나온다.
        let service = src.join("MemberServiceImpl.java");
        expect_calls(&mut harness, (&service, 7, 16), false, &["total", "list"]);
        // 위에서 아래로: 인터페이스의 total 아래에 구현의 total이 이어진다.
        let controller = src.join("MemberController.java");
        let down = ["list", "total", "total", "selectCount", "selectCount"];
        expect_calls(&mut harness, (&controller, 8, 16), true, &down);
        // 마지막은 XML 문장이다. SQL이 옆에 보이고, 누르면 그 문장으로 간다.
        harness.get_by_label("SELECT COUNT(*) FROM TB_MEMBER");
        harness.get_by_label("selectCount").click();
        let at = |app: &FerriteApp| {
            let doc = &app.docs[app.active.unwrap()];
            let line = doc.buffer.pos_to_line_col(doc.buffer.selection().head).0;
            (doc.name(), line)
        };
        let sql = "Member_SQL.xml".to_owned();
        assert!(run_until_slow(&mut harness, |app| at(app) == (sql.clone(), 1)));
        // SQL 안에서 열면 거꾸로 화면까지 올라간다(XML과 화면은 egov 서버, 사이의 Java는 jdt.ls).
        let up = ["selectCount", "selectCount", "total", "list"];
        expect_calls(&mut harness, (&src.join(&sql), 2, 8), false, &up);
        harness.query_all_by_label("▶").last().unwrap().click();
        let ends = [(4, "main.jsp".to_owned()), (4, "member.js".to_owned())];
        assert!(run_until_slow(&mut harness, |app| {
            let rows = app.calls.as_ref().map_or_else(Vec::new, CallTree::rows);
            rows.ends_with(&ends)
        }));
        // 스크립트를 부르는 것은 그것을 싣는 화면, JSP는 넣는 화면이다(TypeScript 서버가 없어도).
        assert_eq!(harness.query_all_by_label("▶").count(), 2);
        harness.query_all_by_label("▶").last().unwrap().click();
        let loader = (5, "layout.jsp".to_owned());
        assert!(run_until_slow(&mut harness, |app| {
            let rows = app.calls.as_ref().map_or_else(Vec::new, CallTree::rows);
            rows.last() == Some(&loader)
        }));
        harness.query_all_by_label("▶").next().unwrap().click();
        let ends = [
            (4, "main.jsp".to_owned()),
            loader.clone(),
            (4, "member.js".to_owned()),
            loader.clone(),
        ];
        assert!(run_until_slow(&mut harness, |app| {
            let rows = app.calls.as_ref().map_or_else(Vec::new, CallTree::rows);
            rows.ends_with(&ends)
        }));
        // 쓰는 주소가 옆에 보이고, 누르면 그 줄로 간다.
        harness.get_by_label("/member/list.do");
        harness.get_by_label("main.jsp").click();
        let page = "main.jsp".to_owned();
        assert!(run_until_slow(&mut harness, |app| at(app) == (page.clone(), 1)));
        // 따로 둔 스크립트의 주소에서는 정의로 이동하면 컨트롤러다(TypeScript 서버가 없어도).
        let script = src.join("../../webapp/js/member.js");
        let definition = |harness: &mut Harness<'_, FerriteApp>, line: usize| {
            let app = harness.state_mut();
            app.open_file(script.clone());
            let buffer = &mut app.docs[app.active.unwrap()].buffer;
            buffer.move_to(buffer.line_start(line) + 20, false);
            app.request_at_cursor(LspRequest::Definition);
        };
        definition(&mut harness, 1);
        let handler = "MemberController.java".to_owned();
        assert!(run_until_slow(&mut harness, |app| at(app) == (handler.clone(), 8)));
        // 옆 에디터에 열면 나눠 오른쪽에 컨트롤러가, 왼쪽에 스크립트가 보인다.
        {
            let app = harness.state_mut();
            app.open_file(script.clone());
            let buffer = &mut app.docs[app.active.unwrap()].buffer;
            buffer.move_to(buffer.line_start(1) + 20, false);
            app.definition_beside();
            assert!(app.beside);
        }
        assert!(run_until_slow(&mut harness, |app| {
            let other = app.split.as_ref().filter(|s| s.right).and_then(|s| s.other);
            at(app) == (handler.clone(), 8)
                && other.is_some_and(|o| app.docs[o].name() == "member.js")
        }));
        harness.state_mut().toggle_split();
        definition(&mut harness, 2);
        assert!(run_until_slow(&mut harness, |app| app.status
            == "요청 주소를 처리하는 컨트롤러를 찾지 못했습니다: /member/none.do"));
        // 모듈 경로는 맞는 컨트롤러가 없으면 TypeScript 서버에 넘긴다(여기서는 설치하지 않았다).
        definition(&mut harness, 4);
        assert!(run_until_slow(&mut harness, |app| app.status
            == "언어 서버가 준비되지 않았습니다"));
        // Mapper 메서드에서 참조를 찾으면 매퍼 XML의 문장도 나오고, 이름을 바꾸면 함께 바뀐다(jdt.ls는 Java만 안다).
        let ask = |harness: &mut Harness<'_, FerriteApp>, kind: LspRequest| {
            let app = harness.state_mut();
            app.open_file(mapper.clone());
            let buffer = &mut app.docs[app.active.unwrap()].buffer;
            buffer.move_to(buffer.line_start(3) + 9, false);
            app.request_at_cursor(kind);
        };
        harness.state_mut().references = None;
        ask(&mut harness, LspRequest::References);
        assert!(run_until_slow(&mut harness, |app| app.references.is_some()));
        let list = harness.state().references.as_ref().unwrap();
        let mut found: Vec<_> = list
            .items
            .iter()
            .map(|i| i.target.path.file_name().unwrap().to_string_lossy())
            .collect();
        found.sort();
        let files = [
            "MemberMapper.java",
            "MemberServiceImpl.java",
            "Member_SQL.xml",
        ];
        assert_eq!(found, files);
        ask(&mut harness, LspRequest::Rename("countAll".to_owned()));
        let renamed = run_until_slow(&mut harness, |app| app.status.contains("이름을 바꿨습니다"));
        let status = &harness.state().status;
        assert!(renamed && status.contains("파일 3개, 3곳"), "{status}");
        for (name, line) in files.iter().zip([
            "int countAll();",
            "return memberMapper.countAll();",
            "<select id=\"countAll\" resultType=\"int\">",
        ]) {
            let doc = harness.state().docs.iter().find(|d| d.name() == *name);
            let text = doc.unwrap().buffer.text();
            assert!(text.contains(line), "{name}: {text}");
        }
        drop(harness);
        clean();
    }

    #[test]
    #[ignore = "jdt.ls(약 53MB)를 받는다(이 앱이 설치한 것이 있으면 그것을 쓴다). Java 21 이상이 필요하다"]
    fn jdtls로_controller_service_dao의_호출_계층과_매개변수_힌트를_본다() {
        let JavaProject {
            mut harness,
            src,
            clean,
        } = java_project(
            "calls",
            &[
                (
                    "MemberDao.java",
                    "package demo;\n\npublic class MemberDao {\n    int count(String table) {\n        return 1;\n    }\n}\n",
                ),
                (
                    "MemberService.java",
                    "package demo;\n\npublic class MemberService {\n    private final MemberDao dao = new MemberDao();\n\n    int total() {\n        return dao.count(\"member\");\n    }\n}\n",
                ),
                (
                    "MemberController.java",
                    "package demo;\n\npublic class MemberController {\n    private final MemberService service = new MemberService();\n\n    int list() {\n        int n = service.total();\n        return n;\n    }\n}\n",
                ),
            ],
        );
        harness
            .state_mut()
            .open_file(src.join("MemberService.java"));
        harness.run_ok();
        // 문자열 상수 인자에 매개변수 이름(jdt.ls 기본값: 상수 인자만).
        let hints = |app: &FerriteApp| -> Vec<(usize, String)> {
            let doc = &app.docs[app.active.unwrap()];
            doc.inlay_hints
                .as_ref()
                .map_or(Vec::new(), |h| h.at_line(&doc.buffer, 6).to_vec())
        };
        assert!(
            run_until_slow(&mut harness, |app| hints(app)
                .iter()
                .any(|(col, label)| *col == 25 && label.trim() == "table:")),
            "매개변수 힌트가 오지 않음: {:?}",
            hints(harness.state())
        );
        // DAO의 count에서 호출 계층을 열면 Service.total, 펼치면 Controller.list가 나온다.
        harness.state_mut().open_file(src.join("MemberDao.java"));
        let app = harness.state_mut();
        let doc = &mut app.docs[app.active.unwrap()];
        let at = doc.buffer.line_start(3) + 8;
        doc.buffer.move_to(at, false);
        app.request_at_cursor(LspRequest::CallHierarchy);
        let rows = |app: &FerriteApp| app.calls.as_ref().map_or_else(Vec::new, CallTree::rows);
        assert!(
            run_until_slow(&mut harness, |app| rows(app).len() == 2),
            "{:?} / {}",
            rows(harness.state()),
            harness.state().status
        );
        let found = rows(harness.state());
        assert!(
            found[0].1.starts_with("count") && found[1].1.starts_with("total"),
            "{found:?}"
        );
        harness.get_by_label("▶").click();
        assert!(
            run_until_slow(&mut harness, |app| rows(app).len() == 3),
            "{:?}",
            rows(harness.state())
        );
        let found = rows(harness.state());
        assert_eq!(
            (found[2].0, found[2].1.split('(').next()),
            (2, Some("list")),
            "{found:?}"
        );
        // 부르는 곳을 누르면 Controller의 `service.total()` 줄로 간다.
        harness.get_by_label(&found[2].1).click();
        assert!(run_until_slow(&mut harness, |app| {
            let doc = &app.docs[app.active.unwrap()];
            doc.path.ends_with("MemberController.java")
                && doc.buffer.pos_to_line_col(doc.buffer.selection().head).0 == 6
        }));
        drop(harness);
        clean();
    }

    #[test]
    #[ignore = "jdt.ls(약 53MB)와 java-debug(약 3MB)를 받는다(이 앱이 설치한 것이 있으면 그것을 쓴다). Java 21 이상이 필요하고 5005 포트를 쓴다"]
    fn java를_f5로_멈춰_jdk_소스를_보고_5005_포트에도_붙는다() {
        let (java, _) = ferrite_lsp::java::find_java().unwrap();
        let dir = std::env::temp_dir().join(format!("ferrite-java-ui-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let needed = ["jdtls", "java-debug"].map(|name| {
            ferrite_lsp::catalog::all()
                .find(|server| server.name == name)
                .unwrap()
        });
        let mut servers = servers_root();
        if needed
            .iter()
            .any(|server| ferrite_lsp::install::installed(&servers, server).is_none())
        {
            servers = dir.join("servers");
            for server in needed {
                ferrite_lsp::install::install(&servers, server, &mut |_, _| {})
                    .unwrap_or_else(|e| panic!("{} 설치 실패: {e}", server.name));
            }
        }
        // jdt.ls의 작업 자료(수십 MB)가 이 이름으로 설치 폴더에 남는다. 끝나면 지운다.
        let name = format!("ferrite-java-ui-{}", std::process::id());
        let project = dir.join(&name);
        let file = project.join("src/demo/Main.java");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        for (path, text) in [
            (
                project.join(".project"),
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<projectDescription><name>demo</name><comment></comment><projects></projects>\
                 <buildSpec><buildCommand><name>org.eclipse.jdt.core.javabuilder</name><arguments></arguments></buildCommand></buildSpec>\
                 <natures><nature>org.eclipse.jdt.core.javanature</nature></natures></projectDescription>\n",
            ),
            (
                project.join(".classpath"),
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<classpath><classpathentry kind=\"src\" path=\"src\"/>\
                 <classpathentry kind=\"con\" path=\"org.eclipse.jdt.launching.JRE_CONTAINER\"/>\
                 <classpathentry kind=\"lib\" path=\"lib\"/><classpathentry kind=\"output\" path=\"bin\"/></classpath>\n",
            ),
            (
                dir.join("Greeter.java"),
                "/* 디컴파일하면\n * 없어지는\n * 줄들 */\npackage lib;\n\npublic class Greeter {\n    public static String hello(String name) {\n        return name;\n    }\n}\n",
            ),
            (
                project.join("src/demo/Shape.java"),
                "package demo;\n\npublic interface Shape {\n    double size();\n}\n",
            ),
            (
                project.join("src/demo/Square.java"),
                "package demo;\n\npublic class Square implements Shape {\n    @Override\n    public double size() {\n        return 4;\n    }\n}\n",
            ),
            (
                file.clone(),
                "package demo;\n\npublic class Main {\n    static String greet() {\n        return lib.Greeter.hello(\"a\");\n    }\n\n    static double size(Shape shape) {\n        return shape.size();\n    }\n\n    static Integer add(int a, int b) {\n        int total = a + b;\n        Integer boxed = Integer.valueOf(total); // 멈춤\n        return boxed;\n    }\n\n    public static void main(String[] args) {\n        System.out.println();\n        System.out.println(\"합계 \" + add(41, 1));\n        System.err.println(\"오류 출력\");\n    }\n}\n",
            ),
        ] {
            fs::write(path, text).unwrap();
        }
        // 소스 없는 라이브러리(클래스 폴더).
        let javac = java.with_file_name(format!("javac{}", std::env::consts::EXE_SUFFIX));
        let compiled = std::process::Command::new(javac)
            .args(["-encoding", "UTF-8", "-d"])
            .arg(project.join("lib"))
            .arg(dir.join("Greeter.java"))
            .status();
        assert!(compiled.unwrap().success());
        let mut harness = harness_builder()
            .with_size(egui::vec2(1400.0, 1000.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(project.clone())));
        isolate_servers(&mut harness, &servers);
        harness.state_mut().open_file(file.clone());
        let class = project.join("bin/demo/Main.class");
        assert!(
            run_until_slow(&mut harness, |app| app.hub.is_ready(JDTLS)
                && class.is_file()),
            "jdt.ls 준비 시간 초과: {}",
            harness.state().status
        );
        let path = harness.state().docs[0].path.clone();

        // 편집 중의 정의 이동: JDK 클래스의 이름에 커서를 두고, 그 안에서 또 가고, 소스 없는 라이브러리로 간다.
        let mut jump =
            |kind: LspRequest, from: Option<&str>, name: &str, file: &str, line: &str| {
                let app = harness.state_mut();
                if let Some(from) = from {
                    app.active = app.docs.iter().position(|d| d.path.ends_with(from));
                }
                let doc = app.active.unwrap();
                let buffer = &mut app.docs[doc].buffer;
                let text = buffer.rope().to_string();
                let at = text[..text.find(name).unwrap()].chars().count();
                buffer.move_to(at + 1 + name.rfind('.').map_or(0, |dot| dot + 1), false);
                app.status.clear();
                app.request_at_cursor(kind);
                let arrived = run_until_slow(&mut harness, |app| {
                    let doc = &app.docs[app.active.unwrap()];
                    let buffer = &doc.buffer;
                    doc.path.ends_with(file)
                        && buffer
                            .rope()
                            .line(buffer.rope().char_to_line(buffer.selection().head))
                            .to_string()
                            .contains(line)
                });
                let app = harness.state();
                let doc = &app.docs[app.active.unwrap()];
                assert!(arrived, "{name}: {:?} {}", doc.path, app.status);
                assert_eq!(
                    app.debugger.is_stored(&doc.path),
                    !file.starts_with("Square"),
                    "라이브러리면 읽기 전용"
                );
                let name = name.rsplit('.').next().unwrap();
                assert_eq!(word_at(&doc.buffer, doc.buffer.selection().head), name);
            };
        jump(
            LspRequest::Definition,
            None,
            "Integer.valueOf",
            "Integer.java",
            "Integer valueOf(int i)",
        );
        jump(
            LspRequest::Definition,
            Some("Integer.java"),
            "IntegerCache.low",
            "Integer.java",
            "static final int low",
        );
        // 인터페이스의 메서드에서 구현으로(프로젝트 파일이라 읽기 전용이 아니다).
        jump(
            LspRequest::Implementation,
            Some("Main.java"),
            "shape.size",
            "Square.java",
            "public double size()",
        );
        jump(
            LspRequest::Definition,
            Some("Main.java"),
            "Greeter.hello",
            "Greeter.java",
            "String hello(String",
        );
        assert!(
            harness.state().status.contains("디컴파일"),
            "{}",
            harness.state().status
        );
        harness.state_mut().active = Some(0);

        harness.state_mut().docs[0].buffer.move_to(0, false);
        let line = {
            let buffer = &mut harness.state_mut().docs[0].buffer;
            let text = buffer.rope().to_string();
            let line = text.lines().position(|l| l.contains("// 멈춤")).unwrap();
            let start = buffer.line_start(line);
            buffer.move_to(start, false);
            line
        };
        harness.key_press(Key::F9);
        harness.run_ok();
        harness.key_press(Key::F5);
        harness.run_ok();
        harness.get_by_label("Java: 현재 파일(main)");
        harness.key_press(Key::Enter);
        wait_debugger(&mut harness, "멈춤", |h| {
            h.query_by_label("total = 42").is_some()
        });
        assert_eq!(
            harness.state().debugger.location(),
            Some((path.as_path(), line))
        );

        // 들어가기(F11): JDK의 클래스다. 그 소스를 읽기 전용으로 열고 멈춘 줄을 보인다.
        harness.key_press(Key::F11);
        wait_debugger(&mut harness, "JDK 소스", |h| {
            h.state()
                .debugger
                .location()
                .is_some_and(|(path, _)| path.ends_with("Integer.java"))
        });
        for _ in 0..40 {
            harness.run_ok();
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let app = harness.state();
        let doc = &app.docs[app.active.unwrap()];
        let (stopped, at) = app.debugger.location().unwrap();
        assert_eq!(doc.path, stopped);
        let shown = doc.buffer.rope().line(at).to_string();
        assert!(shown.contains("IntegerCache"), "멈춘 줄: {shown:?}");
        assert!(app.debugger.is_stored(&doc.path), "읽기 전용");
        assert!(doc.lsp.problems.is_empty(), "{:?}", doc.lsp.problems.len());
        assert!(app.status.starts_with("멈춤"), "{}", app.status);
        let opened = |name: &str| app.docs.iter().filter(|d| d.path.ends_with(name)).count();
        assert_eq!(opened("Integer.java"), 1, "정의로 연 것과 같은 파일");

        // 나오기(Shift+F11) → 계속(F5).
        harness.key_press_modifiers(Modifiers::SHIFT, Key::F11);
        wait_debugger(&mut harness, "나오기", |h| {
            h.state()
                .debugger
                .location()
                .is_some_and(|(at, _)| at == path)
        });
        wait_debugger(&mut harness, "돌려준 값", |h| {
            h.query_by_label_contains("→ valueOf()").is_some()
        });
        harness.key_press(Key::F5);
        wait_debugger(&mut harness, "끝", |h| !h.state().debugger.is_active());
        let console = harness.state().debugger.console();
        for text in ["합계 42\n", "오류 출력\n"] {
            assert!(console.contains(text), "{text:?} 없음\n{console}");
        }
        assert!(!console.contains("[오류]"), "{console}");

        // 실행의 "디버그 5005"처럼 따로 띄운 JVM에 붙는다(붙기를 기다리며 멈춰 있다).
        let mut jvm = std::process::Command::new(java)
            .arg("-agentlib:jdwp=transport=dt_socket,server=y,suspend=y,address=127.0.0.1:5005")
            .args(["-cp", "bin", "demo.Main"])
            .current_dir(&project)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut listening = String::new();
        let mut stdout = std::io::BufReader::new(jvm.stdout.take().unwrap());
        std::io::BufRead::read_line(&mut stdout, &mut listening).unwrap();
        assert!(listening.contains("5005"), "{listening}");
        let index = harness
            .state()
            .docs
            .iter()
            .position(|d| d.path == path)
            .unwrap();
        harness.state_mut().active = Some(index);
        harness.run_ok();
        harness.key_press(Key::F5);
        harness.run_ok();
        harness.get_by_label_contains("Java: 5005 포트에 붙기");
        harness.key_press(Key::ArrowDown);
        harness.run_ok();
        harness.key_press(Key::Enter);
        wait_debugger(&mut harness, "붙어서 멈춤", |h| {
            h.query_by_label("total = 42").is_some()
        });
        harness.key_press(Key::F5);
        wait_debugger(&mut harness, "붙은 것의 끝", |h| {
            !h.state().debugger.is_active()
        });
        assert!(jvm.wait().unwrap().success());
        drop(harness);
        remove_project(&dir);
        let workspaces = fs::read_dir(servers.join(".workspaces/jdtls"));
        for entry in workspaces.into_iter().flatten().flatten() {
            if entry.file_name().to_string_lossy().starts_with(&name) {
                remove_project(&entry.path());
            }
        }
    }

    #[test]
    fn 빌드가_실패하면_디버그를_시작하지_않고_출력을_보인다() {
        let dir = std::env::temp_dir().join(format!("ferrite-debug-build-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".ferrite")).unwrap();
        let file = dir.join("main.py");
        fs::write(&file, "print(1)\n").unwrap();
        let build = if cfg!(windows) {
            "echo 빌드-출력& exit 3"
        } else {
            "echo 빌드-출력; exit 3"
        };
        fs::write(
            dir.join(ferrite_core::debug_config::CUSTOM_FILE),
            format!(
                "[[debug]]\nname = \"빌드 실패\"\nadapter = \"debugpy\"\nbuild = '{build}'\narguments = {{ program = \"${{file}}\" }}\n"
            ),
        )
        .unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(file.clone())));
        harness.run_ok();
        harness.key_press(Key::F5);
        harness.run_ok();
        harness.get_by_label("사용자 구성");
        harness.key_press(Key::Enter);
        // debugpy를 찾을 Python이 없으면(빌드 전에 알림) 이 시험의 대상이 아니다.
        if harness.state().status.contains("없습니다") {
            assert!(
                std::env::var_os("CI").is_none(),
                "{}",
                harness.state().status
            );
            return;
        }
        wait_debugger(&mut harness, "빌드 실패", |h| {
            !h.state().debugger.is_active() && h.state().status.contains("빌드에 실패")
        });
        let console = harness.state().debugger.console().to_owned();
        assert!(console.contains("[빌드: "), "{console}");
        assert!(
            console.contains("빌드-출력"),
            "빌드 출력(한글)을 보인다: {console}"
        );
        assert!(console.contains("[빌드 실패"), "{console}");
        drop(harness);
        remove_project(&dir);
    }

    /// 글자 칸(비밀번호 칸 포함)에 포커스를 주고 적는다.
    fn type_into(harness: &mut Harness<'_, FerriteApp>, label: &str, text: &str) {
        use egui::accesskit::Role;
        let role = if harness
            .query_by_role_and_label(Role::PasswordInput, label)
            .is_some()
        {
            Role::PasswordInput
        } else {
            Role::TextInput
        };
        harness.get_by_role_and_label(role, label).focus();
        harness.run_ok();
        harness.get_by_role_and_label(role, label).type_text(text);
        harness.run_ok();
    }

    #[test]
    fn db_연결을_추가하고_시험하고_비밀번호는_키체인에_둔다() {
        use egui::accesskit::Role;
        let dir = std::env::temp_dir().join(format!("ferrite-db-ui-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 900.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        harness.get_by_label("도구").click();
        harness.run_ok();
        harness.get_by_label("DB 연결…").click();
        harness.run_ok();
        harness.get_by_label("연결이 없습니다. [새 연결]로 추가하세요.");

        // SQLite 연결: 이름·파일을 적고 저장한 뒤 시험한다.
        harness
            .get_by_role_and_label(Role::Button, "SQLite")
            .click();
        harness.run_ok();
        type_into(&mut harness, "이름", "로컬 파일");
        harness.run_ok();
        let file = dir.join("시험.db");
        type_into(&mut harness, "파일", &file.to_string_lossy());
        harness.run_ok();
        harness.get_by_label("저장").click();
        harness.run_ok();
        assert_eq!(harness.state().db.connections().len(), 1);
        harness.get_by_label("로컬 파일");
        harness.get_by_label("연결 시험").click();
        wait_debugger(&mut harness, "SQLite 연결 시험", |h| {
            h.query_by_label_contains("연결됨: SQLite").is_some()
        });

        // PostgreSQL 연결: 빠진 값을 알리고, 비밀번호는 목록이 아니라 키체인에 둔다.
        harness
            .get_by_role_and_label(Role::Button, "PostgreSQL")
            .click();
        harness.run_ok();
        harness.get_by_label("저장").click();
        harness.run_ok();
        harness.get_by_label_contains("이름을 적으세요");
        type_into(&mut harness, "이름", "운영");
        type_into(&mut harness, "사용자", "egov");
        type_into(&mut harness, "비밀번호", "비밀!");
        harness.run_ok();
        harness.get_by_label("저장").click();
        harness.run_ok();
        let app = harness.state();
        let pg = app
            .db
            .connections()
            .iter()
            .find(|c| c.name == "운영")
            .unwrap();
        assert_eq!(pg.port, 5432);
        assert_eq!(app.db.password(&pg.id).unwrap().as_deref(), Some("비밀!"));

        // Oracle 연결: 드라이버 jar가 없으면 알리고, 프로젝트의 WEB-INF/lib에서 찾은 jar를 넣는다.
        // 시험은 받을 곳이 없어 [받기]가 꺼져 있다.
        harness
            .get_by_role_and_label(Role::Button, "Oracle")
            .click();
        harness.run_ok();
        type_into(&mut harness, "이름", "오라클");
        type_into(&mut harness, "서비스 이름", "XE");
        type_into(&mut harness, "사용자", "egov");
        harness.get_by_label("저장").click();
        harness.run_ok();
        harness.get_by_label_contains("드라이버 jar를 고르세요");
        assert!(
            harness
                .get_by_label_contains("받기(")
                .accesskit_node()
                .is_disabled()
        );
        harness.get_by_label("취소").click();
        harness.run_ok();
        let lib = dir.join("src/main/webapp/WEB-INF/lib");
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join("ojdbc6.jar"), b"").unwrap();
        harness.get_by_label("도구").click();
        harness.run_ok();
        harness.get_by_label("DB 연결…").click();
        harness.run_ok();
        harness
            .get_by_role_and_label(Role::Button, "Oracle")
            .click();
        harness.run_ok();
        type_into(&mut harness, "이름", "오라클");
        type_into(&mut harness, "서비스 이름", "XE");
        type_into(&mut harness, "사용자", "egov");
        harness.get_by_label("ojdbc6.jar");
        harness.get_by_label("추가").click();
        harness.run_ok();
        harness.get_by_label("빼기");
        harness.get_by_label("저장").click();
        harness.run_ok();
        let oracle = harness
            .state()
            .db
            .connections()
            .iter()
            .find(|c| c.name == "오라클")
            .cloned()
            .unwrap();
        // 앱은 프로젝트 경로를 실제 경로로 연다(macOS 임시 폴더 `/var` → `/private/var`).
        assert_eq!(oracle.drivers, [real_path(&lib.join("ojdbc6.jar"))]);
        assert_eq!(oracle.jdbc_url(), "jdbc:oracle:thin:@//localhost:1521/XE");
        drop(harness);
        remove_project(&dir);
    }

    /// SQL 콘솔이 `done`이 될 때까지 그린다. 늦으면 콘솔 기록과 함께 실패한다.
    fn wait_sql(
        harness: &mut Harness<'_, FerriteApp>,
        what: &str,
        done: impl Fn(&Harness<'_, FerriteApp>) -> bool,
    ) {
        let started = std::time::Instant::now();
        while started.elapsed() < std::time::Duration::from_secs(60) {
            harness.run_ok();
            if done(harness) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        panic!(
            "{what} 시간 초과. 기록:\n{}",
            harness.state().sql.describe()
        );
    }

    /// SQL을 콘솔에 넣고 모두 골라 Ctrl+Enter로 실행한다.
    fn run_sql(harness: &mut Harness<'_, FerriteApp>, sql: &str) {
        use egui::accesskit::Role;
        harness.state_mut().sql.text = sql.to_owned();
        harness.run_ok();
        harness.get_by_role(Role::MultilineTextInput).focus();
        harness.run_ok();
        harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
        harness.run_ok();
        harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Enter);
        harness.run_ok();
    }

    #[test]
    fn 스키마_브라우저로_표와_열을_보고_콘솔에서_조회한다() {
        use egui::accesskit::Role;
        let dir = std::env::temp_dir().join(format!("ferrite-schema-ui-{}", std::process::id()));
        let mut harness = sql_console_harness(&dir);
        run_sql(
            &mut harness,
            "CREATE TABLE 주문 (번호 INTEGER PRIMARY KEY, 메모 TEXT);\nCREATE TABLE item (id INTEGER, price REAL);\nCREATE VIEW v_item AS SELECT id FROM item;\nINSERT INTO 주문 VALUES (1, '첫'), (2, '둘')",
        );
        wait_sql(&mut harness, "표 만들기", |h| {
            h.query_by_label_contains("— 2행 바뀜").is_some()
        });

        harness.get_by_label("도구").click();
        harness.run_ok();
        harness.get_by_label("스키마 브라우저").click();
        harness.run_ok();
        assert!(dock::is_shown(&harness.state().layout, Pane::Schema));
        harness
            .get_by_role_and_label(Role::ComboBox, "연결")
            .click();
        harness.run_ok();
        // 연결 창 목록의 "로컬"은 글자이고, 고르기 목록의 것은 버튼이다.
        harness.get_by_role_and_label(Role::Button, "로컬").click();
        wait_sql(&mut harness, "스키마 읽기", |h| {
            h.query_by_label_contains("표 2개 · 뷰 1개").is_some()
        });

        // 열 이름으로 찾으면 그 표만 펼쳐 보인다.
        type_into(&mut harness, "찾기", "price");
        harness.run_ok();
        harness.get_by_label_contains("찾은 것 1개");
        harness.get_by_label("price");
        assert!(harness.query_by_label("주문").is_none());

        // 표를 펼쳐 SQL 콘솔에서 조회한다(한글 이름은 따옴표로 감싼다).
        harness
            .get_by_role_and_label(Role::TextInput, "찾기")
            .focus();
        harness.run_ok();
        harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
        harness.run_ok();
        harness
            .get_by_role_and_label(Role::TextInput, "찾기")
            .type_text("주문");
        harness.run_ok();
        harness.get_by_label("주문").click();
        harness.run_ok();
        harness.get_by_label("메모");
        harness.get_by_label("SQL 콘솔에서 조회").click();
        wait_sql(&mut harness, "조회", |h| {
            h.query_by_label("SELECT * FROM \"주문\" — 2행 받음")
                .is_some()
        });
        assert_eq!(harness.state().sql.text, "SELECT * FROM \"주문\"");
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 매퍼_sql의_표를_자동_완성하고_스키마에_없는_표와_열을_알린다() {
        use egui::accesskit::Role;
        let dir = std::env::temp_dir().join(format!("ferrite-mapper-db-{}", std::process::id()));
        let mut harness = sql_console_harness(&dir);
        run_sql(
            &mut harness,
            "CREATE TABLE emp (emp_id INTEGER PRIMARY KEY, emp_nm TEXT)",
        );
        wait_sql(&mut harness, "표 만들기", |h| {
            h.query_by_label_contains("CREATE TABLE emp").is_some()
        });
        harness.get_by_label("도구").click();
        harness.run_ok();
        harness.get_by_label("스키마 브라우저").click();
        harness.run_ok();
        harness
            .get_by_role_and_label(Role::ComboBox, "연결")
            .click();
        harness.run_ok();
        harness.get_by_role_and_label(Role::Button, "로컬").click();
        wait_sql(&mut harness, "스키마 읽기", |h| {
            h.query_by_label_contains("표 1개 · 뷰 0개").is_some()
        });

        // 매퍼를 열면 스키마에 없는 표를 알린다(별칭이 없는 표를 가리키면 열은 보지 않는다).
        let mapper = dir.join("EmpMapper.xml");
        let text = "<mapper namespace=\"egov.Emp\">\n  <select id=\"list\">SELECT e.emp_nm, e.nope FROM em e, missing m</select>\n</mapper>\n";
        fs::write(&mapper, text).unwrap();
        harness.state_mut().open_file(mapper);
        harness.run_ok();
        let messages = |h: &Harness<'_, FerriteApp>| -> Vec<String> {
            let app = h.state();
            app.docs[app.active.unwrap()]
                .lsp
                .problems
                .iter()
                .map(|p| p.message.clone())
                .collect()
        };
        assert_eq!(
            messages(&harness),
            [
                "표 em이(가) 연결 '로컬'의 스키마에 없습니다",
                "표 missing이(가) 연결 '로컬'의 스키마에 없습니다"
            ]
        );

        // FROM 뒤에서 자동 완성하면 스키마의 표가 나온다(언어 서버 없이). 고치면 다시 맞춰 본다.
        let pos = text.find("FROM em").unwrap() + "FROM em".len();
        {
            let app = harness.state_mut();
            let i = app.active.unwrap();
            app.docs[i].buffer.move_to(pos, false);
            app.lsp_request(LspRequest::Completion(None), pos);
        }
        harness.run_ok();
        let selected = harness
            .state()
            .completion
            .as_ref()
            .and_then(|p| p.selected())
            .map(|c| (c.label.clone(), c.detail.clone()));
        assert_eq!(selected, Some(("emp".into(), "표 · 열 2개".into())));
        harness.state_mut().accept_completion();
        harness.run_ok();
        let app = harness.state();
        assert!(
            app.docs[app.active.unwrap()]
                .buffer
                .text()
                .contains("FROM emp e, missing m")
        );
        assert_eq!(
            messages(&harness),
            [
                "열 nope이(가) 표 emp에 없습니다",
                "표 missing이(가) 연결 '로컬'의 스키마에 없습니다"
            ]
        );
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 노트북을_셀로_보고_고쳐_저장하면_그_셀만_바뀐다() {
        use egui::accesskit::Role;
        // nbformat(Jupyter)이 쓴 모양으로 만든 노트북과, 둘째 셀만 고친 기대 결과.
        const SAMPLE: &str = include_str!("../../ferrite-notebook/tests/fixtures/sample.ipynb");
        const EDITED: &str =
            include_str!("../../ferrite-notebook/tests/fixtures/sample_edited.ipynb");
        let dir = std::env::temp_dir().join(format!("ferrite-notebook-ui-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("분석.ipynb");
        fs::write(&path, SAMPLE).unwrap();
        let root = dir.clone();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 1400.0))
            .build_eframe(move |cc| FerriteApp::new(cc, Some(root.clone())));
        harness.run_ok();
        harness.state_mut().open_file(path.clone());
        harness.run_ok();

        // 셀과 저장된 출력: 글, 실행 번호, 오류(색 코드를 뺀 추적), 원본 셀.
        harness.get_by_label("JSON 보기");
        harness.get_by_label("코드 [1]");
        harness.get_by_label("안녕\n둘째 줄");
        harness.get_by_label("'결과'");
        harness.get_by_label_contains("ZeroDivisionError: division by zero");
        assert_eq!(
            harness.query_all_by_role(Role::MultilineTextInput).count(),
            5
        );

        // 둘째 셀(코드)의 글을 바꾸고 저장하면 그 셀만 달라진다(나머지는 바이트까지 그대로).
        let cell = harness
            .query_all_by_role(Role::MultilineTextInput)
            .nth(1)
            .unwrap();
        cell.focus();
        harness.run_ok();
        harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
        harness.run_ok();
        harness
            .query_all_by_role(Role::MultilineTextInput)
            .nth(1)
            .unwrap()
            .type_text("print('바뀜')");
        harness.key_press(egui::Key::Enter);
        harness.run_ok();
        let index = harness.state().active.unwrap();
        assert!(harness.state().docs[index].is_dirty());
        assert!(harness.state_mut().save(index));
        assert_eq!(fs::read_to_string(&path).unwrap(), EDITED);

        // 셀을 더하고 JSON 보기로 바꾸면 에디터가 노트북 글을 보인다.
        harness.get_by_label("+ 마크다운 셀").click();
        harness.run_ok();
        assert_eq!(
            harness.query_all_by_role(Role::MultilineTextInput).count(),
            6
        );
        harness.get_by_label("JSON 보기").click();
        harness.run_ok();
        harness.get_by_label("노트북 보기");
        let text = harness.state().docs[index].buffer.text();
        let notebook = ferrite_notebook::Notebook::parse(&text).unwrap();
        assert_eq!(notebook.len(), 6);
        assert_eq!(notebook.kind(2), ferrite_notebook::CellKind::Markdown);
        drop(harness);
        remove_project(&dir);
    }

    /// PATH의 Python으로 `modules`를 가져올 수 있는지. 없으면 건너뛰되 CI에서는 실패시킨다.
    fn python_has(modules: &str) -> bool {
        let python = if cfg!(windows) { "python" } else { "python3" };
        let found = std::process::Command::new(python)
            .args(["-c", &format!("import {modules}")])
            .output()
            .is_ok_and(|o| o.status.success());
        if !found {
            assert!(
                std::env::var_os("CI").is_none(),
                "CI에는 {modules}이(가) 설치되어 있어야 합니다"
            );
            eprintln!("{modules}이(가) 없어 건너뜁니다");
        }
        found
    }

    fn ipykernel_available() -> bool {
        python_has("ipykernel, jupyter_client")
    }

    /// `done`이 될 때까지 프레임을 돌린다(최대 120초, 커널을 처음 띄울 때 느리다).
    fn wait_until(
        harness: &mut Harness<'_, FerriteApp>,
        what: &str,
        mut done: impl FnMut(&mut Harness<'_, FerriteApp>) -> bool,
    ) {
        let started = std::time::Instant::now();
        while !done(harness) {
            if started.elapsed() >= std::time::Duration::from_secs(120) {
                let stderr: Vec<String> = harness
                    .state()
                    .docs
                    .iter()
                    .filter_map(|d| d.notebook.as_ref())
                    .flat_map(|n| n.kernel_stderr())
                    .collect();
                panic!(
                    "{what} 시간 초과. 상태: {}\n{}",
                    harness.state().status,
                    slow_python_report("커널", &stderr)
                );
            }
            harness.run_ok();
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        harness.run_ok();
    }

    /// 경로마다 정한 본문을 돌려주는 로컬 HTTP 서버. 주소(`http://127.0.0.1:포트`)를 돌려준다.
    fn http_server(routes: Vec<(&'static str, String)>) -> String {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(&stream);
                let mut request = String::new();
                let _ = reader.read_line(&mut request);
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) <= 2 {
                        break;
                    }
                }
                let path = request.split_whitespace().nth(1).unwrap_or("/");
                let (status, body) = routes
                    .iter()
                    .find(|(p, _)| *p == path)
                    .map_or(("404 Not Found", ""), |(_, b)| ("200 OK", b.as_str()));
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        address
    }

    #[test]
    fn 업데이트_확인은_새_판과_최신_판과_오류를_알린다() {
        let platform = ferrite_update::platform();
        // MSI는 Ferrite가 직접 바꾸지 않으므로 내려받기 페이지만 보인다.
        let newer = format!(
            r#"{{"version": "99.0.0", "notes": "고친 것들", "platforms": {{"{platform}": {{
                "url": "https://example.invalid/Ferrite.msi", "signature": "c2ln", "format": "msi"}}}}}}"#
        );
        let same = format!(r#"{{"version": "{}"}}"#, env!("CARGO_PKG_VERSION"));
        let base = http_server(vec![("/newer.json", newer), ("/same.json", same)]);
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, None));
        harness.run_ok();
        harness.get_by_label("파일");

        let ctx = harness.ctx.clone();
        harness
            .state_mut()
            .updater
            .check(&format!("{base}/newer.json"), true, &ctx);
        wait_until(&mut harness, "새 판 알림", |h| {
            h.query_by_label_contains("새 판 99.0.0이 있습니다")
                .is_some()
        });
        harness.get_by_label("고친 것들");
        harness.get_by_label("내려받기 페이지 열기");
        harness.get_by_label("새 판 99.0.0"); // 상태 표시줄

        harness
            .state_mut()
            .updater
            .check(&format!("{base}/same.json"), true, &ctx);
        wait_until(&mut harness, "최신 판", |h| {
            h.query_by_label_contains("최신 판입니다").is_some()
        });
        assert!(harness.query_by_label("새 판 99.0.0").is_none());

        harness
            .state_mut()
            .updater
            .check(&format!("{base}/none.json"), true, &ctx);
        wait_until(&mut harness, "오류", |h| {
            h.query_by_label_contains("404").is_some()
        });
    }

    /// 예제 플러그인을 wasm32로 빌드해 `root/text-stats/`에 둔다. wasm32 타깃이 없으면 로컬에서는
    /// false(건너뜀)이고 CI에서는 실패한다.
    fn install_example_plugin(root: &Path) -> bool {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins/text-stats");
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        // 바깥 cargo test가 작업 공간 target을 잠그고 있으므로 예제 폴더의 target에 빌드한다.
        let built = std::process::Command::new(cargo)
            .args([
                "build",
                "--release",
                "--target",
                "wasm32-unknown-unknown",
                "--target-dir",
            ])
            .arg(src.join("target"))
            .arg("--manifest-path")
            .arg(src.join("Cargo.toml"))
            .status()
            .is_ok_and(|s| s.success());
        if !built {
            assert!(
                std::env::var_os("CI").is_none(),
                "CI에서는 예제 플러그인을 빌드해야 한다"
            );
            eprintln!("wasm32-unknown-unknown 타깃이 없어 건너뜀");
            return false;
        }
        let dir = root.join("text-stats");
        fs::create_dir_all(&dir).unwrap();
        fs::copy(src.join("plugin.toml"), dir.join("plugin.toml")).unwrap();
        fs::copy(
            src.join("target/wasm32-unknown-unknown/release/text_stats.wasm"),
            dir.join("text_stats.wasm"),
        )
        .unwrap();
        true
    }

    #[test]
    fn 예제_플러그인의_명령과_패널을_쓴다() {
        use egui::accesskit::Role;
        let dir = std::env::temp_dir().join(format!("ferrite-plugin-app-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (project, plugins) = (dir.join("project"), dir.join("plugins"));
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("a.txt"), "hello world\nhello").unwrap();
        if !install_example_plugin(&plugins) {
            return;
        }
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| {
                let mut app = FerriteApp::new(cc, Some(project.clone()));
                app.plugins = crate::plugin_ui::Plugins::load(Some(plugins.clone()));
                app
            });
        assert_eq!(harness.state().plugins.name(0), "문서 통계");
        harness.get_by_label("a.txt").click();
        harness.run();
        harness.state_mut().docs[0]
            .buffer
            .set_selection(Selection { anchor: 0, head: 5 });
        let menu = |h: &mut Harness<'_, FerriteApp>, item: &str| {
            h.get_by_label("플러그인").click();
            h.run();
            h.get_by_label("문서 통계").click();
            h.run();
            h.get_by_label(item).click();
            h.run();
        };

        // 명령: 선택 영역 바꾸기와 상태 표시줄 알림
        menu(&mut harness, "선택 영역을 대문자로");
        assert_eq!(harness.state().docs[0].buffer.text(), "HELLO world\nhello");
        menu(&mut harness, "글자 수 알리기");
        assert_eq!(harness.state().status, "문서 통계: 줄 2 · 낱말 3 · 글자 17");

        // 패널: 플러그인 창에 그리고, 입력과 버튼을 플러그인에 보낸다
        menu(&mut harness, "문서 통계 창");
        harness.get_by_label("줄 2 · 낱말 3 · 글자 17");
        let input = harness.get_by_role(Role::TextInput);
        input.focus();
        input.type_text("hello");
        harness.run();
        harness.get_by_label("'hello': 1곳");
        harness.state_mut().docs[0].buffer.set_selection(Selection {
            anchor: 6,
            head: 11,
        });
        harness.get_by_label("선택 영역을 대문자로").click();
        harness.run();
        assert_eq!(harness.state().docs[0].buffer.text(), "HELLO WORLD\nhello");
        // 문서가 바뀌면 패널을 다시 그린다(찾을 글은 플러그인에 남는다)
        harness.get_by_label("'hello': 1곳");
        remove_project(&dir);
    }

    #[test]
    fn 언어_확장으로_강조하고_주석_기호를_쓴다() {
        let dir = std::env::temp_dir().join(format!("ferrite-lang-ext-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (project, plugins) = (dir.join("project"), dir.join("plugins"));
        let ext = plugins.join("foo-lang");
        fs::create_dir_all(ext.join("syntaxes")).unwrap();
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("a.foo"), "foo (bar)\n").unwrap();
        fs::write(
            ext.join("package.json"),
            r#"{"contributes": {
                "languages": [{"id": "foo", "aliases": ["Foo 언어"], "extensions": [".foo"],
                               "configuration": "./language-configuration.json"}],
                "grammars": [{"language": "foo", "scopeName": "source.foo",
                              "path": "./syntaxes/foo.tmLanguage.json"}]}}"#,
        )
        .unwrap();
        fs::write(
            ext.join("language-configuration.json"),
            "{ // 주석\n \"comments\": { \"lineComment\": \"#\" }, \"brackets\": [[\"(\", \")\"],] }",
        )
        .unwrap();
        fs::write(
            ext.join("syntaxes/foo.tmLanguage.json"),
            r#"{"scopeName": "source.foo", "patterns": [{"match": "\\bfoo\\b", "name": "keyword.foo"}]}"#,
        )
        .unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| {
                let mut app = FerriteApp::new(cc, Some(project.clone()));
                app.plugins = crate::plugin_ui::Plugins::load(Some(plugins.clone()));
                app
            });
        harness.get_by_label("a.foo").click();
        harness.run();
        harness.get_by_label("Foo 언어"); // 상태 표시줄
        let doc = &mut harness.state_mut().docs[0];
        let rope = doc.buffer.rope().clone();
        let lines = doc.textmate.as_mut().unwrap().highlight_lines(&rope, 0..1);
        assert_eq!(lines[0], [(0..3, ferrite_core::syntax::Highlight::Keyword)]);

        // 줄 주석은 언어 설정의 기호로
        let editor = harness.get_by_role(egui::accesskit::Role::MultilineTextInput);
        editor.focus();
        harness.run();
        harness.key_press_modifiers(Modifiers::COMMAND, Key::Slash);
        harness.run();
        assert_eq!(harness.state().docs[0].buffer.text(), "# foo (bar)\n");

        // 확장을 지우고 다시 읽으면 일반 텍스트로 돌아간다
        fs::remove_dir_all(&ext).unwrap();
        harness
            .state_mut()
            .on_plugin_menu(crate::plugin_ui::MenuChoice::Reload);
        harness.run();
        assert!(harness.state().docs[0].textmate.is_none());
        harness.get_by_label("일반 텍스트");
        remove_project(&dir);
    }

    #[test]
    fn 커널의_dataframe을_그리드로_보고_정렬한다() {
        use egui::accesskit::Role;
        if !python_has("ipykernel, jupyter_client, pandas") {
            return;
        }
        let dir = std::env::temp_dir().join(format!("ferrite-frame-ui-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("표.ipynb");
        let mut notebook = ferrite_notebook::Notebook::parse(
            r#"{"cells": [], "metadata": {}, "nbformat": 4, "nbformat_minor": 5}"#,
        )
        .unwrap();
        notebook.insert(0, ferrite_notebook::CellKind::Code);
        notebook.set_source(
            0,
            "import pandas as pd\ndf = pd.DataFrame({'이름': [f'사람{i}' for i in range(500)], 'n': range(500)})",
        );
        fs::write(&path, notebook.to_json()).unwrap();
        let root = dir.clone();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 1000.0))
            .build_eframe(move |cc| FerriteApp::new(cc, Some(root.clone())));
        harness.run_ok();
        harness.state_mut().open_file(path.clone());
        harness.run_ok();

        harness.get_by_label("DataFrame 보기").click();
        harness.run_ok();
        harness.get_by_label("커널이 꺼져 있습니다. 셀을 실행하면 DataFrame을 볼 수 있습니다");
        harness.get_by_label("모두 실행").click();
        wait_until(&mut harness, "셀 실행", |h| {
            h.query_by_label("코드 [1]").is_some()
        });

        // 실행이 끝나면 목록을 다시 묻는다. 답이 올 때까지 목록을 열어 본다.
        wait_until(&mut harness, "DataFrame 목록", |h| {
            h.get_by_role_and_label(Role::ComboBox, "DataFrame").click();
            h.run_ok();
            let found = h.query_by_label("df · 500행 × 2열").is_some();
            if found {
                h.get_by_label("df · 500행 × 2열").click();
            } else {
                h.key_press(egui::Key::Escape);
            }
            found
        });
        wait_until(&mut harness, "첫 페이지", |h| {
            h.query_by_label("사람0").is_some()
        });
        harness.get_by_label("500행 × 2열");

        // 머리글을 누르면 오름차순, 한 번 더 누르면 내림차순으로 커널에서 정렬한다.
        harness.get_by_label("n").click();
        harness.run_ok();
        harness.get_by_label("n ▲").click();
        wait_until(&mut harness, "내림차순 정렬", |h| {
            h.query_by_label("사람499").is_some()
        });
        assert!(
            harness.query_by_label("사람0").is_none(),
            "맨 위는 큰 수부터"
        );
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 노트북_셀을_커널로_실행해_출력을_노트북에_쓴다() {
        use egui::accesskit::Role;
        if !ipykernel_available() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("ferrite-notebook-run-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("실행.ipynb");
        let mut notebook = ferrite_notebook::Notebook::parse(
            r#"{"cells": [], "metadata": {}, "nbformat": 4, "nbformat_minor": 5}"#,
        )
        .unwrap();
        for (i, source) in ["print('커널')\n6*7", "1/0", "print('안 돈다')"]
            .iter()
            .enumerate()
        {
            notebook.insert(i, ferrite_notebook::CellKind::Code);
            notebook.set_source(i, source);
        }
        fs::write(&path, notebook.to_json()).unwrap();
        let root = dir.clone();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 1000.0))
            .build_eframe(move |cc| FerriteApp::new(cc, Some(root.clone())));
        harness.run_ok();
        harness.state_mut().open_file(path.clone());
        harness.run_ok();
        harness.get_by_label("커널: 꺼짐(실행하면 띄웁니다)");

        // 모두 실행: 둘째 셀의 오류에서 멈추고 셋째 셀은 돌지 않는다.
        harness.get_by_label("모두 실행").click();
        let index = harness.state().active.unwrap();
        let parsed = |harness: &Harness<'_, FerriteApp>| {
            ferrite_notebook::Notebook::parse(&harness.state().docs[index].buffer.text()).unwrap()
        };
        wait_until(&mut harness, "모두 실행", |h| {
            h.query_by_label("코드 [2]").is_some()
        });
        harness.get_by_label("코드 [1]");
        harness.get_by_label("코드 [ ]");
        harness.get_by_label("커널: Python 3 (ipykernel)");
        harness.get_by_label("커널");
        harness.get_by_label("42");
        harness.get_by_label_contains("ZeroDivisionError: division by zero");
        let ran = parsed(&harness);
        assert_eq!(
            ran.outputs(0),
            [
                ferrite_notebook::Output::Stream {
                    name: "stdout".into(),
                    text: "커널\n".into()
                },
                ferrite_notebook::Output::Data {
                    data: vec![("text/plain".into(), "42".into())],
                    execution_count: Some(1)
                }
            ]
        );
        assert!(ran.outputs(2).is_empty(), "오류 뒤의 셀은 돌지 않는다");
        assert!(harness.state().docs[index].is_dirty());

        // 첫 셀에서 Shift+Enter: 그 셀을 다시 실행하고 다음 셀로 간다.
        harness
            .query_all_by_role(Role::MultilineTextInput)
            .next()
            .unwrap()
            .focus();
        harness.run_ok();
        harness.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::Enter);
        let started = std::time::Instant::now();
        while harness.query_by_label("코드 [3]").is_none() {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(60),
                "Shift+Enter로 실행되지 않았습니다"
            );
            harness.run_ok();
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert_eq!(
            parsed(&harness).source(0),
            "print('커널')\n6*7",
            "줄바꿈이 들어가지 않는다"
        );
        assert!(harness.state_mut().save(index));
        let saved = ferrite_notebook::Notebook::parse(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved.execution_count(0), Some(3));

        // 커널을 다시 시작하면 새 커널이라 실행 번호가 1부터 다시 센다.
        harness.get_by_label("커널 다시 시작").click();
        harness.run_ok();
        harness.get_by_label("커널: 띄우는 중");
        harness.get_by_label("▶ 실행").click();
        let started = std::time::Instant::now();
        while parsed(&harness).execution_count(1) != Some(1) {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(120),
                "다시 시작한 커널로 실행되지 않았습니다"
            );
            harness.run_ok();
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        drop(harness);
        remove_project(&dir);
    }

    /// SQLite 연결을 추가하고 연결 창의 [SQL 콘솔]로 SQL 창을 열어 붙인다.
    fn sql_console_harness(dir: &std::path::Path) -> Harness<'static, FerriteApp> {
        use egui::accesskit::Role;
        let _ = fs::remove_dir_all(dir);
        fs::create_dir_all(dir).unwrap();
        let root = dir.to_path_buf();
        // 도구 창이 에디터 아래 30%에 붙으므로 결과 행이 보이도록 높게 띄운다. 한 프레임을 1/60초로 해
        // 두 번 누르기가 egui의 더블 클릭 간격(0.3초) 안에 들어가게 한다(기본은 프레임마다 0.25초).
        let mut harness = harness_builder()
            .with_size(egui::vec2(1400.0, 1300.0))
            .with_step_dt(1.0 / 60.0)
            .build_eframe(move |cc| FerriteApp::new(cc, Some(root.clone())));
        harness.run_ok();
        harness.get_by_label("도구").click();
        harness.run_ok();
        harness.get_by_label("DB 연결…").click();
        harness.run_ok();
        harness
            .get_by_role_and_label(Role::Button, "SQLite")
            .click();
        harness.run_ok();
        type_into(&mut harness, "이름", "로컬");
        type_into(&mut harness, "파일", &dir.join("콘솔.db").to_string_lossy());
        harness.get_by_label("저장").click();
        harness.run_ok();

        // 연결 창의 [SQL 콘솔]이 SQL 창을 열고 그 연결로 붙는다.
        harness.get_by_label("SQL 콘솔").click();
        wait_sql(&mut harness, "연결", |h| {
            h.query_by_label_contains("SQLite 3").is_some()
        });
        assert!(dock::is_shown(&harness.state().layout, Pane::Sql));
        harness
    }

    #[test]
    fn sql_콘솔에서_실행하고_롤백하고_csv로_내보낸다() {
        use egui::accesskit::Role;
        let dir = std::env::temp_dir().join(format!("ferrite-sql-ui-{}", std::process::id()));
        let mut harness = sql_console_harness(&dir);

        // 고른 글의 세 문장을 차례로 실행하고 마지막 조회를 그리드에 보인다.
        run_sql(
            &mut harness,
            "CREATE TABLE t (a INTEGER, b TEXT);\nINSERT INTO t VALUES (1, '가나'), (2, NULL);\nSELECT a, b FROM t ORDER BY a",
        );
        wait_sql(&mut harness, "조회", |h| {
            h.query_by_label_contains("ORDER BY a — 2행 받음").is_some()
        });
        harness.get_by_label_contains("INSERT INTO t VALUES");
        harness.get_by_label("가나");
        harness.get_by_label("NULL");

        // 마지막 조회를 다른 연결로 다시 실행해 CSV로 쓴다.
        let csv = dir.join("결과.csv");
        let ctx = harness.ctx.clone();
        let app = harness.state_mut();
        app.sql.start_export(csv.clone(), &app.db, &ctx);
        wait_sql(&mut harness, "CSV", |h| {
            h.query_by_label_contains("CSV로 저장했습니다").is_some()
        });
        assert_eq!(
            fs::read_to_string(&csv).unwrap(),
            "\u{feff}a,b\n1,가나\n2,\n"
        );

        // 자동 커밋을 끄고 지운 뒤 롤백하면 행이 돌아온다.
        harness.get_by_label("자동 커밋").click();
        wait_sql(&mut harness, "자동 커밋 끄기", |h| {
            h.query_by_label("트랜잭션 중").is_some()
        });
        run_sql(&mut harness, "DELETE FROM t");
        wait_sql(&mut harness, "지우기", |h| {
            h.query_by_label_contains("DELETE FROM t — 2행 바뀜")
                .is_some()
        });
        harness.get_by_label("롤백").click();
        wait_sql(&mut harness, "롤백", |h| {
            h.query_by_label("롤백했습니다").is_some()
        });
        run_sql(&mut harness, "SELECT count(*) AS n FROM t");
        wait_sql(&mut harness, "세기", |h| {
            h.query_by_label_contains("FROM t — 1행 받음").is_some()
        });
        harness.get_by_label("2");

        // 실행 계획은 종류마다 맞는 문장으로 본다(SQLite: EXPLAIN QUERY PLAN).
        harness.state_mut().sql.text = "SELECT * FROM t WHERE a = 1".into();
        harness.run_ok();
        harness.get_by_role(Role::MultilineTextInput).focus();
        harness.run_ok();
        harness.get_by_label("실행 계획").click();
        wait_sql(&mut harness, "실행 계획", |h| {
            h.query_by_label_contains("EXPLAIN QUERY PLAN SELECT")
                .is_some()
        });
        harness.get_by_label_contains("SCAN t");
        drop(harness);
        remove_project(&dir);
    }

    /// 그리드 칸을 두 번 눌러 고친다. 앞서 누른 단추와 0.3초 안이면 egui가 세 번 누르기로 세므로 먼저
    /// 시간을 흘려 보낸다.
    fn edit_cell(harness: &mut Harness<'_, FerriteApp>, label: &str) {
        harness.run_steps(20);
        harness.get_by_label(label).click();
        harness.step();
        harness.get_by_label(label).click();
        harness.run_ok();
        harness.get_by_label("새 값");
    }

    #[test]
    fn sql_콘솔_그리드에서_값을_고친다() {
        use egui::accesskit::Role;
        let dir = std::env::temp_dir().join(format!("ferrite-sql-edit-{}", std::process::id()));
        let mut harness = sql_console_harness(&dir);
        run_sql(
            &mut harness,
            "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, note TEXT);\nINSERT INTO t VALUES (1, '가나', NULL), (2, '다라', 'x');\nSELECT id, name, note FROM t ORDER BY id",
        );
        wait_sql(&mut harness, "조회", |h| {
            h.query_by_label_contains("ORDER BY id — 2행 받음")
                .is_some()
        });
        harness.get_by_label_contains("t · 칸을 두 번 눌러 고칩니다");

        // 글자 칸의 값을 모두 골라 바꾸고 Enter로 저장한다(따옴표·세미콜론도 값 그대로).
        edit_cell(&mut harness, "다라");
        harness
            .get_by_role_and_label(Role::TextInput, "새 값")
            .focus();
        harness.run_ok();
        harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
        harness.run_ok();
        harness
            .get_by_role_and_label(Role::TextInput, "새 값")
            .type_text("it's; 바뀜");
        harness.run_ok();
        harness.key_press(egui::Key::Enter);
        wait_sql(&mut harness, "이름 고치기", |h| {
            h.query_by_label("2행 값을 고쳤습니다").is_some()
        });
        harness.get_by_label("it's; 바뀜");

        // NULL 칸은 NULL을 풀고 적어 [저장]한다.
        edit_cell(&mut harness, "NULL");
        harness
            .get_by_role_and_label(Role::CheckBox, "NULL")
            .click();
        harness.run_ok();
        type_into(&mut harness, "새 값", "메모");
        harness.get_by_label("저장").click();
        wait_sql(&mut harness, "NULL 고치기", |h| {
            h.query_by_label("1행 값을 고쳤습니다").is_some()
        });

        // 트랜잭션 안에서 NULL로 고친 뒤 롤백하면, 다시 실행했을 때 앞 값이 보인다.
        harness.get_by_label("자동 커밋").click();
        wait_sql(&mut harness, "자동 커밋 끄기", |h| {
            h.query_by_label("트랜잭션 중").is_some()
        });
        edit_cell(&mut harness, "가나");
        harness
            .get_by_role_and_label(Role::CheckBox, "NULL")
            .click();
        harness.run_ok();
        harness.get_by_label("저장").click();
        wait_sql(&mut harness, "트랜잭션 안에서 고치기", |h| {
            h.query_by_label("1행 값을 고쳤습니다 (커밋해야 저장됩니다)")
                .is_some()
        });
        harness.get_by_label("롤백").click();
        wait_sql(&mut harness, "롤백", |h| {
            h.query_by_label("롤백했습니다").is_some()
        });
        run_sql(&mut harness, "SELECT id, name, note FROM t ORDER BY id");
        // 처음 실행한 같은 조회의 기록과 둘이 된다.
        wait_sql(&mut harness, "다시 조회", |h| {
            h.query_all_by_label("SELECT id, name, note FROM t ORDER BY id — 2행 받음")
                .count()
                == 2
        });
        harness.get_by_label("가나");
        harness.get_by_label("메모");
        harness.get_by_label("it's; 바뀜");

        // 기본 키가 빠진 조회는 읽기 전용이다.
        run_sql(&mut harness, "SELECT name FROM t");
        wait_sql(&mut harness, "읽기 전용", |h| {
            h.query_by_label_contains("읽기 전용").is_some()
        });
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 터미널의_오류_줄을_ctrl_클릭하면_그_줄을_연다() {
        let dir = real_path(&std::env::temp_dir())
            .join(format!("ferrite-terminal-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let write = |path: &str, text: &str| {
            let path = dir.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            path
        };
        let lines = "// line\n".repeat(60);
        // 이름이 같은 파일이 다른 패키지에도 있다.
        write("src/main/java/egov/admin/BoardServiceImpl.java", &lines);
        let service = write("src/main/java/egov/board/BoardServiceImpl.java", &lines);
        let page = write("src/main/webapp/WEB-INF/jsp/board/list.jsp", &lines);
        write("admin/tool.js", &lines);
        write("zone/tool.js", &lines);
        let tool = write("web/tool.js", &lines);
        // 스택 줄은 터미널 폭보다 길어 접힌다.
        let method = "selectBoardListWithVeryLongName".repeat(6);
        write(
            "web/error.log",
            &format!(
                "\tat egov.board.BoardServiceImpl.{method}(BoardServiceImpl.java:42) ~[classes/:na]\n\
                 An exception occurred processing [/WEB-INF/jsp/board/list.jsp] at line [31]\n\
                 tool.js:7:1 error\n\
                 missing.js:3 error\n\
                 log-done\n"
            ),
        );
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        let config = ferrite_core::run::RunConfig {
            name: "로그".into(),
            command: if cfg!(windows) {
                "type error.log"
            } else {
                "cat error.log"
            }
            .into(),
            cwd: Some("web".into()),
            env: Default::default(),
        };
        let ctx = harness.ctx.clone();
        harness.state_mut().start_run(&config, &ctx);
        wait_for_terminal(&mut harness, |text| text.contains("log-done"));

        // 그 글자가 적힌 화면 자리를 누른다.
        let click = |harness: &mut Harness<'_, FerriteApp>, word: &str, modifiers| {
            let text = terminal_text(harness);
            let (row, column) = text
                .lines()
                .enumerate()
                .find_map(|(row, line)| Some((row, line.find(word)?)))
                .unwrap_or_else(|| panic!("{word} 없음:\n{text}"));
            let font = egui::TextStyle::Monospace.resolve(&harness.ctx.global_style());
            let (width, height) = harness
                .ctx
                .fonts_mut(|f| (f.glyph_width(&font, 'M'), f.row_height(&font)));
            let rect = harness.get_by_role(egui::accesskit::Role::Terminal).rect();
            let pos =
                rect.min + egui::vec2((column as f32 + 0.5) * width, (row as f32 + 0.5) * height);
            harness.hover_at(pos);
            harness.run_ok();
            for pressed in [true, false] {
                harness.event(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers,
                });
            }
            harness.run_ok();
        };
        let shown = |harness: &Harness<'_, FerriteApp>| {
            let app = harness.state();
            let doc = &app.docs[app.active?];
            let line = doc.buffer.rope().char_to_line(doc.buffer.selection().head);
            Some((doc.path.clone(), line + 1))
        };
        // 그냥 누르거나 자리가 아닌 글자를 누르면 열지 않는다.
        click(&mut harness, "tool.js:7", Modifiers::NONE);
        click(&mut harness, "log-done", Modifiers::COMMAND);
        click(&mut harness, "An exception", Modifiers::COMMAND);
        assert_eq!(shown(&harness), None);
        // 접힌 줄의 뒤쪽 조각이다. 패키지까지 맞는 파일을 연다.
        assert!(
            terminal_text(&harness)
                .lines()
                .any(|l| l.contains("ServiceImpl.java:42") && !l.contains("egov.board"))
        );
        click(&mut harness, "ServiceImpl.java:42", Modifiers::COMMAND);
        assert_eq!(shown(&harness), Some((service, 42)));
        click(&mut harness, "list.jsp", Modifiers::COMMAND);
        assert_eq!(shown(&harness), Some((page, 31)));
        // 상대 경로는 명령을 돌린 폴더에서 찾는다.
        click(&mut harness, "tool.js:7", Modifiers::COMMAND);
        assert_eq!(shown(&harness), Some((tool.clone(), 7)));
        // 이어서 치는 글자는 셸이 아니라 에디터로 간다.
        harness.event(egui::Event::Text("X".into()));
        harness.run_ok();
        assert!(
            harness
                .state()
                .docs
                .iter()
                .any(|d| d.path == tool && d.is_dirty())
        );
        click(&mut harness, "missing.js", Modifiers::COMMAND);
        assert!(
            harness.state().status.contains("missing.js"),
            "{}",
            harness.state().status
        );
        // 다시 연 뒤에는 못 찾았다는 안내가 남지 않는다.
        click(&mut harness, "list.jsp", Modifiers::COMMAND);
        assert!(!harness.state().status.contains("missing.js"));
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 디버그_출력의_오류_줄을_ctrl_클릭하면_그_줄을_연다() {
        let dir = real_path(&std::env::temp_dir())
            .join(format!("ferrite-console-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let write = |path: &str, text: &str| {
            let path = dir.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            path
        };
        let lines = "// line\n".repeat(60);
        write("src/main/java/egov/admin/Board.java", &lines);
        let service = write("src/main/java/egov/board/Board.java", &lines);
        // 이름이 같은 파일이 다른 폴더에도 있다. 상대 경로는 대상의 작업 폴더에서 찾는다.
        write("admin/tool.js", &lines);
        write("zone/tool.js", &lines);
        let tool = write("web/tool.js", &lines);
        write(
            "error.log",
            "\tat egov.board.Board.select(Board.java:42)\ntool.js:7:1 error\nmissing.js:3 error\nlog-done\n",
        );
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        // 빌드 명령의 출력도 이 창에 적힌다. 어댑터에는 붙지 못하고 끝난다.
        let closed = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .unwrap();
        let config = ferrite_core::debug_config::DebugConfig {
            name: "로그".into(),
            adapter: "java".into(),
            request: "launch".into(),
            arguments: serde_json::json!({ "cwd": "web" }),
            build: Some(
                if cfg!(windows) {
                    "type error.log"
                } else {
                    "cat error.log"
                }
                .into(),
            ),
        };
        let ctx = harness.ctx.clone();
        let app = harness.state_mut();
        app.debugger
            .start(
                &config,
                &dir,
                None,
                Default::default(),
                ferrite_dap::Adapter::Tcp(closed),
                &ctx,
            )
            .unwrap();
        dock::show(&mut app.layout, Pane::DebugConsole);
        for _ in 0..600 {
            harness.run_ok();
            if harness.state().debugger.console().contains("[오류]") {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        harness.run_ok();

        let click = |harness: &mut Harness<'_, FerriteApp>, word: &str, modifiers| {
            let text = harness.state().debugger.console().to_owned();
            let (row, column) = text
                .lines()
                .enumerate()
                .find_map(|(row, line)| Some((row, line.find(word)?)))
                .unwrap_or_else(|| panic!("{word} 없음:\n{text}"));
            // 탭 글자는 네 칸이다.
            let line = text.lines().nth(row).unwrap();
            let column = column + 3 * line[..column].matches('\t').count();
            let font = egui::TextStyle::Monospace.resolve(&harness.ctx.global_style());
            let (width, height) = harness
                .ctx
                .fonts_mut(|f| (f.glyph_width(&font, 'M'), f.row_height(&font)));
            let rect = harness.get_by_label_contains("log-done").rect();
            let pos =
                rect.min + egui::vec2((column as f32 + 1.5) * width, (row as f32 + 0.5) * height);
            harness.hover_at(pos);
            harness.run_ok();
            for pressed in [true, false] {
                harness.event(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers,
                });
            }
            harness.run_ok();
        };
        let shown = |harness: &Harness<'_, FerriteApp>| {
            let app = harness.state();
            let doc = &app.docs[app.active?];
            let line = doc.buffer.rope().char_to_line(doc.buffer.selection().head);
            Some((doc.path.clone(), line + 1))
        };
        click(&mut harness, "tool.js:7", Modifiers::NONE);
        // Ctrl을 누르고 올리기만 하면 손가락 커서로 알리고 열지는 않는다.
        harness.event(egui::Event::ModifiersChanged(Modifiers::COMMAND));
        harness.run_ok();
        assert_eq!(
            harness.output().platform_output.cursor_icon,
            egui::CursorIcon::PointingHand
        );
        assert_eq!(shown(&harness), None);
        harness.event(egui::Event::ModifiersChanged(Modifiers::NONE));
        click(&mut harness, "log-done", Modifiers::COMMAND);
        assert_eq!(shown(&harness), None);
        click(&mut harness, "Board.java:42", Modifiers::COMMAND);
        assert_eq!(shown(&harness), Some((service, 42)));
        click(&mut harness, "tool.js:7", Modifiers::COMMAND);
        assert_eq!(shown(&harness), Some((tool.clone(), 7)));
        // 이어서 치는 글자는 에디터로 간다.
        harness.event(egui::Event::Text("X".into()));
        harness.run_ok();
        assert!(
            harness
                .state()
                .docs
                .iter()
                .any(|d| d.path == tool && d.is_dirty())
        );
        click(&mut harness, "missing.js", Modifiers::COMMAND);
        assert!(
            harness.state().status.contains("missing.js"),
            "{}",
            harness.state().status
        );
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 디버그_출력에서_찾아_위아래로_옮긴다() {
        let (mut harness, dir) = open_text("console-find", "a.txt", "본문\n");
        let lines: String = (0..200)
            .map(|i| match i {
                20 => "20 오류 Board\n".to_owned(),
                // 접히는 줄에서도 찾은 글자에 칠한다.
                120 => format!("120 {}오류 끝\n", "가 ".repeat(200)),
                _ => format!("{i} 줄\n"),
            })
            .collect();
        let app = harness.state_mut();
        app.debugger.push_console(&lines);
        dock::show(&mut app.layout, Pane::DebugConsole);
        harness.run_ok();
        let find = |h: &mut Harness<'_, FerriteApp>, text: &str| {
            h.event(egui::Event::Text(text.into()));
            h.run_ok();
        };
        let key = |h: &mut Harness<'_, FerriteApp>, modifiers, key| {
            h.key_press_modifiers(modifiers, key);
            h.run_ok();
        };
        let found = |h: &Harness<'_, FerriteApp>| {
            let found = h.state().debugger.found();
            found.map(|(text, line)| (text.to_owned(), line))
        };
        // 지금 자리에 칠한 네모 가운데 보이는 것.
        let marked = |h: &Harness<'_, FerriteApp>| {
            fn walk(shape: &egui::Shape, fill: egui::Color32, out: &mut Vec<egui::Rect>) {
                match shape {
                    egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, fill, out)),
                    egui::Shape::Rect(r) if r.fill == fill => out.push(r.rect),
                    _ => {}
                }
            }
            // 위쪽의 고른 탭도 같은 색이다.
            let top = h.get_by_label("식").rect().bottom();
            let fill = h.ctx.global_style().visuals.selection.bg_fill;
            let mut rects = Vec::new();
            for shape in &h.output().shapes {
                let mut all = Vec::new();
                walk(&shape.shape, fill, &mut all);
                let clip = shape.clip_rect;
                rects.extend(
                    all.into_iter()
                        .filter(|r| r.top() > top && clip.contains_rect(*r)),
                );
            }
            rects
        };

        // 에디터에 포커스가 있으면 에디터의 찾기다.
        key(&mut harness, Modifiers::COMMAND, Key::F);
        assert!(harness.state().find.is_some());
        assert!(!harness.state().debugger.finding());
        key(&mut harness, Modifiers::NONE, Key::Escape);

        // 출력을 누르고 열면 이 창의 찾기다. 보이는 끝에서 위로 가장 가까운 것부터 찾는다.
        let output = harness.get_by_label_contains("199 줄").rect();
        let pos = output.left_bottom() + egui::vec2(60.0, -30.0);
        harness.hover_at(pos);
        for pressed in [true, false] {
            press(&harness, pos, egui::PointerButton::Primary, pressed);
        }
        harness.run_ok();
        key(&mut harness, Modifiers::COMMAND, Key::F);
        assert!(harness.state().find.is_none());
        assert!(harness.state().debugger.finding());
        find(&mut harness, "오류");
        assert_eq!(found(&harness), Some(("오류".into(), 120)));
        assert!(harness.query_by_label("2/2").is_some());
        assert_eq!(marked(&harness).len(), 1);
        key(&mut harness, Modifiers::NONE, Key::Enter);
        assert_eq!(found(&harness), Some(("오류".into(), 20)));
        let bar = harness.get_by_label("1/2").rect();
        let [mark] = marked(&harness)[..] else {
            panic!("{:?}", marked(&harness));
        };
        assert!(mark.top() > bar.bottom(), "찾기 줄에 가리지 않는다");
        // 찾기 칸에 치던 중에도 출력을 끌어 고를 수 있다.
        let from = mark.left_bottom() + egui::vec2(-10.0, 30.0);
        let to = from + egui::vec2(20.0, 0.0);
        harness.hover_at(from);
        press(&harness, from, egui::PointerButton::Primary, true);
        harness.hover_at(to);
        press(&harness, to, egui::PointerButton::Primary, false);
        harness.run_ok();
        assert!(harness.state().debugger.selected().is_some());
        // 키로 고르면 화면이 따라간다.
        let top = |h: &Harness<'_, FerriteApp>| {
            let painted = painted(h);
            let (_, pos, _) = painted.iter().find(|(t, ..)| t.contains("199 줄")).unwrap();
            pos.y
        };
        let before = top(&harness);
        key(&mut harness, Modifiers::CTRL | Modifiers::SHIFT, Key::End);
        assert!(top(&harness) < before - 100.0);
        key(&mut harness, Modifiers::CTRL, Key::End);
        key(&mut harness, Modifiers::NONE, Key::ArrowLeft);
        key(&mut harness, Modifiers::NONE, Key::ArrowLeft);
        key(&mut harness, Modifiers::SHIFT, Key::ArrowLeft);
        // 고른 글자를 검색어로 가져온다.
        key(&mut harness, Modifiers::COMMAND, Key::F);
        assert_eq!(found(&harness), Some((" ".into(), 199)));
        key(&mut harness, Modifiers::COMMAND, Key::A);
        find(&mut harness, "오류");
        key(&mut harness, Modifiers::NONE, Key::Enter);
        assert_eq!(found(&harness), Some(("오류".into(), 20)));
        // 검색어를 더 치면 그 자리에 머물고, 끝에 닿으면 반대쪽으로 간다.
        find(&mut harness, " ");
        assert_eq!(found(&harness), Some(("오류 ".into(), 20)));
        key(&mut harness, Modifiers::NONE, Key::Enter);
        assert_eq!(found(&harness), Some(("오류 ".into(), 120)));
        key(&mut harness, Modifiers::SHIFT, Key::Enter);
        assert_eq!(found(&harness), Some(("오류 ".into(), 20)));
        key(&mut harness, Modifiers::SHIFT, Key::Enter);
        assert_eq!(found(&harness), Some(("오류 ".into(), 120)));
        key(&mut harness, Modifiers::SHIFT, Key::Enter);
        find(&mut harness, "없음");
        assert_eq!(found(&harness), None);
        assert!(harness.query_by_label("결과 없음").is_some());
        assert!(marked(&harness).is_empty());
        // 지금 자리가 없으면 맨 끝이 아니라 보던 곳에서 찾는다.
        key(&mut harness, Modifiers::COMMAND, Key::A);
        find(&mut harness, "오류");
        assert_eq!(found(&harness), Some(("오류".into(), 20)));

        // 닫으면 표시가 사라지고, 다시 열 수 있다.
        key(&mut harness, Modifiers::NONE, Key::Escape);
        assert!(!harness.state().debugger.finding());
        key(&mut harness, Modifiers::COMMAND, Key::F);
        assert!(harness.state().debugger.finding());
        assert!(harness.state().find.is_none());
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 디버그_출력을_오른쪽_클릭해_복사하고_찾고_지운다() {
        const LOG: &str = "one two\nthree two\n";
        let (mut harness, dir) = open_text("console-menu", "a.txt", "본문\n");
        let app = harness.state_mut();
        app.debugger.push_console(LOG);
        dock::show(&mut app.layout, Pane::DebugConsole);
        harness.run_ok();
        let selected = |h: &Harness<'_, FerriteApp>| {
            let selected = h.state().debugger.selected();
            selected.unwrap_or_default().to_owned()
        };
        let key = |h: &mut Harness<'_, FerriteApp>, modifiers, key| {
            h.key_press_modifiers(modifiers, key);
            h.run_ok();
        };
        let copied = |h: &Harness<'_, FerriteApp>, text: &str| {
            let commands = &h.output().platform_output.commands;
            commands.contains(&egui::OutputCommand::CopyText(text.into()))
        };
        let disabled = |h: &Harness<'_, FerriteApp>, item: &str| {
            let item = h.get_by_label_contains(item);
            item.accesskit_node().is_disabled()
        };
        // 첫 줄의 `two`를 끌어 고른다.
        let select = |h: &mut Harness<'_, FerriteApp>| {
            let (from, to) = (char_pos(h, LOG, 4), char_pos(h, LOG, 7));
            h.hover_at(from);
            press(h, from, egui::PointerButton::Primary, true);
            h.hover_at(to);
            press(h, to, egui::PointerButton::Primary, false);
            h.run_ok();
            assert_eq!(selected(h), "two");
        };

        // 다른 자리를 오른쪽 클릭해도 고른 것은 그대로고, 복사한 뒤에도 남는다.
        select(&mut harness);
        right_click_on(&mut harness, LOG, 1);
        assert_eq!(selected(&harness), "two");
        harness.get_by_label_contains("복사").click();
        harness.step();
        assert!(copied(&harness, "two"));
        harness.run_ok();
        assert_eq!(selected(&harness), "two");

        // 메뉴를 닫으면 키는 출력으로 온다. 잇달아 눌러도 포커스가 넘어가지 않는다.
        harness.event(egui::Event::Copy);
        harness.step();
        assert!(copied(&harness, "two"));
        key(&mut harness, Modifiers::SHIFT, Key::ArrowRight);
        key(&mut harness, Modifiers::SHIFT, Key::ArrowRight);
        assert_eq!(selected(&harness), "two\nt");
        key(&mut harness, Modifiers::COMMAND, Key::A);
        assert_eq!(selected(&harness), LOG);
        // 여러 줄은 검색어로 가져오지 않는다.
        key(&mut harness, Modifiers::COMMAND, Key::F);
        assert!(harness.state().debugger.finding());
        assert!(harness.query_by_label("결과 없음").is_none());
        key(&mut harness, Modifiers::NONE, Key::Escape);

        // 창 밖에서 놓아도 이어서 복사할 수 있다.
        harness.ctx.memory_mut(|m| m.request_focus(egui::Id::NULL));
        let (from, out) = (char_pos(&harness, LOG, 4), egui::pos2(5.0, 5.0));
        harness.hover_at(from);
        press(&harness, from, egui::PointerButton::Primary, true);
        harness.hover_at(out);
        press(&harness, out, egui::PointerButton::Primary, false);
        harness.run_ok();
        assert_eq!(selected(&harness), "one ");
        harness.event(egui::Event::Copy);
        harness.step();
        assert!(copied(&harness, "one "));

        // 고른 글자를 찾는다. 찾기 칸에서 친 키는 출력에 먹지 않는다.
        select(&mut harness);
        right_click_on(&mut harness, LOG, 1);
        harness.get_by_label_contains("찾기").click();
        harness.run_ok();
        assert_eq!(harness.state().debugger.found(), Some(("two", 0)));
        assert!(harness.query_by_label("1/2").is_some());
        // 같은 글자를 다시 골라 찾아도 그 자리에서 센다.
        key(&mut harness, Modifiers::NONE, Key::Enter);
        assert!(harness.query_by_label("2/2").is_some());
        select(&mut harness);
        right_click_on(&mut harness, LOG, 1);
        harness.get_by_label_contains("찾기").click();
        harness.run_ok();
        assert!(harness.query_by_label("1/2").is_some());
        key(&mut harness, Modifiers::COMMAND, Key::A);
        assert_eq!(selected(&harness), "two");
        harness.event(egui::Event::Text("three".into()));
        harness.run_ok();
        assert!(harness.query_by_label("1/1").is_some());
        key(&mut harness, Modifiers::COMMAND, Key::F);
        assert!(
            harness.query_by_label("1/1").is_some(),
            "치던 검색어 그대로"
        );
        // 찾은 자리가 고른 글자가 되어, 앞서 고른 것이 함께 칠해지지 않고 닫은 뒤 바로 복사할 수 있다.
        assert_eq!(selected(&harness), "three");
        key(&mut harness, Modifiers::NONE, Key::Escape);
        harness.event(egui::Event::Copy);
        harness.step();
        assert!(copied(&harness, "three"));
        key(&mut harness, Modifiers::COMMAND, Key::F);
        harness.event(egui::Event::Text("없음".into()));
        harness.run_ok();
        assert_eq!(selected(&harness), "");

        // 지우면 찾기 줄도 닫힌다. 빈 출력에서도 메뉴는 뜬다.
        right_click_on(&mut harness, LOG, 1);
        let below = harness.get_by_label("식").rect().left_bottom() + egui::vec2(30.0, 60.0);
        harness.get_by_label_contains("출력 지우기").click();
        harness.run_ok();
        assert_eq!(harness.state().debugger.console(), "");
        assert!(!harness.state().debugger.finding());
        assert_eq!(selected(&harness), "");
        right_click(&mut harness, below);
        assert!(disabled(&harness, "복사") && disabled(&harness, "출력 지우기"));
        // Esc로 닫아도 이 창에 남아, Ctrl+F가 이 창의 찾기다.
        key(&mut harness, Modifiers::NONE, Key::Escape);
        assert!(harness.query_by_label_contains("출력 지우기").is_none());
        key(&mut harness, Modifiers::COMMAND, Key::F);
        assert!(harness.state().debugger.finding());
        assert!(harness.state().find.is_none());
        drop(harness);
        remove_project(&dir);
    }

    /// 창을 끄는 동안 ConPTY가 다시 그리기를 거듭하면 줄이 겹친다.
    #[test]
    fn 터미널_크기는_창_크기가_그대로일_때_바꾼다() {
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .with_step_dt(0.05)
            .build_eframe(|cc| FerriteApp::new(cc, None));
        harness.run_ok();
        harness.key_press_modifiers(Modifiers::CTRL, Key::Backtick);
        wait_for_terminal(&mut harness, |text| !text.trim().is_empty());
        let before = harness.state().terminal.size();
        for height in [900.0, 1000.0, 1100.0] {
            harness.set_size(egui::vec2(1200.0, height));
            harness.step();
            assert_eq!(harness.state().terminal.size(), before);
        }
        // 다른 일로 프레임이 이어져도 0.1초 뒤에는 바꾼다.
        harness.run_steps(4);
        assert!(harness.state().terminal.size().1 > before.1);
    }

    /// 터미널에 `at B.java:42 end`를 찍고 그 `B.java:42`의 가운데를 함께 돌려준다.
    /// 한 프레임을 0.05초로 해 여러 번 누르기가 egui의 간격(0.3초) 안에 들어간다.
    fn terminal_with_place() -> (Harness<'static, FerriteApp>, egui::Pos2) {
        terminal_with_line("at B.java:42 end")
    }

    /// 터미널에 `line`을 찍고, 그 줄의 여덟째 칸 자리를 준다.
    fn terminal_with_line(line: &str) -> (Harness<'static, FerriteApp>, egui::Pos2) {
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .with_step_dt(0.05)
            .build_eframe(|cc| FerriteApp::new(cc, None));
        harness.run_ok();
        harness.key_press_modifiers(Modifiers::CTRL, Key::Backtick);
        wait_for_terminal(&mut harness, |text| !text.trim().is_empty());
        let terminal = harness.query_by_role(egui::accesskit::Role::Terminal);
        terminal.unwrap().type_text(&format!("echo '{line}'"));
        harness.key_press(Key::Enter);
        let output = |text: &str| text.lines().position(|row| row.trim_end() == line);
        // 다음 프롬프트가 뜨며 화면이 밀리면 아래에서 잡은 줄이 어긋나니 프롬프트까지 기다린다.
        wait_for_terminal(&mut harness, |text| {
            output(text).is_some_and(|row| {
                let mut below = text.lines().skip(row + 1);
                below.any(|line| !line.trim().is_empty())
            })
        });

        let terminal = harness.query_by_role(egui::accesskit::Role::Terminal);
        let terminal = terminal.unwrap();
        let row = output(&terminal.value().unwrap()).unwrap();
        // 화면 아래에는 한 줄이 못 되는 틈이 있어, 높이를 줄 수로 나누면 아래쪽 줄이 어긋난다.
        let font = egui::TextStyle::Monospace.resolve(&harness.ctx.global_style());
        let cell = harness
            .ctx
            .fonts_mut(|f| egui::vec2(f.glyph_width(&font, 'M'), f.row_height(&font)));
        let pos = terminal.rect().min + cell * egui::vec2(7.0, row as f32 + 0.5);
        harness.event(egui::Event::PointerMoved(pos));
        (harness, pos)
    }

    /// `pos`를 누르거나 뗀다.
    fn press(
        harness: &Harness<'_, FerriteApp>,
        pos: egui::Pos2,
        button: egui::PointerButton,
        pressed: bool,
    ) {
        harness.event(egui::Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: Modifiers::NONE,
        });
    }

    #[test]
    fn 터미널을_두_번_누르면_낱말을_세_번_누르면_줄을_고른다() {
        let (mut harness, pos) = terminal_with_place();
        for expected in [None, Some("B.java:42"), Some("at B.java:42 end")] {
            for pressed in [true, false] {
                press(&harness, pos, egui::PointerButton::Primary, pressed);
            }
            harness.step();
            let selected = harness.state().terminal.selection();
            assert_eq!(selected.as_deref(), expected);
        }
    }

    #[test]
    fn 터미널을_오른쪽_클릭해_복사하고_붙여넣고_찾는다() {
        use egui::PointerButton::{Primary, Secondary};
        let (mut harness, pos) = terminal_with_place();
        let select_word = |harness: &mut Harness<'_, FerriteApp>| {
            harness.run_ok();
            // 앞에서 누른 것과 이어지지 않게 한다.
            harness.run_steps(10);
            for pressed in [true, false, true, false] {
                press(harness, pos, Primary, pressed);
            }
            harness.run_ok();
            let selected = harness.state().terminal.selection();
            assert_eq!(selected.as_deref(), Some("B.java:42"));
        };
        let open_menu = |harness: &mut Harness<'_, FerriteApp>| {
            harness.hover_at(pos);
            for pressed in [true, false] {
                press(harness, pos, Secondary, pressed);
            }
            harness.run_ok();
        };

        // 오른쪽 단추로 조금 끌려도 고른 것은 그대로다.
        select_word(&mut harness);
        press(&harness, pos, Secondary, true);
        let moved = pos + egui::vec2(60.0, 0.0);
        harness.event(egui::Event::PointerMoved(moved));
        harness.run_ok();
        press(&harness, moved, Secondary, false);
        harness.run_ok();
        let selected = harness.state().terminal.selection();
        assert_eq!(selected.as_deref(), Some("B.java:42"));

        open_menu(&mut harness);
        harness.get_by_label_contains("복사").click();
        harness.step();
        let commands = &harness.output().platform_output.commands;
        assert!(
            commands.contains(&egui::OutputCommand::CopyText("B.java:42".into())),
            "{commands:?}"
        );
        assert_eq!(harness.state().terminal.selection(), None);

        // 메뉴를 닫는 Esc는 셸로 가지 않는다(PowerShell은 치던 명령을 지운다).
        harness.event(egui::Event::Text("echo ab".into()));
        wait_for_terminal(&mut harness, |text| text.contains("echo ab"));
        // 다른 창에 있다가 눌러도 터미널로 온다.
        harness.ctx.memory_mut(|m| m.request_focus(egui::Id::NULL));
        open_menu(&mut harness);
        let copy = harness.get_by_label_contains("복사");
        assert!(copy.accesskit_node().is_disabled(), "고른 것이 없다");
        harness.key_press(Key::Escape);
        harness.run_ok();
        assert!(harness.query_by_label_contains("붙여넣기").is_none());
        harness.event(egui::Event::Text("cd".into()));
        wait_for_terminal(&mut harness, |text| text.contains("echo abcd"));

        open_menu(&mut harness);
        harness.get_by_label_contains("붙여넣기").click();
        harness.step();
        let asked = harness.output().viewport_output.values().any(|viewport| {
            viewport
                .commands
                .contains(&egui::ViewportCommand::RequestPaste)
        });
        assert!(asked);
        harness.event(egui::Event::Paste("ef".into()));
        wait_for_terminal(&mut harness, |text| text.contains("echo abcdef"));

        select_word(&mut harness);
        open_menu(&mut harness);
        harness.get_by_label_contains("찾기").click();
        harness.run_ok();
        let field = harness.get_by_role(egui::accesskit::Role::TextInput);
        assert_eq!(field.value().as_deref(), Some("B.java:42"));
        assert!(field.is_focused());
    }

    #[test]
    fn 고른_mybatis_로그를_오른쪽_클릭해_실행할_sql로_복사한다() {
        const ITEM: &str = "실행할 SQL로 복사";
        const LOG: &str = "Preparing: SELECT ?\nParameters: 홍(String)\n";
        let copied = |h: &mut Harness<'_, FerriteApp>, sql: &str| {
            h.get_by_label(ITEM).click();
            h.step();
            let copied = egui::OutputCommand::CopyText(sql.into());
            let commands = &h.output().platform_output.commands;
            assert!(commands.contains(&copied), "{commands:?}");
            h.run_ok();
        };
        let (mut harness, dir) = open_text("log-sql", "a.txt", LOG);
        let pick = |h: &mut Harness<'_, FerriteApp>, head: usize| {
            let picked = ferrite_core::buffer::Selection { anchor: 0, head };
            h.state_mut().docs[0].buffer.set_selection(picked);
            h.run_ok();
            right_click_on(h, "Preparing: SELECT ?", 2);
        };

        // 에디터. 로그가 아니면 항목이 없고, 값이 모자라면 누를 수 없고 까닭을 보인다.
        pick(&mut harness, 5);
        assert!(harness.query_by_label(ITEM).is_none());
        harness.key_press(Key::Escape);
        harness.run_ok();
        pick(&mut harness, 19);
        let item = harness.get_by_label(ITEM);
        assert!(item.accesskit_node().is_disabled());
        item.hover();
        harness.run_ok();
        assert!(
            harness
                .query_by_label_contains("값이 맞지 않습니다")
                .is_some()
        );
        harness.key_press(Key::Escape);
        harness.run_ok();
        pick(&mut harness, LOG.chars().count());
        copied(&mut harness, "SELECT '홍'");
        let editor = harness.get_by_role(egui::accesskit::Role::MultilineTextInput);
        assert!(editor.is_focused());
        assert_eq!(harness.state().docs[0].buffer.text(), LOG);

        // 디버그 출력.
        let app = harness.state_mut();
        let log = LOG.replace('홍', "김");
        app.debugger.push_console(&log);
        dock::show(&mut app.layout, Pane::DebugConsole);
        harness.run_ok();
        right_click_on(&mut harness, &log, 2);
        assert!(harness.query_by_label(ITEM).is_none());
        harness.key_press(Key::Escape);
        harness.run_ok();
        let pos = char_pos(&harness, &log, 2);
        for pressed in [true, false] {
            press(&harness, pos, egui::PointerButton::Primary, pressed);
        }
        harness.run_ok();
        harness.key_press_modifiers(Modifiers::COMMAND, Key::A);
        harness.run_ok();
        right_click_on(&mut harness, &log, 2);
        copied(&mut harness, "SELECT '김'");
        // 이어서 누르는 키는 디버그 출력으로 온다.
        harness.event(egui::Event::Copy);
        harness.step();
        let whole = egui::OutputCommand::CopyText(log);
        let commands = &harness.output().platform_output.commands;
        assert!(commands.contains(&whole), "{commands:?}");
        drop(harness);
        remove_project(&dir);

        // 터미널.
        let (mut harness, pos) = terminal_with_line("Preparing: SELECT 1");
        for pressed in [true, false, true, false, true, false] {
            press(&harness, pos, egui::PointerButton::Primary, pressed);
        }
        harness.run_ok();
        right_click(&mut harness, pos);
        copied(&mut harness, "SELECT 1");
        let screen = harness.query_by_role(egui::accesskit::Role::Terminal);
        assert!(screen.unwrap().is_focused());
    }

    #[test]
    fn 터미널의_지난_출력에서_찾아_위아래로_옮긴다() {
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, None));
        harness.run_ok();
        harness.key_press_modifiers(Modifiers::CTRL, Key::Backtick);
        wait_for_terminal(&mut harness, |text| !text.trim().is_empty());
        let type_line = |harness: &mut Harness<'_, FerriteApp>, line: &str| {
            let screen = harness.query_by_role(egui::accesskit::Role::Terminal);
            screen.unwrap().type_text(line);
            harness.key_press(Key::Enter);
        };
        let rows = match cfg!(windows) {
            true => "1..60 | % { \"row$_\" }",
            false => "for i in $(seq 60); do echo \"row$i\"; done",
        };
        type_line(&mut harness, rows);
        wait_for_terminal(&mut harness, |text| {
            text.lines().any(|line| line.trim() == "row60")
        });

        let find = |harness: &mut Harness<'_, FerriteApp>| {
            harness.key_press_modifiers(Modifiers::COMMAND, Key::F);
            harness.run_ok();
            assert!(harness.state().find.is_none(), "에디터의 찾기가 아니다");
        };
        let screen = |harness: &Harness<'_, FerriteApp>| {
            let screen = harness.query_by_role(egui::accesskit::Role::Terminal);
            screen.unwrap().value().unwrap_or_default()
        };
        let has = |harness: &Harness<'_, FerriteApp>, row: &str| {
            screen(harness).lines().any(|line| line.trim() == row)
        };
        let size = harness.state().terminal.size();
        // row5, row50~row59 가운데 가장 아래 것부터.
        find(&mut harness);
        harness.event(egui::Event::Text("Row5".into()));
        harness.run_ok();
        // 찾기 줄은 화면 오른쪽 위에 겹치고 터미널 크기는 그대로다.
        let bar = harness.get_by_label("↓").rect();
        let note = harness.get_by_label("11/11").rect();
        let terminal = harness.query_by_role(egui::accesskit::Role::Terminal);
        let terminal = terminal.unwrap().rect();
        assert!(terminal.contains_rect(bar) && terminal.contains_rect(note));
        let close = harness.get_all_by_label("×").map(|b| b.rect().right());
        assert!(terminal.right() - close.fold(0.0, f32::max) < 20.0);
        assert!(note.right() < bar.left() && bar.top() - terminal.top() < 20.0);
        assert_eq!(harness.state().terminal.size(), size);
        assert_eq!(
            harness.state().terminal.selection().as_deref(),
            Some("row5")
        );
        assert!(!has(&harness, "row5"), "{}", screen(&harness));
        // 고르지 않은 것도 화면에서 모두 칠한다.
        let marked = |harness: &Harness<'_, FerriteApp>| {
            let visuals = harness.ctx.global_style().visuals.clone();
            let fill = visuals.extreme_bg_color.blend(editor_view::match_fill());
            let shapes = &harness.output().shapes;
            let cells = shapes
                .iter()
                .filter(|s| matches!(&s.shape, egui::Shape::Rect(rect) if rect.fill == fill));
            cells.count()
        };
        let text = screen(&harness);
        let rows = text.lines().filter(|line| line.starts_with("row5"));
        assert_eq!(marked(&harness), (rows.count() - 1) * 4, "{text}");

        harness.key_press(Key::Enter);
        harness.run_ok();
        harness.get_by_label("10/11");
        assert!((harness.get_by_label("↓").rect().left() - bar.left()).abs() < 2.0);
        harness.key_press_modifiers(Modifiers::SHIFT, Key::Enter);
        harness.run_ok();
        harness.get_by_label("11/11");
        // 화면 맨 윗줄에 이미 있어도 찾기 줄에 가려지지 않게 내린다.
        for i in (2..11).rev() {
            harness.key_press(Key::Enter);
            harness.run_ok();
            harness.get_by_label(&format!("{i}/11"));
            let (text, row) = (screen(&harness), format!("row{}", 48 + i));
            let line = text.lines().position(|line| line.trim() == row);
            assert!(line.is_some_and(|line| line > 2), "{row}\n{text}");
        }
        harness.get_by_label("↓").click();
        harness.run_ok();
        for _ in 0..8 {
            harness.key_press_modifiers(Modifiers::SHIFT, Key::Enter);
            harness.run_ok();
        }
        harness.get_by_label("11/11");
        // 아래로 더 가면 맨 위로 돌아가고, 화면 밖이면 스크롤한다.
        harness.get_by_label("↓").click();
        harness.run_ok();
        harness.get_by_label("1/11");
        assert!(has(&harness, "row5"), "{}", screen(&harness));

        harness.get_by_label("Aa").click();
        harness.run_ok();
        harness.get_by_label("결과 없음");
        harness.get_by_label(".*").click();
        harness.run_ok();
        // 단추를 눌러도 입력칸에 머문다.
        find(&mut harness);
        harness.event(egui::Event::Text("(".into()));
        harness.run_ok();
        harness.get_by_label_contains("정규식 오류");
        // 글이 길어져도 단추는 그 자리에 있다.
        assert!((harness.get_by_label("↓").rect().left() - bar.left()).abs() < 2.0);

        harness.key_press(Key::Escape);
        harness.run_ok();
        assert!(harness.query_by_label("↓").is_none());
        // 끌어서 고른 글자는 바로 찾는다. 닫으면 고른 것도 풀리고, 키는 다시 셸로 간다.
        let screen_node = harness.query_by_role(egui::accesskit::Role::Terminal);
        let from = screen_node.unwrap().rect().left_top() + egui::vec2(2.0, 4.0);
        let to = from + egui::vec2(20.0, 0.0);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        for event in [
            egui::Event::PointerMoved(from),
            button(from, true),
            egui::Event::PointerMoved(to),
            button(to, false),
        ] {
            harness.event(event);
            harness.step();
        }
        let dragged = harness.state().terminal.selection().unwrap();
        assert!(screen(&harness).starts_with(&dragged), "{dragged}");
        find(&mut harness);
        assert_eq!(harness.state().terminal.selection(), Some(dragged.clone()));
        let mut fields = harness.query_all_by_role(egui::accesskit::Role::TextInput);
        assert!(fields.any(|field| field.value() == Some(dragged.clone())));
        drop(fields);
        harness.key_press(Key::Escape);
        harness.run_ok();
        assert_eq!(harness.state().terminal.selection(), None);
        // 검색어를 지워도 풀린다.
        find(&mut harness);
        harness.event(egui::Event::Text("row5".into()));
        harness.run_ok();
        assert!(harness.state().terminal.selection().is_some());
        harness.key_press_modifiers(Modifiers::COMMAND, Key::A);
        harness.key_press(Key::Backspace);
        harness.run_ok();
        assert_eq!(harness.state().terminal.selection(), None);
        harness.key_press(Key::Escape);
        harness.run_ok();
        // 좁은 터미널에서도 입력칸과 단추가 모두 화면 안에 있다.
        harness.set_size(egui::vec2(420.0, 800.0));
        harness.run_ok();
        find(&mut harness);
        harness.event(egui::Event::Text("row5".into()));
        harness.run_ok();
        let terminal = harness.query_by_role(egui::accesskit::Role::Terminal);
        let terminal = terminal.unwrap().rect();
        assert!(terminal.width() < 340.0, "{terminal}");
        let mut fields = harness.query_all_by_role(egui::accesskit::Role::TextInput);
        let field = fields.find(|field| field.value().as_deref() == Some("row5"));
        let field = field.unwrap().rect();
        assert!(terminal.contains_rect(field), "{field} {terminal}");
        assert!(terminal.contains_rect(harness.get_by_label("↓").rect()));
        drop(fields);
        harness.key_press(Key::Escape);
        harness.set_size(egui::vec2(1200.0, 800.0));
        harness.run_ok();
        // vim 같은 프로그램의 화면에서는 그 프로그램이 받는다.
        let alternate = match cfg!(windows) {
            true => "[Console]::Write([char]27 + '[?1049h')",
            false => "printf '\\033[?1049h'",
        };
        type_line(&mut harness, alternate);
        let started = Instant::now();
        while !harness.state().terminal.alt_screen() {
            assert!(started.elapsed().as_secs() < 20, "{}", screen(&harness));
            harness.run_ok();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        harness.run_ok();
        harness.key_press_modifiers(Modifiers::COMMAND, Key::F);
        harness.run_ok();
        assert!(harness.query_by_label("↓").is_none());
        let terminal = harness.query_by_role(egui::accesskit::Role::Terminal);
        terminal.unwrap().click_secondary();
        harness.run_ok();
        let item = harness.get_by_label_contains("찾기");
        assert!(item.accesskit_node().is_disabled());
    }

    #[test]
    fn 터미널에서_명령을_실행하고_탭을_닫는다() {
        let dir = std::env::temp_dir().join(format!("ferrite-terminal-ui-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run();
        harness.key_press_modifiers(Modifiers::CTRL, Key::Backtick);
        // 셸(Windows PowerShell, 그 밖에는 사용자 셸)이 프롬프트를 띄울 때까지 기다린다.
        wait_for_terminal(&mut harness, |text| !text.trim().is_empty());
        harness
            .query_by_role(egui::accesskit::Role::Terminal)
            .unwrap()
            .type_text("echo kittest-ferrite");
        harness.key_press(Key::Enter);
        // 출력이 한 줄로 따로 찍혔는지 본다. 입력한 명령 줄은 프롬프트가 길면(macOS CI의 호스트 이름)
        // 터미널 폭에서 접혀 낱말이 끊기므로 세지 않는다.
        wait_for_terminal(&mut harness, |text| {
            text.lines().any(|line| line.trim() == "kittest-ferrite")
        });

        // 두 번째 탭을 열고 첫 탭을 닫는다(셸을 끝낸다).
        harness.get_by_label("+").click();
        harness.run_ok();
        assert_eq!(harness.state().terminal.tab_count(), 2);
        harness.get_all_by_label("×").next().unwrap().click();
        harness.run_ok();
        assert_eq!(harness.state().terminal.tab_count(), 1);

        // 다시 누르면 숨긴다.
        harness.key_press_modifiers(Modifiers::CTRL, Key::Backtick);
        harness.run_ok();
        assert!(
            harness
                .query_by_role(egui::accesskit::Role::Terminal)
                .is_none()
        );
        // 셸을 띄우자마자 앱이 끝나도 셸이 남지 않는다(남으면 이 폴더를 쥐고 있어 Windows에서 지워지지 않는다).
        harness.key_press_modifiers(Modifiers::CTRL, Key::Backtick);
        harness.run_ok();
        // 셸이 늦게 보낸 제목으로 탭 이름이 바뀌면 "+"가 밀려 클릭이 빗나간다. 열릴 때까지 누른다.
        for _ in 0..20 {
            if harness.state().terminal.tab_count() == 2 {
                break;
            }
            harness.get_by_label("+").click();
            harness.run_ok();
        }
        assert_eq!(harness.state().terminal.tab_count(), 2);
        drop(harness);
        // 다른 프로세스(git 등)가 잠깐 쥐고 있을 수 있어 조금만 다시 해 본다.
        let gone = (0..5).any(|_| {
            fs::remove_dir_all(&dir).is_ok() || {
                std::thread::sleep(std::time::Duration::from_millis(100));
                false
            }
        });
        assert!(gone, "셸이 남음");
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    #[test]
    fn 커서_줄의_git_blame을_파일_인코딩과_저장하지_않은_편집으로_묻는다() {
        let dir = real_path(&search_project("git-blame"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q", "-b", "main"]);
        git(&dir, &["config", "user.name", "작성자"]);
        git(&dir, &["config", "user.email", "test@example.invalid"]);
        git(&dir, &["config", "commit.gpgsign", "false"]);
        // CP949·CRLF 파일. 버퍼(UTF-8)를 그대로 넘기면 모든 줄이 커밋하지 않은 것으로 나온다.
        let file = dir.join("list.jsp");
        let (bytes, _, _) = encoding_rs::EUC_KR.encode("<p>회원 목록</p>\r\n<p>회원 등록</p>\r\n");
        fs::write(&file, &bytes).unwrap();
        git(&dir, &["add", "list.jsp"]);
        git(&dir, &["commit", "-q", "-m", "회원 화면"]);
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        harness.state_mut().open_file(file.clone());
        let wait = |harness: &mut Harness<'_, FerriteApp>, line: usize, want: &str| {
            for _ in 0..400 {
                harness.run_ok();
                if let Some((at, Some(note))) = harness.state().git.shown_blame()
                    && at == line
                    && note.contains(want)
                {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            panic!("blame이 오지 않음: {:?}", harness.state().git.shown_blame());
        };
        let caret = |harness: &mut Harness<'_, FerriteApp>, line: usize| {
            let doc = &mut harness.state_mut().docs[0];
            let pos = doc.buffer.line_start(line);
            doc.buffer.move_to(pos, false);
        };
        caret(&mut harness, 1);
        wait(&mut harness, 1, "작성자, 방금 · 회원 화면");
        // 저장하지 않고 위에 줄을 더하면, 밀린 줄은 그 커밋을, 새 줄은 커밋하지 않음을 보인다.
        harness.state_mut().docs[0].buffer.move_to(0, false);
        harness.state_mut().docs[0]
            .buffer
            .insert("<%-- 새 줄 --%>\n", Instant::now());
        caret(&mut harness, 0);
        wait(&mut harness, 0, "커밋하지 않음");
        caret(&mut harness, 2);
        wait(&mut harness, 2, "작성자, 방금 · 회원 화면");
        // 설정에서 끄면 다른 줄로 가도 묻지 않고, 켜면 다시 묻는다.
        harness.state_mut().settings.git_blame = false;
        caret(&mut harness, 1);
        for _ in 0..30 {
            harness.run_ok();
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert_eq!(
            harness.state().git.shown_blame().map(|(line, _)| line),
            Some(2)
        );
        harness.state_mut().settings.git_blame = true;
        wait(&mut harness, 1, "작성자, 방금 · 회원 화면");
        // 바뀐 것이 없으면 상태를 다시 읽어도 blame을 다시 묻지 않고, 커밋 제목만 바뀌어도 다시 묻는다.
        let generation = harness.state().git.generation();
        let refreshes = harness.state().git.refreshes();
        harness.state_mut().git.request_refresh();
        for _ in 0..400 {
            harness.run_ok();
            if harness.state().git.refreshes() > refreshes {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(harness.state().git.refreshes() > refreshes);
        assert_eq!(harness.state().git.generation(), generation);
        git(&dir, &["commit", "-q", "--amend", "-m", "새 제목"]);
        harness.state_mut().git.request_refresh();
        wait(&mut harness, 1, "새 제목");
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 소스_제어에서_거터를_보고_스테이지해_커밋한다() {
        use egui::accesskit::Role;
        let dir = std::env::temp_dir().join(format!("ferrite-git-ui-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q", "-b", "main"]);
        git(&dir, &["config", "user.name", "Ferrite Test"]);
        git(&dir, &["config", "user.email", "test@example.invalid"]);
        git(&dir, &["config", "commit.gpgsign", "false"]);
        fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        git(&dir, &["add", "a.txt"]);
        git(&dir, &["commit", "-q", "-m", "first"]);

        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 900.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        harness.state_mut().open_file(dir.join("a.txt"));
        wait_for_label(&mut harness, "Git: main");
        let file = harness.state().docs[0].path.clone();
        for _ in 0..200 {
            harness.run_ok();
            if harness.state().git.base(&file).is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert_eq!(harness.state().git.base(&file), Some("one\ntwo\n"));

        // 저장하지 않은 편집도 거터에 바로 보인다(첫 줄 수정).
        harness.get_by_role(Role::MultilineTextInput).focus();
        harness.run_ok();
        harness.get_by_role(Role::MultilineTextInput).type_text("X");
        harness.run_ok();
        assert_eq!(
            harness.state().docs[0].git_marks,
            [(0, ferrite_core::git::LineChange::Modified)]
        );
        harness.key_press_modifiers(Modifiers::COMMAND, Key::S);
        harness.run_ok();

        harness.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::G);
        wait_for_label(&mut harness, "변경 사항 1");
        harness.get_by_label_contains("M a.txt").click();
        harness.run_ok();
        harness.get_by_label_contains("+Xone");
        harness.get_by_label("+").click();
        wait_for_label(&mut harness, "스테이지됨 1");
        harness
            .get_by_role_and_label(Role::MultilineTextInput, "커밋 메시지")
            .focus();
        harness.run_ok();
        harness
            .get_by_role_and_label(Role::MultilineTextInput, "커밋 메시지")
            .type_text("두 번째 커밋");
        harness.run_ok();
        harness.get_by_label("커밋").click();
        wait_for_label(&mut harness, "커밋했습니다");
        wait_for_label(&mut harness, "변경 사항 0");
        let log = std::process::Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["log", "--format=%s"])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&log.stdout),
            "두 번째 커밋\nfirst\n"
        );
        // 커밋하면 인덱스가 바뀌어 거터 표시가 사라진다.
        for _ in 0..100 {
            harness.run_ok();
            if harness.state().docs[0].git_marks.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(harness.state().docs[0].git_marks.is_empty());
        drop(harness);
        remove_project(&dir);
    }

    /// 로그인(302 + 세션 쿠키) 뒤 쿠키가 있어야 답하는 로컬 서버.
    fn http_login_server() -> u16 {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(&stream);
                let mut head = Vec::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    head.push(line.trim().to_owned());
                }
                let first = head.first().cloned().unwrap_or_default();
                let cookie = head.iter().any(|h| h.eq_ignore_ascii_case("cookie: sid=1"));
                let (status, extra, body) = if first.starts_with("GET /login ") {
                    (
                        "302 Found",
                        "Location: /me\r\nSet-Cookie: sid=1\r\n",
                        String::new(),
                    )
                } else if first.starts_with("GET /me ") && cookie {
                    (
                        "200 OK",
                        "Content-Type: application/json; charset=UTF-8\r\n",
                        r#"{"user":"관리자"}"#.to_owned(),
                    )
                } else {
                    ("401 Unauthorized", "", String::new())
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        port
    }

    #[test]
    fn 요청_파일을_보내고_응답_창에_보이며_엔드포인트로_요청을_만든다() {
        use egui::accesskit::Role;

        let port = http_login_server();
        let dir = std::env::temp_dir().join(format!("ferrite-http-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::create_dir_all(dir.join("http")).unwrap();
        fs::write(
            dir.join("http").join(ferrite_http::env::PUBLIC),
            format!(r#"{{"dev": {{"base": "http://127.0.0.1:{port}"}}}}"#),
        )
        .unwrap();
        fs::write(
            dir.join("http").join(ferrite_http::env::PRIVATE),
            r#"{"dev": {"path": "/me"}}"#,
        )
        .unwrap();
        let file = dir.join("http").join("login.http");
        fs::write(
            &file,
            "### 로그인\nGET {{base}}/login\n\n### 내 정보\nGET {{base}}{{path}}\n>> out/me.json\n",
        )
        .unwrap();

        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.state_mut().open_file(file.clone());
        harness.run_ok();
        assert_eq!(
            harness.state().docs[0]
                .http_runs
                .as_ref()
                .map(|(_, l)| l.clone()),
            Some(vec![1, 4]),
            "요청 줄에 ▶"
        );

        // 쿠키가 없으면 401, 거터 ▶로 로그인하면 302를 따라가 쿠키와 함께 200을 받는다.
        let path = harness.state().docs[0].path.clone();
        harness.state_mut().on_gutter_click(path.clone(), 4, false);
        assert!(run_until(&mut harness, |app| app.http.done()));
        assert!(dock::is_shown(&harness.state().layout, Pane::Http));
        harness.get_by_label("401 Unauthorized");
        harness.state_mut().on_gutter_click(path.clone(), 2, false);
        harness.run_ok();
        assert!(
            !harness.state().http.running(),
            "▶가 아닌 줄은 보내지 않는다"
        );
        harness.state_mut().on_gutter_click(path, 1, false);
        assert!(run_until(&mut harness, |app| app.http.done()));
        harness.get_by_label("200 OK");
        harness.get_by_label("쿠키 1개 지우기");
        // 헤더 값은 한 줄로 보인다(좁은 열에서 몇 글자마다 꺾이지 않는다).
        harness.get_by_label_contains("헤더 (").click();
        harness.run_ok();
        let value = harness.get_by_label_contains("application/json").rect();
        assert!(value.height() < 24.0 && value.width() > 100.0, "{value}");
        harness.get_by_label("본문").click();
        harness.run_ok();

        // Ctrl+Enter: 커서가 든 요청(둘째)을 보낸다. 개인 환경 파일의 값도 채운다.
        harness
            .get_by_role_and_label(Role::MultilineTextInput, "login.http")
            .focus();
        harness.run_ok();
        {
            let doc = &mut harness.state_mut().docs[0];
            let pos = doc.buffer.line_col_to_pos(4, 3);
            doc.buffer.set_selection(Selection::caret(pos));
        }
        harness.key_press_modifiers(Modifiers::COMMAND, Key::Enter);
        assert!(run_until(&mut harness, |app| app.http.done()));
        assert!(
            !harness.state().docs[0].is_dirty(),
            "Ctrl+Enter는 줄을 나누지 않는다"
        );
        harness.get_by_label("200 OK");
        assert_eq!(
            harness.state().http.body(),
            Some("{\n  \"user\": \"관리자\"\n}")
        );
        // `>> out/me.json`: 앞의 401(빈 본문)이 그 파일에 썼으므로 번호를 붙인 파일에 받은 그대로 쓴다.
        // 앱은 연 파일의 정규화한 경로를 쓴다(CI의 임시 폴더는 macOS `/private/var`, Windows 짧은 이름).
        let saved = match harness.state().http.saved() {
            Some(Ok(path)) => path.clone(),
            other => panic!("저장하지 못함: {other:?}"),
        };
        assert!(
            saved.ends_with(Path::new("http").join("out").join("me-1.json")),
            "{}",
            saved.display()
        );
        assert_eq!(fs::read_to_string(&saved).unwrap(), r#"{"user":"관리자"}"#);
        assert_eq!(
            fs::read(dir.join("http").join("out").join("me.json")).unwrap(),
            b""
        );
        harness.get_by_label(&format!("응답 본문을 저장했습니다: {}", saved.display()));

        // 개인 환경 파일이 git에서 빠지지 않았으면 경고하고, 누르면 .gitignore에 더한다.
        harness.get_by_label(".gitignore에 더하기").click();
        harness.run_ok();
        assert!(ferrite_http::env::ignored_by_git(&dir));
        assert!(harness.query_by_label(".gitignore에 더하기").is_none());

        // 기록: 보낸 요청이 새것부터 남고, 고르면 그 응답을 다시 본다.
        assert_eq!(harness.state().http.history_len(), 3);
        harness
            .get_by_role_and_label(Role::ComboBox, "기록")
            .click();
        harness.run_ok();
        harness
            .get_by_role_and_label(Role::Button, "#1 401 GET 내 정보 · 방금")
            .click();
        harness.run_ok();
        harness.get_by_label("401 Unauthorized");
        assert_eq!(harness.state().http.body(), Some(""));
        // 파일 위에 줄을 더해도 이름으로 그 요청을 찾아 다시 보낸다(이제 쿠키가 있어 200).
        {
            let doc = &mut harness.state_mut().docs[0];
            doc.buffer.set_selection(Selection::caret(0));
            doc.buffer.insert("# 위에 더한 줄\n", Instant::now());
        }
        harness.get_by_label("다시 보내기").click();
        assert!(run_until(&mut harness, |app| app.http.done()));
        assert_eq!(harness.state().http.history_len(), 4);
        assert_eq!(
            harness.state().http.body(),
            Some("{\n  \"user\": \"관리자\"\n}")
        );
        harness.get_by_label("요청으로 가기").click();
        harness.run_ok();
        {
            let app = harness.state();
            let doc = &app.docs[app.active.unwrap()];
            assert!(doc.path.ends_with("login.http"));
            assert_eq!(
                doc.buffer.pos_to_line_col(doc.buffer.selection().head),
                (5, 0)
            );
        }
        harness.get_by_label("기록 지우기").click();
        harness.run_ok();
        assert_eq!(harness.state().http.history_len(), 0);
        harness.get_by_label(".http 파일에서 요청 줄의 ▶를 누르거나 Ctrl+Enter로 보냅니다");

        // 엔드포인트로 요청 만들기: 컨트롤러 파일 끝에 더하고, 다시 하면 더하지 않고 찾아간다.
        for _ in 0..2 {
            harness.state_mut().http_task = Some(crate::http_ui::Task::Make {
                controller: "BoardController".into(),
                path: "/board/save.do".into(),
                methods: "POST".into(),
            });
            harness.run_ok();
        }
        let app = harness.state();
        let doc = &app.docs[app.active.unwrap()];
        assert!(doc.path.ends_with("http/BoardController.http"));
        assert_eq!(
            doc.buffer.text(),
            "### BoardController /board/save.do\nPOST {{baseUrl}}/board/save.do\nContent-Type: application/x-www-form-urlencoded\n\n"
        );
        assert_eq!(
            doc.buffer.pos_to_line_col(doc.buffer.selection().head),
            (1, 0)
        );
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 요청_전과_응답_스크립트의_결과와_변수를_보이고_다음_요청에_쓴다() {
        let port = http_login_server();
        let dir = std::env::temp_dir().join(format!("ferrite-http-script-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("http")).unwrap();
        fs::write(
            dir.join("http").join(ferrite_http::env::PUBLIC),
            format!(r#"{{"dev": {{"base": "http://127.0.0.1:{port}"}}}}"#),
        )
        .unwrap();
        let file = dir.join("http").join("script.http");
        fs::write(
            &file,
            "### 로그인\nGET {{base}}/login\n\n> {%\nclient.global.set(\"user\", response.body.user);\nclient.global.set(\"next\", \"/me\");\nclient.test(\"관리자\", function () { client.assert(response.body.user === \"관리자\"); });\nclient.test(\"일부러 실패\", function () { client.assert(false, \"실패 메시지\"); });\nclient.log(\"받은 사용자\", response.body.user);\n%}\n\n### 내 정보\n< {% if (client.global.get(\"next\")) request.variables.set(\"path\", client.global.get(\"next\")); client.log(\"서명\", crypto.sha256().updateWithText(\"a\").digest().toHex().slice(0, 8)); %}\nGET {{base}}{{path}}\n",
        )
        .unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.state_mut().open_file(file.clone());
        harness.run_ok();
        let path = harness.state().docs[0].path.clone();
        assert_eq!(
            harness.state().docs[0]
                .http_runs
                .as_ref()
                .map(|(_, l)| l.clone()),
            Some(vec![1, 13]),
            "요청 전 스크립트 줄은 요청 줄이 아니다"
        );

        // 응답 스크립트가 정하기 전에는 요청 전 스크립트도 주소를 정하지 않아 채우지 못한다.
        harness.state_mut().on_gutter_click(path.clone(), 13, false);
        assert!(run_until(&mut harness, |app| app.http.done()));
        harness.run_ok();
        harness.get_by_label("채우지 못한 변수: path (환경 dev)");

        // 로그인 응답에서 값을 꺼내 변수로 두고, 테스트 결과를 센다.
        harness.state_mut().on_gutter_click(path.clone(), 1, false);
        assert!(run_until(&mut harness, |app| app.http.done()));
        harness.get_by_label("200 OK");
        harness.get_by_label("테스트 2개 중 1개 실패");
        assert_eq!(
            harness.state().http.globals(),
            &ferrite_http::Globals::from([
                ("next".to_owned(), "/me".to_owned()),
                ("user".to_owned(), "관리자".to_owned()),
            ])
        );
        harness.get_by_label("스크립트").click();
        harness.run_ok();
        harness.get_by_label("일부러 실패");
        harness.get_by_label("실패 메시지");
        harness.get_by_label("받은 사용자 관리자");

        // 다음 요청은 요청 전 스크립트가 응답 스크립트의 변수로 주소를 정한다.
        harness.state_mut().on_gutter_click(path, 13, false);
        assert!(run_until(&mut harness, |app| app.http.done()));
        harness.run_ok();
        harness.get_by_label("200 OK");
        harness.get_by_label(&format!("GET http://127.0.0.1:{port}/me · 환경 dev"));
        assert_eq!(
            harness.state().http.body(),
            Some("{\n  \"user\": \"관리자\"\n}")
        );
        harness.get_by_label("스크립트").click();
        harness.run_ok();
        harness.get_by_label("서명 ca978112");
        assert!(
            harness.query_by_label("응답 스크립트").is_none(),
            "요청 전 스크립트만 돌렸으면 이름을 달지 않는다"
        );

        harness.get_by_label("변수 2개 지우기").click();
        harness.run_ok();
        assert!(harness.state().http.globals().is_empty());
        assert!(harness.query_by_label("변수 2개 지우기").is_none());
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 어댑터에서_받은_화면_스크립트는_읽기_전용으로_연다() {
        use egui::accesskit::Role;

        let dir =
            std::env::temp_dir().join(format!("ferrite-readonly-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("list.do_5_9.html");
        let text = "<script>\ntick();\n</script>\n";
        fs::write(&file, text).unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1000.0, 700.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(file.clone())));
        harness.run_ok();
        let path = harness.state().docs[0].path.clone();
        harness.state_mut().debugger.mark_stored(path);
        harness.get_by_role(Role::MultilineTextInput).focus();
        harness.run_ok();
        // 글자·지우기·줄 나누기는 버리고, 움직임은 받는다.
        harness.get_by_role(Role::MultilineTextInput).type_text("x");
        harness.key_press(Key::Backspace);
        harness.key_press(Key::Enter);
        harness.run_ok();
        harness.key_press(Key::ArrowDown);
        harness.run_ok();
        let doc = &harness.state().docs[0];
        assert_eq!(doc.buffer.text(), text);
        assert!(!doc.is_dirty());
        assert_eq!(doc.buffer.pos_to_line_col(doc.buffer.selection().head).0, 1);
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 웹_프로젝트의_스크립트에_jsconfig가_없으면_만들자고_한다() {
        let dir =
            std::env::temp_dir().join(format!("ferrite-jsconfig-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let js = dir.join("src/main/webapp/js");
        fs::create_dir_all(&js).unwrap();
        fs::write(js.join("board.js"), "$.ajax({});\n").unwrap();
        fs::write(js.join("list.js"), "$('#a').val();\n").unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 700.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.state_mut().open_file(js.join("board.js"));
        harness.run_ok();
        // 닫으면 그 프로젝트에서는 다시 묻지 않는다(다른 문서도).
        harness.get_by_label("닫기").click();
        harness.run_ok();
        assert!(harness.query_by_label("jsconfig.json 만들기").is_none());
        harness.state_mut().open_file(js.join("list.js"));
        harness.run_ok();
        assert!(harness.query_by_label("jsconfig.json 만들기").is_none());

        harness.state_mut().jsconfig_dismissed.clear();
        harness.run_ok();
        harness.get_by_label("jsconfig.json 만들기").click();
        harness.run_ok();
        let text = fs::read_to_string(dir.join("jsconfig.json")).unwrap();
        assert_eq!(
            text,
            ferrite_core::web::jsconfig_text(&dir, "src/main/webapp")
        );
        assert!(harness.query_by_label("jsconfig.json 만들기").is_none());
        assert!(
            harness
                .state()
                .status
                .contains("jsconfig.json을 만들었습니다")
        );

        // 하위 웹 프로젝트의 스크립트면 그 폴더에 만든다.
        fs::remove_file(dir.join("jsconfig.json")).unwrap();
        let backend = dir.join("backend");
        fs::create_dir_all(backend.join("WebContent/js")).unwrap();
        fs::write(backend.join("WebContent/js/save.js"), "save();\n").unwrap();
        harness
            .state_mut()
            .open_file(backend.join("WebContent/js/save.js"));
        harness.run_ok();
        harness.get_by_label("jsconfig.json 만들기").click();
        harness.run_ok();
        assert_eq!(
            fs::read_to_string(backend.join("jsconfig.json")).unwrap(),
            ferrite_core::web::jsconfig_text(&backend, "WebContent")
        );
        assert!(!dir.join("jsconfig.json").exists());
        let status = &harness.state().status;
        assert!(
            status.contains("(backend/WebContent의 스크립트)"),
            "{status}"
        );
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 테스트_결과를_트리로_보이고_실패_스택의_테스트_줄로_간다() {
        let dir = std::env::temp_dir().join(format!("ferrite-tests-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let java = dir.join("src/test/java/com/example/board");
        fs::create_dir_all(&java).unwrap();
        fs::write(dir.join("pom.xml"), "<project/>").unwrap();
        let source: String = (1..=30).map(|i| format!("// {i}\n")).collect();
        fs::write(java.join("CalcTest.java"), &source).unwrap();
        let report = r#"<testsuite name="com.example.board.CalcTest">
  <testcase name="adds" classname="com.example.board.CalcTest" time="0.022"/>
  <testcase name="addsWrong" classname="com.example.board.CalcTest" time="0.004">
    <failure message="더하기 ==&gt; expected: &lt;4&gt; but was: &lt;3&gt;"><![CDATA[org.opentest4j.AssertionFailedError: 더하기
	at org.junit.jupiter.api.Assertions.assertEquals(Assertions.java:563)
	at com.example.board.CalcTest.addsWrong(CalcTest.java:16)
]]></failure>
  </testcase>
</testsuite>"#;
        let cases = ferrite_core::test_report::parse_junit(report).unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 1000.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        let config = ferrite_core::run::RunConfig {
            name: "mvn test".into(),
            command: "mvn test".into(),
            cwd: None,
            env: Default::default(),
        };
        {
            let app = harness.state_mut();
            app.tests.show_results(config, dir.clone(), cases, "");
            dock::show(&mut app.layout, Pane::Tests);
        }
        harness.run_ok();
        // 실패가 있는 묶음은 펼쳐 두고, 실패를 골라 사유를 보인다.
        harness.get_by_label("com.example.board.CalcTest (실패 1/2)");
        harness.get_by_label("adds  0.022초");
        harness.get_by_label("더하기 ==> expected: <4> but was: <3>");
        assert!(harness.query_by_label("실패만 다시").is_some());
        // 스택의 테스트 줄을 누르면 그 파일의 그 줄로 간다(라이브러리 프레임이 아니라).
        harness
            .get_by_label("at com.example.board.CalcTest.addsWrong(CalcTest.java:16)")
            .click();
        harness.run_ok();
        let app = harness.state();
        let doc = &app.docs[app.active.unwrap()];
        assert!(
            doc.path.ends_with("CalcTest.java"),
            "{}",
            doc.path.display()
        );
        assert_eq!(
            doc.buffer.pos_to_line_col(doc.buffer.selection().head).0,
            15
        );
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 커서의_rust_테스트를_돌려_결과를_보이고_실패한_줄로_간다() {
        let dir = std::env::temp_dir().join(format!("ferrite-cargo-ui-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .unwrap();
        let file = dir.join("src/lib.rs");
        fs::write(
            &file,
            "#[cfg(test)]\nmod tests {\n    #[test]\n    fn 틀린다() {\n        assert_eq!(1 + 2, 4, \"합\");\n    }\n\n    #[test]\n    fn 맞는다() {}\n}\n",
        )
        .unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1400.0, 1000.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        isolate_servers(&mut harness, &dir.join("servers"));
        harness.state_mut().open_file(file);
        harness.run_ok();
        {
            let doc = &mut harness.state_mut().docs[0];
            let pos = doc.buffer.line_col_to_pos(4, 10);
            doc.buffer.set_selection(Selection::caret(pos));
        }
        harness.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::F10);
        // 돌기 시작한 것은 묻지 않는다. 느린 PC에서는 화면을 그리는 사이에 끝난다. 시작하지 못했으면 아래 결과가 없다.
        harness.run_ok();
        assert!(run_until_slow(&mut harness, |app| !app.tests.is_running()));
        harness.run_ok();
        // 커서의 테스트만 돌았고 묶음은 패키지와 모듈이다.
        assert!(
            harness.query_by_label("demo::tests (실패 1/1)").is_some(),
            "{}",
            harness.state().tests.report()
        );
        harness.get_by_label("assertion `left == right` failed: 합");
        assert!(harness.query_by_label_contains("맞는다").is_none());
        harness.get_by_label_contains("panicked at src").click();
        harness.run_ok();
        let app = harness.state();
        let doc = &app.docs[app.active.unwrap()];
        assert!(doc.path.ends_with("lib.rs"), "{}", doc.path.display());
        assert_eq!(doc.buffer.pos_to_line_col(doc.buffer.selection().head).0, 4);
        drop(harness);
        remove_project(&dir);
    }

    /// 첫 `launch` 요청의 인자를 보내는 가짜 디버그 어댑터(TCP). 주소와 받는 쪽을 돌려준다.
    fn fake_adapter() -> (
        std::net::SocketAddr,
        std::sync::mpsc::Receiver<serde_json::Value>,
    ) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, launched) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            loop {
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    if let Some(value) = line.strip_prefix("Content-Length:") {
                        length = value.trim().parse().unwrap();
                    } else if line.trim().is_empty() {
                        break;
                    }
                }
                let mut body = vec![0; length];
                if reader.read_exact(&mut body).is_err() {
                    return;
                }
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let command = request["command"].as_str().unwrap_or_default().to_owned();
                if command == "launch" {
                    let _ = tx.send(request["arguments"].clone());
                }
                let response = serde_json::json!({
                    "seq": 1, "type": "response", "request_seq": request["seq"],
                    "success": true, "command": command, "body": {},
                })
                .to_string();
                if write!(
                    stream,
                    "Content-Length: {}\r\n\r\n{response}",
                    response.len()
                )
                .is_err()
                {
                    return;
                }
            }
        });
        (address, launched)
    }

    #[test]
    fn 커서의_rust_테스트를_빌드한_실행_파일로_디버거에_띄운다() {
        let dir = std::env::temp_dir().join(format!("ferrite-cargo-debug-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::create_dir_all(dir.join(".ferrite")).unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .unwrap();
        let file = dir.join("src/lib.rs");
        fs::write(
            &file,
            "#[test]\nfn 더한다() {\n    assert_eq!(1 + 2, 3);\n}\n",
        )
        .unwrap();
        // 설치한 codelldb 대신 가짜 어댑터에 붙는다(사용자 어댑터가 먼저다).
        let (address, launched) = fake_adapter();
        fs::write(
            dir.join(ferrite_core::debug_config::CUSTOM_FILE),
            format!("[[adapter]]\nname = \"codelldb\"\naddress = \"{address}\"\n"),
        )
        .unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1400.0, 1000.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        isolate_servers(&mut harness, &dir.join("servers"));
        harness.state_mut().open_file(file);
        harness.run_ok();
        {
            let doc = &mut harness.state_mut().docs[0];
            let pos = doc.buffer.line_col_to_pos(2, 4);
            doc.buffer.set_selection(Selection::caret(pos));
        }
        harness.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::F9);
        let mut arguments = None;
        assert!(
            run_until_slow(&mut harness, |_| {
                if arguments.is_none() {
                    arguments = launched.try_recv().ok();
                }
                arguments.is_some()
            }),
            "{}\n{}",
            harness.state().status,
            harness.state().debugger.console()
        );
        let arguments = arguments.unwrap();
        let program = Path::new(arguments["program"].as_str().unwrap());
        assert!(program.is_file(), "{arguments}");
        assert!(
            arguments["args"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a == "더한다"),
            "{arguments}"
        );
        let console = harness.state().debugger.console();
        assert!(
            console.contains("[빌드: ") && !console.contains("\"reason\""),
            "{console}"
        );
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 결과_트리는_display_name의_표시_이름을_보인다() {
        let dir =
            std::env::temp_dir().join(format!("ferrite-tests-display-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let java = dir.join("src/test/java/demo");
        let results = dir.join("build/test-results/test");
        fs::create_dir_all(&java).unwrap();
        fs::create_dir_all(&results).unwrap();
        fs::write(dir.join("settings.gradle"), "rootProject.name = 'calc'\n").unwrap();
        fs::write(
            java.join("CalcTest.java"),
            "package demo;\n\n@DisplayName(\"계산기\")\nclass CalcTest {\n    @Test\n    @DisplayName(\"두 수를 더한다\")\n    void adds() {}\n\n    @Test\n    void plain() {}\n}\n",
        )
        .unwrap();
        // Gradle 9.2가 적는 꼴: 테스트 이름에 표시 이름.
        let report = results.join("TEST-demo.CalcTest.xml");
        fs::write(
            &report,
            r#"<testsuite name="계산기"><testcase name="두 수를 더한다" classname="demo.CalcTest" time="0.010"><failure message="틀림">틀림</failure></testcase><testcase name="plain()" classname="demo.CalcTest" time="0.002"/></testsuite>"#,
        )
        .unwrap();
        let cases = ferrite_core::test_report::read_report(&report).unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 1000.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        let config = ferrite_core::run::RunConfig {
            name: "gradle test".into(),
            command: "gradle test".into(),
            cwd: None,
            env: Default::default(),
        };
        {
            let app = harness.state_mut();
            app.tests.show_results(config, dir.clone(), cases, "");
            dock::show(&mut app.layout, Pane::Tests);
        }
        harness.run_ok();
        // 묶음·테스트는 표시 이름으로 보이고, 고른 실패의 상세에는 거르는 진짜 이름도 적힌다.
        harness.get_by_label("계산기 (실패 1/2)");
        harness.get_by_label("두 수를 더한다  0.010초");
        harness.get_by_label("plain()  0.002초");
        harness.get_by_label("demo.CalcTest.adds()");
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 한글_경로에서_gradle이_테스트_클래스를_찾지_못하면_까닭과_해법을_알린다() {
        let dir =
            std::env::temp_dir().join(format!("ferrite-tests-자바 게시판-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("settings.gradle.kts"), "").unwrap();
        // Windows·JDK 21·Gradle 9.2.0이 실제로 남긴 보고서의 꼴.
        let report = r#"<testsuite name="Gradle Test Executor 1">
  <testcase name="failed to execute tests" classname="Gradle Test Executor 1" time="0.105">
    <failure message="org.gradle.api.internal.tasks.testing.TestSuiteExecutionException: Could not execute test class 'com.example.board.CalcTest'."><![CDATA[org.gradle.api.internal.tasks.testing.TestSuiteExecutionException: Could not execute test class 'com.example.board.CalcTest'.
Caused by: java.lang.ClassNotFoundException: com.example.board.CalcTest
]]></failure>
  </testcase>
</testsuite>"#;
        let cases = ferrite_core::test_report::parse_junit(report).unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 1000.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        let config = ferrite_core::run::RunConfig {
            name: "gradle test".into(),
            command: "gradle test".into(),
            cwd: None,
            env: Default::default(),
        };
        {
            let app = harness.state_mut();
            app.tests.show_results(config, dir.clone(), cases, "");
            dock::show(&mut app.layout, Pane::Tests);
        }
        harness.run_ok();
        harness.get_by_label("Gradle Test Executor 1 (실패 1/1)");
        assert_eq!(
            harness
                .query_by_label(crate::test_ui::GRADLE_PATH_PROBLEM)
                .is_some(),
            cfg!(windows),
            "Windows에서만 생기는 일이다"
        );
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 한글_gradle_홈이면_테스트_jvm이_뜨지_못한_까닭과_해법을_알린다() {
        // 프로젝트 경로는 영문이고 Gradle 홈만 한글이다(Windows 사용자 이름이 한글일 때).
        let dir =
            std::env::temp_dir().join(format!("ferrite-tests-gradle-home-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("settings.gradle.kts"), "").unwrap();
        // Windows·JDK 21·Gradle 9.2.0이 실제로 남긴 보고서의 꼴. 까닭은 출력에만 나온다.
        let report = r#"<testsuite name="Gradle Test Run :app:test">
  <testcase name="failed to execute tests" classname="Gradle Test Run :app:test" time="0.514">
    <failure message="org.gradle.process.ProcessExecutionException: Process 'Gradle Test Executor 1' finished with non-zero exit value 1">org.gradle.process.ProcessExecutionException: Process 'Gradle Test Executor 1' finished with non-zero exit value 1</failure>
  </testcase>
</testsuite>"#;
        let output = "Could not write standard input to Gradle Test Executor 1.\n오류: java.lang.ClassNotFoundException: worker.org.gradle.process.internal.worker.GradleWorkerMain\n";
        let cases = ferrite_core::test_report::parse_junit(report).unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 1000.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        harness.run_ok();
        let home = r"C:\Users\홍길동\.gradle";
        let config = ferrite_core::run::RunConfig {
            name: "gradle test".into(),
            command: "gradle test".into(),
            cwd: None,
            env: [("GRADLE_USER_HOME".to_owned(), home.to_owned())].into(),
        };
        {
            let app = harness.state_mut();
            app.tests.show_results(config, dir.clone(), cases, output);
            dock::show(&mut app.layout, Pane::Tests);
        }
        harness.run_ok();
        harness.get_by_label("Gradle Test Run :app:test (실패 1/1)");
        let text = crate::test_ui::path_problem_text(
            &ferrite_core::test_report::GradlePathProblem::Home(home.into()),
        );
        assert!(
            text.contains(home) && text.contains("GRADLE_USER_HOME"),
            "{text}"
        );
        assert_eq!(
            harness.query_by_label(&text).is_some(),
            cfg!(windows),
            "Windows에서만 생기는 일이다"
        );
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 정적_분석_sarif를_불러와_파일별로_보이고_줄로_가며_바뀌면_다시_읽는다() {
        let dir = std::env::temp_dir().join(format!("ferrite-sarif-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let java = dir.join("src/main/java/com/example/board");
        fs::create_dir_all(&java).unwrap();
        fs::create_dir_all(dir.join("target")).unwrap();
        let source: String = (1..=16).map(|i| format!("    line{i}();\n")).collect();
        fs::write(java.join("Board.java"), &source).unwrap();
        // SpotBugs가 쓰는 꼴: 원본 폴더 기준 경로, 규칙의 메시지 틀과 인자.
        let sarif = |results: &str| {
            format!(
                r#"{{"version": "2.1.0", "runs": [{{"tool": {{"driver": {{"name": "SpotBugs", "rules": [
                  {{"id": "NP_ALWAYS_NULL", "messageStrings": {{"default": {{"text": "Null pointer dereference of {{0}} in {{1}}."}}}}}},
                  {{"id": "ES_COMPARING_PARAMETER_STRING_WITH_EQ", "messageStrings": {{"default": {{"text": "Comparison of String parameter using == or != in {{0}}."}}}}}}
                ]}}}}, "results": [{results}]}}]}}"#
            )
        };
        let np = r#"{"ruleId": "NP_ALWAYS_NULL", "ruleIndex": 0, "level": "error", "message": {"id": "default", "text": "Null pointer dereference", "arguments": ["s", "Board.length(String)"]}, "locations": [{"physicalLocation": {"artifactLocation": {"uri": "com/example/board/Board.java"}, "region": {"startLine": 12}}}]}"#;
        let es = r#"{"ruleId": "ES_COMPARING_PARAMETER_STRING_WITH_EQ", "ruleIndex": 1, "level": "warning", "message": {"id": "default", "arguments": ["Board.same(String)"]}, "locations": [{"physicalLocation": {"artifactLocation": {"uri": "com/example/board/Board.java"}, "region": {"startLine": 7}}}]}"#;
        let report = dir.join("target/spotbugsSarif.json");
        fs::write(&report, sarif(&format!("{np}, {es}"))).unwrap();

        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 1000.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        {
            let app = harness.state_mut();
            app.problems_view = ProblemsView::Sarif;
            dock::show(&mut app.layout, Pane::Problems);
        }
        harness.run_ok();
        harness.get_by_label("불러오기").click();
        harness.run_ok();
        harness.get_by_label("src/main/java/com/example/board/Board.java (2)");
        let row =
            "12:1  [오류] NP_ALWAYS_NULL: Null pointer dereference of s in Board.length(String).";
        harness.get_by_label(row).click();
        harness.run_ok();
        {
            let app = harness.state();
            let doc = &app.docs[app.active.unwrap()];
            assert!(doc.path.ends_with("Board.java"), "{}", doc.path.display());
            assert_eq!(
                doc.buffer.pos_to_line_col(doc.buffer.selection().head),
                (11, 0)
            );
            // 열린 파일에는 물결선(들여쓰기를 뺀 그 줄의 글자)으로도 보이고, 상태바 개수에 들어간다.
            let ranges: Vec<_> = doc
                .analysis_problems
                .iter()
                .map(|p| p.range.clone())
                .collect();
            let line7 = doc.buffer.line_col_to_pos(6, 4);
            assert_eq!(ranges[0], line7..line7 + 8);
            assert_eq!(doc.analysis_problems.len(), 2);
        }
        harness.get_by_label("오류 1 · 경고 1");

        // 분석을 다시 돌려 SARIF가 바뀌면 다시 읽는다(1초마다 본다).
        std::thread::sleep(std::time::Duration::from_millis(1100));
        fs::write(&report, sarif(es)).unwrap();
        assert!(
            run_until(&mut harness, |app| app.sarif.findings().len() == 1),
            "바뀐 SARIF를 다시 읽지 않음"
        );
        harness.run_ok();
        let app = harness.state();
        assert_eq!(app.docs[app.active.unwrap()].analysis_problems.len(), 1);
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn egov_룰셋_넣기는_룰셋_파일을_쓰고_pom의_pmd_플러그인에_적는다() {
        let dir =
            std::env::temp_dir().join(format!("ferrite-egov-pmd-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // egov 템플릿처럼 설정 없는 maven-pmd-plugin.
        let pom = "<project>\n\t<build>\n\t\t<plugins>\n\t\t\t<plugin>\n\t\t\t\t<artifactId>maven-pmd-plugin</artifactId>\n\t\t\t</plugin>\n\t\t</plugins>\n\t</build>\n</project>\n";
        fs::write(dir.join("pom.xml"), pom).unwrap();

        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 1000.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        {
            let app = harness.state_mut();
            app.problems_view = ProblemsView::Sarif;
            dock::show(&mut app.layout, Pane::Problems);
        }
        harness.run_ok();
        harness.get_by_label("egov 룰셋 넣기").click();
        harness.run_ok();
        harness.get_by_label(
            "egov 룰셋: egov-inspection-rules.xml을 넣었습니다. pom.xml에 룰셋을 적었습니다. \
             PMD를 돌린 뒤 SARIF를 불러오세요.",
        );
        assert_eq!(
            fs::read_to_string(dir.join("egov-inspection-rules.xml")).unwrap(),
            ferrite_core::egov_pmd::RULESET
        );
        assert!(
            fs::read_to_string(dir.join("pom.xml"))
                .unwrap()
                .contains("<ruleset>${basedir}/egov-inspection-rules.xml</ruleset>")
        );
        // 다시 누르면 고치지 않는다.
        harness.get_by_label("egov 룰셋 넣기").click();
        harness.run_ok();
        harness.get_by_label(
            "egov 룰셋: 있는 egov-inspection-rules.xml은 그대로 두었습니다. pom.xml은 이미 이 \
             룰셋을 씁니다. PMD를 돌린 뒤 SARIF를 불러오세요.",
        );
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn egov_룰셋은_하위_프로젝트를_골라_그_폴더와_pom에_넣는다() {
        use egui::accesskit::Role;
        let dir =
            std::env::temp_dir().join(format!("ferrite-egov-pmd-sub-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        // 여러 모듈을 묶는 pom(소스 없음)과 모듈 둘.
        fs::create_dir_all(&dir).unwrap();
        let parent = "<project>\n  <modules>\n    <module>core</module>\n    <module>web</module>\n  </modules>\n</project>\n";
        fs::write(dir.join("pom.xml"), parent).unwrap();
        for module in ["core", "web"] {
            fs::create_dir_all(dir.join(module).join("src/main/java")).unwrap();
            fs::write(
                dir.join(module).join("pom.xml"),
                "<project>\n  <artifactId>m</artifactId>\n</project>\n",
            )
            .unwrap();
        }
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 1000.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        {
            let app = harness.state_mut();
            app.problems_view = ProblemsView::Sarif;
            dock::show(&mut app.layout, Pane::Problems);
        }
        harness.run_ok();
        harness.get_by_label("egov 룰셋 넣기…").click();
        harness.run_ok();
        harness.get_by_role_and_label(Role::Button, "web").click();
        harness.run_ok();
        harness.get_by_label(
            "egov 룰셋(web): egov-inspection-rules.xml을 넣었습니다. pom.xml에 룰셋을 적었습니다. \
             그 폴더에서 PMD를 돌린 뒤 SARIF를 불러오세요.",
        );
        assert!(dir.join("web/egov-inspection-rules.xml").is_file());
        assert!(
            fs::read_to_string(dir.join("web/pom.xml"))
                .unwrap()
                .contains("<ruleset>${basedir}/egov-inspection-rules.xml</ruleset>")
        );
        // 다른 모듈과 묶는 pom은 그대로다.
        assert!(!dir.join("egov-inspection-rules.xml").exists());
        assert!(!dir.join("core/egov-inspection-rules.xml").exists());
        assert_eq!(fs::read_to_string(dir.join("pom.xml")).unwrap(), parent);
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 취약점_오프라인_db로_의존성을_검사해_줄로_가고_물결선을_보인다() {
        use std::io::Write;

        let dir = std::env::temp_dir().join(format!("ferrite-vuln-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("requirements.txt"),
            "flask==2.0.0\nDjango==3.2.0\n",
        )
        .unwrap();
        fs::write(
            dir.join("Cargo.lock"),
            "[[package]]\nname = \"smallvec\"\nversion = \"1.6.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
        )
        .unwrap();
        // PyPI DB만 들인다(crates.io는 없어 검사하지 않았다고 알린다).
        let db = dir.join(".osv");
        let source = dir.join("pypi-all.zip");
        let mut zip = zip::ZipWriter::new(fs::File::create(&source).unwrap());
        zip.start_file(
            "GHSA-rxjp-mfm9-w4wr.json",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(
            br#"{"id": "GHSA-rxjp-mfm9-w4wr", "aliases": ["CVE-2021-31542"], "summary": "Path Traversal in Django",
                "database_specific": {"severity": "HIGH"},
                "affected": [{"package": {"ecosystem": "PyPI", "name": "Django"},
                  "ranges": [{"type": "ECOSYSTEM", "events": [{"introduced": "3.2"}, {"fixed": "3.2.1"}]}]}]}"#,
        )
        .unwrap();
        zip.finish().unwrap();

        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 1000.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        {
            let app = harness.state_mut();
            app.vuln.db_dir = Some(db.clone());
            app.vuln.set_online(false);
            app.problems_view = ProblemsView::Vuln;
            dock::show(&mut app.layout, Pane::Problems);
        }
        // 받아 둔 묶음을 들이면(따로 스레드) 패키지별 색인도 만든다.
        let ctx = harness.ctx.clone();
        let vuln = &mut harness.state_mut().vuln;
        vuln.import_for_test(&ctx, ferrite_core::vuln::Ecosystem::PyPI, &source);
        vuln.wait_database();
        assert_eq!(vuln.status_text(), Some("PyPI DB를 들였습니다"));
        assert!(db.join("PyPI/all.zip").is_file() && db.join("PyPI/all.index").is_file());
        harness.run_ok();
        harness.get_by_label("검사").click();
        assert!(
            run_until(&mut harness, |app| !app.vuln.is_scanning()),
            "검사가 끝나지 않음"
        );
        harness.run_ok();
        harness.get_by_label("의존성 3개 · 취약 1건(높음 1) · 오프라인 DB");
        harness.get_by_label("crates.io DB가 없어 의존성 1개를 검사하지 않았습니다");
        harness.get_by_label("requirements.txt (1)");
        harness
            .get_by_label("2  [높음] CVE-2021-31542 · django 3.2.0 → 3.2.1")
            .click();
        harness.run_ok();
        let app = harness.state();
        let doc = &app.docs[app.active.unwrap()];
        assert!(
            doc.path.ends_with("requirements.txt"),
            "{}",
            doc.path.display()
        );
        assert_eq!(
            doc.buffer.pos_to_line_col(doc.buffer.selection().head),
            (1, 0)
        );
        // 그 줄의 글자에 물결선을 긋고 상태바 개수에 들어간다.
        let line = doc.buffer.line_col_to_pos(1, 0);
        assert_eq!(doc.analysis_problems.len(), 1);
        assert_eq!(doc.analysis_problems[0].range, line..line + 13);
        assert!(
            doc.analysis_problems[0]
                .message
                .contains("(3.2.1에서 고침)")
        );
        harness.get_by_label("오류 1 · 경고 0");
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn eclipse_배치로_줄을_지우고_복제하고_줄로_가며_단축키_목록을_본다() {
        use egui::accesskit::Role;

        let dir = std::env::temp_dir().join(format!("ferrite-keys-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        fs::write(&file, "one\ntwo\nthree\n").unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1000.0, 700.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(file.clone())));
        harness.state_mut().keys = Keymap::new(settings::Keymap::Eclipse, &Default::default());
        harness.run();
        // 에디터 전용 명령은 에디터에 포커스가 있을 때만 받는다.
        harness.key_press_modifiers(Modifiers::COMMAND, Key::D);
        harness.run();
        assert_eq!(harness.state().docs[0].buffer.text(), "one\ntwo\nthree\n");
        harness.get_by_role(Role::MultilineTextInput).focus();
        harness.run();
        harness.key_press_modifiers(Modifiers::COMMAND, Key::D);
        harness.run();
        assert_eq!(harness.state().docs[0].buffer.text(), "two\nthree\n");
        harness.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::ALT), Key::ArrowDown);
        harness.run();
        {
            let buffer = &harness.state().docs[0].buffer;
            assert_eq!(buffer.text(), "two\ntwo\nthree\n");
            assert_eq!(buffer.pos_to_line_col(buffer.selection().head), (1, 0));
        }

        // 줄로 가기(Eclipse Ctrl+L): 지금 줄을 채워 두고, 범위 밖은 오류.
        harness.key_press_modifiers(Modifiers::COMMAND, Key::L);
        harness.run();
        let field = |h: &Harness<'_, FerriteApp>| {
            h.get_by_role_and_label(Role::TextInput, "줄 번호 (1~4)")
                .value()
                .unwrap_or_default()
        };
        assert_eq!(field(&harness), "2");
        harness.key_press_modifiers(Modifiers::COMMAND, Key::A);
        harness
            .get_by_role_and_label(Role::TextInput, "줄 번호 (1~4)")
            .type_text("9");
        harness.key_press(Key::Enter);
        harness.run();
        harness.get_by_label("1~4 사이의 줄 번호를 입력하세요");
        harness.key_press_modifiers(Modifiers::COMMAND, Key::A);
        harness
            .get_by_role_and_label(Role::TextInput, "줄 번호 (1~4)")
            .type_text("3");
        harness.key_press(Key::Enter);
        harness.run();
        assert!(harness.state().name_prompt.is_none());
        {
            let buffer = &harness.state().docs[0].buffer;
            assert_eq!(buffer.pos_to_line_col(buffer.selection().head), (2, 0));
        }

        // 단축키 목록(Ctrl+Shift+L): 배치와 명령 이름·키.
        harness.key_press_modifiers(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::L);
        harness.run();
        harness.get_by_label("배치: Eclipse");
        harness.get_by_label("edit.deleteLine");
        harness.get_by_label("F11, F8");
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn editorconfig로_들여쓰기와_줄바꿈을_정하고_저장할_때_끝_공백과_마지막_줄바꿈을_맞춘다() {
        let dir = std::env::temp_dir().join(format!("ferrite-ec-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join(".editorconfig"),
            "root = true\n[*]\nend_of_line = crlf\ntrim_trailing_whitespace = true\n\
             insert_final_newline = true\n[*.java]\nindent_style = space\nindent_size = 2\n",
        )
        .unwrap();
        // 파일은 공백 4칸 들여쓰기, LF, 끝 공백, 마지막 줄바꿈 없음
        let file = dir.join("src/A.java");
        fs::write(&file, "class A {  \n    int x;\t\n}").unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1000.0, 700.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(file.clone())));
        harness.run();
        {
            let doc = &harness.state().docs[0];
            assert_eq!(
                doc.indent,
                Indent::Spaces(2),
                "EditorConfig가 감지보다 앞선다"
            );
            assert_eq!(doc.line_ending, LineEnding::CrLf);
            assert!(!doc.is_dirty(), "열기만 해서는 고치지 않는다");
        }
        harness.get_by_label("공백: 2");
        harness.key_press_modifiers(Modifiers::COMMAND, Key::S);
        harness.run();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "class A {\r\n    int x;\r\n}\r\n"
        );
        // 저장할 때 고친 것은 버퍼에도 있고 실행 취소할 수 있다.
        assert_eq!(
            harness.state().docs[0].buffer.text(),
            "class A {\n    int x;\n}\n"
        );
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn todo_목록을_모으고_저장_시_작업을_돌려_결과를_알린다() {
        let dir = std::env::temp_dir().join(format!("ferrite-todo-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("web")).unwrap();
        fs::create_dir_all(dir.join(".ferrite")).unwrap();
        fs::write(
            dir.join("A.java"),
            "class A {\n    // TODO: 고치기\n    int todo; // 소문자는 아님\n}\n",
        )
        .unwrap();
        fs::write(dir.join("web/b.js"), "/* FIXME 이것 */\nvar TODOS = 1;\n").unwrap();
        fs::write(
            dir.join(".ferrite/run.toml"),
            "[[on_save]]\nname = \"출력 만들기\"\npattern = \"*.txt\"\n\
             command = \"echo ok> ${fileBasenameNoExtension}.out\"\n\n\
             [[on_save]]\nname = \"실패하는 작업\"\npattern = \"*.md\"\ncommand = \"exit 3\"\n",
        )
        .unwrap();
        fs::write(dir.join("note.txt"), "x").unwrap();
        fs::write(dir.join("bad.md"), "y").unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(dir.clone())));
        // TODO 목록은 기본 키가 없다. 설정으로 준 키로 연다.
        let keys = std::collections::BTreeMap::from([(
            "search.todo".to_owned(),
            settings::Keys::One("F1".into()),
        )]);
        harness.state_mut().keys = Keymap::new(settings::Keymap::Default, &keys);
        harness.run();
        harness.key_press(Key::F1);
        wait_for_label(&mut harness, "파일 2개에서 2개 찾음");
        harness.get_by_label_contains("2: // TODO: 고치기");
        harness.get_by_label_contains("1: /* FIXME 이것 */");

        // 저장하면 맞는 작업을 숨겨 돌리고 끝나면 상태바에 알린다.
        let root = harness.state().tree.as_ref().unwrap().root().to_path_buf();
        harness.state_mut().open_file(root.join("note.txt"));
        harness.run();
        harness.key_press_modifiers(Modifiers::COMMAND, Key::S);
        // "저장 시 작업 중"은 작업이 빨리 끝나면 같은 run 안에서 "완료"로 바뀌므로 끝난 것만 본다.
        assert!(
            run_until(&mut harness, |app| app.status
                == "저장 시 작업 완료: 출력 만들기"),
            "{}",
            harness.state().status
        );
        assert_eq!(
            fs::read_to_string(root.join("note.out")).unwrap().trim(),
            "ok"
        );
        harness.state_mut().open_file(root.join("bad.md"));
        harness.run();
        harness.key_press_modifiers(Modifiers::COMMAND, Key::S);
        assert!(
            run_until(&mut harness, |app| app
                .status
                .starts_with("저장 시 작업 실패: 실패하는 작업(")),
            "{}",
            harness.state().status
        );
        drop(harness);
        remove_project(&dir);
    }

    /// MCP 서버에 JSON-RPC 요청 하나를 보내 HTTP 응답을 통째로 받는다(에이전트처럼).
    fn mcp_post(
        address: std::net::SocketAddr,
        token: &str,
        body: &serde_json::Value,
    ) -> std::io::Result<String> {
        use std::io::{Read, Write};
        let body = body.to_string();
        let mut stream =
            std::net::TcpStream::connect_timeout(&address, std::time::Duration::from_secs(1))?;
        stream.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
        write!(
            stream,
            "POST /mcp HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {token}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        Ok(response)
    }

    /// MCP 서버에 JSON-RPC 요청 하나를 보내 응답 본문을 받는다.
    fn mcp_call(
        address: std::net::SocketAddr,
        token: &str,
        body: serde_json::Value,
    ) -> serde_json::Value {
        let response = mcp_post(address, token, &body).unwrap();
        let (_, body) = response.split_once("\r\n\r\n").unwrap();
        serde_json::from_str(body).unwrap()
    }

    #[test]
    fn mcp로_에이전트가_열린_파일의_저장_안_한_내용과_활성_에디터와_디버거_상태를_읽는다() {
        use egui::accesskit::Role;
        use serde_json::json;

        let dir = std::env::temp_dir().join(format!("ferrite-mcp-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("A.java");
        fs::write(&file, "class A {}\n").unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1000.0, 700.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(file.clone())));
        harness.state_mut().mcp.start(0).unwrap();
        harness.run();
        harness.get_by_role(Role::MultilineTextInput).focus();
        harness.run();
        harness
            .get_by_role(Role::MultilineTextInput)
            .type_text("// 메모 ");
        harness.run();
        assert_eq!(
            harness.state().docs[0].buffer.text(),
            "// 메모 class A {}\n"
        );
        // 스냅샷은 0.2초마다 새로 넣는다.
        std::thread::sleep(std::time::Duration::from_millis(250));
        harness.run();
        let (address, token) = {
            let mcp = &harness.state().mcp;
            (mcp.address().unwrap(), mcp.token().unwrap().to_owned())
        };
        let call = |id: i64, name: &str, arguments: serde_json::Value| {
            let answer = mcp_call(
                address,
                &token,
                json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": name, "arguments": arguments } }),
            );
            answer["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert_eq!(
            call(1, "read_open_file", json!({ "path": "A.java" })),
            "// 메모 class A {}\n",
            "디스크가 아니라 저장하지 않은 버퍼를 읽는다"
        );
        let files: serde_json::Value =
            serde_json::from_str(&call(2, "list_open_files", json!({}))).unwrap();
        assert_eq!(
            (
                files["files"][0]["dirty"].as_bool(),
                files["files"][0]["language"].as_str()
            ),
            (Some(true), Some("Java"))
        );
        let active: serde_json::Value =
            serde_json::from_str(&call(3, "get_active_editor", json!({}))).unwrap();
        assert_eq!(
            (active["line"].as_i64(), active["column"].as_i64()),
            (Some(1), Some(7))
        );
        assert_eq!(
            call(4, "get_debug_state", json!({})),
            "디버그 세션이 없습니다"
        );
        // 끄면 더 듣지 않는다: 켜 있을 때 답하던 요청에 옛 주소에서 답하는 것이 없다. TCP 연결이 되는지로는
        // 가리지 않는다. 다른 시험이 자식 프로세스를 띄우는 중이면(fork·posix_spawn부터 exec까지, macOS에서
        // 1ms쯤) 자식이 이 프로세스의 fd를 모두 복사해 쥐고 있어, 닫은 리스너가 exec 전까지 연결을 받는다.
        // 그 연결은 아무도 받아 가지 않아 자식이 exec하면 끊긴다.
        let ping = json!({ "jsonrpc": "2.0", "id": 5, "method": "ping" });
        assert!(
            mcp_post(address, &token, &ping)
                .unwrap()
                .starts_with("HTTP/1.1 200")
        );
        harness.state_mut().mcp.stop();
        assert!(harness.state().mcp.address().is_none());
        let after = mcp_post(address, &token, &ping);
        assert!(
            !after
                .as_deref()
                .is_ok_and(|r| r.starts_with("HTTP/1.1 200")),
            "끈 뒤에도 답했다: {after:?}"
        );
        drop(harness);
        remove_project(&dir);
    }

    #[test]
    fn 에이전트와_대화하고_모드를_맞추며_읽기는_버퍼로_답하고_쓰기는_diff를_받아_버퍼에_적용한다() {
        use std::io::{BufRead, BufReader, Write};

        use egui::accesskit::Role;
        use serde_json::{Value, json};

        let dir = std::env::temp_dir().join(format!("ferrite-agent-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("Board.java");
        let original = "class Board {\n    int size = 10;\n}\n";
        fs::write(&file, original).unwrap();
        let mut harness = harness_builder()
            .with_size(egui::vec2(1200.0, 900.0))
            .build_eframe(|cc| FerriteApp::new(cc, Some(file.clone())));
        harness.run();
        harness.get_by_role(Role::MultilineTextInput).focus();
        harness.run();
        harness
            .get_by_role(Role::MultilineTextInput)
            .type_text("// 메모 ");
        harness.run();
        let path = real_path(&file);
        let root = harness.state().tree.as_ref().unwrap().root().to_path_buf();

        // 각본대로 답하는 가짜 에이전트(파이프)
        let (client_in, mut agent_out) = std::io::pipe().unwrap();
        let (agent_in, client_out) = std::io::pipe().unwrap();
        let target = path.to_string_lossy().into_owned();
        let fake = std::thread::spawn(move || {
            let mut lines = BufReader::new(agent_in).lines();
            let mut next =
                move || -> Value { serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap() };
            let mut send = |message: Value| writeln!(agent_out, "{message}").unwrap();
            let init = next();
            send(json!({ "jsonrpc": "2.0", "id": init["id"], "result": { "protocolVersion": 1 } }));
            let options = |mode: &str, model: &str| {
                json!([
                    { "id": "mode", "name": "Mode", "category": "mode", "currentValue": mode,
                      "options": [{ "value": "default", "name": "Default" }, { "value": "auto", "name": "Auto" }] },
                    { "id": "model", "name": "Model", "category": "model", "currentValue": model,
                      "options": [{ "value": "m1", "name": "M1" }, { "value": "m2", "name": "M2" }] },
                ])
            };
            let new = next();
            send(
                json!({ "jsonrpc": "2.0", "id": new["id"], "result": { "sessionId": "s1", "configOptions": options("auto", "m1") } }),
            );
            // 설정의 처음 모드(agent_mode)로 바꾼다.
            let mode = next();
            assert_eq!(
                mode["params"],
                json!({ "sessionId": "s1", "configId": "mode", "value": "default" })
            );
            send(
                json!({ "jsonrpc": "2.0", "id": mode["id"], "result": { "configOptions": options("default", "m1") } }),
            );
            // 창에서 고른 모델
            let model = next();
            assert_eq!(
                model["params"],
                json!({ "sessionId": "s1", "configId": "model", "value": "m2" })
            );
            send(
                json!({ "jsonrpc": "2.0", "id": model["id"], "result": { "configOptions": options("default", "m2") } }),
            );
            let prompt = next();
            assert_eq!(prompt["params"]["prompt"][0]["text"], "크기를 20으로");
            send(
                json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "sessionId": "s1",
                "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "읽어 볼게요" } } } }),
            );
            send(
                json!({ "jsonrpc": "2.0", "id": 100, "method": "fs/read_text_file", "params": { "sessionId": "s1", "path": target } }),
            );
            let read = next();
            assert_eq!(
                read["result"]["content"], "// 메모 class Board {\n    int size = 10;\n}\n",
                "저장하지 않은 버퍼"
            );
            send(
                json!({ "jsonrpc": "2.0", "id": 101, "method": "session/request_permission", "params": { "sessionId": "s1",
                "toolCall": { "toolCallId": "t1", "title": "Board.java 고치기", "content": [{ "type": "diff", "path": target,
                    "oldText": "// 메모 class Board {\n    int size = 10;\n}\n", "newText": "// 메모 class Board {\n    int size = 20;\n}\n" }] },
                "options": [{ "optionId": "ok", "name": "허락", "kind": "allow_once" }, { "optionId": "no", "name": "거절", "kind": "reject_once" }] } }),
            );
            let permission = next();
            assert_eq!(permission["result"]["outcome"]["optionId"], "ok");
            send(
                json!({ "jsonrpc": "2.0", "id": 102, "method": "fs/write_text_file", "params": { "sessionId": "s1",
                "path": target, "content": "// 메모 class Board {\n    int size = 20;\n}\n" } }),
            );
            let write = next();
            assert_eq!(write["result"], json!({}), "{write}");
            // 프로젝트 밖은 쓰지 않는다.
            send(
                json!({ "jsonrpc": "2.0", "id": 103, "method": "fs/write_text_file", "params": { "sessionId": "s1",
                "path": std::env::temp_dir().join("ferrite-agent-outside.txt").to_string_lossy(), "content": "x" } }),
            );
            let outside = next();
            assert!(
                outside["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("프로젝트 밖"),
                "{outside}"
            );
            send(
                json!({ "jsonrpc": "2.0", "id": prompt["id"], "result": { "stopReason": "end_turn" } }),
            );
        });
        {
            let app = harness.state_mut();
            app.agent.connect(
                ferrite_acp::Agent::with_streams(client_in, client_out, &root, Vec::new()),
                "가짜 에이전트",
                "default",
            );
            dock::show(&mut app.layout, Pane::Agent);
        }
        wait_for_label(&mut harness, "세션이 열렸습니다");
        harness
            .get_by_role_and_label(Role::ComboBox, "Model")
            .click();
        harness.run();
        harness.get_by_label("M2").click();
        harness.run();
        harness
            .get_by_role_and_label(Role::MultilineTextInput, "보낼 글")
            .focus();
        harness.run();
        harness
            .get_by_role_and_label(Role::MultilineTextInput, "보낼 글")
            .type_text("크기를 20으로");
        harness.run();
        harness.get_by_label("보내기").click();
        wait_for_label(&mut harness, "권한 요청: Board.java 고치기");
        harness.get_by_label("읽어 볼게요");
        // 권한 요청에 붙은 diff를 보인다(디스크에 직접 쓰는 에이전트는 여기서만 확인한다).
        harness.get_by_label_contains("고칠 파일:");
        harness.get_by_label("+     int size = 20;");
        harness.get_by_label("허락").click();
        wait_for_label(&mut harness, "파일 쓰기 제안");
        harness.get_by_label("-     int size = 10;");
        harness.get_by_label("+     int size = 20;");
        harness.get_by_label("받기").click();
        harness.run();
        fake.join().expect("가짜 에이전트 각본이 어긋남");
        harness.run();
        let doc = &harness.state().docs[0];
        assert_eq!(
            doc.buffer.text(),
            "// 메모 class Board {\n    int size = 20;\n}\n"
        );
        assert!(doc.is_dirty(), "저장은 사용자가 한다");
        assert_eq!(fs::read_to_string(&file).unwrap(), original);
        assert!(
            !std::env::temp_dir()
                .join("ferrite-agent-outside.txt")
                .exists()
        );
        drop(harness);
        remove_project(&dir);
    }
}
