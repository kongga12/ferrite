//! 가상화 코드 에디터 위젯. 화면에 보이는 줄만 레이아웃하므로 파일 크기와 관계없이 그리는 비용이 일정하다.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::time::Instant;

use eframe::egui::{
    self, Align2, Color32, Event, EventFilter, FontId, ImeEvent, Key, Modifiers, Pos2, Rect, Sense,
    Stroke, TextFormat, Vec2,
    text::{CCursor, Galley, LayoutJob},
};
use ferrite_core::buffer::{Buffer, Indent, Selection};
use ferrite_core::fold::{Folded, fold_ends};
use ferrite_core::git::LineChange;
use ferrite_lsp::features::InlayHint;
use ferrite_lsp::problem::{Problem, Severity};
use std::sync::Arc;

/// 한 줄에서 그리는 최대 문자 수.
// ponytail: 압축된 한 줄짜리 파일 대응. 가로 가상화(보이는 열만 레이아웃)가 필요해지면 교체.
const MAX_RENDERED_CHARS: usize = 10_000;
const GUTTER_PAD: f32 = 8.0;
/// 거터 오른쪽 git 변경 막대의 폭.
const CHANGE_BAR: f32 = 3.0;
/// 중단점 점이 들어가는 거터 왼쪽 칸의 폭(줄 높이의 배수).
const MARK_COLUMN: f32 = 1.1;
const CURSOR_WIDTH: f32 = 2.0;
/// 거터 오른쪽 접기 칸(▶·▼)의 폭(글자 폭의 배수).
const FOLD_COLUMN: f32 = 1.6;

/// 편집기 왼쪽 끝에서 거터 접기 칸 가운데까지의 거리(시험이 그 칸을 누른다).
#[cfg(test)]
pub fn fold_column_center(ctx: &egui::Context, line_count: usize) -> f32 {
    // 글꼴 잠금 안에서 스타일을 읽으면 같은 잠금을 다시 잡아 멈춘다. 먼저 읽는다.
    let font = egui::TextStyle::Monospace.resolve(&ctx.global_style());
    let (row, char_width) = ctx.fonts_mut(|f| (f.row_height(&font), f.glyph_width(&font, ' ')));
    row * MARK_COLUMN + gutter_width(line_count, char_width) + char_width * FOLD_COLUMN / 2.0
}

/// 편집기 왼쪽 끝에서 글자가 시작하는 곳까지의 거리(시험이 글자를 누른다).
#[cfg(test)]
pub fn text_left(ctx: &egui::Context, line_count: usize) -> f32 {
    let font = egui::TextStyle::Monospace.resolve(&ctx.global_style());
    let char_width = ctx.fonts_mut(|f| f.glyph_width(&font, ' '));
    fold_column_center(ctx, line_count) + char_width * FOLD_COLUMN / 2.0
}

/// 줄마다 (줄 안 바이트 범위, 색) 목록.
pub type LineStyles = Vec<Vec<(Range<usize>, Color32)>>;

/// 구문 강조 제공자. 보이는 줄 범위에 대해서만 호출된다.
pub trait Styler {
    fn styles(&mut self, buffer: &mut Buffer, lines: Range<usize>, dark: bool) -> LineStyles;
}

/// 거터에 그리는 중단점.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BreakpointMark {
    Set,
    /// 조건식이 있다.
    Conditional,
    /// 어댑터가 걸 수 없다고 했다(실행 중일 때).
    Unverified,
}

/// 문서마다 유지하는 화면 상태.
#[derive(Default)]
pub struct EditorState {
    /// IME로 조합 중인 글자. 확정되기 전까지 버퍼에 넣지 않고 화면에만 그린다.
    preedit: Option<String>,
    /// 지금까지 그린 줄 중 가장 넓은 폭. 전체 줄을 재지 않고 가로 스크롤 범위로 쓴다.
    max_width: f32,
    scroll_to_cursor: bool,
    /// 커서가 화면 밖이면 가운데로 가져온다(앱이 옮긴 자리). 아니면 보일 만큼만 스크롤한다.
    center: bool,
    /// 줄마다 접을 곳의 끝 줄과, 그것을 센 (버퍼 판, 탭 폭).
    fold_ends: Option<FoldEnds>,
    /// 지금(또는 마지막) 누른 것이 Alt+클릭(커서 더하기)이다.
    alt_press: bool,
}

/// (버퍼 판, 탭 폭)과 그때 센 줄마다 접을 곳의 끝 줄.
type FoldEnds = ((u64, usize), Vec<Option<usize>>);

/// 줄마다 접을 곳의 끝 줄(버퍼 판이 바뀌었을 때만 다시 센다).
fn ends<'s>(state: &'s mut EditorState, buffer: &Buffer, tab_size: usize) -> &'s [Option<usize>] {
    let key = (buffer.version(), tab_size);
    if state.fold_ends.as_ref().is_none_or(|(k, _)| *k != key) {
        state.fold_ends = Some((key, fold_ends(buffer, tab_size)));
    }
    &state.fold_ends.as_ref().expect("방금 셌다").1
}

/// 접은 줄 중 아직 접을 수 있는 것만 남기고, 커서가 숨은 줄에 들어갔으면(정의로 가기·찾기 등) 그 블록을
/// 편다. 숨은 줄 구간을 돌려준다.
fn current_folds(buffer: &mut Buffer, state: &mut EditorState, tab_size: usize) -> Folded {
    let starts = buffer.folded_lines();
    if starts.is_empty() {
        return Folded::default();
    }
    let cursors: Vec<usize> = buffer
        .selections()
        .map(|s| buffer.pos_to_line_col(s.head).0)
        .collect();
    let ends = ends(state, buffer, tab_size);
    let keep: Vec<(usize, usize)> = starts
        .iter()
        .filter_map(|&start| Some((start, ends.get(start).copied().flatten()?)))
        .filter(|&(start, end)| !cursors.iter().any(|&c| start < c && c <= end))
        .collect();
    if keep.len() != starts.len() {
        let lines: Vec<usize> = keep.iter().map(|(start, _)| *start).collect();
        buffer.set_folded_lines(&lines);
    }
    Folded::new(keep)
}

/// 그 줄의 블록을 접거나 편다. 접을 곳이 아니면 false.
pub fn toggle_fold(
    buffer: &mut Buffer,
    state: &mut EditorState,
    tab_size: usize,
    line: usize,
) -> bool {
    let Some(end) = ends(state, buffer, tab_size).get(line).copied().flatten() else {
        return false;
    };
    let mut lines = buffer.folded_lines();
    match lines.binary_search(&line) {
        Ok(i) => {
            lines.remove(i);
        }
        Err(i) => {
            lines.insert(i, line);
            // 커서가 블록 안에 있으면 첫 줄로 옮긴다(숨은 줄에 남으면 바로 다시 펴진다).
            let inside = buffer
                .selections()
                .map(|s| buffer.pos_to_line_col(s.head).0)
                .any(|at| line < at && at <= end);
            if inside {
                buffer.move_to(buffer.line_start(line), false);
            }
        }
    }
    buffer.set_folded_lines(&lines);
    true
}

