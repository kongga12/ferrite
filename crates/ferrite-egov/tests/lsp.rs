//! `ferrite-egov-ls`를 Ferrite의 LSP 클라이언트로 띄워 실제 통신으로 진단을 확인한다.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ferrite_lsp::client::{LanguageServer, ServerCommand, ServerEvent, parse_diagnostics};
use ferrite_lsp::position::{PositionEncoding, from_lsp};
use ferrite_lsp::watch::FileChange;
use lsp_types::Diagnostic;
use ropey::Rope;

fn project(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ferrite-egov-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("src/main/resources/mapper")).unwrap();
    fs::canonicalize(&dir)
        .map(|p| match p.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
            Some(plain) => PathBuf::from(plain),
            None => p,
        })
        .unwrap()
}

/// 이 파일의 진단이 올 때까지 기다린다.
fn diagnostics_for(lsp: &LanguageServer, file: &str) -> Vec<Diagnostic> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        for event in lsp.poll_events() {
            match event {
                ServerEvent::Notification { method, params }
                    if method == "textDocument/publishDiagnostics" =>
                {
                    let (path, diagnostics) = parse_diagnostics(&params).unwrap();
                    if path.file_name().is_some_and(|n| n == file) {
                        return diagnostics;
                    }
                }
                ServerEvent::Exited(reason) => panic!("서버가 끝남: {reason}"),
                _ => {}
            }
        }
        assert!(Instant::now() < deadline, "진단이 오지 않음");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn 매퍼를_열면_sql_injection과_참조_진단을_보내고_고치면_지운다() {
    let root = project("lsp");
    let mappers = root.join("src/main/resources/mapper");
    // 디스크에만 있는 다른 매퍼: 색인으로 찾아야 하는 공통 조각.
    fs::write(
        mappers.join("Common_SQL.xml"),
        r#"<mapper namespace="common"><sql id="paging">LIMIT 10</sql></mapper>"#,
    )
    .unwrap();
    // 빌드 결과물 안의 사본은 색인하지 않는다.
    fs::create_dir_all(root.join("target/classes")).unwrap();
    fs::write(
        root.join("target/classes/Only_SQL.xml"),
        r#"<mapper namespace="onlyInTarget"><sql id="x">1</sql></mapper>"#,
    )
    .unwrap();

    let file = mappers.join("Board_SQL.xml");
    let text = "<mapper namespace=\"board\">\n  <!-- 게시판 -->\n  <select id=\"list\">\n    SELECT * FROM 게시판 WHERE 제목 LIKE '%${keyword}%'\n    <include refid=\"common.paging\"/>\n    <include refid=\"onlyInTarget.x\"/>\n  </select>\n</mapper>\n";
    fs::write(&file, text).unwrap();

    let command = ServerCommand {
        program: env!("CARGO_BIN_EXE_ferrite-egov-ls").into(),
        ..Default::default()
    };
    let lsp = LanguageServer::start(&command, &root, || {}).unwrap();
    lsp.did_open(&file, "xml", 1, text);
    let diagnostics = diagnostics_for(&lsp, "Board_SQL.xml");
    assert_eq!(
        lsp.encoding(),
        PositionEncoding::Utf16,
        "다른 서버와 결과를 합치므로 그 서버들과 같은 UTF-16"
    );

    let rope = Rope::from_str(text);
    let spans: Vec<(String, String)> = diagnostics
        .iter()
        .map(|d| {
            let start = from_lsp(&rope, d.range.start, lsp.encoding());
            let end = from_lsp(&rope, d.range.end, lsp.encoding());
            let code = match &d.code {
                Some(lsp_types::NumberOrString::String(code)) => code.clone(),
                other => format!("{other:?}"),
            };
            (code, rope.slice(start..end).to_string())
        })
        .collect();
    assert_eq!(
        spans,
        [
            ("sql-injection".to_owned(), "${keyword}".to_owned()),
            ("unresolved-ref".to_owned(), "onlyInTarget.x".to_owned()),
        ],
        "한글 앞뒤 위치도 정확해야 하고, common.paging은 디스크 색인으로 찾는다"
    );

    let fixed = text
        .replace("'%${keyword}%'", "'%' || #{keyword} || '%'")
        .replace("    <include refid=\"onlyInTarget.x\"/>\n", "");
    lsp.did_change_full(&file, 2, &fixed);
    assert!(
        diagnostics_for(&lsp, "Board_SQL.xml").is_empty(),
        "고치면 지운다"
    );

    drop(lsp);
    for _ in 0..50 {
        if fs::remove_dir_all(&root).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// 요청의 응답이 올 때까지 기다린다(그사이 온 진단은 버린다).
fn response(lsp: &LanguageServer, id: i64) -> serde_json::Value {
    answer(lsp, id).unwrap_or_else(|e| panic!("오류 응답: {}", e.message))
}

/// `response`와 같고, 오류 응답이면 그 오류를 돌려준다.
fn answer(
    lsp: &LanguageServer,
    id: i64,
) -> Result<serde_json::Value, ferrite_lsp::client::RpcError> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        for event in lsp.poll_events() {
            match event {
                ServerEvent::Response { id: got, result } if got == id => {
                    return result;
                }
                ServerEvent::Exited(reason) => panic!("서버가 끝남: {reason}"),
                _ => {}
            }
        }
        assert!(Instant::now() < deadline, "응답이 오지 않음");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn 매퍼_xml과_java_사이를_정의로_이동하고_xml_문장이_없는_메서드를_경고한다() {
    use ferrite_lsp::features::{parse_locations, position_params};

    let root = project("nav");
    let java_dir = root.join("src/main/java/egov/sample");
    fs::create_dir_all(&java_dir).unwrap();
    let mappers = root.join("src/main/resources/mapper");
    let mapper_java = java_dir.join("SampleMapper.java");
    fs::write(
        &mapper_java,
        "package egov.sample;\n\npublic interface SampleMapper {\n    List<SampleVO> selectSampleList(SampleVO vo);\n    int deleteSample(String id);\n}\n",
    )
    .unwrap();
    let service = java_dir.join("SampleServiceImpl.java");
    let service_text = "package egov.sample;\n\npublic class SampleServiceImpl {\n    private SampleMapper sampleMapper;\n\n    public List<SampleVO> list(SampleVO vo) {\n        dao.list(\"Board.selectBoard\", vo);\n        return sampleMapper.selectSampleList(vo);\n    }\n}\n";
    fs::write(&service, service_text).unwrap();
    fs::write(
        mappers.join("Common_SQL.xml"),
        "<mapper namespace=\"common\">\n  <sql id=\"paging\">LIMIT 10</sql>\n</mapper>\n",
    )
    .unwrap();
    fs::write(
        mappers.join("Board_SQL.xml"),
        "<sqlMap namespace=\"Board\">\n  <select id=\"Board.selectBoard\">SELECT 1</select>\n</sqlMap>\n",
    )
    .unwrap();
    let sample_xml = mappers.join("Sample_SQL.xml");
    let sample_text = "<mapper namespace=\"egov.sample.SampleMapper\">\n  <select id=\"selectSampleList\">\n    SELECT * FROM sample\n    <include refid=\"common.paging\"/>\n  </select>\n</mapper>\n";
    fs::write(&sample_xml, sample_text).unwrap();

    let command = ServerCommand {
        program: env!("CARGO_BIN_EXE_ferrite-egov-ls").into(),
        ..Default::default()
    };
    let mut lsp = LanguageServer::start(&command, &root, || {}).unwrap();
    let encoding = lsp.encoding();
    let definition =
        |lsp: &mut LanguageServer, path: &std::path::Path, text: &str, needle: &str| {
            let rope = Rope::from_str(text);
            let char_idx = rope.byte_to_char(text.find(needle).unwrap() + 1);
            let params = position_params(path, &rope, char_idx, encoding).unwrap();
            let id = lsp.request("textDocument/definition", params);
            response(lsp, id)
        };
    let lines_of = |result: &serde_json::Value| -> Vec<(String, u32)> {
        parse_locations(result)
            .into_iter()
            .map(|t| {
                let name = t.path.file_name().unwrap().to_string_lossy().into_owned();
                (name, t.range.start.line)
            })
            .collect()
    };

    lsp.did_open(&sample_xml, "xml", 1, sample_text);
    lsp.did_open(&service, "java", 1, service_text);
    assert_eq!(
        lines_of(&definition(
            &mut lsp,
            &sample_xml,
            sample_text,
            "common.paging"
        )),
        [("Common_SQL.xml".to_owned(), 1)],
        "refid → 다른 파일의 <sql>"
    );
    assert_eq!(
        lines_of(&definition(
            &mut lsp,
            &sample_xml,
            sample_text,
            "selectSampleList"
        )),
        [("SampleMapper.java".to_owned(), 3)],
        "문장 id → Mapper 인터페이스 메서드"
    );
    assert_eq!(
        lines_of(&definition(
            &mut lsp,
            &service,
            service_text,
            "selectSampleList"
        )),
        [("Sample_SQL.xml".to_owned(), 1)],
        "Mapper 호출 → XML 문장(필드 타입으로 Mapper를 찾음)"
    );
    assert_eq!(
        lines_of(&definition(
            &mut lsp,
            &service,
            service_text,
            "Board.selectBoard"
        )),
        [("Board_SQL.xml".to_owned(), 1)],
        "DAO 문자열 id → iBatis 문장"
    );
    // 구현 찾기: Mapper 메서드는 XML 문장, DAO 문자열 id는 아니다(정의 이동이다).
    let implementation = |lsp: &mut LanguageServer, needle: &str| {
        let rope = Rope::from_str(service_text);
        let char_idx = rope.byte_to_char(service_text.find(needle).unwrap() + 1);
        let params = position_params(&service, &rope, char_idx, encoding).unwrap();
        let id = lsp.request("textDocument/implementation", params);
        response(lsp, id)
    };
    assert_eq!(
        lines_of(&implementation(&mut lsp, "selectSampleList")),
        [("Sample_SQL.xml".to_owned(), 1)]
    );
    assert!(implementation(&mut lsp, "Board.selectBoard").is_null());

    let mapper_text = fs::read_to_string(&mapper_java).unwrap();
    lsp.did_open(&mapper_java, "java", 1, &mapper_text);
    let warnings = diagnostics_for(&lsp, "SampleMapper.java");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].message.contains("deleteSample"));
    assert_eq!(warnings[0].range.start.line, 4);

    // 매퍼 XML을 닫으면 디스크가 기준이다. 디스크에서 문장을 더하면(에이전트·git) 경고가 사라진다.
    lsp.did_close(&sample_xml);
    assert_eq!(diagnostics_for(&lsp, "SampleMapper.java").len(), 1);
    fs::write(
        &sample_xml,
        sample_text.replace(
            "</mapper>",
            "  <delete id=\"deleteSample\">DELETE FROM sample</delete>\n</mapper>",
        ),
    )
    .unwrap();
    lsp.did_change_watched_files(&[(sample_xml.clone(), FileChange::Changed)]);
    let warnings = diagnostics_for(&lsp, "SampleMapper.java");
    assert!(warnings.is_empty(), "{warnings:?}");

    drop(lsp);
    for _ in 0..50 {
        if fs::remove_dir_all(&root).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn 매퍼에서_vo_필드와_param_이름과_클래스_이름을_완성한다() {
    use ferrite_lsp::features::{completion_params, parse_completion};

    let root = project("complete");
    let java = |path: &str, text: &str| {
        let file = root.join("src/main/java").join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    };
    java(
        "egov/com/ComDefaultVO.java",
        "package egov.com;\npublic class ComDefaultVO {\n    private int pageIndex;\n}\n",
    );
    java(
        "egov/sample/SampleVO.java",
        "package egov.sample;\nimport egov.com.ComDefaultVO;\npublic class SampleVO extends ComDefaultVO {\n    private static final long serialVersionUID = 1L;\n    private String id;\n    private UserVO user;\n}\n",
    );
    java(
        "egov/sample/UserVO.java",
        "package egov.sample;\npublic class UserVO {\n    private String userNm;\n}\n",
    );
    java(
        "egov/sample/SampleMapper.java",
        "package egov.sample;\npublic interface SampleMapper {\n    List<SampleVO> selectList(SampleVO vo);\n    int update(@Param(\"key\") String key, @Param(\"vo\") SampleVO vo);\n}\n",
    );
    let resources = root.join("src/main/resources");
    fs::write(
        resources.join("mybatis-config.xml"),
        "<configuration><typeAliases><package name=\"egov.sample\"/></typeAliases></configuration>\n",
    )
    .unwrap();

    let command = ServerCommand {
        program: env!("CARGO_BIN_EXE_ferrite-egov-ls").into(),
        ..Default::default()
    };
    let mut lsp = LanguageServer::start(&command, &root, || {}).unwrap();
    let encoding = lsp.encoding();
    // `|` 자리에서 자동완성한다. 문서마다 새 파일로 연다.
    let mut serial = 0;
    let mut complete = |lsp: &mut LanguageServer, marked: &str| {
        serial += 1;
        let file = resources.join(format!("mapper/Doc{serial}_SQL.xml"));
        let offset = marked.find('|').unwrap();
        let text = marked.replace('|', "");
        lsp.did_open(&file, "xml", 1, &text);
        let rope = Rope::from_str(&text);
        let params =
            completion_params(&file, &rope, rope.byte_to_char(offset), encoding, None).unwrap();
        let id = lsp.request("textDocument/completion", params);
        let result = response(lsp, id);
        let list = parse_completion(&result, &rope, encoding);
        let mut labels: Vec<String> = list.items.iter().map(|c| c.label.clone()).collect();
        labels.sort();
        (labels, list.items)
    };
    let mapper = |body: &str| {
        format!("<mapper namespace=\"egov.sample.SampleMapper\">\n{body}\n</mapper>\n")
    };

    let (labels, _) = complete(
        &mut lsp,
        &mapper(
            "<select id=\"other\" parameterType=\"sampleVO\">SELECT * WHERE id = #{|}</select>",
        ),
    );
    assert_eq!(
        labels,
        ["id", "pageIndex", "user"],
        "패키지 별칭, 상속 필드, static 제외"
    );

    let (labels, _) = complete(
        &mut lsp,
        &mapper("<select id=\"selectList\">SELECT * WHERE nm = #{user.|}</select>"),
    );
    assert_eq!(
        labels,
        ["userNm"],
        "parameterType이 없으면 Mapper 메서드 매개변수, 점으로 내려가기"
    );

    let (labels, _) = complete(
        &mut lsp,
        &mapper("<update id=\"update\">SET a = #{|}</update>"),
    );
    assert_eq!(labels, ["key", "vo"], "@Param 이름");
    let (labels, _) = complete(
        &mut lsp,
        &mapper("<update id=\"update\">SET a = #{vo.|}</update>"),
    );
    assert_eq!(labels, ["id", "pageIndex", "user"]);

    let (_, items) = complete(
        &mut lsp,
        &mapper("<select id=\"a\" resultType=\"Sample|\">SELECT 1</select>"),
    );
    let vo = items
        .iter()
        .find(|c| c.label == "SampleVO")
        .expect("SampleVO 후보");
    assert_eq!(vo.text, "egov.sample.SampleVO", "고르면 FQN");
    assert!(vo.range.is_some(), "속성값 전체를 바꾼다");
    assert!(
        items.iter().all(|c| c.label != "UserVO"),
        "친 값으로 거른다"
    );

    let (labels, _) = complete(
        &mut lsp,
        &mapper(
            "<resultMap id=\"m\" type=\"egov.sample.UserVO\">\n  <result property=\"|\" column=\"user_nm\"/>\n</resultMap>",
        ),
    );
    assert_eq!(labels, ["userNm"], "resultMap property");

    let (labels, _) = complete(
        &mut lsp,
        "<sqlMap namespace=\"Sample\">\n<typeAlias alias=\"searchVO\" type=\"egov.sample.SampleVO\"/>\n<select id=\"s\" parameterClass=\"searchVO\">WHERE a = #id# AND b = #|</select>\n</sqlMap>\n",
    );
    assert_eq!(
        labels,
        ["id", "pageIndex", "user"],
        "iBatis #…#, sqlMap typeAlias"
    );

    let (labels, _) = complete(
        &mut lsp,
        &mapper("<select id=\"m\" parameterType=\"hashmap\">WHERE a = #{|}</select>"),
    );
    assert!(labels.is_empty(), "Map은 속성을 알 수 없다");

    drop(lsp);
    for _ in 0..50 {
        if fs::remove_dir_all(&root).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn jsp를_열면_이스케이프_없는_출력을_알리고_고치면_지운다() {
    let root = project("jsp");
    let file = root.join("list.jsp");
    let text = "<%@ page contentType=\"text/html; charset=UTF-8\" %>\n<h1>${vo.제목}</h1>\n<input name=\"q\" value=\"${param.q}\">\n";
    fs::write(&file, text).unwrap();

    let command = ServerCommand {
        program: env!("CARGO_BIN_EXE_ferrite-egov-ls").into(),
        ..Default::default()
    };
    let lsp = LanguageServer::start(&command, &root, || {}).unwrap();
    lsp.did_open(&file, "jsp", 1, text);
    let rope = Rope::from_str(text);
    let found: Vec<(String, Option<lsp_types::DiagnosticSeverity>)> =
        diagnostics_for(&lsp, "list.jsp")
            .iter()
            .map(|d| {
                let start = from_lsp(&rope, d.range.start, lsp.encoding());
                let end = from_lsp(&rope, d.range.end, lsp.encoding());
                (rope.slice(start..end).to_string(), d.severity)
            })
            .collect();
    assert_eq!(
        found,
        [
            (
                "${vo.제목}".to_owned(),
                Some(lsp_types::DiagnosticSeverity::INFORMATION)
            ),
            (
                "${param.q}".to_owned(),
                Some(lsp_types::DiagnosticSeverity::WARNING)
            ),
        ],
        "저장된 값은 정보, 요청 값은 경고. 한글 뒤 위치도 맞아야 한다"
    );

    let fixed = text
        .replace("${vo.제목}", "<c:out value=\"${vo.제목}\"/>")
        .replace("${param.q}", "${fn:escapeXml(param.q)}");
    lsp.did_change_full(&file, 2, &fixed);
    assert!(
        diagnostics_for(&lsp, "list.jsp").is_empty(),
        "고치면 지운다"
    );

    drop(lsp);
    for _ in 0..50 {
        if fs::remove_dir_all(&root).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn properties를_열면_뒤에서_덮는_키를_알리고_고치면_지운다() {
    let root = project("properties");
    let file = root.join("message.properties");
    let text = "제목=1\nmsg.save=저장\nmsg.del=삭제\nmsg.save : 저장함\n#msg.del=x\n제목=2\nmsg.save=저장됨\n";
    fs::write(&file, text).unwrap();

    let command = ServerCommand {
        program: env!("CARGO_BIN_EXE_ferrite-egov-ls").into(),
        ..Default::default()
    };
    let lsp = LanguageServer::start(&command, &root, || {}).unwrap();
    lsp.did_open(&file, "properties", 1, text);
    let rope = Rope::from_str(text);
    let found: Vec<(usize, String, bool)> = diagnostics_for(&lsp, "message.properties")
        .iter()
        .map(|d| {
            let start = from_lsp(&rope, d.range.start, lsp.encoding());
            let end = from_lsp(&rope, d.range.end, lsp.encoding());
            let last = match d.range.start.line {
                0 => "6번째 줄",
                _ => "7번째 줄",
            };
            assert_eq!(d.severity, Some(lsp_types::DiagnosticSeverity::WARNING));
            (
                d.range.start.line as usize + 1,
                rope.slice(start..end).to_string(),
                d.message.contains(last),
            )
        })
        .collect();
    assert_eq!(
        found,
        [
            (1, "제목".to_owned(), true),
            (2, "msg.save".to_owned(), true),
            (4, "msg.save".to_owned(), true),
        ],
        "마지막 것만 빼고 알리고, 어느 줄이 덮는지 적는다"
    );

    let fixed = "제목=2\nmsg.del=삭제\nmsg.save=저장됨\n";
    lsp.did_change_full(&file, 2, fixed);
    assert!(
        diagnostics_for(&lsp, "message.properties").is_empty(),
        "고치면 지운다"
    );

    drop(lsp);
    for _ in 0..50 {
        if fs::remove_dir_all(&root).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn jsp에서_taglib을_완성하고_include와_뷰_이름으로_이동한다() {
    use ferrite_lsp::features::{
        completion_params, parse_completion, parse_locations, position_params,
    };

    let root = project("jspnav");
    let web = root.join("src/main/webapp");
    let write = |path: &str, text: &str| {
        let file = web.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, text).unwrap();
        file
    };
    // 시험용 TLD 하나를 uri로도, web.xml 매핑으로도 쓴다.
    write(
        "WEB-INF/tlds/test.tld",
        "<taglib><uri>http://example.com/t</uri>\n<tag><name>out</name><description>출력</description>\n<attribute><name>value</name><required>true</required></attribute>\n<attribute><name>escapeXml</name></attribute>\n<attribute><name>default</name></attribute></tag>\n<tag><name>if</name><attribute><name>test</name><required>true</required></attribute></tag>\n<function><name>length</name><function-signature>int length(java.lang.Object)</function-signature></function></taglib>\n",
    );
    write(
        "WEB-INF/web.xml",
        "<web-app><jsp-config><taglib><taglib-uri>/customs</taglib-uri><taglib-location>/WEB-INF/tlds/test.tld</taglib-location></taglib></jsp-config></web-app>\n",
    );
    write(
        "WEB-INF/config/dispatcher-servlet.xml",
        "<beans><bean class=\"org.springframework.web.servlet.view.UrlBasedViewResolver\" p:prefix=\"/WEB-INF/jsp/\" p:suffix=\".jsp\"/></beans>\n",
    );
    // 공통 taglib 파일을 정적 include로 읽는다(전자정부 프로젝트의 흔한 모양).
    let taglibs = write(
        "WEB-INF/jsp/include/taglib.jsp",
        "<%@ taglib prefix=\"t\" uri=\"http://example.com/t\" %>\n",
    );
    let controller = root.join("src/main/java/egov/sample/SampleController.java");
    fs::create_dir_all(controller.parent().unwrap()).unwrap();
    let controller_text = "package egov.sample;\n\n@Controller\npublic class SampleController {\n    public String list() {\n        return \"sample/list\";\n    }\n\n    @RequestMapping(\"/sample/list.do\")\n    public String tiles() {\n        return \"sample/list.tiles\";\n    }\n\n    @RequestMapping(\"/sample/list.do\")\n    public void legacy() {\n    }\n\n    public String constant() {\n        return Views.LIST;\n    }\n}\n";
    fs::write(
        controller.with_file_name("Views.java"),
        "package egov.sample;\n\npublic class Views {\n    public static final String LIST = \"sample/list\";\n}\n",
    )
    .unwrap();
    // Tiles를 쓰는 프로젝트의 뷰 이름은 정의 이름이다.
    write(
        "WEB-INF/tiles/tiles-defs.xml",
        "<tiles-definitions>\n  <definition name=\"*/*.tiles\" template=\"/WEB-INF/tiles/layout.jsp\">\n    <put-attribute name=\"body\" value=\"/WEB-INF/jsp/{1}/{2}.jsp\"/>\n  </definition>\n</tiles-definitions>\n",
    );
    fs::write(&controller, controller_text).unwrap();
    let list_text = "<%@ include file=\"/WEB-INF/jsp/include/taglib.jsp\" %>\n<%@ taglib prefix=\"u\" uri=\"/customs\" %>\n<t:o\n";
    let list = write("WEB-INF/jsp/sample/list.jsp", list_text);

    let command = ServerCommand {
        program: env!("CARGO_BIN_EXE_ferrite-egov-ls").into(),
        ..Default::default()
    };
    let mut lsp = LanguageServer::start(&command, &root, || {}).unwrap();
    let encoding = lsp.encoding();
    // `|` 자리에서 자동완성한다(같은 문서를 고쳐 가며).
    let mut version = 0;
    let mut complete = |lsp: &mut LanguageServer, marked: &str| {
        version += 1;
        let offset = marked.find('|').unwrap();
        let text = marked.replace('|', "");
        if version == 1 {
            lsp.did_open(&list, "jsp", version, &text);
        } else {
            lsp.did_change_full(&list, version, &text);
        }
        let rope = Rope::from_str(&text);
        let params =
            completion_params(&list, &rope, rope.byte_to_char(offset), encoding, None).unwrap();
        let id = lsp.request("textDocument/completion", params);
        let result = response(lsp, id);
        let mut items = parse_completion(&result, &rope, encoding).items;
        items.sort_by(|a, b| a.sort.cmp(&b.sort));
        items
    };
    let head = "<%@ include file=\"/WEB-INF/jsp/include/taglib.jsp\" %>\n<%@ taglib prefix=\"u\" uri=\"/customs\" %>\n";
    let labels = |items: &[ferrite_lsp::features::Completion]| {
        let mut labels: Vec<String> = items.iter().map(|c| c.label.clone()).collect();
        labels.sort();
        labels
    };

    let items = complete(&mut lsp, &format!("{head}<t:o|"));
    assert_eq!(labels(&items), ["t:if", "t:out"], "include한 파일의 선언");
    assert_eq!(
        items.iter().find(|c| c.label == "t:out").unwrap().text,
        "out"
    );

    let items = complete(&mut lsp, &format!("{head}<u|"));
    assert_eq!(
        labels(&items),
        ["t:if", "t:out", "u:if", "u:out"],
        "web.xml 매핑으로 찾은 /customs"
    );

    let items = complete(&mut lsp, &format!("{head}<t:out escapeXml=\"false\" |"));
    let attributes: Vec<&str> = items.iter().map(|c| c.label.as_str()).collect();
    assert_eq!(
        attributes,
        ["value", "default"],
        "필수 먼저, 이미 쓴 속성은 뺀다"
    );

    let items = complete(&mut lsp, &format!("{head}${{t:le|}}"));
    assert_eq!(labels(&items), ["length"]);
    assert_eq!(items[0].detail, "int length(java.lang.Object)");

    let definition =
        |lsp: &mut LanguageServer, path: &std::path::Path, text: &str, needle: &str| {
            let rope = Rope::from_str(text);
            let char_idx = rope.byte_to_char(text.find(needle).unwrap() + 2);
            let params = position_params(path, &rope, char_idx, encoding).unwrap();
            let id = lsp.request("textDocument/definition", params);
            parse_locations(&response(lsp, id))
                .into_iter()
                .map(|t| t.path)
                .collect::<Vec<_>>()
        };
    lsp.did_change_full(&list, 99, list_text);
    let same = |found: Vec<PathBuf>, want: &PathBuf| {
        found.len() == 1 && fs::canonicalize(&found[0]).ok() == fs::canonicalize(want).ok()
    };
    assert!(
        same(
            definition(&mut lsp, &list, list_text, "include/taglib"),
            &taglibs
        ),
        "include 경로 → 파일"
    );
    lsp.did_open(&controller, "java", 1, controller_text);
    assert!(
        same(
            definition(&mut lsp, &controller, controller_text, "sample/list"),
            &list
        ),
        "뷰 이름 → JSP"
    );
    assert!(
        same(
            definition(&mut lsp, &controller, controller_text, "list.tiles"),
            &list
        ),
        "Tiles 정의 이름 → 정의가 적은 JSP"
    );
    assert!(
        same(
            definition(&mut lsp, &controller, controller_text, "legacy"),
            &list
        ),
        "void 메서드 → 요청 경로로 만든 뷰 이름의 JSP"
    );
    assert!(
        definition(&mut lsp, &controller, controller_text, "tiles()").is_empty(),
        "뷰 이름을 돌려주는 메서드의 이름은 아니다"
    );
    assert!(
        same(
            definition(&mut lsp, &controller, controller_text, "ews.LIST"),
            &list
        ),
        "상수로 돌려주는 뷰 이름 → 그 상수 값의 JSP"
    );

    drop(lsp);
    for _ in 0..50 {
        if fs::remove_dir_all(&root).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn jsp의_메시지_키에서_properties의_그_줄로_이동한다() {
    use ferrite_lsp::features::{parse_locations, position_params};

    let root = project("message-key");
    let messages = root.join("src/main/resources/message");
    fs::create_dir_all(&messages).unwrap();
    let ko = messages.join("message_ko.properties");
    let ko_text = "title=목록\nbtn.save=저장\nbtn.save=저장하기\n";
    fs::write(&ko, ko_text).unwrap();
    fs::write(messages.join("message_en.properties"), "btn.save=Save\n").unwrap();
    let page = root.join("list.jsp");
    let text = "<input value=\"<spring:message code='btn.save'/>\">\n<spring:message code=\"btn.new\"/>\n<spring:message code=\"btn.none\"/>\n";
    fs::write(&page, text).unwrap();

    let command = ServerCommand {
        program: env!("CARGO_BIN_EXE_ferrite-egov-ls").into(),
        ..Default::default()
    };
    let mut lsp = LanguageServer::start(&command, &root, || {}).unwrap();
    let encoding = lsp.encoding();
    lsp.did_open(&page, "jsp", 1, text);
    // 키를 둔 (파일 이름, 줄).
    let go = |lsp: &mut LanguageServer, key: &str| {
        let rope = Rope::from_str(text);
        let at = rope.byte_to_char(text.find(key).unwrap() + 2);
        let id = lsp.request(
            "textDocument/definition",
            position_params(&page, &rope, at, encoding).unwrap(),
        );
        parse_locations(&response(lsp, id))
            .into_iter()
            .map(|t| {
                let name = t.path.file_name().unwrap().to_string_lossy().into_owned();
                (name, t.range.start.line)
            })
            .collect::<Vec<_>>()
    };
    let en = ("message_en.properties".to_owned(), 0);
    assert_eq!(
        go(&mut lsp, "btn.save"),
        [en.clone(), ("message_ko.properties".to_owned(), 2)],
        "언어마다 하나, 겹친 키는 Java가 쓰는 마지막 것"
    );
    assert!(go(&mut lsp, "btn.new").is_empty());
    assert!(go(&mut lsp, "btn.none").is_empty());

    // 저장하지 않은 편집도 따라간다.
    let edited = format!("# 줄을 더함\nbtn.new=새로\n{ko_text}");
    lsp.did_open(&ko, "properties", 1, &edited);
    assert_eq!(
        go(&mut lsp, "btn.new"),
        [("message_ko.properties".to_owned(), 1)]
    );
    assert_eq!(
        go(&mut lsp, "btn.save"),
        [en.clone(), ("message_ko.properties".to_owned(), 4)]
    );
    // 저장하지 않고 닫으면 디스크 내용으로 돌아간다.
    lsp.did_close(&ko);
    assert!(go(&mut lsp, "btn.new").is_empty());

    // 앱 밖에서 지운 파일은 빠진다.
    fs::remove_file(&ko).unwrap();
    lsp.did_change_watched_files(&[(ko, ferrite_lsp::watch::FileChange::Deleted)]);
    assert_eq!(go(&mut lsp, "btn.save"), [en]);

    drop(lsp);
    for _ in 0..50 {
        if fs::remove_dir_all(&root).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn java의_메시지_키에서_properties의_그_줄로_이동한다() {
    use ferrite_lsp::features::{parse_locations, position_params};

    let root = project("java-message-key");
    let write = |name: &str, text: &str| {
        let file = root.join(name);
        fs::write(&file, text).unwrap();
        file
    };
    write(
        "message_ko.properties",
        "title=목록\nbtn.save=저장\nsave=따로\nboard.list=게시판\n",
    );
    write("message_en.properties", "btn.save=Save\n");
    write(
        "Board_SQL.xml",
        "<mapper namespace=\"board\">\n  <select id=\"list\">SELECT 1</select>\n</mapper>\n",
    );
    let text = r#"package demo;

public class BoardController {
    private static final String LABEL = "title";
    private static final String PREFIX = "btn.";

    void save() {
        source.getMessage("btn.save", null, locale);
        source.getMessage("btn.none");
        dao.selectList("board.list");
        model.get(LABEL);
        source.getMessage(PREFIX + "save");
    }
}
"#;
    let java = write("BoardController.java", text);

    let command = ServerCommand {
        program: env!("CARGO_BIN_EXE_ferrite-egov-ls").into(),
        ..Default::default()
    };
    let mut lsp = LanguageServer::start(&command, &root, || {}).unwrap();
    let encoding = lsp.encoding();
    lsp.did_open(&java, "java", 1, text);
    // `call`의 `word` 안에서 이동한 (파일 이름, 줄).
    let mut go = |call: &str, word: &str| {
        let at = text.find(call).unwrap() + call.find(word).unwrap() + 2;
        let rope = Rope::from_str(text);
        let params = position_params(&java, &rope, rope.byte_to_char(at), encoding).unwrap();
        let id = lsp.request("textDocument/definition", params);
        parse_locations(&response(&mut lsp, id))
            .into_iter()
            .map(|t| {
                let name = t.path.file_name().unwrap().to_string_lossy().into_owned();
                (name, t.range.start.line)
            })
            .collect::<Vec<_>>()
    };
    let at = |name: &str, line: u32| (name.to_owned(), line);
    assert_eq!(
        go("getMessage(\"btn.save\"", "btn.save"),
        [
            at("message_en.properties", 0),
            at("message_ko.properties", 1)
        ]
    );
    assert!(go("getMessage(\"btn.none\"", "btn.none").is_empty());
    assert_eq!(
        go("selectList(\"board.list\"", "board.list"),
        [at("Board_SQL.xml", 1)],
        "매퍼 문장이면 이름이 같은 키는 섞지 않는다"
    );
    assert!(
        go("get(LABEL)", "LABEL").is_empty(),
        "상수 이름에서는 선언으로만 간다(jdt.ls)"
    );
    assert!(
        go("PREFIX + \"save\"", "save").is_empty(),
        "이은 글의 조각은 키가 아니다"
    );

    drop(lsp);
    for _ in 0..50 {
        if fs::remove_dir_all(&root).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn spring_xml과_jpa를_검증하고_이동하고_완성한다() {
    use ferrite_lsp::features::{
        completion_params, parse_completion, parse_locations, position_params,
    };

    let root = project("spring");
    let write = |path: &str, text: &str| {
        let file = root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, text).unwrap();
        file
    };
    let java = "src/main/java/egov/sample";
    let service = write(
        &format!("{java}/service/impl/SampleServiceImpl.java"),
        "package egov.sample.service.impl;\n@Service(\"sampleService\")\npublic class SampleServiceImpl {\n    private SampleDAO sampleDAO;\n    private int pageUnit;\n    public void setHelperName(String name) {}\n}\n",
    );
    write(
        &format!("{java}/AppConfig.java"),
        "package egov.sample;\n@Configuration\npublic class AppConfig {\n    @Bean\n    public Tx txManager() { return null; }\n}\n",
    );
    write(
        &format!("{java}/Member.java"),
        "package egov.sample;\n@Entity\npublic class Member {\n    @Id private Long id;\n    private String name;\n}\n",
    );
    let board_text = "package egov.sample;\n@Entity\npublic class Board {\n    @Id @GeneratedValue(strategy = GenerationType.IDENTITY)\n    private Long id;\n    private String title;\n    private Member writer;\n}\n";
    let board = write(&format!("{java}/Board.java"), board_text);
    let props = write(
        "src/main/resources/egovframework/egovProps/globals.properties",
        "# DB\nGlobals.DbType = oracle\nGlobals.Url = jdbc:oracle:thin:@db:1521:orcl\n",
    );
    let common = write(
        "src/main/resources/egovframework/spring/context-common.xml",
        "<beans><bean id=\"dataSource\" class=\"org.apache.commons.dbcp2.BasicDataSource\"/></beans>\n",
    );
    let context_text = r#"<beans xmlns:p="http://www.springframework.org/schema/p">
  <import resource="classpath:/egovframework/spring/context-common.xml"/>
  <bean id="sample" class="egov.sample.service.impl.SampleServiceImpl" p:pageUnit="10">
    <property name="sampleDAO" ref="dataSource"/>
    <property name="helperName" value="${Globals.Url}"/>
    <property name="nothing" value="x"/>
    <property name="list" ref="missingBean"/>
  </bean>
  <bean id="missing" class="egov.sample.service.impl.NoSuchImpl"/>
  <bean id="lib" class="org.apache.commons.dbcp2.BasicDataSource" p:anything="1"/>
  <tx:advice id="txAdvice" transaction-manager="txManager"/>
</beans>
"#;
    let context = write(
        "src/main/resources/egovframework/spring/context-sample.xml",
        context_text,
    );

    let command = ServerCommand {
        program: env!("CARGO_BIN_EXE_ferrite-egov-ls").into(),
        ..Default::default()
    };
    let mut lsp = LanguageServer::start(&command, &root, || {}).unwrap();
    let encoding = lsp.encoding();
    lsp.did_open(&context, "xml", 1, context_text);
    let rope = Rope::from_str(context_text);
    let found: Vec<(String, String)> = diagnostics_for(&lsp, "context-sample.xml")
        .iter()
        .map(|d| {
            let start = from_lsp(&rope, d.range.start, encoding);
            let end = from_lsp(&rope, d.range.end, encoding);
            let code = match &d.code {
                Some(lsp_types::NumberOrString::String(code)) => code.clone(),
                other => format!("{other:?}"),
            };
            (code, rope.slice(start..end).to_string())
        })
        .collect();
    assert_eq!(
        found,
        [
            ("unresolved-bean".to_owned(), "missingBean".to_owned()),
            (
                "unresolved-class".to_owned(),
                "egov.sample.service.impl.NoSuchImpl".to_owned()
            ),
            ("unknown-property".to_owned(), "nothing".to_owned()),
            ("unknown-property".to_owned(), "list".to_owned()),
        ],
        "라이브러리 클래스(BasicDataSource)의 property와 @Bean 빈(txManager)은 문제 없음"
    );

    let definition =
        |lsp: &mut LanguageServer, path: &std::path::Path, text: &str, needle: &str| {
            let rope = Rope::from_str(text);
            let char_idx = rope.byte_to_char(text.find(needle).unwrap() + 2);
            let params = position_params(path, &rope, char_idx, encoding).unwrap();
            let id = lsp.request("textDocument/definition", params);
            parse_locations(&response(lsp, id))
                .into_iter()
                .map(|t| {
                    let name = t.path.file_name().unwrap().to_string_lossy().into_owned();
                    (name, t.range.start.line)
                })
                .collect::<Vec<_>>()
        };
    let name = |path: &std::path::Path| path.file_name().unwrap().to_string_lossy().into_owned();
    assert_eq!(
        definition(&mut lsp, &context, context_text, "dataSource\"/>"),
        [(name(&common), 0)],
        "ref → 다른 파일의 빈"
    );
    assert_eq!(
        definition(
            &mut lsp,
            &context,
            context_text,
            "egov.sample.service.impl.Sample"
        ),
        [(name(&service), 2)],
        "class → Java 클래스"
    );
    assert_eq!(
        definition(&mut lsp, &context, context_text, "helperName"),
        [(name(&service), 5)],
        "property → setter"
    );
    assert_eq!(
        definition(&mut lsp, &context, context_text, "Globals.Url"),
        [(name(&props), 2)],
        "${{키}} → 프로퍼티 파일"
    );
    assert_eq!(
        definition(
            &mut lsp,
            &context,
            context_text,
            "egovframework/spring/context-common"
        ),
        [(name(&common), 0)],
        "import → 파일"
    );
    assert_eq!(
        definition(&mut lsp, &context, context_text, "txManager\"/>"),
        [("AppConfig.java".to_owned(), 4)],
        "@Bean 메서드"
    );

    // `|` 자리에서 자동완성한다(같은 문서를 고쳐 가며).
    let mut version = 1;
    let mut complete = |lsp: &mut LanguageServer, path: &std::path::Path, marked: &str| {
        version += 1;
        let offset = marked.find('|').unwrap();
        let text = marked.replace('|', "");
        lsp.did_change_full(path, version, &text);
        let rope = Rope::from_str(&text);
        let params =
            completion_params(path, &rope, rope.byte_to_char(offset), encoding, None).unwrap();
        let id = lsp.request("textDocument/completion", params);
        let mut labels: Vec<String> = parse_completion(&response(lsp, id), &rope, encoding)
            .items
            .into_iter()
            .map(|c| c.label)
            .collect();
        labels.sort();
        labels
    };
    let labels = complete(
        &mut lsp,
        &context,
        &context_text.replace("ref=\"dataSource\"", "ref=\"|\""),
    );
    for bean in ["dataSource", "sample", "sampleService", "txManager"] {
        assert!(labels.contains(&bean.to_owned()), "{bean}: {labels:?}");
    }
    assert_eq!(
        complete(
            &mut lsp,
            &context,
            &context_text.replace("name=\"nothing\"", "name=\"|\"")
        ),
        ["helperName", "pageUnit", "sampleDAO"]
    );
    assert_eq!(
        complete(
            &mut lsp,
            &context,
            &context_text.replace("${Globals.Url}", "${Glo|}")
        ),
        ["Globals.DbType", "Globals.Url"]
    );

    // JPA: JPQL 완성과 Oracle(버전 모름)에서의 IDENTITY 알림.
    let repository_text = "package egov.sample;\npublic interface BoardRepository {\n    @Query(\"SELECT b FROM Board b WHERE b.\")\n    List<Board> find();\n}\n";
    let repository = write(&format!("{java}/BoardRepository.java"), repository_text);
    lsp.did_open(&repository, "java", 1, repository_text);
    assert_eq!(
        complete(
            &mut lsp,
            &repository,
            &repository_text.replace("b.\"", "b.|\"")
        ),
        ["id", "title", "writer"]
    );
    assert_eq!(
        complete(
            &mut lsp,
            &repository,
            &repository_text.replace("b.\"", "b.writer.|\"")
        ),
        ["id", "name"],
        "필드 타입(Member)으로 내려간다"
    );
    assert_eq!(
        complete(
            &mut lsp,
            &repository,
            &repository_text.replace("FROM Board", "FROM |Board")
        ),
        ["Board", "Member"]
    );
    lsp.did_open(&board, "java", 1, board_text);
    let identity = diagnostics_for(&lsp, "Board.java");
    assert_eq!(identity.len(), 1, "{identity:?}");
    assert_eq!(
        identity[0].severity,
        Some(lsp_types::DiagnosticSeverity::INFORMATION)
    );
    assert!(identity[0].message.contains("Oracle 11g"));

    drop(lsp);
    for _ in 0..50 {
        if fs::remove_dir_all(&root).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn 프로젝트의_요청_매핑을_엔드포인트_기호로_낸다() {
    let root = project("endpoints");
    let web = root.join("src/main/java/egov/board/web");
    fs::create_dir_all(&web).unwrap();
    fs::write(
        web.join("BoardController.java"),
        "package egov.board.web;\n\n@Controller\n@RequestMapping(\"/board\")\npublic class BoardController {\n    @RequestMapping(\"/list.do\")\n    public String list() { return \"x\"; }\n    @PostMapping(\"/save.do\")\n    public String save() { return \"x\"; }\n    @GetMapping(Urls.VIEW)\n    public String view() { return \"x\"; }\n    @GetMapping(Lib.PATH)\n    public String library() { return \"x\"; }\n}\n",
    )
    .unwrap();
    // 상수는 다른 파일에 둔다. 라이브러리의 상수(`Lib.PATH`)는 풀지 못해 뺀다.
    let urls = web.join("Urls.java");
    fs::write(
        &urls,
        "package egov.board.web;\n\npublic interface Urls {\n    String VIEW = \"/view.do\";\n}\n",
    )
    .unwrap();
    let command = ServerCommand {
        program: env!("CARGO_BIN_EXE_ferrite-egov-ls").into(),
        ..Default::default()
    };
    let mut lsp = LanguageServer::start(&command, &root, || {}).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !lsp.is_ready() {
        assert!(Instant::now() < deadline, "준비되지 않음");
        let _ = lsp.poll_events();
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        lsp.capabilities()
            .is_some_and(|c| c.workspace_symbol_provider.is_some())
    );
    let names = |lsp: &mut LanguageServer, query: &str| -> Vec<String> {
        let id = lsp.request("workspace/symbol", serde_json::json!({ "query": query }));
        response(lsp, id)
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(
        names(&mut lsp, "@/"),
        [
            "@/board/list.do",
            "@/board/save.do -- POST",
            "@/board/view.do -- GET"
        ]
    );
    // 화면의 주소에서도 상수로 쓴 매핑을 찾는다.
    let handler = |lsp: &mut LanguageServer, address: &str| {
        let params = serde_json::json!({ "address": address });
        let id = lsp.request(ferrite_egov::server::HANDLERS, params);
        response(lsp, id)[0]["range"]["start"]["line"].clone()
    };
    assert_eq!(handler(&mut lsp, "/board/view.do"), 10, "view()");
    assert_eq!(names(&mut lsp, "SAVE"), ["@/board/save.do -- POST"]);
    let id = lsp.request("workspace/symbol", serde_json::json!({ "query": "list" }));
    let symbol = &response(&lsp, id)[0];
    assert_eq!(symbol["containerName"], "BoardController");
    assert_eq!(symbol["location"]["range"]["start"]["line"], 6);

    // 디스크에서 바뀐 파일(에이전트·git이 쓴 것): 서버가 등록한 감시에 맞춰 알리면 다시 색인한다.
    // 위의 응답보다 등록 요청이 먼저 왔으므로 클라이언트는 이미 패턴을 안다.
    let notice = web.join("NoticeController.java");
    fs::write(
        &notice,
        "package egov.board.web;\n\n@Controller\npublic class NoticeController {\n    @GetMapping(\"/notice/list.do\")\n    public String list() { return \"x\"; }\n}\n",
    )
    .unwrap();
    // 빌드 결과물의 사본은 보내도 색인하지 않는다.
    let copy = root.join("target/classes/egov/board/web/CopyController.java");
    fs::create_dir_all(copy.parent().unwrap()).unwrap();
    fs::write(
        &copy,
        "@Controller\npublic class CopyController {\n    @GetMapping(\"/copy.do\")\n    public String a() { return \"x\"; }\n}\n",
    )
    .unwrap();
    // 상수 값만 바뀌어도 그것을 쓴 매핑이 바뀐다.
    fs::write(
        &urls,
        "package egov.board.web;\n\npublic interface Urls {\n    String VIEW = \"/detail.do\";\n}\n",
    )
    .unwrap();
    lsp.did_change_watched_files(&[
        (notice.clone(), FileChange::Created),
        (copy, FileChange::Created),
        (urls, FileChange::Changed),
    ]);
    assert_eq!(
        names(&mut lsp, "@/"),
        [
            "@/board/list.do",
            "@/board/save.do -- POST",
            "@/board/detail.do -- GET",
            "@/notice/list.do -- GET"
        ]
    );
    fs::remove_file(web.join("BoardController.java")).unwrap();
    lsp.did_change_watched_files(&[(web.join("BoardController.java"), FileChange::Deleted)]);
    assert_eq!(names(&mut lsp, "@/"), ["@/notice/list.do -- GET"]);
    drop(lsp);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn 매퍼_문장과_그것을_부르는_java_메서드를_호출_계층으로_잇는다() {
    use ferrite_lsp::features::{CallItem, Target, parse_call_items, parse_calls, position_params};
    use serde_json::json;

    let root = project("calls");
    let java_dir = root.join("src/main/java/egov/member");
    fs::create_dir_all(&java_dir).unwrap();
    let mappers = root.join("src/main/resources/mapper");
    fs::write(
        java_dir.join("MemberMapper.java"),
        "package egov.member;\n\npublic interface MemberMapper {\n    int selectCount(MemberVO vo);\n}\n",
    )
    .unwrap();
    // DAO 방식: 한 메서드가 같은 문장을 두 번 부르고, 다른 문자열(빈칸 든 글·없는 id)도 넘긴다.
    fs::write(
        java_dir.join("MemberDAO.java"),
        "package egov.member;\n\npublic class MemberDAO extends EgovAbstractDAO {\n    public List<?> selectList(MemberVO vo) {\n        log.debug(\"회원 목록\");\n        if (vo == null) {\n            return list(\"Member.selectList\", null);\n        }\n        return list(\"Member.selectList\", vo);\n    }\n\n    public void remove(MemberVO vo) {\n        delete(\"Member.none\", vo);\n    }\n}\n",
    )
    .unwrap();
    let mapper_xml = mappers.join("Member_SQL.xml");
    let mapper_text = "<mapper namespace=\"egov.member.MemberMapper\">\n  <select id=\"selectCount\" resultType=\"int\">\n    SELECT COUNT(*)\n      FROM TB_MEMBER\n     WHERE NAME = #{name}\n  </select>\n</mapper>\n";
    fs::write(&mapper_xml, mapper_text).unwrap();
    let dao_xml = mappers.join("MemberDao_SQL.xml");
    let dao_text = "<sqlMap namespace=\"Member\">\n  <select id=\"Member.selectList\">SELECT ID FROM TB_MEMBER</select>\n</sqlMap>\n";
    fs::write(&dao_xml, dao_text).unwrap();

    let command = ServerCommand {
        program: env!("CARGO_BIN_EXE_ferrite-egov-ls").into(),
        ..Default::default()
    };
    let mut lsp = LanguageServer::start(&command, &root, || {}).unwrap();
    let encoding = lsp.encoding();
    let prepare = |lsp: &mut LanguageServer, path: &std::path::Path, text: &str, needle: &str| {
        let rope = Rope::from_str(text);
        let char_idx = rope.byte_to_char(text.find(needle).unwrap() + 1);
        let params = position_params(path, &rope, char_idx, encoding).unwrap();
        let id = lsp.request("textDocument/prepareCallHierarchy", params);
        parse_call_items(&response(lsp, id))
    };
    let calls = |lsp: &mut LanguageServer, item: &CallItem, incoming: bool| {
        let method = match incoming {
            true => "callHierarchy/incomingCalls",
            false => "callHierarchy/outgoingCalls",
        };
        let id = lsp.request(method, json!({ "item": item.raw }));
        parse_calls(&response(lsp, id), incoming)
    };
    let place = |target: &Target| {
        let name = target.path.file_name().unwrap().to_string_lossy();
        format!("{name}:{}", target.range.start.line + 1)
    };
    let shown = |found: &[(CallItem, Target)]| -> Vec<(String, String, String)> {
        let row = |(item, jump): &(CallItem, Target)| {
            (item.name.clone(), item.detail.clone(), place(jump))
        };
        found.iter().map(row).collect()
    };
    let row = |a: &str, b: &str, c: &str| (a.to_owned(), b.to_owned(), c.to_owned());

    // SQL 안 어디서든 그 문장을 고르고, 위로는 Mapper 인터페이스의 메서드다.
    lsp.did_open(&mapper_xml, "xml", 1, mapper_text);
    let count = prepare(&mut lsp, &mapper_xml, mapper_text, "FROM TB_MEMBER");
    assert_eq!(count.len(), 1);
    assert_eq!(count[0].name, "selectCount");
    assert_eq!(
        count[0].detail, "SELECT COUNT(*) FROM TB_MEMBER WHERE NAME = ?",
        "한 줄로 편 SQL"
    );
    let callers = calls(&mut lsp, &count[0], true);
    assert_eq!(
        shown(&callers),
        [row(
            "selectCount()",
            "egov.member.MemberMapper",
            "MemberMapper.java:4"
        )]
    );
    // 열지 않은 Java 파일의 메서드에서 아래로는 다시 그 문장이다.
    let down = calls(&mut lsp, &callers[0].0, false);
    assert_eq!(
        shown(&down),
        [row("selectCount", &count[0].detail, "Member_SQL.xml:2")]
    );

    // DAO 방식: 문자열 id로 부르는 메서드 하나(두 번 불러도), 누르면 첫 호출 자리다.
    lsp.did_open(&dao_xml, "xml", 1, dao_text);
    let list = prepare(&mut lsp, &dao_xml, dao_text, "SELECT ID");
    let callers = calls(&mut lsp, &list[0], true);
    assert_eq!(
        shown(&callers),
        [row(
            "selectList()",
            "egov.member.MemberDAO",
            "MemberDAO.java:7"
        )]
    );
    let down = calls(&mut lsp, &callers[0].0, false);
    assert_eq!(
        shown(&down),
        [row(
            "Member.selectList",
            "SELECT ID FROM TB_MEMBER",
            "MemberDao_SQL.xml:2"
        )]
    );
    // 문장 밖(namespace)은 고를 것이 없다.
    assert!(prepare(&mut lsp, &mapper_xml, mapper_text, "egov.member").is_empty());
    drop(lsp);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn 매퍼의_조각과_resultmap과_문장을_쓰는_자리를_찾는다() {
    use ferrite_lsp::features::{parse_locations, references_params};

    let root = project("refs");
    let java_dir = root.join("src/main/java/egov/member");
    fs::create_dir_all(&java_dir).unwrap();
    let mappers = root.join("src/main/resources/mapper");
    let mapper_xml = mappers.join("Member_SQL.xml");
    let mapper_text = "<mapper namespace=\"egov.member.MemberMapper\">\n  <sql id=\"columns\">ID, 이름</sql>\n  <resultMap id=\"member\" type=\"map\"/>\n  <select id=\"selectList\" resultMap=\"member\">\n    SELECT /* 회원 */ <include refid=\"columns\"/> FROM TB_MEMBER\n  </select>\n  <resultMap id=\"detail\" extends=\"member\" type=\"map\"/>\n</mapper>\n";
    fs::write(&mapper_xml, mapper_text).unwrap();
    // 다른 매퍼에서 namespace로 쓴다. 제 것인 같은 이름의 조각은 다른 것이다.
    fs::write(
        mappers.join("Other_SQL.xml"),
        "<mapper namespace=\"egov.member.OtherMapper\">\n  <sql id=\"columns\">NO</sql>\n  <select id=\"selectList\">\n    SELECT <include refid=\"columns\"/>,\n      <include refid=\"egov.member.MemberMapper.columns\"/>\n  </select>\n</mapper>\n",
    )
    .unwrap();
    for name in ["MemberMapper", "OtherMapper"] {
        fs::write(
            java_dir.join(format!("{name}.java")),
            format!("package egov.member;\n\npublic interface {name} {{\n    List<?> selectList();\n}}\n"),
        )
        .unwrap();
    }
    // 같은 이름의 메서드라도 받는 변수의 타입이 다르면 다른 문장이다.
    fs::write(
        java_dir.join("MemberService.java"),
        "package egov.member;\n\npublic class MemberService {\n    private MemberMapper memberMapper;\n    private OtherMapper otherMapper;\n\n    void run() {\n        memberMapper.selectList();\n        otherMapper.selectList();\n        this.selectList();\n        list(\"egov.member.MemberMapper.selectList\");\n        list(\"egov.member.OtherMapper.selectList\");\n    }\n}\n",
    )
    .unwrap();

    // DAO 방식(iBatis): 문자열 전체가 id다.
    let dao_xml = mappers.join("Dao_SQL.xml");
    let dao_text = "<sqlMap namespace=\"Dao\">\n  <select id=\"Dao.count\">SELECT 1 FROM DUAL</select>\n</sqlMap>\n";
    fs::write(&dao_xml, dao_text).unwrap();
    fs::write(
        java_dir.join("Dao.java"),
        "package egov.member;\n\npublic class Dao {\n    int count() {\n        return select(\"Dao.count\");\n    }\n}\n",
    )
    .unwrap();

    let command = ServerCommand {
        program: env!("CARGO_BIN_EXE_ferrite-egov-ls").into(),
        ..Default::default()
    };
    let mut lsp = LanguageServer::start(&command, &root, || {}).unwrap();
    let encoding = lsp.encoding();
    lsp.did_open(&mapper_xml, "xml", 1, mapper_text);
    let mut references_in = |path: &std::path::Path, mapper_text: &str, needle: &str| {
        let rope = Rope::from_str(mapper_text);
        let char_idx =
            rope.byte_to_char(mapper_text.find(needle).unwrap()) + needle.chars().count();
        let params = references_params(path, &rope, char_idx, encoding).unwrap();
        let id = lsp.request("textDocument/references", params);
        let found = answer(&lsp, id).map_err(|e| e.message)?;
        let place = |t: &ferrite_lsp::features::Target| {
            let name = t.path.file_name().unwrap().to_string_lossy().into_owned();
            (name, t.range.start.line + 1, t.range.start.character)
        };
        Ok::<_, String>(
            parse_locations(&found)
                .iter()
                .map(place)
                .collect::<Vec<_>>(),
        )
    };
    let mut references = |needle: &str| references_in(&mapper_xml, mapper_text, needle);
    let at = |file: &str, line: u32, column: u32| (file.to_owned(), line, column);
    let columns = vec![
        at("Member_SQL.xml", 2, 11),
        at("Member_SQL.xml", 5, 36),
        at("Other_SQL.xml", 5, 22),
    ];
    assert_eq!(references("id=\"col"), Ok(columns.clone()), "정의에서");
    assert_eq!(
        references("refid=\"col"),
        Ok(columns),
        "쓰는 자리에서도 같다"
    );
    assert_eq!(
        references("id=\"mem"),
        Ok(vec![
            at("Member_SQL.xml", 3, 17),
            at("Member_SQL.xml", 4, 37),
            at("Member_SQL.xml", 7, 34),
        ])
    );
    assert_eq!(
        references("id=\"select"),
        Ok(vec![
            at("Member_SQL.xml", 4, 14),
            at("MemberMapper.java", 4, 12),
            at("MemberService.java", 8, 21),
            at("MemberService.java", 11, 39),
        ]),
        "문장은 Mapper 메서드의 선언·호출과 문자열 id"
    );
    // 이름 밖에서는 참조가 없다고 하지 않고 무엇을 찾는지 알린다.
    let error = references("FROM TB").unwrap_err();
    assert!(error.contains("문장 이름"), "{error}");
    assert_eq!(
        references_in(&dao_xml, dao_text, "id=\"Dao"),
        Ok(vec![at("Dao_SQL.xml", 2, 14), at("Dao.java", 5, 23)])
    );
    drop(lsp);
    let _ = fs::remove_dir_all(&root);
}

/// 파일 이름 → 바뀐 줄들(줄 번호, 바꾼 뒤의 줄).
type Changed = std::collections::BTreeMap<String, Vec<(usize, String)>>;

fn files(rows: &[(&str, &[(usize, &str)])]) -> Result<Changed, String> {
    let lines = |l: &[(usize, &str)]| l.iter().map(|(n, t)| (*n, (*t).to_owned())).collect();
    Ok(rows
        .iter()
        .map(|(f, l)| ((*f).to_owned(), lines(l)))
        .collect())
}

/// `needle`의 끝에 커서를 두고 이름을 바꾼 결과.
fn renamed(
    lsp: &mut LanguageServer,
    path: &std::path::Path,
    text: &str,
    needle: &str,
    new: &str,
) -> Result<Changed, String> {
    use ferrite_lsp::edits::{parse_workspace_edit, rename_params};

    let encoding = lsp.encoding();
    let rope = Rope::from_str(text);
    let char_idx = rope.byte_to_char(text.find(needle).unwrap()) + needle.chars().count();
    let params = rename_params(path, &rope, char_idx, encoding, new).unwrap();
    let id = lsp.request("textDocument/rename", params);
    let edit = answer(lsp, id).map_err(|e| e.message)?;
    let mut changed = Changed::new();
    for file in parse_workspace_edit(&edit) {
        let before = fs::read_to_string(&file.path).unwrap();
        let mut after = Rope::from_str(&before);
        let mut edits = file.edits;
        edits
            .sort_by_key(|(range, _)| std::cmp::Reverse((range.start.line, range.start.character)));
        for (range, new) in edits {
            let start = from_lsp(&after, range.start, encoding);
            let end = from_lsp(&after, range.end, encoding);
            after.remove(start..end);
            after.insert(start, &new);
        }
        let after = after.to_string();
        let lines = before.lines().zip(after.lines()).enumerate();
        let lines = lines
            .filter(|(_, (a, b))| a != b)
            .map(|(n, (_, b))| (n + 1, b.trim().to_owned()));
        let name = file.path.file_name().unwrap().to_string_lossy();
        changed.insert(name.into_owned(), lines.collect());
    }
    Ok(changed)
}

#[test]
fn 상수로_쓰거나_이은_문장_id도_찾고_이름을_바꾼다() {
    use ferrite_lsp::features::{
        parse_call_items, parse_calls, parse_locations, position_params, references_params,
    };
    use serde_json::json;

    let root = project("constant-ids");
    let java_dir = root.join("src/main/java/egov");
    let mappers = root.join("src/main/resources/mapper");
    let xml = mappers.join("Member_SQL.xml");
    let xml_text = "<mapper namespace=\"egov.Member\">\n  <select id=\"selectList\">SELECT 1</select>\n  <select id=\"selectOne\">SELECT 2</select>\n  <select id=\"count\">SELECT 3</select>\n</mapper>\n";
    fs::write(&xml, xml_text).unwrap();
    fs::write(
        mappers.join("Other_SQL.xml"),
        "<mapper namespace=\"egov.Other\">\n  <select id=\"selectList\">SELECT 1</select>\n</mapper>\n",
    )
    .unwrap();
    let write = |dir: &str, name: &str, text: &str| {
        fs::create_dir_all(java_dir.join(dir)).unwrap();
        fs::write(java_dir.join(dir).join(name), text).unwrap();
    };
    write(
        "member",
        "Ids.java",
        "package egov.member;\n\npublic interface Ids {\n    String NS = \"egov.Member.\";\n    String LIST = NS + \"selectList\";\n    String COUNT = \"count\";\n}\n",
    );
    let dao_text = r#"package egov.member;

public class MemberDAO extends EgovAbstractMapper {
    private static final String NAMESPACE = "egov.Member.";
    private final String ns = "egov.Member";

    public List<?> list(MemberVO vo) {
        return selectList(Ids.LIST, vo);
    }

    public List<?> joined(MemberVO vo) {
        return selectList(NAMESPACE + "selectList", vo);
    }

    public MemberVO one(MemberVO vo) {
        return selectOne((this.ns + ".selectOne"), vo);
    }

    public int count() {
        return selectOne(NAMESPACE + Ids.COUNT);
    }
}
"#;
    write("member", "MemberDAO.java", dao_text);
    let dao = java_dir.join("member/MemberDAO.java");
    // 이은 것도 id의 글자도 없이 상수만 쓰는 파일.
    write(
        "member",
        "MemberJob.java",
        "package egov.member;\n\npublic class MemberJob {\n    void run() {\n        dao.selectList(Ids.LIST);\n    }\n}\n",
    );
    // iBatis: id에 namespace까지 쓰고 Java는 앞을 상수로 잇는다.
    let board = mappers.join("Board_SQL.xml");
    let board_text =
        "<sqlMap namespace=\"Board\">\n  <select id=\"Board.rows\">SELECT 1</select>\n</sqlMap>\n";
    fs::write(&board, board_text).unwrap();
    write(
        "board",
        "BoardDAO.java",
        "package egov.board;\n\npublic class BoardDAO {\n    static final String BOARD = \"Board.\";\n\n    List<?> rows() {\n        return list(BOARD + \"rows\");\n    }\n}\n",
    );
    // 클래스와 상수의 이름이 같아도 다른 패키지의 것은 다른 매퍼다.
    let admin_text = "package egov.admin;\n\npublic class MemberDAO {\n    private static final String NAMESPACE = \"egov.Other.\";\n\n    List<?> list() {\n        return selectList(NAMESPACE + \"selectList\");\n    }\n}\n";
    write("admin", "MemberDAO.java", admin_text);
    let admin = java_dir.join("admin/MemberDAO.java");

    let command = ServerCommand {
        program: env!("CARGO_BIN_EXE_ferrite-egov-ls").into(),
        ..Default::default()
    };
    let mut lsp = LanguageServer::start(&command, &root, || {}).unwrap();
    let encoding = lsp.encoding();
    lsp.did_open(&xml, "xml", 1, xml_text);
    lsp.did_open(&dao, "java", 1, dao_text);
    lsp.did_open(&admin, "java", 1, admin_text);
    let place = |t: &ferrite_lsp::features::Target| {
        let path = t.path.strip_prefix(&root).unwrap_or(&t.path);
        let name = path.to_string_lossy().replace('\\', "/");
        let short = name.rsplitn(3, '/').take(2).collect::<Vec<_>>();
        let (line, column) = (t.range.start.line + 1, t.range.start.character);
        format!("{}/{}:{line}:{column}", short[1], short[0])
    };
    let mut ask = |method: &str, path: &std::path::Path, text: &str, needle: &str| {
        let rope = Rope::from_str(text);
        let at = rope.byte_to_char(text.find(needle).unwrap()) + needle.chars().count();
        let params = match method {
            "textDocument/references" => references_params(path, &rope, at, encoding),
            _ => position_params(path, &rope, at, encoding),
        };
        let id = lsp.request(method, params.unwrap());
        let found = answer(&lsp, id).unwrap();
        parse_locations(&found)
            .iter()
            .map(place)
            .collect::<Vec<_>>()
    };

    // 정의로 이동: 상수 위, 이은 식의 어느 조각에서나 그 문장이다.
    let definition = "textDocument/definition";
    for (needle, line) in [
        ("Ids.LI", 2),
        ("NAMESPACE + \"sel", 2),
        ("selectList(NAME", 2),
        (".selectO", 3),
        ("Ids.COU", 4),
    ] {
        let column = 14;
        assert_eq!(
            ask(definition, &dao, dao_text, needle),
            [format!("mapper/Member_SQL.xml:{line}:{column}")],
            "{needle}"
        );
    }
    assert_eq!(
        ask(definition, &admin, admin_text, "NAMESPACE + \"sel"),
        ["mapper/Other_SQL.xml:2:14"]
    );

    // 참조: 상수의 값, 상수를 쓴 자리, 이은 자리. Java에서는 문장 이름의 글자 위에서만 답한다.
    let references = "textDocument/references";
    let uses = [
        "mapper/Member_SQL.xml:2:14",
        "member/Ids.java:5:24",
        "member/MemberDAO.java:8:26",
        "member/MemberDAO.java:12:39",
        "member/MemberJob.java:5:23",
    ];
    assert_eq!(ask(references, &xml, xml_text, "id=\"selectL"), uses);
    assert_eq!(
        ask(references, &dao, dao_text, "NAMESPACE + \"selectList"),
        uses
    );
    for needle in ["Ids.LI", "selectList(NAME"] {
        let found = ask(references, &dao, dao_text, needle);
        assert!(found.is_empty(), "상수의 참조는 jdt.ls의 일: {needle}");
    }

    // 호출 계층: 상수로 부르는 메서드도 부르는 쪽이고, 그 메서드에서 문장으로 내려간다.
    let rope = Rope::from_str(xml_text);
    let at = rope.byte_to_char(xml_text.find("SELECT 1").unwrap());
    let params = position_params(&xml, &rope, at, encoding).unwrap();
    let id = lsp.request("textDocument/prepareCallHierarchy", params);
    let item = parse_call_items(&response(&lsp, id)).remove(0);
    let id = lsp.request("callHierarchy/incomingCalls", json!({ "item": item.raw }));
    let callers = parse_calls(&response(&lsp, id), true);
    let names: Vec<_> = callers.iter().map(|(c, _)| c.name.as_str()).collect();
    assert_eq!(names, ["list()", "joined()", "run()"]);
    for (caller, _) in &callers {
        let params = json!({ "item": caller.raw });
        let id = lsp.request("callHierarchy/outgoingCalls", params);
        let down = parse_calls(&response(&lsp, id), false);
        assert_eq!(down.len(), 1, "{}", caller.name);
        assert_eq!(down[0].0.name, "selectList");
    }

    // 이름 바꾸기: 글자로 적힌 자리(상수의 값, 이은 조각)만 고친다.
    let everywhere = files(&[
        (
            "Member_SQL.xml",
            &[(2, "<select id=\"findList\">SELECT 1</select>")],
        ),
        ("Ids.java", &[(5, "String LIST = NS + \"findList\";")]),
        (
            "MemberDAO.java",
            &[(12, "return selectList(NAMESPACE + \"findList\", vo);")],
        ),
    ]);
    let found = renamed(&mut lsp, &xml, xml_text, "id=\"selectL", "findList");
    assert_eq!(found, everywhere);
    let found = renamed(&mut lsp, &dao, dao_text, "NAMESPACE + \"sel", "findList");
    assert_eq!(found, everywhere);
    let found = renamed(&mut lsp, &dao, dao_text, "Ids.LI", "ALL");
    assert_eq!(found, files(&[]), "상수의 이름은 jdt.ls의 일이다");
    assert_eq!(
        renamed(&mut lsp, &xml, xml_text, "id=\"selectO", "findOne"),
        files(&[
            (
                "Member_SQL.xml",
                &[(3, "<select id=\"findOne\">SELECT 2</select>")]
            ),
            (
                "MemberDAO.java",
                &[(16, "return selectOne((this.ns + \".findOne\"), vo);")]
            ),
        ])
    );
    lsp.did_open(&board, "xml", 1, board_text);
    assert_eq!(
        renamed(&mut lsp, &board, board_text, "Board.ro", "list"),
        files(&[
            (
                "Board_SQL.xml",
                &[(2, "<select id=\"Board.list\">SELECT 1</select>")]
            ),
            ("BoardDAO.java", &[(7, "return list(BOARD + \"list\");")]),
        ])
    );
    let error = renamed(&mut lsp, &board, board_text, "id=\"Boa", "Notice").unwrap_err();
    assert!(
        error.contains("BoardDAO.java") && error.contains("나눠"),
        "{error}"
    );
    // 이름만 담은 상수는 다른 문장에도 쓸 수 있다. 매퍼만 바꾸면 그 호출이 깨지므로 거절한다.
    let error = renamed(&mut lsp, &xml, xml_text, "id=\"cou", "total").unwrap_err();
    assert!(
        error.contains("MemberDAO.java") && error.contains("나눠"),
        "{error}"
    );
    drop(lsp);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn 매퍼_이름을_db마다_둔_매퍼와_java까지_한꺼번에_바꾼다() {
    let root = project("rename");
    let java_dir = root.join("src/main/java/egov/member");
    fs::create_dir_all(&java_dir).unwrap();
    let mappers = root.join("src/main/resources/mapper");
    // DB마다 둔 매퍼: namespace와 id가 같고 Java는 하나다.
    let vendor = |db: &str| {
        format!(
            "<mapper namespace=\"egov.member.MemberMapper\">\n  <sql id=\"columns\">/* 회원 {db} */ ID</sql>\n  <select id=\"selectList\">SELECT <include refid=\"columns\"/> FROM T</select>\n  <select id=\"selectOne\">SELECT 1</select>\n</mapper>\n"
        )
    };
    let oracle = mappers.join("Member_Oracle.xml");
    let oracle_text = vendor("oracle");
    fs::write(&oracle, &oracle_text).unwrap();
    fs::write(mappers.join("Member_Mysql.xml"), vendor("mysql")).unwrap();
    let other = mappers.join("Other_SQL.xml");
    let other_text = "<mapper namespace=\"egov.member.OtherMapper\">\n  <select id=\"selectList\">SELECT <include refid=\"egov.member.MemberMapper.columns\"/></select>\n</mapper>\n";
    fs::write(&other, other_text).unwrap();
    let interface = java_dir.join("MemberMapper.java");
    let interface_text =
        "package egov.member;\n\npublic interface MemberMapper {\n    List<?> selectList();\n}\n";
    fs::write(&interface, interface_text).unwrap();
    let service = java_dir.join("MemberService.java");
    let service_text = "package egov.member;\n\npublic class MemberService {\n    private MemberMapper memberMapper;\n    private OtherMapper otherMapper;\n\n    void run() {\n        memberMapper.selectList();\n        otherMapper.selectList();\n        list(\"egov.member.MemberMapper.selectList\");\n    }\n}\n";
    fs::write(&service, service_text).unwrap();

    let command = ServerCommand {
        program: env!("CARGO_BIN_EXE_ferrite-egov-ls").into(),
        ..Default::default()
    };
    let mut lsp = LanguageServer::start(&command, &root, || {}).unwrap();
    lsp.did_open(&oracle, "xml", 1, &oracle_text);
    let mut rename = |path: &std::path::Path, text: &str, needle: &str, new: &str| {
        renamed(&mut lsp, path, text, needle, new)
    };
    // 문장: Java가 두 DB의 문장을 모두 가리키므로 Mysql 것도 바꾼다. 다른 Mapper의 같은 이름은 그대로다.
    let statement = "<select id=\"findList\">SELECT <include refid=\"columns\"/> FROM T</select>";
    let everywhere = files(&[
        ("Member_Oracle.xml", &[(3, statement)]),
        ("Member_Mysql.xml", &[(3, statement)]),
        ("MemberMapper.java", &[(4, "List<?> findList();")]),
        (
            "MemberService.java",
            &[
                (8, "memberMapper.findList();"),
                (10, "list(\"egov.member.MemberMapper.findList\");"),
            ],
        ),
    ]);
    assert_eq!(
        rename(&oracle, &oracle_text, "id=\"select", "findList"),
        everywhere
    );
    // Java의 호출(이름 가운데와 끝)·선언·문자열 id에서도 같다.
    for needle in [
        "memberMapper.sel",
        "memberMapper.selectList",
        "\"egov.member.MemberMapper.sel",
    ] {
        let found = rename(&service, service_text, needle, "findList");
        assert_eq!(found, everywhere, "{needle}");
    }
    let found = rename(&interface, interface_text, "List<?> sel", "findList");
    assert_eq!(found, everywhere);
    // 매퍼의 문장이 아닌 Java 이름은 jdt.ls의 일이다. 거절하면 그쪽까지 막는다.
    assert_eq!(rename(&service, service_text, "void r", "go"), files(&[]));
    let taken = rename(&service, service_text, "memberMapper.sel", "selectOne").unwrap_err();
    assert!(taken.contains("이미 'selectOne'"), "{taken}");
    let error = rename(&service, service_text, "list(\"eg", "kr").unwrap_err();
    assert!(error.contains("namespace가 아니라"), "{error}");
    // 조각: 다른 매퍼가 namespace로 쓰면 그 자리의 이름만 바꾸고, 그것이 가리키는 다른 DB의 조각도 바꾼다.
    let fragment = |db: &str| format!("<sql id=\"cols\">/* 회원 {db} */ ID</sql>");
    let user = "<select id=\"selectList\">SELECT <include refid=\"cols\"/> FROM T</select>";
    let columns = files(&[
        ("Member_Oracle.xml", &[(2, &fragment("oracle")), (3, user)]),
        ("Member_Mysql.xml", &[(2, &fragment("mysql")), (3, user)]),
        (
            "Other_SQL.xml",
            &[(
                2,
                "<select id=\"selectList\">SELECT <include refid=\"egov.member.MemberMapper.cols\"/></select>",
            )],
        ),
    ]);
    assert_eq!(
        rename(&oracle, &oracle_text, "refid=\"col", "cols"),
        columns
    );
    assert_eq!(
        rename(&other, other_text, "MemberMapper.col", "cols"),
        columns
    );
    // 바꾸지 않는 경우와 그 까닭.
    let mut refused = |needle: &str, new: &str, why: &str| {
        let error = rename(&oracle, &oracle_text, needle, new).unwrap_err();
        assert!(error.contains(why), "{needle} → {new}: {error}");
    };
    refused("id=\"select", "selectOne", "이미 'selectOne'");
    refused("id=\"select", "find list", "글자·숫자·_만");
    refused("id=\"select", "2list", "글자·숫자·_만");
    refused("id=\"select", "", "글자·숫자·_만");
    refused("FROM", "x", "문장 이름에서만");
    let error = rename(&other, other_text, "refid=\"eg", "kr").unwrap_err();
    assert!(error.contains("namespace가 아니라"), "{error}");
    drop(lsp);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn 화면의_요청_주소와_redirect에서_그_요청을_처리하는_컨트롤러로_이동한다() {
    use ferrite_lsp::features::{parse_locations, position_params};

    let root = project("jspurl");
    let java_dir = root.join("src/main/java/egov/member");
    fs::create_dir_all(&java_dir).unwrap();
    let controller = java_dir.join("MemberController.java");
    let controller_text = "package egov.member;\n\n@Controller\n@RequestMapping(\"/member\")\npublic class MemberController {\n    @RequestMapping(value = {\"/list.do\", \"/main.do\"})\n    public String list() {\n        return \"member/list\";\n    }\n\n    @RequestMapping(value = \"/save.do\", method = RequestMethod.POST)\n    public String save(MemberVO vo) {\n        return \"redirect:/member/list.do\";\n    }\n\n    @GetMapping(\"/{id}.do\")\n    public String view() {\n        return \"forward:/board/list.do\";\n    }\n}\n";
    fs::write(&controller, controller_text).unwrap();
    // 아직 열지 않은 다른 컨트롤러.
    fs::write(
        java_dir.join("BoardController.java"),
        "package egov.member;\n\n@Controller\npublic class BoardController {\n    @RequestMapping(\"/board/list.do\")\n    public String list() {\n        return \"board/list\";\n    }\n}\n",
    )
    .unwrap();
    let web = root.join("src/main/webapp/WEB-INF/jsp");
    fs::create_dir_all(&web).unwrap();
    fs::write(web.join("header.jsp"), "<h1>회원</h1>\n").unwrap();
    let jsp = web.join("member.jsp");
    let jsp_text = "<%@ include file=\"/WEB-INF/jsp/header.jsp\" %>\n<form action=\"<c:url value='/member/save.do'/>\" method=\"post\"></form>\n<a href=\"${pageContext.request.contextPath}/member/7.do\">7</a>\n<script>\n$.post(\"/member/main.do?page=\" + page, done);\nlocation.href = 'list.do';\n$.get('/none/at.do');\n</script>\n";
    fs::write(&jsp, jsp_text).unwrap();

    let command = ServerCommand {
        program: env!("CARGO_BIN_EXE_ferrite-egov-ls").into(),
        ..Default::default()
    };
    let mut lsp = LanguageServer::start(&command, &root, || {}).unwrap();
    let encoding = lsp.encoding();
    lsp.did_open(&jsp, "jsp", 1, jsp_text);
    lsp.did_open(&controller, "java", 1, controller_text);
    let mut definition = |path: &std::path::Path, text: &str, needle: &str| -> Vec<String> {
        let rope = Rope::from_str(text);
        let char_idx = rope.byte_to_char(text.find(needle).unwrap() + 2);
        let params = position_params(path, &rope, char_idx, encoding).unwrap();
        let id = lsp.request("textDocument/definition", params);
        let place = |t: ferrite_lsp::features::Target| {
            let name = t.path.file_name().unwrap().to_string_lossy().into_owned();
            format!("{name}:{}", t.range.start.line + 1)
        };
        parse_locations(&response(&lsp, id))
            .into_iter()
            .map(place)
            .collect()
    };
    let in_jsp = |d: &mut dyn FnMut(&std::path::Path, &str, &str) -> Vec<String>, n: &str| {
        d(&jsp, jsp_text, n)
    };
    assert_eq!(
        in_jsp(&mut definition, "/member/save.do"),
        ["MemberController.java:12"],
        "<c:url>"
    );
    assert_eq!(
        in_jsp(&mut definition, "/member/7.do"),
        ["MemberController.java:17"],
        "경로 변수"
    );
    assert_eq!(
        in_jsp(&mut definition, "/member/main.do"),
        ["MemberController.java:7"],
        "똑같은 매핑이 있으면 `/{{id}}.do`는 뺀다"
    );
    assert_eq!(
        in_jsp(&mut definition, "list.do"),
        ["BoardController.java:6", "MemberController.java:7"],
        "상대 주소는 어느 화면에서 왔는지 몰라 모두"
    );
    assert!(in_jsp(&mut definition, "/none/at.do").is_empty());
    assert_eq!(
        in_jsp(&mut definition, "/WEB-INF/jsp/header"),
        ["header.jsp:1"],
        "include는 그대로"
    );
    let mut in_java = |n: &str| definition(&controller, controller_text, n);
    assert_eq!(
        in_java("redirect:/member/list.do"),
        ["MemberController.java:7"]
    );
    assert_eq!(
        in_java("forward:/board/list.do"),
        ["BoardController.java:6"]
    );
    drop(lsp);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn 컨트롤러_메서드를_부르는_곳으로_그_주소를_쓰는_화면을_보인다() {
    use ferrite_lsp::features::{parse_call_items, parse_calls};
    use serde_json::json;

    let root = project("pagecalls");
    let java_dir = root.join("src/main/java/egov/member");
    fs::create_dir_all(&java_dir).unwrap();
    let controller = java_dir.join("MemberController.java");
    let controller_text = "package egov.member;\n\n@Controller\npublic class MemberController {\n    @RequestMapping(\"/member/list.do\")\n    public String list() {\n        return helper();\n    }\n\n    @RequestMapping(\"/member/{id}.do\")\n    public String view() {\n        return \"member/view\";\n    }\n\n    private String helper() {\n        return \"member/list\";\n    }\n}\n";
    fs::write(&controller, controller_text).unwrap();
    fs::write(
        java_dir.join("BoardController.java"),
        "package egov.member;\n\n@Controller\npublic class BoardController {\n    @RequestMapping(\"/board/list.do\")\n    public ModelAndView list() {\n        return new ModelAndView(\"board/list\");\n    }\n\n    @RequestMapping(\"/board/write.do\")\n    public void write() {\n    }\n\n    public String show() {\n        return BoardViews.DETAIL;\n    }\n}\n",
    )
    .unwrap();
    let web = root.join("src/main/webapp/WEB-INF/jsp");
    let write = |path: &str, text: &str| {
        let file = web.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, text).unwrap();
        file
    };
    // 두 번 쓰는 화면, 주석에만 있는 화면, 어느 컨트롤러인지 모르는 상대 주소, 다른 컨트롤러.
    write(
        "main.jsp",
        "<h1>회원</h1>\n<a href=\"<c:url value='/member/list.do'/>\">목록</a>\n<script>\n$.get('/member/list.do?page=' + p);\n</script>\n",
    );
    write("old.jsp", "<%-- <a href=\"/member/list.do\"> --%>\n");
    write("vague.jsp", "<a href=\"list.do\">목록</a>\n");
    write("board/list.jsp", "<a href=\"/board/list.do\">게시판</a>\n");
    let member = write("member/view.jsp", "<a href=\"/member/7.do\">7</a>\n");
    // 따로 둔 스크립트: 웹 루트와 Spring Boot의 정적 파일 폴더.
    write(
        "../../js/board.js",
        "function load() {\n  $.post(ctx + \"/member/5.do\");\n}\n",
    );
    let boot = root.join("src/main/resources/static/js");
    fs::create_dir_all(&boot).unwrap();
    fs::write(boot.join("app.js"), "fetch(`${ctx}/member/9.do`);\n").unwrap();
    // 스크립트를 싣는 화면: 컨텍스트 경로·캐시 쿼리, `<c:url>`, 상대 주소, 다른 스크립트, 같은 이름의 다른 스크립트.
    write(
        "layout.jsp",
        "<script src=\"${pageContext.request.contextPath}/js/board.js?v=3\"></script>\n<script src=\"<c:url value='/js/app.js'/>\"></script>\n",
    );
    write("rel.jsp", "<script src=\"../js/board.js\"></script>\n");
    write(
        "lib.jsp",
        "<script src=\"/lib/board.js\"></script>\n<script src=\"common.js\"></script>\n",
    );
    write("../../js/loader.js", "$.getScript('/js/board.js');\n");
    write("../../js/common.js", "var a;\n");
    write("../../lib/common.js", "var b;\n");
    // JSP를 넣는 화면: 상대 경로, 웹 루트 기준 경로(EL이 섞인 경로는 못 푼다), 이름이 같은 다른 JSP.
    write("member/detail.jsp", "<%@ include file=\"view.jsp\" %>\n");
    write(
        "frame.jsp",
        "<c:import url=\"${base}/member/view.jsp\"/>\n<jsp:include page=\"/WEB-INF/jsp/member/view.jsp\" flush=\"true\"/>\n",
    );
    write("board/view.jsp", "게시판\n");
    write("board/show.jsp", "<%@ include file=\"view.jsp\" %>\n");
    write("board/write.jsp", "글쓰기\n");
    write("member/write.jsp", "회원 쓰기\n");
    write("board/detail.jsp", "상세\n");
    fs::write(
        java_dir.join("BoardViews.java"),
        "package egov.member;\n\npublic class BoardViews {\n    public static final String DETAIL = \"board/detail\";\n}\n",
    )
    .unwrap();
    // 뷰 이름 → JSP(컨트롤러가 돌려주는 화면).
    write(
        "../config/dispatcher-servlet.xml",
        "<beans><bean class=\"org.springframework.web.servlet.view.UrlBasedViewResolver\" p:prefix=\"/WEB-INF/jsp/\" p:suffix=\".jsp\"/></beans>\n",
    );

    let command = ServerCommand {
        program: env!("CARGO_BIN_EXE_ferrite-egov-ls").into(),
        ..Default::default()
    };
    let mut lsp = LanguageServer::start(&command, &root, || {}).unwrap();
    // jdt.ls가 만든 항목의 모양: `range`는 메서드 전체, `selectionRange`는 이름이 아니라 그 안의 호출 자리.
    let item = |needle: &str, kind: u8| {
        let lines: Vec<&str> = controller_text.lines().collect();
        let name = lines.iter().position(|l| l.contains(needle)).unwrap();
        let at = |line: usize, character: usize| json!({ "line": line, "character": character });
        // 클래스(kind 5)의 범위는 파일 끝까지다.
        let range = match kind {
            5 => json!({ "start": at(2, 0), "end": at(lines.len() - 1, 1) }),
            _ => json!({ "start": at(name - 1, 4), "end": at(name + 2, 5) }),
        };
        json!({
            "name": needle, "kind": kind, "range": range,
            "selectionRange": { "start": at(name + 1, 15), "end": at(name + 1, 21) },
            "uri": ferrite_lsp::uri::path_to_uri(&controller).unwrap(),
        })
    };
    let ask = |lsp: &mut LanguageServer, item: serde_json::Value| {
        assert_eq!(parse_call_items(&json!([item])).len(), 1);
        let id = lsp.request("callHierarchy/incomingCalls", json!({ "item": item }));
        parse_calls(&response(lsp, id), true)
    };
    let callers = |lsp: &mut LanguageServer, needle: &str| ask(lsp, item(needle, 6));
    let shown = |found: Vec<(
        ferrite_lsp::features::CallItem,
        ferrite_lsp::features::Target,
    )>| {
        found
            .into_iter()
            .map(|(item, jump)| {
                let line = jump.range.start.line + 1;
                format!("{}:{line} {}", item.name, item.detail)
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        shown(callers(&mut lsp, "list()")),
        ["main.jsp:2 /member/list.do 외 1곳"]
    );
    // 똑같은 매핑이 있는 `/member/list.do`는 `/{id}.do`의 것이 아니다.
    assert_eq!(
        shown(callers(&mut lsp, "view()")),
        [
            "app.js:1 ${ctx}/member/9.do",
            "view.jsp:1 /member/7.do",
            "board.js:2 /member/5.do"
        ]
    );
    // 이 서버에 열지 않는 `.js`의 주소는 글로 묻는다.
    let handlers = |lsp: &mut LanguageServer, address: &str| {
        let id = lsp.request(
            ferrite_egov::server::HANDLERS,
            json!({ "address": address }),
        );
        let found = ferrite_lsp::features::parse_locations(&response(lsp, id));
        let name = |p: PathBuf| p.file_name().unwrap().to_string_lossy().into_owned();
        found
            .into_iter()
            .map(|t| format!("{}:{}", name(t.path), t.range.start.line + 1))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        handlers(&mut lsp, "/board/list.do"),
        ["BoardController.java:6"]
    );
    assert!(handlers(&mut lsp, "./util.js").is_empty());
    assert!(
        callers(&mut lsp, "String helper()").is_empty(),
        "매핑 없는 메서드"
    );
    assert!(
        ask(&mut lsp, item("class MemberController", 5)).is_empty(),
        "필드 초기값에서 부른 클래스"
    );
    // 화면과 스크립트는 파일(SymbolKind 1)이다. 스크립트를 부르는 것은 그것을 싣는 화면, JSP는 그것을 뷰로
    // 돌려주는 컨트롤러 메서드와 넣는 화면이다.
    let pages = callers(&mut lsp, "view()");
    let file = |name: &str| {
        let found = pages.iter().find(|(item, _)| item.name == name).unwrap();
        assert_eq!(found.0.raw["kind"], 1);
        found.0.raw.clone()
    };
    let loaders = |lsp: &mut LanguageServer, item: serde_json::Value| {
        let id = lsp.request("callHierarchy/incomingCalls", json!({ "item": item }));
        parse_calls(&response(lsp, id), true)
    };
    assert_eq!(
        shown(loaders(&mut lsp, file("board.js"))),
        [
            "layout.jsp:1 ${pageContext.request.contextPath}/js/board.js?v=3",
            "rel.jsp:1 ../js/board.js",
            "loader.js:1 /js/board.js"
        ]
    );
    assert_eq!(
        shown(loaders(&mut lsp, file("app.js"))),
        ["layout.jsp:2 /js/app.js"]
    );
    assert_eq!(
        shown(loaders(&mut lsp, file("view.jsp"))),
        [
            "view():12 egov.member.MemberController",
            "frame.jsp:2 /WEB-INF/jsp/member/view.jsp",
            "detail.jsp:1 view.jsp"
        ]
    );
    // 직접 만든 파일 항목(이름이 같은 다른 폴더의 화면, `new ModelAndView`로 돌려주는 화면).
    let page = |path: &str| {
        let at = json!({ "line": 0, "character": 0 });
        json!({
            "name": path, "kind": 1,
            "range": { "start": at, "end": at }, "selectionRange": { "start": at, "end": at },
            "uri": ferrite_lsp::uri::path_to_uri(&web.join(path)).unwrap(),
        })
    };
    assert_eq!(
        shown(loaders(&mut lsp, page("board/view.jsp"))),
        ["show.jsp:1 view.jsp"]
    );
    assert_eq!(
        shown(loaders(&mut lsp, page("board/list.jsp"))),
        ["list():7 egov.member.BoardController"]
    );
    // 뷰 이름을 돌려주지 않는 메서드는 요청 경로가 뷰 이름이다.
    assert_eq!(
        shown(loaders(&mut lsp, page("board/write.jsp"))),
        ["write():11 egov.member.BoardController"]
    );
    assert!(loaders(&mut lsp, page("member/write.jsp")).is_empty());
    // 상수로 돌려주는 뷰 이름. 파일에는 상수 이름(`DETAIL`)만 있고 JSP 이름(`detail`)은 없다.
    assert_eq!(
        shown(loaders(&mut lsp, page("board/detail.jsp"))),
        ["show():15 egov.member.BoardController"]
    );
    // 이름이 같은 스크립트가 여럿이면 상대 주소로는 어느 것인지 모른다.
    let common = json!({
        "name": "common.js", "kind": 1,
        "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } },
        "selectionRange": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } },
        "uri": ferrite_lsp::uri::path_to_uri(&root.join("src/main/webapp/js/common.js")).unwrap(),
    });
    assert!(loaders(&mut lsp, common).is_empty());
    // 열어서 고치는 중이면 저장하지 않은 내용을 본다.
    lsp.did_open(&member, "jsp", 1, "<a href=\"/member/list.do\">목록</a>\n");
    assert_eq!(
        shown(callers(&mut lsp, "view()")),
        ["app.js:1 ${ctx}/member/9.do", "board.js:2 /member/5.do"]
    );
    assert_eq!(
        shown(callers(&mut lsp, "list()")),
        [
            "main.jsp:2 /member/list.do 외 1곳",
            "view.jsp:1 /member/list.do"
        ]
    );
    drop(lsp);
    let _ = fs::remove_dir_all(&root);
}
