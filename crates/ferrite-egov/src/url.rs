//! 화면(JSP)과 `redirect:`·`forward:`에 적은 요청 주소를 컨트롤러의 요청 매핑과 맞춘다.

use std::ops::Range;

use ferrite_core::jsp;

/// 주소와 매핑이 맞은 정도. 앞의 것이 더 잘 맞은 것이다.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rank {
    /// 글자까지 같다(매핑에 없는 확장자 `.do`는 붙어 있어도 된다).
    Exact,
    /// 경로 변수(`{id}`)·`*`나 주소 속 EL(`${type}`) 자리가 있다.
    Pattern,
    /// 주소 앞에 컨텍스트 경로가 하나 더 있다(`/app/member/list.do`).
    Context,
    /// 상대 주소라(`list.do`, `../member/list.do`) 매핑의 뒷부분과 같다.
    Relative,
}

/// 컨트롤러로 보낼 주소. 쿼리·호스트·앞의 EL은 뗐다.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Address {
    segments: Vec<String>,
    /// `/`로 시작하거나 앞에 호스트·컨텍스트 경로 EL이 있었다.
    pub absolute: bool,
}

/// 주소를 끊는 글자. 그래서 속성값, 스크립트 문자열, `<%= … %>` 뒤가 모두 된다.
fn ends(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>')
}

/// 화면(JSP)과 스크립트(`.js`)에서 쓰는 주소 모두와 그 바이트 범위. 본문의 글과 태그 이름(`</list>`)은 주소가 아니므로 따옴표 안,
/// `<%= … %>` 뒤, 따옴표 없는 속성값만 본다. JSP 주석은 뺀다(HTML 주석은 옛 스크립트를 감싸는 데 쓰여 본다).
pub fn addresses(text: &str) -> Vec<(Address, Range<usize>)> {
    let comments: Vec<Range<usize>> = jsp::regions(text)
        .into_iter()
        .filter(|r| r.kind == jsp::Kind::Comment)
        .map(|r| r.range)
        .collect();
    let mut found = Vec::new();
    let mut start = 0;
    let mut before = ' ';
    for (end, next) in text.char_indices().chain([(text.len(), ' ')]) {
        if !ends(next) {
            continue;
        }
        let token = &text[start..end];
        if (matches!(before, '"' | '\'' | '`')
            || text[..start].ends_with("%>")
            || token.contains('='))
            && !comments.iter().any(|c| c.contains(&start))
            && let Some(address) = parse(token)
        {
            found.push((address, start..end));
        }
        start = end + next.len_utf8();
        before = next;
    }
    found
}

/// 커서가 든 주소.
pub fn address_at(text: &str, offset: usize) -> Option<Address> {
    let offset = offset.min(text.len());
    let start = text[..offset].rfind(ends).map_or(0, |i| {
        i + text[i..].chars().next().map_or(0, char::len_utf8)
    });
    let end = text[offset..].find(ends).map_or(text.len(), |i| offset + i);
    parse(&text[start..end])
}

/// 주소 글 하나를 읽는다. 주소로 볼 수 없으면(낱말 하나 등) None.
pub fn parse(text: &str) -> Option<Address> {
    let text = ["redirect:", "forward:"]
        .iter()
        .find_map(|p| text.strip_prefix(p))
        .unwrap_or(text);
    let mut rest = text;
    let mut absolute = false;
    // 컨텍스트 경로를 담은 EL(`${pageContext.request.contextPath}/…`, `${ctx}/…`).
    while let Some(inner) = rest.strip_prefix("${").or_else(|| rest.strip_prefix("#{")) {
        rest = &inner[inner.find('}')? + 1..];
        absolute = true;
    }
    if let Some((_, after)) = rest.split_once("://") {
        rest = after.find('/').map_or("", |i| &after[i..]);
        absolute = true;
    }
    let rest = rest.split(['?', '#', ';']).next().unwrap_or_default();
    // 따옴표 없는 속성(`href=/x.do`).
    let rest = rest.rsplit('=').next().unwrap_or_default();
    absolute |= rest.starts_with('/');
    let segments: Vec<String> = rest
        .split('/')
        .filter(|s| !s.is_empty() && !matches!(*s, "." | ".."))
        .map(str::to_owned)
        .collect();
    // 상대 주소 하나는 `list.do`처럼 확장자가 있어야 주소로 본다.
    let plausible = match &segments[..] {
        [] => false,
        [one] => absolute || one.contains('.'),
        _ => true,
    };
    plausible.then_some(Address { segments, absolute })
}

impl Address {
    /// 이 주소가 매핑(`/member/{id}.do`)으로 가는가.
    pub fn matches(&self, mapping: &str) -> Option<Rank> {
        let mapping: Vec<&str> = mapping.split('/').filter(|s| !s.is_empty()).collect();
        let (ours, theirs) = (&self.segments[..], &mapping[..]);
        if theirs.is_empty() {
            return None;
        }
        if !self.absolute {
            let skip = theirs.len().checked_sub(ours.len())?;
            return segments_match(ours, &theirs[skip..]).map(|_| Rank::Relative);
        }
        match ours.len().checked_sub(theirs.len())? {
            0 => segments_match(ours, theirs),
            1 => segments_match(&ours[1..], theirs).map(|_| Rank::Context),
            _ => None,
        }
    }
}

