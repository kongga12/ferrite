//! egov 언어 서버(LSP, 표준 입출력). 비동기 런타임 없이 메시지를 하나씩 처리한다.
//! 시작할 때 프로젝트의 매퍼와 Java 인터페이스를 모아 색인하고, 열린 문서는 편집 중인 내용으로
//! 덮어쓴다. 디스크에서 바뀐 Java·XML(에이전트·git·다른 도구가 쓴 것)은 클라이언트에 감시를 등록해
//! `workspace/didChangeWatchedFiles`로 받아 다시 색인한다.
//!
//! 위치는 UTF-16으로 주고받는다. 이 서버는 다른 서버(jdt.ls, lemminx)와 함께 한 문서를 맡아
//! 결과가 합쳐지므로, 그 서버들과 같은 단위를 써야 위치가 어긋나지 않는다.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{self, BufRead, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};

use ferrite_core::text_file;
use ferrite_lsp::position::{PositionEncoding, from_lsp, to_lsp};
use ferrite_lsp::transport::{read_message, write_message};
use ferrite_lsp::uri::{path_to_uri, uri_to_path};
use lsp_types::{Diagnostic, DiagnosticSeverity, NumberOrString, Position, Uri};
use ropey::Rope;
use serde_json::{Value, json};

use crate::java::{self, Endpoint, JavaFile, Target, TypeDecl};
use crate::jpa::{self, Word};
use crate::jsp;
use crate::mapper::{self, Aliases, Context, Dialect, Finding, Index, Kind, Severity};
use crate::spring::{self, Config};
use crate::taglib::{self, Library, Site, Tld};
use crate::url;
use crate::web;

const ENCODING: PositionEncoding = PositionEncoding::Utf16;
/// 디스크 바뀜 감시 등록 번호(서버가 보내는 요청의 번호로도 쓴다).
const WATCH_ID: &str = "ferrite-egov/watch";
/// 클래스 이름 자동완성에서 한 번에 돌려줄 최대 개수. 넘으면 목록이 미완성이라고 알린다.
const MAX_CLASS_ITEMS: usize = 200;
/// 필드가 아니라 이름으로 값을 꺼내는 타입(`#{아무이름}`). 속성을 완성할 수 없다.
const MAP_TYPES: [&str; 6] = [
    "map",
    "hashmap",
    "java.util.map",
    "java.util.hashmap",
    "egovmap",
    "egovframework.rte.psl.dataaccess.util.egovmap",
];
/// MyBatis 기본 별칭 중 자주 쓰는 것(클래스 이름 자동완성에 함께 보인다).
const BUILTIN_ALIASES: [&str; 10] = [
    "string",
    "int",
    "long",
    "double",
    "boolean",
    "date",
    "map",
    "hashmap",
    "list",
    "arraylist",
];

/// taglib 선언을 따라 읽는 정적 include의 깊이(공통 taglib 파일이 또 다른 파일을 include하는 경우).
const MAX_INCLUDE_DEPTH: usize = 3;
/// 호출 계층에서 문장 옆에 보일 SQL의 최대 글자 수.
const MAX_SQL_DETAIL: usize = 80;

/// 색인할 때 건너뛰는 폴더(빌드 결과물·도구 폴더). 빌드 결과물에는 같은 매퍼의 사본이 있다.
const SKIP_DIRS: [&str; 10] = [
    ".git",
    ".gradle",
    ".idea",
    ".settings",
    ".vscode",
    "bin",
    "build",
    "node_modules",
    "out",
    "target",
];

/// 요청 주소(`{"address": "/member/list.do"}`)를 처리하는 컨트롤러 메서드의 위치들을 묻는 Ferrite의 요청.
/// 이 서버가 맡지 않는 문서(`.js`)의 주소에 쓴다.
pub const HANDLERS: &str = "ferrite/handlers";

/// 표준 입출력으로 LSP 서버를 돌린다. `exit` 알림이나 입력이 끝나면 돌아온다.
pub fn run_stdio() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    run(&mut stdin.lock(), &mut stdout.lock())
}

pub fn run(input: &mut impl BufRead, output: &mut impl Write) -> io::Result<()> {
    let mut server = Server::default();
    while let Some(body) = read_message(input)? {
        let Ok(message) = serde_json::from_slice::<Value>(&body) else {
            continue;
        };
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        if method == "exit" {
            break;
        }
        let replies = match message.get("id") {
            // 서버가 보낸 요청(감시 등록)의 응답은 볼 것이 없다.
            Some(_) if method.is_empty() => continue,
            Some(id) => vec![server.request(id.clone(), method, &params)],
            None => server.notification(method, &params),
        };
        for reply in replies {
            write_message(output, &serde_json::to_vec(&reply)?)?;
        }
        output.flush()?;
    }
    Ok(())
}

/// 매퍼 문장을 부르는 Java 메서드 하나.
struct Caller {
    file: PathBuf,
    owner: String,
    name: String,
    /// 메서드 이름의 바이트 범위.
    range: Range<usize>,
    /// 문자열 id로 부르는 자리들.
    from: Vec<Range<usize>>,
}

/// 문자열 `arg`를 쓰는 메서드를 부르는 쪽 목록에 넣는다. 같은 메서드면 자리만 더한다.
fn add_caller(callers: &mut Vec<Caller>, file: &Path, arg: &java::StringArg) {
    let same = |c: &&mut Caller| c.file == file && c.range == arg.method_range;
    match callers.iter_mut().find(same) {
        Some(caller) => caller.from.push(arg.range.clone()),
        None => callers.push(Caller {
            owner: arg.owner.clone(),
            name: arg.method.clone(),
            file: file.to_path_buf(),
            range: arg.method_range.clone(),
            from: vec![arg.range.clone()],
        }),
    }
}

/// `CallHierarchyItem`. `range`는 이름의 바이트 범위다.
fn call_item(
    path: &Path,
    rope: &Rope,
    name: &str,
    detail: &str,
    range: &Range<usize>,
) -> Option<Value> {
    let uri = path_to_uri(path).ok()?;
    let range = lsp_range(rope, range);
    Some(
        json!({ "name": name, "kind": 6, "detail": detail, "uri": uri, "range": range, "selectionRange": range }),
    )
}

/// 파일마다 `find`를 돌려 찾은 것을 파일 순서대로 모은다. 값의 대부분이 파일을 여는 시간이라(백신이 처음 보는
/// 파일은 10ms가 넘는다) 나눠 읽는다.
fn in_parallel<T: Send>(
    files: &[PathBuf],
    find: &(impl Fn(&PathBuf) -> Option<T> + Sync),
) -> Vec<T> {
    let threads = std::thread::available_parallelism().map_or(4, usize::from);
    std::thread::scope(|scope| {
        let parts: Vec<_> = files
            .chunks(files.len().div_ceil(threads).max(1))
            .map(|part| scope.spawn(move || part.iter().filter_map(find).collect::<Vec<_>>()))
            .collect();
        parts
            .into_iter()
            .flat_map(|part| part.join().unwrap_or_default())
            .collect()
    })
}

/// 매퍼 이름이 나오는 자리: 파일과 바이트 범위.
type Place = (PathBuf, Range<usize>);
/// 매퍼의 정의와 그 파일.
type DefIn<'a> = (&'a PathBuf, &'a mapper::Def);

/// 매퍼 이름을 쓰는 자리 하나.
struct Use {
    place: Place,
    /// 이 자리가 가리키는 정의들의 자리. DB마다 매퍼를 따로 두면(`_Oracle.xml`, `_Mysql.xml`) 여럿이다.
    targets: Vec<Place>,
    text: Text,
}

/// 쓰는 자리에 적힌 글. 이름을 바꿀 때 무엇을 고칠지 가린다.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Text {
    /// 매퍼 이름의 글자(이어 붙인 식이면 마지막 조각이라 이름의 일부일 수 있다).
    Name,
    /// 문장 id 전체를 담은 상수. 그 상수의 값이 따로 쓰는 자리가 되므로 여기는 고치지 않는다.
    Constant,
    /// 이름만 담은 상수(`NS + LIST`). 다른 문장의 id에도 쓸 수 있어 함께 바꿀 수 없다.
    Part,
}

/// 문장 id의 마지막 마디. iBatis는 id에 namespace까지 쓰기도 하는데(`Member.selectList`) Java는 앞을 상수로 이을 수
/// 있어, 읽을 파일은 이 마디로 거른다.
fn last_word(id: &str) -> &str {
    id.rsplit('.').next().unwrap_or(id)
}

/// Java 글의 `offset`을 품은, 상수로 쓰거나 이은 식과 그 값. 모르는 상수가 들었으면 None.
fn composed_at(
    text: &str,
    offset: usize,
    constants: &java::Constants<'_>,
) -> Option<(String, java::Composed)> {
    java::composed(text)
        .into_iter()
        .filter(|c| c.range.start <= offset && offset <= c.range.end)
        .find_map(|c| Some((constants.value_in(&c.value, &c.owner)?, c)))
}

/// 결과를 응답으로, 못 하는 까닭은 오류 응답으로 바꾼다. 빈 결과로 답하면 "참조가 없다"는 틀린 말이 된다.
fn outcome(id: &Value, result: Result<Value, String>) -> Value {
    match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        // RequestFailed
        Err(message) => json!({ "jsonrpc": "2.0", "id": id,
            "error": { "code": -32803, "message": message } }),
    }
}

/// 커서가 매퍼 이름 위가 아닐 때의 답. Java의 다른 이름은 jdt.ls가 답하므로 보탤 것이 없다고만 한다.
fn not_mapper_name(params: &Value, what: &str) -> Result<Value, String> {
    match document_path(params).is_some_and(|path| is_java(&path)) {
        true => Ok(Value::Null),
        false => Err(format!(
            "매퍼 XML의 <sql>·<resultMap>·문장 이름에서만 {what}"
        )),
    }
}

/// 이름의 낱말을 이루는 글자(앱이 커서의 이름을 읽는 것과 같다).
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_java(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("java"))
}

/// 주소 `uses`에 맞는 따옴표 주소의 자리를 찾는다(`pages_using`의 `find`).
fn addresses_where(
    uses: impl Fn(&url::Address) -> bool + Sync,
) -> impl Fn(&Path, &str) -> Vec<Range<usize>> + Sync {
    move |_, text| {
        url::addresses(text)
            .into_iter()
            .filter(|(address, _)| uses(address))
            .map(|(_, range)| range)
            .collect()
    }
}

/// 요청 주소를 쓰는 파일(화면과 따로 둔 스크립트)인가.
fn is_page(path: &Path) -> bool {
    is_jsp(path)
        || path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("js"))
}

fn is_properties(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("properties"))
}

fn is_jsp(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        ["jsp", "jspf", "tag"]
            .iter()
            .any(|j| e.eq_ignore_ascii_case(j))
    })
}

#[derive(Default)]
struct Server {
    root: Option<PathBuf>,
    /// 클라이언트가 파일 감시의 동적 등록을 받는다.
    watch_files: bool,
    index: Index,
    /// Java 파일의 타입(Mapper 인터페이스, VO 클래스).
    java: HashMap<PathBuf, JavaFile>,
    /// XML 파일의 타입 별칭(iBatis sqlMap, MyBatis 설정).
    aliases: HashMap<PathBuf, Aliases>,
    /// 열린 문서(편집 중인 내용).
    open: HashMap<PathBuf, Rope>,
    /// 진단을 보낸 문서. 더 이상 대상이 아니게 되면 빈 진단으로 지운다.
    published: HashSet<PathBuf>,
    /// 웹 루트(`WEB-INF`가 있는 폴더).
    web_roots: Vec<PathBuf>,
    /// 뷰 리졸버의 (접두사, 접미사).
    views: Vec<(String, String)>,
    /// Tiles 설정 파일의 정의.
    tiles: HashMap<PathBuf, Vec<web::TilesDef>>,
    /// 태그 라이브러리. `taglib_uris`·`taglib_files`는 이 목록의 번호다.
    libraries: Vec<Library>,
    taglib_uris: HashMap<String, usize>,
    taglib_files: HashMap<PathBuf, usize>,
    /// `web.xml`의 taglib-uri → taglib-location.
    taglib_locations: HashMap<String, String>,
    /// Spring XML 설정.
    spring: HashMap<PathBuf, Config>,
    /// `.properties` 파일의 키와 범위. 프로필·언어마다 같은 키가 여러 파일에 있다(이동 목록은 파일 이름 순서).
    property_keys: BTreeMap<PathBuf, Vec<(String, Range<usize>)>>,
    /// `classpath:` 경로를 찾는 폴더(`src/main/resources`, `WEB-INF/classes`).
    resource_roots: Vec<PathBuf>,
    /// JPA IDENTITY 진단에 쓰는 DB 단서.
    database: jpa::Database,
}

