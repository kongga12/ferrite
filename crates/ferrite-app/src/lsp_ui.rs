//! 언어 서버 기능의 화면 요소: 자동완성 팝업, 코드 액션 메뉴, 참조 목록, 호출 계층.

use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};

use eframe::egui;
use ferrite_core::buffer::Buffer;
use ferrite_core::syntax::Lang;
use ferrite_lsp::edits::CodeActionItem;
use ferrite_lsp::features::{CallItem, Completion, Target};
use ferrite_lsp::position::PositionEncoding;

/// 팝업에 한 번에 보여 주는 최대 항목 수.
const MAX_VISIBLE: usize = 50;
const POPUP_WIDTH: f32 = 420.0;

/// 응답을 기다리는 요청. 응답이 오면 무엇을 할지 기억한다.
pub enum Pending {
    Completion {
        path: PathBuf,
        anchor: usize,
    },
    Hover {
        path: PathBuf,
        pos: usize,
    },
    /// `params`는 보낸 매개변수다(라이브러리 클래스면 다시 묻는다).
    Definition {
        name: String,
        params: serde_json::Value,
        /// `textDocument/definition` 또는 `textDocument/implementation`.
        method: &'static str,
    },
    References {
        name: String,
    },
    /// 커서의 함수(`textDocument/prepareCallHierarchy`).
    CallHierarchy,
    Format {
        path: PathBuf,
    },
    Rename,
    CodeActions {
        path: PathBuf,
    },
    Resolve,
    Execute,
}

/// 코드 액션 목록(`Ctrl+.`, `Alt+Enter`). 커서 아래에 띄우고 키보드·마우스로 고른다.
pub struct ActionMenu {
    pub path: PathBuf,
    pub items: Vec<CodeActionItem>,
    pub encoding: PositionEncoding,
    /// 목록을 요청한 시점의 버퍼 버전. 실행할 때 문서가 바뀌었으면 편집을 적용하지 않는다.
    pub version: u64,
    /// 목록을 준 서버. 편집의 문서 버전은 이 서버 기준이다.
    pub server: &'static str,
    selected: usize,
}

impl ActionMenu {
    pub fn new(
        path: PathBuf,
        items: Vec<CodeActionItem>,
        encoding: PositionEncoding,
        version: u64,
        server: &'static str,
    ) -> Self {
        Self {
            path,
            items,
            encoding,
            version,
            server,
            selected: 0,
        }
    }

    pub fn move_selection(&mut self, down: bool) {
        let n = self.items.len();
        if n > 0 {
            self.selected = if down {
                (self.selected + 1) % n
            } else {
                (self.selected + n - 1) % n
            };
        }
    }

    pub fn take_selected(self) -> Option<CodeActionItem> {
        self.items.into_iter().nth(self.selected)
    }

    /// 목록을 그린다. 항목을 클릭하면 true(실행해야 함).
    pub fn ui(&mut self, ctx: &egui::Context, at: egui::Pos2) -> bool {
        let mut clicked = None;
        egui::Area::new(egui::Id::unique("code_action_menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(at)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_width(POPUP_WIDTH);
                    egui::ScrollArea::vertical()
                        .max_height(240.0)
                        .show(ui, |ui| {
                            for (row, item) in self.items.iter().enumerate() {
                                let marker = if item.preferred { "★ " } else { "" };
                                if ui
                                    .selectable_label(
                                        row == self.selected,
                                        format!("{marker}{}", item.title),
                                    )
                                    .clicked()
                                {
                                    clicked = Some(row);
                                }
                            }
                        });
                });
            });
        if let Some(row) = clicked {
            self.selected = row;
        }
        clicked.is_some()
    }
}

