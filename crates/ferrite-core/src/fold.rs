//! 코드 접기: 들여쓰기로 접을 곳을 찾고, 접어서 숨은 줄을 빼고 문서 줄과 화면 줄을 오간다.

use std::ops::Range;

use crate::buffer::Buffer;

/// 이보다 줄이 많은 문서는 접을 곳을 찾지 않는다(고칠 때마다 전체를 한 번 훑는다).
pub const MAX_FOLD_LINES: usize = 200_000;

/// 줄마다 그 줄에서 시작하는 접을 곳의 끝 줄(없으면 None). 그 줄보다 더 들여 쓴 다음 줄들이 블록이다
/// (닫는 `}`·`</tag>`는 같은 깊이라 보이는 채로 남는다). 빈 줄은 블록 안에 들 수 있지만 끝이 되지는 않는다.
pub fn fold_ends(buffer: &Buffer, tab_size: usize) -> Vec<Option<usize>> {
    let count = buffer.line_count();
    let mut ends = vec![None; count];
    if count > MAX_FOLD_LINES {
        return ends;
    }
    let indent = |line: usize| -> Option<usize> {
        let mut width = 0;
        for c in buffer.rope().line(line).chars() {
            match c {
                ' ' => width += 1,
                '\t' => width += tab_size - width % tab_size.max(1),
                '\n' | '\r' => return None,
                _ => return Some(width),
            }
        }
        None
    };
    // 아직 끝을 모르는 (시작 줄, 들여쓰기). 덜 들여 쓴 줄이 오면 닫힌다.
    let mut open: Vec<(usize, usize)> = Vec::new();
    let mut last = 0;
    for line in 0..count {
        let Some(width) = indent(line) else {
            continue;
        };
        while let Some(&(start, at)) = open.last()
            && at >= width
        {
            open.pop();
            ends[start] = (last > start).then_some(last);
        }
        open.push((line, width));
        last = line;
    }
    for (start, _) in open {
        ends[start] = (last > start).then_some(last);
    }
    ends
}

/// 접어서 숨은 줄 구간들(겹치지 않고 차례대로).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Folded {
    hidden: Vec<Range<usize>>,
}

impl Folded {
    /// `folds`는 (접은 줄, 그 블록의 끝 줄). 블록 안의 줄들(시작 줄 다음부터 끝 줄까지)이 숨는다.
    pub fn new(folds: impl IntoIterator<Item = (usize, usize)>) -> Self {
        let mut ranges: Vec<Range<usize>> = folds
            .into_iter()
            .filter(|(start, end)| end > start)
            .map(|(start, end)| start + 1..end + 1)
            .collect();
        ranges.sort_by_key(|r| r.start);
        let mut hidden: Vec<Range<usize>> = Vec::new();
        for range in ranges {
            match hidden.last_mut() {
                Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
                _ => hidden.push(range),
            }
        }
        Self { hidden }
    }

    pub fn is_empty(&self) -> bool {
        self.hidden.is_empty()
    }

    pub fn is_hidden(&self, line: usize) -> bool {
        let i = self.hidden.partition_point(|r| r.end <= line);
        self.hidden.get(i).is_some_and(|r| r.contains(&line))
    }

    /// 이 줄 바로 다음부터 숨었는가(접힌 줄).
    pub fn is_folded(&self, line: usize) -> bool {
        self.hidden
            .binary_search_by_key(&(line + 1), |r| r.start)
            .is_ok()
    }

    /// 문서 줄이 보이는 화면 줄. 숨은 줄이면 그 블록을 접은 줄의 자리.
    pub fn row_of(&self, line: usize) -> usize {
        let mut row = line;
        for r in &self.hidden {
            if r.start > line {
                break;
            }
            row -= line.min(r.end - 1) + 1 - r.start;
        }
        row
    }

    /// 화면 줄에 보이는 문서 줄.
    pub fn line_of(&self, row: usize) -> usize {
        let mut line = row;
        for r in &self.hidden {
            if r.start > line {
                break;
            }
            line += r.end - r.start;
        }
        line
    }

    /// 문서 줄이 `lines`개일 때 화면 줄 수.
    pub fn rows(&self, lines: usize) -> usize {
        lines
            - self
                .hidden
                .iter()
                .map(|r| r.end.min(lines) - r.start.min(lines))
                .sum::<usize>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 들여쓰기로_접을_곳을_찾고_닫는_줄과_빈_줄은_끝이_아니다() {
        let text = "class A {\n    void f() {\n        x();\n\n    }\n\n    void g() {}\n}\n<a>\n\t<b/>\n</a>";
        let ends = fold_ends(&Buffer::new(text), 4);
        assert_eq!(ends[0], Some(6), "class: 닫는 줄 앞의 마지막 들여 쓴 줄");
        assert_eq!(ends[1], Some(2), "f: 빈 줄 3은 끝이 아니다");
        assert_eq!(ends[2], None);
        assert_eq!(ends[6], None, "한 줄짜리");
        assert_eq!(ends[8], Some(9), "탭 들여쓰기");
        assert_eq!(ends[10], None);
    }

    #[test]
    fn 숨은_줄을_빼고_문서_줄과_화면_줄을_오간다() {
        // 줄 0..10, 2를 접어 3..=5가, 4를 접어도(안쪽) 겹쳐 하나, 7을 접어 8이 숨는다.
        let folded = Folded::new([(7, 8), (2, 5), (4, 5)]);
        assert!(folded.is_folded(2) && folded.is_folded(7) && !folded.is_folded(4));
        assert!(folded.is_hidden(3) && folded.is_hidden(5) && !folded.is_hidden(6));
        let rows: Vec<usize> = (0..10).map(|l| folded.row_of(l)).collect();
        assert_eq!(rows, [0, 1, 2, 2, 2, 2, 3, 4, 4, 5]);
        let lines: Vec<usize> = (0..6).map(|r| folded.line_of(r)).collect();
        assert_eq!(lines, [0, 1, 2, 6, 7, 9]);
        assert_eq!(folded.rows(10), 6);
        assert_eq!(Folded::default().rows(3), 3);
    }
}