/// 접을 수 있는 블록을 안쪽까지 모두 접거나(`fold`) 모두 편다. 접으면 커서를 그것을 품은 가장 바깥 블록의
/// 첫 줄로 옮긴다(숨은 줄에 남으면 그 블록이 다시 펴진다). 바뀐 것이 없으면 false.
pub fn fold_all(buffer: &mut Buffer, state: &mut EditorState, tab_size: usize, fold: bool) -> bool {
    let before = buffer.folded_lines();
    if !fold {
        buffer.set_folded_lines(&[]);
        return !before.is_empty();
    }
    let ends = ends(state, buffer, tab_size);
    let starts: Vec<usize> = (0..ends.len()).filter(|&l| ends[l].is_some()).collect();
    let line = buffer.pos_to_line_col(buffer.selection().head).0;
    let outer = starts
        .iter()
        .copied()
        .find(|&start| start < line && ends[start].is_some_and(|end| line <= end));
    buffer.set_folded_lines(&starts);
    if let Some(start) = outer {
        buffer.move_to(buffer.line_start(start), false);
    }
    starts != before
}

/// 커서를 품은 가장 안쪽 블록을 접고 커서를 그 첫 줄로 옮긴다(`fold`), 또는 커서 줄의 접힌 블록을 편다.
/// 한 것이 없으면 false.
pub fn fold_at_cursor(
    buffer: &mut Buffer,
    state: &mut EditorState,
    tab_size: usize,
    fold: bool,
) -> bool {
    let line = buffer.pos_to_line_col(buffer.selection().head).0;
    let mut lines = buffer.folded_lines();
    if !fold {
        let Ok(i) = lines.binary_search(&line) else {
            return false;
        };
        lines.remove(i);
        buffer.set_folded_lines(&lines);
        return true;
    }
    let ends = ends(state, buffer, tab_size);
    let Some(start) = (0..=line)
        .rev()
        .find(|&start| {
            ends.get(start)
                .copied()
                .flatten()
                .is_some_and(|end| line <= end)
        })
        .filter(|start| lines.binary_search(start).is_err())
    else {
        return false;
    };
    let i = lines.binary_search(&start).unwrap_err();
    lines.insert(i, start);
    buffer.set_folded_lines(&lines);
    if start != line {
        buffer.move_to(buffer.line_start(start), false);
    }
    true
}

impl EditorState {
    /// 다음 프레임에 커서가 보이도록 스크롤한다(찾기 결과로 이동할 때 등). 화면 밖이던 줄은 앞뒤가 함께 보이게
    /// 가운데에 둔다.
    pub fn reveal_cursor(&mut self) {
        self.scroll_to_cursor = true;
        self.center = true;
    }
}

/// 언어 설정이 없을 때 짝을 강조하는 괄호.
pub const DEFAULT_BRACKETS: [(char, char); 3] = [('(', ')'), ('[', ']'), ('{', '}')];

