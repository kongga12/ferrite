//! 터미널이나 디버그 출력에 찍힌 줄에서 소스 자리(스택 트레이스, 컴파일 오류, JSP·매퍼 오류)를 찾는다. 파일이 실제로 있는지는
//! 보지 않는다. 여는 쪽이 [`crate::test_report::resolve`]로 찾는다.

use std::ops::Range;
use std::sync::LazyLock;

use regex::{Captures, Regex};

use crate::test_report::{Frame, frame_in};

/// Jasper가 알리는 JSP의 줄. Tomcat 판마다 글이 다르다(`JSP page /WEB-INF/a.jsp at line 12`,
/// `[/WEB-INF/a.jsp] at line [12]`).
static JSP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([^\s\[\]]+\.(?:jspf?|jspx|tag[fx]?))\]? at line:? \[?(\d+)").unwrap()
});
/// MyBatis가 알리는 매퍼. 줄은 알려 주지 않는다.
static MAPPER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"The error may exist in (?:file \[([^\]]+\.xml)|([^\s\]]+\.xml))").unwrap()
});
/// 컴파일러와 도구가 두루 쓰는 꼴: `경로:줄`(javac·Gradle·cargo·gcc·Node), `경로:[줄,칸]`(Maven), `경로(줄,칸)`(tsc·
/// MSVC). 빈칸이 든 경로는 어디서 시작하는지 알 수 없어 찾지 않는다.
static PLACE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"((?:/?\b[A-Za-z]:[\\/])?[^\s:()\[\]{}"'<>|*?,;=]+\.[A-Za-z][A-Za-z0-9]{0,9})(?::\[?(\d+)|\((\d+)(?:,\d+)?\))"#,
    )
    .unwrap()
});

/// 줄 안의 소스 자리와 그 글자 범위(바이트).
pub fn links(text: &str) -> Vec<(Range<usize>, Frame)> {
    let mut links: Vec<_> = if let Some(found) = frame_in(text) {
        vec![found]
    } else if let Some(c) = JSP.captures(text) {
        place(text, &c, &[1], &[2]).into_iter().collect()
    } else if let Some(c) = MAPPER.captures(text) {
        place(text, &c, &[1, 2], &[]).into_iter().collect()
    } else {
        PLACE
            .captures_iter(text)
            .filter_map(|c| place(text, &c, &[1], &[2, 3]))
            .collect()
    };
    // `\\서버\공유`는 있는지 보기만 해도 그 서버에 로그인 정보를 보낸다. 출력에 적힌 서버로는 가지 않는다.
    links.retain(|(_, frame)| !frame.file.starts_with(['/', '\\']) || !is_remote(&frame.file));
    links
}

fn is_remote(file: &str) -> bool {
    file.chars().nth(1).is_some_and(|c| c == '/' || c == '\\')
}

