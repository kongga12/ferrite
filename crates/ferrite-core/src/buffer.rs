//! 편집 버퍼: 로프(ropey) 텍스트, 선택 영역, 실행 취소/다시 실행, 구문 분석기용 변경 기록.
//!
//! 모든 위치는 문자(char) 인덱스다. 줄바꿈은 `\n`만 쓴다(`text_file`이 읽을 때 정규화한다).

use std::collections::HashSet;
use std::ops::Range;
use std::time::{Duration, Instant};

use ropey::Rope;

/// 연속 입력을 하나의 실행 취소 단위로 묶는 최대 간격.
const MERGE_WINDOW: Duration = Duration::from_millis(1000);

/// 들여쓰기 감지 시 살펴볼 최대 줄 수.
const INDENT_SAMPLE_LINES: usize = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Selection {
    pub anchor: usize,
    pub head: usize,
}

impl Selection {
    pub fn caret(pos: usize) -> Self {
        Self {
            anchor: pos,
            head: pos,
        }
    }

    pub fn range(self) -> Range<usize> {
        self.anchor.min(self.head)..self.anchor.max(self.head)
    }

    pub fn is_empty(self) -> bool {
        self.anchor == self.head
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Indent {
    Tabs,
    Spaces(u8),
}

impl Indent {
    pub fn unit(self) -> String {
        match self {
            Indent::Tabs => "\t".into(),
            Indent::Spaces(n) => " ".repeat(n as usize),
        }
    }
}

/// tree-sitter `InputEdit`로 그대로 옮길 수 있는 변경 정보. 점(point)은 (행, 행 안의 바이트 열)이다.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyntaxEdit {
    pub start_byte: usize,
    pub old_end_byte: usize,
    pub new_end_byte: usize,
    pub start_point: (usize, usize),
    pub old_end_point: (usize, usize),
    pub new_end_point: (usize, usize),
}

#[derive(Debug, Clone)]
struct Change {
    start: usize,
    removed: String,
    inserted: String,
    /// 지운 글 안에 있던 북마크·접은 줄의 자리(`start` 기준). 되돌릴 때 제자리에 다시 둔다.
    marks: Vec<usize>,
    folds: Vec<usize>,
}

/// 되돌려 다시 넣은 글(`change.removed`) 안에 있던 자리를 되살린다. 지울 때 한곳으로 모인 것이 지금은 그 글의
/// 끝(지우기만 했을 때)이나 처음(다른 글로 바꿨을 때)에 있다.
fn restore_anchors(anchors: &mut [usize], change: &Change, offsets: &[usize]) {
    let from = match change.inserted.is_empty() {
        true => change.start + change.removed.chars().count(),
        false => change.start,
    };
    for offset in offsets {
        if let Some(anchor) = anchors.iter_mut().find(|a| **a == from) {
            *anchor = change.start + offset;
        }
    }
}

#[derive(Debug, Clone)]
struct Transaction {
    changes: Vec<Change>,
    before: Selection,
    after: Selection,
    revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditKind {
    /// 한 글자 입력. 연속되면 하나로 묶는다.
    Insert,
    /// 한 글자 삭제. 연속되면 하나로 묶는다.
    Delete,
    Other,
}

pub struct Buffer {
    rope: Rope,
    selection: Selection,
    /// 주 커서 말고 더 둔 커서들(겹치지 않음). 여러 커서를 다루는 명령([`Buffer::each`])만 남기고,
    /// 다른 이동·편집은 비운다.
    extra: Vec<Selection>,
    /// [`Buffer::each`]가 도는 동안 모든 커서의 자리. 다른 커서의 편집을 따라 옮긴다.
    track: Vec<usize>,
    /// 여러 커서가 한 편집이 끝난 되돌리기 목록의 길이(이어 치면 한 단위로 묶는다).
    multi_undo: Option<usize>,
    /// 위·아래 이동 중 유지할 열. 짧은 줄을 지나도 원래 열로 돌아오게 한다.
    preferred_col: Option<usize>,
    undo: Vec<Transaction>,
    redo: Vec<Transaction>,
    next_revision: u64,
    last_edit: Option<(EditKind, Instant)>,
    /// 구문 트리를 쓰는 문서만 변경 기록을 쌓는다(안 쓰면 계속 쌓이기만 하므로).
    track_syntax_edits: bool,
    syntax_edits: Vec<SyntaxEdit>,
    version: u64,
    /// 북마크한 줄의 처음 위치(문자). 편집(되돌리기 포함)마다 내용을 따라 옮긴다.
    marks: Vec<usize>,
    /// 접은 줄의 처음 위치(문자). 북마크처럼 편집을 따라 옮긴다.
    folds: Vec<usize>,
    /// 나눈 에디터의 다른 쪽이 같은 문서를 볼 때 그쪽 커서들(앞·머리 자리를 짝으로, 주 커서 먼저). 북마크처럼
    /// 편집을 따라 옮긴다.
    parked: Vec<usize>,
    parked_col: Option<usize>,
    /// 선택을 넓힐 때마다의 (버퍼 판, 넓히기 전, 넓힌 뒤). 넓힌 뒤가 지금 선택과 같을 때만 되돌린다.
    grown: Vec<(u64, Vec<Selection>, Vec<Selection>)>,
}

/// 보통 빈칸처럼 보이거나 아예 보이지 않지만 컴파일러는 다른 글자로 읽는 것. 웹이나 문서에서 붙여 넣은 코드에
/// 섞인다: 줄바꿈 없는 빈칸(U+00A0), 전각 빈칸(U+3000), 폭 없는 빈칸(U+200B) 등.
pub fn is_hidden_space(ch: char) -> bool {
    (ch.is_whitespace() && !ch.is_ascii()) || matches!(ch, '\u{200b}' | '\u{2060}' | '\u{feff}')
}

impl Buffer {
    pub fn new(text: &str) -> Self {
        Self {
            rope: Rope::from_str(text),
            selection: Selection::default(),
            extra: Vec::new(),
            track: Vec::new(),
            multi_undo: None,
            preferred_col: None,
            undo: Vec::new(),
            redo: Vec::new(),
            next_revision: 1,
            last_edit: None,
            track_syntax_edits: false,
            syntax_edits: Vec::new(),
            version: 0,
            marks: Vec::new(),
            folds: Vec::new(),
            parked: Vec::new(),
            parked_col: None,
            grown: Vec::new(),
        }
    }

    /// 디스크에서 다시 읽어 만든 이 버퍼가 `old`를 잇게 한다. 판은 되돌아가지 않고 늘며(판으로 묶어 둔 접을
    /// 곳·힌트 등이 옛 내용 것으로 남지 않게), 북마크·접은 줄은 줄 번호로 옮긴다(넘친 줄은 버린다).
    pub fn continue_from(&mut self, old: &Buffer) {
        self.version = old.version + 1;
        self.set_marked_lines(&old.marked_lines());
        self.set_folded_lines(&old.folded_lines());
    }

    /// 접은 줄(0부터, 차례대로, 겹침 없이).
    pub fn folded_lines(&self) -> Vec<usize> {
        self.anchor_lines(&self.folds)
    }

    /// 접은 줄을 이 줄들로 바꾼다. 문서 밖의 줄은 버린다.
    pub fn set_folded_lines(&mut self, lines: &[usize]) {
        self.folds = self.anchors(lines);
    }

    fn anchor_lines(&self, anchors: &[usize]) -> Vec<usize> {
        let mut lines: Vec<usize> = anchors
            .iter()
            .map(|&pos| self.rope.char_to_line(pos.min(self.len_chars())))
            .collect();
        lines.sort_unstable();
        lines.dedup();
        lines
    }

    fn anchors(&self, lines: &[usize]) -> Vec<usize> {
        lines
            .iter()
            .filter(|&&line| line < self.line_count())
            .map(|&line| self.line_start(line))
            .collect()
    }

    /// 북마크한 줄(0부터, 차례대로, 겹침 없이).
    pub fn marked_lines(&self) -> Vec<usize> {
        self.anchor_lines(&self.marks)
    }

    /// 북마크를 이 줄들로 바꾼다. 문서 밖의 줄은 버린다.
    pub fn set_marked_lines(&mut self, lines: &[usize]) {
        self.marks = self.anchors(lines);
    }

    /// 그 줄의 북마크를 켜고 끈다. 켰으면 true.
    pub fn toggle_mark(&mut self, line: usize) -> bool {
        let mut lines = self.marked_lines();
        let on = match lines.binary_search(&line) {
            Ok(i) => {
                lines.remove(i);
                false
            }
            Err(i) => {
                lines.insert(i, line);
                true
            }
        };
        self.set_marked_lines(&lines);
        on
    }

    /// `line` 다음(또는 앞)의 북마크한 줄. 끝에 닿으면 반대쪽 끝에서 이어 찾는다.
    pub fn next_mark(&self, line: usize, forward: bool) -> Option<usize> {
        let lines = self.marked_lines();
        if forward {
            lines.iter().find(|&&l| l > line).or(lines.first()).copied()
        } else {
            lines
                .iter()
                .rev()
                .find(|&&l| l < line)
                .or(lines.last())
                .copied()
        }
    }

    pub fn rope(&self) -> &Rope {
        &self.rope
    }

    pub fn text(&self) -> String {
        self.rope.to_string()
    }

    pub fn selection(&self) -> Selection {
        self.selection
    }

    /// 내용이 바뀔 때마다 증가한다. 화면·구문 캐시 무효화용.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// 현재 내용 상태의 식별자. 저장 시점의 값과 비교해 미저장 여부를 판단한다.
    /// 실행 취소로 저장 시점 상태에 돌아오면 같은 값이 된다.
    pub fn revision(&self) -> u64 {
        self.undo.last().map_or(0, |t| t.revision)
    }

    pub fn set_track_syntax_edits(&mut self, track: bool) {
        self.track_syntax_edits = track;
        self.syntax_edits.clear();
    }

    /// 마지막 호출 이후의 변경 목록을 꺼낸다(구문 트리의 증분 갱신용).
    pub fn take_syntax_edits(&mut self) -> Vec<SyntaxEdit> {
        std::mem::take(&mut self.syntax_edits)
    }

    pub fn len_chars(&self) -> usize {
        self.rope.len_chars()
    }

    pub fn line_count(&self) -> usize {
        self.rope.len_lines()
    }

    /// 줄바꿈을 뺀 줄 길이(문자 수).
    pub fn line_len(&self, line: usize) -> usize {
        let slice = self.rope.line(line);
        let len = slice.len_chars();
        if len > 0 && slice.char(len - 1) == '\n' {
            len - 1
        } else {
            len
        }
    }

    pub fn line_start(&self, line: usize) -> usize {
        self.rope.line_to_char(line)
    }

    /// 줄바꿈을 뺀 줄 내용.
    pub fn line_text(&self, line: usize) -> String {
        let start = self.line_start(line);
        self.rope
            .slice(start..start + self.line_len(line))
            .to_string()
    }

    pub fn pos_to_line_col(&self, pos: usize) -> (usize, usize) {
        let line = self.rope.char_to_line(pos);
        (line, pos - self.line_start(line))
    }

    /// 범위를 벗어난 줄·열은 가장 가까운 위치로 맞춘다.
    pub fn line_col_to_pos(&self, line: usize, col: usize) -> usize {
        let line = line.min(self.line_count() - 1);
        self.line_start(line) + col.min(self.line_len(line))
    }

    /// 커서 바로 뒤(없으면 바로 앞)의 괄호와 그 짝의 문자 위치. 선택 중이면 없다. 짝은 같은 종류의
    /// 괄호만 세어 찾고, 앞뒤로 `MAX_BRACKET_SCAN` 글자까지만 본다.
    // ponytail: 문자열·주석 안의 괄호도 센다. 틀리게 짝짓는 일이 잦으면 강조 분류로 건너뛴다.
    pub fn bracket_pair(&self, pairs: &[(char, char)]) -> Option<(usize, usize)> {
        if !self.selection.is_empty() {
            return None;
        }
        self.pair_beside(self.selection.head, pairs)
    }

    fn pair_beside(&self, head: usize, pairs: &[(char, char)]) -> Option<(usize, usize)> {
        let at = |pos: usize| (pos < self.rope.len_chars()).then(|| self.rope.char(pos));
        [Some(head), head.checked_sub(1)]
            .into_iter()
            .flatten()
            .find_map(|pos| {
                let c = at(pos)?;
                let &(open, close) = pairs.iter().find(|(o, cl)| c == *o || c == *cl)?;
                self.bracket_match(pos, open, close, c == open)
                    .map(|m| (pos, m))
            })
    }

    /// `range`를 감싸는 가장 안쪽 괄호 짝의 문자 위치.
    pub(crate) fn enclosing_pair(
        &self,
        range: &Range<usize>,
        open: char,
        close: char,
    ) -> Option<(usize, usize)> {
        let mut from = range.start;
        while let Some(start) = self.bracket_match(from, open, close, false) {
            from = start;
            if let Some(end) = self.bracket_match(start, open, close, true)
                && end >= range.end
            {
                return Some((start, end));
            }
        }
        None
    }

