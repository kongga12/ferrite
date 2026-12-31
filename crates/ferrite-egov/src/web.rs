//! 웹 애플리케이션 구조: 웹 루트(`WEB-INF`가 있는 폴더), JSP include 경로, Spring 뷰 리졸버의
//! 접두사·접미사, `web.xml`의 taglib 매핑. JSP 이동과 taglib 찾기에 쓴다.

use std::ops::Range;
use std::path::{Path, PathBuf};

use ferrite_core::jsp::{self, Kind};

use crate::jsp::{attribute, attribute_range};

/// include 경로를 받는 (태그, 속성). 지시자 `<%@ include file %>`는 따로 본다.
const INCLUDE_TAGS: [(&str, &str); 3] = [
    ("jsp:include", "page"),
    ("jsp:forward", "page"),
    ("c:import", "url"),
];

/// 메시지 키를 받는 (태그, 속성).
const MESSAGE_TAGS: [(&str, &str); 2] = [("<spring:message", "code"), ("<fmt:message", "key")];

/// 이 파일을 담은 웹 루트. 없으면 첫 번째(웹 루트가 하나뿐인 보통 프로젝트).
pub fn web_root_for<'a>(roots: &'a [PathBuf], file: &Path) -> Option<&'a PathBuf> {
    roots
        .iter()
        .filter(|root| file.starts_with(root))
        .max_by_key(|root| root.components().count())
        .or(roots.first())
}

/// include 경로를 파일로 푼다. `/`로 시작하면 웹 루트 기준, 아니면 이 JSP의 폴더 기준이다.
/// 쿼리 문자열은 빼고, EL·스크립틀릿이 섞인 경로나 URL, 없는 파일은 None.
pub fn resolve(path: &str, file: &Path, web_root: Option<&Path>) -> Option<PathBuf> {
    let path = path.split(['?', '#']).next()?.trim();
    if path.is_empty() || path.contains("${") || path.contains("<%") || path.contains("://") {
        return None;
    }
    let target = match path.strip_prefix('/') {
        Some(rest) => join(web_root?, rest),
        None => join(file.parent()?, path),
    };
    target.is_file().then_some(target)
}

/// 웹 경로(`/`로 나눈 조각)를 폴더에 잇는다. `.`·빈 조각은 건너뛰고 `..`은 한 단계 올라간다
/// (같은 파일이 다른 경로로 열려 탭이 둘 생기지 않게).
fn join(base: &Path, web_path: &str) -> PathBuf {
    let mut path = base.to_path_buf();
    for segment in web_path.split(['/', '\\']) {
        match segment {
            "" | "." => {}
            ".." => {
                path.pop();
            }
            _ => path.push(segment),
        }
    }
    path
}

/// 커서가 include 경로 값 안이면 그 값. 지시자 `file`, `jsp:include`·`jsp:forward`의 `page`,
/// `c:import`의 `url`.
pub fn include_at(text: &str, offset: usize) -> Option<&str> {
    let within = |range: &std::ops::Range<usize>| range.start <= offset && offset <= range.end;
    for region in jsp::regions(text) {
        if region.kind != Kind::Directive || !within(&region.range) {
            continue;
        }
        let inner = region.inner();
        let body = text[inner.clone()].trim_start();
        let skipped = inner.len() - body.len();
        let rest = body.strip_prefix("include")?;
        let start = inner.start + skipped + "include".len();
        let value = attribute_range(rest, "file")?;
        let value = start + value.start..start + value.end;
        return within(&value).then(|| &text[value]);
    }
    let tag = jsp::open_tag_at(text, offset).filter(|t| t.in_value)?;
    let (_, name) = INCLUDE_TAGS
        .iter()
        .find(|(t, _)| tag.name.eq_ignore_ascii_case(t))?;
    let end = text[tag.start..]
        .find('>')
        .map_or(text.len(), |e| tag.start + e);
    let value = attribute_range(&text[tag.start..end], name)?;
    let value = tag.start + value.start..tag.start + value.end;
    within(&value).then(|| &text[value])
}