fn place(
    text: &str,
    captures: &Captures<'_>,
    files: &[usize],
    lines: &[usize],
) -> Option<(Range<usize>, Frame)> {
    let first = |groups: &[usize]| groups.iter().find_map(|&i| captures.get(i));
    let file = first(files)?;
    let line = first(lines);
    let name = file.as_str();
    // Kotlin은 `file:///home/a/B.kt:3`으로 적는다. Maven은 Windows 경로 앞에도 `/`를 붙인다(`/D:/a/B.java`).
    let name = match name.strip_prefix("//") {
        Some(path) if path.starts_with('/') && text[..file.start()].ends_with("file:") => path,
        _ => name,
    };
    let name = match name.strip_prefix('/') {
        Some(path) if path.as_bytes().get(1) == Some(&b':') => path,
        _ => name,
    };
    Some((
        file.start()..line.unwrap_or(file).end(),
        Frame {
            text: text.trim().to_owned(),
            file: name.to_owned(),
            line: line.map_or(Some(1), |l| l.as_str().parse().ok())?,
            class: None,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str) -> Vec<(&str, String, u32)> {
        links(text)
            .into_iter()
            .map(|(range, frame)| (&text[range], frame.file, frame.line))
            .collect()
    }

    #[test]
    fn 스택과_컴파일_오류의_자리를_찾는다() {
        for (text, shown, file, line) in [
            (
                "\tat egov.board.BoardServiceImpl.select(BoardServiceImpl.java:42) ~[classes/:na]",
                "BoardServiceImpl.java:42",
                "BoardServiceImpl.java",
                42,
            ),
            (
                "[ERROR] /D:/works/board/src/한글/Board.java:[12,8] cannot find symbol",
                "/D:/works/board/src/한글/Board.java:[12",
                "D:/works/board/src/한글/Board.java",
                12,
            ),
            (
                "[ERROR] /home/me/board/src/Board.java:[12,8] cannot find symbol",
                "/home/me/board/src/Board.java:[12",
                "/home/me/board/src/Board.java",
                12,
            ),
            (
                r"D:\works\board\src\Board.java:7: error: ';' expected",
                r"D:\works\board\src\Board.java:7",
                r"D:\works\board\src\Board.java",
                7,
            ),
            (
                "e: file:///D:/a/B.kt:3:5 Unresolved reference",
                "/D:/a/B.kt:3",
                "D:/a/B.kt",
                3,
            ),
            (
                "e: file:///home/a/B.kt:3:5 Unresolved reference",
                "///home/a/B.kt:3",
                "/home/a/B.kt",
                3,
            ),
            (
                "  --> src/main.rs:12:5",
                "src/main.rs:12",
                "src/main.rs",
                12,
            ),
            (
                "src/app.ts(9,3): error TS2304: Cannot find name",
                "src/app.ts(9",
                "src/app.ts",
                9,
            ),
            (
                "    at main (C:\\a\\app.js:5:11)",
                "C:\\a\\app.js:5",
                "C:\\a\\app.js",
                5,
            ),
            (
                "  File \"/srv/my app/run.py\", line 8, in main",
                "/srv/my app/run.py\", line 8",
                "/srv/my app/run.py",
                8,
            ),
        ] {
            assert_eq!(found(text), [(shown, file.to_owned(), line)], "{text}");
        }
    }

    #[test]
    fn jsp와_매퍼_오류의_자리를_찾는다() {
        for text in [
            "org.apache.jasper.JasperException: An exception occurred processing [/WEB-INF/jsp/list.jsp] at line [31]",
            "An exception occurred processing JSP page /WEB-INF/jsp/list.jsp at line 31",
        ] {
            let links = found(text);
            assert_eq!(links.len(), 1, "{text}");
            assert_eq!(
                (links[0].1.as_str(), links[0].2),
                ("/WEB-INF/jsp/list.jsp", 31)
            );
        }
        assert_eq!(
            found(r"### The error may exist in file [D:\my work\Board_SQL.xml]"),
            [(
                r"D:\my work\Board_SQL.xml",
                r"D:\my work\Board_SQL.xml".to_owned(),
                1
            )]
        );
        assert_eq!(
            found("### The error may exist in egovframework/mapper/Board_SQL.xml"),
            [(
                "egovframework/mapper/Board_SQL.xml",
                "egovframework/mapper/Board_SQL.xml".to_owned(),
                1
            )]
        );
    }

    #[test]
    fn 한_줄의_자리를_모두_찾고_주소와_다른_서버는_뺀다() {
        assert_eq!(found("a.java:1 b.xml:2").len(), 2);
        for text in [
            "Tomcat started on http://example.com:8080/board",
            "listening on 127.0.0.1:8080",
            r"\\server\share\Board.java:3: error",
            "//server/share/Board.java:3: error",
            r#"File "\\server\share\a.py", line 3"#,
            "2026-12-22 10:15:30 INFO",
        ] {
            assert_eq!(found(text), [], "{text}");
        }
    }
}