    /// 커서마다 옆 괄호의 짝 앞으로 옮긴다. 옆에 없으면 감싸는 가장 안쪽 여는 괄호로 간다(한 번 더 부르면 그 짝으로).
    /// 옮긴 커서가 없으면 false.
    pub fn jump_to_bracket(&mut self, pairs: &[(char, char)]) -> bool {
        let before: Vec<Selection> = self.selections().collect();
        let mut after = before.iter().map(|s| {
            let beside = self.pair_beside(s.head, pairs).map(|(_, to)| to);
            let to = beside.or_else(|| {
                let around = |&(o, c)| self.enclosing_pair(&(s.head..s.head), o, c);
                pairs.iter().filter_map(around).map(|(open, _)| open).max()
            });
            to.map_or(*s, |to| Selection {
                anchor: to,
                head: to,
            })
        });
        let primary = after.next().unwrap_or_default();
        let extra: Vec<Selection> = after.collect();
        if primary == before[0] && extra == before[1..] {
            return false;
        }
        self.selection = primary;
        self.extra = extra;
        self.merge_cursors();
        self.preferred_col = None;
        self.last_edit = None;
        true
    }

    pub(crate) fn bracket_match(
        &self,
        pos: usize,
        open: char,
        close: char,
        forward: bool,
    ) -> Option<usize> {
        let mut depth = 0usize;
        if forward {
            let chars = self.rope.chars_at(pos + 1).take(MAX_BRACKET_SCAN);
            for (i, c) in chars.enumerate() {
                if c == open {
                    depth += 1;
                } else if c == close {
                    if depth == 0 {
                        return Some(pos + 1 + i);
                    }
                    depth -= 1;
                }
            }
        } else {
            let mut chars = self.rope.chars_at(pos);
            for i in 1..=MAX_BRACKET_SCAN.min(pos) {
                let c = chars.prev()?;
                if c == close {
                    depth += 1;
                } else if c == open {
                    if depth == 0 {
                        return Some(pos - i);
                    }
                    depth -= 1;
                }
            }
        }
        None
    }

    /// 고른 글. 커서가 여럿이면 고른 곳마다의 글을 문서 순서대로 줄로 나눠 잇는다.
    pub fn selected_text(&self) -> String {
        if self.extra.is_empty() {
            return self.rope.slice(self.selection.range()).to_string();
        }
        let mut all: Vec<Range<usize>> = self.selections().map(Selection::range).collect();
        all.sort_by_key(|r| r.start);
        let texts: Vec<String> = all
            .into_iter()
            .filter(|r| !r.is_empty())
            .map(|r| self.rope.slice(r).to_string())
            .collect();
        texts.join("\n")
    }

    // ---------------------------------------------------------------- 여러 커서

    /// 주 커서와 더 둔 커서 모두(주 커서가 먼저).
    pub fn selections(&self) -> impl Iterator<Item = Selection> + '_ {
        std::iter::once(self.selection).chain(self.extra.iter().copied())
    }

    /// 고른 곳의 수, 주 커서가 고른 줄 수(줄 다루기 명령이 보는 줄), 고른 글자 수(줄바꿈은 빼고).
    pub fn picked(&self) -> (usize, usize, usize) {
        let picked = self.selections().filter(|s| !s.is_empty());
        let (places, chars) = picked.fold((0, 0), |(places, chars), s| {
            let r = s.range();
            let breaks = self.rope.char_to_line(r.end) - self.rope.char_to_line(r.start);
            (places + 1, chars + r.len() - breaks)
        });
        (places, self.selected_lines().len(), chars)
    }

    /// 주 커서 말고 더 둔 커서들.
    pub fn extra_selections(&self) -> &[Selection] {
        &self.extra
    }

    /// 커서를 주 커서 하나로 줄인다.
    pub fn clear_extra(&mut self) {
        self.extra.clear();
    }

    /// 커서들을 다른 쪽(나눈 에디터에서 같은 문서를 보는 쪽)의 것과 맞바꾼다. 처음이면 다른 쪽도 지금 커서에서
    /// 시작한다. 두 번 부르면 제자리다(편집·되돌리기 묶음은 건드리지 않는다).
    pub fn swap_parked(&mut self) {
        let len = self.len_chars();
        let mine: Vec<usize> = self.selections().flat_map(|s| [s.anchor, s.head]).collect();
        let theirs = match self.parked.is_empty() {
            true => mine.clone(),
            false => std::mem::take(&mut self.parked),
        };
        self.parked = mine;
        let mut selections = theirs
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[anchor, head]| Selection {
                anchor: anchor.min(len),
                head: head.min(len),
            });
        self.selection = selections.next().unwrap_or_default();
        self.extra = selections.collect();
        std::mem::swap(&mut self.preferred_col, &mut self.parked_col);
    }

    /// 그 자리에 커서를 더하고 주 커서로 삼는다. 이미 그 자리에 커서(고른 글 없음)가 있으면 뺀다(하나뿐이면 둔다).
    pub fn toggle_cursor(&mut self, pos: usize) {
        let caret = Selection::caret(pos.min(self.len_chars()));
        if let Some(i) = self.extra.iter().position(|s| *s == caret) {
            self.extra.remove(i);
        } else if self.selection == caret {
            if let Some(other) = self.extra.pop() {
                self.selection = other;
            }
        } else {
            self.extra.push(self.selection);
            self.selection = caret;
            self.merge_cursors();
        }
        self.preferred_col = None;
        self.last_edit = None;
    }

    /// 가장 아래(`down`)나 위 커서의 다음 줄 같은 열에 커서를 더해 주 커서로 삼는다. 줄이 없으면 false.
    pub fn add_cursor_vertical(&mut self, down: bool) -> bool {
        let edge = self
            .selections()
            .map(|s| self.pos_to_line_col(s.head))
            .max_by_key(|&(line, _)| {
                if down {
                    line as isize
                } else {
                    -(line as isize)
                }
            });
        let Some((line, col)) = edge else {
            return false;
        };
        let next = if down {
            Some(line + 1).filter(|&l| l < self.line_count())
        } else {
            line.checked_sub(1)
        };
        let Some(next) = next else {
            return false;
        };
        let pos = self.line_col_to_pos(next, col);
        self.extra.push(self.selection);
        self.selection = Selection::caret(pos);
        self.merge_cursors();
        self.preferred_col = None;
        self.last_edit = None;
        true
    }

    /// 고른 글과 같은 다음 곳을 골라 커서를 더한다(끝에 닿으면 처음부터, 대소문자 구분). 고른 글이 없으면
    /// 커서의 단어를 고른다. 더 없으면 false.
    pub fn add_next_occurrence(&mut self) -> bool {
        if self.selection.is_empty() {
            let head = self.selection.head;
            // 단어 바로 뒤의 커서는 그 앞 단어로 본다.
            let on_word = |pos: usize| self.rope.get_char(pos).is_some_and(|c| char_class(c) == 1);
            let at = if !on_word(head) && head > 0 && on_word(head - 1) {
                head - 1
            } else {
                head
            };
            let extra = std::mem::take(&mut self.extra);
            self.select_word_at(at);
            self.extra = extra;
            self.merge_cursors();
            return !self.selection.is_empty();
        }
        let range = self.selection.range();
        let needle = self.rope.slice(range.clone()).to_string();
        let text = self.text();
        let taken: Vec<usize> = self.selections().map(|s| s.range().start).collect();
        let from = self.rope.char_to_byte(range.end);
        let found = text[from..]
            .match_indices(&needle)
            .map(|(i, _)| from + i)
            .chain(text[..from].match_indices(&needle).map(|(i, _)| i))
            .map(|byte| self.rope.byte_to_char(byte))
            .find(|start| !taken.contains(start));
        let Some(start) = found else {
            return false;
        };
        self.extra.push(self.selection);
        self.selection = Selection {
            anchor: start,
            head: start + needle.chars().count(),
        };
        self.merge_cursors();
        self.preferred_col = None;
        self.last_edit = None;
        true
    }

    /// 커서마다 고른 곳을 `f`가 준 범위로 넓힌다. 넓어진 것이 없으면 false.
    pub fn grow_selections(&mut self, f: impl Fn(&Self, Range<usize>) -> Range<usize>) -> bool {
        let before: Vec<Selection> = self.selections().collect();
        let mut wider = before.iter().map(|s| {
            let range = f(self, s.range());
            Selection {
                anchor: range.start,
                head: range.end,
            }
        });
        let primary = wider.next().unwrap_or_default();
        let extra = wider.collect();
        self.selection = primary;
        self.extra = extra;
        self.merge_cursors();
        let after: Vec<Selection> = self.selections().collect();
        let ranges = |all: &[Selection]| all.iter().map(|s| s.range()).collect::<Vec<_>>();
        if ranges(&after) == ranges(&before) {
            self.selection = before[0];
            self.extra = before[1..].to_vec();
            return false;
        }
        if !self.just_grown(&before) {
            // 더는 되돌릴 수 없는 단계라 쌓아 두지 않는다.
            self.grown.clear();
        }
        self.grown.push((self.version, before, after));
        self.preferred_col = None;
        self.last_edit = None;
        true
    }

    /// 넓힌 선택을 한 단계 되돌린다. 넓힌 뒤 커서를 옮겼거나 고쳤으면 false.
    pub fn shrink_selections(&mut self) -> bool {
        let now: Vec<Selection> = self.selections().collect();
        if !self.just_grown(&now) {
            return false;
        }
        let Some((_, before, _)) = self.grown.pop() else {
            return false;
        };
        self.selection = before[0];
        self.extra = before[1..].to_vec();
        self.preferred_col = None;
        self.last_edit = None;
        true
    }

    fn just_grown(&self, now: &[Selection]) -> bool {
        self.grown
            .last()
            .is_some_and(|(version, _, after)| *version == self.version && after == now)
    }

    /// 겹치거나 맞닿은(하나가 빈 선택이면) 커서를 합친다. 합친 것에 주 커서가 들었으면 주 커서가 된다.
    fn merge_cursors(&mut self) {
        if self.extra.is_empty() {
            return;
        }
        let mut all: Vec<(Selection, bool)> = std::iter::once((self.selection, true))
            .chain(self.extra.drain(..).map(|s| (s, false)))
            .collect();
        all.sort_by_key(|(s, _)| (s.range().start, s.range().end));
        let mut merged: Vec<(Selection, bool)> = Vec::new();
        for (sel, primary) in all {
            let touches = |last: Selection| {
                let (a, b) = (last.range(), sel.range());
                b.start < a.end || (b.start == a.end && (a.is_empty() || b.is_empty()))
            };
            match merged.last_mut() {
                Some((last, flag)) if touches(*last) => {
                    let (start, end) = (last.range().start, last.range().end.max(sel.range().end));
                    let kept = if primary { sel } else { *last };
                    *last = if kept.head < kept.anchor {
                        Selection {
                            anchor: end,
                            head: start,
                        }
                    } else {
                        Selection {
                            anchor: start,
                            head: end,
                        }
                    };
                    *flag |= primary;
                }
                _ => merged.push((sel, primary)),
            }
        }
        for (sel, primary) in merged {
            if primary {
                self.selection = sel;
            } else {
                self.extra.push(sel);
            }
        }
    }

    /// 커서마다 한 번씩 `f`(커서 하나를 다루는 명령과 문서 순서의 번호)를 돌린다. 아래 커서부터 돌려 위
    /// 커서의 자리가 바뀌지 않게 하고, 먼저 끝난 커서의 자리는 위쪽 편집을 따라 옮긴다. 편집은 한 번에
    /// 되돌리고, 이어 치면 커서 하나처럼 묶는다.
    fn each(&mut self, mut f: impl FnMut(&mut Self, usize)) {
        let undo_before = self.undo.len();
        let prior = self.last_edit;
        let before = self.selection;
        let mut order: Vec<(Selection, bool)> = std::iter::once((self.selection, true))
            .chain(
                std::mem::take(&mut self.extra)
                    .into_iter()
                    .map(|s| (s, false)),
            )
            .collect();
        order.sort_by_key(|(s, _)| std::cmp::Reverse(s.range().start));
        let count = order.len();
        let mut last = None;
        // 끝난 커서와 남은 커서 모두의 자리. 편집마다 `apply_change`가 함께 옮긴다.
        self.track = order.iter().flat_map(|(s, _)| [s.anchor, s.head]).collect();
        for i in 0..count {
            self.selection = Selection {
                anchor: self.track[2 * i],
                head: self.track[2 * i + 1],
            };
            self.preferred_col = None;
            self.last_edit = None;
            f(self, count - 1 - i);
            last = self.last_edit;
            self.track[2 * i] = self.selection.anchor;
            self.track[2 * i + 1] = self.selection.head;
        }
        let track = std::mem::take(&mut self.track);
        for (i, (_, primary)) in order.iter().enumerate() {
            let sel = Selection {
                anchor: track[2 * i],
                head: track[2 * i + 1],
            };
            if *primary {
                self.selection = sel;
            } else {
                self.extra.push(sel);
            }
        }
        self.merge_cursors();
        self.preferred_col = None;
        self.last_edit = last;

        let parts = self.undo.split_off(undo_before);
        let Some(revision) = parts.last().map(|t| t.revision) else {
            return;
        };
        let changes: Vec<Change> = parts.into_iter().flat_map(|t| t.changes).collect();
        let joins = match (prior, last) {
            (Some((a, at)), Some((b, now))) => a == b && now.duration_since(at) <= MERGE_WINDOW,
            _ => false,
        } && self.multi_undo == Some(undo_before);
        match self.undo.last_mut() {
            Some(prev) if joins => {
                prev.changes.extend(changes);
                prev.after = self.selection;
                prev.revision = revision;
            }
            _ => self.undo.push(Transaction {
                changes,
                before,
                after: self.selection,
                revision,
            }),
        }
        self.multi_undo = Some(self.undo.len());
    }