/// 글을 `max`자까지 자른다(글자 경계에서). 상태바처럼 자리가 좁은 곳에 쓴다.
pub fn shorten(text: &str, max: usize) -> &str {
    text.char_indices()
        .nth(max)
        .map_or(text, |(i, _)| &text[..i])
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `pos` 앞쪽으로 이어진 단어의 시작 위치(자동완성으로 바꿀 범위의 시작).
pub fn word_start(buffer: &Buffer, pos: usize) -> usize {
    let mut chars = buffer.rope().chars_at(pos);
    let mut start = pos;
    while chars.prev().is_some_and(is_word) {
        start -= 1;
    }
    start
}

/// `pos`를 포함하는 단어(참조 목록 제목용). 단어가 아니면 빈 문자열.
pub fn word_at(buffer: &Buffer, pos: usize) -> String {
    let start = word_start(buffer, pos);
    let rest: String = buffer
        .rope()
        .chars_at(pos)
        .take_while(|c| is_word(*c))
        .collect();
    format!("{}{rest}", buffer.rope().slice(start..pos))
}

/// `range`(선언 전체) 안에서 `name`이 처음 나오는 줄과 글자 자리(0부터). 라이브러리 클래스의 정의는 이름이 아니라
/// 선언 전체를 주고, 그 앞에 문서 주석이나 애너테이션이 있다. 주석 속의 이름은 세지 않는다.
pub fn find_name(content: &str, range: lsp_types::Range, name: &str) -> Option<(usize, usize)> {
    let first = range.start.line as usize;
    let count = (range.end.line as usize).saturating_sub(first) + 1;
    content
        .lines()
        .enumerate()
        .skip(first)
        .take(count)
        .filter(|(_, line)| !line.trim_start().starts_with(['*', '/']))
        .find_map(|(i, line)| {
            let at = line.match_indices(name).map(|(at, _)| at).find(|&at| {
                !line[..at].ends_with(is_word) && !line[at + name.len()..].starts_with(is_word)
            })?;
            Some((i, line[..at].chars().count()))
        })
        .filter(|_| !name.is_empty())
}

pub fn is_identifier_char(c: char) -> bool {
    is_word(c)
}

/// `needle`의 글자가 `haystack`에 순서대로 들어 있는지(사이에 다른 글자가 있어도 됨).
fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut rest = haystack.chars();
    needle.chars().all(|n| rest.any(|h| h == n))
}

pub struct CompletionPopup {
    pub path: PathBuf,
    /// 거르기 기준 시작 위치(요청 시점 커서 앞 단어의 시작).
    pub anchor: usize,
    items: Vec<Completion>,
    /// 서버가 목록을 다 보내지 않았다. 입력이 바뀌면 다시 요청해야 한다.
    pub incomplete: bool,
    /// 거른 결과(items의 인덱스), 보여 줄 순서.
    visible: Vec<usize>,
    selected: usize,
}

impl CompletionPopup {
    pub fn new(path: PathBuf, anchor: usize, items: Vec<Completion>, incomplete: bool) -> Self {
        Self {
            path,
            anchor,
            items,
            incomplete,
            visible: Vec::new(),
            selected: 0,
        }
    }