/// 커서가 메시지 태그의 키 값 안이면 그 키(`<spring:message code>`, `<fmt:message key>`).
/// 이 태그는 다른 태그의 속성값(`title="<spring:message …/>"`)이나 스크립트 안에도 두므로, 문서를 훑지 않고
/// 커서 앞의 가장 가까운 `<`만 본다.
pub fn message_key_at(text: &str, offset: usize) -> Option<&str> {
    let tag = &text[text[..offset].rfind('<')?..];
    let at = offset - (text.len() - tag.len());
    let (name, attribute) = MESSAGE_TAGS
        .iter()
        .find(|(name, _)| tag.starts_with(name))?;
    let value = attribute_range(&tag[name.len()..], attribute)?;
    let value = name.len() + value.start..name.len() + value.end;
    (value.start <= at && at <= value.end).then(|| &tag[value])
}

/// 정적 include(`<%@ include file %>`) 경로들. taglib 선언을 공통 파일에 모아 두는 경우를 따라간다.
pub fn static_includes(text: &str) -> Vec<&str> {
    directive_includes(text)
        .into_iter()
        .map(|range| &text[range])
        .collect()
}

/// 이 JSP가 넣는 경로 값의 자리들: 지시자 `file`과 `jsp:include`·`jsp:forward`·`c:import`의 경로(파일 순).
pub fn includes(text: &str) -> Vec<Range<usize>> {
    let mut found = directive_includes(text);
    // ASCII만 바꾸니 바이트 자리가 그대로다.
    let lower = text.to_ascii_lowercase();
    for (tag, name) in INCLUDE_TAGS {
        for (at, _) in lower.match_indices(&format!("<{tag}")) {
            let end = text[at..].find('>').map_or(text.len(), |e| at + e);
            if let Some(value) = attribute_range(&text[at..end], name) {
                found.push(at + value.start..at + value.end);
            }
        }
    }
    found.sort_by_key(|range| range.start);
    found
}

fn directive_includes(text: &str) -> Vec<Range<usize>> {
    jsp::regions(text)
        .into_iter()
        .filter(|r| r.kind == Kind::Directive)
        .filter_map(|r| {
            let inner = r.inner();
            let body = text[inner.clone()].trim_start();
            let rest = body.strip_prefix("include")?;
            let value = attribute_range(rest, "file")?;
            let start = inner.end - rest.len();
            Some(start + value.start..start + value.end)
        })
        .collect()
}

/// Spring XML 설정의 뷰 리졸버 접두사·접미사(`<property name="prefix" value=…>`나 `p:prefix`).
pub fn view_resolvers(xml: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut rest = xml;
    while let Some(at) = rest.find("<bean") {
        let bean = &rest[at..];
        rest = &bean[5..];
        let Some(tag_end) = bean.find('>') else {
            break;
        };
        let start_tag = &bean[..tag_end];
        if !attribute(start_tag, "class").is_some_and(|c| c.trim().ends_with("ViewResolver")) {
            continue;
        }
        // 속성으로 줄인 p:prefix, 아니면 `</bean>`까지의 property.
        let body = if start_tag.ends_with('/') {
            ""
        } else {
            bean.find("</bean>").map_or("", |end| &bean[tag_end..end])
        };
        let property = |name: &str| {
            attribute(start_tag, &format!("p:{name}"))
                .or_else(|| {
                    body.match_indices("<property").find_map(|(p, _)| {
                        let tag = &body[p..body[p..].find('>').map_or(body.len(), |e| p + e)];
                        (attribute(tag, "name") == Some(name))
                            .then(|| attribute(tag, "value"))
                            .flatten()
                    })
                })
                .map(|v| v.trim().to_owned())
        };
        let (prefix, suffix) = (property("prefix"), property("suffix"));
        if prefix.is_some() || suffix.is_some() {
            found.push((prefix.unwrap_or_default(), suffix.unwrap_or_default()));
        }
    }
    found
}

/// Spring Boot `application.properties`의 `spring.mvc.view.prefix`·`suffix`.
pub fn view_properties(text: &str) -> Option<(String, String)> {
    let value = |key: &str| {
        text.lines().find_map(|line| {
            let rest = line.trim().strip_prefix(key)?.trim_start();
            let rest = rest.strip_prefix(['=', ':'])?;
            Some(rest.trim().to_owned())
        })
    };
    let (prefix, suffix) = (
        value("spring.mvc.view.prefix"),
        value("spring.mvc.view.suffix"),
    );
    (prefix.is_some() || suffix.is_some())
        .then(|| (prefix.unwrap_or_default(), suffix.unwrap_or_default()))
}