/// 조각마다 맞는가. 자리(`{id}`·`*`·EL)로만 맞은 것은 아무 주소나 맞으므로 글자가 같은 조각이 하나는 있어야 한다.
fn segments_match(ours: &[String], theirs: &[&str]) -> Option<Rank> {
    let last = theirs.len() - 1;
    let mut rank = Rank::Exact;
    let mut literal = false;
    for (i, (our, their)) in ours.iter().zip(theirs).enumerate() {
        // `@RequestMapping("/member/list")`는 `*.do`로 받는 서블릿에서 `/member/list.do`를 처리한다.
        let stem = our.rsplit_once('.').map(|(stem, _)| stem);
        if our == their || (i == last && !their.contains('.') && stem == Some(*their)) {
            literal = true;
        } else if our.contains("${") || fits(our, their) {
            rank = Rank::Pattern;
        } else {
            return None;
        }
    }
    literal.then_some(rank)
}

/// 자리가 든 매핑 조각(`{id}.do`, `view-{no}`, `*.do`)에 맞는가.
fn fits(our: &str, their: &str) -> bool {
    let (Some(open), Some(close)) = (their.find(['{', '*']), their.rfind(['}', '*'])) else {
        return false;
    };
    let (before, after) = (&their[..open], &their[close + 1..]);
    our.len() >= before.len() + after.len() && our.starts_with(before) && our.ends_with(after)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `|` 자리의 주소가 매핑과 맞은 정도.
    fn rank(marked: &str, mapping: &str) -> Option<Rank> {
        let offset = marked.find('|').unwrap();
        address_at(&marked.replace('|', ""), offset)?.matches(mapping)
    }

    #[test]
    fn 화면에_적는_여러_모양의_주소를_매핑과_맞춘다() {
        let list = "/member/list.do";
        for exact in [
            "<form action=\"/mem|ber/list.do\">",
            "<a href=\"<c:url value='/member/li|st.do'/>\">",
            "<a href=\"${pageContext.request.contextPath}/member|/list.do?page=1\">",
            "<a href=\"${pageCon|text.request.contextPath}/member/list.do\">",
            "<a href=\"<%= request.getContextPath() %>/member/|list.do\">",
            "$.ajax({ url: \"/member/list.do?id|=\" + id, type: 'post' });",
            "location.href = '/member/list.do;jsessionid=1|';",
            "<a href=/member/li|st.do>",
            "window.open(`/member/list.do#|top`)",
            "return \"redirect:/mem|ber/list.do\";",
            "\"https://example.com:8080/member/|list.do\"",
        ] {
            assert_eq!(rank(exact, list), Some(Rank::Exact), "{exact}");
        }
        // 확장자 없이 쓴 매핑은 `.do` 주소를 받는다. 거꾸로는 아니다.
        assert_eq!(
            rank("'/member/li|st.do'", "/member/list"),
            Some(Rank::Exact)
        );
        assert_eq!(rank("'/member/li|st'", list), None);
        // 컨텍스트 경로, 상대 주소.
        assert_eq!(rank("'/app/member/li|st.do'", list), Some(Rank::Context));
        assert_eq!(rank("'/a/b/member/li|st.do'", list), None);
        assert_eq!(rank("'li|st.do'", list), Some(Rank::Relative));
        assert_eq!(rank("'../member/li|st.do'", list), Some(Rank::Relative));
        assert_eq!(
            rank("'/li|st.do'", list),
            None,
            "절대 주소는 뒷부분만으로 맞추지 않는다"
        );
    }

    #[test]
    fn 경로_변수와_el_자리는_글자가_같은_조각이_있을_때만_맞춘다() {
        let pattern = Some(Rank::Pattern);
        assert_eq!(rank("'/member/1|2.do'", "/member/{id}.do"), pattern);
        assert_eq!(
            rank("'/member/|${vo.id}/edit.do'", "/member/{id}/edit.do"),
            pattern
        );
        assert_eq!(rank("'/${type|}/list.do'", "/member/list.do"), pattern);
        // 맨 앞의 EL은 컨텍스트 경로다.
        assert_eq!(rank("'${ctx}/li|st.do'", "/member/list.do"), None);
        assert_eq!(rank("'/member/li|st.do'", "/member/*.do"), pattern);
        assert_eq!(rank("'/member/li|st.do'", "/member/{id}.json"), None);
        assert_eq!(
            rank("'/images/lo|go.png'", "/{a}/{b}"),
            None,
            "아무 주소나 맞는 매핑"
        );
        // 주소가 아닌 글.
        for text in [
            "var li|st = 1;",
            "${vo.na|me}",
            "class=\"bt|n\"",
            "|",
            "'  |  '",
        ] {
            assert_eq!(rank(text, "/member/list.do"), None, "{text}");
        }
        assert_eq!(
            rank("'회원/목|록.do'", "/회원/목록.do"),
            Some(Rank::Relative),
            "한글 주소"
        );
    }

    #[test]
    fn 화면에서_쓰는_주소만_모으고_본문의_글과_jsp_주석은_뺀다() {
        let text = "<%-- <a href='/old.do'> --%>\n<form action=\"<c:url value='/member/save.do'/>\">\n\
                    <a href=<%= ctx %>/a/b.do>회원/목록 /plain/text.do</a></form>\n\
                    <a href=/bare/x.do></a><script>$.get('/member/list.do?page=' + p);</script>";
        let found = addresses(text);
        let found: Vec<&str> = found.iter().map(|(_, at)| &text[at.clone()]).collect();
        assert_eq!(
            found,
            [
                "/member/save.do",
                "/a/b.do",
                "href=/bare/x.do",
                "/member/list.do?page="
            ]
        );
    }
}
