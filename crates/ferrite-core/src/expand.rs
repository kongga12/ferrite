//! 선택 넓히기: 지금 고른 곳을 감싸는 가장 작은 덩어리(낱말, 문자열·괄호 안, 구문, 문서 전체)를 찾는다.
//! 구문은 강조에 쓰는 트리에서 얻고, 트리가 나누지 않는 글(주석, 매퍼의 SQL, 트리 없는 문서)에서는
//! 괄호와 줄로 넓힌다.

use std::ops::Range;

use ropey::Rope;

use crate::buffer::{Buffer, is_word};
use crate::syntax::Syntax;

/// `range`(문자)를 한 단계 넓힌 범위. 문서 전체면 그대로다. `syntax`는 버퍼와 맞춰져 있어야 한다
/// ([`Syntax::update`]).
pub fn expand(buffer: &Buffer, syntax: Option<&Syntax>, range: Range<usize>) -> Range<usize> {
    let rope = buffer.rope();
    let whole = 0..rope.len_chars();
    let bytes = rope.char_to_byte(range.start)..rope.char_to_byte(range.end);
    let (nodes, text) = syntax.map_or((Vec::new(), None), |s| s.enclosing(rope, &bytes));
    let to_chars = |r: Range<usize>| rope.byte_to_char(r.start)..rope.byte_to_char(r.end);

    let mut found: Vec<Range<usize>> = nodes.into_iter().map(to_chars).collect();
    found.extend(word(rope, &range));
    let text = match syntax {
        Some(_) => text.map(to_chars),
        None => Some(whole.clone()),
    };
    if let Some(text) = text {
        let inside = |r: &Range<usize>| text.start <= r.start && r.end <= text.end;
        found.extend(brackets(buffer, &range).into_iter().filter(inside));
        let first = rope.line_to_char(rope.char_to_line(range.start));
        let last = rope.line_to_char(rope.char_to_line(range.end) + 1);
        found.push(trim(rope, first.max(text.start)..last.min(text.end)));
    }
    found
        .into_iter()
        .filter(|r| r.start <= range.start && range.end <= r.end && r.len() > range.len())
        .min_by_key(Range::len)
        .unwrap_or(whole)
}

/// 앞뒤 빈칸을 뺀 범위.
pub(crate) fn trim(rope: &Rope, range: Range<usize>) -> Range<usize> {
    let blank = |c: &char| c.is_whitespace();
    let slice = rope.slice(range.clone());
    let start = range.start + slice.chars().take_while(blank).count();
    let end = range.end
        - slice
            .chars_at(range.len())
            .reversed()
            .take_while(blank)
            .count();
    start..end.max(start)
}

/// `range`가 든(커서면 닿은) 낱말.
fn word(rope: &Rope, range: &Range<usize>) -> Option<Range<usize>> {
    if !rope.slice(range.clone()).chars().all(is_word) {
        return None;
    }
    let before = rope.chars_at(range.start).reversed();
    let after = rope.chars_at(range.end);
    let start = range.start - before.take_while(|&c| is_word(c)).count();
    let end = range.end + after.take_while(|&c| is_word(c)).count();
    Some(start..end)
}

