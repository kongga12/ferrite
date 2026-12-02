//! 웹 프로젝트(egov 등)의 화면 폴더와, JS 언어 서버가 전역 스크립트(jQuery 등)를 알게 하는 jsconfig.json.
//!
//! 언어 서버는 열린 파일과 그것이 불러오는 모듈만 본다. 화면이 `<script>`로 따로 불러오는 전역
//! 라이브러리는 모른다. jsconfig.json이 화면 폴더의 스크립트를 한 프로젝트로 묶으면 TS 서버가 라이브러리
//! 파일 이름을 보고 타입(`@types/jquery`)을 받아 쓴다(자동 타입 받기). 다만 TypeScript 7은
//! `jquery-3.7.1.min.js` 같은 `.min.js` 이름으로는 받지 않아서 jQuery는 jsconfig.json에 직접 적는다.

use std::path::Path;

/// 화면 폴더(웹 루트) 후보: Maven(`src/main/webapp`), Eclipse 동적 웹 프로젝트(`WebContent`), 그 밖(`web`).
pub const WEB_DIRS: [&str; 3] = ["src/main/webapp", "WebContent", "web"];

/// 프로젝트의 화면 폴더(루트 기준 상대 경로).
pub fn web_dir(root: &Path) -> Option<&'static str> {
    WEB_DIRS.iter().copied().find(|dir| root.join(dir).is_dir())
}

/// `file`의 화면이 속한 웹 프로젝트 폴더: 파일에서 루트 쪽으로 올라가며 화면 폴더를 둔 첫 하위 폴더
/// (`backend/src/main/webapp`이면 `backend`), 없으면 `root`. `web`은 화면 폴더 안이나 묶음 폴더에도 흔한
/// 이름이라(`webapp/js/web/`), 루트에 화면 폴더가 없고 파일이 그 안에 있을 때만 본다(`apps/web/`이면 `apps`).
pub fn web_project<'a>(root: &'a Path, file: &'a Path) -> &'a Path {
    let below = || {
        file.ancestors()
            .skip(1)
            .take_while(|dir| *dir != root && dir.starts_with(root))
    };
    below()
        .find(|dir| {
            WEB_DIRS
                .iter()
                .any(|web| *web != "web" && dir.join(web).is_dir())
        })
        .or_else(|| {
            web_dir(root)
                .is_none()
                .then(|| {
                    below()
                        .filter(|dir| file.starts_with(dir.join("web")))
                        .last()
                })
                .flatten()
        })
        .unwrap_or(root)
}

/// jsconfig.json을 만들자고 할 (웹 프로젝트 폴더, 그 화면 폴더): `file`이 화면 폴더 안의 스크립트이고, 그 파일의
/// 폴더부터 루트까지 jsconfig.json·tsconfig.json이 없을 때. 하위 폴더의 `web`은 모듈을 쓰는 프런트엔드인 일이
/// 많아(`apps/web`) 전역 스크립트로 묶자고 하지 않는다.
pub fn jsconfig_target<'a>(root: &'a Path, file: &'a Path) -> Option<(&'a Path, &'static str)> {
    let extension = file.extension()?.to_str()?.to_ascii_lowercase();
    if !matches!(extension.as_str(), "js" | "mjs" | "cjs" | "jsx") {
        return None;
    }
    let project = web_project(root, file);
    let dir = web_dir(project)?;
    if !file.starts_with(project.join(dir)) || (project != root && dir == "web") {
        return None;
    }
    let configured = file
        .ancestors()
        .skip(1)
        .take_while(|d| d.starts_with(root))
        .any(|d| d.join("jsconfig.json").is_file() || d.join("tsconfig.json").is_file());
    (!configured).then_some((project, dir))
}

/// 사용자에게 보일 화면 폴더: 루트 기준 경로(`backend/src/main/webapp`).
pub fn shown_web_dir(root: &Path, project: &Path, web_dir: &str) -> String {
    project
        .strip_prefix(root)
        .unwrap_or(project)
        .join(web_dir)
        .to_string_lossy()
        .replace('\\', "/")
}

/// 웹 프로젝트 폴더에 만들 jsconfig.json: 화면 폴더의 스크립트를 모두 묶고, jQuery 파일이 있으면 그 타입을 받게
/// 한다.
pub fn jsconfig_text(project: &Path, web_dir: &str) -> String {
    let jquery = if has_jquery(&project.join(web_dir)) {
        ",\n  \"typeAcquisition\": { \"include\": [\"jquery\"] }"
    } else {
        ""
    };
    format!("{{\n  \"include\": [\"{web_dir}/**/*.js\"]{jquery}\n}}\n")
}