impl Server {
    fn request(&mut self, id: Value, method: &str, params: &Value) -> Value {
        match method {
            "initialize" => {
                self.root = initialize_root(params);
                self.watch_files = params
                    .pointer("/capabilities/workspace/didChangeWatchedFiles/dynamicRegistration")
                    == Some(&Value::Bool(true));
                json!({ "jsonrpc": "2.0", "id": id, "result": {
                    "capabilities": {
                        "positionEncoding": "utf-16",
                        "textDocumentSync": { "openClose": true, "change": 1 },
                        "definitionProvider": true,
                        // Mapper 인터페이스 메서드의 "구현"은 XML 문장이다(Java 구현 클래스가 없다).
                        "implementationProvider": true,
                        // 매퍼 XML 문장과 그것을 부르는 Java 메서드 사이만 안다. Java끼리는 jdt.ls가 잇는다.
                        "callHierarchyProvider": true,
                        // 매퍼의 이름(조각·resultMap·문장)만 안다. Java에서는 jdt.ls의 답에 보탠다.
                        "referencesProvider": true,
                        "renameProvider": true,
                        "completionProvider": { "triggerCharacters": ["{", "#", "\"", "."] },
                        // 컨트롤러의 요청 매핑(엔드포인트). Spring Boot LS가 없는 egov 3.x 프로젝트용이다.
                        "workspaceSymbolProvider": true,
                    },
                    "serverInfo": { "name": "ferrite-egov", "version": env!("CARGO_PKG_VERSION") },
                } })
            }
            "textDocument/definition" => {
                json!({ "jsonrpc": "2.0", "id": id, "result": self.definition(params) })
            }
            "textDocument/implementation" => {
                json!({ "jsonrpc": "2.0", "id": id, "result": self.implementation(params) })
            }
            "textDocument/references" => outcome(&id, self.references(params)),
            "textDocument/rename" => outcome(&id, self.rename(params)),
            "textDocument/prepareCallHierarchy" => {
                json!({ "jsonrpc": "2.0", "id": id, "result": self.prepare_calls(params) })
            }
            "callHierarchy/incomingCalls" => {
                json!({ "jsonrpc": "2.0", "id": id, "result": self.incoming_calls(params) })
            }
            "callHierarchy/outgoingCalls" => {
                json!({ "jsonrpc": "2.0", "id": id, "result": self.outgoing_calls(params) })
            }
            "textDocument/completion" => {
                json!({ "jsonrpc": "2.0", "id": id, "result": self.completion(params) })
            }
            HANDLERS => {
                let address = params["address"].as_str().and_then(url::parse);
                json!({ "jsonrpc": "2.0", "id": id, "result": self.handler_locations(address) })
            }
            "workspace/symbol" => {
                json!({ "jsonrpc": "2.0", "id": id, "result": self.endpoint_symbols(params) })
            }
            "shutdown" => json!({ "jsonrpc": "2.0", "id": id, "result": null }),
            _ => json!({ "jsonrpc": "2.0", "id": id,
                "error": { "code": -32601, "message": format!("지원하지 않는 요청: {method}") } }),
        }
    }

    fn notification(&mut self, method: &str, params: &Value) -> Vec<Value> {
        match method {
            "initialized" => {
                if let Some(root) = self.root.clone() {
                    self.index_project(&root);
                }
                if !self.watch_files {
                    return Vec::new();
                }
                // 색인하는 것(Java, 매퍼·Spring XML, properties)이 디스크에서 바뀌면 알려 달라고 한다.
                vec![
                    json!({ "jsonrpc": "2.0", "id": WATCH_ID, "method": "client/registerCapability",
                    "params": { "registrations": [{ "id": WATCH_ID, "method": "workspace/didChangeWatchedFiles",
                        "registerOptions": { "watchers": [{ "globPattern": "**/*.java" }, { "globPattern": "**/*.xml" }, { "globPattern": "**/*.properties" }] } }] } }),
                ]
            }
            "workspace/didChangeWatchedFiles" => self.files_changed(params),
            "textDocument/didOpen" => {
                let text = params.pointer("/textDocument/text").and_then(Value::as_str);
                self.update(document_path(params), text)
            }
            // 전체 내용 동기화만 쓴다(textDocumentSync.change = Full).
            "textDocument/didChange" => {
                let text = params
                    .pointer("/contentChanges")
                    .and_then(Value::as_array)
                    .and_then(|changes| changes.last())
                    .and_then(|change| change.get("text"))
                    .and_then(Value::as_str);
                self.update(document_path(params), text)
            }
            "textDocument/didClose" => {
                let Some(path) = document_path(params) else {
                    return Vec::new();
                };
                self.open.remove(&path);
                // 닫으면 디스크 내용이 다시 기준이다.
                let text = read_text(&path);
                self.reindex(&path, text.as_deref());
                let mut replies = self.publish_all();
                if self.published.remove(&path) {
                    replies.extend(publish(&path, Vec::new()));
                }
                replies
            }
            _ => Vec::new(),
        }
    }

    /// 디스크에서 바뀐 파일을 다시 색인한다. 열린 문서(편집 중인 내용이 기준)와 빌드 결과물 폴더는
    /// 건너뛴다. 바뀐 것이 있으면 열린 문서를 다시 진단한다(매퍼와 인터페이스가 서로 참조해서).
    // ponytail: 바뀐 파일만 다시 읽는다. 웹 구조(뷰 리졸버·.tld·web.xml)와 DB 단서, 폴더째 옮기기는 시작할 때만 읽는다.
    fn files_changed(&mut self, params: &Value) -> Vec<Value> {
        let mut touched = false;
        for change in params["changes"].as_array().into_iter().flatten() {
            let Some(path) = change["uri"]
                .as_str()
                .and_then(|uri| uri.parse::<Uri>().ok())
                .and_then(|uri| uri_to_path(&uri))
            else {
                continue;
            };
            if self.open.contains_key(&path) || self.in_skipped_dir(&path) {
                continue;
            }
            // FileChangeType 3은 지움.
            let text = if change["type"] == 3 {
                None
            } else {
                read_text(&path)
            };
            self.reindex(&path, text.as_deref());
            touched = true;
        }
        if touched {
            self.publish_all()
        } else {
            Vec::new()
        }
    }

    /// 프로젝트 안에서 색인하지 않는 폴더(빌드 결과물 등, 같은 매퍼의 사본이 있다) 아래인가.
    fn in_skipped_dir(&self, path: &Path) -> bool {
        let relative = self
            .root
            .as_deref()
            .and_then(|root| path.strip_prefix(root).ok())
            .unwrap_or(path);
        relative
            .components()
            .any(|c| SKIP_DIRS.iter().any(|s| c.as_os_str() == *s))
    }

    /// 프로젝트의 요청 매핑. 상수로 쓴 경로는 풀고, 풀지 못하면(라이브러리의 상수 등) 뺀다.
    fn endpoints(&self) -> Vec<(&PathBuf, &TypeDecl, Endpoint)> {
        let constants = java::Constants::collect(self.java.values());
        let mut found = Vec::new();
        for (path, file) in &self.java {
            for ty in &file.types {
                for endpoint in &ty.endpoints {
                    if let Some(resolved) = constants.resolve(&endpoint.path, &ty.fqn) {
                        let endpoint = Endpoint {
                            path: resolved,
                            ..endpoint.clone()
                        };
                        found.push((path, ty, endpoint));
                    }
                }
            }
        }
        found
    }

    /// 요청 매핑을 `workspace/symbol` 결과(`SymbolInformation[]`)로. 이름에 질의가 들어 있는 것만
    /// (대소문자 무시, 빈 질의는 모두). 파일 경로 순이다.
    fn endpoint_symbols(&self, params: &Value) -> Value {
        let query = params
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        let mut endpoints = self.endpoints();
        endpoints.sort_by_key(|(path, ..)| *path);
        let mut symbols = Vec::new();
        for (path, ty, endpoint) in endpoints {
            let Ok(uri) = path_to_uri(path) else {
                continue;
            };
            let container = ty.fqn.rsplit('.').next().unwrap_or(&ty.fqn);
            let name = endpoint.label();
            if !name.to_lowercase().contains(&query) {
                continue;
            }
            symbols.push(json!({
                "name": name,
                // SymbolKind::Method
                "kind": 6,
                "containerName": container,
                "location": { "uri": uri, "range": endpoint.location },
            }));
        }
        Value::Array(symbols)
    }

    /// 열린 문서의 내용을 바꾸고 열린 문서 모두를 다시 진단한다(서로 참조할 수 있어서).
    fn update(&mut self, path: Option<PathBuf>, text: Option<&str>) -> Vec<Value> {
        let (Some(path), Some(text)) = (path, text) else {
            return Vec::new();
        };
        self.reindex(&path, Some(text));
        self.open.insert(path, Rope::from_str(text));
        self.publish_all()
    }

    /// 파일 하나의 색인을 이 내용으로 바꾼다(None이면 뺀다).
    fn reindex(&mut self, path: &Path, text: Option<&str>) {
        if is_jsp(path) {
            // 색인하지 않는다(열린 내용만 진단한다).
        } else if is_properties(path) {
            match text.map(spring::property_keys) {
                Some(found) => self.property_keys.insert(path.to_path_buf(), found),
                None => self.property_keys.remove(path),
            };
        } else if is_java(path) {
            match text.map(java::parse_file).filter(|f| !f.types.is_empty()) {
                Some(found) => self.java.insert(path.to_path_buf(), found),
                None => self.java.remove(path),
            };
        } else {
            match text.and_then(mapper::parse) {
                Some(found) => self.index.mappers.insert(path.to_path_buf(), found),
                None => self.index.mappers.remove(path),
            };
            match text.and_then(spring::parse) {
                Some(found) => self.spring.insert(path.to_path_buf(), found),
                None => self.spring.remove(path),
            };
            match text.map(web::tiles_definitions).filter(|d| !d.is_empty()) {
                Some(found) => self.tiles.insert(path.to_path_buf(), found),
                None => self.tiles.remove(path),
            };
            let aliases = text.map(mapper::aliases).unwrap_or_default();
            if aliases == Aliases::default() {
                self.aliases.remove(path);
            } else {
                self.aliases.insert(path.to_path_buf(), aliases);
            }
        }
    }

    fn publish_all(&mut self) -> Vec<Value> {
        let mut replies = Vec::new();
        for (path, rope) in &self.open {
            let findings = if is_jsp(path) {
                Some(jsp::diagnose(&rope.to_string()))
            } else if is_properties(path) {
                Some(duplicate_keys(rope))
            } else if is_java(path) {
                let mut findings = self
                    .java
                    .get(path)
                    .and_then(|file| missing_statements(&file.types, &self.index));
                // IDENTITY를 못 쓰는 DB면 `@GeneratedValue(IDENTITY)`를 알린다.
                if let Some((severity, message)) = jpa::identity_problem(&self.database) {
                    let identity: Vec<Finding> = java::identity_generators(&rope.to_string())
                        .into_iter()
                        .map(|range| Finding {
                            range,
                            severity,
                            code: "jpa-identity",
                            message: message.clone(),
                        })
                        .collect();
                    if !identity.is_empty() || findings.is_some() {
                        findings.get_or_insert_with(Vec::new).extend(identity);
                    }
                }
                findings
            } else if let Some(mapper) = self.index.mappers.get(path) {
                Some(mapper::diagnose(mapper, &self.index))
            } else {
                self.spring
                    .get(path)
                    .map(|config| self.spring_findings(config))
            };
            let Some(findings) = findings else {
                if self.published.remove(path) {
                    replies.extend(publish(path, Vec::new()));
                }
                continue;
            };
            let diagnostics = findings
                .into_iter()
                .map(|finding| Diagnostic {
                    range: lsp_range(rope, &finding.range),
                    severity: Some(match finding.severity {
                        Severity::Error => DiagnosticSeverity::ERROR,
                        Severity::Warning => DiagnosticSeverity::WARNING,
                        Severity::Information => DiagnosticSeverity::INFORMATION,
                    }),
                    code: Some(NumberOrString::String(finding.code.into())),
                    source: Some("ferrite-egov".into()),
                    message: finding.message,
                    ..Default::default()
                })
                .collect();
            self.published.insert(path.clone());
            replies.extend(publish(path, diagnostics));
        }
        replies
    }

