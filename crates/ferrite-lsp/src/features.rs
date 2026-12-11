//! 기능 요청의 매개변수 만들기와 응답 해석: 자동완성, 호버, 정의, 참조, 기호.
//! 응답은 에디터가 바로 쓰는 문자 범위·평문으로 바꿔 돌려준다.

use std::ops::Range;
use std::path::{Path, PathBuf};

use lsp_types::{
    CompletionItemKind, CompletionResponse, CompletionTextEdit, DocumentSymbol,
    DocumentSymbolResponse, GotoDefinitionResponse, Hover, HoverContents, Location, MarkedString,
    OneOf, Range as LspRange, SymbolKind, TextEdit, WorkspaceSymbolResponse,
};
use ropey::Rope;
use serde_json::{Value, json};

use crate::position::{PositionEncoding, from_lsp, to_lsp};
use crate::uri::{path_to_uri, uri_to_path};

/// `textDocument` + `position` 형태의 공통 매개변수.
pub fn position_params(
    path: &Path,
    rope: &Rope,
    char_idx: usize,
    encoding: PositionEncoding,
) -> Option<Value> {
    let uri = path_to_uri(path).ok()?;
    Some(json!({ "textDocument": { "uri": uri }, "position": to_lsp(rope, char_idx, encoding) }))
}

/// 자동완성 요청. 트리거 문자(`.` 등)로 열렸으면 그 문자를 알려 준다.
pub fn completion_params(
    path: &Path,
    rope: &Rope,
    char_idx: usize,
    encoding: PositionEncoding,
    trigger: Option<char>,
) -> Option<Value> {
    let mut params = position_params(path, rope, char_idx, encoding)?;
    params["context"] = match trigger {
        Some(c) => json!({ "triggerKind": 2, "triggerCharacter": c.to_string() }),
        None => json!({ "triggerKind": 1 }),
    };
    Some(params)
}

pub fn references_params(
    path: &Path,
    rope: &Rope,
    char_idx: usize,
    encoding: PositionEncoding,
) -> Option<Value> {
    let mut params = position_params(path, rope, char_idx, encoding)?;
    params["context"] = json!({ "includeDeclaration": true });
    Some(params)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    pub label: String,
    /// 오른쪽에 흐리게 보이는 설명(타입 등).
    pub detail: String,
    /// 거르기·정렬 기준.
    pub filter: String,
    pub sort: String,
    pub kind: &'static str,
    /// 주 편집. 범위가 None이면 커서 앞 단어를 `text`로 바꾼다.
    pub range: Option<Range<usize>>,
    pub text: String,
    /// 함께 적용할 편집(자동 import 등).
    pub additional: Vec<(Range<usize>, String)>,
}

#[derive(Debug, Default)]
pub struct CompletionList {
    pub items: Vec<Completion>,
    /// 서버가 목록을 다 보내지 않았다. 입력이 바뀌면 다시 요청해야 한다.
    pub incomplete: bool,
}

fn edit(rope: &Rope, e: &TextEdit, encoding: PositionEncoding) -> (Range<usize>, String) {
    (char_range(rope, e.range, encoding), e.new_text.clone())
}

pub fn char_range(rope: &Rope, range: LspRange, encoding: PositionEncoding) -> Range<usize> {
    let start = from_lsp(rope, range.start, encoding);
    start..from_lsp(rope, range.end, encoding).max(start)
}

fn kind_label(kind: Option<CompletionItemKind>) -> &'static str {
    match kind {
        Some(CompletionItemKind::METHOD | CompletionItemKind::FUNCTION) => "함수",
        Some(CompletionItemKind::CONSTRUCTOR) => "생성자",
        Some(CompletionItemKind::FIELD | CompletionItemKind::PROPERTY) => "필드",
        Some(CompletionItemKind::VARIABLE) => "변수",
        Some(CompletionItemKind::CLASS | CompletionItemKind::STRUCT) => "타입",
        Some(CompletionItemKind::INTERFACE) => "인터페이스",
        Some(CompletionItemKind::ENUM) => "열거형",
        Some(CompletionItemKind::ENUM_MEMBER) => "값",
        Some(CompletionItemKind::MODULE) => "모듈",
        Some(CompletionItemKind::KEYWORD) => "키워드",
        Some(CompletionItemKind::CONSTANT) => "상수",
        Some(CompletionItemKind::SNIPPET) => "조각",
        _ => "",
    }
}