    // ---------------------------------------------------------------- 이동

    pub fn set_selection(&mut self, selection: Selection) {
        let len = self.len_chars();
        self.selection = Selection {
            anchor: selection.anchor.min(len),
            head: selection.head.min(len),
        };
        self.extra.clear();
        self.preferred_col = None;
        self.last_edit = None;
    }

    pub fn move_to(&mut self, pos: usize, extend: bool) {
        let anchor = if extend { self.selection.anchor } else { pos };
        self.set_selection(Selection { anchor, head: pos });
    }

    /// `pos`의 문자가 속한 단어(같은 종류의 문자가 이어진 구간)를 선택한다(더블클릭).
    pub fn select_word_at(&mut self, pos: usize) {
        let same =
            |c: Option<char>, class: u8| c.is_some_and(|c| c != '\n' && char_class(c) == class);
        let Some(class) = self
            .rope
            .get_char(pos)
            .filter(|c| *c != '\n')
            .map(char_class)
        else {
            self.move_to(pos, false);
            return;
        };
        let mut start = pos;
        while start > 0 && same(self.rope.get_char(start - 1), class) {
            start -= 1;
        }
        let mut end = pos + 1;
        while same(self.rope.get_char(end), class) {
            end += 1;
        }
        self.set_selection(Selection {
            anchor: start,
            head: end,
        });
    }

    pub fn select_all(&mut self) {
        self.set_selection(Selection {
            anchor: 0,
            head: self.len_chars(),
        });
    }

    pub fn move_left(&mut self, extend: bool) {
        if !self.extra.is_empty() {
            return self.each(|b, _| b.move_left(extend));
        }
        let sel = self.selection;
        if !extend && !sel.is_empty() {
            self.move_to(sel.range().start, false);
        } else {
            self.move_to(sel.head.saturating_sub(1), extend);
        }
    }

    pub fn move_right(&mut self, extend: bool) {
        if !self.extra.is_empty() {
            return self.each(|b, _| b.move_right(extend));
        }
        let sel = self.selection;
        if !extend && !sel.is_empty() {
            self.move_to(sel.range().end, false);
        } else {
            self.move_to((sel.head + 1).min(self.len_chars()), extend);
        }
    }

    /// `lines`만큼 위(음수)·아래(양수)로 이동한다. 첫 줄 위는 문서 처음, 마지막 줄 아래는 문서 끝이다.
    pub fn move_vertical(&mut self, lines: isize, extend: bool) {
        if !self.extra.is_empty() {
            return self.each(|b, _| b.move_vertical(lines, extend));
        }
        let (line, col) = self.pos_to_line_col(self.selection.head);
        let col = self.preferred_col.unwrap_or(col);
        let target = line as isize + lines;
        let pos = if target < 0 {
            0
        } else if target as usize >= self.line_count() {
            self.len_chars()
        } else {
            self.line_col_to_pos(target as usize, col)
        };
        self.move_to(pos, extend);
        self.preferred_col = Some(col);
    }

    /// 스마트 Home: 첫 비공백 문자로, 이미 거기 있으면 줄 처음으로.
    pub fn move_line_start(&mut self, extend: bool) {
        if !self.extra.is_empty() {
            return self.each(|b, _| b.move_line_start(extend));
        }
        let (line, col) = self.pos_to_line_col(self.selection.head);
        let first = self
            .rope
            .line(line)
            .chars()
            .take(self.line_len(line))
            .take_while(|c| *c == ' ' || *c == '\t')
            .count();
        let col = if col == first { 0 } else { first };
        self.move_to(self.line_start(line) + col, extend);
    }

    pub fn move_line_end(&mut self, extend: bool) {
        if !self.extra.is_empty() {
            return self.each(|b, _| b.move_line_end(extend));
        }
        let line = self.rope.char_to_line(self.selection.head);
        self.move_to(self.line_start(line) + self.line_len(line), extend);
    }

    pub fn move_word(&mut self, forward: bool, extend: bool) {
        if !self.extra.is_empty() {
            return self.each(|b, _| b.move_word(forward, extend));
        }
        let head = self.selection.head;
        let pos = if forward {
            self.word_end_after(head)
        } else {
            self.word_start_before(head)
        };
        self.move_to(pos, extend);
    }

    fn word_end_after(&self, pos: usize) -> usize {
        let mut chars = self.rope.chars_at(pos).peekable();
        let mut pos = pos;
        if chars.peek() == Some(&'\n') {
            return pos + 1;
        }
        while chars.next_if(|c| *c == ' ' || *c == '\t').is_some() {
            pos += 1;
        }
        if let Some(&first) = chars.peek() {
            let class = char_class(first);
            while chars
                .next_if(|c| *c != '\n' && char_class(*c) == class)
                .is_some()
            {
                pos += 1;
            }
        }
        pos
    }

    fn word_start_before(&self, pos: usize) -> usize {
        let mut chars = self.rope.chars_at(pos);
        let mut pos = pos;
        let mut prev = chars.prev();
        if prev == Some('\n') {
            return pos - 1;
        }
        while matches!(prev, Some(' ' | '\t')) {
            pos -= 1;
            prev = chars.prev();
        }
        if let Some(first) = prev.filter(|c| *c != '\n') {
            let class = char_class(first);
            while prev.is_some_and(|c| c != '\n' && char_class(c) == class) {
                pos -= 1;
                prev = chars.prev();
            }
        }
        pos
    }

    // ---------------------------------------------------------------- 편집

    /// 선택 영역을 `text`로 바꾼다(타이핑, 붙여넣기). 커서가 여럿이고 줄 수가 커서 수와 같으면(여러 커서로
    /// 복사한 것 등) 문서 순서대로 한 줄씩 나눠 넣는다.
    pub fn insert(&mut self, text: &str, now: Instant) {
        if !self.extra.is_empty() {
            // 줄째 복사한 글의 끝 줄바꿈은 줄 수에 넣지 않는다.
            let parts: Vec<&str> = text
                .strip_suffix('\n')
                .unwrap_or(text)
                .split('\n')
                .collect();
            let split = parts.len() == self.extra.len() + 1;
            return self.each(|b, i| b.insert(if split { parts[i] } else { text }, now));
        }
        let range = self.selection.range();
        let typed_char = range.is_empty() && text.chars().count() == 1 && text != "\n";
        let kind = if typed_char {
            EditKind::Insert
        } else {
            EditKind::Other
        };
        let caret = Selection::caret(range.start + text.chars().count());
        self.transact(vec![(range, text.to_owned())], caret, kind, now);
    }

    /// 줄바꿈과 함께 현재 줄의 들여쓰기(커서 앞부분까지)를 이어 쓴다.
    pub fn newline(&mut self, now: Instant) {
        if !self.extra.is_empty() {
            return self.each(|b, _| b.newline(now));
        }
        let (line, col) = self.pos_to_line_col(self.selection.range().start);
        let indent: String = self
            .rope
            .line(line)
            .chars()
            .take(col)
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        self.insert(&format!("\n{indent}"), now);
    }

    pub fn backspace(&mut self, now: Instant) {
        if !self.extra.is_empty() {
            return self.each(|b, _| b.backspace(now));
        }
        let sel = self.selection;
        if !sel.is_empty() {
            self.delete_selection(now);
        } else if sel.head > 0 {
            let caret = Selection::caret(sel.head - 1);
            self.transact(
                vec![(sel.head - 1..sel.head, String::new())],
                caret,
                EditKind::Delete,
                now,
            );
        }
    }

    pub fn delete_forward(&mut self, now: Instant) {
        if !self.extra.is_empty() {
            return self.each(|b, _| b.delete_forward(now));
        }
        let sel = self.selection;
        if !sel.is_empty() {
            self.delete_selection(now);
        } else if sel.head < self.len_chars() {
            self.transact(
                vec![(sel.head..sel.head + 1, String::new())],
                sel,
                EditKind::Delete,
                now,
            );
        }
    }

    pub fn delete_word_back(&mut self, now: Instant) {
        if !self.extra.is_empty() {
            // 지울 곳을 먼저 모두 고르고 겹친 것을 합친다(한 단어 안의 두 커서가 앞 단어까지 지우지 않게).
            let (before, undo_len) = (self.selection, self.undo.len());
            let word = |b: &Self, s: Selection| match s.is_empty() {
                true => Selection {
                    anchor: s.head,
                    head: b.word_start_before(s.head),
                },
                false => s,
            };
            self.selection = word(self, self.selection);
            self.extra = self.extra.iter().map(|s| word(self, *s)).collect();
            self.merge_cursors();
            self.each(|b, _| {
                if !b.selection.is_empty() {
                    b.delete_selection(now);
                }
            });
            if self.undo.len() > undo_len
                && let Some(tx) = self.undo.last_mut()
            {
                tx.before = before;
            }
            return;
        }
        let sel = self.selection;
        if !sel.is_empty() {
            self.delete_selection(now);
            return;
        }
        let start = self.word_start_before(sel.head);
        if start < sel.head {
            let caret = Selection::caret(start);
            self.transact(
                vec![(start..sel.head, String::new())],
                caret,
                EditKind::Other,
                now,
            );
        }
    }

    /// 선택 영역을 잘라낸 텍스트를 돌려준다. 선택이 없으면 빈 문자열.
    pub fn cut(&mut self, now: Instant) -> String {
        let text = self.selected_text();
        if !self.extra.is_empty() && !text.is_empty() {
            self.each(|b, _| {
                if !b.selection.is_empty() {
                    b.delete_selection(now);
                }
            });
        } else if !text.is_empty() {
            self.delete_selection(now);
        }
        text
    }

    fn delete_selection(&mut self, now: Instant) {
        let range = self.selection.range();
        let caret = Selection::caret(range.start);
        self.transact(vec![(range, String::new())], caret, EditKind::Other, now);
    }

    /// 여러 범위를 한 번에 바꾸는 하나의 실행 취소 단위(모두 바꾸기 등). 범위는 겹치지 않아야 한다.
    pub fn replace_ranges(&mut self, edits: Vec<(Range<usize>, String)>, now: Instant) {
        if edits.is_empty() {
            return;
        }
        let after = self.map_selection(&edits);
        self.transact(edits, after, EditKind::Other, now);
    }

    /// 여러 줄을 선택했으면 각 줄을 들여쓰고, 아니면 커서 위치에 들여쓰기 단위를 넣는다.
    pub fn indent(&mut self, unit: &str, now: Instant) {
        let lines = self.selected_lines();
        if lines.start + 1 == lines.end {
            self.insert(unit, now);
            return;
        }
        let edits = lines
            .filter(|&l| self.line_len(l) > 0)
            .map(|l| {
                let start = self.line_start(l);
                (start..start, unit.to_owned())
            })
            .collect();
        self.replace_ranges(edits, now);
    }

    /// 선택한 줄(없으면 커서 줄)에서 들여쓰기 한 단위(탭 하나 또는 공백 최대 `width`개)를 뺀다.
    pub fn dedent(&mut self, width: usize, now: Instant) {
        let edits = self
            .selected_lines()
            .filter_map(|l| {
                let start = self.line_start(l);
                let mut chars = self.rope.line(l).chars();
                let n = if chars.next() == Some('\t') {
                    1
                } else {
                    self.rope
                        .line(l)
                        .chars()
                        .take(width)
                        .take_while(|c| *c == ' ')
                        .count()
                };
                (n > 0).then(|| (start..start + n, String::new()))
            })
            .collect();
        self.replace_ranges(edits, now);
    }

