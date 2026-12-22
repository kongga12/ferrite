//! Java 쪽 분석: 타입 색인(Mapper 인터페이스, VO 클래스의 필드·상속, 메서드 매개변수, Spring 빈 이름,
//! JPA 엔티티)과 커서가 가리키는 매퍼 문장·JPQL 문자열 찾기.
//! 타입 추론은 하지 않는다. egov 코드의 관례(선언 타입, import, 같은 패키지)로 타입을 알아낸다.

use std::collections::HashMap;
use std::ops::Range;

use tree_sitter::{Node, Parser, Tree};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    pub name: String,
    /// 선언 타입의 단순 이름(제네릭 바깥 타입).
    pub ty: String,
    /// 필드 이름의 바이트 범위.
    pub range: Range<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Param {
    pub name: String,
    pub ty: String,
    /// `@Param("x")`로 붙인 이름. MyBatis는 이 이름으로 `#{x}`를 찾는다.
    pub bound: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Method {
    pub name: String,
    /// 메서드 이름의 바이트 범위.
    pub range: Range<usize>,
    /// XML 문장이 필요한가. `@Select` 같은 SQL 애너테이션을 달았거나 본문이 있으면(default·static)
    /// 필요 없다.
    pub needs_statement: bool,
    pub params: Vec<Param>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeDecl {
    /// 패키지를 붙인 이름. MyBatis 매퍼의 namespace·parameterType과 같아야 연결된다.
    pub fqn: String,
    /// 타입 이름의 바이트 범위.
    pub range: Range<usize>,
    pub is_interface: bool,
    /// `extends`로 쓴 상위 클래스 이름(쓴 그대로, 제네릭 바깥).
    pub superclass: Option<String>,
    /// 인스턴스 필드(static 제외).
    pub fields: Vec<Field>,
    pub methods: Vec<Method>,
    /// 이 타입이 등록하는 Spring 빈(이름, 바이트 범위): `@Service`·`@Component` 계열의 클래스 자신,
    /// `@Bean` 메서드.
    pub beans: Vec<(String, Range<usize>)>,
    /// `@Entity`면 JPQL에서 쓰는 엔티티 이름(`@Entity(name)`, 없으면 클래스 단순 이름).
    pub entity: Option<String>,
    /// 컨트롤러의 요청 매핑(`@RequestMapping` 계열). 클래스의 공통 경로를 붙였다. 상수로 쓴 경로는 자리
    /// 표시(`Constants::resolve`)로 남아 있다.
    pub endpoints: Vec<Endpoint>,
    /// 문자열 상수(`final String`, 인터페이스는 모든 `String` 필드): (이름, 값). 값에 다른 상수가
    /// 들어 있으면 자리 표시로 남아 있다.
    pub constants: Vec<(String, String)>,
}

/// 경로에서 상수 이름을 감싸는 글자. URL에는 없는 제어 문자다.
const REF: char = '\u{1}';

/// 상수를 둔 타입의 FQN과 값.
type Constant<'a> = (&'a str, &'a str);

/// 프로젝트의 문자열 상수. 상수로 쓴 요청 경로(`@RequestMapping(Urls.LIST)`), 뷰 이름, 매퍼 문장 id를 푼다.
#[derive(Default)]
pub struct Constants<'a> {
    /// `타입 단순 이름.상수` → 상수들. 단순 이름이 같은 타입이 여러 패키지에 있을 수 있다.
    qualified: HashMap<String, Vec<Constant<'a>>>,
    /// `상수` → 상수들(정적 import로 쓴 이름은 이름이 하나뿐일 때만 푼다).
    bare: HashMap<&'a str, Vec<Constant<'a>>>,
}

impl<'a> Constants<'a> {
    pub fn collect(files: impl IntoIterator<Item = &'a JavaFile>) -> Self {
        let mut found = Self::default();
        for ty in files.into_iter().flat_map(|f| &f.types) {
            let simple = ty.fqn.rsplit('.').next().unwrap_or(&ty.fqn);
            for (name, value) in &ty.constants {
                let constant = (ty.fqn.as_str(), value.as_str());
                let qualified = found.qualified.entry(format!("{simple}.{name}"));
                qualified.or_default().push(constant);
                found.bare.entry(name).or_default().push(constant);
            }
        }
        found
    }

    /// 타입 `owner`(FQN)에 쓴 경로의 자리 표시를 상수 값으로 바꾼 것. 모르는 상수가 있으면 None.
    pub fn resolve(&self, path: &str, owner: &str) -> Option<String> {
        self.value_in(path, owner).map(|p| join_path("", &p))
    }

    /// 문자열(뷰 이름 등)의 값. 모르는 상수가 있으면 None.
    pub fn value_of(&self, arg: &StringArg) -> Option<String> {
        self.value_in(&arg.value, &arg.owner)
    }

    /// 타입 `owner`(FQN)에 쓴 문자열의 값. 모르는 상수(라이브러리의 것, 어느 것인지 가릴 수 없는 이름)가 있으면 None.
    pub fn value_in(&self, value: &str, owner: &str) -> Option<String> {
        self.expand(value, 0, owner)
    }

    /// 값에 `needle`이 든 상수의 이름들(앞을 붙이지 않은 이름). 그 이름을 쓰는 파일만 읽으려고 쓴다.
    pub fn names_containing(&self, needle: &str) -> Vec<&'a str> {
        let found = self.bare.iter();
        found
            .filter(|(_, values)| values.iter().any(|(_, v)| v.contains(needle)))
            .map(|(name, _)| *name)
            .collect()
    }

    /// 푼 값이 `end`로 끝나는 상수의 이름들. `names_containing`처럼 쓴다.
    pub fn names_ending(&self, end: &str) -> Vec<&'a str> {
        let ends = |(owner, value): &Constant| {
            let value = self.value_in(value, owner);
            value.is_some_and(|v| v.ends_with(end))
        };
        let found = self.bare.iter();
        found
            .filter(|(_, values)| values.iter().any(ends))
            .map(|(name, _)| *name)
            .collect()
    }

    fn expand(&self, value: &str, depth: usize, owner: &str) -> Option<String> {
        if !value.contains(REF) {
            return Some(value.to_owned());
        }
        // 서로를 가리키는 상수.
        if depth > 8 {
            return None;
        }
        let mut out = String::new();
        for (i, piece) in value.split(REF).enumerate() {
            if i % 2 == 0 {
                out.push_str(piece);
                continue;
            }
            // 상수 안의 상수는 그 상수를 둔 타입에서 본다.
            let (from, found) = self.constant(piece, owner)?;
            out.push_str(&self.expand(found, depth + 1, from)?);
        }
        Some(out)
    }

    /// 타입 `owner`에 쓴 이름의 상수. 자기 타입의 것이 먼저다.
    fn constant(&self, name: &str, owner: &str) -> Option<Constant<'a>> {
        let own = |all: &Vec<Constant<'a>>| all.iter().find(|(ty, _)| *ty == owner).copied();
        if name.contains('.') {
            let all = self.qualified.get(name)?;
            // 단순 이름이 같은 다른 타입의 것이면 값이 모두 같을 때만 안다.
            let same = || all.iter().all(|(_, v)| *v == all[0].1).then(|| all[0]);
            return own(all).or_else(same);
        }
        let all = self.bare.get(name)?;
        own(all).or(match all.as_slice() {
            [one] => Some(*one),
            _ => None,
        })
    }
}