pub struct EditorOptions<'a> {
    pub tab_size: usize,
    pub indent: Indent,
    pub comment_token: Option<&'a str>,
    /// 커서 옆 괄호와 그 짝을 강조할 괄호 짝.
    pub brackets: &'a [(char, char)],
    /// 찾기 결과(문자 범위, 시작 순 정렬). 배경을 칠한다.
    pub search_matches: &'a [Range<usize>],
    /// 언어 서버 진단(시작 순 정렬). 물결 밑줄과 말풍선으로 보여 준다.
    pub problems: &'a [Problem],
    /// 언어 서버 호버 정보와 그것을 요청한 위치. 마우스가 그 위치에 있으면 말풍선에 함께 보인다.
    pub hover: Option<(usize, &'a str)>,
    /// git 인덱스 대비 줄 변경(줄 순). 거터 오른쪽에 색 막대로 보인다.
    pub line_changes: &'a [(usize, LineChange)],
    /// 중단점(0부터 센 줄 순). 거터 왼쪽에 점으로 보인다.
    pub breakpoints: &'a [(usize, BreakpointMark)],
    /// 디버거가 멈춘 줄(0부터). 줄 배경과 거터 화살표로 보인다.
    pub debug_line: Option<usize>,
    /// 실행할 수 있는 줄(0부터 순, `.http`의 요청 줄). 거터 왼쪽에 초록 ▶로 보인다.
    pub run_lines: &'a [usize],
    /// 읽기 전용(디버그 어댑터에서 받은 스크립트). 고치는 입력은 버리고 이동·고르기·복사만 받는다.
    pub read_only: bool,
    /// 언어 서버의 인레이 힌트(타입·매개변수 이름). 글자 사이에 흐리게 보인다.
    pub inlay_hints: Option<&'a InlayHints>,
    /// 북마크한 줄(0부터, 차례대로). 거터 왼쪽 끝에 막대로 보인다.
    pub bookmarks: &'a [usize],
    /// 빈칸을 `·`, 탭을 `→`로 흐리게, 눈에 안 띄는 빈칸([`is_hidden_space`])은 경고색 네모(폭이 없으면
    /// 막대)로 보인다.
    pub show_whitespace: bool,
    /// 줄(0부터) 끝에 흐리게 덧붙일 글(커서 줄의 git blame).
    pub line_note: Option<(usize, &'a str)>,
}

/// 한 줄의 (열, 이름) 열 순.
type LineHints = Vec<(usize, String)>;

/// 언어 서버의 인레이 힌트를 줄 내용에 묶어 둔 것. 편집으로 줄이 밀려도 내용이 같은 줄에는 그대로 보이고,
/// 고친 줄의 힌트만 다음 답이 올 때까지 사라진다(글자가 좌우로 튀지 않게).
#[derive(Default)]
pub struct InlayHints {
    /// 줄 내용 → (받을 때의 줄, 그 줄의 (열, 이름) 열 순).
    lines: HashMap<String, Vec<(usize, LineHints)>>,
}

impl InlayHints {
    /// `hints`는 `buffer`의 지금 내용 기준 위치여야 한다.
    pub fn new(buffer: &Buffer, hints: Vec<InlayHint>) -> Self {
        let mut by_line: BTreeMap<usize, Vec<(usize, String)>> = BTreeMap::new();
        for hint in hints.into_iter().filter(|h| h.pos <= buffer.len_chars()) {
            let (line, col) = buffer.pos_to_line_col(hint.pos);
            if col <= MAX_RENDERED_CHARS {
                by_line.entry(line).or_default().push((col, hint.label));
            }
        }
        let mut lines: HashMap<String, Vec<_>> = HashMap::new();
        for (line, mut hints) in by_line {
            hints.sort_by_key(|(col, _)| *col);
            lines
                .entry(rendered_text(buffer, line))
                .or_default()
                .push((line, hints));
        }
        Self { lines }
    }

    /// 지금 버퍼의 이 줄에 보일 힌트.
    #[cfg(test)]
    pub fn at_line(&self, buffer: &Buffer, line: usize) -> &[(usize, String)] {
        self.on_line(line, &rendered_text(buffer, line))
    }

    /// 이 줄에 보일 힌트. 같은 내용의 줄이 여럿이면 받을 때 가장 가까웠던 줄의 것.
    fn on_line(&self, line: usize, text: &str) -> &[(usize, String)] {
        self.lines
            .get(text)
            .and_then(|found| found.iter().min_by_key(|(at, _)| at.abs_diff(line)))
            .map_or(&[], |(_, hints)| hints.as_slice())
    }
}

/// 줄의 인레이 힌트를 그릴 글로 만든다: (열, 글).
fn line_hints(
    ui: &egui::Ui,
    hints: Option<&InlayHints>,
    line: usize,
    text: &str,
    geom: &Geometry,
) -> Vec<(usize, Arc<Galley>)> {
    let Some(hints) = hints else {
        return Vec::new();
    };
    let color = ui.visuals().weak_text_color();
    hints
        .on_line(line, text)
        .iter()
        .map(|(col, label)| {
            let galley =
                ui.fonts_mut(|f| f.layout_no_wrap(label.clone(), geom.font_id.clone(), color));
            (*col, galley)
        })
        .collect()
}

/// 힌트마다 비워 둘 (열, 폭).
fn gaps(hints: &[(usize, Arc<Galley>)]) -> Vec<(usize, f32)> {
    hints.iter().map(|(col, g)| (*col, g.size().x)).collect()
}

/// 앱이 언어 서버 기능을 붙이는 데 쓰는 정보.
pub struct EditorOutput {
    pub response: egui::Response,
    /// 커서의 화면 위치(자동완성 팝업을 띄울 자리).
    pub cursor_rect: Rect,
    /// 마우스가 올라가 있는 문자 위치(호버 요청용).
    pub hover_pos: Option<usize>,
    /// Ctrl(macOS는 Cmd)+클릭한 문자 위치(정의로 이동).
    pub ctrl_click: Option<usize>,
    /// 거터를 누른 줄(0부터)과, 오른쪽 단추였는지(중단점 조건 편집).
    pub gutter_click: Option<(usize, bool)>,
    /// 본문을 오른쪽 클릭했는지(메뉴를 띄운다).
    pub menu_click: bool,
}

struct Geometry {
    /// 내용 영역의 화면 좌표 원점.
    origin: Pos2,
    /// 중단점 칸을 포함한 거터 전체 폭.
    gutter: f32,
    /// 거터 왼쪽 중단점 칸의 폭.
    mark: f32,
    row_height: f32,
    char_width: f32,
    font_id: FontId,
    tab_size: usize,
    /// 거터 오른쪽의 접기 칸 폭(▶·▼).
    fold: f32,
    /// 접어서 숨은 줄.
    folded: Folded,
}

impl Geometry {
    fn text_x(&self) -> f32 {
        self.origin.x + self.gutter
    }

    fn line_y(&self, line: usize) -> f32 {
        self.origin.y + self.folded.row_of(line) as f32 * self.row_height
    }

    fn line_at(&self, pointer: Pos2, buffer: &Buffer) -> usize {
        let y = (pointer.y - self.origin.y).max(0.0);
        // 파일 아래 빈 곳이면 보이는 마지막 줄(숨은 끝 줄이 아니라).
        let last = self.folded.rows(buffer.line_count()) - 1;
        self.folded
            .line_of(((y / self.row_height) as usize).min(last))
    }

    /// 거터의 접기 칸(그 오른쪽의 변경 막대 칸까지)에 있는가.
    fn in_fold_column(&self, x: f32) -> bool {
        let right = self.origin.x + self.gutter;
        (right - CHANGE_BAR - self.fold..right).contains(&x)
    }
}

pub fn show(
    ui: &mut egui::Ui,
    id: egui::Id,
    buffer: &mut Buffer,
    state: &mut EditorState,
    opts: &EditorOptions<'_>,
    styler: Option<&mut dyn Styler>,
) -> EditorOutput {
    let font_id = egui::TextStyle::Monospace.resolve(ui.style());
    let (row_height, char_width) =
        ui.fonts_mut(|f| (f.row_height(&font_id), f.glyph_width(&font_id, ' ')));

    egui::ScrollArea::both()
        .id_salt(id)
        .auto_shrink(false)
        .show_viewport(ui, |ui, viewport| {
            let mark = row_height * MARK_COLUMN;
            let fold = char_width * FOLD_COLUMN;
            let gutter = mark + gutter_width(buffer.line_count(), char_width) + fold;
            let folded = current_folds(buffer, state, opts.tab_size);
            // 마지막 줄 아래로 반 화면을 더 스크롤할 수 있게 한다.
            let content = Vec2::new(
                gutter + state.max_width + char_width * 4.0,
                folded.rows(buffer.line_count()) as f32 * row_height + viewport.height() * 0.5,
            )
            .max(viewport.size());
            let (rect, _) = ui.allocate_exact_size(content, Sense::hover());
            let response = ui
                .interact(rect, id, Sense::click_and_drag())
                .on_hover_cursor(egui::CursorIcon::Text);
            response.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::MultilineTextInput, true, "")
            });

            let mut geom = Geometry {
                origin: rect.min,
                gutter,
                mark,
                row_height,
                char_width,
                font_id: font_id.clone(),
                tab_size: opts.tab_size,
                fold,
                folded,
            };
            handle_pointer(ui, &response, buffer, state, &geom, opts.inlay_hints);
            if response.has_focus() {
                let page = (viewport.height() / row_height) as isize - 1;
                if handle_keys(ui, id, buffer, state, opts, page.max(1), &geom.folded) {
                    state.scroll_to_cursor = true;
                    // 고친 줄 수만큼 접은 곳도 옮겨졌다.
                    geom.folded = current_folds(buffer, state, opts.tab_size);
                }
            }
            let fold_click = response
                .clicked()
                .then(|| response.interact_pointer_pos())
                .flatten()
                .filter(|p| geom.in_fold_column(p.x))
                .map(|p| geom.line_at(p, buffer));
            if let Some(line) = fold_click
                && toggle_fold(buffer, state, opts.tab_size, line)
            {
                geom.folded = current_folds(buffer, state, opts.tab_size);
            }

            let screen_view = viewport.translate(rect.min.to_vec2());
            let rows = geom.folded.rows(buffer.line_count());
            let first = (viewport.min.y / row_height).floor().max(0.0) as usize;
            let last = ((viewport.max.y / row_height).ceil() as usize).min(rows);
            let lines: Vec<usize> = (first.min(last)..last)
                .map(|row| geom.folded.line_of(row))
                .collect();
            // 접은 곳을 건너 이어진 줄 묶음마다 강조를 묻는다(숨은 줄은 세지 않는다).
            let styles = styler.map(|s| {
                let dark = ui.visuals().dark_mode;
                let mut all = LineStyles::new();
                let mut rest = &lines[..];
                while let Some(&start) = rest.first() {
                    let run = rest
                        .iter()
                        .enumerate()
                        .take_while(|(i, line)| **line == start + i)
                        .count();
                    let mut styles = s.styles(buffer, start..start + run, dark);
                    styles.resize(run, Vec::new());
                    all.extend(styles);
                    rest = &rest[run..];
                }
                all
            });
            let hover_gutter = response.hover_pos().is_some_and(|p| p.x < geom.text_x());
            // 거터의 접기 표시는 지금 내용으로 센 것이어야 한다(접은 곳이 없어도).
            ends(state, buffer, opts.tab_size);
            paint(
                ui,
                screen_view,
                buffer,
                state,
                &geom,
                &lines,
                styles.as_ref(),
                opts,
                response.has_focus(),
                hover_gutter,
            );
            let mut response = response;
            let ctrl_click = (response.clicked() && click_modifiers(ui).command)
                .then(|| response.interact_pointer_pos())
                .flatten()
                .map(|p| hit_test(ui, buffer, &geom, opts.inlay_hints, p));
            let gutter_click = (response.clicked() || response.secondary_clicked())
                .then(|| response.interact_pointer_pos())
                .flatten()
                .filter(|p| p.x < geom.text_x() && !geom.in_fold_column(p.x))
                .map(|p| (geom.line_at(p, buffer), response.secondary_clicked()));
            let menu_click = response.secondary_clicked()
                && response
                    .interact_pointer_pos()
                    .is_some_and(|p| p.x >= geom.text_x());
            let mut hover_pos = None;
            if response.hovered()
                && let Some(pointer) = response.hover_pos()
            {
                let pos = hit_test(ui, buffer, &geom, opts.inlay_hints, pointer);
                hover_pos = Some(pos);
                let mut messages: Vec<String> = opts
                    .problems
                    .iter()
                    .filter(|p| p.range.start <= pos && pos <= p.range.end)
                    .map(|p| {
                        let source = if p.source.is_empty() {
                            String::new()
                        } else {
                            format!(" ({})", p.source)
                        };
                        format!("[{}] {}{source}", p.severity.label(), p.message)
                    })
                    .collect();
                if let Some((at, text)) = opts.hover
                    && at == pos
                {
                    messages.push(text.to_owned());
                }
                if !messages.is_empty() {
                    response = response.on_hover_text_at_pointer(messages.join("\n\n"));
                }
            }

            if state.scroll_to_cursor {
                state.scroll_to_cursor = false;
                let cursor = cursor_rect(ui, buffer, state, &geom, opts.inlay_hints);
                let hidden = !screen_view.y_range().contains(cursor.center().y);
                // 위아래로 반 화면을 붙인 자리가 보이게 하면 커서가 가운데 온다(가로는 그대로 둔다).
                let margin = match std::mem::take(&mut state.center) && hidden {
                    true => (viewport.height() / 2.0 - row_height).max(row_height),
                    false => row_height,
                };
                ui.scroll_to_rect(cursor.expand2(Vec2::new(char_width * 4.0, margin)), None);
            }
            let cursor = cursor_rect(ui, buffer, state, &geom, opts.inlay_hints);
            if response.has_focus() {
                let to_global = ui
                    .ctx()
                    .layer_transform_to_global(ui.layer_id())
                    .unwrap_or_default();
                ui.output_mut(|o| {
                    o.ime = Some(egui::output::IMEOutput {
                        purpose: egui::IMEPurpose::Normal,
                        rect: to_global * screen_view,
                        cursor_rect: to_global * cursor,
                        should_interrupt_composition: false,
                    });
                });
            }
            EditorOutput {
                response,
                cursor_rect: cursor,
                hover_pos,
                ctrl_click,
                gutter_click,
                menu_click,
            }
        })
        .inner
}