    /// 선택한 줄의 줄 주석을 켜고 끈다. 비어 있지 않은 줄이 모두 주석이면 해제한다.
    pub fn toggle_line_comment(&mut self, token: &str, now: Instant) {
        let lines: Vec<(usize, usize)> = self
            .selected_lines()
            .filter_map(|l| {
                let text = self.line_text(l);
                let indent = text.chars().take_while(|c| *c == ' ' || *c == '\t').count();
                (indent < text.chars().count()).then_some((l, indent))
            })
            .collect();
        if lines.is_empty() {
            return;
        }
        let all_commented = lines.iter().all(|&(l, indent)| {
            self.line_text(l)
                .chars()
                .skip(indent)
                .collect::<String>()
                .starts_with(token)
        });
        let token_len = token.chars().count();
        let edits = if all_commented {
            lines
                .iter()
                .map(|&(l, indent)| {
                    let start = self.line_start(l) + indent;
                    let after_token = self.rope.get_char(start + token_len);
                    let len = token_len + usize::from(after_token == Some(' '));
                    (start..start + len, String::new())
                })
                .collect()
        } else {
            let min_indent = lines.iter().map(|&(_, i)| i).min().unwrap_or(0);
            lines
                .iter()
                .map(|&(l, _)| {
                    let at = self.line_start(l) + min_indent;
                    (at..at, format!("{token} "))
                })
                .collect()
        };
        self.replace_ranges(edits, now);
    }

    /// 선택한 줄(없으면 커서 줄)을 한 줄 위 또는 아래로 옮긴다.
    pub fn move_lines(&mut self, up: bool, now: Instant) {
        let lines = self.selected_lines();
        let (first, last) = if up {
            if lines.start == 0 {
                return;
            }
            (lines.start - 1, lines.end - 1)
        } else {
            if lines.end >= self.line_count() {
                return;
            }
            (lines.start, lines.end)
        };
        let mut texts: Vec<String> = (first..=last).map(|l| self.line_text(l)).collect();
        let neighbor_len = if up {
            let neighbor = texts.remove(0);
            let len = neighbor.chars().count();
            texts.push(neighbor);
            len
        } else {
            let neighbor = texts.pop().unwrap_or_default();
            let len = neighbor.chars().count();
            texts.insert(0, neighbor);
            len
        };
        let start = self.line_start(first);
        let end = self.line_start(last) + self.line_len(last);
        let shift = neighbor_len + 1;
        let sel = self.selection;
        let moved = |p: usize| if up { p - shift } else { p + shift };
        let after = Selection {
            anchor: moved(sel.anchor),
            head: moved(sel.head),
        };
        self.transact(
            vec![(start..end, texts.join("\n"))],
            after,
            EditKind::Other,
            now,
        );
    }

    /// 선택한 줄(없으면 커서 줄)을 지운다. 커서는 그 자리에 온 줄의 같은 열(줄이 짧으면 끝)로 간다.
    pub fn delete_lines(&mut self, now: Instant) {
        let lines = self.selected_lines();
        let head = self.selection.head;
        let col = head - self.line_start(self.rope.char_to_line(head));
        // 마지막 줄까지 지우면 앞 줄의 줄바꿈을 지운다(앞 줄이 커서 줄이 된다).
        // (지울 범위, 지운 뒤 커서 줄의 시작과 길이)
        let (range, (start, len)) = if lines.end < self.line_count() {
            let start = self.line_start(lines.start);
            (
                start..self.line_start(lines.end),
                (start, self.line_len(lines.end)),
            )
        } else if lines.start > 0 {
            let prev = lines.start - 1;
            (
                self.line_start(lines.start) - 1..self.len_chars(),
                (self.line_start(prev), self.line_len(prev)),
            )
        } else {
            (0..self.len_chars(), (0, 0))
        };
        let pos = start + col.min(len);
        self.transact(
            vec![(range, String::new())],
            Selection::caret(pos),
            EditKind::Other,
            now,
        );
    }

    /// 고른 줄(없으면 모든 줄)의 끝 공백·탭을 지우고, 지운 줄 수를 돌려준다.
    pub fn trim_picked_lines(&mut self, now: Instant) -> usize {
        let lines = if self.selection.is_empty() {
            0..self.line_count()
        } else {
            self.selected_lines()
        };
        self.trim_lines(lines, now)
    }

    /// 모든 줄 끝의 공백·탭을 지운다(EditorConfig `trim_trailing_whitespace`, 저장할 때).
    pub fn trim_trailing_whitespace(&mut self, now: Instant) {
        self.trim_lines(0..self.line_count(), now);
    }

    fn trim_lines(&mut self, lines: Range<usize>, now: Instant) -> usize {
        let edits: Vec<(Range<usize>, String)> = lines
            .filter_map(|l| {
                let start = self.line_start(l);
                let len = self.line_len(l);
                let blank = (start..start + len)
                    .rev()
                    .take_while(|&i| matches!(self.rope.char(i), ' ' | '\t'))
                    .count();
                (blank > 0).then(|| (start + len - blank..start + len, String::new()))
            })
            .collect();
        let trimmed = edits.len();
        self.replace_ranges(edits, now);
        trimmed
    }

    /// 끝의 줄바꿈을 맞춘다(EditorConfig `insert_final_newline`): `wanted`면 없을 때 하나 붙이고, 아니면
    /// 끝의 줄바꿈을 모두 지운다. 빈 글은 그대로 둔다.
    pub fn set_final_newline(&mut self, wanted: bool, now: Instant) {
        let len = self.len_chars();
        let newlines = (0..len)
            .rev()
            .take_while(|&i| self.rope.char(i) == '\n')
            .count();
        let edit = if wanted {
            (len > 0 && newlines == 0).then(|| (len..len, "\n".to_owned()))
        } else {
            (newlines > 0).then(|| (len - newlines..len, String::new()))
        };
        if let Some(edit) = edit {
            self.replace_ranges(vec![edit], now);
        }
    }

    /// 선택한 줄(없으면 커서 줄)을 한 벌 더 넣는다. `down`이면 선택이 아래 벌로, 아니면 위 벌에 남는다.
    pub fn duplicate_lines(&mut self, down: bool, now: Instant) {
        let lines = self.selected_lines();
        let text = (lines.start..lines.end)
            .map(|l| self.line_text(l))
            .collect::<Vec<_>>()
            .join("\n");
        let end = self.line_start(lines.end - 1) + self.line_len(lines.end - 1);
        let sel = self.selection;
        let after = if down {
            let shift = text.chars().count() + 1;
            Selection {
                anchor: sel.anchor + shift,
                head: sel.head + shift,
            }
        } else {
            sel
        };
        self.transact(
            vec![(end..end, format!("\n{text}"))],
            after,
            EditKind::Other,
            now,
        );
    }

    /// 선택한 줄들을(한 줄이면 아래 줄을) 한 줄로 합친다. 줄 사이의 빈칸과 들여쓰기는 빈칸 하나로 줄이고(괄호 안쪽은
    /// 빈칸 없이), 빈 줄은 없앤다. 고른 것이 없으면 커서는 이은 자리로 간다. 합칠 줄이 없으면 false.
    pub fn join_lines(&mut self, now: Instant) -> bool {
        let lines = self.selected_lines();
        let below = lines.len() == 1;
        let last = lines.end - usize::from(!below);
        // 글 끝의 줄바꿈은 합칠 줄이 아니다.
        let at_end = below && last + 1 == self.line_count() && self.line_len(last) == 0;
        if last >= self.line_count() || at_end {
            return false;
        }
        let whole = |l: usize| self.line_start(l)..self.line_start(l) + self.line_len(l);
        let content = |l: usize| crate::expand::trim(&self.rope, whole(l));
        // 앞에 글이 없으면 잇지 않고 빈 줄만 지워 들여쓰기를 남긴다.
        let mut blank = content(lines.start).is_empty();
        let mut from = match blank {
            true => self.line_start(lines.start),
            false => content(lines.start).end,
        };
        // `insert(⏎1⏎, 2⏎)`는 `insert(1, 2)`가, `list⏎.stream()`은 `list.stream()`이 된다. 점은 메서드를 부를 때만
        // 붙인다. CSS의 `ul⏎.item`은 붙이면 뜻이 달라진다.
        let tight = |end: usize, next: &Range<usize>| {
            let mut text = self.rope.slice(next.clone()).chars();
            matches!(self.rope.char(end - 1), '(' | '[')
                || match text.next() {
                    Some(')' | ']' | ',') => true,
                    Some('.') => {
                        let mut name =
                            text.skip_while(|c| c.is_alphanumeric() || matches!(c, '_' | '$'));
                        name.next() == Some('(')
                    }
                    _ => false,
                }
        };
        let mut edits = Vec::new();
        for l in lines.start + 1..=last {
            let text = content(l);
            if !text.is_empty() {
                edits.push(match blank {
                    true => (from..self.line_start(l), String::new()),
                    false if tight(from, &text) => (from..text.start, String::new()),
                    false => (from..text.start, " ".to_owned()),
                });
                blank = false;
                from = text.end;
            } else if l == last {
                edits.push((from..whole(l).end, String::new()));
            }
        }
        let after = match self.selection.is_empty() {
            true => Selection::caret(edits[0].0.start),
            false => self.map_selection(&edits),
        };
        self.transact(edits, after, EditKind::Other, now);
        true
    }

    /// 고른 줄들을 대소문자를 가리지 않고 글자 순서로 늘어놓는다. 고른 줄이 하나뿐이면 false.
    pub fn sort_lines(&mut self, now: Instant) -> bool {
        let lines = self.selected_lines();
        if lines.len() < 2 {
            return false;
        }
        let mut sorted: Vec<String> = lines.clone().map(|l| self.line_text(l)).collect();
        // 대소문자만 다른 줄은 대문자가 먼저다.
        sorted.sort_by_cached_key(|text| (text.to_lowercase(), text.clone()));
        // 바뀐 줄만 고쳐, 북마크와 접은 줄이 한 줄로 몰리지 않게 한다.
        let edits: Vec<(Range<usize>, String)> = lines
            .zip(sorted)
            .filter(|(l, text)| self.line_text(*l) != *text)
            .map(|(l, text)| {
                let start = self.line_start(l);
                (start..start + self.line_len(l), text)
            })
            .collect();
        if !edits.is_empty() {
            // 글의 길이가 그대로라 고른 범위도 그대로 둔다.
            self.transact(edits, self.selection, EditKind::Other, now);
        }
        true
    }

    /// 고른 줄 가운데 앞 줄과 똑같은 줄을 지우고(처음 것만 남긴다), 지운 줄 수를 돌려준다. 빈 줄은 단락을
    /// 나누는 것이라 그대로 둔다.
    pub fn unique_lines(&mut self, now: Instant) -> usize {
        let mut seen = HashSet::new();
        let edits: Vec<(Range<usize>, String)> = self
            .selected_lines()
            .filter(|&l| {
                let text = self.line_text(l);
                !text.trim().is_empty() && !seen.insert(text)
            })
            .map(|l| {
                // 남긴 줄이 앞에 있으므로 앞 줄의 줄바꿈과 함께 지운다. 줄바꿈 없는 마지막 줄도 된다.
                let start = self.line_start(l);
                (start - 1..start + self.line_len(l), String::new())
            })
            .collect();
        let removed = edits.len();
        self.replace_ranges(edits, now);
        removed
    }

    /// 고른 곳(없으면 글 전체)의 눈에 안 띄는 빈칸([`is_hidden_space`])을 보통 빈칸으로 바꾸고, 폭 없는 것은
    /// 지운다. 고친 수를 돌려준다.
    pub fn fix_hidden_spaces(&mut self, now: Instant) -> usize {
        let picked: Vec<Range<usize>> = self
            .selections()
            .map(|s| s.range())
            .filter(|r| !r.is_empty())
            .collect();
        let edits: Vec<(Range<usize>, String)> = (self.rope.chars().enumerate())
            .filter(|(_, ch)| is_hidden_space(*ch))
            .filter(|(i, _)| picked.is_empty() || picked.iter().any(|r| r.contains(i)))
            .filter_map(|(i, ch)| match ch {
                // 줄을 나누는 글자는 그대로 둔다. 빈칸으로 바꾸면 JavaScript에서 뒤 코드가 주석에 들어갈 수 있다.
                '\u{85}' | '\u{2028}' | '\u{2029}' => None,
                _ if ch.is_whitespace() => Some((i..i + 1, " ".to_owned())),
                _ => Some((i..i + 1, String::new())),
            })
            .collect();
        let fixed = edits.len();
        self.replace_ranges(edits, now);
        fixed
    }