/// `range`를 감싸는 괄호마다 안쪽(앞뒤 빈칸 빼고)과 괄호까지. MyBatis의 `#{}`·`${}`는 앞 기호까지 한
/// 덩어리다.
fn brackets(buffer: &Buffer, range: &Range<usize>) -> Vec<Range<usize>> {
    let rope = buffer.rope();
    let mut found = Vec::new();
    for (open, close) in [('(', ')'), ('[', ']'), ('{', '}')] {
        let mut from = range.start;
        while let Some(start) = buffer.bracket_match(from, open, close, false) {
            from = start;
            let Some(end) = buffer.bracket_match(start, open, close, true) else {
                continue;
            };
            if end < range.end {
                continue;
            }
            found.push(trim(rope, start + 1..end));
            let sign = open == '{' && start > 0 && matches!(rope.char(start - 1), '#' | '$');
            found.push(start - usize::from(sign)..end + 1);
            break;
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::Lang;

    /// `|`에 커서를 두고 끝까지 넓힌 단계마다의 글.
    fn steps(lang: Option<Lang>, marked: &str) -> Vec<String> {
        let at = marked.chars().position(|c| c == '|').expect("커서 표시");
        let text = marked.replacen('|', "", 1);
        let mut buffer = Buffer::new(&text);
        buffer.set_track_syntax_edits(lang.is_some());
        let syntax = lang.map(|l| {
            let mut syntax = Syntax::new(l).unwrap();
            syntax.update(&mut buffer);
            syntax
        });
        buffer.move_to(at, false);
        let mut found = Vec::new();
        while buffer.grow_selections(|b, r| expand(b, syntax.as_ref(), r)) {
            found.push(buffer.selected_text());
        }
        found
    }

    /// 넓힌 단계가 앞에서부터 `expected`와 같다. 끝은 늘 문서 전체다.
    fn check(lang: Option<Lang>, marked: &str, expected: &[&str]) {
        let found = steps(lang, marked);
        let shown = &found[..expected.len().min(found.len())];
        assert_eq!(shown, expected, "{lang:?} {marked}");
        assert_eq!(found.last(), Some(&marked.replacen('|', "", 1)));
    }

    #[test]
    fn java는_문자열_인자_문장_블록으로_넓힌다() {
        let call = r#"log.info("사용자 가입", id)"#;
        let text =
            "class A {\n  void f() {\n    log.info(\"사용자 가|입\", id);\n    b();\n  }\n}\n";
        check(
            Some(Lang::Java),
            text,
            &[
                "가입",
                "사용자 가입",
                "\"사용자 가입\"",
                "\"사용자 가입\", id",
                "(\"사용자 가입\", id)",
                call,
                &format!("{call};"),
                &format!("{call};\n    b();"),
                &format!("{{\n    {call};\n    b();\n  }}"),
                &format!("void f() {{\n    {call};\n    b();\n  }}"),
            ],
        );
        // 빈 괄호 안의 커서와, 주석 안의 괄호.
        check(
            Some(Lang::Java),
            "class A { int a = f(|); }",
            &["()", "f()", "a = f()", "int a = f();"],
        );
        check(
            Some(Lang::Java),
            "class A {\n  // 첫 (안쪽 낱|말) 설명\n  int a;\n}",
            &[
                "낱말",
                "안쪽 낱말",
                "(안쪽 낱말)",
                "// 첫 (안쪽 낱말) 설명",
                "// 첫 (안쪽 낱말) 설명\n  int a;",
            ],
        );
    }

    #[test]
    fn 글_안의_괄호와_줄은_그_글을_벗어나지_않는다() {
        // 앞 문자열의 여는 괄호와 짝짓지 않는다.
        check(
            Some(Lang::Java),
            r#"class A { int a = f("(", "bc|) x y z w"); }"#,
            &["bc", "bc) x y z w", r#""bc) x y z w""#],
        );
        check(
            Some(Lang::Java),
            "class A { int a; /* 첫 낱|말\n  둘째 줄 말 */ }",
            &["낱말", "/* 첫 낱말", "/* 첫 낱말\n  둘째 줄 말 */"],
        );
        // 고른 곳이 안쪽 괄호를 걸치면 그 바깥 괄호로 넓힌다.
        let buffer = Buffer::new("x ((a b) c) y");
        assert_eq!(expand(&buffer, None, 6..10), 3..10);
    }

    #[test]
    fn 매퍼는_파라미터_괄호_줄_문장_전체로_넓힌다() {
        let sql =
            "SELECT ID\n   FROM T\n  WHERE (ID = #{user.id} AND A &lt; 3)\n  <if test=\"a\">X</if>";
        let text = format!("<mapper>\n<select id=\"find\">\n  {sql}\n</select>\n</mapper>\n");
        check(
            Some(Lang::Xml),
            &text.replace("us", "us|"),
            &[
                "user",
                "user.id",
                "#{user.id}",
                "ID = #{user.id} AND A &lt; 3",
                "(ID = #{user.id} AND A &lt; 3)",
                "WHERE (ID = #{user.id} AND A &lt; 3)",
                sql,
                &format!("<select id=\"find\">\n  {sql}\n</select>"),
            ],
        );
        check(
            Some(Lang::Xml),
            "<a>\n<select id=\"fi|nd user\">x</select>\n</a>",
            &[
                "find",
                "find user",
                "\"find user\"",
                "id=\"find user\"",
                "<select id=\"find user\">",
                "<select id=\"find user\">x</select>",
            ],
        );
    }

    #[test]
    fn jsp는_구간_안을_먼저_넓히고_html로_나간다() {
        check(
            Some(Lang::Jsp),
            "<ul>\n<% if (li|st != null) { %>\n<li>a</li>\n<% } %>\n</ul>\n",
            &[
                "list",
                "list != null",
                "(list != null)",
                "if (list != null) {",
                "<% if (list != null) { %>",
                "<% if (list != null) { %>\n<li>a</li>\n<% } %>",
            ],
        );
        check(
            Some(Lang::Jsp),
            "<ul><li class=\"on ${row.na|me}\">님</li></ul>\n",
            &[
                "name",
                "row.name",
                "${row.name}",
                "on ${row.name}",
                "\"on ${row.name}\"",
                "class=\"on ${row.name}\"",
                "<li class=\"on ${row.name}\">",
                "<li class=\"on ${row.name}\">님</li>",
            ],
        );
    }

    #[test]
    fn jsp_구간_밖에서_시작한_java_구문은_건너뛴다() {
        check(
            Some(Lang::Jsp),
            "<p><% if (x) { %>y<% }| someLongCallName(1, 2, 3); %></p>",
            &[
                "} someLongCallName(1, 2, 3);",
                "<% } someLongCallName(1, 2, 3); %>",
            ],
        );
        check(
            Some(Lang::Jsp),
            "<p>${fn:length(li|st) > 0}</p>",
            &[
                "list",
                "(list)",
                "fn:length(list) > 0",
                "${fn:length(list) > 0}",
            ],
        );
    }

    #[test]
    fn 다른_언어와_구문을_모르는_글도_넓힌다() {
        check(
            Some(Lang::Sql),
            "SELECT A FROM T WHERE A = ' x |y' AND B = 1;\n",
            &["y", " x y", "' x y'", "A = ' x y'"],
        );
        check(
            Some(Lang::JavaScript),
            "$(function () { a('cl|ick'); });\n",
            &["click", "'click'", "('click')", "a('click')", "a('click');"],
        );
        check(
            Some(Lang::Yaml),
            "server:\n  port: 80|80\n",
            &["8080", "port: 8080", "server:\n  port: 8080"],
        );
        check(
            None,
            "첫 줄\n  둘째 (안 [쪽| 말]) ( 끝  \n셋째\n",
            &[
                "쪽",
                "쪽 말",
                "[쪽 말]",
                "안 [쪽 말]",
                "(안 [쪽 말])",
                "둘째 (안 [쪽 말]) ( 끝",
            ],
        );
        assert!(steps(None, "|").is_empty());
    }

    #[test]
    fn 넓힌_만큼_되돌리고_옮기거나_고치면_잊는다() {
        let grow = |b: &mut Buffer| b.grow_selections(|b, r| expand(b, None, r));
        let mut buffer = Buffer::new("(가 나) (다 라)");
        assert!(!buffer.shrink_selections());
        buffer.move_to(1, false);
        buffer.toggle_cursor(7);
        assert!(grow(&mut buffer) && grow(&mut buffer));
        assert_eq!(buffer.selected_text(), "가 나\n다 라");
        // 두 괄호가 한 줄로 합쳐져도 되돌리면 다시 둘이다.
        assert!(grow(&mut buffer) && grow(&mut buffer));
        assert_eq!(buffer.selected_text(), "(가 나) (다 라)");
        assert!(!grow(&mut buffer));
        for expected in ["(가 나)\n(다 라)", "가 나\n다 라", "가\n다", ""] {
            assert!(buffer.shrink_selections());
            assert_eq!(buffer.selected_text(), expected);
        }
        assert_eq!(buffer.selections().count(), 2);
        assert!(!buffer.shrink_selections());

        // 커서를 옮겼다가 다시 넓히면 옮긴 자리까지만 되돌린다.
        assert!(grow(&mut buffer));
        buffer.move_to(3, false);
        assert!(!buffer.shrink_selections());
        assert!(grow(&mut buffer) && buffer.shrink_selections());
        assert_eq!(buffer.selection(), crate::buffer::Selection::caret(3));
        assert!(!buffer.shrink_selections());

        // 고치면 자리가 어긋나므로 잊는다.
        assert!(grow(&mut buffer));
        let selection = buffer.selection();
        buffer.insert("바 사 아 자", std::time::Instant::now());
        buffer.set_selection(selection);
        assert!(!buffer.shrink_selections());
    }
}