    /// 지금까지 친 글자(anchor..커서)로 다시 거른다. 보여 줄 항목이 없거나
    /// 커서가 단어 밖(앞 또는 다른 줄)으로 나가면 false: 팝업을 닫아야 한다.
    pub fn refilter(&mut self, buffer: &Buffer) -> bool {
        let cursor = buffer.selection().head;
        let line = |p: usize| buffer.pos_to_line_col(p).0;
        if cursor < self.anchor || line(cursor) != line(self.anchor) {
            return false;
        }
        let typed = buffer
            .rope()
            .slice(self.anchor..cursor)
            .to_string()
            .to_lowercase();
        // 접두사 일치를 먼저, 그다음 글자 순서만 맞는 것. 같은 묶음 안에서는 서버 정렬 순서.
        let mut ranked: Vec<(u8, &str, usize)> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, c)| {
                let filter = c.filter.to_lowercase();
                let rank = if filter.starts_with(&typed) {
                    0
                } else if is_subsequence(&typed, &filter) {
                    1
                } else {
                    return None;
                };
                Some((rank, c.sort.as_str(), i))
            })
            .collect();
        ranked.sort();
        self.visible = ranked
            .into_iter()
            .take(MAX_VISIBLE)
            .map(|(_, _, i)| i)
            .collect();
        self.selected = self.selected.min(self.visible.len().saturating_sub(1));
        !self.visible.is_empty()
    }

    pub fn move_selection(&mut self, down: bool) {
        let n = self.visible.len();
        if n > 0 {
            self.selected = if down {
                (self.selected + 1) % n
            } else {
                (self.selected + n - 1) % n
            };
        }
    }

    pub fn selected(&self) -> Option<&Completion> {
        self.visible.get(self.selected).map(|&i| &self.items[i])
    }

    /// 고른 항목을 적용할 편집 목록. 주 편집은 지금 커서까지 늘린다
    /// (응답을 기다리는 동안 더 친 글자까지 바꾸도록). 주 편집과 겹치는 추가 편집은 뺀다.
    pub fn edits(&self, item: &Completion, buffer: &Buffer) -> Vec<(Range<usize>, String)> {
        let cursor = buffer.selection().head;
        let main = match &item.range {
            Some(r) => r.start..r.end.max(cursor),
            None => self.anchor..cursor,
        };
        let mut edits = vec![(main.clone(), item.text.clone())];
        edits.extend(
            item.additional
                .iter()
                .filter(|(r, _)| r.end <= main.start || r.start >= main.end)
                .cloned(),
        );
        edits
    }

    /// 커서 아래에 목록을 그린다. 항목을 클릭하면 true(적용해야 함).
    pub fn ui(&mut self, ctx: &egui::Context, at: egui::Pos2) -> bool {
        let mut clicked = None;
        egui::Area::new(egui::Id::unique("completion_popup"))
            .order(egui::Order::Foreground)
            .fixed_pos(at)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.set_width(POPUP_WIDTH);
                    egui::ScrollArea::vertical()
                        .max_height(240.0)
                        .show(ui, |ui| {
                            for (row, &i) in self.visible.iter().enumerate() {
                                let item = &self.items[i];
                                let selected = row == self.selected;
                                let text = format!("{}  {}", item.label, item.detail);
                                let response = ui
                                    .selectable_label(
                                        selected,
                                        egui::RichText::new(text).monospace(),
                                    )
                                    .on_hover_text(item.kind);
                                if selected {
                                    response.scroll_to_me(None);
                                }
                                if response.clicked() {
                                    clicked = Some(row);
                                }
                            }
                        });
                });
            });
        if let Some(row) = clicked {
            self.selected = row;
        }
        clicked.is_some()
    }
}

pub struct ReferenceItem {
    pub target: Target,
    pub label: String,
}

/// 참조 찾기 결과. 항목을 누르면 그 위치로 이동한다.
pub struct ReferenceList {
    pub title: String,
    pub items: Vec<ReferenceItem>,
    pub encoding: PositionEncoding,
}

impl ReferenceList {
    /// 각 위치에 "파일:줄  내용" 라벨을 붙인다. 열리지 않은 파일은 디스크에서 그 줄을 읽는다.
    /// `kind`는 목록 이름("참조", "정의").
    pub fn new(
        kind: &str,
        name: &str,
        targets: Vec<Target>,
        encoding: PositionEncoding,
        root: Option<&Path>,
    ) -> Self {
        let mut files: HashMap<PathBuf, Vec<String>> = HashMap::new();
        let items = targets
            .into_iter()
            .map(|target| {
                let lines = files.entry(target.path.clone()).or_insert_with(|| {
                    std::fs::read_to_string(&target.path)
                        .map(|s| s.lines().map(str::to_owned).collect())
                        .unwrap_or_default()
                });
                let line = target.range.start.line as usize;
                let preview = lines.get(line).map_or("", |l| l.trim());
                let shown = root
                    .and_then(|r| target.path.strip_prefix(r).ok())
                    .unwrap_or(&target.path);
                let label = format!("{}:{}  {preview}", shown.display(), line + 1);
                ReferenceItem { target, label }
            })
            .collect::<Vec<_>>();
        Self {
            title: format!("{kind} — {name} ({}개)", items.len()),
            items,
            encoding,
        }
    }
}

/// 호출 계층 창에서 고른 일.
pub enum CallAction {
    /// 이 노드를 펼쳤다. 아직 모르는 자식이면 서버에 묻는다.
    Expand(usize),
    Jump(Target),
    /// 부르는 곳 ↔ 부르는 함수.
    Flip,
}

struct CallNode {
    item: CallItem,
    /// 누르면 갈 곳(부르는 곳이면 호출 자리, 부르는 함수면 정의).
    jump: Target,
    depth: usize,
    /// 아직 묻지 않았으면 None.
    children: Option<Vec<usize>>,
    open: bool,
}