    /// 고른 곳(없으면 글 전체)의 `\uXXXX`를 글자로 바꾼다. 바꿀 `\uXXXX`가 없으면 거꾸로 ASCII가 아닌 글자를
    /// `\uXXXX`로 바꾼다. (글자로 바꿨는지, 바꾼 글자 수)를 돌려주고, 바꿀 것이 없으면 0이다.
    ///
    /// 풀면 뜻이 달라지거나 눈에 안 보이는 것(ASCII, 제어 문자, [`is_hidden_space`])과 짝이 없는 서로게이트는
    /// `\uXXXX`로 둔다.
    pub fn toggle_unicode_escapes(&mut self, now: Instant) -> (bool, usize) {
        type Edits = (Vec<(Range<usize>, String)>, usize);
        // 이어진 글자는 한 번에 바꾼다.
        let push = |(edits, count): &mut Edits, range: Range<usize>, text: String| {
            *count += 1;
            match edits.last_mut() {
                Some((last, joined)) if last.end == range.start => {
                    last.end = range.end;
                    joined.push_str(&text);
                }
                _ => edits.push((range, text)),
            }
        };
        let picked: Vec<Range<usize>> = self
            .selections()
            .map(|s| s.range())
            .filter(|r| !r.is_empty())
            .collect();
        let inside = |range: &Range<usize>| {
            let covers = |p: &Range<usize>| p.start <= range.start && range.end <= p.end;
            picked.is_empty() || picked.iter().any(covers)
        };
        let chars: Vec<char> = self.rope.chars().collect();
        // `at`에서 시작하는 `\uXXXX`의 값
        let unit = |at: usize| match chars.get(at..at + 6)? {
            ['\\', 'u', hex @ ..] => hex
                .iter()
                .try_fold(0, |n, c| Some(n * 16 + c.to_digit(16)? as u16)),
            _ => None,
        };
        let (mut decoded, mut encoded) = (Edits::default(), Edits::default());
        let mut at = 0;
        // 앞의 `\`가 이 글자를 가리키는지. `\\uAC00`은 `\`와 글 `uAC00`이다.
        let mut escaped = false;
        while at < chars.len() {
            let ch = chars[at];
            if let Some(first) = unit(at).filter(|_| !escaped) {
                let units = [Some(first), unit(at + 6)].into_iter().flatten();
                let mut len = 6;
                if let Some(Ok(c)) = char::decode_utf16(units).next() {
                    len *= c.len_utf16();
                    let shown = !c.is_ascii() && !c.is_control() && !is_hidden_space(c);
                    if shown && inside(&(at..at + len)) {
                        push(&mut decoded, at..at + len, c.into());
                    }
                }
                at += len;
                continue;
            }
            // 줄을 나누는 글자는 그대로 둔다. 바꾸면 뒤 코드가 주석에 들어갈 수 있다.
            let breaks = matches!(ch, '\u{85}' | '\u{2028}' | '\u{2029}');
            if !ch.is_ascii() && !breaks && inside(&(at..at + 1)) {
                let mut text: String = ch
                    .encode_utf16(&mut [0; 2])
                    .iter()
                    .map(|unit| format!("\\u{unit:04X}"))
                    .collect();
                if escaped {
                    // `\가`는 이미 있는 `\`를 쓴다. 하나 더 붙이면 `\\uAC00`이 되어 풀리지 않는다.
                    text.remove(0);
                }
                push(&mut encoded, at..at + 1, text);
            }
            escaped = ch == '\\' && !escaped;
            at += 1;
        }
        let to_text = decoded.1 > 0;
        let (edits, count) = if to_text { decoded } else { encoded };
        self.replace_ranges(edits, now);
        (to_text, count)
    }

    pub fn undo(&mut self) -> bool {
        let Some(tx) = self.undo.pop() else {
            return false;
        };
        for c in tx.changes.iter().rev() {
            self.apply_change(c.start, c.start + c.inserted.chars().count(), &c.removed);
            restore_anchors(&mut self.marks, c, &c.marks);
            restore_anchors(&mut self.folds, c, &c.folds);
        }
        self.selection = tx.before;
        self.extra.clear();
        self.preferred_col = None;
        self.last_edit = None;
        self.redo.push(tx);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(mut tx) = self.redo.pop() else {
            return false;
        };
        for c in &mut tx.changes {
            let end = c.start + c.removed.chars().count();
            *c = self.apply_change(c.start, end, &c.inserted.clone());
        }
        self.selection = tx.after;
        self.extra.clear();
        self.preferred_col = None;
        self.last_edit = None;
        self.undo.push(tx);
        true
    }

    /// 고른 곳마다(고른 글이 없으면 커서의 단어) 글을 `f`가 준 것으로 바꾼다. 고른 곳은 바뀐 글을 그대로
    /// 고르고 있어 이어서 또 바꿀 수 있다. 바뀐 것이 없으면 false.
    pub fn change_picked(&mut self, f: impl Fn(&str) -> String, now: Instant) -> bool {
        let version = self.version;
        self.each(|b, _| {
            let kept = b.selection;
            if kept.is_empty() {
                let on_word = |pos: usize| b.rope.get_char(pos).is_some_and(|c| char_class(c) == 1);
                // 단어 바로 뒤의 커서는 그 앞 단어로 본다.
                let before = !on_word(kept.head) && kept.head > 0 && on_word(kept.head - 1);
                b.select_word_at(kept.head - usize::from(before));
            }
            let range = b.selection.range();
            let old = b.rope.slice(range.clone()).to_string();
            let new = f(&old);
            if new == old {
                b.selection = kept;
                return;
            }
            let end = range.start + new.chars().count();
            let after = match (kept.is_empty(), kept.head < kept.anchor) {
                (true, _) => Selection::caret(end),
                (_, true) => Selection {
                    anchor: end,
                    head: range.start,
                },
                _ => Selection {
                    anchor: range.start,
                    head: end,
                },
            };
            b.transact(vec![(range, new)], after, EditKind::Other, now);
        });
        self.version != version
    }

    // ---------------------------------------------------------------- 내부

    /// 선택 영역이 걸친 줄 범위. 여러 줄 선택이 다음 줄 처음에서 끝나면 그 줄은 빼고 센다.
    fn selected_lines(&self) -> Range<usize> {
        let range = self.selection.range();
        let first = self.rope.char_to_line(range.start);
        let mut last = self.rope.char_to_line(range.end);
        if last > first && range.end == self.line_start(last) {
            last -= 1;
        }
        first..last + 1
    }

    fn map_selection(&self, edits: &[(Range<usize>, String)]) -> Selection {
        let mut sorted: Vec<&(Range<usize>, String)> = edits.iter().collect();
        sorted.sort_by_key(|(r, _)| r.start);
        let sel = self.selection;
        Selection {
            anchor: map_pos(sel.anchor, &sorted),
            head: map_pos(sel.head, &sorted),
        }
    }

    /// 겹치지 않는 변경들을 하나의 실행 취소 단위로 적용한다. 위치는 적용 전 문서 기준이다.
    fn transact(
        &mut self,
        mut edits: Vec<(Range<usize>, String)>,
        after: Selection,
        kind: EditKind,
        now: Instant,
    ) {
        // 뒤쪽부터 적용하면 앞쪽 변경의 위치가 바뀌지 않는다.
        edits.sort_by_key(|(r, _)| std::cmp::Reverse(r.start));
        let before = self.selection;
        let changes: Vec<Change> = edits
            .iter()
            .map(|(r, text)| self.apply_change(r.start, r.end, text))
            .collect();
        self.selection = after;
        self.extra.clear();
        self.preferred_col = None;
        self.redo.clear();

        let revision = self.next_revision;
        self.next_revision += 1;
        let mergeable = kind != EditKind::Other
            && self
                .last_edit
                .is_some_and(|(k, t)| k == kind && now.duration_since(t) <= MERGE_WINDOW)
            && self.undo.last().is_some_and(|t| t.after == before);
        match self.undo.last_mut() {
            Some(last) if mergeable => {
                last.changes.extend(changes);
                last.after = after;
                // 묶인 뒤에도 내용이 바뀌었으므로 저장 시점과 구별되는 새 식별자를 준다.
                last.revision = revision;
            }
            _ => self.undo.push(Transaction {
                changes,
                before,
                after,
                revision,
            }),
        }
        self.last_edit = (kind != EditKind::Other).then_some((kind, now));
    }

    fn apply_change(&mut self, start: usize, end: usize, text: &str) -> Change {
        let start_byte = self.rope.char_to_byte(start);
        let old_end_byte = self.rope.char_to_byte(end);
        let start_point = self.point(start_byte);
        let old_end_point = self.point(old_end_byte);
        let removed = self.rope.slice(start..end).to_string();
        let inside = |anchors: &[usize]| -> Vec<usize> {
            let inside = anchors.iter().filter(|a| (start..end).contains(a));
            inside.map(|a| a - start).collect()
        };
        let (marks, folds) = (inside(&self.marks), inside(&self.folds));
        self.rope.remove(start..end);
        self.rope.insert(start, text);
        // 북마크·접은 줄: 앞은 그대로, 바뀐 곳 뒤는 늘고 준 만큼, 지운 곳 안이면 그 시작으로. 줄 처음에 넣은
        // 글(위에 새 줄)은 그 앞으로 들어가 원래 내용과 함께 내려간다.
        let inserted = text.chars().count();
        for mark in self
            .marks
            .iter_mut()
            .chain(&mut self.folds)
            .chain(&mut self.track)
            .chain(&mut self.parked)
        {
            if *mark >= end {
                *mark = *mark + inserted - (end - start);
            } else if *mark > start {
                *mark = start;
            }
        }
        let new_end_byte = start_byte + text.len();
        if self.track_syntax_edits {
            self.syntax_edits.push(SyntaxEdit {
                start_byte,
                old_end_byte,
                new_end_byte,
                start_point,
                old_end_point,
                new_end_point: self.point(new_end_byte),
            });
        }
        self.version += 1;
        Change {
            start,
            removed,
            inserted: text.to_owned(),
            marks,
            folds,
        }
    }

    fn point(&self, byte: usize) -> (usize, usize) {
        let row = self.rope.byte_to_line(byte);
        (row, byte - self.rope.line_to_byte(row))
    }
}

pub(crate) fn is_word(c: char) -> bool {
    char_class(c) == 1
}

/// 공백, 단어(한글 포함 영숫자와 `_`), 그 밖의 기호로 문자를 나눈다.
fn char_class(c: char) -> u8 {
    if c.is_whitespace() {
        0
    } else if c.is_alphanumeric() || c == '_' {
        1
    } else {
        2
    }
}

/// 변경 전 위치를 변경 후 위치로 옮긴다. `edits`는 시작 위치 순으로 정렬되어 있어야 한다.
/// 위치와 같은 지점에 삽입된 내용은 위치 뒤로 간다(줄 처음의 선택 시작이 들여쓰기를 감싸도록).
fn map_pos(pos: usize, edits: &[&(Range<usize>, String)]) -> usize {
    let mut delta = 0isize;
    for (range, text) in edits {
        if range.start >= pos {
            break;
        }
        let inserted = text.chars().count();
        if pos < range.end {
            return (range.start as isize + delta) as usize + inserted;
        }
        delta += inserted as isize - (range.end - range.start) as isize;
    }
    (pos as isize + delta) as usize
}

/// 파일의 들여쓰기 방식을 추정한다. 근거가 없으면 `default`.
pub fn detect_indent(rope: &Rope, default: Indent) -> Indent {
    let (mut tab_lines, mut space_lines) = (0usize, 0usize);
    let mut diffs = [0usize; 9];
    let mut prev_spaces = 0usize;
    for line in rope.lines().take(INDENT_SAMPLE_LINES) {
        let mut chars = line.chars();
        match chars.next() {
            Some('\t') => tab_lines += 1,
            Some(' ') => {
                let spaces = 1 + chars.clone().take_while(|c| *c == ' ').count();
                if chars.nth(spaces - 1).is_some_and(|c| c != '\n') {
                    space_lines += 1;
                    let diff = spaces.abs_diff(prev_spaces);
                    if (2..=8).contains(&diff) {
                        diffs[diff] += 1;
                    }
                    prev_spaces = spaces;
                }
            }
            Some('\n') | None => {}
            Some(_) => prev_spaces = 0,
        }
    }
    if tab_lines > space_lines {
        return Indent::Tabs;
    }
    (2..=8)
        .max_by_key(|&n| (diffs[n], std::cmp::Reverse(n)))
        .filter(|&n| diffs[n] > 0)
        .map_or(default, |n| Indent::Spaces(n as u8))
}

/// 괄호 짝을 찾을 때 앞뒤로 보는 글자 수의 상한(그릴 때마다 찾는다).
const MAX_BRACKET_SCAN: usize = 20_000;

#[cfg(test)]
mod tests {
    /// 주 커서와 더 둔 커서를 문서 순서대로 (시작, 끝).
    fn spans(b: &Buffer) -> Vec<(usize, usize)> {
        let mut spans: Vec<_> = b
            .selections()
            .map(|s| (s.range().start, s.range().end))
            .collect();
        spans.sort_unstable();
        spans
    }