    /// 정의로 이동. 매퍼 XML과 Java 사이를 잇는다(같은 파일·다른 파일).
    fn definition(&self, params: &Value) -> Value {
        let Some(path) = document_path(params) else {
            return Value::Null;
        };
        let (Some(rope), Ok(position)) = (
            self.open.get(&path),
            serde_json::from_value::<Position>(params["position"].clone()),
        ) else {
            return Value::Null;
        };
        let offset = rope.char_to_byte(from_lsp(rope, position, ENCODING));
        let text = rope.to_string();
        let targets = if is_jsp(&path) {
            let included = self.jsp_targets(&path, &text, offset);
            if included.is_empty() {
                return self.handler_locations(url::address_at(&text, offset));
            }
            included
        } else if is_java(&path) {
            // `return "redirect:/member/list.do";`
            if let Some(Target::StatementId(value)) = java::target_at(&text, offset)
                && (value.starts_with("redirect:") || value.starts_with("forward:"))
            {
                return self.handler_locations(url::parse(&value));
            }
            let mut targets = self.java_targets(&text, offset);
            targets.extend(self.default_views(&path, offset));
            targets
        } else {
            self.xml_targets(&path, offset)
        };
        self.locations(targets)
    }

    /// `handlers`를 LSP 위치 목록으로. 없으면 null.
    fn handler_locations(&self, address: Option<url::Address>) -> Value {
        let found = address.map_or_else(Vec::new, |a| self.handlers(&a));
        let locations: Vec<Value> = found
            .into_iter()
            .filter_map(|(_, path, range)| {
                Some(json!({ "uri": path_to_uri(path).ok()?, "range": range }))
            })
            .collect();
        match locations.is_empty() {
            true => Value::Null,
            false => Value::Array(locations),
        }
    }

    /// 이 주소의 요청을 처리하는 컨트롤러 메서드들. 가장 잘 맞은 단계의 것만 준다(똑같은 매핑이 있으면 경로
    /// 변수로 맞는 것은 빼고).
    fn handlers(&self, address: &url::Address) -> Vec<(url::Rank, &PathBuf, lsp_types::Range)> {
        let mut found: Vec<(url::Rank, &PathBuf, lsp_types::Range)> = Vec::new();
        for (path, _, endpoint) in self.endpoints() {
            if let Some(rank) = address.matches(&endpoint.path) {
                found.push((rank, path, endpoint.location));
            }
        }
        found.sort_by_key(|(rank, path, at)| (*rank, *path, at.start.line));
        // 한 메서드에 경로가 여럿이면 자리가 같다.
        found.dedup();
        let best = found.first().map(|(rank, ..)| *rank);
        found.retain(|(rank, ..)| Some(*rank) == best);
        found
    }

    /// 이 Java 메서드가 처리하는 요청 주소를 쓰는 화면들(들어오는 호출). 컨트롤러 메서드가 아니면 빈 목록.
    /// 상대 주소(`list.do`)는 어느 컨트롤러인지 하나로 정해질 때만 넣는다(아니면 화면마다 다 걸린다).
    // ponytail: 물을 때마다 웹 루트의 화면을 다 읽는다(늘 지금 내용이다). 느리면 주소만 색인해 둔다.
    fn pages_calling(&self, path: &PathBuf, params: &Value) -> Vec<Value> {
        // jdt.ls는 부르는 메서드의 `selectionRange`에 이름이 아니라 호출 자리를 담는다. 메서드 전체 범위 안에
        // 이름이 있는 것을 찾는다. 필드 초기값에서 부르면 항목이 클래스라 범위에 메서드가 다 드니 뺀다.
        let item = &params["item"];
        let Ok(method) = serde_json::from_value::<lsp_types::Range>(item["range"].clone()) else {
            return Vec::new();
        };
        let here = |at: &lsp_types::Range| {
            item["kind"] == 6 && method.start <= at.start && at.start < method.end
        };
        let mappings: Vec<String> = self
            .endpoints()
            .into_iter()
            .filter(|(file, _, e)| *file == path && here(&e.location))
            .map(|(_, _, e)| e.path)
            .collect();
        if mappings.is_empty() {
            return Vec::new();
        }
        let calls = |address: &url::Address| {
            // 매핑 모두와 맞춰 보기 전에 이 메서드의 것부터 본다.
            if !mappings.iter().any(|m| address.matches(m).is_some()) {
                return false;
            }
            let handlers = self.handlers(address);
            let vague = handlers.len() > 1 && handlers[0].0 == url::Rank::Relative;
            !vague
                && handlers
                    .iter()
                    .any(|(_, file, range)| *file == path && here(range))
        };
        // 맞은 주소에는 매핑과 글자가 같은 조각이 하나는 있다. 그런 글자가 없는 화면(거의 모두)은 풀지 않는다.
        let words: Vec<&str> = mappings.iter().flat_map(|m| m.split('/')).collect();
        self.pages_using(&self.pages(), &words, &addresses_where(calls))
    }

    /// 이 스크립트를 싣는 화면들(들어오는 호출). 주소가 스크립트의 웹 경로(웹 루트나 `static` 아래의 자리)와
    /// 맞는 JSP와, `$.getScript` 등으로 싣는 다른 스크립트다. 웹 루트 밖의 스크립트(빌드 전 소스 등)는 웹 경로를
    /// 몰라 빈 목록이다.
    fn pages_loading(&self, script: &Path) -> Vec<Value> {
        let (Some(web), Some(name)) = (self.web_path(script), script.file_name()) else {
            return Vec::new();
        };
        let pages = self.pages();
        // 상대 주소(`board.js`)는 이름이 같은 스크립트가 여럿이면 어느 것인지 모른다.
        let namesakes: Vec<String> = pages
            .iter()
            .filter(|p| !is_jsp(p) && p.file_name() == Some(name))
            .filter_map(|p| self.web_path(p))
            .collect();
        let loads = |address: &url::Address| match address.matches(&web) {
            None => false,
            Some(url::Rank::Relative) => {
                namesakes
                    .iter()
                    .filter(|w| address.matches(w).is_some())
                    .count()
                    == 1
            }
            Some(_) => true,
        };
        self.pages_using(&pages, &[&name.to_string_lossy()], &addresses_where(loads))
    }

    /// 이 JSP를 넣는(`<%@ include %>`·`<jsp:include>`·`<jsp:forward>`·`<c:import>`) 화면들(들어오는 호출).
    /// 경로는 넣는 쪽 기준으로 풀어 같은 파일인지 본다. EL이 섞인 경로는 풀지 못해 빠진다.
    fn pages_including(&self, fragment: &Path) -> Vec<Value> {
        let Some(name) = fragment.file_name() else {
            return Vec::new();
        };
        let includes = |file: &Path, text: &str| {
            let root = web::web_root_for(&self.web_roots, file).map(PathBuf::as_path);
            web::includes(text)
                .into_iter()
                .filter(|r| web::resolve(&text[r.clone()], file, root).as_deref() == Some(fragment))
                .collect()
        };
        self.pages_using(&self.pages(), &[&name.to_string_lossy()], &includes)
    }

    /// 웹 루트나 Spring Boot의 `static` 폴더 아래 파일의 요청 경로(`/js/board.js`). 가장 깊은 루트 기준이다.
    fn web_path(&self, file: &Path) -> Option<String> {
        let boot = self.resource_roots.iter().map(|r| r.join("static"));
        let root = self
            .web_roots
            .iter()
            .cloned()
            .chain(boot)
            .filter(|root| file.starts_with(root))
            .max_by_key(|root| root.components().count())?;
        let rest = file.strip_prefix(&root).ok()?;
        let segments: Vec<_> = rest.iter().map(|s| s.to_string_lossy()).collect();
        Some(format!("/{}", segments.join("/")))
    }

    /// 화면들 가운데 `find`가 자리를 찾은 것을 들어오는 호출(파일 항목)로 낸다. 찾을 자리에 들 글자
    /// `words`가 하나도 없는 파일은 풀지 않는다.
    fn pages_using(
        &self,
        pages: &[PathBuf],
        words: &[&str],
        find: &(dyn Fn(&Path, &str) -> Vec<Range<usize>> + Sync),
    ) -> Vec<Value> {
        let page = &|file: &PathBuf| {
            let text = match self.open.get(file) {
                Some(rope) => rope.to_string(),
                None => read_text(file)?,
            };
            if !words.iter().any(|w| !w.is_empty() && text.contains(w)) {
                return None;
            }
            let used = find(file, &text);
            let first = used.first()?;
            let detail = match used.len() {
                1 => text[first.clone()].to_owned(),
                n => format!("{} 외 {}곳", &text[first.clone()], n - 1),
            };
            let name = file.file_name()?.to_string_lossy();
            let rope = Rope::from_str(&text);
            let mut item = call_item(file, &rope, &name, &detail, first)?;
            // SymbolKind::File. 앱은 이것을 부르는 곳으로 싣는(스크립트)·넣는(JSP) 화면을 다시 물을 수 있다.
            item["kind"] = json!(1);
            let from: Vec<_> = used.iter().map(|r| lsp_range(&rope, r)).collect();
            Some(json!({ "from": item, "fromRanges": from }))
        };
        in_parallel(pages, page)
    }