/// 호출 계층 창의 트리. 노드는 펼칠 때 서버에 물어 채운다(재귀 호출도 펼친 만큼만 간다).
pub struct CallTree {
    /// 부르는 곳(들어오는 호출)을 보는가, 이 함수가 부르는 함수(나가는 호출)를 보는가.
    pub incoming: bool,
    /// 처음 물은 서버. 펼칠 때 같은 서버에 묻는다(항목은 그 서버만 안다).
    pub server: &'static str,
    pub lang: Lang,
    pub encoding: PositionEncoding,
    nodes: Vec<CallNode>,
    /// 기다리는 요청 ID → 채울 노드.
    pub waiting: HashMap<i64, usize>,
}

impl CallTree {
    pub fn new(
        root: CallItem,
        server: &'static str,
        lang: Lang,
        encoding: PositionEncoding,
    ) -> Self {
        let jump = root.target.clone();
        Self {
            incoming: true,
            server,
            lang,
            encoding,
            nodes: vec![CallNode {
                item: root,
                jump,
                depth: 0,
                children: None,
                open: true,
            }],
            waiting: HashMap::new(),
        }
    }

    /// 서버에 그대로 보낼 노드의 항목.
    pub fn raw(&self, node: usize) -> &serde_json::Value {
        &self.nodes[node].item.raw
    }

    /// 자식을 아직 모르고 묻는 중도 아닌가.
    pub fn unknown(&self, node: usize) -> bool {
        self.nodes[node].children.is_none() && !self.waiting.values().any(|n| *n == node)
    }

    pub fn set_children(&mut self, node: usize, calls: Vec<(CallItem, Target)>) {
        let depth = self.nodes[node].depth + 1;
        let start = self.nodes.len();
        self.nodes
            .extend(calls.into_iter().map(|(item, jump)| CallNode {
                item,
                jump,
                depth,
                children: None,
                open: false,
            }));
        self.nodes[node].children = Some((start..self.nodes.len()).collect());
    }

    /// 노드를 닫는다.
    pub fn close(&mut self, node: usize) {
        self.nodes[node].open = false;
    }

    /// 방향을 바꾸고 뿌리만 남긴다.
    pub fn flip(&mut self) {
        self.incoming = !self.incoming;
        self.nodes.truncate(1);
        self.nodes[0].children = None;
        self.nodes[0].open = true;
        self.waiting.clear();
    }

    /// 펼쳐 보이는 (깊이, 이름) 차례.
    #[cfg(test)]
    pub fn rows(&self) -> Vec<(usize, String)> {
        self.order()
            .into_iter()
            .map(|n| (self.nodes[n].depth, self.nodes[n].item.name.clone()))
            .collect()
    }