    #[test]
    fn 여러_커서로_한꺼번에_치고_지우고_한_번에_되돌린다() {
        let now = Instant::now();
        let mut b = Buffer::new("ab\nab\nab\n");
        b.move_to(1, false);
        b.toggle_cursor(4);
        b.toggle_cursor(7);
        assert_eq!(spans(&b), [(1, 1), (4, 4), (7, 7)]);
        assert_eq!(
            b.selection(),
            Selection::caret(7),
            "마지막에 더한 것이 주 커서"
        );
        b.insert("x", now);
        b.insert("y", now);
        assert_eq!(b.text(), "axyb\naxyb\naxyb\n");
        assert_eq!(spans(&b), [(3, 3), (8, 8), (13, 13)]);
        b.backspace(now);
        b.newline(now);
        assert_eq!(b.text(), "ax\nb\nax\nb\nax\nb\n");
        assert!(b.undo());
        assert_eq!(b.text(), "axb\naxb\naxb\n", "줄바꿈은 따로");
        assert!(b.undo());
        assert_eq!(b.text(), "axyb\naxyb\naxyb\n", "지우기도 따로");
        assert!(b.undo());
        assert_eq!(b.text(), "ab\nab\nab\n", "이어 친 x·y는 한 번에");
        assert!(b.extra_selections().is_empty(), "되돌리면 커서 하나");
        assert!(b.redo());
        assert_eq!(b.text(), "axyb\naxyb\naxyb\n");
    }

    #[test]
    fn 같은_단어를_차례로_고르고_복사한_줄을_커서마다_나눠_붙인다() {
        let now = Instant::now();
        let mut b = Buffer::new("foo = 1; foo2 = foo;\n");
        b.move_to(3, false);
        assert!(b.add_next_occurrence(), "단어 뒤의 커서는 그 단어");
        assert_eq!(spans(&b), [(0, 3)]);
        assert!(b.add_next_occurrence());
        assert!(b.add_next_occurrence());
        assert_eq!(spans(&b), [(0, 3), (9, 12), (16, 19)]);
        assert!(!b.add_next_occurrence(), "더 없다");
        b.insert("bar", now);
        assert_eq!(b.text(), "bar = 1; bar2 = bar;\n");
        // 커서마다 다른 글을 골라 복사하고, 같은 수의 커서에 한 줄씩 붙인다.
        let mut b = Buffer::new("a1 b2\n\n\n");
        b.move_to(0, false);
        b.toggle_cursor(3);
        b.move_right(true);
        b.move_right(true);
        assert_eq!(b.selected_text(), "a1\nb2");
        assert_eq!(b.cut(now), "a1\nb2");
        assert_eq!(b.text(), " \n\n\n");
        b.move_to(b.line_start(1), false);
        assert!(b.add_cursor_vertical(true));
        b.insert("a1\nb2", now);
        assert_eq!(b.text(), " \na1\nb2\n");
        assert_eq!(b.text().matches("a1").count(), 1);
    }

    #[test]
    fn 한_단어_안의_여러_커서로_단어를_지워도_그_단어만_지운다() {
        let now = Instant::now();
        let mut b = Buffer::new("abcd");
        b.move_to(3, false);
        b.toggle_cursor(4);
        b.delete_word_back(now);
        assert_eq!((b.text().as_str(), spans(&b)), ("", vec![(0, 0)]));
        assert!(b.undo());
        assert_eq!(b.text(), "abcd");
        assert_eq!(
            b.selection(),
            Selection::caret(4),
            "되돌리면 지우기 전 커서"
        );
        let mut b = Buffer::new("foo bar baz");
        b.move_to(6, false);
        b.toggle_cursor(7);
        b.toggle_cursor(11);
        b.delete_word_back(now);
        assert_eq!(
            (b.text().as_str(), spans(&b)),
            ("foo  ", vec![(4, 4), (5, 5)])
        );
    }

    #[test]
    fn 여러_커서에_붙일_때_끝_줄바꿈은_줄_수에_넣지_않는다() {
        let now = Instant::now();
        let mut b = Buffer::new("1\n2\n");
        b.move_to(0, false);
        b.toggle_cursor(2);
        b.insert("x\n", now);
        assert_eq!(b.text(), "x\n1\nx\n2\n", "한 줄은 커서마다 그대로");
        let mut b = Buffer::new("1\n2\n");
        b.move_to(0, false);
        b.toggle_cursor(2);
        b.insert("a\nb\n", now);
        assert_eq!(b.text(), "a1\nb2\n", "두 줄은 하나씩");
    }

    #[test]
    fn 다른_쪽_커서는_맞바꿔_쓰고_편집을_따라간다() {
        let now = Instant::now();
        let mut b = Buffer::new("하나\n둘\n셋\n");
        b.move_to(b.line_start(2), false);
        // 처음 맞바꾸면 다른 쪽도 지금 자리에서 시작한다.
        b.swap_parked();
        assert_eq!(b.selection(), Selection::caret(b.line_start(2)));
        // 다른 쪽에서 여러 커서를 두고 움직인 뒤 돌아가면 처음 쪽 자리, 다시 오면 여러 커서가 그대로다.
        b.move_to(0, false);
        b.toggle_cursor(b.line_start(1));
        let theirs: Vec<Selection> = b.selections().collect();
        b.swap_parked();
        assert_eq!(b.selection(), Selection::caret(b.line_start(2)));
        assert!(b.extra_selections().is_empty());
        b.swap_parked();
        assert_eq!(b.selections().collect::<Vec<_>>(), theirs);
        b.swap_parked();
        // 이쪽에서 맨 앞에 줄을 넣으면 다른 쪽 커서들도 그만큼 밀린다.
        b.set_selection(Selection::caret(0));
        b.insert("영\n", now);
        b.swap_parked();
        let shifted: Vec<usize> = b.selections().map(|s| s.head).collect();
        // 더한 커서가 주 커서다(둘째 줄이 먼저).
        assert_eq!(shifted, [b.line_start(2), b.line_start(1)]);
    }

    #[test]
    fn 북마크한_줄을_지웠다_되돌리면_제_줄로_돌아온다() {
        let now = Instant::now();
        let mut b = Buffer::new("a\nb\nc\nd\n");
        b.set_marked_lines(&[1, 2]);
        b.set_folded_lines(&[1]);
        b.move_to(b.line_start(1), false);
        b.delete_lines(now);
        assert_eq!(b.text(), "a\nc\nd\n");
        for _ in 0..2 {
            assert!(b.undo());
            assert_eq!((b.marked_lines(), b.folded_lines()), (vec![1, 2], vec![1]));
            assert!(b.redo());
            assert_eq!(b.marked_lines(), [1]);
        }
        // 여러 줄을 골라 다른 글로 바꿨다 되돌려도 같다.
        let mut b = Buffer::new("a\nb\nc\nd\n");
        b.set_marked_lines(&[2, 3]);
        b.set_selection(Selection { anchor: 2, head: 6 });
        b.insert("새 줄\n", now);
        assert!(b.undo());
        assert_eq!(b.marked_lines(), [2, 3]);
    }

    #[test]
    fn 겹친_커서는_합치고_다른_명령과_이동은_커서_하나로_돌아간다() {
        let now = Instant::now();
        let mut b = Buffer::new("abc\nde\n");
        b.move_to(1, false);
        b.toggle_cursor(2);
        b.move_line_start(false);
        assert_eq!(spans(&b), [(0, 0)], "같은 자리로 모이면 하나");
        b.toggle_cursor(5);
        b.move_line_end(true);
        assert_eq!(spans(&b), [(0, 3), (5, 6)]);
        assert!(b.add_cursor_vertical(true));
        assert_eq!(spans(&b), [(0, 3), (5, 6), (7, 7)]);
        assert!(!b.add_cursor_vertical(true), "마지막 줄 아래는 없다");
        // 이미 있는 자리를 다시 누르면 뺀다.
        b.toggle_cursor(7);
        assert_eq!(spans(&b), [(0, 3), (5, 6)]);
        // 한 줄 들여쓰기는 커서마다 넣고, 줄 복제 같은 다른 편집은 커서 하나로 돌아간다.
        b.move_line_end(false);
        b.indent("  ", now);
        assert_eq!(b.text(), "abc  \nde  \n");
        assert_eq!(b.selections().count(), 2);
        b.duplicate_lines(true, now);
        assert!(b.extra_selections().is_empty());
        let mut b = Buffer::new("ab\n");
        b.toggle_cursor(1);
        b.move_to(0, false);
        assert!(b.extra_selections().is_empty());
    }
    #[test]
    fn 북마크는_편집과_되돌리기를_따라가고_지운_줄이면_다음_줄로_간다() {
        let now = Instant::now();
        let mut b = Buffer::new("a\nb\nc\nd\n");
        assert!(b.toggle_mark(1));
        assert!(b.toggle_mark(3));
        assert_eq!(b.marked_lines(), [1, 3]);
        // 위에 줄을 더하면(줄 처음에서 Enter) 함께 내려간다.
        b.move_to(0, false);
        b.insert("새\n", now);
        assert_eq!(b.marked_lines(), [2, 4]);
        // 북마크 줄 안을 고쳐도 그 줄에 남는다.
        let at = b.line_start(2) + 1;
        b.move_to(at, false);
        b.insert("!", now);
        assert_eq!(b.marked_lines(), [2, 4]);
        // 되돌리면 처음 줄로 돌아온다.
        while b.undo() {}
        assert_eq!(b.marked_lines(), [1, 3]);
        // 북마크 줄을 지우면 그 자리(다음 줄)에, 둘이 겹치면 하나로.
        b.set_selection(Selection {
            anchor: b.line_start(1),
            head: b.line_start(3),
        });
        b.backspace(now);
        assert_eq!(b.marked_lines(), [1]);
        assert_eq!(b.next_mark(0, true), Some(1));
        assert_eq!(b.next_mark(1, true), Some(1), "끝에 닿으면 처음부터");
        assert_eq!(b.next_mark(5, false), Some(1));
        assert!(!b.toggle_mark(1));
        assert_eq!(b.next_mark(0, true), None);
        b.set_marked_lines(&[0, 99]);
        assert_eq!(b.marked_lines(), [0], "문서 밖 줄은 버린다");
        // 북마크한 줄 바로 처음에서 Enter를 쳐도 북마크는 원래 내용과 함께 내려간다.
        let mut b = Buffer::new("a\nb\n");
        b.toggle_mark(1);
        b.move_to(b.line_start(1), false);
        b.newline(now);
        assert_eq!(b.marked_lines(), [2]);
        assert_eq!(b.line_text(2).trim_end(), "b");
    }

    use super::*;

    #[test]
    fn 커서_옆_괄호의_짝을_찾는다() {
        let pairs = [('(', ')'), ('{', '}')];
        let text = "f(a, (b)) { x }";
        // 커서 바로 뒤의 여는 괄호, 바로 앞의 닫는 괄호, 중첩
        assert_eq!(buf(text, 1, 1).bracket_pair(&pairs), Some((1, 8)));
        assert_eq!(buf(text, 9, 9).bracket_pair(&pairs), Some((8, 1)));
        assert_eq!(buf(text, 5, 5).bracket_pair(&pairs), Some((5, 7)));
        assert_eq!(buf(text, 10, 10).bracket_pair(&pairs), Some((10, 14)));
        // 괄호 옆이 아니거나, 짝이 없거나, 선택 중이거나, 모르는 괄호
        assert_eq!(buf(text, 3, 3).bracket_pair(&pairs), None);
        assert_eq!(buf("((a)", 0, 0).bracket_pair(&pairs), None);
        assert_eq!(buf(text, 1, 2).bracket_pair(&pairs), None);
        assert_eq!(buf("[a]", 0, 0).bracket_pair(&pairs), None);
        assert_eq!(buf("", 0, 0).bracket_pair(&pairs), None);
    }

    #[test]
    fn 짝_괄호로_옮긴다() {
        let pairs = [('(', ')'), ('{', '}')];
        let text = "f(a, (b)) { x }";
        let jump = |anchor, head| {
            let mut b = buf(text, anchor, head);
            let moved = b.jump_to_bracket(&pairs);
            assert!(!moved || b.selection().is_empty());
            moved.then(|| b.selection().head)
        };
        // 옆 괄호의 짝으로, 다시 부르면 돌아온다. 닫는 괄호 바로 뒤도 옆이다.
        assert_eq!(
            (jump(1, 1), jump(8, 8), jump(9, 9)),
            (Some(8), Some(1), Some(1))
        );
        // 옆이 아니면 종류를 가리지 않고 가장 안쪽 여는 괄호로
        assert_eq!((jump(3, 3), jump(12, 12)), (Some(1), Some(10)));
        let mut b = buf("{ (a b) }", 4, 4);
        assert!(b.jump_to_bracket(&pairs));
        assert_eq!(b.selection().head, 2);
        // 고른 것은 풀고 커서 쪽에서 옮긴다.
        assert_eq!(jump(10, 15), Some(10));
        // 감싸는 괄호가 없으면 그대로
        assert_eq!((jump(0, 0), jump(0, 1).is_some()), (None, true));
        let mut b = buf("(a", 2, 0);
        assert!(!b.jump_to_bracket(&pairs));
        assert_eq!(b.selection().range(), 0..2);
        // 커서마다 옮기고, 같은 자리에 모이면 합친다. 갈 곳이 없는 커서는 남는다.
        let mut b = buf("(a) (b) c", 1, 1);
        b.extra = [5, 9].map(|p| Selection { anchor: p, head: p }).to_vec();
        assert!(b.jump_to_bracket(&pairs));
        let mut heads: Vec<usize> = b.selections().map(|s| s.head).collect();
        heads.sort_unstable();
        assert_eq!(heads, [2, 6, 9]);
        let mut b = buf("(a, b)", 2, 2);
        b.extra = vec![Selection { anchor: 4, head: 4 }];
        assert!(b.jump_to_bracket(&pairs) && b.extra_selections().is_empty());
        assert_eq!(b.selection().head, 0);
    }

