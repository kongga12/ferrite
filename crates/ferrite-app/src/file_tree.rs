//! 프로젝트 트리. 디렉터리를 펼칠 때만 읽는 지연 로딩 방식이라 대형 저장소도 즉시 열린다.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use eframe::egui;

#[derive(Clone)]
struct Entry {
    path: PathBuf,
    name: String,
    is_dir: bool,
}

pub struct FileTree {
    root: PathBuf,
    /// 펼친 적 있는 디렉터리의 목록 캐시. 읽기 실패는 메시지로 보관해 트리에 표시한다.
    children: HashMap<PathBuf, Result<Vec<Entry>, String>>,
    /// 빌드 결과물 폴더(`.classpath`의 출력 폴더, Maven·Cargo `target`, Gradle·CMake `build`, CMake 프리셋의 빌드 폴더). 흐리게 그린다: 매퍼 XML 등의 사본이 있어 그것을
    /// 고치면 다음 빌드에 덮인다.
    outputs: Vec<PathBuf>,
    /// 고른(트리에서 보기로 찾은) 파일. 밝게 보인다.
    selected: Option<PathBuf>,
    /// 트리에서 보기: 그 파일까지 폴더를 펼치고 보이게 스크롤할 남은 프레임 수(펼치는 동안 자리가 움직인다).
    reveal: u8,
}

impl FileTree {
    pub fn new(root: PathBuf) -> Self {
        Self {
            outputs: ferrite_core::project_search::build_outputs(&root),
            root,
            children: HashMap::new(),
            selected: None,
            reveal: 0,
        }
    }

    /// 트리를 그 파일까지 펼치고 골라 보이게 한다. 프로젝트 밖의 파일이면 아무것도 하지 않는다.
    pub fn reveal(&mut self, path: &Path) {
        if path.starts_with(&self.root) {
            self.selected = Some(path.to_path_buf());
            self.reveal = 5;
        }
    }

    /// 트리에서 보기 중이면 그 파일을 품은 폴더인가(펼친다).
    fn opening(&self, dir: &Path) -> Option<bool> {
        let inside = self
            .selected
            .as_ref()
            .is_some_and(|s| s.starts_with(dir) && s != dir);
        (self.reveal > 0 && inside).then_some(true)
    }

    pub fn refresh(&mut self) {
        self.children.clear();
        self.outputs = ferrite_core::project_search::build_outputs(&self.root);
    }

    /// 빌드 결과물 폴더나 그 안인가.
    pub(crate) fn built(&self, path: &Path) -> bool {
        self.outputs.iter().any(|output| path.starts_with(output))
    }

    /// 한 폴더의 목록 캐시를 버린다. 다음에 그릴 때 다시 읽는다.
    pub fn invalidate(&mut self, dir: &Path) {
        self.children.remove(dir);
    }