pub fn parse_completion(result: &Value, rope: &Rope, encoding: PositionEncoding) -> CompletionList {
    let (items, incomplete) =
        match serde_json::from_value::<Option<CompletionResponse>>(result.clone()) {
            Ok(Some(CompletionResponse::Array(items))) => (items, false),
            Ok(Some(CompletionResponse::List(list))) => (list.items, list.is_incomplete),
            _ => (Vec::new(), false),
        };
    let items = items
        .into_iter()
        .map(|item| {
            // 서버가 편집을 주면 그 범위를 쓰고(삽입 모드), 아니면 insertText 또는 label을 넣는다.
            let (range, text) = match &item.text_edit {
                Some(CompletionTextEdit::Edit(e)) => {
                    let (r, t) = edit(rope, e, encoding);
                    (Some(r), t)
                }
                Some(CompletionTextEdit::InsertAndReplace(e)) => (
                    Some(char_range(rope, e.insert, encoding)),
                    e.new_text.clone(),
                ),
                None => (
                    None,
                    item.insert_text
                        .clone()
                        .unwrap_or_else(|| item.label.clone()),
                ),
            };
            let detail = item
                .label_details
                .as_ref()
                .and_then(|d| d.detail.clone().or_else(|| d.description.clone()))
                .or_else(|| item.detail.clone())
                .unwrap_or_default();
            Completion {
                filter: item
                    .filter_text
                    .clone()
                    .unwrap_or_else(|| item.label.clone()),
                sort: item.sort_text.clone().unwrap_or_else(|| item.label.clone()),
                kind: kind_label(item.kind),
                additional: item
                    .additional_text_edits
                    .iter()
                    .flatten()
                    .map(|e| edit(rope, e, encoding))
                    .collect(),
                label: item.label,
                detail,
                range,
                text,
            }
        })
        .collect();
    CompletionList { items, incomplete }
}

/// jdt.ls가 라이브러리 클래스에 거는 링크(`[greeter.jar](jdt://contents/…)`)를 글만 남긴다. 주소가 수백 자다.
fn drop_class_links(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(middle) = rest.find("](jdt:") {
        let (Some(open), Some(close)) = (rest[..middle].rfind('['), rest[middle..].find(')'))
        else {
            break;
        };
        out.push_str(&rest[..open]);
        out.push_str(&rest[open + 1..middle]);
        rest = &rest[middle + close + 1..];
    }
    out + rest
}

/// 호버 내용을 평문으로. 마크다운 코드 울타리(```)는 뺀다. 내용이 없으면 None.
pub fn parse_hover(result: &Value) -> Option<String> {
    let hover: Hover = serde_json::from_value::<Option<Hover>>(result.clone()).ok()??;
    let marked = |m: &MarkedString| match m {
        MarkedString::String(s) => s.clone(),
        MarkedString::LanguageString(ls) => ls.value.clone(),
    };
    let raw = match &hover.contents {
        HoverContents::Scalar(m) => marked(m),
        HoverContents::Array(list) => list.iter().map(marked).collect::<Vec<_>>().join("\n\n"),
        HoverContents::Markup(markup) => markup.value.clone(),
    };
    let text = drop_class_links(&raw)
        .lines()
        .filter(|line| !line.trim_start().starts_with("```"))
        .collect::<Vec<_>>()
        .join("\n");
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// 다른 파일일 수 있는 위치. 범위는 그 파일을 연 뒤 `char_range`로 바꾼다.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub path: PathBuf,
    pub range: LspRange,
}