    /// 펼쳐 보이는 노드의 차례(뿌리부터 깊이 우선).
    fn order(&self) -> Vec<usize> {
        let mut order = Vec::new();
        let mut stack = vec![0];
        while let Some(node) = stack.pop() {
            order.push(node);
            let n = &self.nodes[node];
            if n.open {
                stack.extend(n.children.iter().flatten().rev());
            }
        }
        order
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, root: Option<&Path>) -> Option<CallAction> {
        let mut action = None;
        ui.horizontal(|ui| {
            ui.strong(&self.nodes[0].item.name);
            if ui.selectable_label(self.incoming, "부르는 곳").clicked() && !self.incoming {
                action = Some(CallAction::Flip);
            }
            if ui.selectable_label(!self.incoming, "부르는 함수").clicked() && self.incoming {
                action = Some(CallAction::Flip);
            }
        });
        let order = self.order();
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                for node in order {
                    let n = &mut self.nodes[node];
                    ui.horizontal(|ui| {
                        ui.add_space(n.depth as f32 * 16.0);
                        let leaf = n.children.as_ref().is_some_and(Vec::is_empty);
                        if leaf {
                            ui.add_space(ui.spacing().interact_size.y);
                        } else if ui.small_button(if n.open { "▼" } else { "▶" }).clicked() {
                            n.open = !n.open;
                            if n.open {
                                action = Some(CallAction::Expand(node));
                            }
                        }
                        let shown = root
                            .and_then(|r| n.jump.path.strip_prefix(r).ok())
                            .unwrap_or(&n.jump.path);
                        let place = format!("{}:{}", shown.display(), n.jump.range.start.line + 1);
                        if ui
                            .selectable_label(false, &n.item.name)
                            .on_hover_text(&place)
                            .clicked()
                        {
                            action = Some(CallAction::Jump(n.jump.clone()));
                        }
                        ui.weak(&n.item.detail);
                        ui.weak(place);
                    });
                    if n.open {
                        let note = match &n.children {
                            None => Some("찾는 중…"),
                            Some(c) if c.is_empty() && node == 0 => Some(if self.incoming {
                                "부르는 곳이 없습니다"
                            } else {
                                "부르는 함수가 없습니다"
                            }),
                            _ => None,
                        };
                        if let Some(note) = note {
                            ui.horizontal(|ui| {
                                ui.add_space((n.depth + 1) as f32 * 16.0);
                                ui.weak(note);
                            });
                        }
                    }
                }
            });
        action
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use ferrite_core::buffer::Selection;

    use super::*;

    #[test]
    fn 선언_전체에서_이름의_자리를_찾는다() {
        let text = "package a;\n\n/** call 주석 */\npublic class Greeter {\n    /**\n     * call을 부른다\n     */\n    @Deprecated\n    public 한글 recall; String call(String call) {\n    }\n}\n";
        let at = |line, character| lsp_types::Position { line, character };
        let range = lsp_types::Range::new(at(4, 4), at(9, 5));
        assert_eq!(find_name(text, range, "call"), Some((8, 29)));
        assert_eq!(find_name(text, range, "Greeter"), None, "범위 밖");
        assert_eq!(find_name(text, range, ""), None);
        let past = lsp_types::Range::new(at(90, 0), at(91, 0));
        assert_eq!(find_name(text, past, "call"), None, "옛 줄");
    }

    fn completion(label: &str) -> Completion {
        Completion {
            label: label.into(),
            detail: String::new(),
            filter: label.into(),
            sort: label.into(),
            kind: "",
            range: None,
            text: label.into(),
            additional: Vec::new(),
        }
    }

    #[test]
    fn 접두사_일치가_먼저이고_입력에_따라_다시_거른다() {
        let mut buffer = Buffer::new("x.le");
        buffer.set_selection(Selection::caret(4));
        let anchor = word_start(&buffer, 4);
        assert_eq!(anchor, 2);
        let items = ["length", "is_empty", "len", "clear"]
            .map(completion)
            .to_vec();
        let mut popup = CompletionPopup::new(PathBuf::new(), anchor, items, false);
        assert!(popup.refilter(&buffer));
        let shown: Vec<&str> = popup
            .visible
            .iter()
            .map(|&i| popup.items[i].label.as_str())
            .collect();
        assert_eq!(
            shown,
            ["len", "length", "clear"],
            "접두사 일치(len, length) 뒤에 순서만 맞는 것(clear)"
        );

        // 한 글자 더 치면 그에 맞게 줄어든다
        buffer.insert("n", Instant::now());
        assert!(popup.refilter(&buffer));
        assert_eq!(popup.visible.len(), 2);
        // 단어 앞으로 나가면 닫는다
        buffer.set_selection(Selection::caret(1));
        assert!(!popup.refilter(&buffer));
    }

    #[test]
    fn 적용_범위는_지금_커서까지_늘리고_겹치는_추가_편집은_뺀다() {
        let mut buffer = Buffer::new("let s = Str");
        buffer.set_selection(Selection::caret(11));
        let mut item = completion("String");
        item.range = Some(8..10); // 요청 뒤에 'r'을 더 친 상황
        item.additional = vec![(0..0, "use x;\n".into()), (9..10, "겹침".into())];
        let popup = CompletionPopup::new(PathBuf::new(), 8, vec![], false);
        assert_eq!(
            popup.edits(&item, &buffer),
            vec![(8..11, "String".to_owned()), (0..0, "use x;\n".to_owned())]
        );
    }

    #[test]
    fn 커서_위치의_단어() {
        let buffer = Buffer::new("let 한글_이름 = 1;");
        assert_eq!(word_at(&buffer, 6), "한글_이름");
    }
}
