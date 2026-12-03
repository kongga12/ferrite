//! egov 생성 창들(CRUD 코드·설정 파일·공통컴포넌트)이 파일을 넣을 Java 프로젝트. 연 폴더 자체이거나, 화면과
//! 나눈 `backend/`·다중 모듈의 모듈처럼 그 아래 폴더다. 열린 파일이 든 프로젝트를 먼저 고르고, 여럿이면 창에서
//! 바꿀 수 있다.

use std::path::{Path, PathBuf};

use eframe::egui;
use ferrite_codegen::project;

/// 프로젝트 안의 경로를 화면에 보일 꼴(`/`로 잇는다). 정해 둔 폴더(`src/main/java`)에 이은 경로는 Windows에서 `/`와
/// `\`가 섞인다.
pub fn shown(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[derive(Default)]
pub struct ProjectPick {
    /// 연 폴더.
    workspace: Option<PathBuf>,
    /// 그 안의 Java 프로젝트들(하나도 못 찾았으면 연 폴더 하나).
    projects: Vec<PathBuf>,
    chosen: Option<PathBuf>,
}

impl ProjectPick {
    /// 창을 열 때 부른다. 프로젝트를 다시 찾아, 열린 파일이 든 프로젝트를 고른다. 파일이 어느 프로젝트에도 들지
    /// 않으면 앞서 고른 것을 두고, 그것이 없으면 기본 프로젝트를 고른다. 고른 프로젝트가 바뀌었으면 true.
    pub fn show(&mut self, workspace: Option<&Path>, file: Option<&Path>) -> bool {
        self.workspace = workspace.map(Path::to_path_buf);
        self.projects = workspace.map(project::java_projects).unwrap_or_default();
        let chosen = file
            .and_then(|file| project::project_of(&self.projects, file))
            .or_else(|| {
                let kept = self.chosen.as_deref()?;
                self.projects
                    .iter()
                    .map(PathBuf::as_path)
                    .find(|p| *p == kept)
            })
            .or_else(|| self.projects.first().map(PathBuf::as_path))
            .map(Path::to_path_buf);
        let changed = chosen != self.chosen;
        self.chosen = chosen;
        changed
    }

    /// 파일을 넣을 프로젝트 폴더.
    pub fn path(&self) -> Option<&Path> {
        self.chosen.as_deref()
    }

    /// 사용자가 고친 템플릿 폴더(`.ferrite/templates/<kind>`): 그 프로젝트의 것, 없으면 연 폴더의 것.
    pub fn templates(&self, kind: &str) -> Option<PathBuf> {
        [&self.chosen, &self.workspace]
            .into_iter()
            .flatten()
            .map(|dir| dir.join(".ferrite/templates").join(kind))
            .find(|dir| dir.is_dir())
    }

    /// 연 폴더가 곧 프로젝트면 아무것도 그리지 않고, 하위 폴더면 어디에 넣는지 보인다. 여럿이면 고르는 칸이다.
    /// 다른 프로젝트를 골랐으면 true.
    pub fn ui(&mut self, ui: &mut egui::Ui) -> bool {
        let (Some(workspace), Some(chosen)) = (&self.workspace, &self.chosen) else {
            return false;
        };
        let name = |project: &Path| match project.strip_prefix(workspace) {
            Ok(relative) if !relative.as_os_str().is_empty() => shown(relative),
            _ => "연 폴더".to_owned(),
        };
        if self.projects.len() < 2 {
            if chosen != workspace {
                ui.label(format!("프로젝트: {}", name(chosen)));
            }
            return false;
        }
        let mut next = chosen.clone();
        ui.horizontal(|ui| {
            let label = ui.label("프로젝트");
            egui::ComboBox::from_id_salt("egov_project")
                .selected_text(name(chosen))
                .show_ui(ui, |ui| {
                    for project in &self.projects {
                        ui.selectable_value(&mut next, project.clone(), name(project));
                    }
                })
                .response
                .labelled_by(label.id);
        });
        let changed = next != *chosen;
        self.chosen = Some(next);
        changed
    }
}