/// 뷰 이름을 JSP 파일로: 웹 루트 + 접두사 + 이름 + 접미사. `redirect:`·`forward:`는 뷰가 아니다.
pub fn view_files(name: &str, views: &[(String, String)], roots: &[PathBuf]) -> Vec<PathBuf> {
    if name.contains(':') || name.is_empty() {
        return Vec::new();
    }
    let mut found = Vec::new();
    for (prefix, suffix) in views {
        let relative = format!("{prefix}/{name}{suffix}");
        for root in roots {
            let path = join(root, &relative);
            if path.is_file() && !found.contains(&path) {
                found.push(path);
            }
        }
    }
    found
}

/// 뷰 이름을 돌려주지 않는(`void`) 처리 메서드의 뷰 이름. Spring의 `DefaultRequestToViewNameTranslator`처럼
/// 요청 경로에서 앞뒤 `/`와 확장자를 뺀다(`/member/list.do` → `member/list`). 경로 변수가 든 경로는 실제
/// 요청마다 달라 None.
pub fn default_view(path: &str) -> Option<String> {
    if path.contains(['{', '*']) {
        return None;
    }
    let path = path.trim_matches('/');
    let last = path.rfind('/').map_or(0, |slash| slash + 1);
    let view = match path[last..].rfind('.') {
        Some(dot) => &path[..last + dot],
        None => path,
    };
    (!view.is_empty()).then(|| view.to_owned())
}

/// Tiles 정의 하나.
#[derive(Debug, Clone, PartialEq)]
pub struct TilesDef {
    pub name: String,
    /// 물려받는 부모 정의 이름(`extends`).
    pub extends: Option<String>,
    pub template: Option<String>,
    /// 이 정의가 직접 적은 `put-attribute`의 (이름, 값).
    pub attributes: Vec<(String, String)>,
}

impl TilesDef {
    /// 이 정의가 직접 적은 화면 경로(속성 값, 템플릿 순).
    pub fn pages(&self) -> Vec<String> {
        let values = self.attributes.iter().map(|(_, v)| v.as_str());
        values
            .chain(self.template.as_deref())
            .filter(|v| v.ends_with(".jsp"))
            .map(str::to_owned)
            .collect()
    }
}

/// Tiles 설정(`<tiles-definitions>`)의 정의들. Tiles 설정이 아니면 빈 목록.
pub fn tiles_definitions(xml: &str) -> Vec<TilesDef> {
    if !xml.contains("<tiles-definitions") {
        return Vec::new();
    }
    let mut found = Vec::new();
    let mut rest = xml;
    while let Some(at) = rest.find("<definition") {
        let def = &rest[at..];
        rest = &def["<definition".len()..];
        let Some(tag_end) = def.find('>') else {
            break;
        };
        let start_tag = &def[..tag_end];
        let Some(name) = attribute(start_tag, "name") else {
            continue;
        };
        let body = if start_tag.ends_with('/') {
            ""
        } else {
            def.find("</definition>")
                .map_or("", |end| &def[tag_end..end])
        };
        let attributes = body.match_indices("<put-attribute").filter_map(|(p, _)| {
            let tag = &body[p..body[p..].find('>').map_or(body.len(), |e| p + e)];
            let value = attribute(tag, "value")?.trim().to_owned();
            Some((attribute(tag, "name")?.trim().to_owned(), value))
        });
        let text = |name: &str| attribute(start_tag, name).map(|v| v.trim().to_owned());
        found.push(TilesDef {
            name: name.trim().to_owned(),
            extends: text("extends"),
            template: text("template"),
            attributes: attributes.collect(),
        });
    }
    found
}