const BREAKPOINT_RED: Color32 = Color32::from_rgb(220, 60, 60);
const RUN_GREEN: Color32 = Color32::from_rgb(60, 170, 90);

/// 디버거가 멈춘 줄의 배경(노랑, 글자가 읽히게 옅게).
fn debug_line_color(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgba_unmultiplied(200, 160, 0, 60)
    } else {
        Color32::from_rgba_unmultiplied(255, 210, 0, 90)
    }
}

fn gutter_width(line_count: usize, char_width: f32) -> f32 {
    let digits = line_count.max(1).ilog10() + 1;
    digits as f32 * char_width + GUTTER_PAD * 2.0
}

/// 줄 하나를 레이아웃한다. 탭은 다음 탭 위치까지의 폭을 "다음 구간의 앞 여백"으로 만들어,
/// 문자 인덱스와 화면 글자 인덱스가 1:1로 유지되게 한다. 인레이 힌트(`gaps`의 (열, 폭))도 같은 방법으로
/// 그 열의 글자 앞에 빈자리만 둔다(줄 끝의 힌트는 자리가 필요 없다).
fn layout_line(
    ui: &egui::Ui,
    text: &str,
    spans: &[(Range<usize>, Color32)],
    preedit: Option<(usize, &str)>,
    gaps: &[(usize, f32)],
    geom: &Geometry,
) -> Arc<Galley> {
    let default = ui.visuals().text_color();
    let format = |color: Color32| TextFormat {
        font_id: geom.font_id.clone(),
        color,
        ..Default::default()
    };
    let mut job = JobBuilder::default();
    let mut run = String::new();
    let mut run_color = default;
    let mut display_col = 0;
    let mut spans = spans.iter().peekable();
    let mut gaps = gaps.iter().peekable();
    let mut chars = 0;
    for (col, (byte, ch)) in text.char_indices().enumerate() {
        while let Some((_, width)) = gaps.next_if(|(at, _)| *at <= col) {
            job.push(&run, format(run_color));
            run.clear();
            job.pending_space += width;
        }
        if let Some((at, pre)) = preedit
            && at == col
        {
            job.push(&run, format(run_color));
            run.clear();
            let mut underlined = format(default);
            underlined.underline = Stroke::new(1.0, default);
            job.push(pre, underlined);
        }
        while spans.peek().is_some_and(|(r, _)| r.end <= byte) {
            spans.next();
        }
        let color = spans
            .peek()
            .filter(|(r, _)| r.start <= byte)
            .map_or(default, |(_, c)| *c);
        if ch == '\t' {
            job.push(&run, format(run_color));
            run.clear();
            let width = geom.tab_size - display_col % geom.tab_size;
            job.push(" ", format(color));
            job.pending_space = (width - 1) as f32 * geom.char_width;
            display_col += width;
        } else {
            if color != run_color {
                job.push(&run, format(run_color));
                run.clear();
                run_color = color;
            }
            run.push(ch);
            display_col += 1;
        }
        chars = col + 1;
    }
    job.push(&run, format(run_color));
    if let Some((at, pre)) = preedit
        && at >= chars
    {
        let mut underlined = format(default);
        underlined.underline = Stroke::new(1.0, default);
        job.push(pre, underlined);
    }
    ui.fonts_mut(|f| f.layout_job(job.job))
}

#[derive(Default)]
struct JobBuilder {
    job: LayoutJob,
    /// 직전 탭의 남은 폭. 다음 구간의 앞 여백으로 붙인다.
    pending_space: f32,
}

impl JobBuilder {
    fn push(&mut self, text: &str, format: TextFormat) {
        if !text.is_empty() {
            self.job.append(text, self.pending_space, format);
            self.pending_space = 0.0;
        }
    }
}

/// 그릴 줄 내용(너무 긴 줄은 앞부분만).
fn rendered_text(buffer: &Buffer, line: usize) -> String {
    let start = buffer.line_start(line);
    let len = buffer.line_len(line).min(MAX_RENDERED_CHARS);
    buffer.rope().slice(start..start + len).to_string()
}