/// 요청 매핑 하나. Spring Boot LS의 기호와 같은 꼴(`@/경로 -- GET`)로 내보낸다.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    /// URL 경로(`/board/list.do`).
    pub path: String,
    /// HTTP 메서드(`GET` 등). 비었으면 모든 메서드다.
    pub methods: Vec<String>,
    /// 처리 메서드 이름의 위치(UTF-16 LSP 위치). 기호를 찾을 때 파일을 다시 읽지 않게 미리 센다.
    pub location: lsp_types::Range,
    /// 처리 메서드 이름과 그 바이트 범위.
    pub method: String,
    pub name_range: Range<usize>,
    /// 처리 메서드가 `void`인가(뷰 이름을 요청 주소에서 만든다).
    pub void: bool,
}

impl Endpoint {
    /// 기호 이름: `@/경로`, 메서드가 정해져 있으면 ` -- GET,POST`를 붙인다.
    pub fn label(&self) -> String {
        if self.methods.is_empty() {
            format!("@{}", self.path)
        } else {
            format!("@{} -- {}", self.path, self.methods.join(","))
        }
    }
}

/// 요청 매핑 애너테이션과 그것이 정하는 HTTP 메서드.
const MAPPINGS: [(&str, Option<&str>); 6] = [
    ("RequestMapping", None),
    ("GetMapping", Some("GET")),
    ("PostMapping", Some("POST")),
    ("PutMapping", Some("PUT")),
    ("DeleteMapping", Some("DELETE")),
    ("PatchMapping", Some("PATCH")),
];

/// 노드(클래스·메서드)에 붙은 요청 매핑: (경로들, HTTP 메서드들). 경로를 쓰지 않았으면 `[""]`다.
/// 상수로 쓴 경로처럼 글자로 읽을 수 없는 값은 건너뛴다.
fn mapping_of(node: Node<'_>, text: &str, own: &Own) -> Option<(Vec<String>, Vec<String>)> {
    let annotation = children(modifiers(node)?)
        .filter(|n| matches!(n.kind(), "annotation" | "marker_annotation"))
        .find(|a| {
            field_text(*a, "name", text)
                .map(|n| n.rsplit('.').next().unwrap_or(n))
                .is_some_and(|n| MAPPINGS.iter().any(|(m, _)| *m == n))
        })?;
    let name = field_text(annotation, "name", text)?;
    let name = name.rsplit('.').next().unwrap_or(name);
    let implied = MAPPINGS.iter().find(|(m, _)| *m == name)?.1;
    let mut paths = Vec::new();
    let mut methods: Vec<String> = implied.map(str::to_owned).into_iter().collect();
    if let Some(args) = annotation.child_by_field_name("arguments") {
        for arg in children(args).filter(|n| n.is_named()) {
            if arg.kind() != "element_value_pair" {
                paths.extend(strings(arg, text, own));
                continue;
            }
            let Some(value) = arg.child_by_field_name("value") else {
                continue;
            };
            match field_text(arg, "key", text) {
                Some("value" | "path") => paths.extend(strings(value, text, own)),
                Some("method") => methods.extend(enum_names(value, text)),
                _ => {}
            }
        }
    }
    if paths.is_empty() {
        paths.push(String::new());
    }
    Some((paths, methods))
}

/// 이 타입의 (단순 이름, 문자열 상수 이름들). 앞을 붙이지 않고 쓴 상수가 자기 것인지 가린다.
type Own<'a> = (&'a str, Vec<String>);

/// 문자열 하나나 문자열 배열(`{"/a", "/b"}`)의 값들. 상수(`Urls.LIST`, `BASE + "/list.do"`)는 자리 표시로
/// 남긴다. 그 밖의 식은 읽지 않는다.
fn strings(node: Node<'_>, text: &str, own: &Own) -> Vec<String> {
    if node.kind() == "element_value_array_initializer" {
        return children(node).flat_map(|n| strings(n, text, own)).collect();
    }
    string_value(node, text, own).into_iter().collect()
}

fn string_value(node: Node<'_>, text: &str, own: &Own) -> Option<String> {
    let name = |n: &str| Some(format!("{REF}{n}{REF}"));
    match node.kind() {
        "string_literal" => Some(
            children(node)
                .find(|n| n.kind() == "string_fragment")
                .and_then(|f| f.utf8_text(text.as_bytes()).ok())
                .unwrap_or_default()
                .to_owned(),
        ),
        "identifier" => {
            let id = node.utf8_text(text.as_bytes()).ok()?;
            match own.1.iter().any(|c| c == id) {
                true => name(&format!("{}.{id}", own.0)),
                false => name(id),
            }
        }
        // `egov.web.Urls.LIST`도 `Urls.LIST`로 찾는다.
        "field_access" => {
            let full = node.utf8_text(text.as_bytes()).ok()?;
            if let Some(field) = full.strip_prefix("this.") {
                return name(field);
            }
            let mut last = full.rsplitn(3, '.').take(2).collect::<Vec<_>>();
            last.reverse();
            name(&last.join("."))
        }
        "binary_expression" if field_text(node, "operator", text) == Some("+") => {
            let left = string_value(node.child_by_field_name("left")?, text, own)?;
            Some(left + &string_value(node.child_by_field_name("right")?, text, own)?)
        }
        "parenthesized_expression" => {
            string_value(children(node).find(|c| c.is_named())?, text, own)
        }
        _ => None,
    }
}

/// 타입 몸통의 문자열 상수: 클래스는 `final String`(값이 정해져 있어 `static`이 아니어도 같다), 인터페이스는 모든
/// `String` 필드.
fn constants_of(
    body: Node<'_>,
    text: &str,
    is_interface: bool,
    simple: &str,
) -> Vec<(String, String)> {
    let declarations: Vec<Node<'_>> = children(body)
        .filter(|n| matches!(n.kind(), "field_declaration" | "constant_declaration"))
        .filter(|n| field_text(*n, "type", text) == Some("String"))
        .filter(|n| {
            is_interface || modifiers(*n).is_some_and(|m| children(m).any(|c| c.kind() == "final"))
        })
        .collect();
    let declarators = || {
        declarations
            .iter()
            .flat_map(|d| children(*d).filter(|c| c.kind() == "variable_declarator"))
    };
    let names: Vec<String> = declarators()
        .filter_map(|d| field_text(d, "name", text).map(str::to_owned))
        .collect();
    let own = (simple, names);
    declarators()
        .filter_map(|d| {
            let name = field_text(d, "name", text)?.to_owned();
            Some((
                name,
                string_value(d.child_by_field_name("value")?, text, &own)?,
            ))
        })
        .collect()
}