    fn buf(text: &str, anchor: usize, head: usize) -> Buffer {
        let mut b = Buffer::new(text);
        b.set_selection(Selection { anchor, head });
        b
    }

    #[test]
    fn 연속_입력은_하나의_실행취소_단위() {
        let t0 = Instant::now();
        let mut b = buf("", 0, 0);
        for (i, ch) in ["a", "b", "c"].into_iter().enumerate() {
            b.insert(ch, t0 + Duration::from_millis(100 * i as u64));
        }
        // 1초 넘게 쉬면 새 단위
        b.insert("d", t0 + Duration::from_secs(5));
        assert_eq!(b.text(), "abcd");
        b.undo();
        assert_eq!(b.text(), "abc");
        b.undo();
        assert_eq!(b.text(), "");
        b.redo();
        assert_eq!(b.text(), "abc");
        assert_eq!(b.selection(), Selection::caret(3));
    }

    #[test]
    fn 실행취소로_저장시점에_돌아오면_같은_리비전() {
        let t0 = Instant::now();
        let mut b = buf("x", 1, 1);
        b.insert("a", t0);
        let saved = b.revision();
        b.insert("b", t0); // 같은 단위로 묶여도 리비전은 바뀐다
        assert_ne!(b.revision(), saved);
        b.backspace(t0 + Duration::from_secs(5));
        b.undo();
        b.undo();
        assert_eq!(b.revision(), 0);
        b.redo();
        assert_ne!(b.revision(), saved, "묶인 단위 전체가 다시 적용된 상태");
        assert_eq!(b.text(), "xab");
    }

    #[test]
    fn 새_편집은_다시실행_기록을_지운다() {
        let t0 = Instant::now();
        let mut b = buf("", 0, 0);
        b.insert("a", t0);
        b.undo();
        b.insert("b", t0);
        assert!(!b.redo());
        assert_eq!(b.text(), "b");
    }

    #[test]
    fn 줄바꿈은_커서_앞_들여쓰기를_잇는다() {
        let mut b = buf("    foo", 7, 7);
        b.newline(Instant::now());
        assert_eq!(b.text(), "    foo\n    ");
        assert_eq!(b.selection(), Selection::caret(12));
    }

    #[test]
    fn 백스페이스와_삭제() {
        let t0 = Instant::now();
        let mut b = buf("abc", 2, 2);
        b.backspace(t0);
        assert_eq!(b.text(), "ac");
        b.delete_forward(t0);
        assert_eq!(b.text(), "a");
        let mut b = buf("hello world", 11, 11);
        b.delete_word_back(t0);
        assert_eq!(b.text(), "hello ");
    }

    #[test]
    fn 여러_줄_들여쓰기와_내어쓰기() {
        let t0 = Instant::now();
        let mut b = buf("a\n\nb\nc", 0, 5); // a, 빈 줄, b 까지 선택(c 줄 처음에서 끝남 → c 제외)
        b.indent("  ", t0);
        assert_eq!(b.text(), "  a\n\n  b\nc");
        assert_eq!(b.selection(), Selection { anchor: 0, head: 9 });
        b.dedent(4, t0);
        assert_eq!(b.text(), "a\n\nb\nc");
        // 한 줄 안에서는 커서 위치에 삽입
        let mut b = buf("ab", 1, 1);
        b.indent("\t", t0);
        assert_eq!(b.text(), "a\tb");
    }

    #[test]
    fn 줄_주석_토글() {
        let t0 = Instant::now();
        let mut b = buf("    a\n  b\n", 0, 8);
        b.toggle_line_comment("//", t0);
        assert_eq!(b.text(), "  //   a\n  // b\n");
        b.toggle_line_comment("//", t0);
        assert_eq!(b.text(), "    a\n  b\n");
    }

    #[test]
    fn 줄_이동() {
        let t0 = Instant::now();
        let mut b = buf("one\ntwo\nthree", 5, 5); // two의 w
        b.move_lines(true, t0);
        assert_eq!(b.text(), "two\none\nthree");
        assert_eq!(b.selection(), Selection::caret(1));
        b.move_lines(false, t0);
        b.move_lines(false, t0);
        assert_eq!(b.text(), "one\nthree\ntwo");
        b.move_lines(false, t0); // 마지막 줄은 더 내려가지 않음
        assert_eq!(b.text(), "one\nthree\ntwo");
        b.undo();
        assert_eq!(b.text(), "one\ntwo\nthree");
    }

    #[test]
    fn 줄을_합친다() {
        let t0 = Instant::now();
        let join = |text: &str, anchor, head| {
            let mut b = buf(text, anchor, head);
            let joined = b.join_lines(t0);
            let after = (b.text(), b.selection().anchor, b.selection().head);
            assert_eq!(b.undo(), joined, "실행 취소 한 번");
            assert_eq!(b.text(), text);
            joined.then_some(after)
        };
        let to = |text: &str, anchor, head| Some((text.to_owned(), anchor, head));
        // 아래 줄 하나. 앞 줄 끝과 뒷줄 앞의 빈칸은 하나가 되고 커서는 이은 자리로 간다.
        assert_eq!(join("ab  \n\t cd\nef", 1, 1), to("ab cd\nef", 2, 2));
        // 고른 줄 모두(다음 줄 처음에서 끝나면 그 줄은 빼고). 고른 글은 그대로 고른다.
        assert_eq!(
            join("SELECT *\n  FROM T\n\n WHERE A\nx", 0, 28),
            to("SELECT * FROM T WHERE A\nx", 0, 24)
        );
        assert_eq!(join("a\n b\n c", 7, 0), to("a b c", 5, 0));
        // 빈 줄은 빈칸 없이 없앤다. 앞이 빈 줄이면 뒷줄의 들여쓰기를 남긴다.
        assert_eq!(join("a\n  \nb", 0, 0), to("a\nb", 1, 1));
        assert_eq!(join("  \n    b\n", 1, 1), to("    b\n", 0, 0));
        assert_eq!(join("a\n \n  \nb", 0, 5), to("a\nb", 0, 1));
        assert_eq!(join("\n \nb", 0, 2), to("\nb", 0, 0));
        assert_eq!(join("\n a\n  b", 0, 7), to(" a b", 0, 4));
        // 둥근·대괄호 안쪽에는 빈칸을 두지 않는다. 중괄호는 둔다.
        assert_eq!(join("f(\n  1,\n  2\n)", 0, 15), to("f(1, 2)", 0, 7));
        assert_eq!(join("a[\n 0\n];", 0, 8), to("a[0];", 0, 5));
        assert_eq!(join("{\n a\n}", 0, 6), to("{ a }", 0, 5));
        // 쉼표와 메서드를 부르는 점 앞에도 두지 않는다. 다른 점(CSS 클래스, 파일 이름) 앞에는 둔다.
        assert_eq!(join("A\n , B\n , C", 0, 11), to("A, B, C", 0, 7));
        assert_eq!(
            join("l\n .stream()\n .to_$1(x)", 0, 23),
            to("l.stream().to_$1(x)", 0, 19)
        );
        assert_eq!(join("ul\n.item {", 0, 0), to("ul .item {", 2, 2));
        assert_eq!(join("a\n.env", 0, 0), to("a .env", 1, 1));
        // 아래 줄이 없거나 글 끝의 줄바꿈뿐이면 그대로
        assert_eq!(join("a", 0, 0), None);
        assert_eq!(join("a\n", 0, 0), None);
        assert_eq!(join("", 0, 0), None);
    }

    #[test]
    fn 고른_줄을_정렬한다() {
        let t0 = Instant::now();
        let sort = |text: &str, anchor, head| {
            let mut b = buf(text, anchor, head);
            assert!(b.sort_lines(t0));
            assert_eq!(b.selection(), Selection { anchor, head });
            let sorted = b.text();
            assert_eq!(
                b.undo(),
                sorted != text,
                "바뀐 것이 있을 때만 실행 취소 한 번"
            );
            assert_eq!(b.text(), text);
            sorted
        };
        // 고른 줄만(다음 줄 처음에서 끝나면 그 줄은 빼고). 줄 일부만 골라도 줄 전체를 옮긴다.
        assert_eq!(sort("z\nda\nb\nc\na\n", 2, 9), "z\nb\nc\nda\na\n");
        assert_eq!(sort("ccc\nbb\na", 8, 1), "a\nbb\nccc");
        // 대소문자를 가리지 않고, 숫자·영문·한글 순서다. 같은 줄은 지우지 않는다.
        assert_eq!(
            sort("나\nb\nC\n가\nB\na\n1\nb", 0, 15),
            "1\na\nB\nb\nb\nC\n가\n나"
        );
        assert_eq!(sort("a\nb\n", 0, 4), "a\nb\n");
        // 북마크는 제 줄 번호에 남고, 되돌려도 그대로다.
        let mut b = buf("c\nb\na\n", 0, 6);
        b.set_marked_lines(&[1, 2]);
        assert!(b.sort_lines(t0));
        assert_eq!(
            (b.text().as_str(), b.marked_lines()),
            ("a\nb\nc\n", vec![1, 2])
        );
        assert!(b.undo());
        assert_eq!(b.marked_lines(), [1, 2]);
        // 한 줄만 골랐거나 고른 것이 없으면 그대로
        for (anchor, head) in [(0, 0), (0, 2)] {
            let mut b = buf("b\na\n", anchor, head);
            assert!(!b.sort_lines(t0));
            assert_eq!(b.text(), "b\na\n");
        }
    }

    #[test]
    fn 고른_줄과_글자를_센다() {
        let t0 = Instant::now();
        let picked = |anchor, head| buf("가나\nab c\n\nd", anchor, head).picked();
        assert_eq!(picked(1, 1), (0, 1, 0));
        assert_eq!(picked(1, 2), (1, 1, 1));
        // 거꾸로 골라도 같고, 줄바꿈은 글자로 세지 않는다.
        assert_eq!(picked(5, 1), (1, 2, 3));
        // 다음 줄 처음에서 끝나면 그 줄은 빼고, 빈 줄은 센다.
        assert_eq!(picked(0, 3), (1, 1, 2));
        assert_eq!(picked(0, 10), (1, 4, 7));
        // 여러 곳은 글자를 더한다.
        let mut b = buf("ab ab ab", 0, 2);
        assert!(b.add_next_occurrence());
        assert_eq!(b.picked(), (2, 1, 4));
        b.insert("x", t0);
        assert_eq!(b.picked().0, 0);
    }

    #[test]
    fn 고른_줄에서_같은_줄을_지운다() {
        let t0 = Instant::now();
        // (남은 글, 지운 수)
        let unique = |text: &str, anchor, head| {
            let mut b = buf(text, anchor, head);
            let removed = b.unique_lines(t0);
            let left = b.text();
            assert_eq!(b.undo(), removed > 0, "지웠을 때만 실행 취소 한 번");
            assert_eq!(b.text(), text);
            (left, removed)
        };
        // 떨어져 있어도 처음 것만 남기고, 줄바꿈 없는 마지막 줄도 지운다.
        assert_eq!(unique("b\na\nb\nb\nc\na", 0, 11), ("b\na\nc".into(), 3));
        // 고른 줄만 본다(다음 줄 처음에서 끝나면 그 줄은 빼고). 줄 일부만 골라도 줄 전체를 본다.
        assert_eq!(unique("a\naa\naa\na\n", 3, 8), ("a\naa\na\n".into(), 1));
        // 빈 줄, 들여쓰기나 대소문자가 다른 줄은 그대로
        let kept = "a\n\n a\n\nA\n  \n  \n";
        assert_eq!(unique(kept, 0, kept.len()), (kept.into(), 0));
        // 고른 것이 없으면 그대로
        assert_eq!(unique("a\na\n", 0, 0), ("a\na\n".into(), 0));
        // 고른 범위는 남은 줄을 그대로 덮고, 아래 줄의 북마크는 따라 올라온다.
        let mut b = buf("a\na\nb\nc\n", 0, 6);
        b.set_marked_lines(&[3]);
        assert_eq!(b.unique_lines(t0), 1);
        assert_eq!(b.selection(), Selection { anchor: 0, head: 4 });
        assert_eq!(b.marked_lines(), [2]);
    }