    /// 디스크에서 바뀐 경로들을 받는다. 그 폴더의 목록을 다시 읽고, 빌드 결과물을 정하는 설정 파일(`.classpath`,
    /// `build.gradle`, CMakePresets.json 등)이 바뀌었으면 결과물 폴더도 다시 구한다.
    pub fn changed<'a>(&mut self, paths: impl IntoIterator<Item = &'a PathBuf>) {
        let mut config = false;
        for path in paths {
            if let Some(dir) = path.parent() {
                self.children.remove(dir);
            }
            config |= path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| ferrite_core::project_search::OUTPUT_CONFIGS.contains(&name));
            // `cmake -B 새 폴더`: 감시하지 않는 그 폴더 안의 CMakeCache.txt 대신 바뀐 폴더 자체가 알려진다(Windows).
            config |= !self.built(path) && path.join("CMakeCache.txt").is_file();
        }
        if config {
            self.outputs = ferrite_core::project_search::build_outputs(&self.root);
        }
    }

    /// 목록을 읽어 둔(펼친 적 있는) 폴더들. 파일 감시 대상이다.
    pub fn loaded_dirs(&self) -> impl Iterator<Item = &PathBuf> {
        self.children.keys()
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 트리를 그리고, 사용자가 고른 작업(파일 열기, 우클릭 메뉴)을 돌려준다.
    pub fn ui(&mut self, ui: &mut egui::Ui) -> Option<TreeAction> {
        let mut action = None;
        let root = self.root.clone();
        let name = root.file_name().map_or_else(
            || root.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        let header = egui::CollapsingHeader::new(name)
            .id_salt(&root)
            .default_open(true)
            .open(self.opening(&root))
            .show(ui, |ui| self.dir_ui(ui, &root, &mut action));
        context_menu(&header.header_response, &root, true, true, &mut action);
        if self.reveal > 0 {
            self.reveal -= 1;
            ui.ctx().request_repaint();
        }
        action
    }

    fn dir_ui(&mut self, ui: &mut egui::Ui, dir: &Path, action: &mut Option<TreeAction>) {
        let listing = match self.children.get(dir) {
            Some(listing) => listing.clone(),
            None => {
                let listing = read_dir_sorted(dir).map_err(|e| e.to_string());
                self.children.insert(dir.to_path_buf(), listing.clone());
                // 감시는 펼친 폴더만 본다. 펼치지 않은 하위 프로젝트에 생긴 설정 파일(git checkout 등)은 알려지지 않으니,
                // 빌드 결과물을 찾는 깊이(루트 아래 2단계)의 폴더를 새로 읽을 때 결과물 폴더도 다시 구한다.
                if dir
                    .strip_prefix(&self.root)
                    .is_ok_and(|rel| rel.components().count() <= 2)
                {
                    self.outputs = ferrite_core::project_search::build_outputs(&self.root);
                }
                listing
            }
        };
        let entries = match listing {
            Ok(entries) => entries,
            Err(e) => {
                ui.colored_label(ui.visuals().error_fg_color, e);
                return;
            }
        };
        for entry in entries {
            let built = self.built(&entry.path);
            let name = match built {
                true => egui::RichText::new(&entry.name).color(ui.visuals().weak_text_color()),
                false => egui::RichText::new(&entry.name),
            };
            let response = if entry.is_dir {
                let header = egui::CollapsingHeader::new(name)
                    .id_salt(&entry.path)
                    .open(self.opening(&entry.path))
                    .show(ui, |ui| self.dir_ui(ui, &entry.path, action))
                    .header_response;
                if self.outputs.contains(&entry.path) {
                    header.on_hover_text(
                        "빌드 결과물(빌드하면 다시 만든다). 고칠 파일은 소스 폴더에 있다",
                    )
                } else {
                    header
                }
            } else {
                let selected = self.selected.as_ref() == Some(&entry.path);
                let response = ui.selectable_label(selected, name);
                if selected && self.reveal > 0 {
                    response.scroll_to_me(Some(egui::Align::Center));
                }
                if response.clicked() {
                    *action = Some(TreeAction::Open(entry.path.clone()));
                }
                response
            };
            context_menu(&response, &entry.path, entry.is_dir, false, action);
        }
    }
}

/// 트리 항목에서 고른 작업. 경로는 대상 항목이고, 새로 만들기는 만들 폴더다.
pub enum TreeAction {
    Open(PathBuf),
    NewFile(PathBuf),
    NewFolder(PathBuf),
    Rename(PathBuf),
    Delete(PathBuf),
}

/// 우클릭 메뉴. 파일에서 고른 "새 파일"은 그 파일이 있는 폴더에 만든다. 루트는 이름을 바꾸거나 지울 수 없다.
fn context_menu(
    response: &egui::Response,
    path: &Path,
    is_dir: bool,
    is_root: bool,
    action: &mut Option<TreeAction>,
) {
    response.context_menu(|ui| {
        let dir = if is_dir {
            path.to_path_buf()
        } else {
            path.parent()
                .map_or_else(|| path.to_path_buf(), Path::to_path_buf)
        };
        if ui.button("새 파일…").clicked() {
            *action = Some(TreeAction::NewFile(dir.clone()));
            ui.close();
        }
        if ui.button("새 폴더…").clicked() {
            *action = Some(TreeAction::NewFolder(dir));
            ui.close();
        }
        if !is_root {
            ui.separator();
            if ui.button("이름 바꾸기…").clicked() {
                *action = Some(TreeAction::Rename(path.to_path_buf()));
                ui.close();
            }
            if ui.button("휴지통으로 삭제…").clicked() {
                *action = Some(TreeAction::Delete(path.to_path_buf()));
                ui.close();
            }
        }
    });
}

/// 디렉터리 먼저, 그다음 이름순(대소문자 무시)으로 정렬한다.
fn read_dir_sorted(dir: &Path) -> io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for item in fs::read_dir(dir)? {
        let item = item?;
        let name = item.file_name().to_string_lossy().into_owned();
        // .git과 저장 중 잠깐 생기는 임시 파일은 숨긴다.
        if name == ".git" || name.ends_with(".ferrite-tmp") {
            continue;
        }
        let path = item.path();
        // file_type()은 심볼릭 링크 자체를 가리키므로, 링크 대상 기준으로 판정한다.
        let is_dir = path.is_dir();
        entries.push(Entry { path, name, is_dir });
    }
    entries.sort_by_cached_key(|e| (!e.is_dir, e.name.to_lowercase()));
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 빌드_결과물_폴더와_그_안을_가린다() {
        let root = std::env::temp_dir().join(format!("ferrite-tree-built-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("src")).unwrap();
        let mut tree = FileTree::new(root.clone());
        assert!(!tree.built(&root.join("bin")), ".classpath가 없다");
        fs::write(
            root.join(".classpath"),
            r#"<classpath><classpathentry kind="output" path="bin"/></classpath>"#,
        )
        .unwrap();
        // 새로 고치면 다시 읽는다.
        tree.refresh();
        assert!(tree.built(&root.join("bin")));
        assert!(tree.built(&root.join("bin/egov/A_SQL.xml")));
        assert!(!tree.built(&root.join("src")));
        assert!(!tree.built(&root.join("binary")));
        // Maven 프로젝트의 `target`(매퍼 XML 사본이 `target/classes`에 있다). pom.xml이 없는 `target`은 그대로.
        fs::create_dir_all(root.join("web")).unwrap();
        fs::write(root.join("web/pom.xml"), "<project/>").unwrap();
        tree.refresh();
        assert!(tree.built(&root.join("web/target/classes/egov/A_SQL.xml")));
        assert!(!tree.built(&root.join("target")), "루트에는 pom.xml이 없다");
        // Cargo 프로젝트의 `target`도 같다.
        fs::write(root.join("Cargo.toml"), "[package]").unwrap();
        tree.refresh();
        assert!(tree.built(&root.join("target/debug/build")));
        assert!(!tree.built(&root.join("src")));
        // CMake 프로젝트의 `build`와 프리셋의 빌드 폴더.
        fs::create_dir_all(root.join("native")).unwrap();
        fs::write(root.join("native/CMakeLists.txt"), "").unwrap();
        fs::write(
            root.join("native/CMakePresets.json"),
            r#"{"version": 3, "configurePresets": [{"name": "x64-debug", "binaryDir": "${sourceDir}/out/build/${presetName}"}]}"#,
        )
        .unwrap();
        tree.refresh();
        assert!(tree.built(&root.join("native/build")));
        assert!(tree.built(&root.join("native/out/build/x64-debug/CMakeFiles")));
        assert!(
            !tree.built(&root.join("native/out")),
            "설치 폴더 등은 그대로"
        );
        fs::remove_dir_all(&root).unwrap();
    }
}