fn handle_pointer(
    ui: &egui::Ui,
    response: &egui::Response,
    buffer: &mut Buffer,
    state: &mut EditorState,
    geom: &Geometry,
    hints: Option<&InlayHints>,
) {
    if response.clicked() || response.drag_started() {
        response.request_focus();
    }
    let Some(pointer) = response.interact_pointer_pos() else {
        return;
    };
    // 거터에서 누른 것은 중단점용이다. 커서를 옮기거나 단어를 고르지 않는다.
    let pressed_in_gutter = ui
        .input(|i| i.pointer.press_origin())
        .is_some_and(|p| p.x < geom.text_x());
    let secondary = response.secondary_clicked();
    if pressed_in_gutter || ((response.clicked() || secondary) && pointer.x < geom.text_x()) {
        return;
    }
    let pos = hit_test(ui, buffer, geom, hints, pointer);
    // 오른쪽 클릭은 메뉴를 띄운다. 고른 글자 위면 그대로 두고, 밖이면 커서를 옮긴다.
    if secondary || ui.input(|i| i.pointer.secondary_down()) {
        if secondary {
            response.request_focus();
            // 고른 끝 글자의 오른쪽 절반을 누르면 끝자리가 나온다.
            let on = |s: Selection| s.range().start <= pos && pos <= s.range().end;
            if !buffer.selections().any(on) {
                buffer.move_to(pos, false);
            }
        }
        return;
    }
    // Alt+클릭: 커서를 더하거나 뺀다. Alt를 먼저 떼도 단추를 뗄 때까지 드래그로 보지 않는다.
    if ui.input(|i| i.pointer.any_pressed()) {
        state.alt_press = click_modifiers(ui).alt;
        if state.alt_press {
            buffer.toggle_cursor(pos);
        }
    }
    if state.alt_press {
        return;
    }
    if response.double_clicked() {
        buffer.select_word_at(pos);
        return;
    }
    let pressed = ui.input(|i| i.pointer.any_pressed());
    let shift = click_modifiers(ui).shift;
    // 터치패드를 톡 치거나 화면이 느리면 누름과 뗌이 한 프레임에 들어와, 눌려 있는 때를 보지 못한다.
    if response.is_pointer_button_down_on() || (response.clicked() && pressed) {
        buffer.move_to(pos, !pressed || shift);
        // 드래그로 화면 밖까지 선택하면 따라 스크롤한다.
        state.scroll_to_cursor = !pressed;
    }
}

/// 누르거나 뗄 때 눌려 있던 Ctrl·Shift. 클릭과 Ctrl을 뗀 것이 한 프레임에 들어오면 `modifiers`는 이미 뗀 상태다.
pub(crate) fn click_modifiers(ui: &egui::Ui) -> egui::Modifiers {
    ui.input(|i| {
        let clicked = i.events.iter().rev().find_map(|event| match event {
            egui::Event::PointerButton { modifiers, .. } => Some(*modifiers),
            _ => None,
        });
        clicked.unwrap_or(i.modifiers)
    })
}

fn hit_test(
    ui: &egui::Ui,
    buffer: &Buffer,
    geom: &Geometry,
    hints: Option<&InlayHints>,
    pointer: Pos2,
) -> usize {
    let line = geom.line_at(pointer, buffer);
    let text = rendered_text(buffer, line);
    let gaps = gaps(&line_hints(ui, hints, line, &text, geom));
    let galley = layout_line(ui, &text, &[], None, &gaps, geom);
    let x = (pointer.x - geom.text_x()).max(0.0);
    let col = galley
        .cursor_from_pos(Vec2::new(x, geom.row_height / 2.0))
        .index
        .0
        .min(buffer.line_len(line));
    buffer.line_start(line) + col
}

fn handle_keys(
    ui: &egui::Ui,
    id: egui::Id,
    buffer: &mut Buffer,
    state: &mut EditorState,
    opts: &EditorOptions<'_>,
    page: isize,
    folded: &Folded,
) -> bool {
    let filter = EventFilter {
        tab: true,
        horizontal_arrows: true,
        vertical_arrows: true,
        // 커서가 여럿이면 Esc로 하나로 줄인다. 하나면 egui가 포커스를 떼게 둔다.
        escape: !buffer.extra_selections().is_empty(),
    };
    ui.memory_mut(|m| m.set_focus_lock_filter(id, filter));
    let events = ui.input(|i| i.filtered_events(&filter));
    let now = Instant::now();
    let mut acted = false;
    for event in events {
        let edits = match &event {
            Event::Text(_) | Event::Paste(_) | Event::Cut | Event::Ime(_) => true,
            Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } => edits_key(*key, *modifiers),
            _ => false,
        };
        if opts.read_only && edits {
            continue;
        }
        acted |= match event {
            Event::Text(text) => {
                buffer.insert(&text, now);
                true
            }
            Event::Paste(text) => {
                buffer.insert(&text.replace("\r\n", "\n"), now);
                true
            }
            Event::Copy => {
                if buffer.selections().any(|s| !s.is_empty()) {
                    ui.copy_text(buffer.selected_text());
                }
                false
            }
            Event::Cut => {
                let text = buffer.cut(now);
                if !text.is_empty() {
                    ui.copy_text(text);
                }
                true
            }
            Event::Ime(ImeEvent::Preedit { text, .. }) => {
                state.preedit = (!text.is_empty()).then_some(text);
                true
            }
            Event::Ime(ImeEvent::Commit(text)) => {
                state.preedit = None;
                if !text.is_empty() {
                    buffer.insert(&text, now);
                }
                true
            }
            Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } => handle_key(buffer, key, modifiers, opts, page, now, folded),
            _ => false,
        };
    }
    acted
}

/// 버퍼를 고치는 키인지(읽기 전용이면 버린다). [`handle_key`]의 고치는 키와 맞춘다.
fn edits_key(key: Key, m: Modifiers) -> bool {
    matches!(key, Key::Backspace | Key::Delete | Key::Enter | Key::Tab)
        || (m.command && matches!(key, Key::Z | Key::Y | Key::Slash))
        || (m.alt && matches!(key, Key::ArrowUp | Key::ArrowDown))
}

/// 키 하나를 처리했으면 true. macOS는 단어 이동이 Option, 줄 처음·끝이 Cmd다.
fn handle_key(
    buffer: &mut Buffer,
    key: Key,
    m: Modifiers,
    opts: &EditorOptions<'_>,
    page: isize,
    now: Instant,
    folded: &Folded,
) -> bool {
    let word = if cfg!(target_os = "macos") {
        m.alt
    } else {
        m.ctrl
    };
    let shift = m.shift;
    match key {
        Key::ArrowLeft if m.mac_cmd => buffer.move_line_start(shift),
        Key::ArrowRight if m.mac_cmd => buffer.move_line_end(shift),
        Key::ArrowLeft if word => buffer.move_word(false, shift),
        Key::ArrowRight if word => buffer.move_word(true, shift),
        Key::ArrowLeft => buffer.move_left(shift),
        Key::ArrowRight => buffer.move_right(shift),
        Key::ArrowUp if m.alt => buffer.move_lines(true, now),
        Key::ArrowDown if m.alt => buffer.move_lines(false, now),
        Key::ArrowUp if m.mac_cmd => buffer.move_to(0, shift),
        Key::ArrowDown if m.mac_cmd => buffer.move_to(buffer.len_chars(), shift),
        Key::ArrowUp => move_visible(buffer, -1, shift, folded),
        Key::ArrowDown => move_visible(buffer, 1, shift, folded),
        Key::PageUp => move_visible(buffer, -page, shift, folded),
        Key::PageDown => move_visible(buffer, page, shift, folded),
        Key::Home if m.command => buffer.move_to(0, shift),
        Key::End if m.command => buffer.move_to(buffer.len_chars(), shift),
        Key::Home => buffer.move_line_start(shift),
        Key::End => buffer.move_line_end(shift),
        Key::Backspace if word => buffer.delete_word_back(now),
        Key::Backspace => buffer.backspace(now),
        Key::Delete => buffer.delete_forward(now),
        Key::Enter => buffer.newline(now),
        Key::Tab if shift => buffer.dedent(opts.tab_size, now),
        Key::Tab => buffer.indent(&opts.indent.unit(), now),
        Key::A if m.command => buffer.select_all(),
        Key::Z if m.command && shift => {
            buffer.redo();
        }
        Key::Z if m.command => {
            buffer.undo();
        }
        Key::Y if m.command => {
            buffer.redo();
        }
        Key::Slash if m.command => {
            if let Some(token) = opts.comment_token {
                buffer.toggle_line_comment(token, now);
            }
        }
        Key::Escape if !buffer.extra_selections().is_empty() => buffer.clear_extra(),
        Key::Escape => {
            let head = buffer.selection().head;
            buffer.move_to(head, false);
        }
        _ => return false,
    }
    true
}