/// `RequestMethod.GET`·`GET`(정적 import)이나 그 배열의 이름들.
fn enum_names(node: Node<'_>, text: &str) -> Vec<String> {
    match node.kind() {
        "field_access" => field_text(node, "field", text)
            .map(str::to_owned)
            .into_iter()
            .collect(),
        "identifier" => node
            .utf8_text(text.as_bytes())
            .ok()
            .map(str::to_owned)
            .into_iter()
            .collect(),
        "element_value_array_initializer" => {
            children(node).flat_map(|n| enum_names(n, text)).collect()
        }
        _ => Vec::new(),
    }
}

/// 클래스의 공통 경로와 메서드 경로를 잇는다. 앞에 `/`를 두고 끝의 `/`는 뺀다(루트만 `/`).
fn join_path(prefix: &str, path: &str) -> String {
    let joined = format!(
        "/{}/{}",
        prefix.trim_matches('/'),
        path.trim_start_matches('/')
    );
    let mut out = String::with_capacity(joined.len());
    for c in joined.chars() {
        if !(c == '/' && out.ends_with('/')) {
            out.push(c);
        }
    }
    if out.len() > 1 && out.ends_with('/') && !path.ends_with('/') {
        out.pop();
    }
    out
}

/// 바이트 위치의 UTF-16 LSP 위치.
fn utf16_position(text: &str, byte: usize) -> lsp_types::Position {
    let before = &text[..byte.min(text.len())];
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    lsp_types::Position::new(
        before.matches('\n').count() as u32,
        before[line_start..].encode_utf16().count() as u32,
    )
}

/// 컨트롤러(`@Controller`·`@RestController`, 또는 클래스에 `@RequestMapping`)의 요청 매핑.
fn endpoints_of(
    node: Node<'_>,
    body: Node<'_>,
    text: &str,
    controller: bool,
    own: &Own,
) -> Vec<Endpoint> {
    let class_mapping = mapping_of(node, text, own);
    if !controller && class_mapping.is_none() {
        return Vec::new();
    }
    let (prefixes, class_methods) =
        class_mapping.unwrap_or_else(|| (vec![String::new()], Vec::new()));
    let mut found = Vec::new();
    for method in children(body).filter(|n| n.kind() == "method_declaration") {
        let (Some((paths, methods)), Some(name)) = (
            mapping_of(method, text, own),
            method.child_by_field_name("name"),
        ) else {
            continue;
        };
        let methods = if methods.is_empty() {
            class_methods.clone()
        } else {
            methods
        };
        let location = lsp_types::Range::new(
            utf16_position(text, name.start_byte()),
            utf16_position(text, name.end_byte()),
        );
        let void = method
            .child_by_field_name("type")
            .is_some_and(|t| t.kind() == "void_type");
        for prefix in &prefixes {
            for path in &paths {
                found.push(Endpoint {
                    path: join_path(prefix, path),
                    methods: methods.clone(),
                    location,
                    method: name
                        .utf8_text(text.as_bytes())
                        .unwrap_or_default()
                        .to_owned(),
                    name_range: name.byte_range(),
                    void,
                });
            }
        }
    }
    found
}

/// 클래스에 붙으면 빈이 되는 애너테이션. `Mapper`는 egov `@Mapper("이름")`·MyBatis `@Mapper`다.
const BEAN_ANNOTATIONS: [&str; 7] = [
    "Component",
    "Service",
    "Repository",
    "Controller",
    "RestController",
    "Configuration",
    "Mapper",
];

/// Spring이 붙이는 기본 빈 이름(`Introspector.decapitalize`): 첫 두 글자가 대문자면 그대로.
fn bean_name(simple: &str) -> String {
    let mut chars = simple.chars();
    match (chars.next(), chars.next()) {
        (Some(a), Some(b)) if a.is_uppercase() && b.is_uppercase() => simple.to_owned(),
        (Some(a), _) => a.to_lowercase().chain(simple.chars().skip(1)).collect(),
        _ => String::new(),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JavaFile {
    pub package: Option<String>,
    /// `import a.b.C;`의 `a.b.C`(static·`*` 제외).
    pub imports: Vec<String>,
    pub types: Vec<TypeDecl>,
}

/// 메서드 안에서 호출의 인자로 쓰거나(`selectList("ns.id", vo)`) 돌려준(`return "member/list"`) 문자열과 그
/// 메서드. 빈칸이 든 글은 id·뷰 이름이 아니라 뺀다.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StringArg {
    pub value: String,
    /// 따옴표를 뺀 바이트 범위.
    pub range: Range<usize>,
    pub method: String,
    /// 메서드 이름의 바이트 범위.
    pub method_range: Range<usize>,
    /// 메서드가 든 타입의 FQN.
    pub owner: String,
}

/// 상수로 쓰거나 `+`로 이은 문자열 식(`SELECT_LIST`, `NS + "selectList"`). 이은 것은 전체가 하나다.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Composed {
    /// [`Constants::value_in`]으로 푼다.
    pub value: String,
    pub range: Range<usize>,
    /// 식이 든 타입의 FQN.
    pub owner: String,
    /// 마지막 조각의 바이트 범위(글자면 따옴표를 뺀 것).
    pub tail: Range<usize>,
    /// 마지막 조각이 상수면 그 값(`value`처럼 푼다).
    pub tail_constant: Option<String>,
}

impl JavaFile {
    /// 이 파일에서 쓴 타입 이름을 FQN으로: 점이 있으면 그대로, import(정확히 일치), 같은 패키지 순.
    pub fn resolve(&self, name: &str) -> String {
        if name.contains('.') {
            return name.to_owned();
        }
        let suffix = format!(".{name}");
        self.imports
            .iter()
            .find(|i| i.ends_with(&suffix))
            .cloned()
            .unwrap_or_else(|| qualify(self.package.as_deref(), name))
    }
}

/// 파일 하나를 분석한다. 실패하면 빈 결과.
pub fn parse_file(text: &str) -> JavaFile {
    let Some(tree) = parse(text) else {
        return JavaFile::default();
    };
    let root = tree.root_node();
    let package = package(root, text);
    let imports = children(root)
        .filter(|n| n.kind() == "import_declaration")
        // `import static`과 `import a.b.*`는 타입 하나를 가리키지 않는다.
        .filter(|n| !children(*n).any(|c| matches!(c.kind(), "static" | "asterisk")))
        .filter_map(|n| {
            children(n)
                .find(|c| matches!(c.kind(), "identifier" | "scoped_identifier"))
                .and_then(|c| c.utf8_text(text.as_bytes()).ok())
                .map(str::to_owned)
        })
        .collect();
    let mut types = Vec::new();
    collect_types(root, text, package.as_deref(), &mut types);
    JavaFile {
        package,
        imports,
        types,
    }
}