    /// 웹 루트와 Spring Boot의 정적 파일 폴더 아래의 화면과 스크립트(경로 순).
    fn pages(&self) -> Vec<PathBuf> {
        let mut pages = Vec::new();
        let boot = self.resource_roots.iter().map(|r| r.join("static"));
        let mut stack: Vec<PathBuf> = self.web_roots.iter().cloned().chain(boot).collect();
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = entry.path();
                match entry.file_type() {
                    Ok(kind) if kind.is_dir() => {
                        if !SKIP_DIRS.iter().any(|s| entry.file_name() == *s) {
                            stack.push(path);
                        }
                    }
                    _ if is_page(&path) => pages.push(path),
                    _ => {}
                }
            }
        }
        pages.sort();
        // 웹 루트 안에 웹 루트가 있으면 두 번 본다.
        pages.dedup();
        pages
    }

    /// Mapper 인터페이스 메서드(선언이나 부르는 자리)의 XML 문장. 그 밖(DAO 문자열 id, 뷰 이름)은 정의 이동이다.
    fn implementation(&self, params: &Value) -> Value {
        let Some(path) = document_path(params).filter(|path| is_java(path)) else {
            return Value::Null;
        };
        let (Some(rope), Ok(position)) = (
            self.open.get(&path),
            serde_json::from_value::<Position>(params["position"].clone()),
        ) else {
            return Value::Null;
        };
        let text = rope.to_string();
        let offset = rope.char_to_byte(from_lsp(rope, position, ENCODING));
        let Some(target @ Target::Method { .. }) = java::target_at(&text, offset) else {
            return Value::Null;
        };
        self.locations(self.statements(Some(target)))
    }

    /// 파일의 지금 내용(열려 있으면 편집 중인 것).
    fn rope(&self, path: &Path) -> Rope {
        self.open
            .get(path)
            .cloned()
            .unwrap_or_else(|| Rope::from_str(&read_text(path).unwrap_or_default()))
    }

    /// 커서의 매퍼 이름(`<sql>`·`<resultMap>`·문장의 id, 또는 그것을 가리키는 `refid` 등)이 나오는 자리: 정의와
    /// 쓰는 자리(`uses`).
    fn references(&self, params: &Value) -> Result<Value, String> {
        let Some((_, _, defs)) = self.name_at(params) else {
            return not_mapper_name(params, "참조를 찾습니다");
        };
        let here = defs.iter().map(|(f, d)| ((*f).clone(), d.range.clone()));
        let uses = self.uses(&defs).into_iter().map(|u| u.place);
        Ok(self.locations(here.chain(uses).collect()))
    }

    /// 커서의 매퍼 이름을 정의와 쓰는 자리에서 한꺼번에 바꾸는 편집. 앱은 커서의 낱말을 보이고 새 이름을 묻으므로 id
    /// 안의 그 낱말만 바꾼다.
    fn rename(&self, params: &Value) -> Result<Value, String> {
        let Some((offset, name_end, mut defs)) = self.name_at(params) else {
            return not_mapper_name(params, "바꿉니다");
        };
        let new = params["newName"].as_str().unwrap_or_default().trim();
        if !new.chars().all(is_word) || new.chars().next().is_none_or(|c| c.is_numeric()) {
            return Err(format!(
                "매퍼 이름에는 글자·숫자·_만 쓰고 숫자로 시작하지 않습니다: {new}"
            ));
        }
        let Some((_, def)) = defs.first() else {
            return Err("이 이름의 정의를 찾지 못해 바꾸지 않았습니다".into());
        };
        let path = document_path(params).unwrap_or_default();
        let text = self.rope(&path).to_string();
        let length = |chars: &mut dyn Iterator<Item = char>| -> usize {
            chars.take_while(|c| is_word(*c)).map(char::len_utf8).sum()
        };
        let start = offset - length(&mut text[..offset].chars().rev());
        let end = offset + length(&mut text[offset..].chars());
        if start == end || start < name_end.saturating_sub(def.id.len()) || name_end < end {
            return Err("namespace가 아니라 id 위에 커서를 두세요".into());
        }
        // 이름은 어느 자리에서나 끝이 같다(`id`, `namespace.id`). 그래서 끝에서부터 센다.
        let (word, from_end) = (&text[start..end], (name_end - start, name_end - end));
        // 쓰는 자리가 다른 정의도 가리키면(같은 namespace를 DB마다 둔 매퍼) 그것도 바꿔야 그쪽이 깨지지 않는다.
        let uses = loop {
            let uses = self.uses(&defs);
            let known = defs.len();
            for place in uses.iter().flat_map(|u| &u.targets) {
                defs.extend(self.def_in(place).filter(|d| !defs.contains(d)));
            }
            if defs.len() == known {
                break uses;
            }
        };
        let renamed = |id: &str| {
            let cut = |n: usize| id.len().checked_sub(n);
            Some(format!(
                "{}{new}{}",
                id.get(..cut(from_end.0)?)?,
                id.get(cut(from_end.1)?..)?
            ))
        };
        for (file, def) in &defs {
            let taken = renamed(&def.id).filter(|id| {
                let mapper = self.index.mappers.get(*file);
                *id != def.id && mapper.is_some_and(|m| m.has(def.kind, id))
            });
            if let Some(id) = taken {
                let name = file.file_name().unwrap_or_default().to_string_lossy();
                return Err(format!("{name}에 이미 '{id}'이(가) 있습니다"));
            }
        }
        let mut places: BTreeMap<PathBuf, BTreeSet<(usize, usize)>> = BTreeMap::new();
        let here = defs.iter().map(|(f, d)| ((*f).clone(), d.range.clone()));
        let mut there = Vec::new();
        for Use { place, text, .. } in uses {
            match text {
                Text::Constant => {}
                Text::Name if place.1.len() >= from_end.0 => there.push(place),
                Text::Name | Text::Part => {
                    let name = place.0.file_name().unwrap_or_default().to_string_lossy();
                    return Err(format!(
                        "{name}에서 문장 id를 나눠 써서 함께 바꿀 수 없습니다. 아무것도 바꾸지 않았습니다"
                    ));
                }
            }
        }
        for (file, range) in here.chain(there) {
            let word_at = (range.end.saturating_sub(from_end.0), range.end - from_end.1);
            places.entry(file).or_default().insert(word_at);
        }
        let mut changes = serde_json::Map::new();
        for (file, ranges) in places {
            let rope = self.rope(&file);
            let text = rope.to_string();
            let mut edits = Vec::new();
            for (start, end) in ranges {
                // 색인한 뒤 파일이 바뀌었으면 엉뚱한 글자를 고치지 않는다.
                if text.get(start..end) != Some(word) {
                    return Err(format!(
                        "{}이(가) 바뀌었습니다. 다시 시도하세요",
                        file.display()
                    ));
                }
                edits.push(json!({ "range": lsp_range(&rope, &(start..end)), "newText": new }));
            }
            let uri = path_to_uri(&file).map_err(|e| e.to_string())?;
            changes.insert(uri.to_string(), Value::Array(edits));
        }
        Ok(json!({ "changes": changes }))
    }

    /// 커서의 매퍼 이름: (커서의 바이트 자리, 그 이름이 끝나는 자리, 정의들). 이름 위가 아니면 None.
    fn name_at(&self, params: &Value) -> Option<(usize, usize, Vec<DefIn<'_>>)> {
        let path = document_path(params)?;
        let position = serde_json::from_value::<Position>(params["position"].clone()).ok()?;
        let rope = self.rope(&path);
        let offset = rope.char_to_byte(from_lsp(&rope, position, ENCODING));
        if is_java(&path) {
            let text = rope.to_string();
            // 커서가 이름의 끝이면 그 뒤의 괄호를 가리킨다. 낱말의 시작에서 본다.
            let word = text[..offset].chars().rev().take_while(|c| is_word(*c));
            let start = offset - word.map(char::len_utf8).sum::<usize>();
            let constants = java::Constants::collect(self.java.values());
            let (target, end) = match composed_at(&text, start, &constants) {
                // 상수의 이름과 앞에 이은 namespace는 매퍼의 이름이 아니다.
                Some((id, at)) => (at.tail_constant.is_none() && at.tail.contains(&start))
                    .then_some((Target::StatementId(id), at.tail.end))?,
                None => {
                    let target = java::target_at(&text, start)?;
                    let end = match &target {
                        Target::Method { name, .. } => start + name.len(),
                        Target::StatementId(_) => offset + text[offset..].find('"')?,
                    };
                    (target, end)
                }
            };
            let found = self.statements(Some(target));
            let defs: Vec<_> = found.iter().filter_map(|p| self.def_in(p)).collect();
            return (!defs.is_empty()).then_some((offset, end, defs));
        }
        let (path, mapper) = self.index.mappers.get_key_value(&path)?;
        let within = |range: &Range<usize>| range.start <= offset && offset <= range.end;
        if let Some(reference) = mapper.refs.iter().find(|r| within(&r.range)) {
            let targets = self.index.targets(mapper, reference).into_iter();
            let defs = targets.map(|(file, def)| (file.unwrap_or(path), def));
            return Some((offset, reference.range.end, defs.collect()));
        }
        let def = mapper.defs.iter().find(|d| within(&d.range))?;
        Some((offset, def.range.end, vec![(path, def)]))
    }

    /// 이 자리의 정의.
    fn def_in(&self, (file, range): &Place) -> Option<DefIn<'_>> {
        let (file, mapper) = self.index.mappers.get_key_value(file)?;
        let def = mapper.defs.iter().find(|d| d.range == *range)?;
        Some((file, def))
    }

    /// 이 정의들을 쓰는 자리: 매퍼 XML들의 참조, 문장이면 Java의 Mapper 메서드(선언·호출)와 문자열 id.
    fn uses(&self, defs: &[DefIn<'_>]) -> Vec<Use> {
        let places: Vec<Place> = defs
            .iter()
            .map(|(file, def)| ((*file).clone(), def.range.clone()))
            .collect();
        let mut found = Vec::new();
        let mut push = |file: &Path, range: Range<usize>, targets: Vec<Place>, text: Text| {
            if targets.iter().any(|t| places.contains(t)) {
                let place = (file.to_path_buf(), range);
                found.push(Use {
                    place,
                    targets,
                    text,
                });
            }
        };
        let mut mappers: Vec<_> = self.index.mappers.iter().collect();
        mappers.sort_by_key(|(file, _)| *file);
        for (file, mapper) in mappers {
            for reference in &mapper.refs {
                // 이름이 다르면 찾아보지 않는다(참조 이름은 id 또는 `namespace.id`다).
                let named = |(_, d): &DefIn<'_>| {
                    d.kind == reference.kind && reference.name.ends_with(d.id.as_str())
                };
                if defs.iter().any(named) {
                    let targets = self.index.targets(mapper, reference).into_iter();
                    let targets = targets
                        .map(|(target, d)| (target.unwrap_or(file).clone(), d.range.clone()));
                    push(file, reference.range.clone(), targets.collect(), Text::Name);
                }
            }
        }
        // 문장의 (id, namespace의 짧은 이름 = Mapper 인터페이스). DB마다 둔 매퍼는 같으므로 한 번만 찾는다.
        let statements: BTreeSet<(&str, Option<&str>)> = defs
            .iter()
            .filter(|(_, def)| def.kind == Kind::Statement && !def.id.is_empty())
            .map(|(file, def)| {
                let mapper = self.index.mappers.get(*file);
                let namespace = mapper.and_then(|m| m.namespace.as_deref());
                let interface = namespace.and_then(|n| n.rsplit('.').next());
                (def.id.as_str(), interface)
            })
            .collect();
        if statements.is_empty() {
            return found;
        }
        let constants = java::Constants::collect(self.java.values());
        let statements: Vec<_> = statements
            .into_iter()
            .map(|(id, interface)| (id, interface, constants.names_ending(last_word(id))))
            .collect();
        let mut sources: Vec<PathBuf> = self.java.keys().cloned().collect();
        sources.sort();
        let uses = in_parallel(&sources, &|source| {
            let text = match self.open.get(source) {
                Some(rope) => rope.to_string(),
                None => read_text(source)?,
            };
            let mut uses: Vec<_> = statements
                .iter()
                .flat_map(|(id, interface, names)| {
                    let mut found = self.composed_uses(&text, id, names, &constants);
                    let whole: Vec<_> = found.iter().map(|(range, ..)| range.clone()).collect();
                    found.extend(self.statement_uses(&text, id, *interface, &whole));
                    found
                })
                .collect();
            uses.sort_by_key(|(range, ..)| range.start);
            (!uses.is_empty()).then(|| (source.clone(), uses))
        });
        for (source, uses) in uses {
            for (range, targets, text) in uses {
                push(&source, range, targets, text);
            }
        }
        found
    }

    /// Java 글에서 매퍼 문장 `id`를 상수로 쓰거나 이어 쓴 자리(`list(SELECT_LIST)`, `NS + "selectList"`)와 그것이
    /// 가리키는 문장들. `names`는 값이 id의 마지막 마디로 끝나는 상수들이다. 자리는 식의 마지막 조각이다.
    fn composed_uses(
        &self,
        text: &str,
        id: &str,
        names: &[&str],
        constants: &java::Constants<'_>,
    ) -> Vec<(Range<usize>, Vec<Place>, Text)> {
        let quoted = || text.contains('+') && text.contains(&format!("{}\"", last_word(id)));
        if !names.iter().any(|name| text.contains(name)) && !quoted() {
            return Vec::new();
        }
        let resolve = |value: &str, owner: &str| constants.value_in(value, owner);
        let targets = |id: String| self.statements(Some(Target::StatementId(id)));
        java::composed(text)
            .into_iter()
            .filter_map(|c| {
                let whole = resolve(&c.value, &c.owner).filter(|v| v.ends_with(id))?;
                let found = targets(whole);
                let Some(constant) = c.tail_constant else {
                    let start = c.tail.end - c.tail.len().min(id.len());
                    return Some((start..c.tail.end, found, Text::Name));
                };
                let alone = resolve(&constant, &c.owner).map(targets);
                let kind = match alone.as_ref() == Some(&found) {
                    true => Text::Constant,
                    false => Text::Part,
                };
                Some((c.tail, found, kind))
            })
            .collect()
    }

    /// Java 글에서 매퍼 문장을 부르는 이 이름의 자리(Mapper 메서드의 선언·호출, 문자열 id의 끝)와 그것이 가리키는
    /// 문장들. `interface`는 namespace의 짧은 이름이고, `composed`는 `composed_uses`가 이미 찾은 자리다.
    fn statement_uses(
        &self,
        text: &str,
        id: &str,
        interface: Option<&str>,
        composed: &[Range<usize>],
    ) -> Vec<(Range<usize>, Vec<Place>, Text)> {
        let typed = interface.is_some_and(|name| text.contains(name));
        text.match_indices(id)
            .map(|(at, _)| at..at + id.len())
            .filter(|range| {
                // 자리마다 파일을 다시 분석하므로, 메서드 이름이나 문자열의 끝이 아니면 먼저 거른다.
                let rest = &text[range.end..];
                rest.starts_with('"') || (typed && rest.trim_start().starts_with('('))
            })
            .filter(|range| !composed.iter().any(|c| c.end == range.end))
            .map(|range| {
                let targets = self.statements(java::target_at(text, range.start));
                (range, targets, Text::Name)
            })
            .collect()
    }

    /// 커서를 품은 매퍼 XML 문장(`<select>` 등의 안 어디든). Java는 jdt.ls가 답한다.
    fn prepare_calls(&self, params: &Value) -> Value {
        let (Some(path), Ok(position)) = (
            document_path(params),
            serde_json::from_value::<Position>(params["position"].clone()),
        ) else {
            return Value::Null;
        };
        let Some(mapper) = self.index.mappers.get(&path) else {
            return Value::Null;
        };
        let rope = self.rope(&path);
        let offset = rope.char_to_byte(from_lsp(&rope, position, ENCODING));
        mapper::statement_sql(&rope.to_string())
            .into_iter()
            .filter(|s| s.element.contains(&offset))
            .find_map(|s| {
                let inside = |d: &&mapper::Def| s.element.contains(&d.range.start);
                let def = mapper.defs.iter().find(inside)?;
                (def.kind == Kind::Statement).then(|| self.statement_item(&path, &def.range))?
            })
            .map_or(Value::Null, |item| json!([item]))
    }

    /// 매퍼 문장이면 그것을 부르는 Java 메서드(Mapper 인터페이스의 같은 이름 메서드와, 문자열 id로 부르는 DAO
    /// 메서드), 컨트롤러 메서드면 그 요청 주소를 쓰는 화면,
    /// 스크립트면 그것을 싣는 화면, JSP면 그것을 뷰로 돌려주는 컨트롤러 메서드와 넣는 화면. Java끼리의 호출은
    /// jdt.ls가 답한다.
    fn incoming_calls(&self, params: &Value) -> Value {
        let Some((path, offset)) = self.item_at(params) else {
            return Value::Null;
        };
        if is_java(&path) {
            return Value::Array(self.pages_calling(&path, params));
        }
        if is_jsp(&path) {
            let mut calls = self.caller_calls(self.controllers_rendering(&path));
            calls.extend(self.pages_including(&path));
            return Value::Array(calls);
        }
        if is_page(&path) {
            return Value::Array(self.pages_loading(&path));
        }
        let Some(def) = self.index.mappers.get(&path).and_then(|m| {
            let at = |d: &&mapper::Def| d.kind == Kind::Statement && d.range.start == offset;
            m.defs.iter().find(at)
        }) else {
            return Value::Null;
        };
        let mut callers: Vec<Caller> = self
            .xml_targets(&path, offset)
            .into_iter()
            .map(|(file, range)| Caller {
                owner: self.type_at(&file, &range),
                name: def.id.clone(),
                file,
                range,
                from: Vec::new(),
            })
            .collect();
        let here = (path.clone(), def.range.clone());
        // Mapper 인터페이스가 없으면 DAO 방식이다. id로 끝나는 문자열이나 상수가 든 Java 파일만 분석한다.
        let dao = callers.is_empty();
        let quoted = format!("{}\"", last_word(&def.id));
        let constants = java::Constants::collect(self.java.values());
        let names = constants.names_ending(last_word(&def.id));
        for file in self.java.keys().filter(|_| dao) {
            let text = self.rope(file).to_string();
            if !text.contains(&quoted) && !names.iter().any(|name| text.contains(name)) {
                continue;
            }
            for arg in java::string_args(&text) {
                let id = constants.value_of(&arg).map(Target::StatementId);
                if !self.statements(id).contains(&here) {
                    continue;
                }
                add_caller(&mut callers, file, &arg);
            }
        }
        Value::Array(self.caller_calls(callers))
    }

    /// 이 Java 메서드가 부르는 매퍼 문장: Mapper 인터페이스 메서드면 그 문장, 아니면 안에서 문자열 id로
    /// 부르는 문장들.
    fn outgoing_calls(&self, params: &Value) -> Value {
        let Some((path, offset)) = self.item_at(params).filter(|(path, _)| is_java(path)) else {
            return Value::Null;
        };
        let rope = self.rope(&path);
        let mut calls: Vec<Value> = Vec::new();
        let mut push = |target: (PathBuf, Range<usize>), from: Option<&Range<usize>>| {
            let item = self.statement_item(&target.0, &target.1);
            let from = from.map(|r| lsp_range(&rope, r));
            let Some(item) = item else {
                return;
            };
            match (calls.iter_mut().find(|c| c["to"] == item), from) {
                (Some(call), Some(from)) => {
                    if let Some(ranges) = call["fromRanges"].as_array_mut() {
                        ranges.push(json!(from));
                    }
                }
                (Some(_), None) => {}
                (None, from) => {
                    let from: Vec<_> = from.into_iter().collect();
                    calls.push(json!({ "to": item, "fromRanges": from }));
                }
            }
        };
        let target = java::target_at(&rope.to_string(), offset);
        if let Some(target @ Target::Method { .. }) = target {
            self.statements(Some(target))
                .into_iter()
                .for_each(|t| push(t, None));
        }
        let constants = java::Constants::collect(self.java.values());
        let args = java::string_args(&rope.to_string());
        for arg in args.iter().filter(|a| a.method_range.contains(&offset)) {
            let id = constants.value_of(arg).map(Target::StatementId);
            for target in self.statements(id) {
                push(target, Some(&arg.range));
            }
        }
        Value::Array(calls)
    }

    /// 호출 계층 항목(다른 서버가 만든 것일 수 있다)의 파일과 이름 시작 바이트.
    fn item_at(&self, params: &Value) -> Option<(PathBuf, usize)> {
        let item = params.get("item")?;
        let uri = serde_json::from_value::<Uri>(item.get("uri")?.clone()).ok()?;
        let path = uri_to_path(&uri)?;
        let start = item.pointer("/selectionRange/start")?.clone();
        let position = serde_json::from_value::<Position>(start).ok()?;
        let rope = self.rope(&path);
        let offset = rope.char_to_byte(from_lsp(&rope, position, ENCODING));
        Some((path, offset))
    }

    /// 매퍼 문장(id의 바이트 범위)의 호출 계층 항목. 설명은 SQL 첫 부분이다.
    fn statement_item(&self, path: &Path, id: &Range<usize>) -> Option<Value> {
        let rope = self.rope(path);
        let text = rope.to_string();
        let sql = mapper::statement_sql(&text)
            .into_iter()
            .find(|s| s.element.contains(&id.start))
            .map(|s| s.sql.split_whitespace().collect::<Vec<_>>().join(" "))
            .unwrap_or_default();
        let mut detail: String = sql.chars().take(MAX_SQL_DETAIL).collect();
        if detail.len() < sql.len() {
            detail.push('…');
        }
        call_item(path, &rope, text.get(id.clone())?, &detail, id)
    }

    /// 이 이름 자리의 메서드가 든 타입의 FQN.
    fn type_at(&self, file: &Path, method: &Range<usize>) -> String {
        self.java
            .get(file)
            .and_then(|j| {
                let owns = |t: &&TypeDecl| t.methods.iter().any(|m| m.range == *method);
                j.types.iter().find(owns)
            })
            .map(|t| t.fqn.clone())
            .unwrap_or_default()
    }

    /// 대상들을 LSP 위치 목록으로. 없으면 null.
    fn locations(&self, targets: Vec<(PathBuf, Range<usize>)>) -> Value {
        // 대상 파일마다 한 번만 읽는다(열려 있으면 편집 중인 내용).
        let mut ropes: HashMap<PathBuf, Rope> = HashMap::new();
        let mut locations = Vec::new();
        for (target, range) in targets {
            let rope = ropes.entry(target.clone()).or_insert_with(|| {
                self.open
                    .get(&target)
                    .cloned()
                    .unwrap_or_else(|| Rope::from_str(&read_text(&target).unwrap_or_default()))
            });
            if let Ok(uri) = path_to_uri(&target) {
                let location = json!({ "uri": uri, "range": lsp_range(rope, &range) });
                if !locations.contains(&location) {
                    locations.push(location);
                }
            }
        }
        if locations.is_empty() {
            Value::Null
        } else {
            Value::Array(locations)
        }
    }

    /// XML: 참조(refid·resultMap·select) → 정의, MyBatis 문장 id → Mapper 인터페이스 메서드.
    /// Spring XML이면 빈 참조·class·property·플레이스홀더·import.
    fn xml_targets(&self, path: &Path, offset: usize) -> Vec<(PathBuf, Range<usize>)> {
        let Some(mapper) = self.index.mappers.get(path) else {
            return self
                .spring
                .get(path)
                .map(|config| self.spring_targets(path, config, offset))
                .unwrap_or_default();
        };
        let within = |range: &Range<usize>| range.start <= offset && offset <= range.end;
        if let Some(reference) = mapper.refs.iter().find(|r| within(&r.range)) {
            return self
                .index
                .targets(mapper, reference)
                .into_iter()
                .map(|(found, def)| {
                    (
                        found.cloned().unwrap_or_else(|| path.to_path_buf()),
                        def.range.clone(),
                    )
                })
                .collect();
        }
        let statement = mapper
            .defs
            .iter()
            .find(|d| d.kind == Kind::Statement && within(&d.range));
        match (statement, &mapper.namespace, mapper.dialect) {
            (Some(def), Some(namespace), Dialect::MyBatis) => self
                .java
                .iter()
                .flat_map(|(file, java)| {
                    java.types
                        .iter()
                        .filter(|t| t.is_interface && &t.fqn == namespace)
                        .flat_map(|t| t.methods.iter().filter(|m| m.name == def.id))
                        .map(|m| (file.clone(), m.range.clone()))
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    /// `.properties`에서 이 키를 둔 자리. 한 파일에 겹쳐 있으면 Java가 쓰는 마지막 것이다.
    fn property_targets(&self, name: &str) -> Vec<(PathBuf, Range<usize>)> {
        self.property_keys
            .iter()
            .filter_map(|(file, keys)| {
                let (_, range) = keys.iter().rev().find(|(key, _)| key == name)?;
                Some((file.clone(), range.clone()))
            })
            .collect()
    }

    /// JSP: include 경로 → 그 파일, 메시지 키 → `.properties`의 그 줄.
    fn jsp_targets(&self, path: &Path, text: &str, offset: usize) -> Vec<(PathBuf, Range<usize>)> {
        if let Some(key) = web::message_key_at(text, offset) {
            return self.property_targets(key);
        }
        let root = web::web_root_for(&self.web_roots, path).map(PathBuf::as_path);
        web::include_at(text, offset)
            .and_then(|include| web::resolve(include, path, root))
            .map(|target| vec![(target, 0..0)])
            .unwrap_or_default()
    }

    /// Java: Mapper 메서드(선언·호출)나 문자열 문장 id → 매퍼 XML 문장, 문자열 뷰 이름 → JSP(Tiles 정의면
    /// 그 정의가 적은 JSP), 둘 다 아닌 문자열이 메시지 키면 → `.properties`의 그 줄.
    fn java_targets(&self, text: &str, offset: usize) -> Vec<(PathBuf, Range<usize>)> {
        // 상수로 쓰거나 이은 것(`return VIEW_LIST;`, `list(NS + "selectList")`)은 풀어 본다.
        let constants = java::Constants::collect(self.java.values());
        let composed = composed_at(text, offset, &constants);
        // 메시지 키는 통째로 적은 문자열만 본다. 상수 이름에서도 찾으면 `title` 같은 흔한 값 때문에 선언으로 바로
        // 가던 것이 목록이 된다.
        let whole = composed.is_none();
        let target = match composed {
            Some((value, _)) => Some(Target::StatementId(value)),
            None => java::target_at(text, offset),
        };
        // 컨트롤러가 돌려주는 뷰 이름(`return "sample/list";`, `new ModelAndView("…")`). 파일이
        // 있을 때만 대상이라 다른 문자열에 잘못 붙지 않는다.
        let views = match &target {
            Some(Target::StatementId(name)) => self.view_files(name),
            _ => Vec::new(),
        };
        let keys = match &target {
            Some(Target::StatementId(key)) if whole => self.property_targets(key),
            _ => Vec::new(),
        };
        let found: Vec<_> = self
            .statements(target)
            .into_iter()
            .chain(views.into_iter().map(|view| (view, 0..0)))
            .collect();
        if found.is_empty() { keys } else { found }
    }

    /// 뷰 이름이 가리키는 JSP: Tiles 정의가 적은 것, 그다음 뷰 리졸버의 접두사·접미사로 찾은 것.
    fn view_files(&self, name: &str) -> Vec<PathBuf> {
        // 설정 파일 순으로 본다(정의가 겹치면 먼저 읽힌 것이 이긴다).
        let mut files: Vec<_> = self.tiles.iter().collect();
        files.sort_by_key(|(path, _)| *path);
        let defs: Vec<&web::TilesDef> = files.into_iter().flat_map(|(_, d)| d).collect();
        let mut views = web::tiles_files(name, &defs, &self.web_roots);
        for view in web::view_files(name, &self.views, &self.web_roots) {
            if !views.contains(&view) {
                views.push(view);
            }
        }
        views
    }

    /// 커서가 `void` 처리 메서드의 이름이면 요청 경로로 만든 뷰 이름의 JSP.
    fn default_views(&self, path: &Path, offset: usize) -> Vec<(PathBuf, Range<usize>)> {
        let mut found = Vec::new();
        for (file, _, endpoint) in self.endpoints() {
            let here = endpoint.name_range.start <= offset && offset <= endpoint.name_range.end;
            if file != path || !endpoint.void || !here {
                continue;
            }
            for view in
                web::default_view(&endpoint.path).map_or_else(Vec::new, |v| self.view_files(&v))
            {
                if !found.iter().any(|(f, _)| *f == view) {
                    found.push((view, 0..0));
                }
            }
        }
        found
    }

    /// 이 JSP를 뷰 이름으로 돌려주는 컨트롤러 메서드(`return "member/list"`, `new ModelAndView("…")`, 요청
    /// 경로로 뷰를 고르는 `void` 메서드). 뷰 이름에는 파일 이름이 든다고 보고, 그 글자가 없는 Java 파일은
    /// 풀지 않는다.
    fn controllers_rendering(&self, page: &Path) -> Vec<Caller> {
        let Some(stem) = page.file_stem().map(|s| s.to_string_lossy()) else {
            return Vec::new();
        };
        let constants = java::Constants::collect(self.java.values());
        // 뷰 이름을 상수로 쓰면(`return VIEW_LIST;`) 파일에는 그 상수의 이름만 있다.
        let mut words = vec![stem.as_ref()];
        words.extend(constants.names_containing(&stem));
        let mut callers: Vec<Caller> = Vec::new();
        for (file, ty, endpoint) in self.endpoints() {
            let shows = |view: String| self.view_files(&view).iter().any(|v| v == page);
            if !endpoint.void
                || !endpoint.path.contains(stem.as_ref())
                || !web::default_view(&endpoint.path).is_some_and(shows)
            {
                continue;
            }
            let same = |c: &Caller| c.file == *file && c.range == endpoint.name_range;
            if !callers.iter().any(same) {
                callers.push(Caller {
                    owner: ty.fqn.clone(),
                    name: endpoint.method.clone(),
                    file: file.clone(),
                    range: endpoint.name_range.clone(),
                    from: vec![endpoint.name_range.clone()],
                });
            }
        }
        for file in self.java.keys() {
            let text = self.rope(file).to_string();
            if !words.iter().any(|w| text.contains(w)) {
                continue;
            }
            for arg in java::string_args(&text) {
                let Some(view) = constants.value_of(&arg) else {
                    continue;
                };
                if !view.contains(stem.as_ref())
                    || !self.view_files(&view).iter().any(|v| v == page)
                {
                    continue;
                }
                add_caller(&mut callers, file, &arg);
            }
        }
        callers
    }

    /// 부르는 메서드들을 들어오는 호출로(파일, 자리 순).
    fn caller_calls(&self, mut callers: Vec<Caller>) -> Vec<Value> {
        callers.sort_by(|a, b| (&a.file, a.range.start).cmp(&(&b.file, b.range.start)));
        callers
            .iter()
            .filter_map(|c| {
                let rope = self.rope(&c.file);
                let name = format!("{}()", c.name);
                let item = call_item(&c.file, &rope, &name, &c.owner, &c.range)?;
                let from: Vec<_> = c.from.iter().map(|r| lsp_range(&rope, r)).collect();
                Some(json!({ "from": item, "fromRanges": from }))
            })
            .collect()
    }

    /// 단서가 가리키는 매퍼 문장들.
    fn statements(&self, target: Option<Target>) -> Vec<(PathBuf, Range<usize>)> {
        let found = match target {
            Some(Target::Method { namespace, name }) => self.index.find(
                Kind::Statement,
                |m| m.namespace.as_deref() == Some(namespace.as_str()),
                &name,
            ),
            // DAO 방식: "namespace.id"(MyBatis·iBatis), iBatis는 id 그대로도 쓴다.
            Some(Target::StatementId(id)) => {
                let mut found = self.index.qualified(Kind::Statement, &id);
                found.extend(self.index.find(
                    Kind::Statement,
                    |m| m.dialect == Dialect::IBatis,
                    &id,
                ));
                found
            }
            None => Vec::new(),
        };
        found
            .into_iter()
            .filter_map(|(file, def)| Some((file?.clone(), def.range.clone())))
            .collect()
    }

    /// 자동완성: `#{}` 안의 속성(VO 필드·`@Param` 이름), 클래스 이름을 받는 속성값,
    /// resultMap의 `property`.
    fn completion(&self, params: &Value) -> Value {
        let Some(path) = document_path(params) else {
            return Value::Null;
        };
        let (Some(rope), Ok(position)) = (
            self.open.get(&path),
            serde_json::from_value::<Position>(params["position"].clone()),
        ) else {
            return Value::Null;
        };
        let text = rope.to_string();
        let offset = rope.char_to_byte(from_lsp(rope, position, ENCODING));
        if is_jsp(&path) {
            return match self.jsp_items(&path, rope, &text, offset) {
                Some(items) => json!({ "isIncomplete": false, "items": items }),
                None => Value::Null,
            };
        }
        if is_java(&path) {
            return match self.jpql_items(rope, &text, offset) {
                Some(items) => json!({ "isIncomplete": false, "items": items }),
                None => Value::Null,
            };
        }
        let Some(mapper) = self.index.mappers.get(&path) else {
            if !self.spring.contains_key(&path) {
                return Value::Null;
            }
            return match self.spring_items(rope, &text, offset) {
                Some((items, incomplete)) => json!({ "isIncomplete": incomplete, "items": items }),
                None => Value::Null,
            };
        };
        let (items, incomplete) = match mapper::context_at(&text, mapper.dialect, offset) {
            Some(Context::Parameter {
                parameter_type,
                statement_id,
                path,
            }) => (
                self.parameter_items(
                    mapper,
                    parameter_type.as_deref(),
                    statement_id.as_deref(),
                    &path,
                ),
                false,
            ),
            Some(Context::Property { owner }) => {
                let fields = owner
                    .and_then(|owner| self.class(&self.resolve_alias(&owner)))
                    .map(|(file, decl)| self.fields(file, decl))
                    .unwrap_or_default();
                (field_items(&fields), false)
            }
            Some(Context::ClassName { replace, typed }) => {
                self.class_items(rope, replace, &typed, true)
            }
            None => return Value::Null,
        };
        json!({ "isIncomplete": incomplete, "items": items })
    }

    /// JSP: 태그 라이브러리의 태그 이름, 사용자 정의 태그의 속성 이름, EL 함수.
    fn jsp_items(&self, path: &Path, rope: &Rope, text: &str, offset: usize) -> Option<Vec<Value>> {
        let site = taglib::site_at(text, offset)?;
        let libraries = self.taglibs_for(path, text);
        let library = |prefix: &str| {
            libraries
                .iter()
                .find(|(p, _)| p == prefix)
                .map(|(_, library)| *library)
        };
        let edit = |label: String,
                    filter: &str,
                    detail: &str,
                    kind: u8,
                    range: &Range<usize>,
                    new_text: &str| {
            json!({
                "label": label,
                "kind": kind,
                "detail": detail,
                "filterText": filter,
                "textEdit": { "range": lsp_range(rope, range), "newText": new_text },
            })
        };
        let items = match site {
            // 접두사를 치는 중: 선언된 모든 라이브러리의 `접두사:태그`.
            Site::Tag {
                prefix: None,
                replace,
            } => libraries
                .iter()
                .flat_map(|(prefix, library)| library.tags.iter().map(move |t| (prefix, t)))
                .map(|(prefix, tag)| {
                    let label = format!("{prefix}:{}", tag.name);
                    edit(label.clone(), &label, &tag.description, 1, &replace, &label)
                })
                .collect(),
            Site::Tag {
                prefix: Some(prefix),
                replace,
            } => library(&prefix)?
                .tags
                .iter()
                .map(|tag| {
                    edit(
                        format!("{prefix}:{}", tag.name),
                        &tag.name,
                        &tag.description,
                        1,
                        &replace,
                        &tag.name,
                    )
                })
                .collect(),
            Site::Attribute {
                prefix,
                tag,
                written,
                replace,
            } => {
                let tag = library(&prefix)?.tags.iter().find(|t| t.name == tag)?;
                let written = &text[written];
                tag.attributes
                    .iter()
                    .filter(|a| jsp::attribute(written, &a.name).is_none())
                    .map(|a| {
                        let mut item = edit(
                            a.name.clone(),
                            &a.name,
                            if a.required { "필수" } else { "" },
                            1,
                            &replace,
                            &a.name,
                        );
                        // 필수 속성을 먼저 보여 준다.
                        item["sortText"] = json!(format!("{}{}", u8::from(!a.required), a.name));
                        item
                    })
                    .collect()
            }
            Site::Function { prefix, replace } => library(&prefix)?
                .functions
                .iter()
                .map(|f| edit(f.name.clone(), &f.name, &f.signature, 3, &replace, &f.name))
                .collect(),
        };
        Some(items)
    }

    /// 이 JSP에서 쓸 수 있는 (접두사, 라이브러리). 정적 include로 읽는 공통 파일의 선언도 따라간다.
    fn taglibs_for(&self, path: &Path, text: &str) -> Vec<(String, &Library)> {
        let root = web::web_root_for(&self.web_roots, path).map(PathBuf::as_path);
        let mut declared = taglib::declared(text);
        let mut pending: Vec<(PathBuf, usize)> = web::static_includes(text)
            .into_iter()
            .filter_map(|include| web::resolve(include, path, root))
            .map(|file| (file, 1))
            .collect();
        let mut seen = HashSet::new();
        while let Some((file, depth)) = pending.pop() {
            if !seen.insert(file.clone()) {
                continue;
            }
            let Some(included) = self
                .open
                .get(&file)
                .map(Rope::to_string)
                .or_else(|| read_text(&file))
            else {
                continue;
            };
            declared.extend(taglib::declared(&included));
            if depth < MAX_INCLUDE_DEPTH {
                pending.extend(
                    web::static_includes(&included)
                        .into_iter()
                        .filter_map(|include| web::resolve(include, &file, root))
                        .map(|next| (next, depth + 1)),
                );
            }
        }
        let mut found: Vec<(String, &Library)> = Vec::new();
        for (prefix, uri) in declared {
            if found.iter().any(|(p, _)| *p == prefix) {
                continue;
            }
            if let Some(library) = self.library(&uri, path, root) {
                found.push((prefix, library));
            }
        }
        found
    }

    /// taglib uri의 라이브러리: TLD가 밝힌 uri, `web.xml` 매핑, 또는 `.tld` 경로 그대로.
    fn library(&self, uri: &str, path: &Path, root: Option<&Path>) -> Option<&Library> {
        if let Some(&i) = self.taglib_uris.get(uri) {
            return self.libraries.get(i);
        }
        let location = self.taglib_locations.get(uri).map_or(uri, String::as_str);
        let file = web::resolve(location, path, root)?;
        self.libraries.get(*self.taglib_files.get(&file)?)
    }

    /// 라이브러리를 넣는다. 같은 uri가 이미 있으면 먼저 넣은 것(프로젝트 것)을 쓴다.
    fn add_library(&mut self, file: Option<PathBuf>, tld: Tld) {
        let i = self.libraries.len();
        self.libraries.push(tld.library);
        if let Some(uri) = tld.uri {
            self.taglib_uris.entry(uri).or_insert(i);
        }
        if let Some(file) = file {
            self.taglib_files.insert(file, i);
        }
    }

    /// `#{}` 안 속성. 타입은 문장의 parameterType(별칭 풀기), 없으면 namespace 인터페이스 메서드의
    /// 매개변수에서 찾는다. `path`(`user.` 같은 앞 조각)를 따라 필드의 타입으로 내려간다.
    fn parameter_items(
        &self,
        mapper: &mapper::Mapper,
        parameter_type: Option<&str>,
        statement_id: Option<&str>,
        path: &[String],
    ) -> Vec<Value> {
        let mut current: Option<(&JavaFile, &TypeDecl)> = None;
        let mut rest = path;
        if let Some(ty) = parameter_type {
            if is_map(ty) {
                return Vec::new();
            }
            current = self.class(&self.resolve_alias(ty));
        } else if let (Some(namespace), Some(id)) = (&mapper.namespace, statement_id) {
            let method = self.java.values().find_map(|file| {
                file.types
                    .iter()
                    .filter(|t| t.is_interface && &t.fqn == namespace)
                    .flat_map(|t| t.methods.iter())
                    .find(|m| m.name == id)
                    .map(|m| (file, m))
            });
            let Some((file, method)) = method else {
                return Vec::new();
            };
            let bound: Vec<&java::Param> =
                method.params.iter().filter(|p| p.bound.is_some()).collect();
            if !bound.is_empty() {
                // `@Param`이 있으면 그 이름이 첫 조각이다.
                let Some((first, more)) = path.split_first() else {
                    return bound
                        .iter()
                        .map(|p| item(p.bound.as_deref().unwrap_or_default(), &p.ty, 6))
                        .collect();
                };
                let param = bound
                    .iter()
                    .find(|p| p.bound.as_deref() == Some(first.as_str()));
                current = param.and_then(|p| self.class(&file.resolve(&p.ty)));
                rest = more;
            } else if let [param] = method.params.as_slice() {
                current = self.class(&file.resolve(&param.ty));
            }
        }
        for segment in rest {
            let Some((file, decl)) = current else {
                return Vec::new();
            };
            let field = self
                .fields(file, decl)
                .into_iter()
                .find(|(f, _)| &f.name == segment);
            current = field.and_then(|(f, owner)| self.class(&owner.resolve(&f.ty)));
        }
        current
            .map(|(file, decl)| field_items(&self.fields(file, decl)))
            .unwrap_or_default()
    }

    /// 클래스 이름 후보: 프로젝트 클래스(단순 이름이나 FQN이 친 값으로 시작), 별칭, MyBatis 기본 별칭.
    /// 고르면 속성값 전체를 FQN(별칭이면 별칭)으로 바꾼다.
    /// `mybatis`면 MyBatis 별칭(typeAlias·기본 별칭)도 함께 보여 준다.
    fn class_items(
        &self,
        rope: &Rope,
        replace: Range<usize>,
        typed: &str,
        mybatis: bool,
    ) -> (Vec<Value>, bool) {
        let range = lsp_range(rope, &replace);
        let typed = typed.to_lowercase();
        let simple_typed = typed.rsplit('.').next().unwrap_or(&typed);
        let edit = |label: &str, detail: &str, kind: u8, new_text: &str| {
            json!({
                "label": label,
                "kind": kind,
                "detail": detail,
                "filterText": label,
                "textEdit": { "range": range, "newText": new_text },
            })
        };
        let mut items = Vec::new();
        let mut classes: Vec<&str> = self
            .java
            .values()
            .flat_map(|f| f.types.iter().map(|t| t.fqn.as_str()))
            .filter(|fqn| {
                let lower = fqn.to_lowercase();
                let simple = lower.rsplit('.').next().unwrap_or(&lower);
                simple.starts_with(simple_typed) || lower.starts_with(&typed)
            })
            .collect();
        classes.sort_unstable();
        classes.dedup();
        let incomplete = classes.len() > MAX_CLASS_ITEMS;
        for fqn in classes.into_iter().take(MAX_CLASS_ITEMS) {
            let (package, simple) = fqn.rsplit_once('.').unwrap_or(("", fqn));
            items.push(edit(simple, package, 7, fqn));
        }
        if !mybatis {
            return (items, incomplete);
        }
        for aliases in self.aliases.values() {
            for (alias, ty) in &aliases.explicit {
                if alias.to_lowercase().starts_with(simple_typed) {
                    items.push(edit(alias, &format!("별칭 → {ty}"), 18, alias));
                }
            }
        }
        for alias in BUILTIN_ALIASES
            .iter()
            .filter(|a| a.starts_with(simple_typed))
        {
            items.push(edit(alias, "MyBatis 기본 별칭", 18, alias));
        }
        (items, incomplete)
    }

    fn resolve_alias(&self, name: &str) -> String {
        let aliases: Vec<&Aliases> = self.aliases.values().collect();
        let classes: Vec<&str> = self
            .java
            .values()
            .flat_map(|f| f.types.iter().map(|t| t.fqn.as_str()))
            .collect();
        mapper::resolve_alias(name, &aliases, &classes)
    }

    fn class(&self, fqn: &str) -> Option<(&JavaFile, &TypeDecl)> {
        self.java
            .values()
            .find_map(|file| file.types.iter().find(|t| t.fqn == fqn).map(|t| (file, t)))
    }

    /// 프로젝트의 모든 빈 이름(Spring XML의 id·name·alias, `@Component` 계열·`@Bean`).
    fn bean_names(&self) -> HashSet<&str> {
        self.spring
            .values()
            .flat_map(|c| c.defs.iter().map(|d| d.name.as_str()))
            .chain(
                self.java
                    .values()
                    .flat_map(|f| f.types.iter())
                    .flat_map(|t| t.beans.iter().map(|(name, _)| name.as_str())),
            )
            .collect()
    }

    /// 이 빈 이름의 정의(XML 빈, Java 클래스·`@Bean` 메서드).
    fn bean_targets(&self, name: &str) -> Vec<(PathBuf, Range<usize>)> {
        let xml = self.spring.iter().flat_map(|(file, config)| {
            config
                .defs
                .iter()
                .filter(|d| d.name == name)
                .map(|d| (file.clone(), d.range.clone()))
        });
        let java = self.java.iter().flat_map(|(file, java)| {
            java.types
                .iter()
                .flat_map(|t| t.beans.iter())
                .filter(|(bean, _)| bean == name)
                .map(|(_, range)| (file.clone(), range.clone()))
        });
        xml.chain(java).collect()
    }

    /// 클래스와 상위 클래스들(프로젝트 안에서 찾은 것만). 끝까지 프로젝트 안이면 true도 함께 준다
    /// (상위 클래스가 라이브러리면 그쪽 property를 몰라 검증하지 않는다).
    fn hierarchy(&self, fqn: &str) -> (Vec<(&JavaFile, &TypeDecl)>, bool) {
        let mut found = Vec::new();
        let mut current = self.class(fqn);
        let mut seen = HashSet::new();
        while let Some((file, decl)) = current {
            if !seen.insert(decl.fqn.as_str()) {
                break;
            }
            found.push((file, decl));
            let Some(parent) = &decl.superclass else {
                return (found, true);
            };
            current = self.class(&file.resolve(parent));
        }
        let complete = !found.is_empty() && current.is_some();
        (found, complete)
    }

    /// 클래스의 property(setter `setX`가 있거나 같은 이름의 필드): (이름, 타입, 파일, 범위).
    fn bean_properties(&self, fqn: &str) -> Vec<(String, String, PathBuf, Range<usize>)> {
        let mut found: Vec<(String, String, PathBuf, Range<usize>)> = Vec::new();
        let (hierarchy, _) = self.hierarchy(fqn);
        let file_of = |decl: &TypeDecl| {
            self.java
                .iter()
                .find(|(_, f)| f.types.iter().any(|t| t.fqn == decl.fqn))
                .map(|(path, _)| path.clone())
                .unwrap_or_default()
        };
        for (_, decl) in hierarchy {
            let path = file_of(decl);
            for method in &decl.methods {
                if let Some(rest) = method.name.strip_prefix("set")
                    && method.params.len() == 1
                    && let Some(first) = rest.chars().next()
                {
                    let name: String = first.to_lowercase().chain(rest.chars().skip(1)).collect();
                    if !found.iter().any(|(n, ..)| *n == name) {
                        found.push((
                            name,
                            method.params[0].ty.clone(),
                            path.clone(),
                            method.range.clone(),
                        ));
                    }
                }
            }
            for field in &decl.fields {
                if !found.iter().any(|(n, ..)| *n == field.name) {
                    found.push((
                        field.name.clone(),
                        field.ty.clone(),
                        path.clone(),
                        field.range.clone(),
                    ));
                }
            }
        }
        found
    }

    /// Spring XML 진단: 없는 빈 참조, 프로젝트 패키지인데 없는 클래스, 프로젝트 클래스에 없는 property.
    fn spring_findings(&self, config: &Config) -> Vec<Finding> {
        let beans = self.bean_names();
        let packages: HashSet<&str> = self
            .java
            .values()
            .filter_map(|f| f.package.as_deref())
            .collect();
        let mut findings = Vec::new();
        for usage in &config.refs {
            if !beans.contains(usage.name.as_str()) {
                findings.push(Finding {
                    range: usage.range.clone(),
                    severity: Severity::Warning,
                    code: "unresolved-bean",
                    message: format!(
                        "빈 '{}'을(를) 찾을 수 없습니다(Spring XML 설정, @Component 계열, @Bean에 없음).",
                        usage.name
                    ),
                });
            }
        }
        for usage in &config.classes {
            let package = usage.name.rsplit_once('.').map(|(p, _)| p);
            if !usage.name.contains('$')
                && package.is_some_and(|p| packages.contains(p))
                && self.class(&usage.name).is_none()
            {
                findings.push(Finding {
                    range: usage.range.clone(),
                    severity: Severity::Warning,
                    code: "unresolved-class",
                    message: format!("클래스 {}을(를) 프로젝트에서 찾을 수 없습니다.", usage.name),
                });
            }
        }
        for property in &config.properties {
            let Some(owner) = &property.owner else {
                continue;
            };
            let (hierarchy, complete) = self.hierarchy(owner);
            if !complete || hierarchy.first().is_some_and(|(_, d)| d.is_interface) {
                continue;
            }
            // `a.b`처럼 이어 쓴 경로는 첫 조각만 본다.
            let name = property.name.split('.').next().unwrap_or(&property.name);
            if !self.bean_properties(owner).iter().any(|(n, ..)| n == name) {
                findings.push(Finding {
                    range: property.range.clone(),
                    severity: Severity::Warning,
                    code: "unknown-property",
                    message: format!(
                        "{owner}에 property '{name}'이(가) 없습니다(setter·필드 없음). 실행하면 빈 생성 오류가 납니다."
                    ),
                });
            }
        }
        findings
    }

    /// Spring XML 정의로 이동: 빈 참조 → 빈, class → Java 클래스, property → setter·필드,
    /// `${키}` → 프로퍼티 파일, import → 파일.
    fn spring_targets(
        &self,
        path: &Path,
        config: &Config,
        offset: usize,
    ) -> Vec<(PathBuf, Range<usize>)> {
        let within = |range: &Range<usize>| range.start <= offset && offset <= range.end;
        if let Some(usage) = config.placeholders.iter().find(|u| within(&u.range)) {
            return self.property_targets(&usage.name);
        }
        if let Some(usage) = config.refs.iter().find(|u| within(&u.range)) {
            return self.bean_targets(&usage.name);
        }
        if let Some(usage) = config.classes.iter().find(|u| within(&u.range)) {
            return self
                .java
                .iter()
                .flat_map(|(file, java)| {
                    java.types
                        .iter()
                        .filter(|t| t.fqn == usage.name)
                        .map(|t| (file.clone(), t.range.clone()))
                })
                .collect();
        }
        if let Some(property) = config.properties.iter().find(|p| within(&p.range)) {
            let name = property.name.split('.').next().unwrap_or(&property.name);
            return property
                .owner
                .iter()
                .flat_map(|owner| self.bean_properties(owner))
                .filter(|(n, ..)| n == name)
                .map(|(_, _, file, range)| (file, range))
                .take(1)
                .collect();
        }
        if let Some(usage) = config.imports.iter().find(|u| within(&u.range)) {
            return self
                .import_file(path, &usage.name)
                .map(|f| vec![(f, 0..0)])
                .unwrap_or_default();
        }
        Vec::new()
    }

    /// `<import resource>` 경로: `classpath:`는 리소스 폴더 기준, `/`는 웹 루트, 아니면 이 파일 기준.
    fn import_file(&self, path: &Path, resource: &str) -> Option<PathBuf> {
        if resource.contains('*') || resource.contains("${") {
            return None;
        }
        if let Some(rest) = resource
            .strip_prefix("classpath*:")
            .or_else(|| resource.strip_prefix("classpath:"))
        {
            return self.resource_roots.iter().find_map(|root| {
                web::resolve(
                    &format!("/{}", rest.trim_start_matches('/')),
                    path,
                    Some(root),
                )
            });
        }
        let root = web::web_root_for(&self.web_roots, path).map(PathBuf::as_path);
        web::resolve(resource.trim_start_matches("file:"), path, root)
    }

    /// Spring XML 자동완성: class 이름, 빈 이름, property 이름, `${` 프로퍼티 키.
    fn spring_items(&self, rope: &Rope, text: &str, offset: usize) -> Option<(Vec<Value>, bool)> {
        let edit = |label: &str, detail: &str, kind: u8, range: &Range<usize>| {
            json!({
                "label": label,
                "kind": kind,
                "detail": detail,
                "filterText": label,
                "textEdit": { "range": lsp_range(rope, range), "newText": label },
            })
        };
        Some(match spring::site_at(text, offset)? {
            spring::Site::Class { replace, typed } => {
                self.class_items(rope, replace, &typed, false)
            }
            spring::Site::Bean { replace } => {
                let classes: HashMap<&str, &str> = self
                    .spring
                    .values()
                    .flat_map(|c| c.defs.iter())
                    .filter_map(|d| Some((d.name.as_str(), d.class.as_deref()?)))
                    .collect();
                let mut names: Vec<&str> = self.bean_names().into_iter().collect();
                names.sort_unstable();
                let items = names
                    .into_iter()
                    .map(|name| edit(name, classes.get(name).copied().unwrap_or(""), 6, &replace))
                    .collect();
                (items, false)
            }
            spring::Site::Property { owner, replace } => {
                let items = owner
                    .map(|owner| self.bean_properties(&owner))
                    .unwrap_or_default()
                    .iter()
                    .map(|(name, ty, ..)| edit(name, ty, 10, &replace))
                    .collect();
                (items, false)
            }
            spring::Site::Placeholder { replace } => {
                let mut keys: BTreeMap<&str, &Path> = BTreeMap::new();
                for (file, found) in &self.property_keys {
                    for (key, _) in found {
                        keys.entry(key).or_insert(file);
                    }
                }
                let items = keys
                    .into_iter()
                    .map(|(key, file)| {
                        let file = file
                            .file_name()
                            .map(|f| f.to_string_lossy())
                            .unwrap_or_default();
                        edit(key, &file, 10, &replace)
                    })
                    .collect();
                (items, false)
            }
        })
    }

    /// JPQL(`@Query` 등) 안: `FROM` 뒤 엔티티 이름, `별칭.` 뒤 엔티티 필드.
    fn jpql_items(&self, rope: &Rope, text: &str, offset: usize) -> Option<Vec<Value>> {
        let site = java::jpql_at(text, offset)?;
        let (word, typed) = jpa::word_at(&site.before)?;
        let replace = offset - typed..offset;
        let edit = |label: &str, detail: &str, kind: u8| {
            json!({
                "label": label,
                "kind": kind,
                "detail": detail,
                "filterText": label,
                "textEdit": { "range": lsp_range(rope, &replace), "newText": label },
            })
        };
        let entities = || {
            self.java
                .values()
                .flat_map(|f| f.types.iter().map(move |t| (f, t)))
                .filter(|(_, t)| t.entity.is_some())
        };
        match word {
            Word::Entity => Some(
                entities()
                    .map(|(_, t)| edit(t.entity.as_deref().unwrap_or_default(), &t.fqn, 7))
                    .collect(),
            ),
            Word::Field { alias, path } => {
                let entity = jpa::aliases(&site.query)
                    .into_iter()
                    .find(|(a, _)| *a == alias)
                    .map(|(_, e)| e)?;
                let (mut file, mut decl) =
                    entities().find(|(_, t)| t.entity.as_deref() == Some(entity.as_str()))?;
                // `b.writer.` → writer 필드의 타입으로 내려간다.
                for segment in &path {
                    let (field, owner) = self
                        .fields(file, decl)
                        .into_iter()
                        .find(|(f, _)| &f.name == segment)?;
                    (file, decl) = self.class(&owner.resolve(&field.ty))?;
                }
                Some(
                    self.fields(file, decl)
                        .iter()
                        .map(|(f, _)| edit(&f.name, &f.ty, 5))
                        .collect(),
                )
            }
        }
    }

    /// 상속한 필드까지(상위 클래스는 선언한 파일 기준으로 이름을 푼다). 가까운 클래스가 먼저다.
    fn fields<'a>(
        &'a self,
        file: &'a JavaFile,
        decl: &'a TypeDecl,
    ) -> Vec<(&'a java::Field, &'a JavaFile)> {
        let mut found = Vec::new();
        let mut current = Some((file, decl));
        let mut seen = HashSet::new();
        while let Some((file, decl)) = current {
            if !seen.insert(decl.fqn.as_str()) {
                break;
            }
            found.extend(decl.fields.iter().map(|f| (f, file)));
            current = decl
                .superclass
                .as_ref()
                .and_then(|parent| self.class(&file.resolve(parent)));
        }
        found
    }

    /// 프로젝트 폴더의 매퍼와 Java 인터페이스를 모두 읽어 색인한다. 열린 문서는 그대로 둔다.
    /// 웹 구조(웹 루트, 뷰 리졸버, 태그 라이브러리)도 함께 모은다.
    fn index_project(&mut self, root: &Path) {
        // pom.xml·build.gradle 내용(Maven 저장소에서 라이브러리 버전을 고를 때 본다).
        let mut build = String::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_dir() {
                    if entry.file_name() == "WEB-INF" {
                        self.web_roots.push(dir.clone());
                        self.resource_roots.push(path.join("classes"));
                    }
                    if path.ends_with("src/main/resources") {
                        self.resource_roots.push(path.clone());
                    }
                    if !SKIP_DIRS.iter().any(|s| entry.file_name() == *s) {
                        stack.push(path);
                    }
                    continue;
                }
                let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                    continue;
                };
                let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if self.index_web_file(&path, &name, &ext.to_ascii_lowercase(), &mut build) {
                    continue;
                }
                // 대부분의 파일은 대상이 아니므로 내용을 풀기 전에 바이트로 거른다.
                let wanted: &[&[u8]] = match ext.to_ascii_lowercase().as_str() {
                    "xml" => &[
                        b"<mapper",
                        b"<sqlMap",
                        b"<typeAlias",
                        b"<beans",
                        b"<tiles-definitions",
                    ],
                    // VO 클래스의 필드도 자동완성에 쓰므로 Java 파일은 모두 읽는다.
                    "java" => &[],
                    _ => continue,
                };
                if self.open.contains_key(&path) {
                    continue;
                }
                let Ok(bytes) = text_file::read(&path) else {
                    continue;
                };
                if wanted.is_empty()
                    || wanted
                        .iter()
                        .any(|w| bytes.windows(w.len()).any(|b| b == *w))
                {
                    let text = text_file::decode(&bytes).ok().map(|c| c.text);
                    self.reindex(&path, text.as_deref());
                }
            }
        }
        // 프로젝트에 없는 잘 알려진 라이브러리는 로컬 Maven 저장소의 jar에서 읽는다.
        if !self.web_roots.is_empty()
            && let Some(repo) = taglib::maven_repository()
        {
            for jar in taglib::maven_jars(&repo, &build) {
                for tld in taglib::jar_tlds(&jar) {
                    if tld
                        .uri
                        .as_ref()
                        .is_some_and(|u| !self.taglib_uris.contains_key(u))
                    {
                        self.add_library(None, tld);
                    }
                }
            }
        }
    }

    /// 웹 구조 파일이면 읽고 true(매퍼·Java 색인은 하지 않는다). 매퍼일 수 있는 XML은 false.
    fn index_web_file(&mut self, path: &Path, name: &str, ext: &str, build: &mut String) -> bool {
        let text = || read_text(path);
        match ext {
            "tld" => {
                if let Some(tld) = text().as_deref().and_then(taglib::parse_tld) {
                    self.add_library(Some(path.to_path_buf()), tld);
                }
            }
            // 예전 방식 프로젝트는 라이브러리 jar를 `WEB-INF/lib`에 둔다.
            "jar" if path.parent().is_some_and(|p| p.ends_with("WEB-INF/lib")) => {
                for tld in taglib::jar_tlds(path) {
                    self.add_library(None, tld);
                }
            }
            "properties" => {
                let Some(text) = text() else {
                    return true;
                };
                self.reindex(path, Some(&text));
                jpa::scan_database(&text, &mut self.database);
                if name.starts_with("application")
                    && let Some(view) = web::view_properties(&text)
                {
                    self.views.push(view);
                }
            }
            "yml" | "yaml" if name.starts_with("application") => {
                jpa::scan_database(&text().unwrap_or_default(), &mut self.database);
            }
            "gradle" | "kts" if name.starts_with("build.gradle") => {
                build.push_str(&text().unwrap_or_default());
            }
            "xml" => {
                // 바이트로 먼저 거른다(대부분의 XML은 해당 없음). 매퍼 색인은 이어서 따로 한다.
                let Ok(bytes) = text_file::read(path) else {
                    return true;
                };
                let has = |needle: &[u8]| bytes.windows(needle.len()).any(|b| b == needle);
                let decoded = || text_file::decode(&bytes).ok().map(|c| c.text);
                if name == "pom.xml" {
                    build.push_str(&decoded().unwrap_or_default());
                    return true;
                }
                if has(b"ViewResolver")
                    && let Some(xml) = decoded()
                {
                    self.views.extend(web::view_resolvers(&xml));
                }
                if name == "web.xml"
                    && has(b"<taglib>")
                    && let Some(xml) = decoded()
                {
                    self.taglib_locations.extend(web::taglib_locations(&xml));
                }
                // persistence.xml·데이터소스 설정의 방언·드라이버.
                if (has(b"Dialect") || has(b"jdbc:oracle") || has(b"OracleDriver"))
                    && let Some(xml) = decoded()
                {
                    jpa::scan_database(&xml, &mut self.database);
                }
                return false;
            }
            _ => return false,
        }
        true
    }
}