/// 뷰 이름이 가리키는 Tiles 화면 파일. 이름이 똑같은 정의를 먼저 보고, 없으면 처음 맞는 와일드카드 정의
/// (`*`는 `/`를 넘지 않고 `**`는 넘는다)의 경로에 `{1}`…을 채운다. 그 정의가 화면을 직접 적지 않았으면
/// `extends`로 물려받은 속성(가까운 정의의 것이 이긴다)과 템플릿을 본다. 속성 값이 다른 정의의 이름이면
/// (`type="definition"`) 그 정의의 화면을 넣는다. 웹 루트 아래에 있는 파일만 낸다.
pub fn tiles_files(name: &str, defs: &[&TilesDef], roots: &[PathBuf]) -> Vec<PathBuf> {
    let matched = match defs.iter().find(|d| d.name == name) {
        Some(def) => Some((*def, Vec::new())),
        None => defs.iter().find_map(|d| {
            let pattern = d.name.strip_prefix("WILDCARD:").unwrap_or(&d.name);
            let groups = wildcard(pattern, name).filter(|g| !g.is_empty())?;
            Some((*d, groups))
        }),
    };
    let Some((def, groups)) = matched else {
        return Vec::new();
    };
    let fill = |text: &str| {
        let mut text = text.to_owned();
        for (i, group) in groups.iter().enumerate() {
            text = text.replace(&format!("{{{}}}", i + 1), group);
        }
        text
    };
    let pages = tiles_pages(def, defs, &fill, 0);
    let mut found = Vec::new();
    for page in pages {
        for root in roots {
            let path = join(root, &page);
            if path.is_file() && !found.contains(&path) {
                found.push(path);
            }
        }
    }
    found
}

/// 한 정의의 화면 경로(`fill`로 와일드카드 글을 채운다). 직접 적은 것이 없으면 물려받은 속성과 템플릿.
fn tiles_pages(
    def: &TilesDef,
    defs: &[&TilesDef],
    fill: &dyn Fn(&str) -> String,
    depth: usize,
) -> Vec<String> {
    // 서로를 넣거나 물려받는 정의.
    if depth > 8 {
        return Vec::new();
    }
    // 속성 값: 화면이면 그대로, 정의 이름이면 그 정의의 화면.
    let expand = |value: &str| -> Vec<String> {
        let value = fill(value);
        if value.ends_with(".jsp") {
            return vec![value];
        }
        defs.iter()
            .find(|d| d.name == value)
            .map_or_else(Vec::new, |inner| {
                tiles_pages(inner, defs, &|text: &str| text.to_owned(), depth + 1)
            })
    };
    let template =
        |template: Option<&String>| template.map(|t| fill(t)).filter(|t| t.ends_with(".jsp"));
    let own: Vec<String> = def
        .attributes
        .iter()
        .flat_map(|(_, value)| expand(value))
        .chain(template(def.template.as_ref()))
        .collect();
    if !own.is_empty() {
        return own;
    }
    let mut named: Vec<&str> = def.attributes.iter().map(|(n, _)| n.as_str()).collect();
    let mut inherited: Vec<&str> = Vec::new();
    let mut nearest = def.template.as_ref();
    let mut parent = def.extends.as_deref().map(fill);
    for _ in 0..8 {
        let Some(up) = parent.and_then(|p| defs.iter().find(|d| d.name == p)) else {
            break;
        };
        for (attribute, value) in &up.attributes {
            if !named.contains(&attribute.as_str()) {
                named.push(attribute);
                inherited.push(value);
            }
        }
        nearest = nearest.or(up.template.as_ref());
        parent = up.extends.clone();
    }
    inherited
        .iter()
        .flat_map(|value| expand(value))
        .chain(template(nearest))
        .collect()
}

/// 와일드카드 이름에 맞으면 별마다 잡은 글. 왼쪽 별을 짧게 잡는다.
fn wildcard<'a>(pattern: &str, name: &'a str) -> Option<Vec<&'a str>> {
    let Some(star) = pattern.find('*') else {
        return (pattern == name).then(Vec::new);
    };
    let rest = name.strip_prefix(&pattern[..star])?;
    let deep = pattern[star..].starts_with("**");
    let tail = &pattern[star + if deep { 2 } else { 1 }..];
    for end in (0..=rest.len()).filter(|&e| rest.is_char_boundary(e)) {
        let group = &rest[..end];
        if !deep && group.contains('/') {
            break;
        }
        if let Some(mut groups) = wildcard(tail, &rest[end..]) {
            groups.insert(0, group);
            return Some(groups);
        }
    }
    None
}