/// 커서가 가리키는 매퍼 문장을 찾을 단서.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// 문자열로 쓴 문장 id(`selectList("ns.id", vo)` 같은 DAO 방식, iBatis는 id 그대로).
    StatementId(String),
    /// Mapper 인터페이스(= namespace)의 메서드.
    Method { namespace: String, name: String },
}

/// `offset`(바이트) 위치가 가리키는 매퍼 문장 단서.
pub fn target_at(text: &str, offset: usize) -> Option<Target> {
    let tree = parse(text)?;
    let root = tree.root_node();
    let node = root.descendant_for_byte_range(offset, offset)?;
    match node.kind() {
        "string_fragment" => {
            let id = node.utf8_text(text.as_bytes()).ok()?;
            (!id.is_empty() && !id.contains(char::is_whitespace))
                .then(|| Target::StatementId(id.to_owned()))
        }
        "identifier" => {
            let parent = node.parent()?;
            let name = node.utf8_text(text.as_bytes()).ok()?.to_owned();
            let file = || JavaFile {
                package: package(root, text),
                imports: parse_file(text).imports,
                types: Vec::new(),
            };
            match parent.kind() {
                // 인터페이스에 선언한 메서드 이름.
                "method_declaration" if parent.child_by_field_name("name") == Some(node) => {
                    let interface = ancestor(parent, "interface_declaration")?;
                    let simple = field_text(interface, "name", text)?;
                    Some(Target::Method {
                        namespace: qualify(package(root, text).as_deref(), simple),
                        name,
                    })
                }
                // `sampleMapper.selectSample(vo)`: 받는 변수의 선언 타입이 Mapper다.
                "method_invocation" if parent.child_by_field_name("name") == Some(node) => {
                    let object = parent.child_by_field_name("object")?;
                    let variable = match object.kind() {
                        "identifier" => object.utf8_text(text.as_bytes()).ok()?,
                        "field_access" => field_text(object, "field", text)?,
                        _ => return None,
                    };
                    let simple = declared_type(root, variable, text)?;
                    Some(Target::Method {
                        namespace: file().resolve(&simple),
                        name,
                    })
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn parse(text: &str) -> Option<Tree> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_java::LANGUAGE.into())
        .ok()?;
    parser.parse(text, None)
}

fn children(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..node.child_count()).filter_map(move |i| node.child(i))
}

fn field_text<'t>(node: Node<'_>, field: &str, text: &'t str) -> Option<&'t str> {
    node.child_by_field_name(field)?
        .utf8_text(text.as_bytes())
        .ok()
}

fn ancestor<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    let mut current = node.parent();
    while let Some(n) = current {
        if n.kind() == kind {
            return Some(n);
        }
        current = n.parent();
    }
    None
}

fn package(root: Node<'_>, text: &str) -> Option<String> {
    let declaration = children(root).find(|n| n.kind() == "package_declaration")?;
    let name =
        children(declaration).find(|n| matches!(n.kind(), "identifier" | "scoped_identifier"))?;
    Some(name.utf8_text(text.as_bytes()).ok()?.to_owned())
}

fn qualify(package: Option<&str>, simple: &str) -> String {
    match package {
        Some(package) => format!("{package}.{simple}"),
        None => simple.to_owned(),
    }
}

fn modifiers<'a>(node: Node<'a>) -> Option<Node<'a>> {
    children(node).find(|n| n.kind() == "modifiers")
}

/// 애너테이션 이름들(마지막 이름만: `org.x.Param` → `Param`)과 그 첫 문자열 인자
/// (`@X("a")`, `@X(value = "a")`, `@X(name = "a")`).
fn annotations<'t>(node: Node<'_>, text: &'t str) -> Vec<(&'t str, Option<&'t str>)> {
    let Some(modifiers) = modifiers(node) else {
        return Vec::new();
    };
    let fragment = |literal: Node<'_>| {
        (literal.kind() == "string_literal")
            .then(|| children(literal).find(|n| n.kind() == "string_fragment"))
            .flatten()
            .and_then(|s| s.utf8_text(text.as_bytes()).ok())
    };
    children(modifiers)
        .filter(|n| matches!(n.kind(), "annotation" | "marker_annotation"))
        .filter_map(|a| {
            let name = field_text(a, "name", text)?;
            let argument = a.child_by_field_name("arguments").and_then(|args| {
                children(args).find_map(|n| match n.kind() {
                    "element_value_pair"
                        if matches!(field_text(n, "key", text), Some("value" | "name")) =>
                    {
                        fragment(n.child_by_field_name("value")?)
                    }
                    _ => fragment(n),
                })
            });
            Some((name.rsplit('.').next().unwrap_or(name), argument))
        })
        .collect()
}

fn is_static(node: Node<'_>) -> bool {
    modifiers(node).is_some_and(|m| children(m).any(|c| c.kind() == "static"))
}

