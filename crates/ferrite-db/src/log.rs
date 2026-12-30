//! MyBatis 로그의 `Preparing:` 줄과 `Parameters:` 줄에서 값을 채운, 바로 실행할 SQL을 만든다.
//! 값이 하나라도 불확실하면 만들지 않는다. 엉뚱한 값이 든 UPDATE·DELETE를 실행하게 하면 안 된다.

use crate::lex::{Token, lex};

const PREPARING: &str = "Preparing:";
const PARAMETERS: &str = "Parameters:";

const NO_PREPARING: &str = "Preparing 줄부터 고르세요";
const CUT: &str = "SQL의 따옴표나 주석이 닫히지 않았습니다. Preparing 줄 전체를 고르세요";
const LINE_COMMENT: &str =
    "SQL에 -- 주석이 있습니다. 로그는 줄을 합치므로 주석이 어디서 끝나는지 알 수 없습니다";
const MISMATCH: &str = "SQL의 ?와 Parameters의 값이 맞지 않습니다. 두 줄을 모두 골랐는지, 로그에 값이 남지 않는 CLOB·BLOB이 있는지 보세요";

const NUMBERS: [&str; 8] = [
    "Integer",
    "Long",
    "Short",
    "Byte",
    "Double",
    "Float",
    "BigDecimal",
    "BigInteger",
];
/// 로그에 값이 그대로 남는 나머지 타입. 모르는 타입(`StringReader` 등)은 값이 아니라 객체 주소가 남는다.
const OTHERS: [&str; 9] = [
    "String",
    "Character",
    "Boolean",
    "Date",
    "Timestamp",
    "Time",
    "LocalDate",
    "LocalDateTime",
    "LocalTime",
];

/// 고른 글에 MyBatis가 남긴 SQL이 있는지.
pub fn has_sql(log: &str) -> bool {
    log.contains(PREPARING)
}

/// 로그에 든 문장마다 값을 채워 `;`로 잇는다. 하나라도 채울 수 없으면 그 까닭.
pub fn fill(log: &str) -> Result<String, &'static str> {
    let mut filled = Vec::new();
    let mut statement = None;
    // 아직 `Parameters:`를 만나지 못한 문장. 스레드 둘의 로그가 섞이면 여기서 값의 수가 어긋난다.
    let mut waiting = None;
    let mut start = 0;
    for line in log.split_inclusive('\n') {
        if let Some(at) = line.find(PREPARING) {
            if let Some(sql) = waiting.take() {
                filled.push(bind(sql, "")?);
            }
            statement = Some(line[at + PREPARING.len()..].trim());
            waiting = statement;
        } else if let Some(at) = line.find(PARAMETERS) {
            // 일괄 실행(BATCH)은 문장 하나에 `Parameters:`가 여러 줄이다.
            let sql = statement.ok_or(NO_PREPARING)?;
            filled.push(bind(sql, &log[start + at + PARAMETERS.len()..])?);
            waiting = None;
        }
        start += line.len();
    }
    if let Some(sql) = waiting {
        filled.push(bind(sql, "")?);
    }
    Ok(filled.join(";\n"))
}

fn bind(sql: &str, parameters: &str) -> Result<String, &'static str> {
    let lexed = lex(sql);
    if !lexed.complete {
        return Err(CUT);
    }
    // `--`부터는 끝까지 주석으로 읽히므로 마지막 낱말 뒤에 남는다.
    let end = lexed.tokens.last().map_or(0, |(_, range)| range.end);
    if sql[end..].contains("--") {
        return Err(LINE_COMMENT);
    }
    let marks = lexed
        .tokens
        .iter()
        .filter(|(t, _)| *t == Token::Symbol('?'));
    let marks: Vec<usize> = marks.map(|(_, range)| range.start).collect();
    let values = values(parameters).ok_or(MISMATCH)?;
    if values.len() != marks.len() {
        return Err(MISMATCH);
    }
    let mut filled = String::new();
    let mut from = 0;
    for (mark, (value, kind)) in marks.into_iter().zip(values) {
        filled.push_str(&sql[from..mark]);
        filled.push_str(&literal(value, kind));
        from = mark + 1;
    }
    filled.push_str(&sql[from..]);
    Ok(filled)
}

/// `hong(String), 3(Integer), null`을 값과 타입으로 나눈다(`null`의 타입은 빈 글). 값에는 쉼표·괄호·줄바꿈이
/// 있을 수 있어, 아는 타입 뒤에 `, `나 줄 끝이 와야 값이 끝난 것으로 본다.
fn values(text: &str) -> Option<Vec<(&str, &str)>> {
    let next = ["==>", "<==", PREPARING, PARAMETERS];
    let end = next.iter().filter_map(|mark| text.find(mark)).min();
    let mut rest = &text[..end.unwrap_or(text.len())];
    rest = rest.strip_prefix(' ').unwrap_or(rest);
    let mut values = Vec::new();
    if rest
        .lines()
        .next()
        .is_none_or(|line| line.trim().is_empty())
    {
        return Some(values);
    }
    let ends = |after: &str| {
        after.is_empty() || after.starts_with(", ") || after.starts_with(['\r', '\n'])
    };
    loop {
        let after = if let Some(after) = rest.strip_prefix("null").filter(|after| ends(after)) {
            values.push(("null", ""));
            after
        } else {
            let (value, kind, after) = rest.match_indices('(').find_map(|(open, _)| {
                let (kind, after) = rest[open + 1..].split_once(')')?;
                let known = NUMBERS.contains(&kind) || OTHERS.contains(&kind);
                (known && ends(after)).then_some((&rest[..open], kind, after))
            })?;
            values.push((value, kind));
            after
        };
        match after.strip_prefix(", ") {
            Some(more) => rest = more,
            None => return Some(values),
        }
    }
}