fn is_map(ty: &str) -> bool {
    MAP_TYPES.contains(&ty.to_lowercase().as_str())
}

/// 자동완성 항목 하나. `kind`는 LSP CompletionItemKind(5 필드, 6 변수, 7 클래스, 18 참조).
fn item(label: &str, detail: &str, kind: u8) -> Value {
    json!({ "label": label, "kind": kind, "detail": detail })
}

fn field_items(fields: &[(&java::Field, &JavaFile)]) -> Vec<Value> {
    let mut seen = HashSet::new();
    fields
        .iter()
        .filter(|(f, _)| seen.insert(f.name.as_str()))
        .map(|(f, _)| item(&f.name, &f.ty, 5))
        .collect()
}

/// XML 문장이 없는 Mapper 메서드(실행하면 BindingException). 매퍼 XML의 namespace와 이어진
/// 인터페이스만 본다. 이어진 인터페이스가 없는 파일이면 None(진단 대상이 아님).
fn missing_statements(types: &[TypeDecl], index: &Index) -> Option<Vec<Finding>> {
    let mut bound = false;
    let mut findings = Vec::new();
    for interface in types.iter().filter(|t| t.is_interface) {
        let namespace = |m: &mapper::Mapper| {
            m.dialect == Dialect::MyBatis && m.namespace.as_deref() == Some(interface.fqn.as_str())
        };
        if !index.mappers.values().any(namespace) {
            continue;
        }
        bound = true;
        for method in interface.methods.iter().filter(|m| m.needs_statement) {
            if index
                .find(Kind::Statement, namespace, &method.name)
                .is_empty()
            {
                findings.push(Finding {
                    range: method.range.clone(),
                    severity: Severity::Warning,
                    code: "missing-statement",
                    message: format!(
                        "매퍼 XML(namespace {})에 id '{}'인 문장이 없습니다. 실행하면 바인딩 오류(BindingException)가 납니다.",
                        interface.fqn, method.name
                    ),
                });
            }
        }
    }
    bound.then_some(findings)
}