/// 위아래로 옮기되 접어서 숨은 줄은 건너뛴다(아래로는 블록 다음 줄, 위로는 접은 줄). 파일 끝까지 숨었으면
/// 접은 줄에 남는다.
fn move_visible(buffer: &mut Buffer, lines: isize, extend: bool, folded: &Folded) {
    buffer.move_vertical(lines, extend);
    let step = lines.signum();
    loop {
        let head = buffer.selection().head;
        let line = buffer.pos_to_line_col(head).0;
        if !folded.is_hidden(line) {
            return;
        }
        buffer.move_vertical(step, extend);
        if buffer.selection().head == head {
            let shown = folded.line_of(folded.row_of(line));
            buffer.move_vertical(shown as isize - line as isize, extend);
            return;
        }
    }
}

/// 주 커서의 화면 좌표 사각형(얇은 세로 막대).
fn cursor_rect(
    ui: &egui::Ui,
    buffer: &Buffer,
    state: &EditorState,
    geom: &Geometry,
    hints: Option<&InlayHints>,
) -> Rect {
    let preedit = state.preedit.as_deref();
    caret_rect(ui, buffer, buffer.selection().head, preedit, geom, hints)
}

/// 그 자리(조합 중인 글자가 있으면 그 뒤)의 커서 사각형.
fn caret_rect(
    ui: &egui::Ui,
    buffer: &Buffer,
    pos: usize,
    preedit: Option<&str>,
    geom: &Geometry,
    hints: Option<&InlayHints>,
) -> Rect {
    let (line, col) = buffer.pos_to_line_col(pos);
    let preedit_len = preedit.map_or(0, |p| p.chars().count());
    let preedit = preedit.map(|p| (col, p));
    let text = rendered_text(buffer, line);
    let gaps = gaps(&line_hints(ui, hints, line, &text, geom));
    let galley = layout_line(ui, &text, &[], preedit, &gaps, geom);
    let x = galley
        .pos_from_cursor(CCursor::new(col + preedit_len))
        .min
        .x;
    Rect::from_min_size(
        Pos2::new(geom.text_x() + x, geom.line_y(line)),
        Vec2::new(CURSOR_WIDTH, geom.row_height),
    )
}

pub fn severity_color(visuals: &egui::Visuals, severity: Severity) -> Color32 {
    match severity {
        Severity::Error => visuals.error_fg_color,
        Severity::Warning => visuals.warn_fg_color,
        Severity::Info => crate::theme::info(visuals),
        Severity::Hint => visuals.weak_text_color(),
    }
}

/// 진단 위치 밑의 물결선.
/// 찾은 글자의 바탕 위에 칠할 색.
pub fn match_fill() -> Color32 {
    Color32::from_rgba_unmultiplied(230, 180, 0, 70)
}

fn squiggle(painter: &egui::Painter, x0: f32, x1: f32, y: f32, color: Color32) {
    const AMPLITUDE: f32 = 1.5;
    const STEP: f32 = 2.0;
    let mut points = Vec::new();
    let mut x = x0;
    let mut up = true;
    while x <= x1 {
        points.push(Pos2::new(x, y + if up { -AMPLITUDE } else { AMPLITUDE }));
        x += STEP;
        up = !up;
    }
    if points.len() >= 2 {
        painter.add(egui::Shape::line(points, Stroke::new(1.0, color)));
    }
}

/// 보통 빈칸처럼 보이거나 아예 보이지 않지만 컴파일러는 다른 글자로 읽는 것. 웹이나 문서에서 붙여 넣은 코드에
/// 섞인다: 줄바꿈 없는 빈칸(U+00A0), 전각 빈칸(U+3000), 폭 없는 빈칸(U+200B) 등.
fn is_hidden_space(ch: char) -> bool {
    (ch.is_whitespace() && !ch.is_ascii()) || matches!(ch, '\u{200b}' | '\u{2060}' | '\u{feff}')
}