/// 정의(`Location`, `Location[]`, `LocationLink[]`)와 참조(`Location[]`) 응답을 위치 목록으로.
pub fn parse_locations(result: &Value) -> Vec<Target> {
    locations(result)
        .into_iter()
        .filter_map(|l| {
            Some(Target {
                path: uri_to_path(&l.uri)?,
                range: l.range,
            })
        })
        .collect()
}

/// 정의 응답에 든 첫 라이브러리·JDK 클래스(jdt.ls의 `jdt:` 주소)와 그 안의 범위. 범위는 선언 전체다.
pub fn parse_library_location(result: &Value) -> Option<(String, LspRange)> {
    parse_library_locations(result).into_iter().next()
}

/// 위치 응답에 든 라이브러리·JDK 클래스(`jdt:` 주소)들.
pub fn parse_library_locations(result: &Value) -> Vec<(String, LspRange)> {
    locations(result)
        .into_iter()
        .filter(|l| l.uri.as_str().starts_with("jdt:"))
        .map(|l| (l.uri.as_str().to_owned(), l.range))
        .collect()
}

fn locations(result: &Value) -> Vec<Location> {
    match serde_json::from_value::<Option<GotoDefinitionResponse>>(result.clone()) {
        Ok(Some(GotoDefinitionResponse::Scalar(l))) => vec![l],
        Ok(Some(GotoDefinitionResponse::Array(list))) => list,
        Ok(Some(GotoDefinitionResponse::Link(links))) => links
            .into_iter()
            .map(|link| Location {
                uri: link.target_uri,
                // 이름 위치(선택 범위)로 이동한다. 전체 범위는 함수 본문까지 포함한다.
                range: link.target_selection_range,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// 파일 안의 기호(개요). 범위는 이름 위치(선택 범위)다.
#[derive(Debug, Clone, PartialEq)]
pub struct Symbol {
    pub name: String,
    /// 타입·시그니처 같은 덧붙임 설명.
    pub detail: Option<String>,
    pub kind: SymbolKind,
    pub range: LspRange,
    pub children: Vec<Symbol>,
}

/// `textDocument/documentSymbol` 응답. 서버가 평평한 목록(`SymbolInformation[]`)으로 주면 나무 없이 그대로.
pub fn parse_document_symbols(result: &Value) -> Vec<Symbol> {
    fn nested(s: DocumentSymbol) -> Symbol {
        Symbol {
            name: s.name,
            detail: s.detail.filter(|d| !d.is_empty()),
            kind: s.kind,
            range: s.selection_range,
            children: s
                .children
                .unwrap_or_default()
                .into_iter()
                .map(nested)
                .collect(),
        }
    }
    match serde_json::from_value::<Option<DocumentSymbolResponse>>(result.clone()) {
        Ok(Some(DocumentSymbolResponse::Nested(list))) => list.into_iter().map(nested).collect(),
        Ok(Some(DocumentSymbolResponse::Flat(list))) => list
            .into_iter()
            .map(|s| Symbol {
                name: s.name,
                detail: s.container_name,
                kind: s.kind,
                range: s.location.range,
                children: Vec::new(),
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// 프로젝트의 기호(`workspace/symbol`).
#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceSymbol {
    pub name: String,
    pub kind: SymbolKind,
    /// 담고 있는 것(클래스 이름 등).
    pub container: Option<String>,
    pub target: Target,
}

/// `workspace/symbol` 응답(`SymbolInformation[]` 또는 `WorkspaceSymbol[]`). 위치 없이 파일만 준 기호는
/// 파일 처음을 가리킨다.
pub fn parse_workspace_symbols(result: &Value) -> Vec<WorkspaceSymbol> {
    match serde_json::from_value::<Option<WorkspaceSymbolResponse>>(result.clone()) {
        Ok(Some(WorkspaceSymbolResponse::Flat(list))) => list
            .into_iter()
            .filter_map(|s| {
                Some(WorkspaceSymbol {
                    name: s.name,
                    kind: s.kind,
                    container: s.container_name.filter(|c| !c.is_empty()),
                    target: Target {
                        path: uri_to_path(&s.location.uri)?,
                        range: s.location.range,
                    },
                })
            })
            .collect(),
        Ok(Some(WorkspaceSymbolResponse::Nested(list))) => list
            .into_iter()
            .filter_map(|s| {
                let (uri, range) = match s.location {
                    OneOf::Left(l) => (l.uri, l.range),
                    OneOf::Right(l) => (l.uri, LspRange::default()),
                };
                Some(WorkspaceSymbol {
                    name: s.name,
                    kind: s.kind,
                    container: s.container_name.filter(|c| !c.is_empty()),
                    target: Target {
                        path: uri_to_path(&uri)?,
                        range,
                    },
                })
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// 기호 종류의 짧은 이름(화면 표시용).
pub fn symbol_kind_label(kind: SymbolKind) -> &'static str {
    match kind {
        SymbolKind::FILE => "파일",
        SymbolKind::MODULE | SymbolKind::NAMESPACE | SymbolKind::PACKAGE => "모듈",
        SymbolKind::CLASS => "클래스",
        SymbolKind::METHOD => "메서드",
        SymbolKind::PROPERTY => "속성",
        SymbolKind::FIELD => "필드",
        SymbolKind::CONSTRUCTOR => "생성자",
        SymbolKind::ENUM => "열거형",
        SymbolKind::INTERFACE => "인터페이스",
        SymbolKind::FUNCTION => "함수",
        SymbolKind::VARIABLE => "변수",
        SymbolKind::CONSTANT => "상수",
        SymbolKind::STRUCT => "구조체",
        SymbolKind::ENUM_MEMBER => "열거값",
        SymbolKind::TYPE_PARAMETER => "타입 인자",
        SymbolKind::KEY => "키",
        _ => "기호",
    }
}

/// 호출 계층의 함수 하나(`CallHierarchyItem`). `raw`는 들어오거나 나가는 호출을 물을 때 그대로 보낸다.
#[derive(Debug, Clone, PartialEq)]
pub struct CallItem {
    pub name: String,
    /// 서버가 붙인 설명(클래스·시그니처 등).
    pub detail: String,
    /// 함수 이름의 자리.
    pub target: Target,
    pub raw: Value,
}

fn call_item(raw: &Value) -> Option<CallItem> {
    let item: lsp_types::CallHierarchyItem = serde_json::from_value(raw.clone()).ok()?;
    Some(CallItem {
        name: item.name,
        detail: item.detail.unwrap_or_default(),
        target: Target {
            path: uri_to_path(&item.uri)?,
            range: item.selection_range,
        },
        raw: raw.clone(),
    })
}

/// `textDocument/prepareCallHierarchy` 응답: 커서 자리의 함수들(보통 하나). 파일이 아닌 곳(라이브러리)은 뺀다.
pub fn parse_call_items(result: &Value) -> Vec<CallItem> {
    result.as_array().map_or_else(Vec::new, |items| {
        items.iter().filter_map(call_item).collect()
    })
}

/// 들어오는 호출(`callHierarchy/incomingCalls`, 부르는 함수 `from`)이나 나가는 호출(`outgoingCalls`,
/// 불리는 함수 `to`)과 누르면 갈 곳. 부르는 함수는 그 안에서 부르는 첫 자리(`fromRanges`), 불리는 함수는
/// 그 정의로 간다.
pub fn parse_calls(result: &Value, incoming: bool) -> Vec<(CallItem, Target)> {
    let key = if incoming { "from" } else { "to" };
    let Some(calls) = result.as_array() else {
        return Vec::new();
    };
    calls
        .iter()
        .filter_map(|call| {
            let item = call_item(call.get(key)?)?;
            let first = call
                .get("fromRanges")
                .and_then(|r| serde_json::from_value::<Vec<LspRange>>(r.clone()).ok())
                .and_then(|r| r.into_iter().next());
            let jump = match first {
                Some(range) if incoming => Target {
                    path: item.target.path.clone(),
                    range,
                },
                _ => item.target.clone(),
            };
            Some((item, jump))
        })
        .collect()
}

/// 문서 전체의 인레이 힌트를 묻는 매개변수(`textDocument/inlayHint`).
pub fn inlay_hint_params(path: &Path, rope: &Rope, encoding: PositionEncoding) -> Option<Value> {
    let uri = path_to_uri(path).ok()?;
    let range = json!({ "start": to_lsp(rope, 0, encoding), "end": to_lsp(rope, rope.len_chars(), encoding) });
    Some(json!({ "textDocument": { "uri": uri }, "range": range }))
}

/// 글자 사이에 흐리게 보이는 서버 힌트(타입·매개변수 이름).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlayHint {
    /// 이 문자 앞에 보인다.
    pub pos: usize,
    /// 서버가 앞뒤 여백을 달라고 했으면 빈칸을 붙인 글.
    pub label: String,
}

/// 인레이 힌트 응답을 위치 순으로 바꾼다. 조각으로 된 이름은 이어 붙이고, 빈 이름은 버린다.
pub fn parse_inlay_hints(
    result: &Value,
    rope: &Rope,
    encoding: PositionEncoding,
) -> Vec<InlayHint> {
    let hints = serde_json::from_value::<Option<Vec<lsp_types::InlayHint>>>(result.clone())
        .ok()
        .flatten()
        .unwrap_or_default();
    let mut hints: Vec<InlayHint> = hints
        .into_iter()
        .filter_map(|h| {
            let mut label = match h.label {
                lsp_types::InlayHintLabel::String(s) => s,
                lsp_types::InlayHintLabel::LabelParts(parts) => {
                    parts.into_iter().map(|p| p.value).collect()
                }
            };
            if label.trim().is_empty() {
                return None;
            }
            if h.padding_left == Some(true) {
                label.insert(0, ' ');
            }
            if h.padding_right == Some(true) {
                label.push(' ');
            }
            Some(InlayHint {
                pos: from_lsp(rope, h.position, encoding),
                label,
            })
        })
        .collect();
    hints.sort_by_key(|h| h.pos);
    hints
}

#[cfg(test)]
mod tests {
    #[test]
    fn 기호_응답은_나무와_평평한_목록을_모두_읽는다() {
        use super::*;
        let range = |l: u32| json!({ "start": { "line": l, "character": 0 }, "end": { "line": l, "character": 3 } });
        let nested = json!([{
            "name": "Board", "kind": 5, "range": range(0), "selectionRange": range(0), "detail": "",
            "children": [{ "name": "list", "kind": 6, "range": range(2), "selectionRange": range(2), "detail": "() -> String" }]
        }]);
        let symbols = parse_document_symbols(&nested);
        assert_eq!(
            (symbols[0].name.as_str(), symbols[0].detail.as_deref()),
            ("Board", None)
        );
        assert_eq!(
            symbols[0].children[0].detail.as_deref(),
            Some("() -> String")
        );
        assert_eq!(symbol_kind_label(symbols[0].children[0].kind), "메서드");
        let uri = path_to_uri(&std::env::temp_dir().join("A.java")).unwrap();
        let flat = json!([{ "name": "x", "kind": 13, "location": { "uri": uri, "range": range(4) }, "containerName": "A" }]);
        assert_eq!(
            parse_document_symbols(&flat)[0].detail.as_deref(),
            Some("A")
        );
        let found = parse_workspace_symbols(&flat);
        assert_eq!(
            (
                found[0].container.as_deref(),
                found[0].target.range.start.line
            ),
            (Some("A"), 4)
        );
        // 파일만 준 WorkspaceSymbol은 파일 처음.
        let nested = json!([{ "name": "y", "kind": 12, "location": { "uri": uri } }]);
        assert_eq!(
            parse_workspace_symbols(&nested)[0].target.range,
            LspRange::default()
        );
        assert!(parse_workspace_symbols(&Value::Null).is_empty());
    }

    use lsp_types::Position;

    use super::*;

    #[test]
    fn 자동완성_편집_범위와_자동_import를_문자_범위로_바꾼다() {
        let rope = Rope::from_str("fn main() {\n    let s = St\n}\n");
        let result = json!({
            "isIncomplete": true,
            "items": [{
                "label": "String",
                "kind": 22,
                "detail": "alloc::string",
                "textEdit": { "range": { "start": { "line": 1, "character": 12 }, "end": { "line": 1, "character": 14 } }, "newText": "String" },
                "additionalTextEdits": [{ "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } }, "newText": "use std::string::String;\n" }]
            }, {
                "label": "str"
            }]
        });
        let list = parse_completion(&result, &rope, PositionEncoding::Utf16);
        assert!(list.incomplete);
        let first = &list.items[0];
        assert_eq!(first.range, Some(24..26));
        assert_eq!(first.text, "String");
        assert_eq!(first.kind, "타입");
        assert_eq!(
            first.additional,
            vec![(0..0, "use std::string::String;\n".to_owned())]
        );
        assert_eq!(list.items[1].range, None);
        assert_eq!(list.items[1].text, "str");
    }

    #[test]
    fn 호버는_코드_울타리를_뺀_평문() {
        let result = json!({ "contents": { "kind": "markdown", "value": "```rust\nfn len(&self) -> usize\n```\n\n길이를 돌려준다." } });
        assert_eq!(
            parse_hover(&result).unwrap(),
            "fn len(&self) -> usize\n\n길이를 돌려준다."
        );
        assert_eq!(parse_hover(&Value::Null), None);
        let result = json!({ "contents": [
            { "language": "java", "value": "String[] a(int b)" },
            "[유니코드](Character.html) [Helper](jdt://contents/a.jar/b/Helper.java?=c%28Helper.class#1). *[a.jar](jdt://contents/a.jar)*",
        ] });
        assert_eq!(
            parse_hover(&result).unwrap(),
            "String[] a(int b)

[유니코드](Character.html) Helper. *a.jar*"
        );
    }

    #[test]
    fn 정의_응답에서_라이브러리_클래스의_주소를_읽는다() {
        let range =
            json!({"start": {"line": 7, "character": 3}, "end": {"line": 9, "character": 4}});
        let uri = "jdt://contents/greeter.jar/ferrite.demo/Greeter.java?=demo/lib%5C/greeter.jar%3Cferrite.demo%28Greeter.class";
        let result = json!([{ "uri": uri, "range": range }]);
        assert!(parse_locations(&result).is_empty(), "파일이 아니다");
        let (found, range) = parse_library_location(&result).unwrap();
        assert_eq!((found.as_str(), range.start.line), (uri, 7));
        let file = json!([{ "uri": "file:///C:/a/B.java", "range": range }]);
        assert_eq!(parse_library_location(&file), None);
        assert_eq!(parse_library_location(&Value::Null), None);
        let mixed = json!([{ "uri": uri, "range": range }, { "uri": "file:///C:/a/B.java", "range": range }, { "uri": uri, "range": range }]);
        assert_eq!(parse_library_locations(&mixed).len(), 2);
    }

    #[test]
    fn 정의_응답의_세_가지_형태를_모두_읽는다() {
        let range =
            json!({ "start": { "line": 3, "character": 4 }, "end": { "line": 3, "character": 8 } });
        let full =
            json!({ "start": { "line": 3, "character": 0 }, "end": { "line": 9, "character": 1 } });
        let scalar = json!({ "uri": "file:///tmp/a.rs", "range": range });
        let link = json!([{ "targetUri": "file:///tmp/b.rs", "targetRange": full, "targetSelectionRange": range }]);
        assert_eq!(parse_locations(&scalar)[0].path, PathBuf::from("/tmp/a.rs"));
        assert_eq!(parse_locations(&json!([scalar])).len(), 1);
        let linked = parse_locations(&link);
        assert_eq!(
            linked[0].range.start,
            Position::new(3, 4),
            "선택 범위(이름 위치)로 이동"
        );
        assert!(parse_locations(&Value::Null).is_empty());
    }

    #[test]
    fn 호출_계층은_부르는_곳은_호출_자리로_불리는_곳은_정의로_간다() {
        let uri = json!(path_to_uri(Path::new("/tmp/Svc.java")).unwrap());
        let other = json!(path_to_uri(Path::new("/tmp/Ctl.java")).unwrap());
        let range = |l: u32| json!({ "start": { "line": l, "character": 4 }, "end": { "line": l, "character": 9 } });
        let item = |name: &str, uri: &Value, line: u32| {
            json!({
                "name": name, "kind": 6, "detail": "egov.Svc", "uri": uri,
                "range": range(line), "selectionRange": range(line),
            })
        };
        let prepared = parse_call_items(&json!([
            item("list", &uri, 3),
            item("jdk", &json!("jdt://contents/rt.jar"), 0)
        ]));
        assert_eq!(prepared.len(), 1, "라이브러리는 뺀다");
        assert_eq!(
            (prepared[0].name.as_str(), prepared[0].detail.as_str()),
            ("list", "egov.Svc")
        );
        assert_eq!(prepared[0].raw["uri"], uri);
        let incoming =
            json!([{ "from": item("select", &other, 10), "fromRanges": [range(12), range(14)] }]);
        let (caller, jump) = &parse_calls(&incoming, true)[0];
        assert_eq!(caller.name, "select");
        assert_eq!(
            (jump.path.clone(), jump.range.start.line),
            (caller.target.path.clone(), 12),
            "부르는 자리"
        );
        let outgoing = json!([{ "to": item("count", &other, 20), "fromRanges": [range(5)] }]);
        let (callee, jump) = &parse_calls(&outgoing, false)[0];
        assert_eq!(
            (callee.name.as_str(), jump.range.start.line),
            ("count", 20),
            "불리는 함수의 정의"
        );
        assert!(parse_calls(&Value::Null, true).is_empty());
        assert!(parse_call_items(&Value::Null).is_empty());
    }

    #[test]
    fn 인레이_힌트는_위치_순으로_이름을_잇고_여백을_붙인다() {
        // UTF-16: "let 값 = f(1);"에서 `값` 뒤(4+1)와 `1` 앞(10).
        let rope = Rope::from_str("x\nlet 값 = f(1);\n");
        let result = json!([
            { "position": { "line": 1, "character": 10 }, "label": "n:", "paddingRight": true },
            { "position": { "line": 1, "character": 5 },
              "label": [{ "value": ": " }, { "value": "i32", "location": { "uri": "file:///a.rs", "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } } } }] },
            { "position": { "line": 0, "character": 1 }, "label": " ", "paddingLeft": true },
        ]);
        let hints = parse_inlay_hints(&result, &rope, PositionEncoding::Utf16);
        assert_eq!(
            hints,
            [
                InlayHint {
                    pos: 7,
                    label: ": i32".into()
                },
                InlayHint {
                    pos: 12,
                    label: "n: ".into()
                },
            ]
        );
        assert_eq!(rope.char(7), ' ', "`값` 바로 뒤");
        assert_eq!(rope.char(12), '1');
        assert!(parse_inlay_hints(&Value::Null, &rope, PositionEncoding::Utf16).is_empty());
        let params =
            inlay_hint_params(Path::new("/tmp/a.rs"), &rope, PositionEncoding::Utf16).unwrap();
        assert_eq!(params["range"]["end"], json!({ "line": 2, "character": 0 }));
    }
}