/// 폴더(하위 포함)에 jQuery 파일(`jquery*.js`, jQuery UI·플러그인 포함)이 있는지.
// ponytail: jQuery만 본다. 다른 전역 라이브러리(moment 등)도 .min.js로만 두는 일이 많아지면 목록으로 늘린다.
fn has_jquery(dir: &Path) -> bool {
    let mut stack = vec![dir.to_path_buf()];
    let mut seen = 0;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            seen += 1;
            if seen > 50_000 {
                return false;
            }
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(entry.path());
            } else if name.starts_with("jquery") && name.ends_with(".js") {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 파일이_든_하위_웹_프로젝트를_고른다() {
        let root = std::env::temp_dir().join(format!("ferrite-web-project-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in [
            "backend/src/main/webapp/js/web",
            "legacy/admin/WebContent/WEB-INF/jsp",
            "apps/web/src",
            "frontend/src",
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let project = |file: &str| {
            web_project(&root, &root.join(file))
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        };
        assert_eq!(project("backend/src/main/webapp/js/app.js"), "backend");
        assert_eq!(project("backend/src/main/webapp/js/web/a.js"), "backend");
        // 화면 폴더 밖의 원본(번들로 화면 폴더에 들어간다)도 그 프로젝트다.
        assert_eq!(project("backend/src/main/ts/app.ts"), "backend");
        assert_eq!(
            project("legacy/admin/WebContent/WEB-INF/jsp/list.jsp"),
            "legacy/admin"
        );
        assert_eq!(project("apps/web/src/main.ts"), "apps");
        assert_eq!(project("frontend/src/app.ts"), "");
        assert_eq!(project("index.html"), "");
        // 루트에 화면 폴더가 있으면 `web`이라는 이름만으로는 옮기지 않는다.
        std::fs::create_dir_all(root.join("src/main/webapp/js/web")).unwrap();
        assert_eq!(project("src/main/webapp/js/web/a.js"), "");
        assert_eq!(project("apps/web/src/main.ts"), "");
        assert_eq!(project("backend/src/main/webapp/js/app.js"), "backend");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 화면_폴더의_스크립트에_설정이_없으면_jsconfig를_만들자고_한다() {
        let root = std::env::temp_dir().join(format!("ferrite-web-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let js = root.join("src/main/webapp/js");
        std::fs::create_dir_all(&js).unwrap();
        let board = js.join("board.js");
        assert_eq!(web_dir(&root), Some("src/main/webapp"));
        assert_eq!(
            jsconfig_target(&root, &board),
            Some((root.as_path(), "src/main/webapp"))
        );
        assert_eq!(
            jsconfig_target(&root, &js.join("x.ts")),
            None,
            "TS는 tsconfig"
        );
        assert_eq!(
            jsconfig_target(&root, &root.join("tools/build.js")),
            None,
            "화면 폴더 밖"
        );
        // 화면 폴더 안이나 루트에 설정이 있으면 묻지 않는다.
        std::fs::write(root.join("src/main/webapp/tsconfig.json"), "{}").unwrap();
        assert_eq!(jsconfig_target(&root, &board), None);
        std::fs::remove_file(root.join("src/main/webapp/tsconfig.json")).unwrap();
        let read = |text: String| serde_json::from_str::<serde_json::Value>(&text).unwrap();
        // jQuery 파일이 없으면 묶기만, 있으면(.min.js, 하위 폴더) 그 타입도 받게 한다.
        let config = read(jsconfig_text(&root, "src/main/webapp"));
        assert_eq!(config["include"][0], "src/main/webapp/**/*.js");
        assert!(config.get("typeAcquisition").is_none());
        std::fs::create_dir_all(js.join("lib")).unwrap();
        std::fs::write(js.join("lib/jQuery-1.11.2.min.js"), "").unwrap();
        let config = read(jsconfig_text(&root, "src/main/webapp"));
        assert_eq!(config["typeAcquisition"]["include"][0], "jquery");
        std::fs::write(
            root.join("jsconfig.json"),
            jsconfig_text(&root, "src/main/webapp"),
        )
        .unwrap();
        assert_eq!(jsconfig_target(&root, &board), None);
        assert_eq!(web_dir(&root.join("js")), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn 하위_웹_프로젝트의_스크립트는_그_폴더에_jsconfig를_만들자고_한다() {
        let root = std::env::temp_dir().join(format!("ferrite-web-sub-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in [
            "admin/src/main/webapp/js",
            "user/WebContent/js",
            "apps/web/src",
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let (admin, user) = (root.join("admin"), root.join("user"));
        let (save, list) = (
            admin.join("src/main/webapp/js/save.js"),
            user.join("WebContent/js/list.js"),
        );
        assert_eq!(
            jsconfig_target(&root, &save),
            Some((admin.as_path(), "src/main/webapp"))
        );
        assert_eq!(
            shown_web_dir(&root, &admin, "src/main/webapp"),
            "admin/src/main/webapp"
        );
        assert_eq!(shown_web_dir(&root, &root, "WebContent"), "WebContent");
        // 한 프로젝트에 만들어도 다른 프로젝트는 따로 묻는다.
        std::fs::write(
            admin.join("jsconfig.json"),
            jsconfig_text(&admin, "src/main/webapp"),
        )
        .unwrap();
        assert_eq!(jsconfig_target(&root, &save), None);
        assert_eq!(
            jsconfig_target(&root, &list),
            Some((user.as_path(), "WebContent"))
        );
        // 하위 폴더의 web은 모듈을 쓰는 프런트엔드로 본다.
        assert_eq!(
            jsconfig_target(&root, &root.join("apps/web/src/main.js")),
            None
        );
        // 루트에 사용자가 둔 설정이 있으면 그것을 따른다.
        std::fs::write(root.join("jsconfig.json"), "{}").unwrap();
        assert_eq!(jsconfig_target(&root, &list), None);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