fn literal(value: &str, kind: &str) -> String {
    let only = |more: &str| {
        value
            .chars()
            .all(|c| c.is_ascii_digit() || more.contains(c))
    };
    match kind {
        "" => "NULL".into(),
        "Boolean" => value.to_uppercase(),
        // `A-?`에 음수를 그대로 넣으면 `--`가 되어 뒤가 모두 주석이 된다.
        _ if NUMBERS.contains(&kind) && value.starts_with('-') => format!("({value})"),
        _ if NUMBERS.contains(&kind) => value.into(),
        "Date" | "LocalDate" if only("-") => format!("DATE '{value}'"),
        "Timestamp" | "LocalDateTime" if only("-:. T") => {
            let value = value.replace('T', " ");
            let value = value.strip_suffix(".0").unwrap_or(&value);
            // `LocalDateTime`은 0초를 적지 않는다.
            let seconds = if value.len() == "2026-12-30 10:00".len() {
                ":00"
            } else {
                ""
            };
            format!("TIMESTAMP '{value}{seconds}'")
        }
        _ => format!("'{}'", value.replace('\'', "''")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(sql: &str, parameters: &str) -> Result<String, &'static str> {
        fill(&format!(
            "10:00:01 DEBUG [UserDAO.list] ==>  Preparing: {sql}\n10:00:01 DEBUG [UserDAO.list] ==> Parameters: {parameters}\n10:00:01 DEBUG [UserDAO.list] <==      Total: 1\n"
        ))
    }

    #[test]
    fn 로그의_값을_타입에_맞게_채운다() {
        for (parameters, expected) in [
            ("hong(String)", "'hong'"),
            ("O'Neil(String)", "'O''Neil'"),
            ("(String)", "''"),
            ("null", "NULL"),
            ("null(String)", "'null'"),
            ("3(Integer)", "3"),
            ("-1.5(BigDecimal)", "(-1.5)"),
            ("true(Boolean)", "TRUE"),
            ("2026-12-30(Date)", "DATE '2026-12-30'"),
            (
                "2026-12-30 10:00:00.0(Timestamp)",
                "TIMESTAMP '2026-12-30 10:00:00'",
            ),
            (
                "2026-12-30 10:00:00.05(Timestamp)",
                "TIMESTAMP '2026-12-30 10:00:00.05'",
            ),
            (
                "2026-12-30T10:00(LocalDateTime)",
                "TIMESTAMP '2026-12-30 10:00:00'",
            ),
            ("10:00:00(Time)", "'10:00:00'"),
            // 값 안의 쉼표·괄호·물음표·줄바꿈.
            ("가, 나(다), 라?(String)", "'가, 나(다), 라?'"),
            ("a(String),b(String)", "'a(String),b'"),
            ("첫 줄\n둘째 줄(String)", "'첫 줄\n둘째 줄'"),
        ] {
            let expected = format!("SELECT * FROM T WHERE A = {expected}");
            assert_eq!(one("SELECT * FROM T WHERE A = ?", parameters), Ok(expected));
        }
        // 글자 값과 주석의 `?`는 자리가 아니다.
        assert_eq!(
            one(
                "SELECT '?' /* ? */ FROM T WHERE A=? AND B=?",
                "a(String), null"
            ),
            Ok("SELECT '?' /* ? */ FROM T WHERE A='a' AND B=NULL".into())
        );
        assert_eq!(one("SELECT 1", ""), Ok("SELECT 1".into()));
    }

    #[test]
    fn 여러_문장과_일괄_실행을_차례로_잇는다() {
        let log = "==>  Preparing: SELECT 1\n==>  Preparing: DELETE FROM T WHERE A = ?\r\n==> Parameters: 1(Long)\r\n==> Parameters: 2(Long)";
        let expected = "SELECT 1;\nDELETE FROM T WHERE A = 1;\nDELETE FROM T WHERE A = 2";
        assert_eq!(fill(log), Ok(expected.into()));
    }

    #[test]
    fn 값이_불확실하면_만들지_않고_까닭을_알린다() {
        let sql = "DELETE FROM T WHERE A = ? AND B = ?";
        for parameters in [
            "",
            "1(Integer)",
            "1(Integer), 2(Integer), 3(Integer)",
            "1(Integer), java.io.StringReader@1f2e(StringReader)",
            "1(Integer), 잘린 값",
            // 값에 든 글이 로그의 모양과 같으면 어디서 끊을지 알 수 없다.
            "가(String), 나(String), 2(Integer)",
        ] {
            assert_eq!(one(sql, parameters), Err(MISMATCH), "{parameters}");
        }
        assert_eq!(
            one("DELETE FROM T -- 모두 WHERE A = 1", ""),
            Err(LINE_COMMENT)
        );
        assert_eq!(one("SELECT 'a", ""), Err(CUT));
        assert_eq!(fill("==> Parameters: 1(Integer)"), Err(NO_PREPARING));
        // 잘린 값이 다음 로그의 값까지 삼키지 않는다.
        let cut = "Preparing: DELETE FROM A WHERE X = ?\nParameters: 잘린 값\n<==    Updates: 1\n다른 로그 1(Long)";
        assert_eq!(fill(cut), Err(MISMATCH));
        // 두 스레드의 로그가 섞였다.
        let mixed = "Preparing: DELETE FROM A WHERE X = ?\nPreparing: DELETE FROM B WHERE X = ?\nParameters: 1(Long)\nParameters: 2(Long)";
        assert_eq!(fill(mixed), Err(MISMATCH));
    }
}