    #[test]
    fn 고른_곳마다_글을_바꾸고_그대로_고르고_있다() {
        let t0 = Instant::now();
        let twice = |s: &str| s.repeat(2);
        let mut b = buf("ab c ab", 2, 0);
        assert!(b.change_picked(twice, t0));
        assert_eq!(b.text(), "abab c ab");
        assert_eq!((b.selection().anchor, b.selection().head), (4, 0));
        // 고른 글이 없으면 커서의 단어. 단어 바로 뒤여도 된다. 커서는 바뀐 단어 뒤에 둔다.
        for at in [5, 7] {
            let mut b = buf("ab c ab", at, at);
            assert!(b.change_picked(twice, t0));
            assert_eq!((b.text(), spans(&b)), ("ab c abab".into(), vec![(9, 9)]));
        }
        // 여러 곳을 한꺼번에 바꾸고 한 번에 되돌린다.
        let mut b = buf("ab c ab", 0, 2);
        assert!(b.add_next_occurrence());
        assert!(b.change_picked(twice, t0));
        assert_eq!(b.text(), "abab c abab");
        assert_eq!(b.selected_text(), "abab\nabab");
        assert!(b.undo());
        assert_eq!(b.text(), "ab c ab");
        // 바뀐 것이 없으면 커서와 되돌리기 기록을 그대로 둔다.
        let mut b = buf("ab c", 1, 1);
        assert!(!b.change_picked(str::to_owned, t0));
        assert_eq!(spans(&b), [(1, 1)]);
        assert!(!b.undo());
    }

    #[test]
    fn 줄_지우기와_복제() {
        let t0 = Instant::now();
        // 가운데 줄: 다음 줄이 올라오고 커서는 같은 열(짧으면 끝)
        let mut b = buf("one\ntwo\nx", 6, 6); // two의 o
        b.delete_lines(t0);
        assert_eq!(b.text(), "one\nx");
        assert_eq!(b.selection(), Selection::caret(5));
        b.undo();
        assert_eq!(b.text(), "one\ntwo\nx");
        // 여러 줄 선택(다음 줄 처음에서 끝나면 그 줄은 빼고), 마지막 줄은 앞 줄의 줄바꿈과 함께
        let mut b = buf("a\nbb\ncc\n", 2, 8);
        b.delete_lines(t0);
        assert_eq!(b.text(), "a\n");
        let mut b = buf("a\nbb", 3, 3);
        b.delete_lines(t0);
        assert_eq!(b.text(), "a");
        assert_eq!(b.selection(), Selection::caret(1));
        let mut b = buf("only", 2, 2);
        b.delete_lines(t0);
        assert_eq!(
            (b.text().as_str(), b.selection()),
            ("", Selection::caret(0))
        );

        // 아래로 복제는 선택이 새 벌로, 위로 복제는 위 벌에 남는다.
        let mut b = buf("a\nbc\nd", 3, 4); // bc의 c를 고름
        b.duplicate_lines(true, t0);
        assert_eq!(b.text(), "a\nbc\nbc\nd");
        assert_eq!(b.selected_text(), "c");
        assert_eq!(b.selection().range(), 6..7);
        let mut b = buf("a\nbc\nd", 0, 4);
        b.duplicate_lines(false, t0);
        assert_eq!(b.text(), "a\nbc\na\nbc\nd");
        assert_eq!(b.selection(), Selection { anchor: 0, head: 4 });
        b.undo();
        assert_eq!(b.text(), "a\nbc\nd");
    }

    #[test]
    fn 끝_공백과_마지막_줄바꿈() {
        let t0 = Instant::now();
        let mut b = buf("a  \n\tb\t\n  \nc", 13, 13);
        b.trim_trailing_whitespace(t0);
        assert_eq!(b.text(), "a\n\tb\n\nc");
        b.set_final_newline(true, t0);
        assert_eq!(b.text(), "a\n\tb\n\nc\n");
        b.set_final_newline(true, t0);
        assert_eq!(b.text(), "a\n\tb\n\nc\n", "이미 있으면 그대로");
        let mut b = buf("x\n\n\n", 0, 0);
        b.set_final_newline(false, t0);
        assert_eq!(b.text(), "x");
        let mut b = buf("", 0, 0);
        b.set_final_newline(true, t0);
        assert_eq!(b.text(), "");
        let mut b = buf("clean\n", 0, 0);
        b.trim_trailing_whitespace(t0);
        assert!(!b.undo(), "고칠 것이 없으면 실행 취소 단위도 없다");
    }

    #[test]
    fn 고른_줄의_끝_공백만_지운다() {
        let t0 = Instant::now();
        let text = "a  \n\tb\t\nc\nd ";
        // 고른 줄이 없으면 모든 줄. 지운 자리에 있던 커서는 줄 끝으로 온다.
        let mut b = buf(text, 3, 3);
        assert_eq!(b.trim_picked_lines(t0), 3);
        assert_eq!(b.text(), "a\n\tb\nc\nd");
        assert_eq!(b.selection(), Selection { anchor: 1, head: 1 });
        assert_eq!(b.trim_picked_lines(t0), 0);
        assert!(b.undo());
        assert_eq!(b.text(), text, "한 번에 되돌린다");
        // 줄의 일부만 골라도 그 줄의 끝을 지운다.
        let mut b = buf(text, 5, 9);
        assert_eq!(b.trim_picked_lines(t0), 1);
        assert_eq!(b.text(), "a  \n\tb\nc\nd ");
        // 저장할 때는 고른 것과 상관없이 모두 지운다.
        b.trim_trailing_whitespace(t0);
        assert_eq!(b.text(), "a\n\tb\nc\nd");
    }

    #[test]
    fn 안_띄는_빈칸을_고친다() {
        let t0 = Instant::now();
        let text = "\u{a0}int\u{3000}a\u{200b}; \t\u{2009}b\u{2028}\n\u{feff}\u{2060}c";
        let fixed = " int a; \t b\u{2028}\nc";
        // 고른 곳이 없으면 글 전체. 커서(끝)는 글을 따라간다.
        let end = text.chars().count();
        let mut b = buf(text, end, end);
        assert_eq!(b.fix_hidden_spaces(t0), 6);
        assert_eq!(b.text(), fixed);
        assert_eq!(b.selection().head, fixed.chars().count());
        assert_eq!(b.fix_hidden_spaces(t0), 0);
        assert!(b.undo());
        assert_eq!(b.text(), text, "한 번에 되돌린다");
        assert!(!b.undo(), "고칠 것이 없으면 실행 취소 단위도 없다");
        // 고른 곳이 있으면 그 안만.
        let mut b = buf("\u{3000}a\u{3000}b\u{3000}", 1, 4);
        assert_eq!(b.fix_hidden_spaces(t0), 1);
        assert_eq!(b.text(), "\u{3000}a b\u{3000}");
        assert_eq!(b.selection(), Selection { anchor: 1, head: 4 });
    }

    #[test]
    fn 유니코드_이스케이프와_글자를_서로_바꾼다() {
        let t0 = Instant::now();
        let toggle = |text: &str| {
            let mut b = buf(text, 0, 0);
            let (to_text, count) = b.toggle_unicode_escapes(t0);
            let after = b.text();
            assert_eq!(b.undo(), count > 0, "바꿨을 때만 실행 취소 한 번");
            assert_eq!(b.text(), text);
            (after, to_text, count)
        };
        let escaped = "# a\nmsg.ok=\\uC800\\uC7A5 \\uD83D\\uDE00\n";
        let shown = "# a\nmsg.ok=저장 😀\n";
        assert_eq!(toggle(escaped), (shown.into(), true, 3));
        assert_eq!(toggle(shown), (escaped.into(), false, 3));
        // 소문자도 읽고, 섞여 있으면 먼저 글자로 모은다.
        assert_eq!(toggle("가\\uac01"), ("가각".into(), true, 1));
        // 풀면 뜻이 달라지거나 보이지 않는 것, 짝이 없는 서로게이트, 덜 적은 것은 둔다.
        for kept in [
            "\\u003D\\u000a\\u0022",
            "\\u00A0\\u3000\\u200B\\uFEFF\\u0085\\u009F",
            "\\uD83D \\uDE00\\uD83D\\u0041",
            "\\uAC0 \\u+C00 \\uAC0",
            "a\u{2028}b\u{2029}c\u{85}",
        ] {
            assert_eq!(toggle(kept), (kept.into(), false, 0));
        }
        // 짝이 없는 서로게이트 뒤의 것은 푼다.
        let after_half = ("\\uD83D가".into(), true, 1);
        assert_eq!(toggle("\\uD83D\\uAC00"), after_half);
        // `\\`는 `\` 한 글자라 뒤의 uAC00은 그냥 글이다. `\가`는 있는 `\`를 쓴다.
        assert_eq!(toggle(r"\\uAC00"), (r"\\uAC00".into(), false, 0));
        assert_eq!(toggle(r"\\\uAC00"), (r"\\가".into(), true, 1));
        assert_eq!(toggle(r"\가 \\가"), (r"\uAC00 \\\uAC00".into(), false, 2));
        assert_eq!(toggle(r"\😀"), (r"\uD83D\uDE00".into(), false, 1));
    }

    #[test]
    fn 고른_곳의_유니코드_이스케이프만_바꾼다() {
        let t0 = Instant::now();
        // 고른 글이 바뀐 글을 그대로 덮어 한 번 더 누르면 돌아온다.
        let mut b = buf(r"\uAC00=\uAC01", 7, 13);
        assert_eq!(b.toggle_unicode_escapes(t0), (true, 1));
        assert_eq!(b.text(), r"\uAC00=각");
        assert_eq!(b.selection(), Selection { anchor: 7, head: 8 });
        assert_eq!(b.toggle_unicode_escapes(t0), (false, 1));
        assert_eq!(b.text(), r"\uAC00=\uAC01");
        assert_eq!(
            b.selection(),
            Selection {
                anchor: 7,
                head: 13
            }
        );
        // 걸쳐 고른 것은 두고, 고르지 않은 앞의 `\`도 본다.
        for (from, to) in [(1, 6), (0, 5)] {
            let mut b = buf(r"\uAC00", from, to);
            assert_eq!(b.toggle_unicode_escapes(t0), (false, 0));
        }
        let mut b = buf(r"\\uAC00", 1, 7);
        assert_eq!(b.toggle_unicode_escapes(t0), (false, 0));
        // 커서만 있으면 글 전체를 바꾸고, 커서는 있던 줄의 글을 따라간다.
        let mut b = buf("\\uAC00\nab", 8, 8);
        assert_eq!(b.toggle_unicode_escapes(t0), (true, 1));
        assert_eq!((b.text(), b.selection().head), ("가\nab".into(), 3));
    }

    #[test]
    fn 위아래_이동은_원래_열을_기억한다() {
        let mut b = buf("long line\nab\nlong line", 7, 7);
        b.move_vertical(1, false);
        assert_eq!(b.pos_to_line_col(b.selection().head), (1, 2));
        b.move_vertical(1, false);
        assert_eq!(b.pos_to_line_col(b.selection().head), (2, 7));
        b.move_vertical(5, false);
        assert_eq!(b.selection().head, b.len_chars());
    }

    #[test]
    fn 단어_단위_이동_한글_포함() {
        let mut b = buf("let 한글_이름 = 1;", 0, 0);
        b.move_word(true, false);
        assert_eq!(b.selection().head, 3);
        b.move_word(true, false);
        assert_eq!(b.selection().head, 9);
        b.move_word(false, false);
        assert_eq!(b.selection().head, 4);
    }

    #[test]
    fn 스마트_홈() {
        let mut b = buf("    code", 8, 8);
        b.move_line_start(false);
        assert_eq!(b.selection().head, 4);
        b.move_line_start(false);
        assert_eq!(b.selection().head, 0);
    }

    #[test]
    fn 구문_변경_기록은_바이트와_행열() {
        let mut b = buf("가\nb", 3, 3);
        b.set_track_syntax_edits(true);
        b.insert("c", Instant::now());
        let edits = b.take_syntax_edits();
        assert_eq!(
            edits,
            vec![SyntaxEdit {
                start_byte: 5,
                old_end_byte: 5,
                new_end_byte: 6,
                start_point: (1, 1),
                old_end_point: (1, 1),
                new_end_point: (1, 2),
            }]
        );
        assert!(b.take_syntax_edits().is_empty());
    }

    #[test]
    fn 들여쓰기_감지() {
        let rope = |s: &str| Rope::from_str(s);
        assert_eq!(
            detect_indent(&rope("a\n\tb\n\tc\n"), Indent::Spaces(4)),
            Indent::Tabs
        );
        assert_eq!(
            detect_indent(&rope("a\n  b\n    c\n  d\n"), Indent::Tabs),
            Indent::Spaces(2)
        );
        assert_eq!(
            detect_indent(&rope("/**\n * doc\n */\nx\n"), Indent::Spaces(4)),
            Indent::Spaces(4)
        );
    }
}