/// `.properties`에서 뒤에 같은 키가 또 있는 키. Java는 마지막 값만 쓰므로 이 줄은 고쳐도 바뀌는 것이 없다.
fn duplicate_keys(rope: &Rope) -> Vec<Finding> {
    let keys = spring::property_keys(&rope.to_string());
    // 뒤의 것이 앞의 것을 덮는다.
    let last: HashMap<&str, usize> = keys.iter().map(|(k, r)| (k.as_str(), r.start)).collect();
    keys.iter()
        .filter(|(key, range)| last[key.as_str()] != range.start)
        .map(|(key, range)| Finding {
            range: range.clone(),
            severity: Severity::Warning,
            code: "duplicate-key",
            message: format!(
                "키 '{key}'이(가) {}번째 줄에 또 있습니다. Java는 마지막 값만 쓰므로 이 값은 쓰이지 않습니다.",
                rope.byte_to_line(last[key.as_str()]) + 1
            ),
        })
        .collect()
}

fn lsp_range(rope: &Rope, range: &Range<usize>) -> lsp_types::Range {
    let to = |byte: usize| {
        to_lsp(
            rope,
            rope.byte_to_char(byte.min(rope.len_bytes())),
            ENCODING,
        )
    };
    lsp_types::Range::new(to(range.start), to(range.end))
}

/// 디스크 파일을 읽는다. 예전 egov 프로젝트의 EUC-KR(CP949) 파일도 읽는다.
fn read_text(path: &Path) -> Option<String> {
    let bytes = text_file::read(path).ok()?;
    Some(text_file::decode(&bytes).ok()?.text)
}

fn initialize_root(params: &Value) -> Option<PathBuf> {
    let uri = params
        .pointer("/workspaceFolders/0/uri")
        .or_else(|| params.get("rootUri"))
        .and_then(Value::as_str)?;
    uri_to_path(&uri.parse::<Uri>().ok()?)
}

fn document_path(params: &Value) -> Option<PathBuf> {
    let uri = params
        .pointer("/textDocument/uri")
        .and_then(Value::as_str)?;
    uri_to_path(&uri.parse::<Uri>().ok()?)
}

fn publish(path: &Path, diagnostics: Vec<Diagnostic>) -> Option<Value> {
    let uri = path_to_uri(path).ok()?;
    Some(json!({
        "jsonrpc": "2.0",
        "method": "textDocument/publishDiagnostics",
        "params": { "uri": uri, "diagnostics": diagnostics },
    }))
}