#[expect(clippy::too_many_arguments)]
fn paint(
    ui: &egui::Ui,
    screen_view: Rect,
    buffer: &Buffer,
    state: &mut EditorState,
    geom: &Geometry,
    lines: &[usize],
    styles: Option<&LineStyles>,
    opts: &EditorOptions<'_>,
    focused: bool,
    hover_gutter: bool,
) {
    let (Some(&first), Some(&last)) = (lines.first(), lines.last()) else {
        return;
    };
    let visuals = ui.visuals();
    let match_fill = match_fill();
    let matches = opts.search_matches;
    // 진단은 여러 줄에 걸칠 수 있어 끝 위치로 이분 탐색할 수 없다. 보이는 범위에 걸친 것만 미리 고른다.
    let visible_end = if last + 1 >= buffer.line_count() {
        buffer.len_chars()
    } else {
        buffer.line_start(last + 1)
    };
    let visible = buffer.line_start(first)..visible_end;
    let problems: Vec<&Problem> = opts
        .problems
        .iter()
        .filter(|p| p.range.start <= visible.end && p.range.end >= visible.start)
        .collect();
    let painter = ui.painter().with_clip_rect(screen_view);
    let text_painter = painter.with_clip_rect(Rect::from_min_max(
        Pos2::new(screen_view.min.x + geom.gutter, screen_view.min.y),
        screen_view.max,
    ));
    let selection = buffer.selection();
    let sel = selection.range();
    let extra: Vec<Range<usize>> = buffer
        .extra_selections()
        .iter()
        .map(|s| s.range())
        .collect();
    let (cursor_line, cursor_col) = buffer.pos_to_line_col(selection.head);
    let bracket_fill = Color32::from_rgba_unmultiplied(128, 128, 128, 80);
    let brackets: Vec<Range<usize>> = buffer
        .bracket_pair(opts.brackets)
        .map(|(a, b)| vec![a..a + 1, b..b + 1])
        .unwrap_or_default();

    // 공백 기호는 한 번만 만들어 자리마다 그린다.
    let [dot, arrow] = ["·", "→"].map(|mark| {
        text_painter.layout_no_wrap(
            mark.to_owned(),
            geom.font_id.clone(),
            visuals.weak_text_color(),
        )
    });

    for (i, &line) in lines.iter().enumerate() {
        let y = geom.line_y(line);
        let row = Rect::from_min_size(
            Pos2::new(screen_view.min.x, y),
            Vec2::new(screen_view.width(), geom.row_height),
        );
        if opts.debug_line == Some(line) {
            painter.rect_filled(row, 0.0, debug_line_color(visuals.dark_mode));
        } else if line == cursor_line && selection.is_empty() {
            painter.rect_filled(row, 0.0, visuals.faint_bg_color);
        }

        let text = rendered_text(buffer, line);
        let spans = styles.and_then(|s| s.get(i)).map_or(&[][..], Vec::as_slice);
        let preedit = (line == cursor_line)
            .then_some(state.preedit.as_deref())
            .flatten()
            .map(|p| (cursor_col, p));
        let hints = line_hints(ui, opts.inlay_hints, line, &text, geom);
        let galley = layout_line(ui, &text, spans, preedit, &gaps(&hints), geom);
        let line_chars = text.chars().count();
        // 조합 중인 글자는 버퍼에 없다. 그 뒤의 글자는 화면에서 그만큼 밀려 있다.
        let shown = |col: usize| match preedit {
            Some((at, pre)) if col > at => col + pre.chars().count(),
            _ => col,
        };
        // 비워 둔 자리 바로 뒤가 그 글자이므로 힌트는 글자 자리에서 제 폭만큼 앞에 그린다. 줄 끝의 힌트는 이어서 그린다.
        let mut tail = galley.size().x;
        let hint_spots: Vec<(Pos2, Arc<Galley>)> = hints
            .into_iter()
            .map(|(col, hint)| {
                let x = if col < line_chars {
                    galley.pos_from_cursor(CCursor::new(shown(col))).min.x - hint.size().x
                } else {
                    tail += hint.size().x;
                    tail - hint.size().x
                };
                (Pos2::new(geom.text_x() + x, y), hint)
            })
            .collect();
        state.max_width = state.max_width.max(tail);

        let start = buffer.line_start(line);
        let end = start + buffer.line_len(line);
        let fill = |range: &Range<usize>, color: Color32| {
            if range.is_empty() || range.start > end || range.end <= start {
                return;
            }
            let x = |pos: usize| {
                galley
                    .pos_from_cursor(CCursor::new(shown(pos - start)))
                    .min
                    .x
            };
            let x0 = x(range.start.max(start));
            // 줄바꿈까지 걸쳐 있으면 줄 끝 뒤를 조금 더 칠한다.
            let tail = if range.end > end {
                geom.char_width
            } else {
                0.0
            };
            let x1 = x(range.end.min(end)) + tail;
            text_painter.rect_filled(
                Rect::from_x_y_ranges(
                    geom.text_x() + x0..=geom.text_x() + x1,
                    y..=y + geom.row_height,
                ),
                0.0,
                color,
            );
        };
        let first_match = matches.partition_point(|m| m.end <= start);
        for m in matches[first_match..].iter().take_while(|m| m.start <= end) {
            fill(m, match_fill);
        }
        for b in &brackets {
            fill(b, bracket_fill);
        }
        fill(&sel, visuals.selection.bg_fill);
        for range in &extra {
            fill(range, visuals.selection.bg_fill);
        }
        let x = |pos: usize| {
            galley
                .pos_from_cursor(CCursor::new(shown(pos.clamp(start, end) - start)))
                .min
                .x
        };
        let squiggles: Vec<(f32, f32, Color32)> = problems
            .iter()
            .filter(|p| p.range.start <= end && p.range.end >= start)
            .map(|p| {
                let x0 = x(p.range.start);
                // 빈 범위(위치 하나)도 보이도록 최소 한 글자 폭을 칠한다.
                let x1 = x(p.range.end).max(x0 + geom.char_width);
                (x0, x1, severity_color(visuals, p.severity))
            })
            .collect();
        if opts.show_whitespace {
            for (col, ch) in text.chars().enumerate() {
                let mark = match ch {
                    ' ' => Some(&dot),
                    '\t' => Some(&arrow),
                    _ if is_hidden_space(ch) => None,
                    _ => continue,
                };
                // 조합 중인 글자는 커서 자리의 글자 앞에 끼어든다.
                let col = match preedit {
                    Some((at, pre)) if at == col => col + pre.chars().count(),
                    _ => shown(col),
                };
                let x = galley.pos_from_cursor(CCursor::new(col)).min.x;
                let Some(mark) = mark else {
                    let advance = galley
                        .rows
                        .first()
                        .and_then(|row| row.glyphs.get(col))
                        .map_or(0.0, |glyph| glyph.advance_width);
                    // 폭이 없는 글자는 양옆 글자를 덮지 않게 그 사이에 가는 막대로 보인다. 줄 맨 앞에서는
                    // 본문 밖으로 나가 잘리지 않게 안쪽에 둔다.
                    let width = advance.max(2.0);
                    let left = (x - (width - advance) / 2.0).max(0.0);
                    let cell = Rect::from_min_size(
                        Pos2::new(geom.text_x() + left, y),
                        Vec2::new(width, geom.row_height),
                    );
                    text_painter.rect_stroke(
                        cell.shrink2(Vec2::new(0.0, 2.0)),
                        0.0,
                        Stroke::new(1.0, visuals.warn_fg_color),
                        egui::StrokeKind::Inside,
                    );
                    continue;
                };
                // 글꼴에 따라 기호의 폭이 달라 한 칸의 가운데에 둔다.
                let left = geom.text_x() + x + (geom.char_width - mark.size().x) / 2.0;
                if left > screen_view.max.x {
                    break;
                }
                text_painter.galley(Pos2::new(left, y), mark.clone(), visuals.text_color());
            }
        }
        text_painter.galley(Pos2::new(geom.text_x(), y), galley, visuals.text_color());
        for (at, hint) in hint_spots {
            text_painter.galley(at, hint, visuals.weak_text_color());
        }
        if geom.folded.is_folded(line) {
            text_painter.text(
                Pos2::new(geom.text_x() + tail + geom.char_width, y),
                Align2::LEFT_TOP,
                "⋯",
                geom.font_id.clone(),
                visuals.weak_text_color(),
            );
            tail += geom.char_width * 3.0;
        }
        if let Some((_, note)) = opts.line_note.filter(|(at, _)| *at == line) {
            text_painter.text(
                Pos2::new(geom.text_x() + tail + geom.char_width * 3.0, y),
                Align2::LEFT_TOP,
                note,
                geom.font_id.clone(),
                visuals.weak_text_color(),
            );
        }
        for (x0, x1, color) in squiggles {
            squiggle(
                &text_painter,
                geom.text_x() + x0,
                geom.text_x() + x1,
                y + geom.row_height - 2.0,
                color,
            );
        }
    }

    // 줄 번호(가로 스크롤과 무관하게 왼쪽에 고정)
    let gutter = Rect::from_min_size(
        screen_view.min,
        Vec2::new(geom.gutter, screen_view.height()),
    );
    painter.rect_filled(gutter, 0.0, visuals.panel_fill);
    let fold_ends = state
        .fold_ends
        .as_ref()
        .map_or(&[][..], |(_, ends)| ends.as_slice());
    for &line in lines {
        // 접을 곳: 접혔으면 늘 ▶, 펼쳐 있으면 거터에 마우스가 있을 때만 ▼.
        if fold_ends.get(line).copied().flatten().is_some() {
            let folded = geom.folded.is_folded(line);
            if folded || hover_gutter {
                painter.text(
                    Pos2::new(
                        gutter.max.x - CHANGE_BAR - geom.fold / 2.0,
                        geom.line_y(line) + geom.row_height / 2.0,
                    ),
                    Align2::CENTER_CENTER,
                    if folded { "▶" } else { "▼" },
                    FontId::new(geom.font_id.size * 0.6, geom.font_id.family.clone()),
                    visuals.weak_text_color(),
                );
            }
        }
        if let Ok(i) = opts
            .line_changes
            .binary_search_by_key(&line, |(changed, _)| *changed)
        {
            let y = geom.line_y(line);
            let (color, rect) = match opts.line_changes[i].1 {
                LineChange::Added => (
                    Color32::from_rgb(70, 170, 90),
                    Rect::from_min_max(
                        Pos2::new(gutter.max.x - CHANGE_BAR, y),
                        Pos2::new(gutter.max.x, y + geom.row_height),
                    ),
                ),
                LineChange::Modified => (
                    Color32::from_rgb(70, 130, 210),
                    Rect::from_min_max(
                        Pos2::new(gutter.max.x - CHANGE_BAR, y),
                        Pos2::new(gutter.max.x, y + geom.row_height),
                    ),
                ),
                // 지운 자리는 줄 경계에 짧은 막대로 보인다.
                LineChange::DeletedAbove => (
                    Color32::from_rgb(210, 80, 80),
                    Rect::from_min_max(
                        Pos2::new(gutter.max.x - CHANGE_BAR * 2.0, y - 1.5),
                        Pos2::new(gutter.max.x, y + 1.5),
                    ),
                ),
            };
            painter.rect_filled(rect, 0.0, color);
        }
        if opts.bookmarks.binary_search(&line).is_ok() {
            let y = geom.line_y(line);
            painter.rect_filled(
                Rect::from_min_max(
                    Pos2::new(gutter.min.x, y + 1.0),
                    Pos2::new(gutter.min.x + CHANGE_BAR, y + geom.row_height - 1.0),
                ),
                1.0,
                crate::theme::info(visuals),
            );
        }
        let center = Pos2::new(
            gutter.min.x + geom.mark / 2.0,
            geom.line_y(line) + geom.row_height / 2.0,
        );
        let radius = geom.row_height * 0.3;
        if opts.run_lines.binary_search(&line).is_ok() {
            let r = radius * 1.2;
            painter.add(egui::Shape::convex_polygon(
                vec![
                    center + Vec2::new(-r * 0.7, -r),
                    center + Vec2::new(r, 0.0),
                    center + Vec2::new(-r * 0.7, r),
                ],
                RUN_GREEN,
                Stroke::NONE,
            ));
        }
        if let Ok(i) = opts
            .breakpoints
            .binary_search_by_key(&line, |(marked, _)| *marked)
        {
            match opts.breakpoints[i].1 {
                BreakpointMark::Set => {
                    painter.circle_filled(center, radius, BREAKPOINT_RED);
                }
                BreakpointMark::Conditional => {
                    painter.circle_filled(center, radius, BREAKPOINT_RED);
                    // 조건이 있다는 표시: 가운데 흰 가로줄 두 개(=)
                    for dy in [-radius * 0.3, radius * 0.3] {
                        painter.hline(
                            (center.x - radius * 0.5)..=(center.x + radius * 0.5),
                            center.y + dy,
                            Stroke::new(1.5, Color32::WHITE),
                        );
                    }
                }
                BreakpointMark::Unverified => {
                    painter.circle_stroke(
                        center,
                        radius,
                        Stroke::new(1.5, visuals.weak_text_color()),
                    );
                }
            }
        }
        if opts.debug_line == Some(line) {
            let r = radius * 1.1;
            painter.add(egui::Shape::convex_polygon(
                vec![
                    center + Vec2::new(-r * 0.8, -r),
                    center + Vec2::new(r, 0.0),
                    center + Vec2::new(-r * 0.8, r),
                ],
                Color32::from_rgb(240, 190, 30),
                Stroke::new(1.0, Color32::from_rgb(150, 110, 0)),
            ));
        }
        let color = if line == cursor_line {
            visuals.strong_text_color()
        } else {
            visuals.weak_text_color()
        };
        painter.text(
            Pos2::new(gutter.max.x - geom.fold - GUTTER_PAD, geom.line_y(line)),
            Align2::RIGHT_TOP,
            (line + 1).to_string(),
            geom.font_id.clone(),
            color,
        );
    }

    if focused {
        let cursor = cursor_rect(ui, buffer, state, geom, opts.inlay_hints);
        text_painter.rect_filled(cursor, 0.0, visuals.text_cursor.stroke.color);
        for sel in buffer.extra_selections() {
            let caret = caret_rect(ui, buffer, sel.head, None, geom, opts.inlay_hints);
            text_painter.rect_filled(caret, 0.0, visuals.text_cursor.stroke.color);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hint(pos: usize, label: &str) -> InlayHint {
        InlayHint {
            pos,
            label: label.into(),
        }
    }

    #[test]
    fn 인레이_힌트는_줄_내용을_따라가고_고친_줄에서는_사라진다() {
        let buffer = Buffer::new("a\nb\na\n");
        let hints = InlayHints::new(
            &buffer,
            vec![hint(5, ": 셋"), hint(1, ": 하나"), hint(99, "x")],
        );
        let labels = |found: &[(usize, String)]| {
            found
                .iter()
                .map(|(c, l)| (*c, l.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(labels(hints.on_line(0, "a")), [(1, ": 하나".to_owned())]);
        assert_eq!(labels(hints.on_line(2, "a")), [(1, ": 셋".to_owned())]);
        // 위에 줄이 하나 생겨 밀려도 가장 가까웠던 줄의 것을 보인다.
        assert_eq!(labels(hints.on_line(3, "a")), [(1, ": 셋".to_owned())]);
        assert!(hints.on_line(1, "b").is_empty());
        assert!(hints.on_line(0, "ab").is_empty(), "고친 줄");
    }

    #[test]
    fn 인레이_힌트는_글자_앞에_자리만_비워_글자_번호를_지킨다() {
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            let font_id = egui::TextStyle::Monospace.resolve(ui.style());
            let char_width = ui.fonts_mut(|f| f.glyph_width(&font_id, ' '));
            let geom = Geometry {
                origin: Pos2::ZERO,
                gutter: 0.0,
                mark: 0.0,
                row_height: 16.0,
                char_width,
                font_id,
                tab_size: 4,
                fold: 0.0,
                folded: Folded::default(),
            };
            let x = |g: &Galley, col: usize| g.pos_from_cursor(CCursor::new(col)).min.x;
            let text = "\tab = 1;";
            let plain = layout_line(ui, text, &[], None, &[], &geom);
            let gaps = [(1, 30.0), (6, 12.0)];
            let spaced = layout_line(ui, text, &[], None, &gaps, &geom);
            assert_eq!(spaced.text(), plain.text(), "글자는 그대로");
            // 탭 뒤 열(1)부터 비운 폭만큼 밀린다.
            assert_eq!(x(&spaced, 1), x(&plain, 1) + 30.0);
            assert_eq!(x(&spaced, 5), x(&plain, 5) + 30.0);
            assert_eq!(x(&spaced, 6), x(&plain, 6) + 42.0);
            // 밀린 자리를 누르면 같은 글자를 고른다.
            let at = |g: &Galley, x: f32| g.cursor_from_pos(Vec2::new(x, 8.0)).index.0;
            assert_eq!(at(&spaced, x(&spaced, 6) + 1.0), 6);
            assert_eq!(at(&spaced, x(&spaced, 3) + 1.0), 3);
        });
        // 글꼴 그림을 올리지 않고 버린다.
        output.textures_delta.clear();
    }
}