/// `web.xml`의 `<taglib><taglib-uri>…</taglib-uri><taglib-location>…</taglib-location>` 매핑.
pub fn taglib_locations(xml: &str) -> Vec<(String, String)> {
    let text_of = |block: &str, name: &str| {
        let open = format!("<{name}>");
        let start = block.find(&open)? + open.len();
        let end = block[start..].find(&format!("</{name}>"))? + start;
        Some(block[start..end].trim().to_owned())
    };
    xml.split("<taglib>")
        .skip(1)
        .filter_map(|block| {
            let block = &block[..block.find("</taglib>")?];
            Some((
                text_of(block, "taglib-uri")?,
                text_of(block, "taglib-location")?,
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 커서_자리의_include_경로를_안다() {
        let page = r#"<%@ include file="/WEB-INF/jsp/include/taglib.jsp" %>
<c:import url="${path}/x.jsp"/><c:out value="/no.jsp"/>
<jsp:include page="../common/top.jsp?menu=1" flush="true"/>"#;
        let at = |needle: &str| page.find(needle).unwrap() + 3;
        assert_eq!(
            include_at(page, at("WEB-INF")),
            Some("/WEB-INF/jsp/include/taglib.jsp")
        );
        assert_eq!(
            include_at(page, at("common")),
            Some("../common/top.jsp?menu=1")
        );
        assert_eq!(
            include_at(page, at("${path}")),
            None,
            "EL 안은 경로로 풀 수 없다"
        );
        assert_eq!(include_at(page, at("/x.jsp")), Some("${path}/x.jsp"));
        assert_eq!(
            include_at(page, at("no.jsp")),
            None,
            "c:out은 include가 아니다"
        );
        assert_eq!(include_at(page, at("flush")), None, "값 밖");
        assert_eq!(
            static_includes(page),
            vec!["/WEB-INF/jsp/include/taglib.jsp"]
        );
        let all: Vec<&str> = includes(page).into_iter().map(|r| &page[r]).collect();
        assert_eq!(
            all,
            [
                "/WEB-INF/jsp/include/taglib.jsp",
                "${path}/x.jsp",
                "../common/top.jsp?menu=1"
            ]
        );
    }

    #[test]
    fn 커서_자리의_메시지_키를_안다() {
        // `|`가 커서다.
        let key = |marked: &str| {
            let offset = marked.find('|').unwrap();
            message_key_at(&marked.replace('|', ""), offset).map(str::to_owned)
        };
        for (marked, want) in [
            (r#"<spring:message code="|a.b" />"#, Some("a.b")),
            (r#"<spring:message code="a.b|" />"#, Some("a.b")),
            // 다른 태그의 속성값, 스크립트, 앞에 쓴 다른 속성.
            (
                r#"<input value="<spring:message code='btn.|save'/>">"#,
                Some("btn.save"),
            ),
            (
                r#"<script>alert("<spring:message code='c|d'/>");</script>"#,
                Some("cd"),
            ),
            (
                "<spring:message arguments='${a > b}'\n  code='e|f'/>",
                Some("ef"),
            ),
            (r#"<fmt:message key="g|h" var="x"/>"#, Some("gh")),
            // 값 밖, 키가 아닌 속성, 다른 태그.
            (r#"<spring:message code|="a.b"/>"#, None),
            (r#"<spring:message code="a.b" text="기|본"/>"#, None),
            (r#"<spring:message code="a.b"/> 글|자"#, None),
            (r#"<spring:message text="기|본"/><a code="x"/>"#, None),
            (r#"<fmt:message code="a|b"/>"#, None),
            (
                r#"<c:out value="긴 값을 둔다" code="a|b"/><spring:message code="c"/>"#,
                None,
            ),
            ("글|자", None),
        ] {
            assert_eq!(key(marked).as_deref(), want, "{marked}");
        }
    }

    #[test]
    fn 뷰_리졸버와_taglib_매핑을_읽는다() {
        let servlet = r#"<beans>
  <bean class="org.springframework.web.servlet.view.BeanNameViewResolver" p:order="0"/>
  <bean class="org.springframework.web.servlet.view.UrlBasedViewResolver" p:order="1"
        p:viewClass="org.springframework.web.servlet.view.JstlView"
        p:prefix="/WEB-INF/jsp/egovframework/example/" p:suffix=".jsp"/>
  <bean id="v" class="org.springframework.web.servlet.view.InternalResourceViewResolver">
    <property name="prefix" value="/WEB-INF/views/" />
    <property name="suffix" value=".jsp"/>
  </bean>
</beans>"#;
        assert_eq!(
            view_resolvers(servlet),
            vec![
                ("/WEB-INF/jsp/egovframework/example/".into(), ".jsp".into()),
                ("/WEB-INF/views/".into(), ".jsp".into()),
            ]
        );
        assert_eq!(
            view_properties(
                "server.port=8080\nspring.mvc.view.prefix = /WEB-INF/jsp/\nspring.mvc.view.suffix=.jsp\n"
            ),
            Some(("/WEB-INF/jsp/".into(), ".jsp".into()))
        );
        let web = "<jsp-config><taglib>\n<taglib-uri>/customs</taglib-uri>\n<taglib-location>/WEB-INF/tlds/customs.tld</taglib-location></taglib></jsp-config>";
        assert_eq!(
            taglib_locations(web),
            vec![("/customs".into(), "/WEB-INF/tlds/customs.tld".into())]
        );
    }

    #[test]
    fn void_처리_메서드의_뷰_이름을_요청_경로로_만든다() {
        assert_eq!(
            default_view("/member/list.do").as_deref(),
            Some("member/list")
        );
        assert_eq!(default_view("/member/list").as_deref(), Some("member/list"));
        assert_eq!(
            default_view("/v1.0/list/").as_deref(),
            Some("v1.0/list"),
            "확장자는 끝 조각에서만"
        );
        assert_eq!(default_view("/member/{id}.do"), None, "경로 변수");
        assert_eq!(default_view("/"), None);
    }

    #[test]
    fn tiles_정의로_뷰_이름을_화면에_잇는다() {
        let xml = r#"<?xml version="1.0"?>
<tiles-definitions>
  <definition name="layout" template="/WEB-INF/tiles/layout.jsp">
    <put-attribute name="header" value="/WEB-INF/tiles/header.jsp"/>
    <put-attribute name="title" value="회원"/>
  </definition>
  <definition name="*/*.tiles" extends="layout">
    <put-attribute name="body" value="/WEB-INF/jsp/{1}/{2}.jsp" />
  </definition>
  <definition name="member/list.tiles" extends="layout">
    <put-attribute name="body" value="/WEB-INF/jsp/member/special.jsp"/>
  </definition>
  <definition name="WILDCARD:admin/**" extends="layout">
    <put-attribute name="body" value="/WEB-INF/jsp/admin/{1}.jsp"/>
  </definition>
  <definition name="blank" template="/WEB-INF/tiles/blank.jsp"/>
  <definition name="base" template="/WEB-INF/tiles/base.jsp">
    <put-attribute name="menu" value="/WEB-INF/tiles/menu.jsp"/>
    <put-attribute name="body" value="/WEB-INF/tiles/empty.jsp"/>
  </definition>
  <definition name="middle" extends="base">
    <put-attribute name="title" value="중간"/>
  </definition>
  <definition name="main" extends="middle"/>
  <definition name="quiet" extends="base">
    <put-attribute name="body" value="없음"/>
  </definition>
  <definition name="userLayout" template="/WEB-INF/tiles/user.jsp"/>
  <definition name="admin.*" extends="{1}Layout"/>
  <definition name="loop" extends="loop"/>
  <definition name="menu.part" template="/WEB-INF/tiles/menu-frame.jsp">
    <put-attribute name="items" value="/WEB-INF/tiles/menu-items.jsp"/>
  </definition>
  <definition name="withMenu" extends="base">
    <put-attribute name="menu" value="menu.part" type="definition"/>
    <put-attribute name="body" value="/WEB-INF/jsp/board/list.jsp"/>
  </definition>
  <definition name="inheritsMenu" extends="withMenu"/>
  <definition name="selfRef">
    <put-attribute name="x" value="selfRef"/>
  </definition>
</tiles-definitions>"#;
        let defs = tiles_definitions(xml);
        assert_eq!(
            defs[0].pages(),
            ["/WEB-INF/tiles/header.jsp", "/WEB-INF/tiles/layout.jsp"],
            "속성 값 다음 템플릿, JSP가 아닌 값은 뺀다"
        );
        assert_eq!(defs[4].pages(), ["/WEB-INF/tiles/blank.jsp"]);
        assert_eq!(defs[6].extends.as_deref(), Some("base"));
        assert!(tiles_definitions("<beans><definition name=\"a\"/></beans>").is_empty());

        let root = std::env::temp_dir().join(format!("ferrite-egov-tiles-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let file = |path: &str| {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, "").unwrap();
            file
        };
        let board = file("WEB-INF/jsp/board/list.jsp");
        let special = file("WEB-INF/jsp/member/special.jsp");
        file("WEB-INF/jsp/member/list.jsp");
        file("WEB-INF/jsp/a/b/list.jsp");
        let code = file("WEB-INF/jsp/admin/code/list.jsp");
        let [base, menu, empty, user, frame, items] =
            ["base", "menu", "empty", "user", "menu-frame", "menu-items"]
                .map(|n| file(&format!("WEB-INF/tiles/{n}.jsp")));
        let roots = vec![root.clone()];
        let defs: Vec<&TilesDef> = defs.iter().collect();
        let files = |name: &str| tiles_files(name, &defs, &roots);
        assert_eq!(files("board/list.tiles"), vec![board.clone()]);
        assert_eq!(
            files("member/list.tiles"),
            [special],
            "이름이 똑같은 정의가 먼저"
        );
        assert!(files("a/b/list.tiles").is_empty(), "*는 /를 넘지 않는다");
        assert_eq!(files("admin/code/list"), [code], "**는 /를 넘는다");
        assert!(files("board/none.tiles").is_empty(), "없는 파일");
        // 화면을 직접 적지 않은 정의는 물려받은 속성(두 단계 위까지)과 템플릿을 본다.
        assert_eq!(files("main"), [menu.clone(), empty, base.clone()]);
        // 이 정의가 같은 이름의 속성을 다시 적으면(화면이 아니어도) 물려받은 것을 가린다.
        assert_eq!(files("quiet"), [menu, base.clone()]);
        // `extends`에도 와일드카드 글을 채운다.
        assert_eq!(files("admin.user"), [user]);
        assert!(files("loop").is_empty(), "서로를 물려받아도 멈춘다");
        // 속성 값이 정의 이름이면 그 정의의 화면(속성, 템플릿)을 넣는다. 물려받은 속성 안의 정의도 같다.
        let with_menu = [items, frame, board.clone()];
        assert_eq!(files("withMenu"), with_menu);
        assert_eq!(
            files("inheritsMenu"),
            [with_menu.to_vec(), vec![base.clone()]].concat()
        );
        assert!(files("selfRef").is_empty(), "자기를 넣어도 멈춘다");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn 뷰_이름과_include를_파일로_푼다() {
        let root = std::env::temp_dir().join(format!("ferrite-egov-web-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let web = root.join("src/main/webapp");
        std::fs::create_dir_all(web.join("WEB-INF/jsp/sample")).unwrap();
        let list = web.join("WEB-INF/jsp/sample/list.jsp");
        std::fs::write(&list, "").unwrap();
        let views = vec![("/WEB-INF/jsp/".to_owned(), ".jsp".to_owned())];
        assert_eq!(
            resolve(
                "../sample/./list.jsp",
                &web.join("WEB-INF/jsp/x/a.jsp"),
                Some(&web)
            ),
            Some(list.clone()),
            "..은 경로에서 접는다"
        );
        let roots = vec![web.clone()];
        assert_eq!(
            view_files("sample/list", &views, &roots),
            vec![list.clone()]
        );
        assert_eq!(
            view_files("/sample/list", &views, &roots),
            vec![list.clone()]
        );
        assert!(view_files("redirect:/list.do", &views, &roots).is_empty());
        assert!(view_files("sample/none", &views, &roots).is_empty());

        let other = web.join("WEB-INF/jsp/sample/other.jsp");
        assert_eq!(
            resolve("/WEB-INF/jsp/sample/list.jsp?x=1", &other, Some(&web)),
            Some(list.clone())
        );
        assert_eq!(resolve("list.jsp", &other, Some(&web)), Some(list.clone()));
        assert_eq!(resolve("${ctx}/list.jsp", &other, Some(&web)), None);
        assert_eq!(web_root_for(&roots, &other), Some(&web));
        let _ = std::fs::remove_dir_all(&root);
    }
}