fn collect_types(node: Node<'_>, text: &str, package: Option<&str>, found: &mut Vec<TypeDecl>) {
    let is_interface = node.kind() == "interface_declaration";
    if (is_interface || node.kind() == "class_declaration")
        && let Some(simple) = field_text(node, "name", text)
        && let Some(body) = node.child_by_field_name("body")
    {
        let superclass = node
            .child_by_field_name("superclass")
            .and_then(|s| children(s).find(|c| c.is_named()))
            .and_then(|ty| simple_type_name(ty, text));
        let fields = children(body)
            .filter(|n| n.kind() == "field_declaration" && !is_static(*n))
            .flat_map(|declaration| {
                let ty = declaration
                    .child_by_field_name("type")
                    .and_then(|t| simple_type_name(t, text))
                    .unwrap_or_default();
                children(declaration)
                    .filter(|d| d.kind() == "variable_declarator")
                    .filter_map(|d| d.child_by_field_name("name"))
                    .filter_map(|name| {
                        Some(Field {
                            name: name.utf8_text(text.as_bytes()).ok()?.to_owned(),
                            ty: ty.clone(),
                            range: name.byte_range(),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        let methods = children(body)
            .filter(|n| n.kind() == "method_declaration")
            .filter_map(|method| method_of(method, text))
            .collect();
        let range = node
            .child_by_field_name("name")
            .map_or(0..0, |n| n.byte_range());
        let annotated = annotations(node, text);
        let mut beans: Vec<(String, Range<usize>)> = annotated
            .iter()
            .filter(|(a, _)| BEAN_ANNOTATIONS.contains(a))
            .map(|(_, value)| {
                (
                    value.map_or_else(|| bean_name(simple), str::to_owned),
                    range.clone(),
                )
            })
            .take(1)
            .collect();
        // `@Bean` 메서드: 이름은 `@Bean("x")`·`@Bean(name = "x")`, 없으면 메서드 이름.
        beans.extend(
            children(body)
                .filter(|n| n.kind() == "method_declaration")
                .filter_map(|method| {
                    let (_, value) = annotations(method, text)
                        .into_iter()
                        .find(|(a, _)| *a == "Bean")?;
                    let name = method.child_by_field_name("name")?;
                    let name_text = name.utf8_text(text.as_bytes()).ok()?;
                    Some((value.unwrap_or(name_text).to_owned(), name.byte_range()))
                }),
        );
        let entity = annotated
            .iter()
            .find(|(a, _)| *a == "Entity")
            .map(|(_, value)| value.unwrap_or(simple).to_owned());
        let controller = annotated
            .iter()
            .any(|(a, _)| matches!(*a, "Controller" | "RestController"));
        let constants = constants_of(body, text, is_interface, simple);
        let own = (simple, constants.iter().map(|(n, _)| n.clone()).collect());
        let endpoints = if is_interface {
            Vec::new()
        } else {
            endpoints_of(node, body, text, controller, &own)
        };
        found.push(TypeDecl {
            fqn: qualify(package, simple),
            range,
            is_interface,
            superclass,
            fields,
            methods,
            beans,
            entity,
            endpoints,
            constants,
        });
    }
    for child in children(node) {
        collect_types(child, text, package, found);
    }
}

/// 메서드 안에서 호출의 인자로 쓰거나 돌려준 문자열들(DAO 방식의 문장 id, 컨트롤러의 뷰 이름을 찾는 데 쓴다).
/// 색인에 넣지 않고 물을 때 찾는다
/// (모든 파일에서 모으면 색인이 4분의 1쯤 느려진다).
pub fn string_args(text: &str) -> Vec<StringArg> {
    let mut found = Vec::new();
    if let Some(tree) = parse(text) {
        let root = tree.root_node();
        let package = package(root, text);
        collect_string_args(root, text, package.as_deref(), None, &mut found);
    }
    found
}

/// `owner`는 지금 안에 있는 (타입 FQN, 메서드 이름 노드).
fn collect_string_args<'a>(
    node: Node<'a>,
    text: &str,
    package: Option<&str>,
    owner: Option<(&str, Option<Node<'a>>)>,
    found: &mut Vec<StringArg>,
) {
    let declared;
    let mut owner = owner;
    match node.kind() {
        "class_declaration" | "interface_declaration" => {
            if let Some(simple) = field_text(node, "name", text) {
                declared = qualify(package, simple);
                owner = Some((&declared, None));
            }
        }
        // 익명 클래스의 메서드는 바깥 메서드로 본다.
        "method_declaration" => {
            if let Some((ty, None)) = owner {
                owner = Some((ty, node.child_by_field_name("name")));
            }
        }
        "string_literal"
            if node
                .parent()
                .is_some_and(|p| matches!(p.kind(), "argument_list" | "return_statement")) =>
        {
            let fragment = children(node).find(|n| n.kind() == "string_fragment");
            if let (Some(fragment), Some((ty, Some(method)))) = (fragment, owner)
                && let (Ok(value), Ok(name)) = (
                    fragment.utf8_text(text.as_bytes()),
                    method.utf8_text(text.as_bytes()),
                )
                && !value.contains(char::is_whitespace)
            {
                found.push(StringArg {
                    value: value.to_owned(),
                    range: fragment.byte_range(),
                    method: name.to_owned(),
                    method_range: method.byte_range(),
                    owner: ty.to_owned(),
                });
            }
        }
        // 상수로 쓴 값(`return VIEW_LIST;`, `list(Ids.LIST)`, `return PREFIX + "list";`)은 자리 표시로 낸다.
        "identifier" | "field_access" | "binary_expression" | "parenthesized_expression"
            if node
                .parent()
                .is_some_and(|p| matches!(p.kind(), "argument_list" | "return_statement")) =>
        {
            let simple = owner.map(|(ty, _)| ty.rsplit('.').next().unwrap_or(ty));
            if let (Some((ty, Some(method))), Some(simple)) = (owner, simple)
                && let Some(value) = string_value(node, text, &(simple, Vec::new()))
                && let Ok(name) = method.utf8_text(text.as_bytes())
            {
                found.push(StringArg {
                    value,
                    range: node.byte_range(),
                    method: name.to_owned(),
                    method_range: method.byte_range(),
                    owner: ty.to_owned(),
                });
            }
        }
        _ => {}
    }
    for child in children(node) {
        collect_string_args(child, text, package, owner, found);
    }
}

/// 글에 든 [`Composed`]들. 메서드 밖(상수의 값)도 본다.
pub fn composed(text: &str) -> Vec<Composed> {
    let mut found = Vec::new();
    if let Some(tree) = parse(text) {
        let root = tree.root_node();
        collect_composed(root, text, package(root, text).as_deref(), "", &mut found);
    }
    found
}

fn collect_composed(
    node: Node<'_>,
    text: &str,
    package: Option<&str>,
    owner: &str,
    found: &mut Vec<Composed>,
) {
    let declared = matches!(node.kind(), "class_declaration" | "interface_declaration")
        .then(|| field_text(node, "name", text))
        .flatten()
        .map(|simple| qualify(package, simple));
    let owner = declared.as_deref().unwrap_or(owner);
    let joins = |n: Node<'_>| matches!(n.kind(), "binary_expression" | "parenthesized_expression");
    let whole = node.parent().is_some_and(|p| match node.kind() {
        "identifier" | "field_access" => match p.kind() {
            "argument_list" | "return_statement" | "ternary_expression" => true,
            "variable_declarator" => p.child_by_field_name("value") == Some(node),
            "assignment_expression" => p.child_by_field_name("right") == Some(node),
            _ => false,
        },
        _ => joins(node) && !joins(p),
    });
    let own = (owner, Vec::new());
    if whole && let Some(value) = string_value(node, text, &own) {
        let mut last = node;
        while joins(last)
            && let Some(inner) = last
                .child_by_field_name("right")
                .or_else(|| children(last).find(|c| c.is_named()))
        {
            last = inner;
        }
        let literal = last.kind() == "string_literal";
        let fragment = children(last).find(|n| literal && n.kind() == "string_fragment");
        found.push(Composed {
            value,
            range: node.byte_range(),
            owner: owner.to_owned(),
            tail: fragment.unwrap_or(last).byte_range(),
            tail_constant: (!literal).then(|| string_value(last, text, &own)).flatten(),
        });
    }
    for child in children(node) {
        collect_composed(child, text, package, owner, found);
    }
}

fn method_of(method: Node<'_>, text: &str) -> Option<Method> {
    const SQL: [&str; 8] = [
        "Select",
        "Insert",
        "Update",
        "Delete",
        "SelectProvider",
        "InsertProvider",
        "UpdateProvider",
        "DeleteProvider",
    ];
    let name = method.child_by_field_name("name")?;
    let annotated = annotations(method, text)
        .iter()
        .any(|(a, _)| SQL.contains(a));
    let params = method
        .child_by_field_name("parameters")
        .map(|list| {
            children(list)
                .filter(|p| p.kind() == "formal_parameter")
                .filter_map(|p| {
                    Some(Param {
                        name: field_text(p, "name", text)?.to_owned(),
                        ty: simple_type_name(p.child_by_field_name("type")?, text)?,
                        bound: annotations(p, text)
                            .into_iter()
                            .find(|(a, _)| *a == "Param")
                            .and_then(|(_, value)| value.map(str::to_owned)),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Some(Method {
        name: name.utf8_text(text.as_bytes()).ok()?.to_owned(),
        range: name.byte_range(),
        needs_statement: method.child_by_field_name("body").is_none() && !annotated,
        params,
    })
}

/// 파일 안에서 이 이름으로 선언한 필드·지역 변수·매개변수의 타입(단순 이름).
fn declared_type(root: Node<'_>, variable: &str, text: &str) -> Option<String> {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let found = match node.kind() {
            "field_declaration" | "local_variable_declaration" => children(node)
                .filter(|n| n.kind() == "variable_declarator")
                .any(|d| field_text(d, "name", text) == Some(variable))
                .then(|| node.child_by_field_name("type"))
                .flatten(),
            "formal_parameter" => (field_text(node, "name", text) == Some(variable))
                .then(|| node.child_by_field_name("type"))
                .flatten(),
            _ => None,
        };
        if let Some(ty) = found {
            return simple_type_name(ty, text);
        }
        stack.extend(children(node));
    }
    None
}

/// JPQL 문자열 안 커서 자리: `@Query("…")`, `@NamedQuery(query = "…")`, `createQuery("…")`의 인자.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JpqlSite {
    /// 쿼리 전체(`"a " + "b"`처럼 이은 조각을 합친 것).
    pub query: String,
    /// 커서 앞까지의 쿼리.
    pub before: String,
}

pub fn jpql_at(text: &str, offset: usize) -> Option<JpqlSite> {
    let tree = parse(text)?;
    let node = tree.root_node().descendant_for_byte_range(offset, offset)?;
    let literal = std::iter::successors(Some(node), |n| n.parent())
        .take(3)
        .find(|n| n.kind() == "string_literal")?;
    // 문자열을 잇는 `+`와 괄호를 올라가 인자 자리까지.
    let mut top = literal;
    while let Some(parent) = top.parent()
        && matches!(
            parent.kind(),
            "binary_expression" | "parenthesized_expression"
        )
    {
        top = parent;
    }
    let holder = top.parent()?;
    let is_query = match holder.kind() {
        "annotation_argument_list" => annotation_name(holder.parent()?, text) == Some("Query"),
        "element_value_pair" => {
            let key = field_text(holder, "key", text);
            let annotation = holder.parent().and_then(|l| l.parent());
            match annotation.and_then(|a| annotation_name(a, text)) {
                Some("Query") => key == Some("value"),
                Some("NamedQuery") => key == Some("query"),
                _ => false,
            }
        }
        "argument_list" => holder
            .parent()
            .is_some_and(|call| field_text(call, "name", text) == Some("createQuery")),
        _ => false,
    };
    if !is_query {
        return None;
    }
    let mut query = String::new();
    let mut before = None;
    let mut stack = vec![top];
    // 조각을 앞에서부터 모은다(왼쪽 자식 먼저).
    while let Some(node) = stack.pop() {
        if matches!(node.kind(), "string_fragment" | "multiline_string_fragment") {
            let range = node.byte_range();
            if before.is_none() && range.start <= offset && offset <= range.end {
                before = Some(format!("{query}{}", &text[range.start..offset]));
            }
            query.push_str(&text[range]);
            // 이은 조각 사이를 띄운다(`"…b" + "WHERE…"`가 `bWHERE`로 붙지 않게).
            if !query.ends_with(char::is_whitespace) {
                query.push(' ');
            }
            continue;
        }
        if node.kind() == "string_literal" && node.child_count() == 2 && literal == node {
            // 빈 문자열 `""` 안의 커서.
            before.get_or_insert_with(|| query.clone());
        }
        let mut kids: Vec<Node<'_>> = children(node).collect();
        kids.reverse();
        stack.extend(kids);
    }
    Some(JpqlSite {
        query,
        before: before?,
    })
}

fn annotation_name<'t>(annotation: Node<'_>, text: &'t str) -> Option<&'t str> {
    matches!(annotation.kind(), "annotation" | "marker_annotation")
        .then(|| field_text(annotation, "name", text))
        .flatten()
        .map(|name| name.rsplit('.').next().unwrap_or(name))
}

/// `@GeneratedValue(strategy = GenerationType.IDENTITY)`(정적 import한 `IDENTITY` 포함)의 바이트 범위.
pub fn identity_generators(text: &str) -> Vec<Range<usize>> {
    let Some(tree) = parse(text) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        if annotation_name(node, text) == Some("GeneratedValue")
            && node
                .child_by_field_name("arguments")
                .and_then(|a| a.utf8_text(text.as_bytes()).ok())
                .is_some_and(|args| args.contains("IDENTITY"))
        {
            found.push(node.byte_range());
            continue;
        }
        stack.extend(children(node));
    }
    found.sort_by_key(|r| r.start);
    found
}

/// `SampleMapper`, `a.b.SampleMapper`, `List<X>`에서 바깥 타입 이름(점이 있으면 그대로 둔다).
fn simple_type_name(ty: Node<'_>, text: &str) -> Option<String> {
    let name_node = match ty.kind() {
        "generic_type" => children(ty).next()?,
        _ => ty,
    };
    Some(name_node.utf8_text(text.as_bytes()).ok()?.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 컨트롤러의_요청_매핑을_공통_경로와_함께_모은다() {
        let text = r#"package egov.board.web;

@Controller
@RequestMapping("/board")
public class BoardController {
    @RequestMapping("/list.do")
    public String list() { return "x"; }

    @RequestMapping(value = {"/view.do", "/detail.do"}, method = RequestMethod.GET)
    public String view() { return "x"; }

    @PostMapping(path = "save.do")
    public void save() {}

    @RequestMapping(value = "/del.do", method = {RequestMethod.POST, RequestMethod.DELETE})
    public String 삭제() { return "x"; }

    @GetMapping
    public String index() { return "x"; }

    @RequestMapping(Urls.HIDDEN)
    public String constant() { return "x"; }

    public String helper() { return "x"; }
}

@RestController
public class ApiController {
    @GetMapping("/api/items")
    public List<String> items() { return null; }
}

public class NotController {
    @RequestMapping("/no.do")
    public void x() {}
}
"#;
        let file = parse_file(text);
        let labels: Vec<String> = file
            .types
            .iter()
            .flat_map(|t| t.endpoints.iter().map(Endpoint::label))
            .collect();
        assert_eq!(
            labels,
            [
                "@/board/list.do",
                "@/board/view.do -- GET",
                "@/board/detail.do -- GET",
                "@/board/save.do -- POST",
                "@/board/del.do -- POST,DELETE",
                "@/board -- GET",
                "@/board/\u{1}Urls.HIDDEN\u{1}",
                "@/api/items -- GET",
            ]
        );
        let voids: Vec<&str> = file.types[0]
            .endpoints
            .iter()
            .filter(|e| e.void)
            .map(|e| e.method.as_str())
            .collect();
        assert_eq!(voids, ["save"]);
        // 위치는 처리 메서드 이름(UTF-16): `삭제`는 두 글자다.
        let delete = &file.types[0].endpoints[4];
        assert_eq!(delete.location.start.line, 15);
        assert_eq!(
            delete.location.end.character - delete.location.start.character,
            2
        );
        assert_eq!(join_path("", ""), "/");
        assert_eq!(join_path("/a/", "/b/"), "/a/b/");
    }

    const MAPPER: &str = r#"package egov.sample.service.impl;

import org.apache.ibatis.annotations.Select;
import org.apache.ibatis.annotations.Param;
import static java.util.Collections.emptyList;
import egov.com.*;

@Mapper("sampleMapper")
public interface SampleMapper {
    List<SampleVO> selectSampleList(SampleVO vo);
    @Select("SELECT 1")
    int selectOne();
    default int helper() { return 0; }
    int updateName(@Param("id") String id, @Param("name") String name);
}
"#;

    const SERVICE: &str = r#"package egov.sample.service.impl;

import egov.other.OtherMapper;

public class SampleServiceImpl {
    @Resource(name = "sampleMapper")
    private SampleMapper sampleMapper;
    private OtherMapper other;

    public List<SampleVO> list(SampleVO vo) {
        dao.selectList("egov.sample.service.impl.SampleMapper.selectSampleList", vo);
        other.selectX(vo);
        return this.sampleMapper.selectSampleList(vo);
    }
}
"#;

    const VO: &str = r#"package egov.sample.service;

import egov.com.cmm.ComDefaultVO;

public class SampleVO extends ComDefaultVO implements Serializable {
    private static final long serialVersionUID = 1L;
    private String id;
    private String name, description;
    private List<FileVO> files;
}
"#;

    #[test]
    fn 인터페이스와_xml이_필요한_메서드와_매개변수를_모은다() {
        let file = parse_file(MAPPER);
        assert_eq!(
            file.imports,
            [
                "org.apache.ibatis.annotations.Select",
                "org.apache.ibatis.annotations.Param"
            ],
            "static·* import 제외"
        );
        let mapper = &file.types[0];
        assert!(mapper.is_interface);
        assert_eq!(mapper.fqn, "egov.sample.service.impl.SampleMapper");
        let methods: Vec<(&str, bool)> = mapper
            .methods
            .iter()
            .map(|m| (m.name.as_str(), m.needs_statement))
            .collect();
        assert_eq!(
            methods,
            [
                ("selectSampleList", true),
                ("selectOne", false),
                ("helper", false),
                ("updateName", true)
            ],
            "@Select와 default 메서드는 XML 문장이 필요 없다"
        );
        assert_eq!(&MAPPER[mapper.methods[0].range.clone()], "selectSampleList");
        assert_eq!(mapper.methods[0].params[0].ty, "SampleVO");
        let bound: Vec<_> = mapper.methods[3]
            .params
            .iter()
            .map(|p| p.bound.as_deref())
            .collect();
        assert_eq!(bound, [Some("id"), Some("name")]);
        assert!(parse_file(SERVICE).types.iter().all(|t| !t.is_interface));
    }

    #[test]
    fn vo의_인스턴스_필드와_상위_클래스를_모은다() {
        let file = parse_file(VO);
        let vo = &file.types[0];
        assert_eq!(vo.fqn, "egov.sample.service.SampleVO");
        assert_eq!(vo.superclass.as_deref(), Some("ComDefaultVO"));
        let fields: Vec<(&str, &str)> = vo
            .fields
            .iter()
            .map(|f| (f.name.as_str(), f.ty.as_str()))
            .collect();
        assert_eq!(
            fields,
            [
                ("id", "String"),
                ("name", "String"),
                ("description", "String"),
                ("files", "List")
            ],
            "static 상수 제외, 한 줄 여러 선언"
        );
        assert_eq!(
            file.resolve("ComDefaultVO"),
            "egov.com.cmm.ComDefaultVO",
            "import"
        );
        assert_eq!(
            file.resolve("FileVO"),
            "egov.sample.service.FileVO",
            "같은 패키지"
        );
        assert_eq!(file.resolve("a.b.C"), "a.b.C");
    }

    #[test]
    fn spring_빈_이름과_jpa_엔티티를_모은다() {
        let config = r#"package egov.sample;
@Service("sampleService")
public class SampleServiceImpl {}
@Repository
class URLDao {}
@Component(value = "named")
class Named {}
@Configuration
public class AppConfig {
    @Bean
    public DataSource dataSource() { return null; }
    @Bean(name = "txManager")
    public Tx transactionManager() { return null; }
}
@Entity(name = "Board")
@Table(name = "TB_BOARD")
public class BoardEntity {
    @Id @GeneratedValue(strategy = GenerationType.IDENTITY)
    private Long id;
}
"#;
        let file = parse_file(config);
        let beans: Vec<&str> = file
            .types
            .iter()
            .flat_map(|t| t.beans.iter().map(|(name, _)| name.as_str()))
            .collect();
        assert_eq!(
            beans,
            [
                "sampleService",
                "URLDao",
                "named",
                "appConfig",
                "dataSource",
                "txManager"
            ],
            "기본 이름은 첫 두 글자가 대문자면 그대로"
        );
        let entity = file.types.iter().find(|t| t.entity.is_some()).unwrap();
        assert_eq!(entity.entity.as_deref(), Some("Board"));
        assert_eq!(&config[entity.range.clone()], "BoardEntity");
        assert_eq!(&config[entity.fields[0].range.clone()], "id");
        let identity = identity_generators(config);
        assert_eq!(identity.len(), 1);
        assert!(config[identity[0].clone()].starts_with("@GeneratedValue"));
    }

    #[test]
    fn jpql_문자열_자리를_안다() {
        let repo = r#"interface BoardRepository {
    @Query("SELECT b FROM Board b " + "WHERE b.ti")
    List<Board> find();
    @Query(value = "", nativeQuery = false)
    List<Board> empty();
    @Column(name = "TITLE") String notQuery();
    default void x(EntityManager em) { em.createQuery("UPDATE Board b SET b.") ; em.find("FROM X"); }
}"#;
        let at = |needle: &str| jpql_at(repo, repo.find(needle).unwrap() + needle.len());
        let site = at("b.ti").unwrap();
        assert_eq!(site.before, "SELECT b FROM Board b WHERE b.ti");
        assert!(site.query.starts_with("SELECT b FROM Board b"));
        assert_eq!(at("value = \"").unwrap().before, "", "빈 문자열");
        assert!(at("name = \"TI").is_none(), "@Column은 쿼리가 아니다");
        assert_eq!(at("SET b.").unwrap().before, "UPDATE Board b SET b.");
        assert!(at("FROM X").is_none(), "createQuery가 아닌 호출");
    }

    #[test]
    fn 커서_위치의_매퍼_문장_단서를_찾는다() {
        let at = |text: &str, needle: &str| target_at(text, text.find(needle).unwrap() + 2);
        assert_eq!(
            at(MAPPER, "selectSampleList"),
            Some(Target::Method {
                namespace: "egov.sample.service.impl.SampleMapper".into(),
                name: "selectSampleList".into()
            }),
            "선언"
        );
        assert_eq!(
            at(SERVICE, "egov.sample.service.impl.SampleMapper.select"),
            Some(Target::StatementId(
                "egov.sample.service.impl.SampleMapper.selectSampleList".into()
            )),
            "DAO 문자열 id"
        );
        assert_eq!(
            at(SERVICE, "selectX"),
            Some(Target::Method {
                namespace: "egov.other.OtherMapper".into(),
                name: "selectX".into()
            }),
            "import로 정규화"
        );
        let call = SERVICE.rfind("selectSampleList").unwrap() + 2;
        assert_eq!(
            target_at(SERVICE, call),
            Some(Target::Method {
                namespace: "egov.sample.service.impl.SampleMapper".into(),
                name: "selectSampleList".into()
            }),
            "this.필드 호출, 같은 패키지로 정규화"
        );
        assert_eq!(at(SERVICE, "class SampleServiceImpl"), None);
    }

    #[test]
    fn 상수로_돌려주는_뷰_이름을_푼다() {
        let views = parse_file(
            "package egov.web;\n\npublic class Views {\n    public static final String LIST = \"member/list\";\n    public static final String SAME = \"other/same\";\n}\n",
        );
        let source = r#"package egov.web;

@Controller
public class MemberController {
    private static final String SAME = "member/same";
    private static final String PREFIX = "member/";

    public String list() { return Views.LIST; }
    public String same() { return SAME; }
    public String joined() { return PREFIX + "view"; }
    public String local() { String v = "x"; return v; }
    public String literal() { return "member/raw"; }
}
"#;
        let controller = parse_file(source);
        let args = string_args(source);
        let constants = Constants::collect([&views, &controller]);
        let found: Vec<(&str, Option<String>)> = args
            .iter()
            .map(|a| (a.method.as_str(), constants.value_of(a)))
            .collect();
        assert_eq!(
            found,
            [
                ("list", Some("member/list".into())),
                ("same", Some("member/same".into())),
                ("joined", Some("member/view".into())),
                ("local", None),
                ("literal", Some("member/raw".into())),
            ],
            "자기 타입의 상수가 먼저, 지역 변수는 모름"
        );
        // 돌려주는 식 전체가 자리다(정의로 이동할 때 커서가 그 안이면 푼다).
        assert_eq!(&source[args[0].range.clone()], "Views.LIST");
        let mut names = constants.names_containing("same");
        names.sort();
        assert_eq!(names, ["SAME"]);
    }

    #[test]
    fn 상수로_쓴_요청_경로를_프로젝트의_상수로_푼다() {
        let urls = parse_file(
            "package egov.web;\n\npublic interface Urls {\n    String BASE = \"/member\";\n    String LIST = BASE + \"/list.do\";\n    int SIZE = 10;\n}\n",
        );
        let other = parse_file(
            "package egov.a;\n\npublic class Paths {\n    public static final String VIEW = \"/view.do\";\n    public static final String TWICE = \"/1.do\";\n    static final String SAME = \"/a.do\";\n    private final String INSTANCE = \"/x.do\";\n    public static String NOT_FINAL = \"/y.do\";\n}\n",
        );
        let third = parse_file(
            "package egov.b;\n\npublic class More {\n    public static final String SAME = \"/b.do\";\n    public static final String TWICE = \"/2.do\";\n}\n",
        );
        let controller = parse_file(
            r#"package egov.web;

import static egov.a.Paths.VIEW;

@Controller
@RequestMapping(Urls.BASE)
public class MemberController {
    private static final String EDIT = "/edit.do";
    private static final String SAME = "/mine.do";

    @RequestMapping(egov.web.Urls.LIST)
    public String list() { return "x"; }

    @GetMapping({VIEW, EDIT, "/raw.do", (Urls.BASE + "/p.do")})
    public String many() { return "x"; }

    @RequestMapping(SAME)
    public String same() { return "x"; }

    @RequestMapping(Lib.PATH)
    public String library() { return "x"; }

    @RequestMapping(NOT_FINAL)
    public String field() { return "x"; }

    @RequestMapping(TWICE)
    public String twice() { return "x"; }
}
"#,
        );
        assert_eq!(
            urls.types[0].constants.len(),
            2,
            "인터페이스의 String 필드만"
        );
        assert_eq!(
            other.types[0]
                .constants
                .iter()
                .map(|(n, _)| n.as_str())
                .collect::<Vec<_>>(),
            ["VIEW", "TWICE", "SAME", "INSTANCE"],
            "final만"
        );
        let files = [&urls, &other, &third, &controller];
        let constants = Constants::collect(files);
        let paths: Vec<Option<String>> = controller.types[0]
            .endpoints
            .iter()
            .map(|e| constants.resolve(&e.path, &controller.types[0].fqn))
            .collect();
        let some = |p: &str| Some(p.to_owned());
        assert_eq!(
            paths,
            [
                // 클래스 경로도 상수, 상수가 다른 상수를 쓴다.
                some("/member/member/list.do"),
                // 정적 import, 자기 상수, 글자, 괄호 안의 이어 붙이기.
                some("/member/view.do"),
                some("/member/edit.do"),
                some("/member/raw.do"),
                some("/member/member/p.do"),
                // 같은 이름(SAME)이 다른 클래스에도 있어도 자기 것이다.
                some("/member/mine.do"),
                // 라이브러리의 상수, 상수가 아닌 필드, 두 클래스에 있는 이름을 정적 import로 쓴 것은 풀지 못한다
                // (클래스 경로로 잘못 두지 않는다).
                None,
                None,
                None,
            ]
        );
        // 서로를 가리키는 상수.
        let looped = parse_file(
            "class L {\n    static final String A = B;\n    static final String B = A;\n    @RequestMapping(A) void a() {}\n}\n",
        );
        let constants = Constants::collect([&looped]);
        assert_eq!(
            constants.resolve(&looped.types[0].constants[0].1, "L"),
            None
        );
    }
}
